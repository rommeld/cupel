use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::BufReader;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use cupel_agent::types::AgentTool;
use cupel_core::types::ToolResultContent;

use crate::bootstrap::{self, Frontend};
use crate::mcp::{AuthMethod, McpSession, Registry, Server, ServerStatus};
use crate::workspace_execution::{UnsupportedWorkspace, WorkspaceExecution};

struct Request {
    path: String,
    headers: BTreeMap<String, String>,
    body: Value,
}

impl Request {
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

struct Reply {
    status: &'static str,
    mime: &'static str,
    extra_headers: &'static str,
    body: String,
}

impl Reply {
    fn json(body: Value) -> Self {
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

enum FixtureReply {
    Send(Reply),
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

async fn with_fixture<T>(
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
                        url: format!("http://{addr}/{id}").parse().unwrap(),
                        auth,
                    },
                )
            })
            .collect(),
        global_defaults: defaults.iter().map(|&id| id.to_owned()).collect(),
        project_defaults: BTreeMap::new(),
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

async fn describe(session: &McpSession, query: &str) -> Value {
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
        Some((
            "login",
            ServerStatus::AuthenticationUnsupported(UnsupportedWorkspace)
        ))
    );
    let warnings: Vec<String> = session.warnings().collect();
    assert_eq!(warnings.len(), 2);
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("\"login\": authenticated MCP is unsupported")),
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
    assert!(python.contains(&format!("def {name}(args: Mcp_{name}_Type1)")));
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
                &cwd, None, &registry, Frontend::Plain, async |workspace| {
                    McpSession::discover(&mcp, &cwd, &overrides, workspace).await
                },
            ).await;
            assert!(ingredients.tools.iter().all(|tool| tool.name() != "mcp"));
            let statuses: Vec<_> = ingredients.hooks.mcp_servers().collect();
            assert_eq!(statuses, [
                ("bearer", ServerStatus::AuthenticationUnsupported(UnsupportedWorkspace)),
                ("challenge", ServerStatus::AuthenticationRequired),
                ("disabled", ServerStatus::Disabled),
                ("empty", ServerStatus::Ready { title: "Example Docs", tool_count: 0 }),
                ("offline", ServerStatus::Unavailable),
                ("resources", ServerStatus::Ready { title: "127.0.0.1", tool_count: 0 }),
            ]);
            assert!(ingredients.warnings.iter().any(|warning| {
                warning == concat!(
                    "MCP server \"challenge\": the MCP endpoint requires authentication, ",
                    "which this installation cannot provide"
                )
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
            python.contains(&format!("def {name}(args: dict[str, JsonValue])")),
            "narrow type for {stem}"
        );
    }
    let closed = alias("tracker_closed__");
    assert!(python.contains(&format!("def {closed}(args: Mcp_{closed}_Type1)")));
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
    let (session, requests) = discover(&[("legacy", AuthMethod::None)], &["legacy"], |request| {
        let method = request.body["method"].as_str().unwrap();
        let id = &request.body["id"];
        let reply = match method {
            "server/discover" => Reply {
                status: "400 Bad Request",
                body: String::new(),
                ..Reply::json(Value::Null)
            },
            "initialize" => Reply {
                extra_headers: "Mcp-Session-Id: fixture-session\r\n",
                ..Reply::json(json!({"jsonrpc": "2.0", "id": id, "result": {
                    "protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                }}))
            },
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
    })
    .await;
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
        ]
    );
    assert_eq!(session.warnings().count(), 0);
    assert!(session.has_tools());
}
