use std::fs::{File, TryLockError};
use std::future::Future;
use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::header::{AUTHORIZATION, HeaderName, HeaderValue};
use reqwest::{Client, Request};
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

#[cfg(any(test, target_os = "linux"))]
use crate::auth::document::Document;
use crate::auth::document::Record;
#[cfg(any(test, target_os = "linux"))]
use crate::auth::file::ReadMode;
use crate::auth::file::{self, Create, Directory};
use crate::mcp::AuthMethod;
use crate::settings::SaveError;
use crate::workspace_execution::{UnsupportedWorkspace, WorkspaceExecution};

#[cfg(target_os = "macos")]
mod keychain;
#[cfg(target_os = "macos")]
mod keychain_migration;
mod oauth;
#[cfg(test)]
mod tests;

pub use crate::auth::document::{Binding, Grant, Method, OAuthGrant};
#[cfg(target_os = "macos")]
pub use keychain_migration::{MigrationConsent, MigrationError};
pub use oauth::{ClientRegistration, Login, OAuthClient};

#[derive(Debug, Error)]
pub enum AuthError {
    #[error(transparent)]
    Unsupported(#[from] UnsupportedWorkspace),
    #[error(transparent)]
    Store(#[from] SaveError),
    #[cfg(target_os = "macos")]
    #[error("cannot access the protected Keychain item")]
    Keychain(#[source] security_framework::base::Error),
    #[cfg(target_os = "macos")]
    #[error("could not verify the protected Keychain record")]
    KeychainRecord,
    #[error("MCP sign-in required for this binding")]
    SignInRequired,
    #[error("MCP credential binding or generation changed")]
    Changed,
    #[error("invalid MCP credential or binding")]
    Binding,
    #[error("invalid OAuth metadata, grant, or callback")]
    OAuth,
    #[error("OAuth issuer rejected the grant")]
    InvalidGrant,
    #[error("OAuth issuer is unavailable")]
    IssuerUnavailable,
    #[error("could not generate an MCP login nonce")]
    Random,
    #[error("could not acquire the MCP refresh lock")]
    RefreshLock,
    #[error("MCP transport is closed before request admission")]
    TransportClosed,
    #[error("MCP response was lost after admission; request outcome is unknown")]
    ResponseLost,
}

impl Binding {
    fn new(
        registration: &str,
        endpoint: &str,
        profile: &str,
        method: Method,
    ) -> Result<Self, AuthError> {
        let endpoint =
            crate::mcp::parse_endpoint(endpoint).map_err(|_endpoint| AuthError::Binding)?;
        if registration.is_empty() || profile.is_empty() {
            return Err(AuthError::Binding);
        }
        Ok(Self {
            registration: registration.to_owned(),
            endpoint: endpoint.to_string(),
            profile: profile.to_owned(),
            method,
        })
    }

    pub fn static_header(
        registration: &str,
        endpoint: &str,
        profile: &str,
        auth: AuthMethod,
    ) -> Result<Self, AuthError> {
        let method = match auth {
            AuthMethod::Bearer => Method::Bearer,
            AuthMethod::XApiKey => Method::XApiKey,
            AuthMethod::AuthorizationApiKey => Method::AuthorizationApiKey,
            AuthMethod::None | AuthMethod::OAuth => return Err(AuthError::Binding),
        };
        Self::new(registration, endpoint, profile, method)
    }
}

impl Grant {
    fn header(&self, method: &Method) -> Result<(HeaderName, HeaderValue), AuthError> {
        let (name, prefix, token) = match (self, method) {
            (Self::Static { token }, Method::Bearer) => (AUTHORIZATION, "Bearer ", token),
            (Self::Static { token }, Method::XApiKey) => {
                (HeaderName::from_static("x-api-key"), "", token)
            }
            (Self::Static { token }, Method::AuthorizationApiKey) => {
                (AUTHORIZATION, "ApiKey ", token)
            }
            (Self::OAuth(grant), Method::OAuth { .. }) => (AUTHORIZATION, "Bearer ", &grant.access),
            _ => return Err(AuthError::Binding),
        };
        if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(AuthError::Binding);
        }
        let mut header = HeaderValue::from_str(&format!("{prefix}{token}"))
            .map_err(|_header| AuthError::Binding)?;
        header.set_sensitive(true);
        Ok((name, header))
    }
}

pub struct Store<'home> {
    directory: Directory<'home>,
    backend: Backend,
    http: HttpIssuer,
}

enum Backend {
    #[cfg(any(test, target_os = "linux"))]
    File,
    #[cfg(target_os = "macos")]
    Keychain(keychain::Keychain),
}

struct InFlightRequest<T = ResourceReply> {
    request: Request,
    completion: oneshot::Sender<Result<T, AuthError>>,
}

pub struct ResourceReply {
    pub status: reqwest::StatusCode,
    pub body: Vec<u8>,
}

impl<'home> Store<'home> {
    pub fn open(home: &'home Path, workspace: WorkspaceExecution) -> Result<Self, AuthError> {
        let protection = workspace.credential_access()?;
        #[cfg(test)]
        if workspace == WorkspaceExecution::synthetic() {
            return Self::synthetic(home);
        }
        let directory = Self::open_directory(home)?;
        #[cfg(target_os = "macos")]
        let backend = Backend::Keychain(keychain::Keychain::protected(home, &protection)?);
        #[cfg(target_os = "linux")]
        let backend = {
            let _ = protection;
            Backend::File
        };
        Self::from_backend(directory, backend)
    }

    #[cfg(test)]
    fn synthetic(home: &'home Path) -> Result<Self, AuthError> {
        Self::open_backend(home, Backend::File)
    }

    #[cfg(test)]
    fn open_backend(home: &'home Path, backend: Backend) -> Result<Self, AuthError> {
        Self::from_backend(Self::open_directory(home)?, backend)
    }

    fn open_directory(home: &'home Path) -> Result<Directory<'home>, AuthError> {
        let directory = Directory::open(home, Create::IfMissing)?.ok_or(SaveError::NoHome)?;
        directory.require_private_home()?;
        Ok(directory)
    }

    fn from_backend(directory: Directory<'home>, backend: Backend) -> Result<Self, AuthError> {
        #[cfg(any(test, target_os = "linux"))]
        if matches!(backend, Backend::File) {
            directory.read(ReadMode::Mcp)?;
        }
        Ok(Self {
            directory,
            backend,
            http: HttpIssuer::new()?,
        })
    }

    pub async fn discover_oauth(
        &self,
        resource: &str,
        approved_issuer: &str,
        registration: ClientRegistration,
        scopes: std::collections::BTreeSet<String>,
    ) -> Result<OAuthClient<HttpIssuer>, AuthError> {
        OAuthClient::discover(
            self.http.clone(),
            resource,
            approved_issuer,
            registration,
            scopes,
        )
        .await
    }

    fn load(&self, binding: &Binding) -> Result<Record, AuthError> {
        let record: Option<Record> = match &self.backend {
            #[cfg(any(test, target_os = "linux"))]
            Backend::File => match self.directory.read(ReadMode::Mcp)? {
                Document::Versioned(mut doc) => doc.mcp_mut().remove(&binding.registration),
                Document::Legacy(_) => None,
            },
            #[cfg(target_os = "macos")]
            Backend::Keychain(keychain) => {
                self.directory.require_private_home()?;
                keychain.read("mcp", &binding.registration)?
            }
        };
        let record = record.ok_or(AuthError::SignInRequired)?;
        if record.binding != *binding {
            return Err(AuthError::Changed);
        }
        Ok(record)
    }

    pub(crate) fn generation(&self, binding: &Binding) -> Result<String, AuthError> {
        self.load(binding).map(|record| record.generation)
    }

    pub fn install(&self, binding: Binding, grant: Grant) -> Result<(), AuthError> {
        let _ = grant.header(&binding.method)?;
        let generation = file::nonce().map_err(|_random| AuthError::Random)?;
        let id = binding.registration.clone();
        self.edit_record(&id, |_| {
            Ok((
                Some(Record {
                    binding,
                    generation,
                    grant,
                }),
                (),
            ))
        })
    }

    fn edit_record<T>(
        &self,
        id: &str,
        edit: impl FnOnce(Option<Record>) -> Result<(Option<Record>, T), AuthError>,
    ) -> Result<T, AuthError> {
        match &self.backend {
            #[cfg(any(test, target_os = "linux"))]
            Backend::File => {
                let (update, document) = self.directory.begin_update(ReadMode::Mcp)?;
                let mut doc = document.into_versioned();
                let (record, result) = edit(doc.mcp_mut().remove(id))?;
                if let Some(record) = record {
                    doc.mcp_mut().insert(id.to_owned(), record);
                }
                update.commit(&Document::Versioned(doc))?;
                Ok(result)
            }
            #[cfg(target_os = "macos")]
            Backend::Keychain(keychain) => {
                let _update = self.directory.lock()?;
                self.directory.require_private_home()?;
                let (record, result) = edit(keychain.read("mcp", id)?)?;
                keychain.replace("mcp", id, record.as_ref())?;
                Ok(result)
            }
        }
    }

    fn replace_current_grant(
        &self,
        binding: &Binding,
        generation: Option<&str>,
        fresh: Option<Grant>,
    ) -> Result<Grant, AuthError> {
        self.edit_record(&binding.registration, |record| {
            let Record {
                binding: current_binding,
                generation: current_generation,
                grant,
            } = record.ok_or(AuthError::Changed)?;
            if current_binding != *binding || generation.is_some_and(|id| current_generation != id)
            {
                return Err(AuthError::Changed);
            }
            let replacement = if let Some(fresh) = fresh {
                fresh.header(&binding.method)?;
                Some(Record {
                    binding: current_binding,
                    generation: current_generation,
                    grant: fresh,
                })
            } else {
                None
            };
            Ok((replacement, grant))
        })
    }

    fn refresh_lock_file(&self, binding: &Binding) -> Result<File, AuthError> {
        let id = URL_SAFE_NO_PAD.encode(Sha256::digest(binding.registration.as_bytes()));
        Ok(self
            .directory
            .lock_file(&format!("auth-refresh-{id}.lock"))?)
    }

    async fn refresh_lock(&self, binding: &Binding) -> Result<File, AuthError> {
        let lock = self.refresh_lock_file(binding)?;
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok(lock),
                Err(TryLockError::WouldBlock) => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(TryLockError::Error(_)) => return Err(AuthError::RefreshLock),
            }
        }
    }

    pub async fn dispatch_http(
        &self,
        binding: &Binding,
        request: Request,
        oauth: Option<&OAuthClient<HttpIssuer>>,
    ) -> Result<ResourceReply, AuthError> {
        let response = self
            .dispatch_response(binding, request, oauth, |_| true)
            .await?;
        HttpIssuer::read_response(response)
            .await
            .map_err(|_error| AuthError::ResponseLost)
    }

    pub(crate) async fn dispatch_response(
        &self,
        binding: &Binding,
        request: Request,
        oauth: Option<&OAuthClient<HttpIssuer>>,
        permits: impl Fn(&str) -> bool,
    ) -> Result<reqwest::Response, AuthError> {
        if oauth.is_some_and(|oauth| !oauth.matches(binding)) {
            return Err(AuthError::Binding);
        }
        let (transport, mut requests) = mpsc::channel(1);
        let mut operation = std::pin::pin!(self.dispatch_pinned(
            binding,
            request,
            cupel_core::types::now_ms,
            async |grant| {
                oauth
                    .ok_or(AuthError::SignInRequired)?
                    .refresh(grant, cupel_core::types::now_ms())
                    .await
            },
            &transport,
            permits,
        ));
        let admitted = tokio::select! {
            result = &mut operation => return result,
            admitted = requests.recv() => admitted.ok_or(AuthError::TransportClosed)?,
        };
        let response = self
            .http
            .0
            .execute(admitted.request)
            .await
            .map_err(|_transport| AuthError::ResponseLost);
        admitted
            .completion
            .send(response)
            .map_err(|_dropped| AuthError::ResponseLost)?;
        operation.await
    }

    #[cfg(test)]
    async fn dispatch(
        &self,
        binding: &Binding,
        request: Request,
        now_ms: impl Fn() -> u64,
        refresh: impl AsyncFnOnce(&OAuthGrant) -> Result<OAuthGrant, AuthError>,
        transport: &mpsc::Sender<InFlightRequest>,
    ) -> Result<ResourceReply, AuthError> {
        self.dispatch_pinned(binding, request, now_ms, refresh, transport, |_| true)
            .await
    }

    async fn dispatch_pinned<T>(
        &self,
        binding: &Binding,
        mut request: Request,
        now_ms: impl Fn() -> u64,
        refresh: impl AsyncFnOnce(&OAuthGrant) -> Result<OAuthGrant, AuthError>,
        transport: &mpsc::Sender<InFlightRequest<T>>,
        permits: impl Fn(&str) -> bool,
    ) -> Result<T, AuthError> {
        if request.url().as_str() != binding.endpoint {
            return Err(AuthError::Binding);
        }
        let mut record = self.load(binding)?;
        if !permits(&record.generation) {
            return Err(AuthError::Changed);
        }
        if needs_refresh(&record.grant, now_ms()) {
            let _refresh = self.refresh_lock(binding).await?;
            let generation = record.generation;
            record = self.load(binding).map_err(changed_if_missing)?;
            if record.generation != generation {
                return Err(AuthError::Changed);
            }
            if let Grant::OAuth(grant) = &record.grant
                && needs_refresh(&record.grant, now_ms())
            {
                if grant.refresh.is_none() {
                    return Err(AuthError::SignInRequired);
                }
                match refresh(grant).await {
                    Ok(fresh) => {
                        self.replace_current_grant(
                            binding,
                            Some(&record.generation),
                            Some(Grant::OAuth(fresh)),
                        )?;
                    }
                    Err(AuthError::InvalidGrant) => {
                        self.replace_current_grant(binding, Some(&record.generation), None)?;
                        return Err(AuthError::SignInRequired);
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        let slot = transport
            .reserve()
            .await
            .map_err(|_closed| AuthError::TransportClosed)?;
        let response = {
            let _admission = self.directory.lock()?;
            let current = self.load(binding).map_err(changed_if_missing)?;
            if current.generation != record.generation || !permits(&current.generation) {
                return Err(AuthError::Changed);
            }
            if needs_refresh(&current.grant, now_ms()) {
                return Err(AuthError::SignInRequired);
            }
            let (name, header) = current.grant.header(&binding.method)?;
            request.headers_mut().insert(name, header);
            let (completion, response) = oneshot::channel();
            slot.send(InFlightRequest {
                request,
                completion,
            });
            response
        };
        response.await.map_err(|_dropped| AuthError::ResponseLost)?
    }

    pub async fn logout(
        &self,
        binding: &Binding,
        oauth: Option<&OAuthClient<HttpIssuer>>,
    ) -> Result<Revocation, AuthError> {
        if oauth.is_some_and(|oauth| !oauth.matches(binding)) {
            return Err(AuthError::Binding);
        }
        self.sign_out(binding, async |grant| match oauth {
            Some(oauth) => oauth.revoke(grant).await,
            None => Revocation::NotSupported,
        })
        .await
    }

    pub(crate) async fn sign_out(
        &self,
        binding: &Binding,
        revoke: impl for<'a> AsyncFnOnce(Option<&'a OAuthGrant>) -> Revocation,
    ) -> Result<Revocation, AuthError> {
        let grant = self.replace_current_grant(binding, None, None)?;
        let oauth = match &grant {
            Grant::OAuth(grant) => Some(grant),
            Grant::Static { .. } => None,
        };
        Ok(revoke(oauth).await)
    }
}

fn needs_refresh(grant: &Grant, now_ms: u64) -> bool {
    matches!(grant, Grant::OAuth(oauth) if oauth.expires_ms.is_some_and(|expiry| expiry <= now_ms))
}

fn changed_if_missing(error: AuthError) -> AuthError {
    match error {
        AuthError::SignInRequired => AuthError::Changed,
        other => other,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Revocation {
    NotSupported,
    Confirmed,
    Unconfirmed,
}

pub trait IssuerTransport {
    fn send(&self, request: Request) -> impl Future<Output = Result<IssuerReply, AuthError>>;
}

pub type IssuerReply = ResourceReply;

#[derive(Clone)]
pub struct HttpIssuer(Client);

impl HttpIssuer {
    fn new() -> Result<Self, AuthError> {
        Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(15))
            .build()
            .map(Self)
            .map_err(|_client| AuthError::IssuerUnavailable)
    }

    async fn execute(&self, request: Request) -> Result<ResourceReply, AuthError> {
        let response = self
            .0
            .execute(request)
            .await
            .map_err(|_transport| AuthError::IssuerUnavailable)?;
        Self::read_response(response).await
    }

    async fn read_response(mut response: reqwest::Response) -> Result<ResourceReply, AuthError> {
        const LIMIT: usize = 256 * 1024;
        let status = response.status();
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_transport| AuthError::IssuerUnavailable)?
        {
            if chunk.len() > LIMIT - body.len() {
                return Err(AuthError::IssuerUnavailable);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(ResourceReply { status, body })
    }
}

impl IssuerTransport for HttpIssuer {
    fn send(&self, request: Request) -> impl Future<Output = Result<IssuerReply, AuthError>> {
        self.execute(request)
    }
}
