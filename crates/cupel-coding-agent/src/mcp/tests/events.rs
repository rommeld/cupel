//! Wire fixtures for ext-events revision 537c03d0815f422ce2b347651185164d53abbd32.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::header::HeaderMap;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time;

use crate::mcp::events::{DeliveryMode, EXTENSION, EventCatalog, EventError, EventType};
use crate::mcp::http::Connection;
use crate::mcp::outcomes::CallOutcomes;
use crate::mcp::tests::{ExportDir, FixtureReply, Reply, Request, with_fixture};
use crate::mcp::{
    AuthMethod, EventSubscriptionEdit, McpSession, PluginChange, PluginConfig, PluginEdit, Plugins,
    Registry, SessionOverride, SessionOverrides,
};
use crate::project_trust::{self, ProjectTrust};
use crate::session::SessionRecorder;
use crate::workspace_execution::WorkspaceExecution;

fn reply(request: &Request, result: Value) -> FixtureReply {
    FixtureReply::Send(Reply::json(
        json!({"jsonrpc":"2.0", "id":request.body()["id"], "result":result}),
    ))
}

struct PollProject {
    _root: ExportDir,
    home: PathBuf,
    project: PathBuf,
}

impl PollProject {
    fn new() -> Self {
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
        Self {
            _root: root,
            home,
            project,
        }
    }

    async fn open(&self, registry: &Registry, selection: &[&str]) -> Plugins {
        let mut session = McpSession::connect(
            PluginConfig {
                registry: registry.clone(),
                project: self.project.clone(),
                home: Some(self.home.clone()),
                project_settings: Some(selection.iter().map(|id| (*id).to_owned()).collect()),
                overrides: SessionOverrides::default(),
            },
            WorkspaceExecution::open(),
        )
        .await
        .unwrap();
        let registry = registry.clone();
        session.track_registry(move || Ok(registry.clone()));
        Plugins::new(session)
    }
}

#[tokio::test]
async fn filtered_poll_persists_watermarks_and_deduplicates_after_restart() {
    let remote_step = Cell::new(0);
    let project = PollProject::new();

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
        let plugins = project.open(&registry, &["tracker"]).await;
        let event = "release.世界";
        assert!(matches!(plugins.review_event_poll("tracker", event, json!({})).await, Err(EventError::Arguments)));
        let args = json!({"region":" eu "});
        drop(plugins.review_event_poll("tracker", event, args.clone()).await.unwrap());
        assert!(plugins.event_subscriptions().unwrap().is_empty());
        let approved = plugins.review_event_poll("tracker", event, args).await.unwrap();
        plugins.save_event_poll(approved).unwrap();

        let (send, _undispatched) = mpsc::channel(1);
        send.try_send(()).unwrap();
        let saved = tokio::select! {
            saved = time::timeout(Duration::from_secs(5), async {
                loop {
                    let saved = plugins.event_subscriptions().unwrap().pop().unwrap();
                    if saved.queued == 1 { break saved; }
                    tokio::task::yield_now().await;
                }
            }) => saved.expect("event was not persisted"),
            result = plugins.run_event_polls(send) => panic!("polling stopped early: {result:?}"),
        };
        drop(plugins);

        let reopened = project.open(&registry, &["tracker"]).await;
        let (send, mut recv) = mpsc::channel(1);
        let (count, resumed) = tokio::select! {
            result = time::timeout(Duration::from_secs(5), async {
                recv.recv().await.unwrap();
                let mut count = 0;
                reopened.dispatch_event_notices(|notice| count += notice.count).unwrap();
                loop {
                    let state = reopened.event_subscriptions().unwrap().pop().unwrap();
                    if state.gaps == 1 { break (count, state); }
                    tokio::task::yield_now().await;
                }
            }) => result.expect("restart did not deliver the event and save the replay gap"),
            result = reopened.run_event_polls(send) => panic!("polling stopped early: {result:?}"),
        };
        assert_eq!(count, 1, "restart lost the undispatched event");
        assert_eq!(resumed.id, saved.id);
        assert_eq!((resumed.queued, resumed.gaps), (1, 1));
        reopened.edit_event_subscription(&resumed.id, EventSubscriptionEdit::Pause).unwrap();
        reopened.dispatch_event_notices(|_| panic!("pause did not invalidate pending work")).unwrap();
        assert_eq!(reopened.event_subscriptions().unwrap()[0].queued, 1);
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

fn deployment_catalog() -> Value {
    json!({"resultType":"complete", "events":[{"name":"deploy", "delivery":["poll"], "inputSchema":{"type":"object"}, "payloadSchema":{"type":"object"}}]})
}

#[tokio::test]
async fn http_push_checkpoints_partial_frames_reconnects_on_silence_and_stops_on_revocation() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let project = PollProject::new();
    let (send_stream, mut streams) = mpsc::unbounded_channel();
    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        match request.body()["method"].as_str().unwrap() {
            "server/discover" => reply(request, json!({"supportedVersions":["2026-07-28"], "capabilities":{"extensions":{EXTENSION:{}}}})),
            "events/list" => {
                let mut catalog = deployment_catalog();
                catalog["events"][0]["delivery"] = json!(["push"]);
                reply(request, catalog)
            }
            "events/stream" => {
                assert_eq!(request.headers["mcp-name"], "deploy");
                FixtureReply::Stream(send_stream.clone())
            }
            method => panic!("unexpected method {method}"),
        }
    }, async |mut registry| {
        registry.servers.get_mut("tracker").unwrap().events = true;
        let plugins = project.open(&registry, &["tracker"]).await;
        let review = plugins.review_event("tracker", "deploy", json!({}), DeliveryMode::Push, None).await.unwrap();
        plugins.save_event_poll(review).unwrap();
        let (wake, mut notices) = mpsc::channel(1);
        let state = || plugins.event_subscriptions().unwrap().pop().unwrap();
        let header = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        let frame = |request: &Value, kind: &str, mut params: Value| {
            params["_meta"] = json!({"io.modelcontextprotocol/subscriptionId":request["id"]});
            let msg = json!({"jsonrpc":"2.0","method":format!("notifications/events/{kind}"),"params":params});
            format!("data: {msg}\r\n\r\n")
        };
        let checks = async {
            let (req, mut socket) = streams.recv().await.unwrap();
            socket.write_all(header).await.unwrap();
            let active = frame(&req,"active",json!({"cursor":"first","truncated":false,"heartbeatMs":10000}));
            socket.write_all(&active.as_bytes()[..20]).await.unwrap();
            plugins.event_catalog("tracker").await.unwrap();
            socket.write_all(&active.as_bytes()[20..]).await.unwrap();
            let error = frame(&req,"error",json!({"error":{"code":-32603,"message":"temporary"}}));
            socket.write_all(error.as_bytes()).await.unwrap();
            while state().error.is_none() { tokio::task::yield_now().await; }
            assert!(state().enabled);
            let gap = frame(&req,"active",json!({"cursor":"fresh","truncated":true,"heartbeatMs":10000}));
            let beat = frame(&req,"heartbeat",json!({"cursor":"checked"}));
            socket.write_all(format!("{gap}{beat}{error}").as_bytes()).await.unwrap();
            notices.recv().await.unwrap();
            plugins.dispatch_event_notices(|n| assert!(n.gap)).unwrap();
            assert_eq!(state().gaps,1);
            while state().error.is_none() { tokio::task::yield_now().await; }
            time::pause();
            time::advance(Duration::from_secs(20)).await;
            assert!(state().error.unwrap().contains("-32603"));
            time::advance(Duration::from_secs(11)).await;
            while !state().error.is_some_and(|s| s.contains("timed out")) { tokio::task::yield_now().await; }
            time::advance(Duration::from_secs(4)).await;
            time::resume();
            assert_eq!(socket.read(&mut [0]).await.unwrap(),0);
            let (req, mut socket) = streams.recv().await.unwrap();
            assert_eq!(req["params"]["cursor"],"checked");
            socket.write_all(header).await.unwrap();
            let terminated = frame(&req,"terminated",json!({"error":{"code":-32024,"message":"revoked"}}));
            socket.write_all(terminated.as_bytes()).await.unwrap();
            while state().enabled { tokio::task::yield_now().await; }
            assert!(state().error.unwrap().contains("terminated"));
            // Only a new user decision may reopen the terminated stream.
            plugins.edit_event_subscription(&state().id,EventSubscriptionEdit::Resume).unwrap();
            let (req,mut socket) = streams.recv().await.unwrap();
            socket.write_all(header).await.unwrap();
            let active = frame(&req,"active",json!({"truncated":false,"heartbeatMs":10000}));
            let occurrence = frame(&req,"event",json!({"eventId":"one","name":"deploy","timestamp":"2026-02-19T15:30:00Z","cursor":null,"data":{}}));
            socket.write_all(format!("{active}{occurrence}").as_bytes()).await.unwrap();
            while state().queued == 0 {
                assert!(state().enabled, "push rejected a non-replayable stream");
                tokio::task::yield_now().await;
            }
            plugins.edit_event_subscription(&state().id,EventSubscriptionEdit::Pause).unwrap();
            assert_eq!(socket.read(&mut [0]).await.unwrap(),0);
            assert!(!state().enabled);
        };
        tokio::select! {
            result = time::timeout(Duration::from_secs(50),checks) => result.unwrap(),
            result = plugins.run_event_polls(wake) => panic!("stopped: {result:?}"),
        }
    }).await;
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.body()["method"] == "events/stream")
            .count(),
        3
    );
}

#[tokio::test]
async fn explicitly_disabling_events_discards_pending_notices_but_preserves_history() {
    let project = PollProject::new();
    let fixture = project.project.join("events.py");
    std::fs::write(&fixture, r"
import json, sys

for line in sys.stdin:
    req = json.loads(line)
    if req['method'] == 'server/discover':
        result = {'supportedVersions':['2026-07-28'], 'capabilities':{'extensions':{'io.modelcontextprotocol/events':{}}}}
    elif req['method'] == 'events/list':
        result = {'resultType':'complete', 'events':[{'name':'deploy','delivery':['poll'],
            'inputSchema':{'type':'object'},'payloadSchema':{'type':'object'}}]}
    elif req['method'] == 'events/poll':
        cursor = req['params']['cursor']
        assert cursor in [None, 'old']
        key = 'old' if cursor is None else 'new'
        result = {'resultType':'complete', 'cursor':key, 'truncated':False, 'hasMore':False, 'nextPollMs':60000,
            'events':[{'eventId':key, 'name':'deploy', 'timestamp':'2026-02-19T15:30:00Z', 'data':{}}]}
    else:
        raise AssertionError(req['method'])
    print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':result}), flush=True)
").unwrap();
    std::fs::write(
        project.home.join("config.toml"),
        format!(
            r#"
[mcp]
default = ["fixture"]
[mcp.servers.fixture]
command = "python3"
args = [{}]
events = true
"#,
            json!(fixture)
        ),
    )
    .unwrap();
    let connect = async |settings| {
        Plugins::new(
            McpSession::load(
                Some(&project.home),
                &project.project,
                &mut SessionOverrides::default(),
                WorkspaceExecution::open(),
                settings,
            )
            .await
            .unwrap(),
        )
    };
    let plugins = connect(None).await;
    let review = plugins
        .review_event_poll("fixture", "deploy", json!({}))
        .await
        .unwrap();
    plugins.save_event_poll(review).unwrap();
    let (send, mut recv) = mpsc::channel(1);
    tokio::select! {
        wake = time::timeout(Duration::from_secs(5), recv.recv()) => assert_eq!(wake.unwrap(), Some(())),
        result = plugins.run_event_polls(send) => panic!("polling stopped early: {result:?}"),
    }
    let peer = connect(Some(std::collections::BTreeSet::default())).await;
    peer.dispatch_event_notices(|_| panic!("an unselected server displayed a notice"))
        .unwrap();
    let recorder = SessionRecorder::new(None, &project.project, "events-test", "test");
    let change = async |plugins: &Plugins, enabled| {
        let choice = if enabled {
            SessionOverride::On
        } else {
            SessionOverride::Off
        };
        plugins
            .apply(
                "fixture".to_owned(),
                PluginEdit::Selection(PluginChange::Session(Some(choice))),
                &mut Vec::new(),
                &recorder,
            )
            .await
            .unwrap()
            .0
    };
    let off = change(&plugins, false).await;
    assert!(off.event_servers().is_empty());
    let on = change(&off, true).await;
    on.dispatch_event_notices(|_| panic!("re-enabling delivered a pre-disable notice"))
        .unwrap();
    assert_eq!(on.event_subscriptions().unwrap()[0].queued, 1);
    let (send, mut recv) = mpsc::channel(1);
    tokio::select! {
        wake = time::timeout(Duration::from_secs(5), recv.recv()) => assert_eq!(wake.unwrap(), Some(())),
        result = on.run_event_polls(send) => panic!("polling stopped early: {result:?}"),
    }
    let mut delivered = 0;
    on.dispatch_event_notices(|notice| delivered += notice.count)
        .unwrap();
    assert_eq!(delivered, 1);
    assert_eq!(on.event_subscriptions().unwrap()[0].queued, 2);
}

#[tokio::test]
async fn poll_floor_applies_after_rate_limit_and_revocation_discards_pending_notice() {
    for status in ["429 Too Many Requests", "503 Service Unavailable"] {
        poll_retry_preserves_checkpoint(status).await;
    }
}

async fn poll_retry_preserves_checkpoint(status: &'static str) {
    let project = PollProject::new();
    let first = Cell::new(None::<time::Instant>);
    let step = Cell::new(0);
    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        match request.body()["method"].as_str().unwrap() {
            "server/discover" => reply(request, json!({"supportedVersions":["2026-07-28"], "capabilities":{"extensions":{EXTENSION:{}}}})),
            "events/list" => reply(request, deployment_catalog()),
            "events/poll" => {
                let i = step.get();
                step.set(i + 1);
                match i {
                    0 => reply(request, json!({"resultType":"complete", "cursor":"before", "truncated":false,
                        "hasMore":true, "nextPollMs":0, "events":[]})),
                    1 => {
                        assert_eq!(request.body()["params"]["cursor"], "before");
                        first.set(Some(time::Instant::now()));
                        FixtureReply::Send(Reply { status, ..Reply::json(json!({"jsonrpc":"2.0", "id":request.body()["id"],
                            "error":{"code":-32603, "message":"temporarily unavailable"}})) })
                    }
                    2 => {
                        assert!(first.get().unwrap().elapsed() >= Duration::from_secs(5));
                        assert_eq!(request.body()["params"]["cursor"], "before");
                        reply(request, json!({"resultType":"complete", "truncated":false, "hasMore":false, "nextPollMs":0,
                            "events":[{"eventId":"one", "name":"deploy", "timestamp":"2026-02-19T15:30:00Z", "data":{}}]}))
                    }
                    3 => {
                        assert!(request.body()["params"]["cursor"].is_null());
                        FixtureReply::Send(Reply { status:"503 Service Unavailable", ..Reply::json(json!({"jsonrpc":"2.0", "id":request.body()["id"],
                            "error":{"code":-32024, "message":"revoked"}})) })
                    }
                    _ => panic!("subscription polled after revocation"),
                }
            }
            method => panic!("unexpected MCP method: {method}"),
        }
    }, async |mut registry| {
        registry.servers.get_mut("tracker").unwrap().events = true;
        let configured = Registry::parse("[mcp]\nevent_poll_floor_ms = 5000").unwrap();
        registry.event_poll_floor_ms = configured.event_poll_floor_ms;
        let plugins = project.open(&registry, &["tracker"]).await;
        let review = plugins.review_event_poll("tracker", "deploy", json!({})).await.unwrap();
        plugins.save_event_poll(review).unwrap();
        let (send, mut recv) = mpsc::channel(1);
        let state = || plugins.event_subscriptions().unwrap().pop().unwrap();
        let checks = async {
            while state().error.is_none() { tokio::task::yield_now().await; }
            assert!(state().enabled, "transient HTTP error paused the subscription: {status}");
            assert!(state().error.unwrap().contains(&status[..3]));
            time::pause();
            time::advance(Duration::from_secs(4)).await;
            assert_eq!(step.get(), 2);
            time::advance(Duration::from_secs(2)).await;
            time::resume();
            while state().queued == 0 {
                assert!(state().enabled, "poll rejected an omitted cursor");
                tokio::task::yield_now().await;
            }
            recv.recv().await.unwrap();
            assert_eq!(state().queued, 1);
            time::pause();
            time::advance(Duration::from_secs(6)).await;
            time::resume();
            while state().enabled { tokio::task::yield_now().await; }
            assert!(state().error.unwrap().contains("-32024"));
            plugins.dispatch_event_notices(|_| panic!("revoked subscription dispatched pending work")).unwrap();
        };
        tokio::select! {
            result = time::timeout(Duration::from_secs(30), checks) => result.expect("poll retry or revocation did not complete"),
            result = plugins.run_event_polls(send) => panic!("polling stopped early: {result:?}"),
        }
    }).await;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.body()["method"] == "events/poll")
            .count(),
        4
    );
}

#[tokio::test]
async fn stdio_poll_and_push_resume_after_eof_and_cancel_on_pause() {
    for mode in [DeliveryMode::Poll, DeliveryMode::Push] {
        check_stdio_cancellation(mode).await;
    }
}

async fn check_stdio_cancellation(mode: DeliveryMode) {
    let project = PollProject::new();
    let script = r"
import json, sys
from pathlib import Path

for line in sys.stdin:
    req = json.loads(line)
    method = req['method']
    if method == 'server/discover':
        result = {'supportedVersions':['2026-07-28'], 'capabilities':{'extensions':{'io.modelcontextprotocol/events':{}}}}
    elif method == 'events/list':
        result = {'resultType':'complete', 'events':[{'name':'deploy','delivery':['poll','push'],
            'inputSchema':{'type':'object'},'payloadSchema':{'type':'object'}}]}
    elif method in ['events/poll', 'events/stream']:
        poll = req['id']
        if method == 'events/stream':
            params = {'cursor':'saved','truncated':False,'heartbeatMs':1000,
                '_meta':{'io.modelcontextprotocol/subscriptionId':poll}}
            print(json.dumps({'jsonrpc':'2.0','method':'notifications/events/active','params':params}),flush=True)
        elif req['params']['cursor'] is None:
            assert not Path('started').exists()
            result = {'resultType':'complete','events':[],'cursor':'saved','truncated':False,'hasMore':True,'nextPollMs':60000}
            print(json.dumps({'jsonrpc':'2.0','id':poll,'result':result}),flush=True)
            continue
        if not Path('started').exists():
            Path('started').touch()
            sys.exit(0)
        assert req['params']['cursor'] == 'saved'
        Path('poll-in-flight').touch()
        continue
    elif method == 'notifications/cancelled':
        assert req['params']['requestId'] == poll
        Path('poll-cancelled').touch()
        continue
    else:
        raise AssertionError(method)
    print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':result}), flush=True)
";
    let mut registry = Registry::default();
    let mut server = crate::mcp::Server::stdio_registration(
        "python3".to_owned(),
        vec!["-c".to_owned(), script.to_owned()],
    )
    .unwrap();
    server.events = true;
    registry.servers.insert("local".to_owned(), server);
    let plugins = project.open(&registry, &["local"]).await;
    let review = plugins
        .review_event("local", "deploy", json!({}), mode, None)
        .await
        .unwrap();
    plugins.save_event_poll(review).unwrap();
    let id = plugins.event_subscriptions().unwrap().pop().unwrap().id;
    let (send, mut recv) = mpsc::channel(1);
    let checks = async {
        let in_flight = project.project.join("poll-in-flight");
        while plugins.event_subscriptions().unwrap()[0].error.is_none() {
            tokio::task::yield_now().await;
        }
        time::pause();
        time::advance(Duration::from_secs(4)).await;
        time::resume();
        time::timeout(Duration::from_secs(5), async {
            while !in_flight.is_file() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("stdio did not reconnect with the saved cursor");
        plugins
            .edit_event_subscription(&id, EventSubscriptionEdit::Pause)
            .unwrap();
        time::pause();
        time::advance(Duration::from_secs(2)).await;
        time::resume();
        let cancelled = project.project.join("poll-cancelled");
        while !cancelled.is_file() {
            tokio::task::yield_now().await;
        }
        let state = plugins.event_subscriptions().unwrap().pop().unwrap();
        assert!(!state.enabled);
        assert_eq!(state.queued, 0);
        assert!(recv.try_recv().is_err());
    };
    tokio::select! {
        result = time::timeout(Duration::from_secs(12), checks) => result.expect("in-flight request was not cancelled"),
        result = plugins.run_event_polls(send) => panic!("polling stopped early: {result:?}"),
    }
}

#[tokio::test]
async fn polling_sessions_in_one_project_do_not_block_other_servers() {
    let project = PollProject::new();
    let servers = &[("a", AuthMethod::None), ("b", AuthMethod::None)];
    let ((), requests) = with_fixture(servers, &["a", "b"], |request| {
        reply(request, match request.body()["method"].as_str().unwrap() {
            "server/discover" => json!({"supportedVersions":["2026-07-28"], "capabilities":{"extensions":{EXTENSION:{}}}}),
            "events/list" => deployment_catalog(),
            "events/poll" => json!({"resultType":"complete", "cursor":"saved", "truncated":false, "hasMore":false, "nextPollMs":60_000,
                "events":[{"eventId":"shared", "name":"deploy", "timestamp":"2026-02-19T15:30:00Z", "data":{}}]}),
            method => panic!("unexpected MCP method: {method}"),
        })
    }, async |mut registry| {
        for server in registry.servers.values_mut() { server.events = true; }
        let a = project.open(&registry, &["a"]).await;
        let b = project.open(&registry, &["b"]).await;
        for (plugins, id) in [(&a, "a"), (&b, "b")] {
            let review = plugins.review_event_poll(id, "deploy", json!({})).await.unwrap();
            plugins.save_event_poll(review).unwrap();
        }
        let (send_a, mut recv_a) = mpsc::channel(1);
        let (send_b, mut recv_b) = mpsc::channel(1);
        let a_peer = project.open(&registry, &["a"]).await;
        let (send_peer, _recv_peer) = mpsc::channel(1);
        let both_reached = async {
            for (plugins, recv, server) in [(&a, &mut recv_a, "a"), (&b, &mut recv_b, "b")] {
                recv.recv().await.unwrap();
                let mut count = 0;
                plugins.dispatch_event_notices(|notice| {
                    assert_eq!(notice.server, server);
                    count += notice.count;
                }).unwrap();
                assert_eq!(count, 1);
            }
            a_peer.dispatch_event_notices(|_| panic!("peer displayed an acknowledged event")).unwrap();
        };
        tokio::select! {
            result = a.run_event_polls(send_a) => panic!("session A stopped: {result:?}"),
            result = b.run_event_polls(send_b) => panic!("session B stopped: {result:?}"),
            result = a_peer.run_event_polls(send_peer) => panic!("session A peer stopped: {result:?}"),
            result = time::timeout(Duration::from_secs(5), both_reached) => result.expect("one subscription did not make progress"),
        }
    }).await;
    let mut polled: Vec<_> = requests
        .iter()
        .filter(|req| req.body()["method"] == "events/poll")
        .map(|req| req.path.as_str())
        .collect();
    polled.sort_unstable();
    assert_eq!(polled, ["/a", "/b"]);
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
async fn stdio_streams_and_polls_do_not_block_tool_calls_or_run_on_legacy() {
    let root = ExportDir::new();
    let script = r"
import json, sys

modern = sys.argv[1] == 'modern'
extension = 'io.modelcontextprotocol/events'
pending = []
streams = {}
def notify(sid, kind, **params):
    params['_meta'] = {'io.modelcontextprotocol/subscriptionId':sid}
    print(json.dumps({'jsonrpc':'2.0','method':'notifications/events/'+kind,'params':params}), flush=True)

for line in sys.stdin:
    request = json.loads(line)
    method = request['method']
    params = request['params']
    metadata = params.get('_meta', {})
    if method in ['server/discover', 'events/list', 'events/poll', 'events/stream']:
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
            {'name':'deployment','delivery':['poll','push'],'inputSchema':{'type':'object'},'payloadSchema':{'type':'object'}}]}
    elif method == 'events/stream' and modern:
        streams[params['arguments']['env']] = request['id']
        if len(streams) == 2:
            for name in ['staging','production']:
                notify(streams[name],'active',cursor=name,truncated=False,heartbeatMs=1000)
        continue
    elif method == 'notifications/cancelled':
        assert params['requestId'] == streams['staging']
        notify(streams['production'],'terminated',error={'code':-32024,'message':'revoked'})
        continue
    elif method == 'events/poll' and modern:
        reply['result'] = {'resultType':'complete', 'events':[], 'cursor':'after-tool', 'hasMore':False, 'truncated':False, 'nextPollMs':1000}
    elif method == 'tools/call' and modern:
        reply['result'] = {'content':[{'type':'text','text':'lookup worked'}]}
    else:
        raise AssertionError(method)
    if method in ['events/poll', 'tools/call']:
        pending.append(reply)
        if len(pending) == 2:
            notify(streams['production'],'event',eventId='1',name='deployment',timestamp='2026-02-19T15:30:00Z',data={},cursor='after')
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
            let catalog = EventCatalog::list(&connection, || true).await.unwrap();
            assert_eq!(catalog.events[0].name(), "deployment");
            let Connection::Stdio { transport, .. } = &connection else {
                panic!("expected a local connection")
            };
            let open = |env| transport.stream(json!({"name":"deployment","arguments":{"env":env}}));
            let mut production = open("production").await.unwrap();
            let mut staging = open("staging").await.unwrap();
            for (env, stream) in [("production", &mut production), ("staging", &mut staging)] {
                let active = time::timeout(Duration::from_secs(5), stream.recv())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                assert_eq!(active["params"]["cursor"], env);
            }
            let outcomes = CallOutcomes::default();
            let (poll, tool) = time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    connection.event_request(
                        "events/poll",
                        json!({"name":"deployment"}),
                        HeaderMap::new(),
                        || true
                    ),
                    connection.call("lookup", json!({}), &outcomes)
                )
            })
            .await
            .unwrap();
            assert_eq!(poll.unwrap()["cursor"], "after-tool");
            assert_eq!(tool.unwrap()["content"][0]["text"], "lookup worked");
            drop(staging);
            for method in [
                "notifications/events/event",
                "notifications/events/terminated",
            ] {
                let frame = time::timeout(Duration::from_secs(5), production.recv())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                assert_eq!(frame["method"], method);
            }
        } else {
            assert!(matches!(
                EventCatalog::list(&connection, || true).await,
                Err(EventError::Unavailable)
            ));
        }
    }
}
