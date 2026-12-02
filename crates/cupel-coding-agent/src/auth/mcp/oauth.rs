use std::collections::BTreeSet;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::{Client, Method, Request, StatusCode, Url};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use sha2::{Digest as _, Sha256};

use crate::auth::mcp::{
    self, AuthError, Binding, Grant, IssuerReply, IssuerTransport, OAuthGrant, Revocation,
};

const MAX_REPLY: usize = 64 * 1024;

#[derive(Deserialize)]
struct ResourceMetadata {
    resource: String,
    authorization_servers: Vec<String>,
    scopes_supported: Option<BTreeSet<String>>,
}

#[derive(Deserialize)]
struct IssuerMetadata {
    issuer: String,
    #[serde(default)]
    authorization_response_iss_parameter_supported: bool,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    revocation_endpoint: Option<String>,
    code_challenge_methods_supported: Vec<String>,
    scopes_supported: Option<BTreeSet<String>>,
}

pub struct OAuthClient<T> {
    transport: T,
    requests: Client,
    authorization: AuthorizationContext,
    authorize: Url,
    token: Url,
    revoke: Option<Url>,
    scopes: BTreeSet<String>,
}

struct AuthorizationContext {
    issuer: String,
    requires_iss: bool,
    resource: Url,
    registration: ClientRegistration,
}

pub struct ClientRegistration {
    id: String,
    secret: Option<String>,
}

pub(super) enum Registration<'a> {
    Known(ClientRegistration),
    Dynamic { redirect: &'a Url },
}

impl ClientRegistration {
    #[must_use]
    pub fn new(id: String, secret: Option<String>) -> Self {
        Self { id, secret }
    }
}

pub struct Login<'client> {
    authorization: &'client AuthorizationContext,
    authorization_url: Url,
    redirect: Url,
    state: String,
    verifier: String,
}

impl<T: IssuerTransport> OAuthClient<T> {
    pub(super) async fn discover(
        transport: T,
        endpoint: &str,
        approved_issuer: &str,
        registration: ClientRegistration,
        scopes: BTreeSet<String>,
    ) -> Result<Self, AuthError> {
        Self::resolve(
            transport,
            endpoint,
            Some(approved_issuer),
            Registration::Known(registration),
            scopes,
        )
        .await
    }

    pub(super) async fn resolve(
        transport: T,
        endpoint: &str,
        approved_issuer: Option<&str>,
        registration: Registration<'_>,
        scopes: BTreeSet<String>,
    ) -> Result<Self, AuthError> {
        let endpoint =
            crate::mcp::parse_endpoint(endpoint).map_err(|_endpoint| AuthError::Binding)?;
        if scopes.iter().any(|scope| !valid_scope(scope)) {
            return Err(AuthError::Binding);
        }
        let requests = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_client| AuthError::IssuerUnavailable)?;
        let metadata_url = well_known(&endpoint, "oauth-protected-resource", endpoint.path());
        let mut reply = transport
            .send(Request::new(Method::GET, metadata_url))
            .await?;
        if reply.status == StatusCode::NOT_FOUND && endpoint.path() != "/" {
            let root = well_known(&endpoint, "oauth-protected-resource", "");
            reply = transport.send(Request::new(Method::GET, root)).await?;
        }
        let resource: ResourceMetadata = decode(&reply)?;
        let approved_issuer = approved_issuer
            .or_else(|| resource.authorization_servers.first().map(String::as_str))
            .ok_or(AuthError::OAuth)?;
        let issuer = https_url(approved_issuer)?;
        if resource.resource != endpoint.as_str()
            || !resource
                .authorization_servers
                .iter()
                .any(|advertised| advertised == approved_issuer)
            || resource
                .scopes_supported
                .is_some_and(|supported| !scopes.is_subset(&supported))
        {
            return Err(AuthError::OAuth);
        }

        let metadata = discover_issuer_metadata(&transport, &issuer).await?;
        if metadata.issuer != approved_issuer
            || !metadata
                .code_challenge_methods_supported
                .iter()
                .any(|method| method == "S256")
            || metadata
                .scopes_supported
                .is_some_and(|supported| !scopes.is_subset(&supported))
        {
            return Err(AuthError::OAuth);
        }
        let authorize = issuer_url(&issuer, &metadata.authorization_endpoint)?;
        let token = issuer_url(&issuer, &metadata.token_endpoint)?;
        let revoke = metadata
            .revocation_endpoint
            .as_deref()
            .map(|url| issuer_url(&issuer, url))
            .transpose()?;
        let registration = match registration {
            Registration::Known(client) => client,
            Registration::Dynamic { redirect } => {
                let url = issuer_url(
                    &issuer,
                    metadata
                        .registration_endpoint
                        .as_deref()
                        .ok_or(AuthError::RegistrationRequired)?,
                )?;
                let request = requests.post(url).json(&serde_json::json!({
                    "client_name": "Cupel", "redirect_uris": [redirect.as_str()],
                    "grant_types": ["authorization_code", "refresh_token"], "response_types": ["code"],
                    "token_endpoint_auth_method": "none",
                })).build().map_err(|_request| AuthError::OAuth)?;
                #[derive(Deserialize)]
                struct Registered {
                    client_id: String,
                    token_endpoint_auth_method: Option<String>,
                }
                let client: Registered = decode(&transport.send(request).await?)?;
                if client
                    .token_endpoint_auth_method
                    .as_deref()
                    .is_some_and(|method| method != "none")
                {
                    return Err(AuthError::OAuth);
                }
                ClientRegistration::new(client.client_id, None)
            }
        };
        if registration.id.is_empty() {
            return Err(AuthError::Binding);
        }
        Ok(Self {
            transport,
            requests,
            authorization: AuthorizationContext {
                issuer: metadata.issuer,
                requires_iss: metadata.authorization_response_iss_parameter_supported,
                resource: endpoint,
                registration,
            },
            authorize,
            token,
            revoke,
            scopes,
        })
    }

    pub fn binding(&self, registration: &str, profile: &str) -> Result<Binding, AuthError> {
        Binding::new(
            registration,
            self.authorization.resource.as_str(),
            profile,
            mcp::Method::OAuth {
                issuer: self.authorization.issuer.clone(),
                client_id: self.authorization.registration.id.clone(),
            },
        )
    }

    pub(super) fn matches(&self, binding: &Binding) -> bool {
        binding.endpoint == self.authorization.resource.as_str()
            && matches!(
                &binding.method,
                mcp::Method::OAuth { issuer, client_id }
                    if *issuer == self.authorization.issuer && *client_id == self.authorization.registration.id
            )
    }

    pub fn begin(&self, redirect: Url) -> Result<Login<'_>, AuthError> {
        if redirect.scheme() != "http"
            || redirect.host_str() != Some("127.0.0.1")
            || redirect.port().is_none()
            || redirect.path() != "/oauth/callback"
            || !clean_url(&redirect)
        {
            return Err(AuthError::OAuth);
        }
        let state = random_url_token()?;
        let verifier = random_url_token()?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut authorization_url = self.authorize.clone();
        authorization_url
            .query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.authorization.registration.id)
            .append_pair("redirect_uri", redirect.as_str())
            .append_pair("state", &state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("resource", self.authorization.resource.as_str());
        if !self.scopes.is_empty() {
            authorization_url
                .query_pairs_mut()
                .append_pair("scope", &scope_list(&self.scopes));
        }
        Ok(Login {
            authorization: &self.authorization,
            authorization_url,
            redirect,
            state,
            verifier,
        })
    }

    pub async fn finish(
        &self,
        login: Login<'_>,
        callback: Url,
        now_ms: u64,
    ) -> Result<Grant, AuthError> {
        if !std::ptr::eq(login.authorization, &raw const self.authorization) {
            return Err(AuthError::OAuth);
        }
        let code = login.check_callback(callback)?;
        let secret = &login.authorization.registration.secret;
        let fields = [
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", login.redirect.as_str()),
            ("code_verifier", &login.verifier),
        ];
        let token = self.exchange(&fields, secret.as_deref()).await?;
        // When scope is omitted, the issuer chooses the initial grant during consent.
        let requested = (!self.scopes.is_empty()).then_some(&self.scopes);
        let oauth = token.into_grant(now_ms, requested, None, None)?;
        Ok(Grant::OAuth(oauth))
    }

    pub(super) async fn refresh(
        &self,
        grant: &OAuthGrant,
        now_ms: u64,
    ) -> Result<OAuthGrant, AuthError> {
        let refresh = grant.refresh.as_deref().ok_or(AuthError::SignInRequired)?;
        let fields = [("grant_type", "refresh_token"), ("refresh_token", refresh)];
        let token = self
            .exchange(
                &fields,
                self.authorization
                    .registration
                    .secret
                    .as_deref()
                    .or(grant.client_secret.as_deref()),
            )
            .await?;
        token.into_grant(
            now_ms,
            Some(&grant.scopes),
            Some(refresh),
            grant.client_secret.clone(),
        )
    }

    async fn exchange(
        &self,
        fields: &[(&str, &str)],
        secret: Option<&str>,
    ) -> Result<TokenReply, AuthError> {
        let mut form = fields.to_vec();
        form.push(("resource", self.authorization.resource.as_str()));
        form.push(("client_id", self.authorization.registration.id.as_str()));
        form.extend(secret.map(|value| ("client_secret", value)));
        let request = self
            .requests
            .post(self.token.clone())
            .form(&form)
            .build()
            .map_err(|_request| AuthError::OAuth)?;
        let reply = self.transport.send(request).await?;
        if reply.status == StatusCode::BAD_REQUEST {
            #[derive(Deserialize)]
            struct Failure {
                error: String,
            }
            if bounded::<Failure>(&reply.body).is_ok_and(|failure| failure.error == "invalid_grant")
            {
                return Err(AuthError::InvalidGrant);
            }
        }
        decode(&reply)
    }

    pub(crate) async fn revoke(&self, grant: Option<&OAuthGrant>) -> Revocation {
        let (Some(url), Some(grant)) = (&self.revoke, grant) else {
            return Revocation::NotSupported;
        };
        let (token, hint) = grant
            .refresh
            .as_deref()
            .map_or((grant.access.as_str(), "access_token"), |refresh| {
                (refresh, "refresh_token")
            });
        let mut fields = vec![
            ("token", token),
            ("token_type_hint", hint),
            ("client_id", &self.authorization.registration.id),
        ];
        fields.extend(
            self.authorization
                .registration
                .secret
                .as_deref()
                .or(grant.client_secret.as_deref())
                .map(|value| ("client_secret", value)),
        );
        let Ok(request) = self.requests.post(url.clone()).form(&fields).build() else {
            return Revocation::Unconfirmed;
        };
        match self.transport.send(request).await {
            Ok(reply) if reply.status == StatusCode::OK => Revocation::Confirmed,
            Ok(_) | Err(_) => Revocation::Unconfirmed,
        }
    }
}

impl Login<'_> {
    #[must_use]
    pub fn authorization_url(&self) -> &Url {
        &self.authorization_url
    }

    fn check_callback(&self, mut callback: Url) -> Result<String, AuthError> {
        let mut parameters = std::collections::BTreeMap::new();
        for (key, value) in callback.query_pairs().into_owned() {
            if parameters.insert(key, value).is_some() {
                return Err(AuthError::OAuth);
            }
        }
        callback.set_query(None);
        let issuer_matches = match parameters.get("iss") {
            Some(value) => value == &self.authorization.issuer,
            None => !self.authorization.requires_iss,
        };
        if callback != self.redirect
            || parameters.get("state") != Some(&self.state)
            || !issuer_matches
            || parameters.contains_key("error")
        {
            return Err(AuthError::OAuth);
        }
        parameters
            .remove("code")
            .filter(|value| !value.is_empty())
            .ok_or(AuthError::OAuth)
    }
}

#[derive(Deserialize)]
struct TokenReply {
    access_token: String,
    token_type: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    scope: Option<String>,
}

impl TokenReply {
    fn into_grant(
        self,
        now_ms: u64,
        allowed: Option<&BTreeSet<String>>,
        previous: Option<&str>,
        client_secret: Option<String>,
    ) -> Result<OAuthGrant, AuthError> {
        let scopes = self.scope.map_or_else(
            || allowed.cloned().unwrap_or_default(),
            |scope| scope.split_ascii_whitespace().map(str::to_owned).collect(),
        );
        if !self.token_type.eq_ignore_ascii_case("bearer")
            || scopes.iter().any(|scope| !valid_scope(scope))
            || allowed.is_some_and(|allowed| !scopes.is_subset(allowed))
            || self.refresh_token.as_ref().is_some_and(String::is_empty)
        {
            return Err(AuthError::OAuth);
        }
        let mut expires_ms = None;
        if let Some(seconds) = self.expires_in {
            expires_ms = Some(
                seconds
                    .checked_mul(1000)
                    .and_then(|ms| now_ms.checked_add(ms))
                    .ok_or(AuthError::OAuth)?,
            );
        }
        Ok(OAuthGrant {
            access: self.access_token,
            refresh: self.refresh_token.or_else(|| previous.map(str::to_owned)),
            expires_ms,
            scopes,
            client_secret,
        })
    }
}

fn https_url(s: &str) -> Result<Url, AuthError> {
    let url = Url::parse(s).map_err(|_url| AuthError::OAuth)?;
    if url.scheme() == "https" && clean_url(&url) && !s.contains('@') && url.host().is_some() {
        Ok(url)
    } else {
        Err(AuthError::OAuth)
    }
}

fn clean_url(url: &Url) -> bool {
    url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

fn issuer_url(issuer: &Url, s: &str) -> Result<Url, AuthError> {
    let url = https_url(s)?;
    if url.origin() != issuer.origin() {
        return Err(AuthError::OAuth);
    }
    Ok(url)
}

async fn discover_issuer_metadata(
    transport: &impl IssuerTransport,
    issuer: &Url,
) -> Result<IssuerMetadata, AuthError> {
    const OPENID: &str = "openid-configuration";
    let path = issuer.path().trim_end_matches('/');
    let appended = (!path.is_empty()).then(|| {
        let mut url = issuer.clone();
        url.set_path(&format!("{path}/.well-known/{OPENID}"));
        url
    });
    let candidates = [
        well_known(issuer, "oauth-authorization-server", path),
        well_known(issuer, OPENID, path),
    ];
    for url in candidates.into_iter().chain(appended) {
        let reply = transport.send(Request::new(Method::GET, url)).await?;
        if reply.status != StatusCode::NOT_FOUND {
            return decode(&reply);
        }
    }
    Err(AuthError::IssuerUnavailable)
}

fn well_known(base: &Url, name: &str, suffix: &str) -> Url {
    let mut url = base.clone();
    let suffix = if suffix == "/" { "" } else { suffix };
    url.set_path(&format!("/.well-known/{name}{suffix}"));
    url.set_query(None);
    url
}

fn valid_scope(scope: &str) -> bool {
    !scope.is_empty()
        && scope
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\\'))
}

fn scope_list(scopes: &BTreeSet<String>) -> String {
    scopes
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ")
}

fn random_url_token() -> Result<String, AuthError> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_random| AuthError::Random)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn decode<T>(reply: &IssuerReply) -> Result<T, AuthError>
where
    T: DeserializeOwned,
{
    if !reply.status.is_success() {
        return Err(AuthError::IssuerUnavailable);
    }
    bounded(&reply.body)
}

fn bounded<T>(bytes: &[u8]) -> Result<T, AuthError>
where
    T: DeserializeOwned,
{
    if bytes.len() > MAX_REPLY {
        return Err(AuthError::OAuth);
    }
    serde_json::from_slice(bytes).map_err(|_json| AuthError::OAuth)
}
