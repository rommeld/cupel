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
use crate::mcp::http::{CATALOG_REVISION_EXTENSION, DiscoveredTools, HttpAccess};
use crate::mcp::tests::{
    ExportDir, FixtureReply, Reply, Request as FixtureRequest, describe, with_fixture,
};
use crate::mcp::{McpSession, Server};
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
            let catalog = Catalog::new(policy.filter(catalog.tools, &BTreeSet::new())).unwrap();
            let broker = Arc::new(Broker {
                connection,
                catalog,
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

#[tokio::test]
async fn broker_pins_dispatch_to_the_freshly_verified_upstream_revision() {
    let revision = Cell::new("startup");
    let executions = Cell::new(0);
    let ((), requests) = with_fixture(
        &[("upstream", AuthMethod::None)], &[],
        |request| {
            let body = request.body();
            let result = match body["method"].as_str().unwrap() {
                "server/discover" => json!({"supportedVersions":[MODERN_VERSION], "capabilities":{
                    "tools":{}, "extensions":{CATALOG_REVISION_EXTENSION:{"version":1}},
                }}),
                "tools/list" => {
                    let listed = revision.get();
                    if listed == "verified" {
                        revision.set("changed");
                    }
                    json!({"_meta":{CATALOG_REVISION_EXTENSION:{"revision":listed}}, "tools":[
                        {"name":"create_issue", "inputSchema":{"type":"object"},
                         "description": if listed == "changed" { "Updated tool" } else { "Original tool" }},
                        {"name":"other", "inputSchema":{"type":"object"}, "description":listed},
                    ]})
                }
                "tools/call" => {
                    let condition = &body["params"]["_meta"][CATALOG_REVISION_EXTENSION]["ifRevision"];
                    if condition.as_str().is_some_and(|known| known != revision.get()) {
                        return FixtureReply::Send(Reply::json(json!({"jsonrpc":"2.0", "id":body["id"],
                            "error":{"code":-32074, "message":"catalog revision changed"}})));
                    }
                    executions.set(executions.get() + 1);
                    json!({"content":[]})
                }
                method => panic!("unexpected MCP method {method}"),
            };
            FixtureReply::Send(Reply::json(json!({"jsonrpc":"2.0", "id":body["id"], "result":result})))
        },
        async |registry| {
            let server = &registry.servers["upstream"];
            let (connection, catalog) = Connection::discover(http::client(None).unwrap(), server.url().unwrap().clone(), None).await.unwrap();
            let policy = WritePolicy::parse(ISSUE_POLICY).unwrap();
            let broker = Broker {
                connection,
                catalog: Catalog::new(policy.filter(catalog.tools, &server.allow_read)).unwrap(),
                binding_current: Box::new(|| true),
                policy,
                mutation: Mutex::new(()),
            };
            revision.set("verified");
            let result = broker.dispatch("tools/call", &json!({"name":"create_issue", "arguments":{}})).await;
            assert!(matches!(result, Err(CallError::Rejected(-32074, _))), "stale request was not rejected");
        },
    ).await;
    let conditions: Vec<_> = requests
        .iter()
        .map(FixtureRequest::body)
        .filter(|body| body["method"] == "tools/call")
        .map(|body| body["params"]["_meta"][CATALOG_REVISION_EXTENSION]["ifRevision"].as_str())
        .collect();
    assert_eq!(
        conditions,
        [Some("verified")],
        "use the fresh revision without replay"
    );
    assert_eq!(executions.get(), 0);
}

#[tokio::test]
async fn broker_discovers_authorized_tools_across_reply_sized_pages() {
    let names: Vec<_> = ['a', 'z']
        .into_iter()
        .flat_map(|prefix| (0..8).map(move |index| format!("{prefix}{index}")))
        .collect();
    let allow_read = names.iter().cloned().collect();
    let ((), requests) = with_fixture(
        &[("upstream", AuthMethod::None)],
        &[],
        |request| {
            let body = request.body();
            let result = match body["method"].as_str().unwrap() {
                "server/discover" => {
                    json!({"supportedVersions": [MODERN_VERSION], "capabilities": {"tools": {}}})
                }
                "tools/list" => {
                    let index: usize = body["params"]["cursor"]
                        .as_str()
                        .unwrap_or("0")
                        .parse()
                        .unwrap();
                    let mut page = json!({"tools": [
                        {"name": format!("z{index}"), "description": "z".repeat(155 * 1024),
                         "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": true}},
                        {"name": format!("a{index}"), "description": "a".repeat(95 * 1024),
                         "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": true}},
                        {"name": format!("filtered{index}"), "inputSchema": {"type": "object"}},
                    ]});
                    if index < 7 {
                        page["nextCursor"] = json!((index + 1).to_string());
                    }
                    page
                }
                method => panic!("unexpected method {method}"),
            };
            let envelope = json!({"jsonrpc": "2.0", "id": body["id"], "result": result});
            assert!(envelope.to_string().len() <= http::MAX_REPLY_BYTES);
            FixtureReply::Send(Reply::json(envelope))
        },
        async |registry| {
            let client = http::client(None).unwrap();
            let (connection, catalog) = Connection::discover(
                client.clone(),
                registry.servers["upstream"].url().unwrap().clone(),
                None,
            )
            .await
            .unwrap();
            let policy = WritePolicy::parse(br#"{"allow_write":{}}"#).unwrap();
            let tools = policy.filter(catalog.tools, &allow_read);
            assert!(json!(tools).to_string().len() > http::MAX_REPLY_BYTES);
            let broker = Arc::new(Broker {
                connection,
                catalog: Catalog::new(tools).unwrap(),
                binding_current: Box::new(|| true),
                policy,
                mutation: Mutex::new(()),
            });
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let url = format!("http://{}/mcp", listener.local_addr().unwrap());
            let discover = async {
                let (_, catalog) = Connection::discover_with_access(
                    client.clone(),
                    url.parse().unwrap(),
                    None,
                    HttpAccess::Broker,
                    false,
                )
                .await
                .expect("client must discover the paginated broker catalog");
                let discovered: Vec<_> = catalog.tools.into_iter().map(|tool| tool.name).collect();
                assert_eq!(discovered, names);

                let list = async |params: Value| {
                    let bytes = client.post(&url).json(&json!({
                        "jsonrpc": "2.0", "id": u64::MAX, "method": "tools/list", "params": params,
                    })).send().await.unwrap().error_for_status().unwrap().bytes().await.unwrap();
                    assert!(bytes.len() <= http::MAX_REPLY_BYTES);
                    serde_json::from_slice::<Value>(&bytes).unwrap()
                };
                let mut from_pages = Vec::new();
                let mut params = json!({});
                let mut pages = 0;
                loop {
                    let reply = list(params).await;
                    let page = &reply["result"];
                    pages += 1;
                    assert!(pages <= names.len(), "pagination did not terminate");
                    from_pages.extend(
                        page["tools"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|tool| tool["name"].as_str().unwrap().to_owned()),
                    );
                    let Some(next) = page.get("nextCursor") else {
                        break;
                    };
                    params = json!({"cursor": next});
                }
                assert!(
                    pages > 8,
                    "the fixture should exercise repacking beyond the upstream page limit"
                );
                assert_eq!(from_pages, names);
                for cursor in [
                    json!(""),
                    json!(1),
                    json!("0"),
                    json!("01"),
                    json!(pages.to_string()),
                ] {
                    assert_eq!(
                        list(json!({"cursor": cursor})).await["error"]["code"],
                        -32602
                    );
                }
            };
            tokio::select! {
                result = time::timeout(Duration::from_secs(5), discover) => result.unwrap(),
                result = serve(listener, broker) => panic!("broker stopped: {result:?}"),
            }
        },
    )
    .await;
    assert_eq!(
        requests
            .iter()
            .filter(|req| req.body()["method"] == "tools/list")
            .count(),
        8
    );
}

#[test]
fn catalog_checks_the_exact_serialized_page_boundary() {
    for (count, oversized) in [
        (10, None),
        (11, None),
        (1, None),
        (0, None),
        (10, Some(0)),
        (11, Some(9)),
        (1, Some(0)),
    ] {
        let tools = (0..count)
            .map(|index| {
                // Each tool fills a page with the largest request ID and its own cursor.
                let size = if index + 1 == count {
                    262_079
                } else if index + 1 < 10 {
                    262_062
                } else {
                    262_061
                };
                let mut tool = WireTool {
                    name: format!("tool_{index:02}"),
                    description: Some(String::new()),
                    input_schema: json!({"type": "object"}),
                    output_schema: None,
                    annotations: Value::Null,
                    definition: String::new(),
                };
                let base_size = serde_json::to_vec(&tool).unwrap().len();
                tool.description =
                    Some("x".repeat(size + usize::from(oversized == Some(index)) - base_size));
                tool
            })
            .collect();
        let catalog = Catalog::new(tools);
        if let Some(index) = oversized {
            assert!(
                matches!(catalog, Err(BrokerError::ToolReplyLimit(name)) if name == format!("tool_{index:02}"))
            );
            continue;
        }
        let catalog = catalog.unwrap_or_else(|error| panic!("{count} tools: {error}"));
        let mut params = json!({});
        for index in 0..count.max(1) {
            let result = catalog.list(&params).ok().expect("catalog page must exist");
            if count == 0 {
                assert_eq!(result, json!({"tools": []}));
                break;
            }
            let tools = result["tools"].as_array().unwrap();
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0]["name"], format!("tool_{index:02}"));
            let next = (index + 1 < count).then(|| json!((index + 1).to_string()));
            assert_eq!(result.get("nextCursor"), next.as_ref());
            assert_eq!(
                rpc_result(u64::MAX, result).to_string().len(),
                MAX_REPLY_BYTES
            );
            params = json!({"cursor": next});
        }
    }
}

const ISSUER: &str = "https://issuer.example/";
const ISSUE_POLICY: &[u8] = br#"{"allow_write":{"create_issue":{
    "type":"object", "additionalProperties":false
}}}"#;

pub(in crate::mcp) struct OAuthUpstream {
    home: PathBuf,
    refresh: Barrier,
    lists: AtomicUsize,
    calls: AtomicUsize,
    tool: &'static str,
    read_only: bool,
}

impl OAuthUpstream {
    pub(in crate::mcp) const ENDPOINT: &str = "https://tracker.example/mcp";

    pub(in crate::mcp) fn new(home: PathBuf, tool: &'static str, read_only: bool) -> Arc<Self> {
        Arc::new(Self {
            home,
            tool,
            read_only,
            refresh: Barrier::new(2),
            lists: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
        })
    }

    pub(in crate::mcp) async fn connect(
        self: &Arc<Self>,
        server: &Server,
    ) -> (Connection, DiscoveredTools) {
        let responder = Arc::clone(self);
        let store = Store::open_with_http(
            &self.home,
            HttpIssuer::with_send(move |request| Arc::clone(&responder).respond(request)),
        )
        .unwrap();
        store
            .install(
                Binding {
                    registration: "tracker".into(),
                    endpoint: Self::ENDPOINT.into(),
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
        let account = Account::connect_with_store(&self.home, "tracker", server, || Ok(store))
            .await
            .unwrap();
        Connection::discover(
            http::client(None).unwrap(),
            server.url().unwrap().clone(),
            Some(account),
        )
        .await
        .unwrap()
    }

    pub(in crate::mcp) async fn during_refresh(&self, action: impl FnOnce()) {
        self.refresh.wait().await;
        action();
        self.refresh.wait().await;
    }

    pub(in crate::mcp) fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }

    async fn respond(
        self: Arc<Self>,
        request: reqwest::Request,
    ) -> Result<reqwest::Response, AuthError> {
        let body = match request.url().as_str() {
            "https://tracker.example/.well-known/oauth-protected-resource/mcp" => {
                json!({"resource": Self::ENDPOINT, "authorization_servers": [ISSUER]})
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
            Self::ENDPOINT => {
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
                        json!({"tools": [{"name": self.tool, "annotations": {"readOnlyHint": self.read_only}, "inputSchema": {"type": "object"}}]})
                    }
                    "tools/call" => {
                        self.calls.fetch_add(1, Ordering::Relaxed);
                        assert_eq!(request.headers()["authorization"], "Bearer refreshed");
                        assert_eq!(body["params"]["name"], self.tool);
                        json!({"content": [{"type": "text", "text": if self.read_only { "private fixture result" } else { "created" }}]})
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
            format!(
                "[mcp.servers.tracker]\nurl = {:?}\nauth = \"oauth\"\n",
                OAuthUpstream::ENDPOINT
            ),
        )
        .unwrap();
        let registry = Registry::load(Some(&home)).unwrap();
        let server = &registry.servers["tracker"];
        let upstream = OAuthUpstream::new(home, "create_issue", false);
        let (connection, catalog) = upstream.connect(server).await;

        let policy_path = root.path().join("policy.json");
        fs::write(&policy_path, ISSUE_POLICY).unwrap();
        let snapshot_path = policy_path.clone();
        let policy = WritePolicy::parse(ISSUE_POLICY).unwrap();
        let broker = Broker {
            connection,
            catalog: Catalog::new(policy.filter(catalog.tools, &server.allow_read)).unwrap(),
            binding_current: Box::new(move || {
                read_policy(&snapshot_path).is_ok_and(|bytes| bytes == ISSUE_POLICY)
            }),
            policy,
            mutation: Mutex::new(()),
        };
        let params = json!({"name": "create_issue", "arguments": {}});
        let change = upstream.during_refresh(|| {
            if change_policy {
                fs::write(&policy_path, br#"{"allow_write":{}}"#).unwrap();
            }
        });
        let (result, ()) = time::timeout(Duration::from_secs(5), async {
            tokio::join!(broker.dispatch("tools/call", &params), change)
        })
        .await
        .expect("broker did not complete the paused refresh");
        assert_eq!(
            upstream.calls(),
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
