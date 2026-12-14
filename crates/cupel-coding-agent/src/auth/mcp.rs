use std::fs::{File, TryLockError};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::future::BoxFuture;
use reqwest::header::{AUTHORIZATION, HeaderName, HeaderValue};
use reqwest::{Client, Request, Response};
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

use crate::auth::document::Document;
use crate::auth::document::Record;
use crate::auth::file::ReadMode;
use crate::auth::file::{self, Create, Directory};
use crate::mcp::AuthMethod;
use crate::settings::SaveError;

mod oauth;
#[cfg(test)]
mod tests;

pub use crate::auth::document::{Binding, Grant, Method, OAuthGrant};
pub use oauth::{ClientRegistration, Login, OAuthClient};

#[derive(Debug, Error)]
pub enum AuthError {
    #[error(transparent)]
    Store(#[from] SaveError),
    #[error("MCP sign-in required for this binding")]
    SignInRequired,
    #[error("MCP credential binding or generation changed")]
    Changed,
    #[error("invalid MCP credential or binding")]
    Binding,
    #[error("invalid OAuth metadata, grant, or callback")]
    OAuth,
    #[error(
        "the MCP OAuth issuer does not advertise dynamic client registration; configure oauth.client_id"
    )]
    RegistrationRequired,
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
            AuthMethod::None | AuthMethod::Broker | AuthMethod::OAuth => {
                return Err(AuthError::Binding);
            }
        };
        Self::new(registration, endpoint, profile, method)
    }
}

impl Grant {
    pub(crate) fn header(&self, method: &Method) -> Result<(HeaderName, HeaderValue), AuthError> {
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
    http: HttpIssuer,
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
    pub fn open(home: &'home Path) -> Result<Self, AuthError> {
        Self::open_with_http(home, HttpIssuer::new()?)
    }

    pub(crate) fn open_with_http(home: &'home Path, http: HttpIssuer) -> Result<Self, AuthError> {
        let directory = Directory::open(home, Create::IfMissing)?.ok_or(SaveError::NoHome)?;
        directory.require_private_home()?;
        directory.read(ReadMode::Mcp)?;
        Ok(Self { directory, http })
    }

    pub(crate) fn http(&self) -> &HttpIssuer {
        &self.http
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

    pub(crate) async fn prepare_login(
        &self,
        resource: &str,
        issuer: Option<&str>,
        client: Option<ClientRegistration>,
        redirect: &reqwest::Url,
        scopes: std::collections::BTreeSet<String>,
    ) -> Result<OAuthClient<HttpIssuer>, AuthError> {
        let registration = match client {
            Some(client) => oauth::Registration::Known(client),
            None => oauth::Registration::Dynamic { redirect },
        };
        OAuthClient::resolve(self.http.clone(), resource, issuer, registration, scopes).await
    }

    fn load(&self, binding: &Binding) -> Result<Record, AuthError> {
        let record = self.record(&binding.registration)?;
        if record.binding != *binding {
            return Err(AuthError::Changed);
        }
        Ok(record)
    }

    fn record(&self, id: &str) -> Result<Record, AuthError> {
        let record = match self.directory.read(ReadMode::Mcp)? {
            Document::Versioned(mut doc) => doc.mcp_mut().remove(id),
            Document::Legacy(_) => None,
        };
        record.ok_or(AuthError::SignInRequired)
    }

    pub(crate) fn saved_binding(&self, id: &str) -> Result<Binding, AuthError> {
        self.record(id).map(|record| record.binding)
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
        let (update, document) = self.directory.begin_update(ReadMode::Mcp)?;
        let mut doc = document.into_versioned();
        let (record, result) = edit(doc.mcp_mut().remove(id))?;
        if let Some(record) = record {
            doc.mcp_mut().insert(id.to_owned(), record);
        }
        update.commit(&Document::Versioned(doc))?;
        Ok(result)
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

type HttpSend = dyn Fn(Request) -> BoxFuture<'static, Result<Response, AuthError>> + Send + Sync;

#[derive(Clone)]
pub struct HttpIssuer(Arc<HttpSend>);

impl HttpIssuer {
    fn new() -> Result<Self, AuthError> {
        let client = Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_client| AuthError::IssuerUnavailable)?;
        Ok(Self::with_send(move |mut request| {
            // The Events reader bounds startup and then uses the negotiated heartbeat.
            // A client-wide timeout would also expire that response body mid-stream.
            if request
                .headers()
                .get("mcp-method")
                .is_none_or(|method| method != "events/stream")
            {
                request.timeout_mut().get_or_insert(Duration::from_secs(15));
            }
            let client = client.clone();
            async move {
                client
                    .execute(request)
                    .await
                    .map_err(|_transport| AuthError::IssuerUnavailable)
            }
        }))
    }

    pub(crate) fn with_send<F>(send: impl Fn(Request) -> F + Send + Sync + 'static) -> Self
    where
        F: Future<Output = Result<Response, AuthError>> + Send + 'static,
    {
        Self(Arc::new(move |request| Box::pin(send(request))))
    }

    fn execute(&self, request: Request) -> BoxFuture<'static, Result<Response, AuthError>> {
        (self.0)(request)
    }

    async fn read_response(mut response: Response) -> Result<ResourceReply, AuthError> {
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
    async fn send(&self, request: Request) -> Result<IssuerReply, AuthError> {
        Self::read_response(self.execute(request).await?).await
    }
}
