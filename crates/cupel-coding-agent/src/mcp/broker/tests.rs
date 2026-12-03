use std::cell::Cell;
use std::collections::BTreeMap;

use tokio_util::sync::CancellationToken;

use cupel_agent::types::AgentTool as _;
use cupel_core::types::ToolResultContent;

use crate::mcp::McpSession;
use crate::mcp::tests::{FixtureReply, Reply, describe, with_fixture};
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
