use std::path::Path;
use std::time::Duration;

use reqwest::{Request, Response, Url};
use thiserror::Error;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time;

use crate::auth::mcp::{
    AuthError, Binding, ClientRegistration, Grant, HttpIssuer, Method, OAuthClient, Revocation,
    Store,
};
use crate::mcp::{AuthMethod, Registry, Server};
use crate::workspace_execution::WorkspaceExecution;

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
    #[error("configure an approved OAuth issuer and public client ID for this registration")]
    OAuthSetup,
    #[error("MCP registration changed; reload and review it again")]
    Changed,
    #[error("MCP OAuth login did not complete")]
    Callback,
}

pub(super) struct Account {
    home: Box<Path>,
    workspace: WorkspaceExecution,
    binding: Binding,
    registration: Server,
    generation: String,
    oauth: Option<OAuthClient<HttpIssuer>>,
}

impl Account {
    pub(super) async fn connect(
        home: &Path,
        workspace: WorkspaceExecution,
        id: &str,
        server: &Server,
    ) -> Result<Self, AccountError> {
        let store = Store::open(home, workspace)?;
        let binding = binding(id, server)?;
        let generation = store.generation(&binding)?;
        let oauth = if server.auth() == AuthMethod::OAuth {
            Some(discover_oauth(&store, server).await?)
        } else {
            None
        };
        Ok(Self {
            home: home.into(),
            workspace,
            binding,
            registration: server.clone(),
            generation,
            oauth,
        })
    }

    pub(super) fn current(&self) -> bool {
        Store::open(&self.home, self.workspace)
            .and_then(|store| store.generation(&self.binding))
            .is_ok_and(|generation| generation == self.generation)
    }

    pub(super) async fn send(&self, request: Request) -> Result<Response, AuthError> {
        Store::open(&self.home, self.workspace)?
            .dispatch_response(&self.binding, request, self.oauth.as_ref(), |generation| {
                generation == self.generation
                    && require_binding(&self.home, &self.binding.registration, &self.registration)
                        .is_ok()
            })
            .await
    }
}

fn profile(server: &Server) -> &str {
    server.binding_revision.as_deref().unwrap_or("default")
}

fn binding(id: &str, server: &Server) -> Result<Binding, AccountError> {
    if server.auth() != AuthMethod::OAuth {
        return Ok(Binding::static_header(
            id,
            server.url().as_str(),
            profile(server),
            server.auth(),
        )?);
    }
    let settings = server.oauth.as_ref().ok_or(AccountError::OAuthSetup)?;
    Ok(Binding {
        registration: id.to_owned(),
        endpoint: server.url().to_string(),
        profile: profile(server).to_owned(),
        method: Method::OAuth {
            issuer: settings.issuer.clone(),
            client_id: settings.client_id.clone(),
        },
    })
}

async fn discover_oauth(
    store: &Store<'_>,
    server: &Server,
) -> Result<OAuthClient<HttpIssuer>, AccountError> {
    let settings = server.oauth.as_ref().ok_or(AccountError::OAuthSetup)?;
    Ok(store
        .discover_oauth(
            server.url().as_str(),
            &settings.issuer,
            ClientRegistration::new(settings.client_id.clone(), None),
            settings.scopes.clone(),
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
    workspace: WorkspaceExecution,
    id: &str,
    server: &Server,
    action: AccountAction,
) -> Result<&'static str, AccountError> {
    let store = Store::open(home, workspace)?;
    require_binding(home, id, server)?;
    let binding = binding(id, server)?;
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
                    match time::timeout(Duration::from_secs(10), discover_oauth(&store, server))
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
    workspace: WorkspaceExecution,
    id: &str,
    server: &Server,
    open_browser: impl FnOnce(&str) + Send,
) -> Result<&'static str, AccountError> {
    let store = Store::open(home, workspace)?;
    require_binding(home, id, server)?;
    let oauth = discover_oauth(&store, server).await?;
    let binding = oauth.binding(id, profile(server))?;
    if binding != self::binding(id, server)? {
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
    let login = oauth.begin(redirect.clone())?;
    open_browser(login.authorization_url().as_str());
    let grant = time::timeout(Duration::from_secs(180), async {
        let (mut stream, _) = listener.accept().await.map_err(|_error| AccountError::Callback)?;
        let callback = read_callback(&mut stream, redirect).await?;
        let grant = oauth.finish(login, callback, cupel_core::types::now_ms()).await?;
        require_binding(home, id, server)?;
        store.install(binding, grant)?;
        let _ = time::timeout(Duration::from_secs(1), stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nSigned in. Return to Cupel.")).await;
        Ok::<_, AccountError>(())
    }).await.map_err(|_error| AccountError::Callback)?;
    grant?;
    Ok("Signed in to MCP")
}

async fn read_callback(
    stream: &mut tokio::net::TcpStream,
    mut redirect: Url,
) -> Result<Url, AccountError> {
    let mut line = Vec::new();
    while line.len() < 8192 {
        let byte = stream
            .read_u8()
            .await
            .map_err(|_error| AccountError::Callback)?;
        if byte == b'\n' {
            break;
        }
        line.push(byte);
    }
    let text = std::str::from_utf8(&line).map_err(|_error| AccountError::Callback)?;
    let mut words = text.split_ascii_whitespace();
    if words.next() != Some("GET") {
        return Err(AccountError::Callback);
    }
    let target = words.next().ok_or(AccountError::Callback)?;
    let query = target
        .strip_prefix("/oauth/callback?")
        .ok_or(AccountError::Callback)?;
    redirect.set_query(Some(query));
    Ok(redirect)
}
