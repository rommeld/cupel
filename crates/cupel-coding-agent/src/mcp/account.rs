use std::path::Path;
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Request, Response, Url};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time;

use crate::auth::mcp::{
    AuthError, Binding, ClientRegistration, Grant, HttpIssuer, Method, OAuthClient, Revocation,
    Store,
};
use crate::mcp::{AuthMethod, Registry, Server};

pub enum AccountAction {
    SignIn,
    SetToken(String),
    SignOut,
}

#[derive(Debug, Error)]
pub enum AccountError {
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error("MCP account management is unavailable")]
    Unavailable,
    #[error("the configured MCP bearer-token environment variable is missing or invalid")]
    EnvironmentToken,
    #[error("OAuth sign-in is not configured for this registration")]
    OAuthSetup,
    #[error("MCP registration changed; reload and review it again")]
    Changed,
    #[error("MCP OAuth login did not complete")]
    Callback,
}

pub(super) struct Account {
    home: Box<Path>,
    id: String,
    registration: Server,
    credential: Credential,
}

enum Credential {
    Environment(HeaderValue),
    Stored(Box<StoredAccount>),
}

struct StoredAccount {
    binding: Binding,
    generation: String,
    oauth: Option<OAuthClient<HttpIssuer>>,
    http: HttpIssuer,
}

impl Account {
    pub(super) async fn connect(
        home: &Path,
        id: &str,
        server: &Server,
    ) -> Result<Self, AccountError> {
        Self::connect_with_store(home, id, server, || Store::open(home)).await
    }

    pub(super) async fn connect_with_store<'home>(
        home: &'home Path,
        id: &str,
        server: &Server,
        open_store: impl FnOnce() -> Result<Store<'home>, AuthError>,
    ) -> Result<Self, AccountError> {
        let credential = if let Some(name) = server.bearer_token_env_var() {
            let token = std::env::var(name).map_err(|_missing| AccountError::EnvironmentToken)?;
            let (_, header) = Grant::Static { token }
                .header(&Method::Bearer)
                .map_err(|_invalid| AccountError::EnvironmentToken)?;
            Credential::Environment(header)
        } else {
            let store = open_store()?;
            let binding = binding(&store, id, server)?;
            let generation = store.generation(&binding)?;
            let oauth = if server.auth() == AuthMethod::OAuth {
                Some(discover_saved(&store, server, &binding).await?)
            } else {
                None
            };
            Credential::Stored(Box::new(StoredAccount {
                binding,
                generation,
                oauth,
                http: store.http().clone(),
            }))
        };
        Ok(Self {
            home: home.into(),
            id: id.to_owned(),
            registration: server.clone(),
            credential,
        })
    }

    pub(super) fn current(&self) -> bool {
        match &self.credential {
            Credential::Environment(_) => true,
            Credential::Stored(account) => Store::open_with_http(&self.home, account.http.clone())
                .and_then(|store| store.generation(&account.binding))
                .is_ok_and(|generation| generation == account.generation),
        }
    }

    pub(super) async fn send(
        &self,
        mut request: Request,
        permits: impl Fn() -> bool,
        send: impl AsyncFnOnce(Request) -> Result<Response, AuthError>,
    ) -> Result<Response, AuthError> {
        let current =
            || require_binding(&self.home, &self.id, &self.registration).is_ok() && permits();
        match &self.credential {
            Credential::Environment(header) => {
                if Some(request.url()) != self.registration.url() || !current() {
                    return Err(AuthError::Changed);
                }
                request.headers_mut().insert(AUTHORIZATION, header.clone());
                send(request).await
            }
            Credential::Stored(account) => {
                Store::open_with_http(&self.home, account.http.clone())?
                    .dispatch_response(
                        &account.binding,
                        request,
                        account.oauth.as_ref(),
                        |generation| generation == account.generation && current(),
                    )
                    .await
            }
        }
    }

    pub(super) fn grant_generation(&self) -> Option<&str> {
        match &self.credential {
            Credential::Environment(_) => None,
            Credential::Stored(account) => Some(&account.generation),
        }
    }
}

fn profile(server: &Server) -> &str {
    server.binding_revision.as_deref().unwrap_or("default")
}

fn binding(store: &Store<'_>, id: &str, server: &Server) -> Result<Binding, AccountError> {
    let endpoint = server.url().ok_or(AccountError::Unavailable)?.as_str();
    if server.auth() != AuthMethod::OAuth {
        return Ok(Binding::static_header(
            id,
            endpoint,
            profile(server),
            server.auth(),
        )?);
    }
    let saved = store.saved_binding(id)?;
    let Method::OAuth { issuer, client_id } = &saved.method else {
        return Err(AuthError::Changed.into());
    };
    if saved.registration != id
        || saved.endpoint != endpoint
        || saved.profile != profile(server)
        || server.oauth.as_ref().is_some_and(|settings| {
            settings.issuer.as_ref().is_some_and(|pin| pin != issuer)
                || settings
                    .client_id
                    .as_ref()
                    .is_some_and(|pin| pin != client_id)
        })
    {
        return Err(AuthError::Changed.into());
    }
    Ok(saved)
}

async fn discover_saved(
    store: &Store<'_>,
    server: &Server,
    binding: &Binding,
) -> Result<OAuthClient<HttpIssuer>, AccountError> {
    let Method::OAuth { issuer, client_id } = &binding.method else {
        return Err(AccountError::OAuthSetup);
    };
    Ok(store
        .discover_oauth(
            server.url().ok_or(AccountError::Unavailable)?.as_str(),
            issuer,
            server.oauth.as_ref().map_or_else(
                || ClientRegistration::new(client_id.clone(), None),
                |s| s.registration(client_id),
            ),
            server
                .oauth
                .as_ref()
                .map(|settings| settings.scopes.clone())
                .unwrap_or_default(),
        )
        .await?)
}

fn require_binding(home: &Path, id: &str, server: &Server) -> Result<(), AccountError> {
    let registry = Registry::load(Some(home)).map_err(|_error| AccountError::Changed)?;
    if registry
        .servers
        .get(id)
        .is_some_and(|current| current.same_binding(server))
    {
        Ok(())
    } else {
        Err(AccountError::Changed)
    }
}

pub(super) async fn edit(
    home: &Path,
    id: &str,
    server: &Server,
    action: AccountAction,
) -> Result<&'static str, AccountError> {
    let store = Store::open(home)?;
    require_binding(home, id, server)?;
    let binding = binding(&store, id, server)?;
    match action {
        AccountAction::SignIn => Err(AccountError::OAuthSetup),
        AccountAction::SetToken(token) => {
            store.install(binding, Grant::Static { token })?;
            Ok("MCP token saved")
        }
        AccountAction::SignOut => {
            let revocation = store
                .sign_out(&binding, async |grant| {
                    let Some(grant) = grant else {
                        return Revocation::NotSupported;
                    };
                    match time::timeout(
                        Duration::from_secs(10),
                        discover_saved(&store, server, &binding),
                    )
                    .await
                    {
                        Ok(Ok(oauth)) => oauth.revoke(Some(grant)).await,
                        _ => Revocation::Unconfirmed,
                    }
                })
                .await?;
            Ok(match revocation {
                Revocation::Confirmed => "Signed out of MCP; provider revocation confirmed",
                Revocation::NotSupported | Revocation::Unconfirmed => {
                    "Signed out of MCP locally; provider revocation not confirmed"
                }
            })
        }
    }
}

pub(super) async fn sign_in(
    home: &Path,
    id: &str,
    server: &Server,
    open_browser: impl FnOnce(&str) + Send,
) -> Result<&'static str, AccountError> {
    sign_in_with_store(home, id, server, open_browser, Store::open(home)?).await
}

async fn sign_in_with_store(
    home: &Path,
    id: &str,
    server: &Server,
    open_browser: impl FnOnce(&str) + Send,
    store: Store<'_>,
) -> Result<&'static str, AccountError> {
    require_binding(home, id, server)?;
    if server.auth() != AuthMethod::OAuth {
        return Err(AccountError::OAuthSetup);
    }
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_error| AccountError::Callback)?;
    let address = listener
        .local_addr()
        .map_err(|_error| AccountError::Callback)?;
    let redirect = Url::parse(&format!("http://{address}/oauth/callback"))
        .map_err(|_error| AccountError::Callback)?;
    let settings = server.oauth.as_deref();
    let oauth = store
        .prepare_login(
            server.url().ok_or(AccountError::Unavailable)?.as_str(),
            settings.and_then(|s| s.issuer.as_deref()),
            settings.and_then(|s| s.client_id.as_deref().map(|id| s.registration(id))),
            &redirect,
            settings.map(|s| s.scopes.clone()).unwrap_or_default(),
        )
        .await?;
    let binding = oauth.binding(id, profile(server))?;
    require_binding(home, id, server)?;
    let login = oauth.begin(redirect.clone())?;
    open_browser(login.authorization_url().as_str());
    let (mut stream, callback) = time::timeout(Duration::from_secs(180), async {
        loop {
            let (mut stream, _) = listener
                .accept()
                .await
                .map_err(|_error| AccountError::Callback)?;
            match time::timeout(
                Duration::from_secs(2),
                read_callback(&mut stream, &redirect),
            )
            .await
            {
                Ok(Some(callback)) => return Ok::<_, AccountError>((stream, callback)),
                Ok(None) => {
                    reply(&mut stream, "400 Bad Request", "Not an MCP OAuth callback.").await;
                }
                Err(_idle) => {}
            }
        }
    })
    .await
    .map_err(|_error| AccountError::Callback)??;
    drop(listener);

    let result = async {
        let grant = oauth
            .finish(login, callback, cupel_core::types::now_ms())
            .await?;
        require_binding(home, id, server)?;
        store.install(binding, grant)?;
        Ok::<_, AccountError>(())
    }
    .await;
    match &result {
        Ok(()) => reply(&mut stream, "200 OK", "Signed in. Return to Cupel.").await,
        Err(_) => {
            reply(
                &mut stream,
                "400 Bad Request",
                "MCP sign-in failed. Return to Cupel for details.",
            )
            .await;
        }
    }
    result?;
    Ok("Signed in to MCP")
}

async fn read_callback(stream: &mut TcpStream, redirect: &Url) -> Option<Url> {
    // Read the complete request head before closing the socket; unread headers can cause a TCP reset.
    let mut reader = BufReader::new(stream.take(16 * 1024));
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line).await.ok()?;
    let request = std::str::from_utf8(line.strip_suffix(b"\r\n")?).ok()?;
    let mut fields = request.split_ascii_whitespace();
    let method = fields.next()?;
    let target = fields.next()?;
    let version = fields.next()?;
    let mut callback = None;
    if method == "GET"
        && matches!(version, "HTTP/1.0" | "HTTP/1.1")
        && fields.next().is_none()
        && let Some((path, query)) = target.split_once('?')
        && path == redirect.path()
    {
        let mut url = redirect.clone();
        url.set_query(Some(query));
        callback = Some(url);
    }
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).await.ok()? == 0 {
            return None;
        }
        if line == b"\r\n" {
            return callback;
        }
    }
}

async fn reply(stream: &mut TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = time::timeout(
        Duration::from_secs(1),
        stream.write_all(response.as_bytes()),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt as _;

    use serde_json::json;
    use tokio::sync::oneshot;

    use super::*;

    #[tokio::test]
    async fn oauth_login_survives_an_unrelated_browser_request() {
        const RESOURCE: &str = "https://mcp.example/mcp";
        const ISSUER: &str = "https://mcp.example";
        let home = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        std::fs::write(
            home.path().join("config.toml"),
            format!("[mcp.servers.test]\nurl = '{RESOURCE}'\nauth = 'oauth'\noauth.client_id = 'test-client'\n"),
        )
        .unwrap();
        let registry = Registry::load(Some(home.path())).unwrap();
        let issuer = HttpIssuer::with_send(|request| async move {
            let reply = match request.url().path() {
                "/.well-known/oauth-protected-resource/mcp" => {
                    json!({"resource": RESOURCE, "authorization_servers": [ISSUER]})
                }
                "/.well-known/oauth-authorization-server" => json!({
                    "issuer": ISSUER,
                    "authorization_endpoint": format!("{ISSUER}/authorize"),
                    "token_endpoint": format!("{ISSUER}/token"),
                    "code_challenge_methods_supported": ["S256"],
                    "authorization_response_iss_parameter_supported": true,
                }),
                "/token" => json!({"access_token": "fixture", "token_type": "Bearer"}),
                _ => panic!("unexpected issuer request"),
            };
            Ok(hyper::Response::new(reply.to_string()).into())
        });
        let store = Store::open_with_http(home.path(), issuer).unwrap();
        let (open, opened) = oneshot::channel();
        let sign_in = sign_in_with_store(
            home.path(),
            "test",
            &registry.servers["test"],
            |url| open.send(Url::parse(url).unwrap()).unwrap(),
            store,
        );
        let browser = async {
            let authorize = opened.await.unwrap();
            let params: BTreeMap<_, _> = authorize.query_pairs().collect();
            let mut redirect = Url::parse(&params["redirect_uri"]).unwrap();
            let address = ("127.0.0.1", redirect.port().unwrap());
            let mut noise = TcpStream::connect(address).await.unwrap();
            noise
                .write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();
            let mut rejection = String::new();
            noise.read_to_string(&mut rejection).await.unwrap();
            assert!(rejection.starts_with("HTTP/1.1 400 Bad Request\r\n"));

            redirect
                .query_pairs_mut()
                .append_pair("code", &"a".repeat(3200))
                .append_pair("state", &params["state"])
                .append_pair("iss", ISSUER);
            let mut callback = TcpStream::connect(address)
                .await
                .expect("listener still open");
            callback.write_all(format!(
                "GET /oauth/callback?{} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n",
                redirect.query().unwrap()
            ).as_bytes()).await.unwrap();
            let mut response = String::new();
            callback.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
            assert!(response.ends_with("Signed in. Return to Cupel."));
        };
        let (notice, ()) = time::timeout(Duration::from_secs(5), async {
            tokio::join!(sign_in, browser)
        })
        .await
        .unwrap();
        assert_eq!(notice.unwrap(), "Signed in to MCP");
        assert!(
            Store::open(home.path())
                .unwrap()
                .saved_binding("test")
                .is_ok()
        );
    }
}
