use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::BufReader;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use cupel_agent::types::AgentTool;
use cupel_core::types::{InputModality, Message, ToolResultContent, ToolResultMessage};

use crate::bootstrap::{self, Frontend};
use crate::mcp::http::{self, Connection};
use crate::mcp::outcomes::CallOutcomes;
use crate::mcp::worker::{self, VerifiedWorker};
use crate::mcp::{AuthMethod, McpSession, Registry, Server, ServerStatus};
use crate::workspace_execution::WorkspaceExecution;

mod code_mode;
mod events;
mod skills;
mod stdio;
mod write_grants;

pub(super) struct Request {
    path: String,
    headers: BTreeMap<String, String>,
    body: Value,
}

impl Request {
    pub(super) fn body(&self) -> &Value {
        &self.body
    }

    async fn read(socket: &mut TcpStream) -> Self {
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let mut start = line.split_ascii_whitespace();
        assert_eq!(start.next(), Some("POST"));
        let path = start.next().unwrap().to_owned();
        let mut headers = BTreeMap::new();
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            let (key, value) = line.split_once(':').unwrap();
            headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
        }
        let bytes = headers["content-length"].parse().unwrap();
        let mut body = vec![0; bytes];
        reader.read_exact(&mut body).await.unwrap();
        let body = serde_json::from_slice(&body).unwrap();
        Self {
            path,
            headers,
            body,
        }
    }
}

pub(super) struct Reply {
    status: &'static str,
    mime: &'static str,
    extra_headers: &'static str,
    body: String,
}

impl Reply {
    pub(super) fn json(body: Value) -> Self {
        Self {
            status: "200 OK",
            mime: "application/json",
            extra_headers: "",
            body: body.to_string(),
        }
    }

    async fn write(self, socket: &mut TcpStream) {
        let headers = format!(
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n",
            self.status,
            self.mime,
            self.body.len(),
            self.extra_headers,
        );
        socket.write_all(headers.as_bytes()).await.unwrap();
        socket.write_all(self.body.as_bytes()).await.unwrap();
    }
}

pub(super) enum FixtureReply {
    Send(Reply),
    Stream(tokio::sync::mpsc::UnboundedSender<(Value, TcpStream)>),
    Paused(Reply, std::sync::Arc<tokio::sync::Barrier>),
    Disconnect,
    Stall,
}

async fn discover(
    definitions: &[(&str, AuthMethod)],
    defaults: &[&str],
    respond: impl Fn(&Request) -> FixtureReply,
) -> (McpSession, Vec<Request>) {
    with_fixture(definitions, defaults, respond, async |registry| {
        McpSession::discover(
            &registry,
            Path::new("/project"),
            &BTreeMap::new(),
            WorkspaceExecution::open(),
        )
        .await
        .unwrap()
    })
    .await
}

pub(super) async fn with_fixture<T>(
    definitions: &[(&str, AuthMethod)],
    defaults: &[&str],
    respond: impl Fn(&Request) -> FixtureReply,
    run: impl AsyncFnOnce(Registry) -> T,
) -> (T, Vec<Request>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let registry = Registry {
        servers: definitions
            .iter()
            .map(|&(id, auth)| {
                (
                    id.to_owned(),
                    Server {
                        transport: crate::mcp::Transport::Https(
                            format!("http://{addr}/{id}").parse().unwrap(),
                        ),
                        all_tools: false,
                        permissions: None,
                        events: false,
                        auth,
                        allow_read: BTreeSet::new(),
                        bearer_token_env_var: None,
                        binding_revision: None,
                        oauth: None,
                        tls_ca_pem: None,
                    },
                )
            })
            .collect(),
        global_defaults: defaults.iter().map(|&id| id.to_owned()).collect(),
        ..Registry::default()
    };
    let stop = CancellationToken::new();
    let client = async {
        let result = run(registry).await;
        stop.cancel();
        result
    };
    let fixture = async {
        let mut requests = Vec::new();
        let mut stalled = Vec::new();
        while let Some(socket) = tokio::select! {
            biased;
            socket = listener.accept() => Some(socket.unwrap().0),
            () = stop.cancelled() => None,
        } {
            let mut socket = socket;
            let request = Request::read(&mut socket).await;
            match respond(&request) {
                FixtureReply::Send(reply) => reply.write(&mut socket).await,
                FixtureReply::Stream(sender) => {
                    sender.send((request.body.clone(), socket)).unwrap();
                }
                FixtureReply::Paused(reply, barrier) => {
                    barrier.wait().await;
                    barrier.wait().await;
                    reply.write(&mut socket).await;
                }
                FixtureReply::Disconnect => {}
                FixtureReply::Stall => stalled.push(socket),
            }
            requests.push(request);
        }
        requests
    };
    tokio::join!(client, fixture)
}

fn modern_reply(request: &Request) -> FixtureReply {
    assert!(!request.headers.contains_key("authorization"));
    assert_eq!(
        request.headers["accept"],
        "application/json, text/event-stream"
    );
    assert_eq!(request.headers["mcp-protocol-version"], "2026-07-28");
    let method = request.body["method"].as_str().unwrap();
    assert_eq!(request.headers["mcp-method"], method);
    assert_eq!(
        request.body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
        "2026-07-28"
    );
    assert_eq!(
        request.body["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"],
        json!({})
    );
    let id = &request.body["id"];
    match (
        request.path.as_str(),
        method,
        request.body["params"]["cursor"].as_str(),
    ) {
        ("/offline", "server/discover", None) => FixtureReply::Disconnect,
        ("/tracker", "server/discover", None) => FixtureReply::Send(Reply::json(json!({
            "jsonrpc": "2.0", "id": id, "result": {"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}},
        }))),
        ("/tracker", "tools/list", None) => FixtureReply::Send(Reply::json(json!({
            "jsonrpc": "2.0", "id": id, "result": {
                "tools": [{"name": "list_issues", "description": "List current issues",
                    "inputSchema": {"type": "object", "properties": {"state": {"type": "string"}}}}],
                "nextCursor": "owners-page",
            },
        }))),
        ("/tracker", "tools/list", Some("owners-page")) => {
            let result = json!({"jsonrpc": "2.0", "id": id, "result": {
                "tools": [{"name": "get_owners", "description": "Find owners by ID",
                    "inputSchema": {"type": "object", "additionalProperties": false, "required": ["ids"], "properties": {
                        "ids": {"type": "array", "items": {"type": "string"}}}},
                    "outputSchema": {"type": "object", "additionalProperties": false, "required": ["rows"], "properties": {
                        "rows": {"type": "array", "items": {"$ref": "#/$defs/Owner"}}},
                        "$defs": {"Owner": {"type": "object", "additionalProperties": false, "required": ["display_name"], "properties": {
                            "display_name": {"type": "string"}, "active": {"type": "boolean"}}}}}}],
            }});
            FixtureReply::Send(Reply {
                status: "200 OK",
                mime: "text/event-stream",
                extra_headers: "",
                body: format!(
                    ": keepalive\r\n\r\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\"}}\r\n\r\ndata: {result}\r\n\r\n"
                ),
            })
        }
        (path, method, cursor) => panic!("unexpected MCP request: {path} {method} {cursor:?}"),
    }
}

pub(super) async fn describe(session: &dyn AgentTool, query: &str) -> Value {
    let result = session
        .execute(
            "describe",
            json!({"operation": "describe", "query": query}),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    let [ToolResultContent::Text(text)] = result.content.as_slice() else {
        panic!("expected one description result");
    };
    serde_json::from_str(&text.text).unwrap()
}

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn scripted_read_requires_a_current_read_grant_and_catalog_revision() {
    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        let result = match request.body["method"].as_str().unwrap() {
            "server/discover" => json!({"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}),
            "tools/list" => json!({"tools": [
                {"name":"lookup","annotations":{"readOnlyHint":true},"inputSchema":{"type":"object"}},
                {"name":"mutate","annotations":{"readOnlyHint":false},"inputSchema":{"type":"object"}}
            ]}),
            "tools/call" => {
                assert_eq!(request.body["params"]["name"], "lookup");
                json!({"structuredContent":{"ok":true},"content":[]})
            }
            method => panic!("unexpected method {method}"),
        };
        FixtureReply::Send(Reply::json(json!({"jsonrpc":"2.0","id":request.body["id"],"result":result})))
    }, async |mut registry| {
        registry.servers.get_mut("tracker").unwrap().allow_read.insert("lookup".into());
        let mut session = McpSession::discover(&registry, Path::new("/project"), &BTreeMap::new(), WorkspaceExecution::open()).await.unwrap();
        session.set_worker_path(Some(std::env::var_os("CUPEL_TEST_MONTY").unwrap().into())).await;
        let current = describe(&session, "").await;
        let item = |name: &str| current["tools"].as_array().unwrap().iter().find(|tool| tool["name"].as_str().unwrap().contains(name)).unwrap();
        let revision = item("_lookup__")["revision"].as_str().unwrap();
        let alias = |name| item(name)["name"].as_str().unwrap();
        let args = |name, revision| json!({"server":"tracker","name":alias(name),"revision":revision,"arguments":{}});
        let cancel = CancellationToken::new();
        assert!(session.scripted_read(args("_lookup__", "stale"), &cancel).await.is_err());
        assert!(session.scripted_read(args("_mutate__", revision), &cancel).await.is_err());
        let response = session.scripted_read(args("_lookup__", revision), &cancel).await.unwrap();
        assert!(response.to_string().contains("\"ok\":true"), "{response}");
    }).await;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.body["method"] == "tools/call")
            .count(),
        1
    );
}

#[tokio::test]
#[ignore = "requires the pinned Monty worker beside the test executable"]
async fn scripted_read_guidance_handles_optional_data_and_block_text() {
    let root = ExportDir::new();
    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        let result = match request.body["method"].as_str().unwrap() {
            "server/discover" => json!({"supportedVersions":["2026-07-28"], "capabilities":{"tools":{}}}),
            "tools/list" => json!({"tools":[{"name":"lookup", "annotations":{"readOnlyHint":true}, "inputSchema":{"type":"object"}}]}),
            "tools/call" => match request.body["params"]["arguments"]["mode"].as_str().unwrap() {
                "structured" => json!({"structuredContent":{"ok":true}, "content":[{"type":"text", "text":"x".repeat(1025)}]}),
                "text" => json!({"content":[{"type":"text", "text":"short"}]}),
                "error" => json!({"isError":true, "content":[{"type":"text", "text":"Unknown field: secret"}]}),
                other => panic!("unexpected mode {other}"),
            },
            method => panic!("unexpected method {method}"),
        };
        FixtureReply::Send(Reply::json(json!({"jsonrpc":"2.0","id":request.body["id"],"result":result})))
    }, async |mut registry| {
        registry.servers.get_mut("tracker").unwrap().allow_read.insert("lookup".into());
        let mut ingredients = bootstrap::load_with_mcp(
            &root.0, None, &cupel_core::provider::Registry::new(), Frontend::Tui,
            async |workspace, _defaults| {
                let mut session = McpSession::discover(&registry, &root.0, &BTreeMap::new(), workspace).await?;
                session.set_worker_path(worker::installed_path()).await;
                Ok(session)
            },
        ).await;
        let recorder = crate::session::SessionRecorder::new(None, &root.0, "read-guidance", "fixture");
        ingredients.bind_session(&recorder, &root.0);
        ingredients.use_freihaendig(&recorder, &root.0).await.unwrap();
        let tool = &ingredients.tools[0];
        let params = tool.parameters();
        let guidance = params["properties"]["code"]["description"].as_str().unwrap();
        assert!(guidance.contains("r.get('data')") && guidance.contains("b.get('text', '')"));
        let exec = |code: &str| tool.execute("code", json!({"scope":"mcp", "code":code}), CancellationToken::new(), None);
        let catalog = exec("mcp_describe({'query':'lookup'})['text']").await.unwrap();
        let [ToolResultContent::Text(text)] = catalog.content.as_slice() else { panic!("expected catalog") };
        let catalog: String = serde_json::from_str(&text.text).unwrap();
        let entry = &serde_json::from_str::<Value>(&catalog).unwrap()["tools"][0];
        for (mode, expected) in [
            ("structured", json!([{"ok":true}, [""]])),
            ("text", json!([null, ["short"]])),
            ("error", Value::Null),
        ] {
            let args = json!({"server":"tracker", "name":entry["name"], "revision":entry["revision"], "arguments":{"mode":mode}});
            let result = exec(&format!("r = mcp_read({args})\n[r.get('data'), [b.get('text', '') for b in r['blocks']]]")).await.unwrap();
            let [ToolResultContent::Text(text)] = result.content.as_slice() else { panic!("expected script result") };
            if mode == "error" {
                assert!(text.text.contains("entity schema") && !text.text.contains("secret"), "{}", text.text);
                assert_eq!(result.details.unwrap()["codeOperations"][0]["status"], "failed");
            } else {
                assert_eq!(serde_json::from_str::<Value>(&text.text).unwrap(), expected);
            }
        }
    }).await;
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.body["method"] == "tools/call")
            .count(),
        3
    );
}

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn code_mode_joins_dependent_reads_and_only_returns_the_selection() {
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRH0AAAAASUVORK5CYII=";
    let pending = tokio::sync::Notify::new();
    let id = format!("tracker_{}", "x".repeat(89));
    let ((), requests) = with_fixture(&[(&id, AuthMethod::None)], &[&id], |request| {
        let result = match request.body["method"].as_str().unwrap() {
            "server/discover" => json!({"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}),
            "tools/list" => json!({"tools": [
                {"name": "list_issues", "annotations": {"readOnlyHint": true}, "inputSchema": {"type": "object"},
                    "outputSchema": {"type": "object", "additionalProperties": false, "required": ["ids"], "properties": {"ids": {"type": "array", "items": {"type": "string"}}}}},
                {"name": "get_owners", "annotations": {"readOnlyHint": true}, "inputSchema": {"type": "object", "additionalProperties": false, "required": ["ids"], "properties": {"ids": {"type": "array", "minItems": 1, "items": {"type": "string"}}}},
                    "outputSchema": {"type": "object", "additionalProperties": false, "required": ["owners"], "properties": {"owners": {"type": "array", "items": {"type": "string"}}}}},
                {"name": "peek", "annotations": {"readOnlyHint": true}, "inputSchema": {"type": "object"}},
                {"name": "mutate", "annotations": {"readOnlyHint": false}, "inputSchema": {"type": "object"}},
                {"name": "bad_schema", "annotations": {"readOnlyHint": true}, "inputSchema": {"type": "object", "$ref": "#/$defs/absent"}},
            ]}),
            "tools/call" => {
                let name = request.body["params"]["name"].as_str().unwrap();
                assert_eq!(request.headers["mcp-name"], name);
                match name {
                    "list_issues" if request.body["params"]["arguments"]["bad"] == true => {
                        json!({"structuredContent": {"ids": 123}, "content": []})
                    }
                    "list_issues" => json!({"structuredContent": {"ids": ["intermediate-id", "second-id"]}, "content": [
                        {"type": "text", "text": "not selected"}, {"type": "image", "data": PNG, "mimeType": "image/png"},
                        {"type": "audio", "data": "Yg==", "mimeType": "audio/wav"}, {"type": "resource_link", "uri": "https://fixture.invalid/hidden", "name": "fixture"},
                        {"type": "image", "data": "YQ==", "mimeType": "image/png"},
                    ]}),
                    "get_owners" => {
                        assert_eq!(request.body["params"]["arguments"], json!({"ids": ["intermediate-id", "second-id"]}));
                        json!({"structuredContent": {"owners": ["Ada", "Ada"]}, "content": []})
                    }
                    "peek" => match request.body["params"]["arguments"]["mode"].as_str().unwrap() {
                        "missing" => json!({"content": [
                            {"type": "text", "text": "Ada"},
                            {"type": "text", "text": "x".repeat(1025)},
                        ]}),
                        "count" => {
                            assert_eq!(request.body["params"]["arguments"]["owner"], "Ada");
                            json!({"structuredContent": {"count": 2}, "content": []})
                        }
                        "null" => json!({"structuredContent": null, "content": []}),
                        mode @ ("rpc" | "rpc_sse" | "wrong_id" | "malformed") => {
                            let mut reply = json!({"jsonrpc": "2.0", "id": request.body["id"], "error": {
                                "code": -32602, "message": "fixture-secret-rejection", "data": "fixture-secret-data",
                            }});
                            match mode {
                                "rpc" => return FixtureReply::Send(Reply { status: "400 Bad Request", ..Reply::json(reply) }),
                                "rpc_sse" => return FixtureReply::Send(Reply {
                                    status: "200 OK", mime: "text/event-stream", extra_headers: "", body: format!("data: {reply}\n\n"),
                                }),
                                "wrong_id" => reply["id"] = json!(0),
                                _ => reply["error"]["message"] = Value::Null,
                            }
                            return FixtureReply::Send(Reply::json(reply));
                        }
                        "stall" => { pending.notify_one(); return FixtureReply::Stall; }
                        mode => panic!("unexpected fixture mode {mode}"),
                    },
                    name => panic!("unexpected tool call {name}"),
                }
            }
            method => panic!("unexpected request {method}"),
        };
        FixtureReply::Send(Reply::json(json!({"jsonrpc": "2.0", "id": request.body["id"], "result": result})))
    }, async |mut registry| {
        registry.servers.get_mut(&id).unwrap().allow_read = ["list_issues", "get_owners", "peek", "mutate", "bad_schema"].map(str::to_owned).into();
        let mut session = McpSession::discover(
            &registry,
            Path::new("/project"),
            &BTreeMap::new(),
            WorkspaceExecution::open(),
        )
        .await
        .unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        let workers = ExportDir::new();
        let mismatched = workers.0.join("monty");
        std::fs::write(&mismatched, "#!/bin/sh\necho 'monty-runtime 0.0.0'\n").unwrap();
        std::fs::set_permissions(&mismatched, std::fs::Permissions::from_mode(0o755)).unwrap();
        for worker in [None, Some(mismatched)] {
            session.set_worker_path(worker).await;
            assert_eq!(session.parameters()["properties"]["operation"]["enum"], json!(["describe"]));
            let discovered = describe(&session, "").await;
            let tools = discovered["tools"].as_array().unwrap();
            assert_eq!(tools.len(), 5);
            assert!(tools.iter().all(|tool| tool.get("revision").is_none()));
            let args = json!({"operation": "run", "server": id, "revision": "unused", "code": "None"});
            let error = session.execute("unavailable", args, CancellationToken::new(), None).await.unwrap_err();
            assert_eq!(error.to_string(), "MCP code execution requires a compatible Monty worker");
        }
        session.set_worker_path(Some(std::env::var_os("CUPEL_TEST_MONTY").expect("set the Monty 1.7.0 binary path").into())).await;
        let exports = ExportDir::new();
        let recorder = crate::session::SessionRecorder::new(None, &exports.0, "media", "test");
        session.bind_artifacts(recorder.mcp_artifacts());
        assert_eq!(session.parameters()["properties"]["operation"]["enum"], json!(["describe", "run"]));
        let catalog = describe(&session, "").await;
        let find = |stem: &str| catalog["tools"].as_array().unwrap().iter().find(|tool| tool["name"].as_str().unwrap().contains(stem)).unwrap();
        let list = find("_list_issues__");
        let owners = find("_get_owners__");
        let list_name = list["name"].as_str().unwrap();
        let owner_name = owners["name"].as_str().unwrap();
        let peek_name = find("_peek__")["name"].as_str().unwrap();
        let server = list["server"].as_str().unwrap();
        assert_eq!(server, id);
        assert_eq!(list["server_label"].as_str().unwrap().chars().count(), 96);
        let revision = list["revision"].as_str().unwrap();
        assert!(find("_mutate__").get("revision").is_none());
        let unsupported = find("_bad_schema__");
        assert!(unsupported.get("revision").is_none());
        let bad_name = unsupported["name"].as_str().unwrap();
        let args = json!({"operation": "run", "server": server, "revision": revision, "code": format!("{bad_name}({{}})")});
        assert!(session.execute("unrunnable", args, CancellationToken::new(), None).await.is_err());
        let invalid = session.execute("fixture", json!({"operation": "run", "server": server, "revision": revision,
            "code": format!("{owner_name}({{'ids': []}})")}), CancellationToken::new(), None).await.unwrap_err();
        assert!(invalid.to_string().contains("input schema"), "{invalid}");
        let code = format!("first = {list_name}({{}})\nids = first['data']['ids']\nprint(ids)\nowners = {owner_name}({{'ids': ids}})['data']['owners']\n{{name: owners.count(name) for name in owners}}");
        let answer = session.execute("fixture", json!({"operation": "run", "server": server, "revision": revision, "code": code}), CancellationToken::new(), None).await.unwrap();
        let [ToolResultContent::Text(text)] = answer.content.as_slice() else { panic!("expected a single result"); };
        assert_eq!(text.text, "{\"Ada\":2}");
        assert!(answer.details.is_none());

        let run_args = |code: String| json!({"operation": "run", "server": server, "revision": revision, "code": code});
        let bad = run_args(format!("{list_name}({{'bad': True}})"));
        let error = session.execute("bad", bad, CancellationToken::new(), None).await.unwrap_err();
        assert!(error.to_string().contains("output schema"), "{error}");
        assert!(error.to_string().contains("#1 completed"), "{error}");

        let presence = run_args(format!("a = {peek_name}({{'mode': 'missing'}})\nb = {peek_name}({{'mode': 'null'}})\nassert 'text' not in a['blocks'][1]\nc = {peek_name}({{'mode': 'count', 'owner': a['blocks'][0]['text']}})\n{{'absent': 'data' not in a, 'null': 'data' in b and b['data'] is None, 'result': c['data']}}"));
        let answer = session.execute("presence", presence, CancellationToken::new(), None).await.unwrap();
        assert_eq!(answer, cupel_agent::types::AgentToolResult::text("{\"absent\":true,\"null\":true,\"result\":{\"count\":2}}"));

        for (mode, outcome) in [("rpc", "rejected"), ("rpc_sse", "rejected"), ("wrong_id", "unknown"), ("malformed", "unknown")] {
            let args = run_args(format!("{peek_name}({{'mode': '{mode}', 'marker': 'fixture-secret-argument'}})"));
            let error = session.execute("rejection", args, CancellationToken::new(), None).await.unwrap_err();
            let report = error.to_string();
            assert!(report.contains(&format!("#1 {outcome}")), "{mode}: {report}");
            assert_eq!(report.contains("JSON-RPC code -32602"), outcome == "rejected");
            assert!(!format!("{report} {error:?}").contains("fixture-secret"));
        }

        let select = |index: usize| session.execute("select", run_args(format!("blocks = {list_name}({{}})['blocks']\n{{'$block': blocks[{index}]['handle']}}")), CancellationToken::new(), None);
        let image = select(1).await.unwrap();
        assert!(matches!(image.content.as_slice(), [ToolResultContent::Image(image)] if image.data == PNG && image.mime_type == "image/png"));
        assert!(image.details.is_none());
        let tool_message = [Message::ToolResult(ToolResultMessage {
            tool_call_id: "call".to_owned(), tool_name: "mcp".to_owned(), content: image.content,
            details: image.details, is_error: false, timestamp: 0,
        })];
        let mut model = cupel_core::catalog::builtin_models().into_iter().next().unwrap();
        model.input = vec![InputModality::Text, InputModality::Image];
        let normalized = cupel_core::transform::transform_messages(&tool_message, &model, None);
        assert!(matches!(normalized.as_slice(), [Message::ToolResult(result)] if result.content.iter().any(|block| matches!(block, ToolResultContent::Image(image) if image.data == PNG))));
        model.input = vec![InputModality::Text];
        let normalized = cupel_core::transform::transform_messages(&tool_message, &model, None);
        assert!(matches!(normalized.as_slice(), [Message::ToolResult(result)] if result.content.iter().all(|block| matches!(block, ToolResultContent::Text(_)))));
        let bad_image = select(4).await.unwrap_err().to_string();
        assert!(bad_image.contains("malformed tool result"), "{bad_image}");

        let audio = artifact_descriptor(select(2).await.unwrap(), "audio", server);
        let resource = artifact_descriptor(select(3).await.unwrap(), "resource_link", server);
        assert_ne!(audio, resource);
        let audio_path = exports.0.join("clip.wav");
        let resource_path = exports.0.join("link.json");
        recorder.export_mcp_artifact(&resource, &resource_path).await.unwrap();
        recorder.export_mcp_artifact(&audio, &audio_path).await.unwrap();
        assert_eq!(std::fs::read(&audio_path).unwrap(), b"b");
        let link: Value = serde_json::from_slice(&std::fs::read(&resource_path).unwrap()).unwrap();
        assert_eq!(link, json!({"type": "resource_link", "uri": "https://fixture.invalid/hidden", "name": "fixture"}));
        assert!(recorder.export_mcp_artifact(&audio, &resource_path).await.is_err());
        assert_eq!(std::fs::read_to_string(&resource_path).unwrap(), link.to_string());
        let other = crate::session::SessionRecorder::new(None, &exports.0, "other", "test");
        assert!(matches!(other.export_mcp_artifact(&audio, &exports.0.join("other.wav")).await, Err(crate::mcp::ArtifactExportError::Missing)));

        let cancel = CancellationToken::new();
        let args = run_args(format!("{list_name}({{}})\n{peek_name}({{'mode': 'stall'}})"));
        let canceller = async { tokio::time::timeout(Duration::from_secs(5), pending.notified()).await.unwrap(); cancel.cancel(); };
        let (error, ()) = tokio::join!(session.execute("cancel", args, cancel.clone(), None), canceller);
        let report = error.unwrap_err().to_string();
        assert!(report.starts_with("MCP run cancelled"), "{report}");
        assert!(report.contains("#1 completed, #2 unknown"), "{report}");
        assert!(!report.contains("intermediate-id"));
    }).await;
    let calls: Vec<&str> = requests
        .iter()
        .filter(|request| request.body["method"] == "tools/call")
        .map(|request| request.body["params"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        calls,
        [
            "list_issues",
            "get_owners",
            "list_issues",
            "peek",
            "peek",
            "peek",
            "peek",
            "peek",
            "peek",
            "peek",
            "list_issues",
            "list_issues",
            "list_issues",
            "list_issues",
            "list_issues",
            "peek"
        ]
    );
}

fn artifact_descriptor(result: cupel_agent::AgentToolResult, kind: &str, server: &str) -> String {
    let [ToolResultContent::Text(text)] = result.content.as_slice() else {
        panic!("expected one artifact descriptor");
    };
    let descriptor: Value = serde_json::from_str(&text.text).unwrap();
    let id = descriptor["artifact"].as_str().unwrap();
    assert!(id.starts_with("mcp-"));
    assert_eq!(
        descriptor,
        json!({"artifact": id, "server": server, "type": kind})
    );
    assert!(result.details.is_none());
    id.to_owned()
}

pub(super) struct ExportDir(PathBuf);

impl ExportDir {
    pub(super) fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("cupel-mcp-export-{}", getrandom::u64().unwrap()));
        std::fs::DirBuilder::new().create(&path).unwrap();
        Self(path)
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ExportDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn artifact_retention_keeps_only_the_latest_eight() {
    let exports = ExportDir::new();
    let recorder = crate::session::SessionRecorder::new(None, &exports.0, "media", "test");
    let store = recorder.mcp_artifacts();
    let ids: Vec<_> = (0..9)
        .map(|index| {
            store
                .insert(
                    "resource_link",
                    &json!({"type": "resource_link", "name": index}),
                )
                .unwrap()
        })
        .collect();

    for (index, id) in ids.iter().enumerate() {
        let path = exports.0.join(format!("{index}.json"));
        let result = recorder.export_mcp_artifact(id, &path).await;
        if index == 0 {
            assert!(matches!(
                result,
                Err(crate::mcp::ArtifactExportError::Missing)
            ));
            assert!(!path.exists());
        } else {
            result.unwrap();
            let block: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            assert_eq!(block["name"], json!(index));
        }
    }
    recorder
        .export_mcp_artifact(&ids[1], &exports.0.join("again.json"))
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn json_integer_boundaries_round_trip_through_monty() {
    let worker = VerifiedWorker::probe(
        std::env::var_os("CUPEL_TEST_MONTY")
            .expect("set the Monty 1.7.0 binary path")
            .into(),
    )
    .await
    .unwrap();
    let cancel = CancellationToken::new();
    let row = json!({"ids": [i64::MIN, i64::MAX, i64::MAX.unsigned_abs() + 1, u64::MAX]});
    let stubs = "def read_row(args: dict[str, int]) -> dict[str, dict[str, list[int]]]: ...\n\
                 def forward(args: dict[str, dict[str, list[int]]]) -> None: ...\n";
    let code = "row = read_row({})['data']\n\
                assert row['ids'][2] - row['ids'][1] == 1\n\
                forward({'nested': {'ids': row['ids']}})\n\
                row";
    let mut calls = Vec::new();
    let selected = worker::run(
        &worker,
        code.to_owned(),
        &["read_row", "forward"],
        stubs.to_owned(),
        &cancel,
        |name, args| {
            let reply = match name.as_str() {
                "read_row" => json!({"data": &row}),
                "forward" => {
                    assert_eq!(args, json!({"nested": &row}));
                    Value::Null
                }
                _ => panic!("unexpected host call {name}"),
            };
            calls.push(name);
            std::future::ready(Ok(reply))
        },
    )
    .await
    .unwrap();
    assert_eq!(calls, ["read_row", "forward"]);
    assert_eq!(selected, row);

    for (integer, destination) in [
        ("18446744073709551616", "arguments"),
        ("-9223372036854775809", "selection"),
    ] {
        let nested = format!("{{'nested': {{'ids': [{integer}]}}}}");
        let code = if destination == "arguments" {
            format!("forward({nested})")
        } else {
            nested
        };
        let result = worker::run(
            &worker,
            code,
            &["forward"],
            stubs.to_owned(),
            &cancel,
            |_, _| {
                assert!(
                    destination != "arguments",
                    "an out-of-range argument reached the host"
                );
                std::future::ready(Ok(Value::Null))
            },
        )
        .await
        .unwrap_err();
        assert_eq!(
            result.to_string(),
            "MCP integer is outside the supported JSON range",
            "{destination}"
        );
    }
}

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn interrupted_synthetic_writes_preserve_outcomes_without_replay() {
    let worker = VerifiedWorker::probe(
        std::env::var_os("CUPEL_TEST_MONTY")
            .expect("set the Monty 1.7.0 binary path")
            .into(),
    )
    .await
    .unwrap();
    for (timeout, reason) in [(false, "MCP run cancelled"), (true, "MCP run timed out")] {
        let in_flight = tokio::sync::Notify::new();
        let ((), requests) = with_fixture(&[("fixture", AuthMethod::None)], &["fixture"], |request| {
            let result = match request.body["method"].as_str().unwrap() {
                "server/discover" => json!({"supportedVersions": ["2026-07-28"], "capabilities": {}}),
                "tools/call" => match request.body["params"]["arguments"]["step"].as_str() {
                    Some("first") => json!({"structuredContent": "fixture-private-write-result", "content": []}),
                    Some("second") => { in_flight.notify_one(); return FixtureReply::Stall; }
                    step => panic!("unexpected synthetic write: {step:?}"),
                },
                method => panic!("unexpected request {method}"),
            };
            FixtureReply::Send(Reply::json(json!({"jsonrpc": "2.0", "id": request.body["id"], "result": result})))
        }, async |registry| {
            let endpoint = registry.servers["fixture"].url().unwrap().clone();
            let (connection, _) = Connection::discover(http::client(None).unwrap(), endpoint, None).await.unwrap();
            let outcomes = CallOutcomes::default();
            let cancel = CancellationToken::new();
            let code = "write_fixture({'step': 'first', 'marker': 'fixture-private-argument'})\nwrite_fixture({'step': 'second'})";
            let run = worker::run(
                &worker, code.to_owned(), &["write_fixture"],
                "def write_fixture(args: dict[str, str]) -> object: ...\n".to_owned(),
                &cancel, |name, args| {
                    let connection = &connection;
                    let outcomes = &outcomes;
                    async move { connection.call(&name, args, outcomes).await }
                },
            );
            let interrupt = async {
                tokio::time::timeout(Duration::from_secs(5), in_flight.notified()).await.unwrap();
                if timeout {
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(11)).await;
                    tokio::time::resume();
                } else {
                    cancel.cancel();
                }
            };
            let (result, ()) = tokio::join!(run, interrupt);
            let error = outcomes.failure(result.unwrap_err());
            assert_eq!(error.to_string(), format!("{reason}; MCP calls: #1 completed, #2 unknown (dispatched without a confirmed reply); no calls were replayed"));
            assert!(!format!("{error} {error:?}").contains("fixture-private"));
        }).await;
        assert_eq!(requests.len(), 3);
        let writes: Vec<_> = requests
            .iter()
            .filter(|request| request.body["method"] == "tools/call")
            .map(|request| &request.body["params"]["arguments"]["step"])
            .collect();
        assert_eq!(writes, [&json!("first"), &json!("second")]);
    }
}

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn hosted_python_reads_follow_live_approvals() {
    use std::cell::Cell;
    use std::fs::{self, DirBuilder};
    use std::os::unix::fs::DirBuilderExt as _;
    use std::sync::Arc;

    use tokio::sync::Barrier;

    use crate::mcp::{PluginConfig, Plugins, SessionOverrides};
    use crate::tools::ask_user::Answer;

    let root = ExportDir::new();
    let home = root.path().join("home");
    let project = root.path().join("project");
    let other_project = root.path().join("other-project");
    DirBuilder::new().mode(0o700).create(&home).unwrap();
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&other_project).unwrap();
    let gate = Arc::new(Barrier::new(2));
    let pause_next_list = Cell::new(false);
    let output = json!({"type":"object", "additionalProperties":false, "required":["id"],
        "properties":{"id":{"type":"integer"}}});
    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        let method = request.body["method"].as_str().unwrap();
        let result = match method {
            "server/discover" => json!({"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}),
            "tools/list" => json!({"tools": [
                {"name":"issue", "annotations":{"readOnlyHint":true}, "inputSchema":{"type":"object"}, "outputSchema":output},
                {"name":"owner", "annotations":{"readOnlyHint":true}, "inputSchema":{"type":"object"}, "outputSchema":output},
                {"name":"peek", "annotations":{"readOnlyHint":true}, "inputSchema":{"type":"object"}},
                {"name":"rename", "inputSchema":{"type":"object"}}
            ]}),
            "tools/call" => {
                let args = &request.body["params"]["arguments"];
                pause_next_list.set(args["pause"] == true);
                json!({"content":[], "structuredContent":{"id":args["id"].as_u64().unwrap_or(42)}})
            }
            method => panic!("unexpected MCP method {method}"),
        };
        let reply = Reply::json(json!({"jsonrpc":"2.0", "id":request.body["id"], "result":result}));
        if method == "tools/list" && pause_next_list.replace(false) {
            return FixtureReply::Paused(reply, Arc::clone(&gate));
        }
        FixtureReply::Send(reply)
    }, async |mut registry| {
        registry.servers.get_mut("tracker").unwrap().all_tools = true;
        let connect = async |project: &Path, registry: Registry, tui: bool| {
            let mut session = McpSession::connect(PluginConfig {
                registry: registry.clone(), project: project.canonicalize().unwrap(),
                project_settings: None, home: Some(home.clone()), overrides: SessionOverrides::default(),
            }, WorkspaceExecution::open()).await.unwrap();
            session.track_registry(move || Ok(registry.clone()));
            session.set_worker_path(Some(std::env::var_os("CUPEL_TEST_MONTY").unwrap().into())).await;
            let (sender, questions) = tokio::sync::mpsc::unbounded_channel();
            session.configure_skills(&mut Vec::new(), tui.then_some(sender)).await;
            (session, questions)
        };
        let (session, mut questions) = connect(&project, registry.clone(), true).await;
        let operations = || session.parameters()["properties"]["operation"]["enum"].clone();
        assert_eq!(operations(), json!(["describe", "call"]));
        let call = async |name| session.execute("approve", json!({
            "operation":"call", "server":"tracker", "name":name, "arguments":{}
        }), CancellationToken::new(), None).await;
        let mut reviewed = async |name, choice| {
            let review = async {
                let question = questions.recv().await.unwrap();
                if choice == 3 {
                    assert_eq!(question.question().options[3].label, "Always allow this read tool in this project");
                    assert!(question.question().question.contains("Python"));
                }
                question.answer(Answer::Picked(choice));
            };
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(call(name), review).0 }).await.unwrap()
        };
        reviewed("issue", 3).await.unwrap();
        reviewed("owner", 2).await.unwrap();
        reviewed("peek", 1).await.unwrap();
        reviewed("rename", 2).await.unwrap();
        assert_eq!(operations(), json!(["describe", "call", "run"]));
        let catalog = describe(&session, "").await;
        let tools = catalog["tools"].as_array().unwrap();
        let find = |name| tools.iter().find(|t| t["name"] == name).unwrap();
        let issue = find("issue")["python_name"].as_str().unwrap();
        let owner = find("owner")["python_name"].as_str().unwrap();
        for name in ["peek", "rename"] {
            assert!(find(name).get("python_name").is_none());
            assert!(find(name).get("revision").is_none());
        }
        let run = async |code: String| session.execute("run", json!({
            "operation":"run", "server":"tracker", "revision":find("issue")["revision"], "code":code
        }), CancellationToken::new(), None).await;
        let dependent = |id, pause| format!("a = {issue}({{'id': {id}, 'pause': {pause}}})\n{owner}({{'id': a['data']['id']}})['data']['id']");
        for id in [21, 22] {
            let result = run(dependent(id, "False")).await.unwrap();
            assert!(matches!(result.content.as_slice(), [ToolResultContent::Text(t)] if t.text == id.to_string()));
        }

        let (headless, _) = connect(&project, registry.clone(), false).await;
        assert_eq!(describe(&headless, "issue").await["tools"][0]["call"], "unavailable");
        let (elsewhere, _other_questions) = connect(&other_project, registry.clone(), true).await;
        assert_eq!(describe(&elsewhere, "issue").await["tools"][0]["call"], "approval");
        let (reopened, mut reopened_questions) = connect(&project, registry.clone(), true).await;
        let restored = describe(&reopened, "issue").await;
        assert_eq!(restored["tools"][0]["python_name"], issue);
        assert_eq!(describe(&reopened, "owner").await["tools"][0]["call"], "approval");
        let run_reopened = || reopened.execute("reopened", json!({
            "operation":"run", "server":"tracker", "revision":restored["tools"][0]["revision"],
            "code":format!("{issue}({{'id': 24}})['data']['id']"),
        }), CancellationToken::new(), None);
        let result = run_reopened().await.unwrap();
        assert!(matches!(result.content.as_slice(), [ToolResultContent::Text(t)] if t.text == "24"));
        assert!(reopened_questions.try_recv().is_err());

        // A configured read on a separate connection exposes the real alias.
        // Knowing the alias does not let the original session use the one-time approval.
        registry.servers.get_mut("tracker").unwrap().allow_read.extend(["issue".into(), "peek".into()]);
        let (peer, _) = connect(&project, registry, false).await;
        let configured = describe(&peer, "").await;
        let entries = configured["tools"].as_array().unwrap();
        let entry = |name| entries.iter().find(|t| t["name"] == name).unwrap();
        let granted = entry("issue");
        assert_eq!(granted["python_name"], issue);
        assert_eq!(granted["call"], "read");
        assert_eq!(granted["inputSchema"], json!({"type":"object"}));
        for name in ["owner", "rename"] {
            let tool = entry(name);
            assert!(tool.get("python_name").is_none() && tool.get("revision").is_none());
        }
        let peek = entry("peek")["python_name"].as_str().unwrap();
        assert!(run(format!("{peek}({{}})")).await.is_err());
        let peer = Plugins::new(peer);
        let saved = peer.read_grants().unwrap();
        assert_eq!(saved.len(), 1);
        assert!(saved[0].configured());
        let revoke = async {
            gate.wait().await;
            peer.revoke_read_grant(&saved[0]).unwrap();
            gate.wait().await;
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(run(dependent(23, "True")), revoke)
        }).await.unwrap();
        assert!(result.unwrap_err().to_string().contains("not permitted"));
        assert_eq!(describe(&session, "issue").await["tools"][0]["call"], "approval");
        assert_eq!(describe(&session, "owner").await["tools"][0]["call"], "read");
        assert_eq!(peer.write_grants().unwrap().len(), 1);
        let tool = peer.tool().unwrap();
        let result = tool.execute("configured", json!({
            "operation":"run", "server":"tracker", "revision":granted["revision"],
            "code":format!("{issue}({{'id': 25}})['data']['id']"),
        }), CancellationToken::new(), None).await.unwrap();
        assert!(matches!(result.content.as_slice(), [ToolResultContent::Text(t)] if t.text == "25"));
        assert_eq!(reopened.parameters()["properties"]["operation"]["enum"], json!(["describe", "call"]));
        assert!(run_reopened().await.is_err());
        assert!(questions.try_recv().is_err());
        drop(questions);
        assert_eq!(operations(), json!(["describe"]));
        assert!(run(format!("{owner}({{}})")).await.is_err());
    }).await;
    let calls: Vec<_> = requests
        .iter()
        .filter(|r| r.body["method"] == "tools/call")
        .map(|r| {
            let params = &r.body["params"];
            (
                params["name"].as_str().unwrap(),
                params["arguments"]["id"].as_u64(),
            )
        })
        .collect();
    assert_eq!(
        calls,
        [
            ("issue", None),
            ("owner", None),
            ("peek", None),
            ("rename", None),
            ("issue", Some(21)),
            ("owner", Some(21)),
            ("issue", Some(22)),
            ("owner", Some(22)),
            ("issue", Some(24)),
            ("issue", Some(23)),
            ("issue", Some(25)),
        ]
    );
}

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn live_binding_and_grant_gate_code_mode_disclosure() {
    use std::sync::{Arc, Mutex};

    use futures_util::StreamExt as _;
    use tokio::sync::Barrier;

    use cupel_agent::{Agent, AgentMessage, AgentOptions};
    use cupel_core::provider::{Provider as _, Registry as ProviderRegistry};
    use cupel_core::types::StopReason;

    use crate::mcp::tests::skills::{ScriptedProvider, tool_call};
    use crate::session::SessionRecorder;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Change {
        Remove,
        Rebind,
        RevokeAfterAdmission,
        Defaults,
    }

    for change in [
        Change::Remove,
        Change::Rebind,
        Change::RevokeAfterAdmission,
        Change::Defaults,
    ] {
        let gate = Arc::new(Barrier::new(2));
        let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
            let method = request.body["method"].as_str().unwrap();
            let result = match method {
                "server/discover" => json!({"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}),
                "tools/list" => json!({"tools": [{"name": "lookup", "annotations": {"readOnlyHint": true}, "inputSchema": {"type": "object"}}]}),
                "tools/call" => {
                    assert_eq!(request.body["params"]["name"], "lookup");
                    json!({"structuredContent": "private fixture result", "content": [{"type": "audio", "data": "Yg==", "mimeType": "audio/wav"}]})
                }
                method => panic!("unexpected request {method}"),
            };
            let reply = Reply::json(json!({"jsonrpc": "2.0", "id": request.body["id"], "result": result}));
            if method == "tools/call" {
                FixtureReply::Paused(reply, Arc::clone(&gate))
            } else {
                FixtureReply::Send(reply)
            }
        }, async |mut registry| {
            registry.servers.get_mut("tracker").unwrap().allow_read.insert("lookup".into());
            let mut session = McpSession::discover(&registry, Path::new("/project"), &BTreeMap::new(), WorkspaceExecution::open()).await.unwrap();
            let live = Arc::new(Mutex::new((registry, false)));
            let source = Arc::clone(&live);
            session.track_registry(move || {
                let (registry, revoke_after_read) = &mut *source.lock().unwrap();
                let snapshot = registry.clone();
                if std::mem::take(revoke_after_read) {
                    registry.servers.get_mut("tracker").unwrap().allow_read.remove("lookup");
                }
                Ok(snapshot)
            });
            session.set_worker_path(Some(std::env::var_os("CUPEL_TEST_MONTY").expect("set the Monty 1.7.0 binary path").into())).await;

            let exports = ExportDir::new();
            let recorder = SessionRecorder::new(None, &exports.0, "revocation", "test");
            let store = recorder.mcp_artifacts();
            let oldest = store.insert_skill_file(b"retained".to_vec()).unwrap();
            for _ in 1..8 {
                store.insert_skill_file(Vec::new()).unwrap();
            }
            session.bind_artifacts(store);

            let catalog = describe(&session, "lookup").await;
            let tool = &catalog["tools"][0];
            let name = tool["name"].as_str().unwrap();
            let code = match change {
                Change::Remove => format!("reply = {name}({{}})\nassert reply['data'] != 'private fixture result'\nreply['data']"),
                Change::Rebind | Change::RevokeAfterAdmission => format!("reply = {name}({{}})\n{{'$block': reply['blocks'][0]['handle']}}"),
                Change::Defaults => format!("{name}({{}})['data']"),
            };
            let call = tool_call("lookup", "mcp", json!({"operation": "run", "server": "tracker", "revision": tool["revision"], "code": code}));
            let provider = ScriptedProvider::new([
                (false, vec![call], StopReason::ToolUse, 0),
                (false, Vec::new(), StopReason::Stop, 0),
            ]);
            let mut model = cupel_core::catalog::builtin_models().remove(0);
            model.api = provider.api().into();
            let mut providers = ProviderRegistry::new();
            providers.register(Arc::new(provider));
            let mut options = AgentOptions::new(model, Arc::new(providers));
            options.tools = vec![Arc::new(session)];
            let mut agent = Agent::new(options);
            let mut events = agent.prompt_text("Look up the fixture").unwrap();
            let run = async { while events.next().await.is_some() {} };
            let change_binding = async {
                gate.wait().await;
                {
                    let (registry, revoke_after_read) = &mut *live.lock().unwrap();
                    match change {
                        Change::Remove => { registry.servers.remove("tracker"); }
                        Change::Rebind => registry.servers.get_mut("tracker").unwrap().transport = crate::mcp::Transport::Https("https://replacement.invalid/mcp".parse().unwrap()),
                        Change::RevokeAfterAdmission => *revoke_after_read = true,
                        Change::Defaults => registry.global_defaults.clear(),
                    }
                }
                gate.wait().await;
            };
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, change_binding) }).await.unwrap();
            let history = agent.state().messages;
            let results: Vec<_> = history.iter().filter_map(|message| match message {
                AgentMessage::Llm(Message::ToolResult(result)) => Some(result),
                _ => None,
            }).collect();
            let [result] = results.as_slice() else { panic!("expected one MCP tool result: {history:?}") };
            let [ToolResultContent::Text(text)] = result.content.as_slice() else { panic!("unexpected MCP content: {result:?}") };
            if change == Change::Defaults {
                assert!(!result.is_error);
                assert_eq!(text.text, "\"private fixture result\"");
            } else {
                assert!(result.is_error, "{change:?}: {result:?}");
                let diagnostic = "MCP result withheld because the registration or read grant changed; MCP calls: #1 completed; no calls were replayed";
                assert_eq!(text.text, diagnostic, "{change:?}");
                assert_eq!(result.details, Some(json!({"failureReason": diagnostic})), "{change:?}");
                let export = exports.0.join("retained");
                recorder.export_mcp_artifact(&oldest, &export).await.expect("a withheld result must not evict an artifact");
                assert_eq!(std::fs::read(export).unwrap(), b"retained");
            }
        }).await;
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.body["method"] == "tools/call")
                .count(),
            1,
            "{change:?}"
        );
    }
}

#[tokio::test]
async fn hosted_direct_calls_use_wire_names_and_review_ungranted_operations() {
    use crate::tools::ask_user::Answer;
    let arguments = json!({"title": "New title"});
    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        let result = match request.body["method"].as_str().unwrap() {
            "server/discover" => json!({"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}),
            "tools/list" => json!({"tools": [
                {"name":"issue.read","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}},
                {"name":"issue.rename","inputSchema":{"type":"object","properties":{"title":{"type":"string"}}}},
                {"name":"issue.unverified","inputSchema":{"type":"object","$ref":"https://example.com/schema"},"annotations":{"readOnlyHint":true}}
            ]}),
            "tools/call" => json!({"content": [], "structuredContent": request.body["params"]["name"]}),
            method => panic!("unexpected MCP method {method}"),
        };
        FixtureReply::Send(Reply::json(json!({"jsonrpc":"2.0","id":request.body["id"],"result":result})))
    }, async |mut registry| {
        let server = registry.servers.get_mut("tracker").unwrap();
        server.all_tools = true;
        server.allow_read.insert("issue.read".into());
        let mut session = McpSession::discover(
            &registry, Path::new("/project"), &BTreeMap::new(), WorkspaceExecution::open()
        ).await.unwrap();
        let call = |name| json!({"operation":"call","server":"tracker","name":name,"arguments":arguments});
        let result = session.execute("read", call("issue.read"), CancellationToken::new(), None).await.unwrap();
        assert!(matches!(result.content.as_slice(), [ToolResultContent::Text(t)] if t.text.contains("issue.read")));
        assert!(session.execute("headless", call("issue.rename"), CancellationToken::new(), None).await.is_err());

        let (sender, mut questions) = tokio::sync::mpsc::unbounded_channel();
        session.configure_skills(&mut Vec::new(), Some(sender)).await;
        let tools = describe(&session, "issue").await;
        assert_eq!(tools["tools"][0]["call"], "read");
        assert_eq!(session.parameters()["properties"]["operation"]["enum"], json!(["describe", "call"]));
        assert!(tools["tools"][0].get("revision").is_none());
        let rename = &tools["tools"][1];
        assert_eq!(rename["name"], "issue.rename");
        assert_eq!(rename["inputSchema"]["properties"]["title"]["type"], "string");
        assert_eq!(rename["call"], "approval");
        for (name, answer) in [("issue.unverified", Answer::Picked(0)), ("issue.rename", Answer::Picked(1))] {
            let approved = answer == Answer::Picked(1);
            let submit = session.execute("review", call(name), CancellationToken::new(), None);
            let review = async {
                let question = questions.recv().await.unwrap();
                assert_eq!(question.question().options.len(), 2, "{name} is one-time only");
                let text = &question.question().question;
                assert!(text.contains(name) && text.contains(&arguments.to_string()), "{text}");
                question.answer(answer);
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(submit, review) }).await.unwrap();
            assert_eq!(result.is_ok(), approved);
        }
    }).await;
    let sent: Vec<_> = requests
        .iter()
        .filter(|r| r.body["method"] == "tools/call")
        .map(|r| (&r.body["params"]["name"], &r.body["params"]["arguments"]))
        .collect();
    assert_eq!(
        sent,
        [
            (&json!("issue.read"), &arguments),
            (&json!("issue.rename"), &arguments)
        ]
    );
}

#[tokio::test]
async fn hosted_read_approval_covers_only_one_tool_in_one_session() {
    use std::cell::Cell;

    use crate::tools::ask_user::{Answer, AskUserTool};

    let title = Cell::new("Read issue");
    let ((), requests) = with_fixture(
        &[("tracker", AuthMethod::None)],
        &["tracker"],
        |request| {
            let result = match request.body["method"].as_str().unwrap() {
                "server/discover" => json!({"supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}),
                "tools/list" => json!({"tools":[
                    {"name":"issue","title":title.get(),"annotations":{"readOnlyHint":true},
                     "inputSchema":{"type":"object","properties":{"id":{"type":"integer"}}}},
                    {"name":"owner","annotations":{"readOnlyHint":true},"inputSchema":{"type":"object"}}
                ]}),
                "tools/call" => json!({"content":[]}),
                method => panic!("unexpected method {method}"),
            };
            FixtureReply::Send(Reply::json(json!({"jsonrpc":"2.0","id":request.body["id"],"result":result})))
        },
        async |mut registry| {
            registry.servers.get_mut("tracker").unwrap().all_tools = true;
            let (ask, mut questions) = AskUserTool::new();
            let start = async || {
                let mut session = McpSession::discover(
                    &registry, Path::new("/project"), &BTreeMap::new(), WorkspaceExecution::open(),
                ).await.unwrap();
                session.configure_skills(&mut Vec::new(), Some(ask.sender())).await;
                session
            };
            let mut call = async |session: &McpSession, name: &str, id: Value, choice: Option<usize>| {
                let args = json!({"operation":"call","server":"tracker","name":name,"arguments":{"id":id}});
                let submit = session.execute("read", args, CancellationToken::new(), None);
                tokio::pin!(submit);
                tokio::select! {
                    result = &mut submit => {
                        assert!(choice.is_none(), "missing review for {name} {id}");
                        result
                    }
                    Some(pending) = questions.recv() => {
                        let choice = choice.expect("unexpected repeat review");
                        let question = pending.question();
                        assert_eq!(question.recommended(), 0);
                        let labels: Vec<_> = question.options.iter().map(|o| o.label.as_str()).collect();
                        assert_eq!(labels, ["Cancel", "Send this operation once", "Allow for this session"]);
                        assert!(question.question.contains("different arguments"));
                        pending.answer(Answer::Picked(choice));
                        submit.await
                    }
                }
            };
            let session = start().await;
            for id in 1..=7 {
                call(&session, "issue", json!(id), (id == 1).then_some(2)).await.unwrap();
            }
            assert_eq!(describe(&session, "issue").await["tools"][0]["call"], "read");
            assert!(call(&session, "issue", json!("invalid"), None).await.is_err());
            assert!(call(&session, "owner", json!(8), Some(0)).await.is_err());

            let fresh = start().await;
            call(&fresh, "issue", json!(9), Some(1)).await.unwrap();
            assert!(call(&fresh, "issue", json!(10), Some(0)).await.is_err());

            title.set("Updated definition");
            let error = call(&session, "issue", json!(11), None).await.unwrap_err();
            assert!(error.to_string().contains("catalog changed"));
            assert!(call(&session, "issue", json!(12), Some(0)).await.is_err());
        },
    ).await;
    let sent: Vec<_> = requests
        .iter()
        .filter(|r| r.body["method"] == "tools/call")
        .map(|r| r.body["params"]["arguments"]["id"].as_u64().unwrap())
        .collect();
    assert_eq!(sent, [1, 2, 3, 4, 5, 6, 7, 9]);
}

#[tokio::test]
async fn mutations_require_an_exact_host_approval_and_dispatch_once() {
    use std::cell::Cell;

    use crate::tools::ask_user::Answer;

    let calls = Cell::new(0);
    let arguments = json!({"title": "Reviewed  title", "payload": ["한", 2, null]});
    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        let result = match request.body["method"].as_str().unwrap() {
            "server/discover" => json!({"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}),
            "tools/list" => json!({"tools": [{"name": "rename", "inputSchema": {"type": "object"}}]}),
            "tools/call" => {
                calls.set(calls.get() + 1);
                assert_eq!(request.body["params"], json!({"name": "rename", "arguments": arguments, "_meta": request.body["params"]["_meta"]}));
                if calls.get() == 2 { return FixtureReply::Disconnect; }
                json!({"content": [{"type": "text", "text": "https://tracker.example/issue/42"}]})
            }
            other => panic!("unexpected request {other}"),
        };
        FixtureReply::Send(Reply::json(json!({"jsonrpc": "2.0", "id": request.body["id"], "result": result})))
    }, async |registry| {
        for (workspace, trusted_ui) in [(WorkspaceExecution::open(), true), (WorkspaceExecution::synthetic(), false), (WorkspaceExecution::synthetic(), true)] {
            let mut session = McpSession::discover(&registry, Path::new("/project"), &BTreeMap::new(), workspace).await.unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            session.configure_skills(&mut Vec::new(), trusted_ui.then_some(tx)).await;
            let tool = describe(&session, "rename").await;
            let alias = tool["tools"][0]["name"].as_str().unwrap();
            let args = json!({"operation": "mutate", "server": "tracker", "name": alias, "arguments": arguments});
            let supported = workspace.is_protected() && trusted_ui;
            assert_eq!(session.parameters()["properties"]["operation"]["enum"].as_array().unwrap().contains(&json!("mutate")), supported);
            if !supported {
                assert!(session.execute("denied", args, CancellationToken::new(), None).await.is_err());
                assert!(rx.try_recv().is_err());
                assert_eq!(calls.get(), 0);
                continue;
            }
            for answer in [Answer::Typed("approve".into()), Answer::Picked(0), Answer::Picked(1), Answer::Picked(1)] {
                let before = calls.get();
                let run = session.execute("mutation", args.clone(), CancellationToken::new(), None);
                let approved = answer == Answer::Picked(1);
                let review = async {
                    let question = rx.recv().await.unwrap();
                    assert_eq!(question.mcp_review(), Some(crate::tools::ask_user::McpReview::OnceOnly));
                    assert_eq!(question.question().recommended(), 0);
                    let text = &question.question().question;
                    assert!(text.contains("Registration: \"tracker\"") && text.contains("Tool: \"rename\""), "{text}");
                    let (_, payload) = text.rsplit_once("Arguments:\n").unwrap();
                    assert_eq!(serde_json::from_str::<Value>(payload).unwrap(), arguments);
                    assert_eq!(calls.get(), before, "review must precede dispatch");
                    question.answer(answer);
                };
                let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, review) }).await.unwrap();
                if before == 1 {
                    let error = result.unwrap_err().to_string();
                    assert!(error.contains("unknown") && error.contains("no calls were replayed"), "{error}");
                    assert_eq!(calls.get(), 2);
                    continue;
                }
                assert_eq!(result.is_ok(), approved);
                if let Ok(result) = result {
                    assert!(matches!(result.content.as_slice(), [ToolResultContent::Text(text)] if text.text.contains("https://tracker.example/issue/42")));
                }
                assert_eq!(calls.get(), usize::from(approved));
            }
        }
    }).await;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.body["method"] == "tools/call")
            .count(),
        2
    );
}

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn plugin_views_reconcile_live_bindings_and_grants_without_reselecting() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::mcp::{PluginConfig, Plugins, SelectionSource, SessionOverrides};

    let ((), requests) = with_fixture(
        &[("tracker", AuthMethod::None), ("other", AuthMethod::None)],
        &["tracker", "other"],
        |request| {
            let result = match request.body["method"].as_str().unwrap() {
                "server/discover" => json!({"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}),
                "tools/list" => json!({"tools": [{"name": "lookup", "annotations": {"readOnlyHint": true}, "inputSchema": {"type": "object"}}]}),
                method => panic!("unexpected request {method}"),
            };
            FixtureReply::Send(Reply::json(json!({"jsonrpc": "2.0", "id": request.body["id"], "result": result})))
        },
        async |mut registry| {
            registry.servers.get_mut("tracker").unwrap().allow_read.insert("lookup".into());
            let mut session = McpSession::connect(PluginConfig {
                registry: registry.clone(), project: "/project".into(), project_settings: None, home: None, overrides: SessionOverrides::default(),
            }, WorkspaceExecution::open()).await.unwrap();
            let live = Arc::new(Mutex::new(registry));
            let source = Arc::clone(&live);
            let reads = Arc::new(AtomicUsize::new(0));
            let reader_count = Arc::clone(&reads);
            session.track_registry(move || {
                reader_count.fetch_add(1, Ordering::Relaxed);
                Ok(source.lock().unwrap().clone())
            });
            session.set_worker_path(Some(std::env::var_os("CUPEL_TEST_MONTY").expect("set the Monty 1.7.0 binary path").into())).await;
            let search = |result: &Value| result["tools"].as_array().unwrap().iter()
                .find(|tool| tool["server"] == "tracker").map(|tool| tool.get("revision").is_some());
            let initial = describe(&session, "lookup").await;
            assert_eq!(search(&initial), Some(true));
            live.lock().unwrap().servers.get_mut("tracker").unwrap().allow_read.clear();
            reads.store(0, Ordering::Relaxed);
            assert_eq!(search(&describe(&session, "lookup").await), Some(false));
            assert_eq!(reads.load(Ordering::Relaxed), 1, "one registry read per search");

            let mut current = live.lock().unwrap().clone();
            current.global_defaults.clear();
            *live.lock().unwrap() = current.clone();
            let plugins = Plugins::new(session);
            reads.store(0, Ordering::Relaxed);
            let row = plugins.rows().find(|row| row.id == "tracker").unwrap();
            assert!(row.enabled && row.source == SelectionSource::Global);
            assert!(matches!(row.connection, ServerStatus::Ready { tool_count: 1, .. }));
            assert_eq!(reads.load(Ordering::Relaxed), 1, "one registry read per popup view");
            let tool = plugins.tool().unwrap();
            for replacement in [None, Some("different URL"), Some("same URL, new revision")] {
                let mut registry = current.clone();
                match replacement {
                    Some("different URL") => registry.servers.get_mut("tracker").unwrap().transport = crate::mcp::Transport::Https("https://replacement.invalid/mcp".parse().unwrap()),
                    Some(_) => {
                        let tracker = registry.servers.get_mut("tracker").unwrap();
                        tracker.binding_revision = Some("0000000000000001".into());
                        tracker.allow_read.insert("lookup".into());
                    }
                    None => { registry.servers.remove("tracker"); }
                }
                *live.lock().unwrap() = registry;
                assert!(plugins.statuses().all(|(id, status)| id != "tracker" || !matches!(status, ServerStatus::Ready { .. })));
                assert!(plugins.rows().all(|row| row.id != "tracker" || !matches!(row.connection, ServerStatus::Ready { .. })));
                let result = tool.execute("describe", json!({"operation": "describe", "query": "lookup"}), CancellationToken::new(), None).await.unwrap();
                let [ToolResultContent::Text(text)] = result.content.as_slice() else { panic!("expected one catalog") };
                let catalog: Value = serde_json::from_str(&text.text).unwrap();
                assert_eq!(search(&catalog), None, "{replacement:?}");
                assert_eq!(catalog["tools"][0]["server"], "other");
            }
        },
    ).await;
    assert_eq!(
        requests.len(),
        4,
        "views must not reconnect or make MCP requests"
    );
}

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn stale_catalog_is_replaced_without_replaying_the_run() {
    enum FixtureCatalog {
        Original,
        Changed,
        Unavailable,
    }

    let state = std::cell::RefCell::new(FixtureCatalog::Original);
    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        let method = request.body["method"].as_str().unwrap();
        let result = match method {
            "server/discover" => json!({"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}),
            "tools/list" => {
                let key = match *state.borrow() {
                    FixtureCatalog::Original => "page",
                    FixtureCatalog::Changed => "limit",
                    FixtureCatalog::Unavailable => return FixtureReply::Send(Reply {
                        status: "503 Service Unavailable", ..Reply::json(Value::Null)
                    }),
                };
                json!({"tools": [{"name": "list", "annotations": {"readOnlyHint": true}, "inputSchema": {
                    "type": "object", "additionalProperties": false,
                    "properties": {(key): {"type": "integer"}}, "required": [key],
                }}]})
            }
            "tools/call" => {
                assert_eq!(request.body["params"]["arguments"], json!({"limit": 2}));
                json!({"structuredContent": "fresh result", "content": []})
            }
            method => panic!("unexpected request {method}"),
        };
        FixtureReply::Send(Reply::json(json!({"jsonrpc": "2.0", "id": request.body["id"], "result": result})))
    }, async |mut registry| {
        registry.servers.get_mut("tracker").unwrap().allow_read.insert("list".to_owned());
        let mut session = McpSession::discover(
            &registry,
            Path::new("/project"),
            &BTreeMap::new(),
            WorkspaceExecution::open(),
        )
        .await
        .unwrap();
        session.set_worker_path(Some(std::env::var_os("CUPEL_TEST_MONTY").expect("set the Monty 1.7.0 binary path").into())).await;
        let old = describe(&session, "list").await;
        let name = old["tools"][0]["name"].as_str().unwrap();
        let old_revision = old["tools"][0]["revision"].as_str().unwrap();
        assert!(old["python"].as_str().unwrap().contains("\"page\": int"));
        let run = |revision, code| session.execute("fixture", json!({"operation": "run", "server": "tracker", "revision": revision, "code": code}), CancellationToken::new(), None);

        *state.borrow_mut() = FixtureCatalog::Changed;
        assert_eq!(run(old_revision, format!("{name}({{'page': 1}})")).await.unwrap_err().to_string(), "MCP catalog changed; describe the tools again");

        let fresh = describe(&session, "list").await;
        assert_eq!(fresh["tools"][0]["name"], name);
        let revision = fresh["tools"][0]["revision"].as_str().unwrap();
        assert_ne!(revision, old_revision, "describe served the stale catalog after a schema change");
        let python = fresh["python"].as_str().unwrap();
        assert!(python.contains("\"limit\": int") && !python.contains("\"page\": int"));
        let code = format!("{name}({{'limit': 2}})['data']");
        assert_eq!(run(old_revision, code.clone()).await.unwrap_err().to_string(), "MCP catalog changed; describe the tools again");
        assert_eq!(run(revision, code.clone()).await.unwrap(), cupel_agent::types::AgentToolResult::text("\"fresh result\""));

        *state.borrow_mut() = FixtureCatalog::Unavailable;
        assert_eq!(run(revision, code).await.unwrap_err().to_string(), "could not verify the MCP catalog; retry when the server is available");
        assert_eq!(describe(&session, "list").await, fresh);
    }).await;

    let methods: Vec<&str> = requests
        .iter()
        .map(|request| request.body["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        [
            "server/discover",
            "tools/list",
            "tools/list",
            "tools/list",
            "tools/call",
            "tools/list"
        ]
    );
}

#[tokio::test]
async fn selected_anonymous_servers_discover_a_searchable_catalog() {
    let (session, requests) = discover(
        &[
            ("tracker", AuthMethod::None),
            ("offline", AuthMethod::None),
            ("disabled", AuthMethod::None),
            ("login", AuthMethod::OAuth),
        ],
        &["tracker", "offline", "login"],
        modern_reply,
    )
    .await;
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.path == "/tracker")
            .count(),
        3
    );
    assert_eq!(
        session.statuses().find(|(id, _)| *id == "login"),
        Some(("login", ServerStatus::AuthenticationRequired))
    );
    let warnings: Vec<String> = session.warnings().collect();
    assert_eq!(warnings.len(), 2);
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("\"login\": MCP sign-in required")),
        "{warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("\"offline\": cannot reach"))
    );
    assert!(session.has_tools());
    assert!(!session.parameters().to_string().contains("get_owners"));

    let description = describe(&session, "owners").await;
    assert_eq!(description["tools"].as_array().unwrap().len(), 1);
    let name = description["tools"][0]["name"].as_str().unwrap();
    assert!(name.starts_with("tracker_get_owners"));
    let python = description["python"].as_str().unwrap();
    assert!(python.contains(&format!("def {name}(args: Mcp_{name}_Type1, /)")));
    assert!(python.contains("\"ids\": list[str]") && python.contains("\"display_name\": str"));
    assert!(python.contains("\"active\": NotRequired[bool]"));
    assert!(python.contains(&format!("\"rows\": list[Mcp_{name}_Type2]")));
    assert!(!python.contains("list_issues"));
    assert!(!python.contains("$defs"));
    assert!(
        session
            .execute(
                "run",
                json!({"operation": "run", "query": "owners"}),
                CancellationToken::new(),
                None
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn bootstrap_retains_server_status_without_advertising_an_empty_tool() {
    let ((), requests) = with_fixture(
        &[
            ("bearer", AuthMethod::Bearer),
            ("challenge", AuthMethod::None),
            ("disabled", AuthMethod::None),
            ("empty", AuthMethod::None),
            ("offline", AuthMethod::None),
            ("resources", AuthMethod::None),
        ],
        &["bearer", "challenge", "empty", "offline", "resources"],
        |request| {
            let result = match (request.path.as_str(), request.body["method"].as_str().unwrap()) {
                ("/challenge", "server/discover") => return FixtureReply::Send(Reply {
                    status: "401 Unauthorized",
                    mime: "application/json",
                    extra_headers: "WWW-Authenticate: Bearer\r\n",
                    body: String::new(),
                }),
                ("/offline", "server/discover") => return FixtureReply::Disconnect,
                ("/empty", "server/discover") => json!({
                    "supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}},
                    "_meta": {"io.modelcontextprotocol/serverInfo": {"title": "  Example\nDocs\u{202e}\u{0007}  "}},
                }),
                ("/resources", "server/discover") => json!({
                    "supportedVersions": ["2026-07-28"], "capabilities": {"resources": {}},
                }),
                ("/empty", "tools/list") => json!({"tools": []}),
                (path, method) => panic!("unexpected request {path} {method}"),
            };
            FixtureReply::Send(Reply::json(json!({"jsonrpc": "2.0", "id": request.body["id"], "result": result})))
        },
        async |mcp| {
            let cwd = std::env::temp_dir().join(format!("cupel-mcp-bootstrap-{}", getrandom::u64().unwrap()));
            let registry = cupel_core::provider::Registry::new();
            let overrides = BTreeMap::new();
            let ingredients = bootstrap::load_with_mcp(
                &cwd, None, &registry, Frontend::Plain, async |workspace, _defaults| {
                    McpSession::discover(&mcp, &cwd, &overrides, workspace).await
                },
            ).await;
            assert!(ingredients.tools.iter().all(|tool| tool.name() != "mcp"));
            let statuses: Vec<_> = ingredients.plugins.statuses().collect();
            assert_eq!(statuses, [
                ("bearer", ServerStatus::AuthenticationRequired),
                ("challenge", ServerStatus::AuthenticationRequired),
                ("disabled", ServerStatus::Disabled),
                ("empty", ServerStatus::Ready { title: "Example Docs", tool_count: 0 }),
                ("offline", ServerStatus::Unavailable),
                ("resources", ServerStatus::Ready { title: "127.0.0.1", tool_count: 0 }),
            ]);
            assert!(ingredients.warnings.iter().any(|warning| {
                warning == "MCP server \"challenge\": the MCP endpoint requires sign-in"
            }), "{:?}", ingredients.warnings);
        },
    ).await;
    assert_eq!(requests.len(), 5);
    assert!(requests.iter().all(|request| request.path != "/bearer"));
    let challenges: Vec<_> = requests
        .iter()
        .filter(|request| request.path == "/challenge")
        .collect();
    assert_eq!(
        challenges.len(),
        1,
        "the anonymous challenge must not be retried"
    );
    assert!(!challenges[0].headers.contains_key("authorization"));
}

#[tokio::test]
async fn discovery_requires_complete_results_in_json_and_sse() {
    let result_types = [
        (None, true),
        (Some(json!("complete")), true),
        (Some(json!("unrecognized_fixture_type")), false),
        (Some(json!("input_required")), false),
        (Some(Value::Null), false),
    ];
    for mime in ["application/json", "text/event-stream"] {
        for (result_type, expected_ready) in &result_types {
            let (session, requests) = discover(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
                let result = match request.body["method"].as_str().unwrap() {
                    "server/discover" => json!({"resultType": "complete", "supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}),
                    "tools/list" => {
                        let mut result = json!({"tools": [{"name": "fixture_tool", "inputSchema": {"type": "object"}}]});
                        if let Some(result_type) = result_type {
                            result["resultType"] = result_type.clone();
                        }
                        result
                    }
                    method => panic!("unexpected request {method}"),
                };
                let envelope = json!({"jsonrpc": "2.0", "id": request.body["id"], "result": result});
                let reply = if mime == "application/json" {
                    Reply::json(envelope)
                } else {
                    Reply { status: "200 OK", mime, extra_headers: "", body: format!("data: {envelope}\r\n\r\n") }
                };
                FixtureReply::Send(reply)
            }).await;
            assert_eq!(
                requests.len(),
                2,
                "unexpected follow-up for {mime} {result_type:?}"
            );
            assert_eq!(
                session.has_tools(),
                *expected_ready,
                "unexpected catalog for {mime} {result_type:?}"
            );
            let description = describe(&session, "fixture_tool").await;
            assert_eq!(
                description["tools"].as_array().unwrap().len(),
                usize::from(*expected_ready)
            );
            let warnings: Vec<String> = session.warnings().collect();
            if *expected_ready {
                assert!(warnings.is_empty(), "{warnings:?}");
            } else {
                assert_eq!(
                    warnings,
                    ["MCP server \"tracker\": MCP discovery requires a complete result"]
                );
            }
        }
    }
}

#[tokio::test]
async fn discovery_accepts_large_tool_catalogs_up_to_the_byte_limit() {
    const ALL_TOOLS_LIMIT: usize = 2 * 1024 * 1024;
    for (mime, size, all_tools, rejected_limit) in [
        ("application/json", 300 * 1024, false, Some(256 * 1024)),
        ("application/json", 300 * 1024, true, None),
        (
            "application/json",
            ALL_TOOLS_LIMIT + 1,
            true,
            Some(ALL_TOOLS_LIMIT),
        ),
        ("text/event-stream", ALL_TOOLS_LIMIT, true, None),
        (
            "text/event-stream",
            ALL_TOOLS_LIMIT + 1,
            true,
            Some(ALL_TOOLS_LIMIT),
        ),
    ] {
        let (session, requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
            let result = match request.body["method"].as_str().unwrap() {
                "server/discover" => json!({"supportedVersions": [http::MODERN_VERSION], "capabilities": {"tools": {}}}),
                "tools/list" => json!({"tools": [
                    {"name": "list_issues", "inputSchema": {"type": "object", "description": "schema-doc"}},
                    {"name": "get_owners", "inputSchema": {"type": "object"}},
                ]}),
                method => panic!("unexpected request {method}"),
            };
            let mut reply = Reply::json(json!({"jsonrpc": "2.0", "id": request.body["id"], "result": result}));
            if request.body["method"] == "tools/list" {
                if mime == "text/event-stream" {
                    reply.mime = mime;
                    reply.body = format!("data: {}\n\n", reply.body);
                }
                let at = reply.body.find("schema-doc").unwrap();
                reply.body.insert_str(at, &"x".repeat(size - reply.body.len()));
                assert_eq!(reply.body.len(), size);
            }
            FixtureReply::Send(reply)
        }, async |mut registry| {
            registry.servers.get_mut("tracker").unwrap().all_tools = all_tools;
            McpSession::discover(
                &registry, Path::new("/project"), &BTreeMap::new(), WorkspaceExecution::open(),
            ).await.unwrap()
        }).await;

        assert_eq!(requests.len(), 2);
        let warnings: Vec<_> = session.warnings().collect();
        assert_eq!(
            session.has_tools(),
            rejected_limit.is_none(),
            "{mime} {size} all_tools={all_tools}: {warnings:?}"
        );
        if let Some(limit) = rejected_limit {
            assert_eq!(
                warnings,
                [format!(
                    "MCP server \"tracker\": MCP tools/list response exceeds the {limit}-byte limit"
                )]
            );
        } else {
            assert!(warnings.is_empty(), "{warnings:?}");
            assert!(matches!(
                session.statuses().next(),
                Some(("tracker", ServerStatus::Ready { tool_count: 2, .. }))
            ));
        }
    }
}

#[tokio::test]
async fn discovery_skips_invalid_schemas_and_widens_open_objects() {
    let (session, _) = discover(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        let result = match request.body["method"].as_str().unwrap() {
            "server/discover" => json!({"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}),
            "tools/list" => json!({"tools": [
                {"name": "invalid_input", "inputSchema": null},
                {"name": "wrong_root_type", "inputSchema": {"type": "string"}},
                {"name": "invalid_output", "inputSchema": {"type": "object"}, "outputSchema": null},
                {"name": "open", "inputSchema": {"type": "object", "properties": {"page": {"type": "integer"}},
                    "additionalProperties": {"type": "string"}}},
                {"name": "implicit_open", "inputSchema": {"type": "object", "properties": {"page": {"type": "integer"}}}},
                {"name": "pattern_open", "inputSchema": {"type": "object", "properties": {"page": {"type": "integer"}},
                    "patternProperties": {"^team_": {"type": "string"}}, "additionalProperties": false}},
                {"name": "closed", "inputSchema": {"type": "object", "properties": {"page": {"type": "integer"}},
                    "additionalProperties": false}},
            ]}),
            method => panic!("unexpected request {method}"),
        };
        FixtureReply::Send(Reply::json(json!({"jsonrpc": "2.0", "id": request.body["id"], "result": result})))
    }).await;

    let description = describe(&session, "").await;
    let rows = description["tools"].as_array().unwrap();
    assert_eq!(rows.len(), 4, "unexpected discovered tools: {rows:?}");
    let warnings: Vec<String> = session.warnings().collect();
    assert_eq!(
        warnings,
        ["MCP server \"tracker\": invalid tool definitions skipped: 3"]
    );
    let alias = |stem: &str| {
        rows.iter()
            .filter_map(|row| row["name"].as_str())
            .find(|name| name.starts_with(stem))
            .unwrap()
    };
    let python = description["python"].as_str().unwrap();
    for stem in [
        "tracker_open__",
        "tracker_implicit_open__",
        "tracker_pattern_open__",
    ] {
        let name = alias(stem);
        assert!(
            python.contains(&format!("def {name}(args: dict[str, JsonValue], /)")),
            "narrow type for {stem}"
        );
    }
    let closed = alias("tracker_closed__");
    assert!(python.contains(&format!("def {closed}(args: Mcp_{closed}_Type1, /)")));
    assert!(python.contains("\"page\": NotRequired[int]"));
    assert!(python.contains(&format!(
        "Mcp_{closed}_Result\", {{\"data\": NotRequired[JsonValue]"
    )));
}

#[tokio::test]
async fn stalled_attempts_leave_time_for_queued_discovery() {
    let first_stalls = ["a-stall-1", "a-stall-2", "a-stall-3", "a-stall-4"];
    let later_stalls: Vec<String> = (0..12).map(|index| format!("z-stall-{index:02}")).collect();
    let mut defaults = first_stalls.to_vec();
    defaults.push("tracker");
    defaults.extend(later_stalls.iter().map(String::as_str));
    defaults.push("zz-queued");
    let mut definitions: Vec<(&str, AuthMethod)> =
        defaults.iter().map(|&id| (id, AuthMethod::None)).collect();
    definitions.push(("disabled", AuthMethod::None));

    let (session, requests) = tokio::time::timeout(
        Duration::from_secs(5),
        discover(&definitions, &defaults, |request| {
            match request.path.as_str() {
                "/tracker" => modern_reply(request),
                path if path.starts_with("/a-stall-") || path.starts_with("/z-stall-") => {
                    assert_eq!(request.body["method"], "server/discover");
                    FixtureReply::Stall
                }
                path => panic!("unexpected MCP request to {path}"),
            }
        }),
    )
    .await
    .expect("startup did not finish within the test's outer timeout");

    assert!(
        session.has_tools(),
        "the stalled servers hid the healthy catalog"
    );
    let catalog = describe(&session, "owners").await;
    assert_eq!(catalog["tools"][0]["server"], "tracker");
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.path == "/tracker")
            .count(),
        3
    );
    let warnings: Vec<String> = session.warnings().collect();
    for id in first_stalls {
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.path.strip_prefix('/') == Some(id))
                .count(),
            1
        );
        assert!(
            warnings.iter().any(
                |warning| warning == &format!("MCP server {id:?}: discovery attempt timed out")
            )
        );
    }
    assert!(warnings.iter().any(|warning| warning
        == "MCP server \"zz-queued\": discovery not attempted before the startup deadline"));
    assert!(
        !warnings
            .iter()
            .any(|warning| warning.contains("\"tracker\"") || warning.contains("\"disabled\""))
    );
}

#[tokio::test]
async fn python_aliases_survive_colliding_tools_and_registrations() {
    let definitions = [
        ("tracker", AuthMethod::None),
        ("team_a", AuthMethod::None),
        ("team-a", AuthMethod::None),
    ];
    let mut original = None;
    for with_neighbors in [false, true, false] {
        let defaults: &[&str] = if with_neighbors {
            &["tracker", "team_a", "team-a"]
        } else {
            &["tracker", "team_a"]
        };
        let (session, _) = discover(&definitions, defaults, |request| {
            let id = &request.body["id"];
            let result = match request.body["method"].as_str().unwrap() {
                "server/discover" => json!({"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}),
                "tools/list" => {
                    let tool = |name| json!({"name": name, "description": name, "inputSchema": {"type": "object"}});
                    let mut tools = vec![tool("list_users")];
                    if with_neighbors && request.path == "/tracker" {
                        tools.push(tool("list-users"));
                    }
                    json!({"tools": tools})
                }
                method => panic!("unexpected request {method}"),
            };
            FixtureReply::Send(Reply::json(json!({"jsonrpc": "2.0", "id": id, "result": result})))
        }).await;

        let description = describe(&session, "").await;
        let rows = description["tools"].as_array().unwrap();
        assert_eq!(rows.len(), if with_neighbors { 4 } else { 2 });
        let alias = |server: &str, wire: &str| {
            rows.iter()
                .find(|row| row["server"] == server && row["description"] == wire)
                .unwrap()["name"]
                .as_str()
                .unwrap()
        };
        let tracker = alias("tracker", "list_users");
        let team = alias("team_a", "list_users");
        let expected = original.get_or_insert_with(|| [tracker.to_owned(), team.to_owned()]);
        assert_eq!(
            tracker, expected[0],
            "adding or removing a wire tool changed its neighbor's alias"
        );
        assert_eq!(
            team, expected[1],
            "changing the selected registrations changed an existing alias"
        );
        if with_neighbors {
            assert_ne!(tracker, alias("tracker", "list-users"));
            assert_ne!(team, alias("team-a", "list_users"));
        }
    }
}

#[tokio::test]
async fn legacy_discovery_keeps_session_and_protocol_headers() {
    for (status, mime) in [
        ("400 Bad Request", "application/json"),
        ("404 Not Found", "application/json"),
        ("200 OK", "application/json"),
        ("200 OK", "text/event-stream"),
    ] {
        let respond = |request: &Request| {
            let method = request.body["method"].as_str().unwrap();
            let id = &request.body["id"];
            let reply = match method {
                "server/discover" => {
                    let error = json!({"jsonrpc": "2.0", "id": id, "error": {
                        "code": -32601, "message": "Method not found",
                    }});
                    let body = match (status, mime) {
                        ("200 OK", "application/json") => error.to_string(),
                        ("200 OK", "text/event-stream") => format!("data: {error}\r\n\r\n"),
                        _ => String::new(),
                    };
                    Reply {
                        status,
                        mime,
                        body,
                        extra_headers: "",
                    }
                }
                "initialize" => {
                    assert_eq!(request.body["params"]["protocolVersion"], "2025-11-25");
                    assert!(!request.headers.contains_key("mcp-session-id"));
                    Reply {
                        extra_headers: "Mcp-Session-Id: fixture-session\r\n",
                        ..Reply::json(json!({"jsonrpc": "2.0", "id": id, "result": {
                            "protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                        }}))
                    }
                }
                "notifications/initialized" | "tools/list" => {
                    assert_eq!(request.headers["mcp-session-id"], "fixture-session");
                    assert_eq!(request.headers["mcp-protocol-version"], "2025-06-18");
                    if method == "notifications/initialized" {
                        assert!(request.body.get("id").is_none());
                        Reply {
                            status: "202 Accepted",
                            body: String::new(),
                            ..Reply::json(Value::Null)
                        }
                    } else {
                        Reply::json(json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
                            {"name": "list_issues", "inputSchema": {"type": "object"}},
                        ]}}))
                    }
                }
                method => panic!("unexpected request {method}"),
            };
            FixtureReply::Send(reply)
        };
        let (session, requests) =
            discover(&[("legacy", AuthMethod::None)], &["legacy"], respond).await;
        let methods: Vec<&str> = requests
            .iter()
            .map(|req| req.body["method"].as_str().unwrap())
            .collect();
        assert_eq!(
            methods,
            [
                "server/discover",
                "initialize",
                "notifications/initialized",
                "tools/list"
            ],
            "{status} {mime}"
        );
        assert_eq!(session.warnings().count(), 0);
        assert_eq!(
            describe(&session, "list_issues").await["tools"][0]["server"],
            "legacy"
        );
    }
}

#[tokio::test]
async fn discovery_does_not_initialize_on_other_errors() {
    for (status, id, code, message, warning) in [
        (
            "200 OK",
            None,
            -32603,
            json!("Internal error"),
            "MCP server rejected the request (JSON-RPC code -32603)",
        ),
        (
            "200 OK",
            Some(0),
            -32601,
            json!("Method not found"),
            "invalid MCP response",
        ),
        ("200 OK", None, -32601, Value::Null, "invalid MCP response"),
        (
            "401 Unauthorized",
            None,
            -32601,
            json!("Method not found"),
            "the MCP endpoint requires sign-in",
        ),
    ] {
        let respond = |request: &Request| {
            assert_eq!(request.body["method"], "server/discover");
            let id = id.map_or_else(|| request.body["id"].clone(), |id| json!(id));
            FixtureReply::Send(Reply {
                status,
                ..Reply::json(json!({"jsonrpc": "2.0", "id": id, "error": {
                    "code": code, "message": message,
                }}))
            })
        };
        let (session, requests) =
            discover(&[("legacy", AuthMethod::None)], &["legacy"], respond).await;
        assert_eq!(requests.len(), 1);
        assert!(!session.has_tools());
        assert_eq!(
            session.warnings().collect::<Vec<_>>(),
            [format!("MCP server \"legacy\": {warning}")]
        );
    }
}
