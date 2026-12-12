use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{PermissionsExt as _, symlink};

use reqwest::{Method as HttpMethod, StatusCode, Url};
use serde_json::json;
use tokio::sync::Notify;

use crate::auth::tests::{self, TestHome};

use super::oauth::{ClientRegistration, OAuthClient};
use super::*;

#[cfg(test)]
mod file_process;

impl Store<'_> {
    pub(crate) fn expire_oauth_grant(&self, registration: &str) {
        self.edit_record(registration, |record| {
            let mut record = record.unwrap();
            let Grant::OAuth(grant) = &mut record.grant else {
                panic!("expected an OAuth grant");
            };
            grant.expires_ms = Some(0);
            Ok((Some(record), ()))
        })
        .unwrap();
    }
}

const RESOURCE: &str = "https://mcp.example/api?project_ref=demo&read_only=true";
const RESOURCE_METADATA: &str = "https://mcp.example/.well-known/oauth-protected-resource/api";
const ISSUER: &str = "https://issuer.example/tenant";
const ROOT_ISSUER: &str = "https://issuer.example";
const ROOT_OAUTH: &str = "https://issuer.example/.well-known/oauth-authorization-server";
const ROOT_OPENID: &str = "https://issuer.example/.well-known/openid-configuration";
const PATH_OAUTH: &str = "https://issuer.example/.well-known/oauth-authorization-server/tenant";
const PATH_OPENID_INSERTED: &str = "https://issuer.example/.well-known/openid-configuration/tenant";
const PATH_OPENID_APPENDED: &str = "https://issuer.example/tenant/.well-known/openid-configuration";
const REDIRECT: &str = "http://127.0.0.1:54321/oauth/callback";

#[derive(Default)]
struct FakeIssuer {
    challenge: Cell<String>,
    token_requests: Cell<usize>,
    revocations: Cell<usize>,
    issuer: Option<&'static str>,
    metadata_url: Option<&'static str>,
    metadata_issuer: Option<&'static str>,
    discovery_requests: RefCell<Vec<String>>,
    response_iss_supported: Option<bool>,
    cross_origin_token: bool,
    fail_refresh: Cell<Option<StatusCode>>,
}

impl IssuerTransport for &FakeIssuer {
    fn send(&self, request: Request) -> impl Future<Output = Result<IssuerReply, AuthError>> {
        std::future::ready(Ok(self.handle(&request)))
    }
}

impl FakeIssuer {
    fn issuer(&self) -> &str {
        self.issuer.unwrap_or(ISSUER)
    }

    fn handle(&self, request: &Request) -> IssuerReply {
        let url = request.url();
        assert!(!request.headers().contains_key(AUTHORIZATION));
        assert!(url.query().is_none());
        if request.method() == HttpMethod::GET {
            self.discovery_requests.borrow_mut().push(url.to_string());
            assert!(
                request.body().is_none(),
                "discovery must not send credentials"
            );
        }
        let body = match url.as_str() {
            RESOURCE_METADATA => {
                assert_eq!(request.method(), HttpMethod::GET);
                json!({"resource": RESOURCE, "authorization_servers": [self.issuer()], "scopes_supported": ["read"]})
            }
            ROOT_OAUTH | ROOT_OPENID | PATH_OAUTH | PATH_OPENID_INSERTED | PATH_OPENID_APPENDED => {
                assert_eq!(request.method(), HttpMethod::GET);
                if url.as_str() != self.metadata_url.unwrap_or(PATH_OAUTH) {
                    return IssuerReply {
                        status: StatusCode::NOT_FOUND,
                        body: Vec::new(),
                    };
                }
                let token_host = if self.cross_origin_token {
                    "other.example"
                } else {
                    "issuer.example"
                };
                let mut metadata = json!({"issuer": self.metadata_issuer.unwrap_or(self.issuer()), "authorization_endpoint": "https://issuer.example/authorize",
                    "token_endpoint": format!("https://{token_host}/token"), "revocation_endpoint": "https://issuer.example/revoke", "registration_endpoint": "https://issuer.example/register",
                    "code_challenge_methods_supported": ["S256"], "scopes_supported": ["read", "write"]});
                if let Some(supported) = self.response_iss_supported {
                    metadata["authorization_response_iss_parameter_supported"] = json!(supported);
                }
                metadata
            }
            "https://issuer.example/register" => {
                assert_eq!(request.method(), HttpMethod::POST);
                let info: serde_json::Value =
                    serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
                assert_eq!(info["redirect_uris"], json!([REDIRECT]));
                assert_eq!(info["token_endpoint_auth_method"], "none");
                json!({"client_id":"registered-client", "token_endpoint_auth_method":"none"})
            }
            "https://issuer.example/token" => {
                self.token_requests.update(|count| count + 1);
                let form = form(request);
                match form["client_id"].as_str() {
                    "fixture-client" => {
                        assert_eq!(form["client_secret"], "synthetic-client-secret");
                    }
                    "registered-client" => assert!(!form.contains_key("client_secret")),
                    other => panic!("unexpected client: {other}"),
                }
                assert_eq!(form["resource"], RESOURCE);
                match form["grant_type"].as_str() {
                    "authorization_code" => {
                        assert_eq!(form["redirect_uri"], REDIRECT);
                        assert_eq!(form["code"], "synthetic-code");
                        assert_eq!(
                            URL_SAFE_NO_PAD
                                .encode(Sha256::digest(form["code_verifier"].as_bytes())),
                            self.challenge.take()
                        );
                        json!({"access_token": "access-before", "token_type": "Bearer", "refresh_token": "refresh-before", "scope": "read", "expires_in": 1})
                    }
                    "refresh_token" => {
                        assert_eq!(form["refresh_token"], "refresh-before");
                        if let Some(status) = self.fail_refresh.take() {
                            return IssuerReply { status, body: br#"{"error":"invalid_grant","error_description":"synthetic-client-secret"}"#.to_vec() };
                        }
                        json!({"access_token": "access-after", "token_type": "Bearer", "refresh_token": "refresh-after", "expires_in": 300})
                    }
                    other => panic!("unexpected grant: {other}"),
                }
            }
            "https://issuer.example/revoke" => {
                self.revocations.update(|count| count + 1);
                let form = form(request);
                assert_eq!(form["token"], "refresh-after");
                assert_eq!(form["token_type_hint"], "refresh_token");
                assert_eq!(form["client_secret"], "synthetic-client-secret");
                json!({})
            }
            other => panic!("unexpected issuer request: {other}"),
        };
        IssuerReply {
            status: StatusCode::OK,
            body: serde_json::to_vec(&body).unwrap(),
        }
    }
}

fn form(request: &Request) -> BTreeMap<String, String> {
    assert_eq!(request.method(), HttpMethod::POST);
    let mut url = Url::parse("https://unused.example").unwrap();
    url.set_query(Some(
        std::str::from_utf8(request.body().unwrap().as_bytes().unwrap()).unwrap(),
    ));
    url.query_pairs().into_owned().collect()
}

async fn discover(issuer: &FakeIssuer) -> Result<OAuthClient<&FakeIssuer>, AuthError> {
    OAuthClient::discover(
        issuer,
        RESOURCE,
        issuer.issuer(),
        ClientRegistration::new(
            "fixture-client".to_owned(),
            Some("synthetic-client-secret".to_owned()),
        ),
        BTreeSet::from(["read".to_owned()]),
    )
    .await
}

fn callback(state: &str, issuer: Option<&str>) -> Url {
    let mut callback = Url::parse(REDIRECT).unwrap();
    callback
        .query_pairs_mut()
        .append_pair("code", "synthetic-code")
        .append_pair("state", state);
    if let Some(issuer) = issuer {
        callback.query_pairs_mut().append_pair("iss", issuer);
    }
    callback
}

fn request(url: &str) -> Request {
    Request::new(HttpMethod::POST, Url::parse(url).unwrap())
}

fn authorization(request: Request) -> HeaderValue {
    let header = request.headers()[AUTHORIZATION].clone();
    assert!(header.is_sensitive());
    header
}

fn reply(status: StatusCode) -> ResourceReply {
    ResourceReply {
        status,
        body: b"fixture reply".to_vec(),
    }
}

async fn dispatch_and_observe<T>(
    store: &Store<'_>,
    binding: &Binding,
    request: Request,
    now_ms: impl Fn() -> u64,
    refresh: impl AsyncFnOnce(&OAuthGrant) -> Result<OAuthGrant, AuthError>,
    observe: impl FnOnce(Request) -> T,
) -> Result<T, AuthError> {
    let (transport, mut requests) = mpsc::channel(1);
    let mut dispatch =
        std::pin::pin!(store.dispatch(binding, request, now_ms, refresh, &transport));
    let InFlightRequest {
        request,
        completion,
    } = tokio::select! {
        result = &mut dispatch => return result.and(Err(AuthError::TransportClosed)),
        admitted = requests.recv() => admitted.ok_or(AuthError::TransportClosed)?,
    };
    let observed = observe(request);
    completion
        .send(Ok(reply(StatusCode::OK)))
        .map_err(|_dropped| AuthError::ResponseLost)?;
    dispatch.await?;
    Ok(observed)
}

#[tokio::test]
async fn interactive_discovery_registers_a_public_client_and_pins_its_identity() {
    let fake = FakeIssuer::default();
    let redirect = Url::parse(REDIRECT).unwrap();
    let oauth = OAuthClient::resolve(
        &fake,
        RESOURCE,
        None,
        super::oauth::Registration::Dynamic {
            redirect: &redirect,
        },
        BTreeSet::new(),
    )
    .await
    .unwrap();
    let binding = oauth.binding("tracker", "default").unwrap();
    assert!(
        matches!(binding.method, Method::OAuth { issuer, client_id } if issuer == ISSUER && client_id == "registered-client")
    );
    let login = oauth.begin(redirect).unwrap();
    let params: BTreeMap<_, _> = login.authorization_url().query_pairs().collect();
    assert_eq!(params["client_id"], "registered-client");
    assert!(!params.contains_key("scope"));
    fake.challenge.set(params["code_challenge"].to_string());
    let response = callback(&params["state"], Some(ISSUER));
    let grant = oauth.finish(login, response, 0).await.unwrap();
    assert!(
        matches!(grant, Grant::OAuth(grant) if grant.scopes == BTreeSet::from(["read".to_owned()]))
    );
}

#[tokio::test]
async fn discovery_probes_root_and_path_metadata_in_mcp_order() {
    let cases: &[(&str, &[&str])] = &[
        (ROOT_ISSUER, &[ROOT_OAUTH]),
        (ISSUER, &[PATH_OAUTH]),
        (ROOT_ISSUER, &[ROOT_OAUTH, ROOT_OPENID]),
        (ISSUER, &[PATH_OAUTH, PATH_OPENID_INSERTED]),
        (
            "https://issuer.example/tenant/",
            &[PATH_OAUTH, PATH_OPENID_INSERTED, PATH_OPENID_APPENDED],
        ),
    ];
    for &(issuer, probes) in cases {
        let fake = FakeIssuer {
            issuer: Some(issuer),
            metadata_url: probes.last().copied(),
            ..FakeIssuer::default()
        };
        let client = discover(&fake)
            .await
            .expect("a supported metadata endpoint should be found");
        let binding = client.binding("tracker", "test-profile").unwrap();
        assert!(matches!(binding.method, Method::OAuth { issuer: actual, .. } if actual == issuer));
        let expected: Vec<_> = std::iter::once(RESOURCE_METADATA)
            .chain(probes.iter().copied())
            .collect();
        assert_eq!(
            *fake.discovery_requests.borrow(),
            expected,
            "wrong discovery order for {issuer}"
        );
        assert_eq!(fake.token_requests.get(), 0);
    }
}

#[tokio::test]
async fn discovery_rejects_openid_metadata_for_a_different_issuer() {
    let fake = FakeIssuer {
        issuer: Some(ROOT_ISSUER),
        metadata_url: Some(ROOT_OPENID),
        metadata_issuer: Some("https://issuer.example/"),
        ..FakeIssuer::default()
    };
    assert!(matches!(discover(&fake).await, Err(AuthError::OAuth)));
    assert_eq!(
        *fake.discovery_requests.borrow(),
        [RESOURCE_METADATA, ROOT_OAUTH, ROOT_OPENID]
    );
    assert_eq!(fake.token_requests.get(), 0);
}

#[tokio::test]
async fn callback_obeys_advertised_iss_policy_and_compares_exact_strings() {
    const EXPLICIT_PORT: &str = "https://issuer.example:443/tenant";
    for (issuer, equivalent, advertised) in [
        (ISSUER, EXPLICIT_PORT, Some(true)),
        (ISSUER, EXPLICIT_PORT, Some(false)),
        (ISSUER, EXPLICIT_PORT, None),
        (EXPLICIT_PORT, ISSUER, Some(true)),
    ] {
        let fake = FakeIssuer {
            issuer: Some(issuer),
            response_iss_supported: advertised,
            ..FakeIssuer::default()
        };
        let client = discover(&fake).await.unwrap();
        for (iss, accept) in [
            (Some(equivalent), false),
            (None, advertised != Some(true)),
            (Some(issuer), true),
        ] {
            let login = client.begin(Url::parse(REDIRECT).unwrap()).unwrap();
            let params: BTreeMap<_, _> = login.authorization_url().query_pairs().collect();
            fake.challenge.set(params["code_challenge"].to_string());
            let response = callback(&params["state"], iss);
            let before = fake.token_requests.get();
            let result = client.finish(login, response, 0).await;
            assert_eq!(
                fake.token_requests.get() - before,
                usize::from(accept),
                "wrong exchange count for issuer {issuer}, advertised policy {advertised:?}, and iss {iss:?}"
            );
            if accept {
                assert!(matches!(result, Ok(Grant::OAuth(_))));
            } else {
                assert!(matches!(result, Err(AuthError::OAuth)));
            }
        }
    }
}

#[tokio::test]
async fn another_client_cannot_complete_the_pending_login() {
    let fake = FakeIssuer::default();
    let initiating = discover(&fake).await.unwrap();
    let other = discover(&fake).await.unwrap();
    let login = initiating.begin(Url::parse(REDIRECT).unwrap()).unwrap();
    let params: BTreeMap<_, _> = login.authorization_url().query_pairs().collect();
    fake.challenge.set(params["code_challenge"].to_string());
    let response = callback(&params["state"], Some(ISSUER));
    let result = other.finish(login, response, 0).await;
    assert_eq!(
        fake.token_requests.get(),
        0,
        "another client exchanged the code"
    );
    assert!(matches!(result, Err(AuthError::OAuth)));
}

#[tokio::test]
async fn pkce_restart_refresh_and_sign_out_preserve_provider_namespace() {
    let home = TestHome::new();
    let home = home.path();
    let codex = cupel_core::types::Provider::OPENAI_CODEX;
    let provider = tests::credential_fixture(42);
    for id in [codex, "tracker"] {
        crate::auth::save_credential(Some(home), id, &provider).unwrap();
    }
    let fake = FakeIssuer::default();
    let oauth = discover(&fake).await.unwrap();
    for invalid in ["wrong-state", "wrong-port", "duplicate-code"] {
        let login = oauth.begin(Url::parse(REDIRECT).unwrap()).unwrap();
        let params: BTreeMap<_, _> = login.authorization_url().query_pairs().collect();
        let mut url = callback(&params["state"], Some(ISSUER));
        match invalid {
            "wrong-port" => url.set_port(Some(54322)).unwrap(),
            "duplicate-code" => {
                url.query_pairs_mut().append_pair("code", "again");
            }
            _ => url = callback("wrong", Some(ISSUER)),
        }
        assert!(
            matches!(oauth.finish(login, url, 0).await, Err(AuthError::OAuth)),
            "accepted {invalid}"
        );
    }
    assert_eq!(fake.token_requests.get(), 0);

    let login = oauth.begin(Url::parse(REDIRECT).unwrap()).unwrap();
    let params: BTreeMap<_, _> = login.authorization_url().query_pairs().collect();
    assert_eq!(params["resource"], RESOURCE);
    assert_eq!(params["scope"], "read");
    assert_eq!(params["code_challenge_method"], "S256");
    assert!(!params.contains_key("client_secret"));
    fake.challenge.set(params["code_challenge"].to_string());
    let url = callback(&params["state"], Some(ISSUER));
    let grant = oauth.finish(login, url, 0).await.unwrap();
    assert!(
        matches!(&grant, Grant::OAuth(grant) if grant.client_secret.is_none()),
        "the client secret belongs in the config, not the user grant"
    );
    Store::open(home)
        .unwrap()
        .install(oauth.binding("tracker", "test-profile").unwrap(), grant)
        .unwrap();

    assert_eq!(
        crate::auth::stored_providers(Some(home)),
        BTreeSet::from([codex.to_owned(), "tracker".to_owned()]),
        "upgrading the store must not hide provider logins"
    );
    let stored = crate::auth::credential(Some(home), codex).unwrap();
    assert_eq!(stored, provider);
    let mut rotated_codex = stored.clone();
    rotated_codex.access = "codex-access-2".to_owned();
    rotated_codex.refresh = "codex-refresh-2".to_owned();
    assert_eq!(
        crate::auth::token_after_refresh(Some(home), stored, Ok(rotated_codex.clone()), 42)
            .as_deref(),
        Some("codex-access-2")
    );
    assert_eq!(
        crate::auth::credential(Some(home), codex),
        Some(rotated_codex)
    );
    assert!(crate::auth::delete_credential(Some(home), codex).unwrap());
    assert_eq!(crate::auth::credential(Some(home), codex), None);
    let mut other = provider;
    other.account_id = "unrelated".to_owned();
    crate::auth::save_credential(Some(home), "tracker", &other).unwrap();

    let reopened = Store::open(home).unwrap();
    let binding = oauth.binding("tracker", "test-profile").unwrap();
    let saved = dispatch_and_observe(
        &reopened,
        &binding,
        request(RESOURCE),
        || 500,
        async |_| panic!("valid token refreshed"),
        authorization,
    )
    .await
    .unwrap();
    assert_eq!(saved, "Bearer access-before");

    fake.fail_refresh.set(Some(StatusCode::SERVICE_UNAVAILABLE));
    let unavailable = dispatch_and_observe(
        &reopened,
        &binding,
        request(RESOURCE),
        || 1010,
        async |grant| oauth.refresh(grant, 1010).await,
        |_| panic!("dispatched after refresh failure"),
    )
    .await;
    assert!(matches!(unavailable, Err(AuthError::IssuerUnavailable)));
    let rotated = dispatch_and_observe(
        &reopened,
        &binding,
        request(RESOURCE),
        || 1010,
        async |grant| oauth.refresh(grant, 1010).await,
        authorization,
    )
    .await
    .unwrap();
    assert_eq!(rotated, "Bearer access-after");
    assert_eq!(fake.token_requests.get(), 3);

    let result = reopened
        .sign_out(&binding, async |grant| oauth.revoke(grant).await)
        .await
        .unwrap();
    assert_eq!(result, Revocation::Confirmed);
    assert_eq!(fake.revocations.get(), 1);
    assert!(matches!(
        reopened.load(&binding),
        Err(AuthError::SignInRequired)
    ));
    assert_eq!(crate::auth::credential(Some(home), "tracker"), Some(other));
    assert_eq!(
        crate::auth::stored_providers(Some(home)),
        BTreeSet::from(["tracker".to_owned()])
    );
}

#[tokio::test]
async fn headers_are_specific_to_the_approved_binding_and_destination() {
    let home = TestHome::new();
    let store = Store::open(home.path()).unwrap();
    for (method, name, expected) in [
        (AuthMethod::Bearer, "authorization", "Bearer synthetic-key"),
        (AuthMethod::XApiKey, "x-api-key", "synthetic-key"),
        (
            AuthMethod::AuthorizationApiKey,
            "authorization",
            "ApiKey synthetic-key",
        ),
    ] {
        let binding =
            |id, endpoint, profile| Binding::static_header(id, endpoint, profile, method).unwrap();
        store
            .install(
                binding("tracker", RESOURCE, "a"),
                Grant::Static {
                    token: "synthetic-key".to_owned(),
                },
            )
            .unwrap();
        let grant = &binding("tracker", RESOURCE, "a");
        let header = dispatch_and_observe(
            &store,
            grant,
            request(RESOURCE),
            || 0,
            async |_| panic!("static headers cannot be refreshed"),
            |request| request.headers()[name].clone(),
        )
        .await
        .unwrap();
        assert_eq!(header, expected);
        assert!(header.is_sensitive());
        let other = "https://mcp.example/api?project_ref=other&read_only=true";
        for (binding, target) in [
            (binding("tracker", RESOURCE, "a"), other),
            (binding("tracker", other, "a"), other),
            (binding("tracker", RESOURCE, "b"), RESOURCE),
            (binding("alias", RESOURCE, "a"), RESOURCE),
        ] {
            let error = dispatch_and_observe(
                &store,
                &binding,
                request(target),
                || 0,
                async |_| panic!("static headers cannot be refreshed"),
                |_| panic!("wrong destination or account"),
            )
            .await
            .unwrap_err();
            assert!(matches!(
                error,
                AuthError::Binding | AuthError::Changed | AuthError::SignInRequired
            ));
        }
    }
    let fake = FakeIssuer {
        cross_origin_token: true,
        ..FakeIssuer::default()
    };
    assert!(matches!(discover(&fake).await, Err(AuthError::OAuth)));
}

fn install_static(store: &Store<'_>, registration: &str, profile: &str, token: &str) -> Binding {
    let binding =
        || Binding::static_header(registration, RESOURCE, profile, AuthMethod::Bearer).unwrap();
    store
        .install(
            binding(),
            Grant::Static {
                token: token.to_owned(),
            },
        )
        .unwrap();
    binding()
}

#[tokio::test]
async fn admitted_request_finishes_once_after_sign_out_without_blocking_other_registrations() {
    let home = TestHome::new();
    let store = Store::open(home.path()).unwrap();
    let other_session = Store::open(home.path()).unwrap();
    let approved = install_static(&store, "tracker", "a", "synthetic-key");
    let unrelated = install_static(&store, "other", "a", "unrelated-key");
    let (transport, mut requests) = mpsc::channel(1);
    let mut dispatch = std::pin::pin!(store.dispatch(
        &approved,
        request(RESOURCE),
        || 0,
        async |_| panic!("static headers cannot be refreshed"),
        &transport,
    ));
    assert!(
        futures_util::poll!(&mut dispatch).is_pending(),
        "dispatch returned before transport completion"
    );
    let admitted = requests
        .try_recv()
        .expect("request must already be admitted");
    assert_eq!(authorization(admitted.request), "Bearer synthetic-key");

    let shared_lock = other_session.directory.lock_file("auth.lock").unwrap();
    assert!(
        shared_lock.try_lock().is_ok(),
        "waiting for the response held the credential lock"
    );
    drop(shared_lock);
    other_session
        .sign_out(&approved, async |_| Revocation::NotSupported)
        .await
        .unwrap();

    let mut other = std::pin::pin!(other_session.dispatch(
        &unrelated,
        request(RESOURCE),
        || 0,
        async |_| panic!("static headers cannot be refreshed"),
        &transport,
    ));
    assert!(futures_util::poll!(&mut other).is_pending());
    let other_request = requests.try_recv().expect("unrelated request was blocked");
    assert_eq!(authorization(other_request.request), "Bearer unrelated-key");
    assert!(
        other_request
            .completion
            .send(Ok(reply(StatusCode::OK)))
            .is_ok()
    );
    assert_eq!(other.await.unwrap().body, b"fixture reply");

    assert!(
        admitted
            .completion
            .send(Ok(reply(StatusCode::SERVICE_UNAVAILABLE)))
            .is_ok()
    );
    let result = futures_util::poll!(&mut dispatch);
    assert!(
        matches!(result, std::task::Poll::Ready(Ok(reply)) if reply.status == StatusCode::SERVICE_UNAVAILABLE)
    );
    let next = other_session
        .dispatch(
            &approved,
            request(RESOURCE),
            || 0,
            async |_| panic!("signed-out grant refreshed"),
            &transport,
        )
        .await;
    assert!(matches!(next, Err(AuthError::SignInRequired)));
    assert!(
        matches!(requests.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
        "an admitted request was replayed or the signed-out request was sent"
    );
}

#[tokio::test]
async fn queued_capacity_wait_does_not_admit_a_signed_out_or_rebound_request() {
    let home = TestHome::new();
    let store = Store::open(home.path()).unwrap();
    let other_session = Store::open(home.path()).unwrap();
    for rebind in [false, true] {
        let approved = install_static(&store, "tracker", "a", "synthetic-key");
        let (transport, mut requests) = mpsc::channel(1);
        let occupied = transport.try_reserve().unwrap();
        let mut blocked = std::pin::pin!(store.dispatch(
            &approved,
            request(RESOURCE),
            || 0,
            async |_| panic!("static headers cannot be refreshed"),
            &transport,
        ));
        assert!(
            futures_util::poll!(&mut blocked).is_pending(),
            "request did not wait for transport capacity"
        );
        if rebind {
            install_static(&other_session, "tracker", "b", "replacement-key");
        } else {
            other_session
                .sign_out(&approved, async |_| Revocation::NotSupported)
                .await
                .unwrap();
        }
        drop(occupied);
        let result = futures_util::poll!(&mut blocked);
        assert!(
            matches!(result, std::task::Poll::Ready(Err(AuthError::Changed))),
            "invalidated request reached admission"
        );
        assert!(
            matches!(requests.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
            "invalidated request reached the transport"
        );
    }
}

#[tokio::test]
async fn overlapping_refresh_and_logout_neither_send_nor_restore_a_removed_generation() {
    let home = TestHome::new();
    let login = |binding: Binding, store: &Store<'_>| {
        store
            .install(
                binding,
                Grant::OAuth(OAuthGrant {
                    access: "old".to_owned(),
                    refresh: Some("rotate-me".to_owned()),
                    expires_ms: Some(1),
                    scopes: BTreeSet::new(),
                    client_secret: None,
                }),
            )
            .unwrap();
    };
    let binding = || {
        Binding::new(
            "tracker",
            RESOURCE,
            "a",
            Method::OAuth {
                issuer: ISSUER.to_owned(),
                client_id: "fixture-client".to_owned(),
            },
        )
        .unwrap()
    };
    let store = Store::open(home.path()).unwrap();
    let other_session = Store::open(home.path()).unwrap();
    let approved = binding();
    for logout in [false, true] {
        login(binding(), &store);
        let refreshing = Notify::new();
        let ready = Notify::new();
        let refresh = dispatch_and_observe(
            &store,
            &approved,
            request(RESOURCE),
            || 2,
            async |_| {
                refreshing.notify_one();
                ready.notified().await;
                Ok(OAuthGrant {
                    access: "fresh".to_owned(),
                    refresh: Some("rotated".to_owned()),
                    expires_ms: Some(500),
                    scopes: BTreeSet::new(),
                    client_secret: None,
                })
            },
            authorization,
        );
        let contender = async {
            refreshing.notified().await;
            let waiting = dispatch_and_observe(
                &other_session,
                &approved,
                request(RESOURCE),
                || 2,
                async |_| panic!("a second refresh would rotate the same grant"),
                authorization,
            );
            let mut waiting = std::pin::pin!(waiting);
            assert!(futures_util::poll!(&mut waiting).is_pending());
            if logout {
                assert_eq!(
                    other_session
                        .sign_out(&approved, async |_| Revocation::NotSupported)
                        .await
                        .unwrap(),
                    Revocation::NotSupported
                );
            }
            ready.notify_one();
            waiting.await
        };
        let (refresh, contender) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(refresh, contender)
        })
        .await
        .unwrap();
        if logout {
            assert!(matches!(refresh, Err(AuthError::Changed)));
            assert!(matches!(contender, Err(AuthError::Changed)));
            assert!(matches!(
                store.load(&approved),
                Err(AuthError::SignInRequired)
            ));
        } else {
            assert_eq!(refresh.unwrap(), "Bearer fresh");
            assert_eq!(contender.unwrap(), "Bearer fresh");
            let rejected = dispatch_and_observe(
                &store,
                &approved,
                request(RESOURCE),
                || 501,
                async |_| Err(AuthError::InvalidGrant),
                |_| panic!("revoked grant dispatched"),
            )
            .await;
            assert!(matches!(rejected, Err(AuthError::SignInRequired)));
            assert!(matches!(
                store.load(&approved),
                Err(AuthError::SignInRequired)
            ));
        }
    }
}

#[test]
fn upgrade_never_overwrites_an_unknown_or_denied_store() {
    let home = TestHome::new();
    let home = home.path();
    let store = Store::open(home).unwrap();
    let auth = crate::auth::auth_path(home);
    let binding = || Binding::static_header("tracker", RESOURCE, "a", AuthMethod::Bearer).unwrap();
    let grant = || Grant::Static {
        token: "synthetic-key".to_owned(),
    };

    let target = home.join("outside-auth.json");
    std::fs::write(&target, b"{}").unwrap();
    symlink(&target, home.join("auth.lock")).unwrap();
    assert!(store.install(binding(), grant()).is_err());
    assert!(!auth.exists());
    std::fs::remove_file(home.join("auth.lock")).unwrap();
    symlink(&target, &auth).unwrap();
    assert!(store.install(binding(), grant()).is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"{}");
    std::fs::remove_file(&auth).unwrap();

    for bytes in [
        br#"{"version":17,"providers":{"tracker":{"type":"oauth","access":"a","refresh":"r","expires":42,"accountId":"test"}},"mcp":{}}"#.as_slice(),
        br#"{"version":1,"providers":{},"mcp":{"tracker":false}}"#,
        b"{broken",
    ] {
        std::fs::write(&auth, bytes).unwrap();
        std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(store.install(binding(), grant()).is_err());
        assert!(crate::auth::stored_providers(Some(home)).is_empty());
        let saved = crate::auth::save_credential(Some(home), "tracker", &tests::credential_fixture(42));
        assert!(matches!(saved, Err(SaveError::Malformed { .. })));
        assert_eq!(std::fs::read(&auth).unwrap(), bytes);
    }
    std::fs::write(&auth, b"{}").unwrap();
    std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(store.install(binding(), grant()).is_err());
    assert_eq!(std::fs::read(&auth).unwrap(), b"{}");
}
