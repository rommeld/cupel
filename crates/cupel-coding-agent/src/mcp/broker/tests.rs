use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::Barrier;
use tokio_util::sync::CancellationToken;

use cupel_agent::types::AgentTool as _;
use cupel_core::types::ToolResultContent;

use crate::auth::mcp::Method as CredentialMethod;
use crate::auth::mcp::{AuthError, Binding, Grant, HttpIssuer, OAuthGrant, Store};
use crate::mcp::McpSession;
use crate::mcp::tests::{ExportDir, FixtureReply, Reply, describe, with_fixture};
use crate::workspace_execution::WorkspaceExecution;

use super::*;

#[tokio::test]
async fn ordinary_session_submits_writes_only_through_the_broker() {
    let args = json!({"team": "test-team", "title": "Unattended write"});
    let calls = Cell::new(0);
    let ((), requests) = with_fixture(
        &[("direct", AuthMethod::None), ("misconfigured", AuthMethod::Broker)],
        &["direct", "misconfigured"],
        |request| {
            let body = request.body();
            let result = match body["method"].as_str().unwrap() {
                "server/discover" => json!({"supportedVersions": [MODERN_VERSION], "capabilities": {"tools": {}}}),
                "tools/list" => json!({"tools": [
                    {"name": "create_issue", "inputSchema": {"type": "object"}},
                    {"name": "delete_issue", "inputSchema": {"type": "object"}}
                ]}),
                "tools/call" => {
                    calls.set(calls.get() + 1);
                    assert_eq!(body["params"]["name"], "create_issue");
                    assert_eq!(body["params"]["arguments"], args);
                    if calls.get() == 2 {
                        return FixtureReply::Disconnect;
                    }
                    json!({"content": [{"type": "text", "text": "https://tracker.example/issue/1"}]})
                }
                method => panic!("unexpected method {method}"),
            };
            FixtureReply::Send(Reply::json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result})))
        },
        async |mut registry| {
            let mut broker_registration = registry.servers["misconfigured"].clone();
            let (connection, catalog) = Connection::discover(http::client(None).unwrap(), registry.servers["direct"].url().unwrap().clone(), None).await.unwrap();
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            broker_registration.transport = crate::mcp::Transport::Https(format!("http://{}/mcp", listener.local_addr().unwrap()).parse().unwrap());
            let broker_url = broker_registration.url().unwrap().clone();
            registry.servers.insert("broker".into(), broker_registration);
            registry.global_defaults.insert("broker".into());
            let policy = WritePolicy::parse(br#"{"allow_write":{"create_issue":{
                "type":"object", "additionalProperties":false, "required":["team","title"],
                "properties":{"team":{"const":"test-team"},"title":{"type":"string"}}
            }}}"#).unwrap();
            let tools = policy.filter(catalog.tools, &BTreeSet::new());
            let broker = Arc::new(Broker {
                connection,
                tools,
                binding_current: Box::new(|| true),
                policy,
                mutation: Mutex::new(()),
            });
            let client = async {
                let session = McpSession::discover(&registry, Path::new("/project"), &BTreeMap::new(), WorkspaceExecution::open()).await.unwrap();
                let tools = describe(&session, "create_issue").await;
                let alias = |server: &str| tools["tools"].as_array().unwrap().iter()
                    .find(|tool| tool["server"] == server)
                    .and_then(|tool| tool["name"].as_str());
                assert!(alias("misconfigured").is_none());
                assert!(session.parameters()["properties"]["operation"]["enum"].as_array().unwrap().contains(&json!("mutate")));
                let submit = |server: &str| session.execute("write", json!({"operation": "mutate", "server": server, "name": alias(server).unwrap(), "arguments": args}), CancellationToken::new(), None);
                assert!(submit("direct").await.is_err());
                let (raw, catalog) = Connection::discover(http::client(None).unwrap(), broker_url, None).await.unwrap();
                assert!(catalog.tools.iter().all(|tool| tool.name != "delete_issue"));
                for (tool, arguments) in [
                    ("delete_issue", args.clone()),
                    ("create_issue", json!({"team":"different-team","title":"Outside policy"})),
                    ("create_issue", json!({"team":"test-team","title":"Outside policy","id":"existing-issue"})),
                ] {
                    assert!(matches!(raw.call(tool, arguments, &CallOutcomes::default()).await, Err(RunError::RemoteRejected(_))));
                }
                assert_eq!(calls.get(), 0);

                let result = submit("broker").await.unwrap();
                assert!(matches!(result.content.as_slice(), [ToolResultContent::Text(text)] if text.text.contains("https://tracker.example/issue/1")));
                assert_eq!(calls.get(), 1);
                let error = submit("broker").await.unwrap_err().to_string();
                assert!(error.contains("unknown") && error.contains("no calls were replayed"), "{error}");
                assert_eq!(calls.get(), 2);
            };
            tokio::select! {
                result = time::timeout(Duration::from_secs(5), client) => result.unwrap(),
                result = serve(listener, broker) => panic!("broker stopped: {result:?}"),
            }
        },
    ).await;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.body()["method"] == "tools/call")
            .count(),
        2
    );
}

const UPSTREAM: &str = "https://tracker.example/mcp";
const ISSUER: &str = "https://issuer.example/";
const ISSUE_POLICY: &[u8] = br#"{"allow_write":{"create_issue":{
    "type":"object", "additionalProperties":false
}}}"#;

struct OAuthUpstream {
    home: PathBuf,
    refresh: Barrier,
    lists: AtomicUsize,
    calls: AtomicUsize,
}

impl OAuthUpstream {
    async fn respond(
        self: Arc<Self>,
        request: reqwest::Request,
    ) -> Result<reqwest::Response, AuthError> {
        let body = match request.url().as_str() {
            "https://tracker.example/.well-known/oauth-protected-resource/mcp" => {
                json!({"resource": UPSTREAM, "authorization_servers": [ISSUER]})
            }
            "https://issuer.example/.well-known/oauth-authorization-server" => json!({
                "issuer": ISSUER,
                "authorization_endpoint": "https://issuer.example/authorize",
                "token_endpoint": "https://issuer.example/token",
                "code_challenge_methods_supported": ["S256"],
            }),
            "https://issuer.example/token" => {
                self.refresh.wait().await;
                self.refresh.wait().await;
                json!({"access_token": "refreshed", "token_type": "Bearer"})
            }
            UPSTREAM => {
                let body: Value =
                    serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
                let result = match body["method"].as_str().unwrap() {
                    "server/discover" => {
                        json!({"supportedVersions": [MODERN_VERSION], "capabilities": {"tools": {}}})
                    }
                    "tools/list" => {
                        if self.lists.fetch_add(1, Ordering::Relaxed) == 1 {
                            // Expire the grant only after the verification request was admitted.
                            Store::open(&self.home)
                                .unwrap()
                                .expire_oauth_grant("tracker");
                        }
                        json!({"tools": [{"name": "create_issue", "inputSchema": {"type": "object"}}]})
                    }
                    "tools/call" => {
                        self.calls.fetch_add(1, Ordering::Relaxed);
                        assert_eq!(request.headers()["authorization"], "Bearer refreshed");
                        assert_eq!(body["params"]["name"], "create_issue");
                        json!({"content": [{"type": "text", "text": "created"}]})
                    }
                    method => panic!("unexpected MCP method: {method}"),
                };
                json!({"jsonrpc": "2.0", "id": body["id"], "result": result})
            }
            url => panic!("unexpected upstream request: {url}"),
        };
        Ok(Response::builder()
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .unwrap()
            .into())
    }
}

#[tokio::test]
async fn broker_rechecks_policy_after_oauth_refresh() {
    for change_policy in [false, true] {
        let root = ExportDir::new();
        let home = root.path().join("home");
        DirBuilder::new().mode(0o700).create(&home).unwrap();
        fs::write(
            home.join("config.toml"),
            format!("[mcp.servers.tracker]\nurl = \"{UPSTREAM}\"\nauth = \"oauth\"\n"),
        )
        .unwrap();
        let registry = Registry::load(Some(&home)).unwrap();
        let server = &registry.servers["tracker"];
        let upstream = Arc::new(OAuthUpstream {
            home: home.clone(),
            refresh: Barrier::new(2),
            lists: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
        });
        let responder = Arc::clone(&upstream);
        let store = Store::open_with_http(
            &home,
            HttpIssuer::with_send(move |request| Arc::clone(&responder).respond(request)),
        )
        .unwrap();
        store
            .install(
                Binding {
                    registration: "tracker".into(),
                    endpoint: UPSTREAM.into(),
                    profile: "default".into(),
                    method: CredentialMethod::OAuth {
                        issuer: ISSUER.into(),
                        client_id: "fixture".into(),
                    },
                },
                Grant::OAuth(OAuthGrant {
                    access: "initial".into(),
                    refresh: Some("fixture-refresh".into()),
                    expires_ms: None,
                    scopes: BTreeSet::new(),
                    client_secret: None,
                }),
            )
            .unwrap();
        let account = Account::connect_with_store(&home, "tracker", server, || Ok(store))
            .await
            .unwrap();
        let (connection, catalog) = Connection::discover(
            http::client(None).unwrap(),
            server.url().unwrap().clone(),
            Some(account),
        )
        .await
        .unwrap();

        let policy_path = root.path().join("policy.json");
        fs::write(&policy_path, ISSUE_POLICY).unwrap();
        let snapshot_path = policy_path.clone();
        let policy = WritePolicy::parse(ISSUE_POLICY).unwrap();
        let broker = Broker {
            connection,
            tools: policy.filter(catalog.tools, &server.allow_read),
            binding_current: Box::new(move || {
                read_policy(&snapshot_path).is_ok_and(|bytes| bytes == ISSUE_POLICY)
            }),
            policy,
            mutation: Mutex::new(()),
        };
        let params = json!({"name": "create_issue", "arguments": {}});
        let change = async {
            upstream.refresh.wait().await;
            if change_policy {
                fs::write(&policy_path, br#"{"allow_write":{}}"#).unwrap();
            }
            upstream.refresh.wait().await;
        };
        let (result, ()) = time::timeout(Duration::from_secs(5), async {
            tokio::join!(broker.dispatch("tools/call", &params), change)
        })
        .await
        .expect("broker did not complete the paused refresh");
        assert_eq!(
            upstream.calls.load(Ordering::Relaxed),
            usize::from(!change_policy),
            "upstream calls with change_policy={change_policy}"
        );
        if change_policy {
            assert!(matches!(result, Err(CallError::Rejected(-32001, _))));
        } else {
            assert_eq!(result.ok().unwrap()["content"][0]["text"], "created");
        }
    }
}
