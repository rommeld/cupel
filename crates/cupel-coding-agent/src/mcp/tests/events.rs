//! Wire fixtures for ext-events revision 537c03d0815f422ce2b347651185164d53abbd32.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time;

use crate::mcp::events::{DeliveryMode, EXTENSION, EventCatalog, EventError, EventType};
use crate::mcp::http::Connection;
use crate::mcp::session::event_poll::EventPolls;
use crate::mcp::tests::{ExportDir, FixtureReply, Reply, Request, with_fixture};
use crate::mcp::{
    AuthMethod, EventSubscriptionEdit, McpSession, PluginConfig, Plugins, SessionOverrides,
};
use crate::project_trust::{self, ProjectTrust};
use crate::workspace_execution::WorkspaceExecution;

fn reply(request: &Request, result: Value) -> FixtureReply {
    FixtureReply::Send(Reply::json(
        json!({"jsonrpc":"2.0", "id":request.body()["id"], "result":result}),
    ))
}

#[tokio::test]
async fn filtered_poll_persists_watermarks_and_deduplicates_after_restart() {
    let remote_step = Cell::new(0);
    let root = ExportDir::new();
    let home = root.path().join("home");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&home)
        .unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    project_trust::save(&home, &project, ProjectTrust::Trusted).unwrap();

    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        let body = request.body();
        reply(request, match body["method"].as_str().unwrap() {
            "server/discover" => json!({"supportedVersions":["2026-07-28"], "capabilities":{"extensions":{EXTENSION:{}}}}),
            "events/list" => json!({"resultType":"complete", "events":[{
                "name":"release.世界", "delivery":["poll"],
                "inputSchema":{"type":"object", "required":["region"], "properties":{"region":{"type":"string", "x-mcp-header":"Region"}}},
                "payloadSchema":{"type":"object", "required":["status"], "properties":{"status":{"const":"ready"}}}
            }]}),
            "events/poll" => {
                assert_eq!(request.headers["mcp-name"], "=?base64?cmVsZWFzZS7kuJbnlYw=?=");
                assert_eq!(request.headers["mcp-param-region"], "=?base64?IGV1IA==?=");
                assert_eq!(body["params"]["arguments"], json!({"region":" eu "}));
                assert_eq!(body["params"]["maxAgeMs"], 300_000);
                let event = json!({"eventId":"one", "name":"release.世界", "timestamp":"2026-02-19T15:30:00Z", "data":{"status":"ready"}});
                let step = remote_step.get();
                remote_step.set(step + 1);
                match step {
                    0 => {
                        assert!(body["params"]["cursor"].is_null());
                        json!({"resultType":"complete", "events":[], "cursor":"quiet", "hasMore":true, "truncated":false, "nextPollMs":60_000})
                    }
                    1 => {
                        assert_eq!(body["params"]["cursor"], "quiet");
                        json!({"resultType":"complete", "events":[event], "cursor":"checkpoint", "hasMore":false, "truncated":false, "nextPollMs":60_000})
                    }
                    2 => {
                        assert_eq!(body["params"]["cursor"], "checkpoint");
                        json!({"resultType":"complete", "events":[event], "cursor":"fresh", "hasMore":false, "truncated":true, "nextPollMs":60_000})
                    }
                    _ => panic!("unexpected poll after deletion"),
                }
            }
            method => panic!("unexpected MCP method: {method}"),
        })
    }, async |mut registry| {
        registry.servers.get_mut("tracker").unwrap().events = true;
        let open = async || {
            let mut session = McpSession::connect(PluginConfig {
                registry: registry.clone(), project: project.clone(), home: Some(home.clone()),
                project_settings: None, overrides: SessionOverrides::default(),
            }, WorkspaceExecution::open()).await.unwrap();
            let registry = registry.clone();
            session.track_registry(move || Ok(registry.clone()));
            (EventPolls(&session).event_store().unwrap(), Plugins::new(session))
        };

        let (store, plugins) = open().await;
        let event = "release.世界";
        assert!(matches!(plugins.review_event_poll("tracker", event, json!({})).await, Err(EventError::Arguments)));
        let args = json!({"region":" eu "});
        drop(plugins.review_event_poll("tracker", event, args.clone()).await.unwrap());
        assert!(plugins.event_subscriptions().unwrap().is_empty());
        let approved = plugins.review_event_poll("tracker", event, args).await.unwrap();
        plugins.save_event_poll(approved).unwrap();

        // A second process cannot become owner while the lock is held.
        let lock = store.try_own().unwrap().unwrap();
        assert!(store.try_own().unwrap().is_none());
        drop(lock);
        let receive_once = async |plugins: &Plugins| {
            let (send, mut recv) = mpsc::channel(16);
            tokio::select! {
                notice = time::timeout(Duration::from_secs(5), recv.recv()) => notice.unwrap().unwrap(),
                result = plugins.run_event_polls(send) => panic!("polling stopped early: {result:?}"),
            }
        };
        let notice = receive_once(&plugins).await;
        assert_eq!(notice.count, 1);
        assert!(!notice.gap);
        let saved = plugins.event_subscriptions().unwrap().pop().unwrap();
        assert_eq!(saved.queued, 1);
        drop(plugins);

        let (_, reopened) = open().await;
        let notice = receive_once(&reopened).await;
        assert_eq!(notice.count, 0);
        assert!(notice.gap);
        let resumed = reopened.event_subscriptions().unwrap().pop().unwrap();
        assert_eq!(resumed.id, saved.id);
        assert_eq!((resumed.queued, resumed.gaps), (1, 1));
        assert!(reopened.event_notice_current(&notice));
        reopened.edit_event_subscription(&resumed.id, EventSubscriptionEdit::Pause).unwrap();
        assert!(!reopened.event_notice_current(&notice));
        assert_eq!(reopened.event_subscriptions().unwrap()[0].queued, 0);
        reopened.edit_event_subscription(&resumed.id, EventSubscriptionEdit::Delete).unwrap();
        assert!(reopened.event_subscriptions().unwrap().is_empty());
        assert!(reopened.read_grants().unwrap().is_empty());
        assert!(reopened.write_grants().unwrap().is_empty());
    }).await;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.body()["method"] == "events/poll")
            .count(),
        3
    );
}

#[tokio::test]
async fn http_catalog_requires_opt_in_and_filters_invalid_descriptors() {
    let ((), requests) = with_fixture(
        &[("events", AuthMethod::None), ("off", AuthMethod::None), ("tools", AuthMethod::None)],
        &["events", "off", "tools"],
        |request| {
            let body = request.body();
            let capability = &body["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"]["extensions"][EXTENSION];
            if request.path == "/off" {
                assert!(capability.is_null());
            } else {
                assert_eq!(capability, &json!({}));
            }
            reply(request, match (request.path.as_str(), body["method"].as_str().unwrap()) {
                ("/tools", "server/discover") => json!({"supportedVersions":["2026-07-28"], "capabilities":{"tools":{}}}),
                ("/tools", "tools/list") => json!({"tools":[{"name":"list", "inputSchema":{"type":"object"}}]}),
                (_, "server/discover") => json!({"supportedVersions":["2026-07-28"], "capabilities":{"extensions":{EXTENSION:{"listChanged":true}}}}),
                ("/events", "events/list") if body["params"]["cursor"].is_null() => {
                    assert!(!request.headers.contains_key("mcp-name"));
                    assert_eq!(request.headers["mcp-method"], "events/list");
                    json!({"resultType":"complete", "nextCursor":"next-page", "events":[
                        {"name":"deployment", "title":"Deployment", "delivery":["poll"], "payloadSchema":{"type":"object"},
                         "inputSchema":{"type":"object", "required":["filter"], "properties":{
                             "filter":{"type":"object", "required":["region"], "properties":{
                                 "region":{"type":"string", "x-mcp-header":"Region"},
                                 "batch":{"type":"integer", "x-mcp-header":"Batch"},
                                 "active":{"type":"boolean", "x-mcp-header":"Active"}
                             }}
                         }}},
                        {"name":"invalid", "delivery":["poll"], "payloadSchema":{"type":"object"},
                         "inputSchema":{"type":"object", "properties":{
                             "region":{"type":"string", "x-mcp-header":"region"},
                             "fallback":{"type":"string", "x-mcp-header":"Region"}
                         }}},
                        {"name":"unreachable", "delivery":["poll"], "payloadSchema":{"type":"object"},
                         "inputSchema":{"type":"object", "properties":{
                             "items":{"type":"array", "items":{"type":"string", "x-mcp-header":"Item"}}
                         }}}
                    ]})
                }
                ("/events", "events/list") => {
                    assert_eq!(body["params"]["cursor"], "next-page");
                    json!({"resultType":"complete", "events":[{"name":"alert", "delivery":["push","webhook"], "inputSchema":{"type":"object"}, "payloadSchema":{"type":"object"}}]})
                }
                call => panic!("unexpected MCP request: {call:?}"),
            })
        },
        async |mut registry| {
            registry.servers.get_mut("events").unwrap().events = true;
            registry.servers.get_mut("tools").unwrap().events = true;
            let session = McpSession::discover(&registry, Path::new("/project"), &BTreeMap::new(), WorkspaceExecution::open()).await.unwrap();
            assert_eq!(session.event_servers(), ["events"]);
            for id in ["off", "tools"] {
                assert!(matches!(session.event_catalog(id).await, Err(EventError::Unavailable)));
            }
            let catalog = session.event_catalog("events").await.unwrap();
            assert!(catalog.advertises_list_changes);
            assert_eq!(catalog.invalid_count, 2);
            assert_eq!(catalog.events.iter().map(EventType::name).collect::<Vec<_>>(), ["alert", "deployment"]);
            let event = &catalog.events[1];
            assert_eq!(event.title(), Some("Deployment"));
            let arguments = json!({"filter":{"region":"世界", "batch":42, "active":false}});
            let headers = event.request_headers(DeliveryMode::Poll, &arguments).unwrap();
            assert_eq!(headers["mcp-param-region"], "=?base64?5LiW55WM?=");
            assert_eq!(headers["mcp-param-batch"], "42");
            assert_eq!(headers["mcp-param-active"], "false");
            assert!(matches!(event.validate_arguments(DeliveryMode::Push, &arguments), Err(EventError::DeliveryMode)));
            for invalid in [json!({}), json!({"filter":{"region":"eu", "batch":9_007_199_254_740_992_u64}})] {
                assert!(matches!(event.validate_arguments(DeliveryMode::Poll, &invalid), Err(EventError::Arguments)));
            }
        },
    ).await;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.body()["method"] == "events/list")
            .count(),
        2
    );
}

#[tokio::test]
async fn stdio_catalog_uses_modern_metadata_but_does_not_subscribe_on_legacy() {
    let root = ExportDir::new();
    let script = r"
import json, sys

modern = sys.argv[1] == 'modern'
extension = 'io.modelcontextprotocol/events'
pending = []
for line in sys.stdin:
    request = json.loads(line)
    method = request['method']
    params = request['params']
    metadata = params.get('_meta', {})
    if method in ['server/discover', 'events/list']:
        assert metadata['io.modelcontextprotocol/clientCapabilities']['extensions'][extension] == {}
        assert metadata['io.modelcontextprotocol/protocolVersion'] == '2026-07-28'
    reply = {'jsonrpc': '2.0', 'id': request.get('id')}
    if method == 'server/discover':
        if modern:
            reply['result'] = {'supportedVersions':['2026-07-28'], 'capabilities':{'extensions':{extension:{}}}}
        else:
            reply['error'] = {'code':-32601, 'message':'Method not found'}
    elif method == 'initialize' and not modern:
        assert not metadata and params['capabilities'] == {}
        reply['result'] = {'protocolVersion':'2025-11-25', 'capabilities':{'extensions':{extension:{}}}}
    elif method == 'notifications/initialized' and not modern:
        assert not metadata
        continue
    elif method == 'events/list' and modern:
        reply['result'] = {'resultType':'complete', 'events':[
            {'name':'deployment','delivery':['poll'],'inputSchema':{'type':'object'},'payloadSchema':{'type':'object'}}]}
    elif method == 'tools/list' and modern:
        reply['result'] = {'tools':[{'name':'lookup','inputSchema':{'type':'object'}}]}
    else:
        raise AssertionError(method)
    if method in ['events/list', 'tools/list']:
        pending.append(reply)
        if len(pending) == 2:
            for entry in reversed(pending):
                print(json.dumps(entry), flush=True)
            pending.clear()
    else:
        print(json.dumps(reply), flush=True)
";
    for mode in ["modern", "legacy"] {
        let args = ["-c".into(), script.into(), mode.into()];
        let (connection, tools) = Connection::discover_stdio("python3", &args, root.path(), true)
            .await
            .unwrap();
        assert!(tools.tools.is_empty());
        if mode == "modern" {
            // The server holds both replies until it sees both requests.
            let (catalog, tools) = time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    EventCatalog::list(&connection, || true),
                    connection.list_tools()
                )
            })
            .await
            .unwrap();
            assert_eq!(tools.unwrap().tools[0].name, "lookup");
            let catalog = catalog.unwrap();
            assert_eq!(catalog.events.len(), 1);
            assert_eq!(catalog.events[0].name(), "deployment");
        } else {
            assert!(matches!(
                EventCatalog::list(&connection, || true).await,
                Err(EventError::Unavailable)
            ));
        }
    }
}
