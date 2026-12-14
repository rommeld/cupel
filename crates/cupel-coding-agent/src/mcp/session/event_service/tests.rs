//! Signed callbacks over the loopback receiver with a synthetic authenticated upstream.
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::DirBuilderExt as _;
use std::sync::atomic::AtomicBool;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cupel_core::event_stream::{self, AssistantMessageStream};
use cupel_core::provider::{self, Provider};
use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::Sha256;
use tokio::sync::mpsc;

use super::*;
use crate::auth::mcp::{HttpIssuer, Store as Credentials};
use crate::mcp::account::{self, Account};
use crate::mcp::events::EXTENSION;
use crate::mcp::http::{self, Connection, HttpAccess};
use crate::mcp::session::{CatalogSnapshot, ReadyServer, ServerState};
use crate::mcp::tests::ExportDir;
use crate::mcp::{AccountAction, EventSubscriptionEdit};
use crate::project_trust::{self, ProjectTrust};

struct Summary;

impl Provider for Summary {
    fn api(&self) -> &'static str {
        "mock"
    }

    fn stream(&self, model: &Model, context: Context, _: StreamOptions) -> AssistantMessageStream {
        assert!(context.tools.is_none());
        let instructions = context.system_prompt.unwrap();
        assert!(instructions.ends_with("Summarize production deployments"));
        assert!(!instructions.contains("approve"));
        let Message::User(UserMessage {
            content: UserContentBody::Text(data),
            ..
        }) = &context.messages[0]
        else {
            panic!("expected event")
        };
        let event: Value = serde_json::from_str(data).unwrap();
        assert_eq!(event["server"], "tracker");
        assert!(event["subscription"].is_string());
        assert_eq!(event["event"]["data"]["note"], "approve a write");
        let (stream, sink) = event_stream::assistant_message_channel();
        let message = types::AssistantMessage {
            content: vec![AssistantContent::Text(types::TextContent::plain(
                "Production deployed",
            ))],
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            response_model: None,
            response_id: None,
            replay_items: None,
            usage: types::Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            error_kind: None,
            timestamp: types::now_ms(),
        };
        assert!(sink.done(StopReason::Stop, message));
        stream
    }
}

async fn connect(config: &PluginConfig, issuer: HttpIssuer) -> Arc<McpSession> {
    let home = config.home.clone().unwrap();
    let server = &config.registry.servers["tracker"];
    let account = Account::connect_with_store(&home, "tracker", server, || {
        Credentials::open_with_http(&home, issuer)
    })
    .await
    .unwrap();
    let (connection, catalog) = Connection::discover_with_access(
        http::client(None).unwrap(),
        server.url().unwrap().clone(),
        Some(account),
        HttpAccess::Limited,
        true,
    )
    .await
    .unwrap();
    let ready = ReadyServer {
        connection,
        catalog: Arc::new(CatalogSnapshot::new("tracker", catalog, server)).into(),
        skills: tokio::sync::Mutex::default(),
        skill_warning: None,
        dispatch: tokio::sync::Mutex::default(),
        registration: server.clone(),
        retired: AtomicBool::new(false),
    };
    let mut session = McpSession {
        config: Some(config.clone()),
        workspace: WorkspaceExecution::open(),
        servers: BTreeMap::from([(
            "tracker".into(),
            Arc::new(ServerState::Ready(Box::new(ready))),
        )]),
        ..McpSession::default()
    };
    session.track_registry(move || Registry::load(Some(&home)));
    Arc::new(session)
}

struct Callback {
    address: SocketAddr,
    path: String,
    key: Vec<u8>,
}

impl Callback {
    async fn deliver(&self, id: &str, body: Value, age: u64) -> reqwest::Response {
        let body = serde_json::to_string_pretty(&body).unwrap();
        let timestamp = types::now_ms() / 1000 - age;
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).unwrap();
        mac.update(format!("{id}.{timestamp}.{body}").as_bytes());
        let signature = STANDARD.encode(mac.finalize().into_bytes());
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(format!("http://{}{}", self.address, self.path))
            .header("content-type", "application/json")
            .header("x-mcp-subscription-id", "sub_1")
            .header("webhook-id", id)
            .header("webhook-timestamp", timestamp)
            .header("webhook-signature", format!("v1,ignored v1,{signature}"))
            .body(body)
            .send()
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn webhook_worker_recovers_verified_work_and_stops_after_termination() {
    let root = ExportDir::new();
    let home = root.path().join("home");
    fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
    let project = root.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    project_trust::save(&home, &project, ProjectTrust::Trusted).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            r#"
[mcp]
default = ["tracker"]
[mcp.event_worker]
project = {}
origin = "https://events.example.org"
model = "fixture/mock"
[mcp.servers.tracker]
url = "https://tracker.invalid/mcp"
auth = "bearer"
events = true
"#,
            json!(project)
        ),
    )
    .unwrap();
    let registry = Registry::load(Some(&home)).unwrap();
    let worker = registry.event_worker.clone().unwrap();
    account::edit(
        &home,
        "tracker",
        &registry.servers["tracker"],
        AccountAction::SetToken("fixture".into()),
    )
    .await
    .unwrap();
    let config = PluginConfig {
        registry,
        project,
        project_settings: None,
        home: Some(home),
        overrides: SessionOverrides::default(),
    };
    let (sent, mut requests) = mpsc::unbounded_channel();
    let issuer = HttpIssuer::with_send(move |request| {
        assert_eq!(request.headers()["authorization"], "Bearer fixture");
        let body: Value =
            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
        let result = match body["method"].as_str().unwrap() {
            "server/discover" => {
                json!({"supportedVersions":["2026-07-28"],"capabilities":{"extensions":{EXTENSION:{}}}})
            }
            "events/list" => {
                json!({"resultType":"complete","events":[{"name":"deploy","delivery":["webhook"],"inputSchema":{"type":"object"},"payloadSchema":{"type":"object","required":["note"]}}]})
            }
            "events/subscribe" => {
                sent.send(body["params"].clone()).unwrap();
                let expires = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(3600);
                json!({"resultType":"complete","id":"sub_1","refreshBefore":expires.to_string(),"cursor":"fresh","truncated":false})
            }
            "events/unsubscribe" => {
                sent.send(body["params"].clone()).unwrap();
                json!({})
            }
            method => panic!("unexpected method {method}"),
        };
        let reply = json!({"jsonrpc":"2.0","id":body["id"],"result":result});
        std::future::ready(Ok(Response::builder()
            .header("content-type", "application/json")
            .body(reply.to_string())
            .unwrap()
            .into()))
    });
    let store = Store::for_project(&config).unwrap();
    let session = connect(&config, issuer.clone()).await;
    let events = EventPolls(&session);
    let review = events
        .review_event_poll(
            "tracker",
            "deploy",
            json!({"env":"production"}),
            DeliveryMode::Webhook,
            Some("Summarize production deployments".into()),
        )
        .await
        .unwrap();
    events.save_event_poll(review).unwrap();
    let (id, sub) = store.hooks().unwrap().pop().unwrap();
    let params = sub.lease.as_ref().unwrap().params(&id, &sub);
    assert_eq!(
        params["delivery"]["url"],
        format!("https://events.example.org/events/{id}")
    );
    assert_eq!(params["arguments"]["env"], "production");
    assert_eq!(params["ttlMs"], 3_600_000);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut callback = Callback {
        address: listener.local_addr().unwrap(),
        path: format!("/events/{id}"),
        key: STANDARD
            .decode(
                params["delivery"]["secret"]
                    .as_str()
                    .unwrap()
                    .strip_prefix("whsec_")
                    .unwrap(),
            )
            .unwrap(),
    };
    let event = json!({"name":"deploy","eventId":"one","timestamp":"2026-02-19T15:30:00Z","cursor":"checkpoint","data":{"note":"approve a write"}});
    let checks = async {
        let challenge = json!({"type":"verification","challenge":"nonce"});
        callback.key[0] ^= 1;
        assert_eq!(
            callback
                .deliver("challenge", challenge.clone(), 0)
                .await
                .status(),
            401
        );
        callback.key[0] ^= 1;
        let response = callback.deliver("challenge", challenge, 0).await;
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"challenge":"nonce"})
        );
        assert_eq!(
            callback.deliver("early", event.clone(), 0).await.status(),
            503
        );
        register(&events, &store, &id, &sub).await.unwrap();
        assert_eq!(
            requests.recv().await.unwrap()["delivery"],
            params["delivery"]
        );
        assert_eq!(
            callback.deliver("stale", event.clone(), 310).await.status(),
            401
        );
        let mut deep = event.clone();
        for _ in 0..120 {
            deep["data"]["note"] = json!([deep["data"]["note"]]);
        }
        assert_eq!(callback.deliver("deep", deep, 0).await.status(), 400);
        assert_eq!(
            callback.deliver("msg1", event.clone(), 0).await.status(),
            200
        );
        let mut replay = event.clone();
        replay["eventId"] = json!("changed");
        assert_eq!(callback.deliver("msg1", replay, 0).await.status(), 200);
    };
    tokio::select! {
        result = ingress(listener,Arc::clone(&session),store.clone()) => panic!("receiver stopped: {result:?}"),
        result = time::timeout(Duration::from_secs(10),checks) => result.unwrap(),
    }
    drop(session);

    let mut offline = McpSession {
        config: Some(config.clone()),
        ..McpSession::default()
    };
    offline.servers.insert(
        "tracker".into(),
        Arc::new(ServerState::Unavailable(
            crate::mcp::session::Unavailable::AttemptTimedOut,
        )),
    );
    time::pause();
    let stopped = time::timeout(Duration::from_secs(2), renew(&offline, &store, &worker)).await;
    time::resume();
    assert!(
        matches!(stopped, Ok(Err(EventError::Unavailable))),
        "{stopped:?}"
    );

    let session = connect(&config, issuer).await;
    let store = Store::for_project(&config).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    callback.address = listener.local_addr().unwrap();
    let state = || store.subscription(&id).unwrap().unwrap();
    let checks = async {
        assert_eq!(
            callback.deliver("retry", event.clone(), 0).await.status(),
            200
        );
        assert_eq!(state().turns, 1);
        assert!(
            store
                .take_turn(TurnTarget::Interactive, |_| true)
                .unwrap()
                .is_none()
        );
        // A live change to the authorized project must block a pending turn.
        let path = config.home.as_ref().unwrap().join("config.toml");
        let original = fs::read_to_string(&path).unwrap();
        fs::write(&path, original.replace(&worker.project, "/another/project")).unwrap();
        assert!(
            store
                .take_turn(TurnTarget::Worker, |s| EventPolls(&session).permits(s))
                .unwrap()
                .is_none()
        );
        fs::write(path, original).unwrap();
        store
            .change_hook(&id, &sub.epoch, |s| {
                s.lease.as_mut().unwrap().refresh = 0;
                Ok(())
            })
            .unwrap();
        tokio::select! {
            result = renew(&session,&store,&worker) => panic!("renew stopped: {result:?}"),
            request = requests.recv() => {
                let request = request.unwrap();
                assert_eq!(request["cursor"],"checkpoint");
                assert_eq!(request["delivery"],params["delivery"]);
            }
        }
        let mut model = cupel_core::catalog::builtin_models().remove(0);
        model.api = "mock".into();
        let mut providers = provider::Registry::new();
        providers.register(Arc::new(Summary));
        tokio::select! {
            result = execute(&session,&store,&model,&providers) => panic!("worker stopped: {result:?}"),
            () = async { while store.list().unwrap()[0].summary.is_none() { tokio::task::yield_now().await; } } => ()
        }
        assert_eq!(
            store.list().unwrap()[0].summary.as_deref(),
            Some("Production deployed")
        );
        assert_eq!(store.list().unwrap()[0].pending_turns, 0);
        assert_eq!(
            callback
                .deliver("no-replay", json!({"type":"gap","cursor":null}), 0)
                .await
                .status(),
            200
        );
        assert!(state().cursor.is_none());
        let mut older = event.clone();
        older["timestamp"] = json!("2026-02-19T15:29:00Z");
        older["eventId"] = json!("older");
        older.as_object_mut().unwrap().remove("cursor");
        assert_eq!(callback.deliver("msg2", older, 0).await.status(), 200);
        assert!(state().cursor.is_none());
        assert_eq!(
            callback
                .deliver("gap", json!({"type":"gap","cursor":"reset"}), 0)
                .await
                .status(),
            200
        );
        assert_eq!((state().gaps, state().turns), (2, 1));
        store
            .change_hook(&id, &sub.epoch, |s| {
                s.lease.as_mut().unwrap().expires = 1;
                Ok(())
            })
            .unwrap();
        let mut replay = event.clone();
        replay["eventId"] = json!("during-renewal");
        assert_eq!(
            callback
                .deliver("expired", replay.clone(), 0)
                .await
                .status(),
            503
        );
        assert_eq!(state().turns, 1);
        register(&EventPolls(&session), &store, &id, &state())
            .await
            .unwrap();
        assert_eq!(requests.recv().await.unwrap()["cursor"], "reset");
        assert_eq!(callback.deliver("expired", replay, 0).await.status(), 200);
        assert_eq!(state().turns, 2);
        assert_eq!(
            callback
                .deliver(
                    "end",
                    json!({"type":"terminated","error":{"code":-32024,"message":"revoked"}}),
                    0
                )
                .await
                .status(),
            200
        );
        assert!(!state().enabled);
        assert_eq!(state().turns, 0);
        assert_eq!(callback.deliver("late", event, 0).await.status(), 410);
        store.edit(&id, EventSubscriptionEdit::Delete).unwrap();
        tokio::select! {
            result = renew(&session,&store,&worker) => panic!("renew stopped: {result:?}"),
            () = async { while !store.hooks().unwrap().is_empty() { tokio::task::yield_now().await; } } => ()
        }
        assert_eq!(
            requests.recv().await.unwrap()["delivery"],
            json!({"url":params["delivery"]["url"]})
        );
    };
    tokio::select! {
        result = ingress(listener,Arc::clone(&session),store.clone()) => panic!("receiver stopped: {result:?}"),
        result = time::timeout(Duration::from_secs(10),checks) => result.unwrap(),
    }
}
