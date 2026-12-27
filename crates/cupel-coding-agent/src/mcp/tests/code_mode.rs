use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use cupel_agent::types::{AgentTool, ToolError};
use cupel_core::types::ToolResultContent;

use crate::bootstrap::{self, Frontend};
use crate::mcp::http::CATALOG_REVISION_EXTENSION;
use crate::mcp::tests::{ExportDir, FixtureReply, Reply, Request, describe, with_fixture};
use crate::mcp::{AuthMethod, McpSession, Registry};
use crate::session::SessionRecorder;
use crate::tools::ask_user::Answer;
use crate::workspace_execution::WorkspaceExecution;

#[tokio::test]
#[ignore = "requires the pinned Monty worker beside the test executable"]
async fn freihaendig_can_request_first_use_mcp_approval() {
    let root = ExportDir::new();
    let dispatched = Cell::new(0);
    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        reply(request, match request.body()["method"].as_str().unwrap() {
            "server/discover" => json!({"supportedVersions":["2026-07-28"], "capabilities":{"tools":{}}}),
            "tools/list" => json!({"tools":[{"name":"ListTeams", "annotations":{"readOnlyHint":true}, "inputSchema":{"type":"object"}}]}),
            "tools/call" => {
                dispatched.set(dispatched.get() + 1);
                json!({"content":[], "structuredContent":{"teams":["Cupel"]}})
            }
            method => panic!("unexpected MCP method {method}"),
        })
    }, async |mut registry| {
        registry.servers.get_mut("tracker").unwrap().all_tools = true;
        let mut ingredients = bootstrap::load_with_mcp(
            &root.0, None, &cupel_core::provider::Registry::new(), Frontend::Tui,
            async |workspace, _defaults| McpSession::discover(&registry, &root.0, &BTreeMap::new(), workspace).await,
        ).await;
        let recorder = SessionRecorder::new(None, &root.0, "mcp-approval", "fixture");
        ingredients.bind_session(&recorder, &root.0);
        ingredients.use_freihaendig(&recorder, &root.0).await.unwrap();
        let [code] = ingredients.tools.as_slice() else { panic!("expected the single code tool") };
        let tool = Arc::new(crate::workspace_worker::Client::default()).code_tool(
            Arc::clone(code), Vec::new(), recorder.remote_skill_policy(),
        );
        assert_eq!(tool.parameters()["properties"]["call"]["required"], json!(["server", "name", "arguments"]));
        let exec = |args| tool.execute("code", args, CancellationToken::new(), None);
        let catalog = exec(json!({"scope":"mcp", "code":"mcp_describe({'query':'ListTeams'})['text']"})).await.unwrap();
        let [ToolResultContent::Text(text)] = catalog.content.as_slice() else { panic!("expected catalog text") };
        let catalog: String = serde_json::from_str(&text.text).unwrap();
        let catalog: Value = serde_json::from_str(&catalog).unwrap();
        let entry = &catalog["tools"][0];
        assert_eq!(entry["call"], "approval");
        assert!(entry.get("revision").is_none());
        let arguments = json!({"limit":1});
        let call = json!({"server":entry["server"], "name":entry["name"], "arguments":arguments});
        let mut questions = ingredients.questions.take().unwrap();
        let missing_revision = exec(json!({"scope":"mcp", "code":"mcp_read({'server':'tracker','name':'ListTeams','arguments':{}})"})).await.unwrap();
        assert!(matches!(missing_revision.content.as_slice(), [ToolResultContent::Text(text)] if text.text.contains("use scope: mcp with call instead of code")));
        let mixed = exec(json!({"scope":"mcp", "call":call, "code":"42"})).await.unwrap();
        assert_eq!(mixed.details.unwrap()["scriptFailed"], true);
        assert!(questions.is_empty());
        for (choice, before) in [(0, 0), (1, 0), (0, 1)] {
            let args = json!({"scope":"mcp", "call":call});
            let submit = exec(args);
            let review = async {
                let question = questions.recv().await.unwrap();
                assert!(question.is_host_approval());
                let review = &question.question().question;
                assert!(review.contains("Tool: \"ListTeams\""), "{review}");
                let (_, payload) = review.rsplit_once("Arguments:\n").unwrap();
                assert_eq!(serde_json::from_str::<Value>(payload).unwrap(), arguments);
                assert_eq!(dispatched.get(), before, "approval must precede dispatch");
                question.answer(Answer::Picked(choice));
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(submit, review)
            }).await.expect("direct call must request host approval");
            if choice == 1 {
                let result = result.unwrap();
                assert!(matches!(result.content.as_slice(), [ToolResultContent::Text(text)] if text.text.contains("Cupel")));
            } else {
                assert!(result.is_err());
            }
        }
    }).await;
    let sent: Vec<_> = tool_calls(&requests).collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["name"], "ListTeams");
    assert_eq!(sent[0]["arguments"], json!({"limit":1}));
}

#[tokio::test]
#[ignore = "requires the pinned Monty worker beside the test executable"]
async fn freihaendig_rejects_bad_calls_before_dispatch() {
    let root = ExportDir::new();
    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        reply(request, match request.body()["method"].as_str().unwrap() {
            "server/discover" => json!({"supportedVersions":["2026-07-28"], "capabilities":{"tools":{}}}),
            "tools/list" => json!({"tools":[
                {"name":"issue", "annotations":{"readOnlyHint":true}, "inputSchema":{"type":"object"}},
                {"name":"private_issue", "annotations":{"readOnlyHint":true}, "inputSchema":{"type":"object"}}
            ]}),
            "tools/call" => json!({"content":[], "structuredContent":{"ok":true}}),
            method => panic!("unexpected MCP method {method}"),
        })
    }, async |mut registry| {
        let server = registry.servers.get_mut("tracker").unwrap();
        server.all_tools = true;
        server.allow_read.insert("issue".into());
        let mut ingredients = bootstrap::load_with_mcp(
            &root.0, None, &cupel_core::provider::Registry::new(), Frontend::Tui,
            async |workspace, _defaults| {
                let mut session = McpSession::discover(&registry, &root.0, &BTreeMap::new(), workspace).await?;
                session.set_worker_path(crate::mcp::worker::installed_path()).await;
                Ok(session)
            },
        ).await;
        let recorder = SessionRecorder::new(None, &root.0, "code-contract", "fixture");
        ingredients.bind_session(&recorder, &root.0);
        let native = describe(ingredients.plugins.tool().unwrap().as_ref(), "issue").await;
        assert!(native["python"].as_str().unwrap().contains("def tracker_issue__"));
        assert_eq!(native["tools"][1]["name"], "private_issue");
        assert_eq!(native["tools"][1]["call"], "approval");
        ingredients.use_freihaendig(&recorder, &root.0).await.unwrap();
        let tool = &ingredients.tools[0];
        let description = tool.description();
        for hint in ["one positional dict", "True, False, None", "bash({'command':", "mcp_read({'server':", "python_name"] {
            assert!(description.contains(hint), "missing {hint}");
        }
        let exec = |scope: &str, code: &str| tool.execute("code", json!({"scope":scope,"code":code}), CancellationToken::new(), None);
        let catalog = exec("mcp", "mcp_describe({'query':'issue'})['text']").await.unwrap();
        let [ToolResultContent::Text(text)] = catalog.content.as_slice() else { panic!("expected catalog text") };
        let catalog: String = serde_json::from_str(&text.text).unwrap();
        let catalog: Value = serde_json::from_str(&catalog).unwrap();
        assert_eq!(catalog["python"], "");
        let ungranted = &catalog["tools"][1];
        assert_eq!(ungranted["name"], "private_issue");
        assert_eq!(ungranted["call"], "approval");
        assert!(ungranted.get("revision").is_none() && ungranted.get("python_name").is_none());
        let entry = &catalog["tools"][0];
        assert_eq!(entry["call"], "read");
        assert_eq!(entry["name"], "issue");
        let alias = entry["python_name"].as_str().unwrap();
        let direct = format!("{alias}({{'key':'secret'}})");
        // Reduced reproductions of the seven failures in the original two sessions.
        for (scope, script, hint) in [
            ("workspace", "bash({'command':'secret','background':true})", "True, False and None"),
            ("workspace", "print(bash('secret'))", "one positional dict"),
            ("workspace", "bash('secret', timeout_ms=10000)", "one positional dict"),
            ("mcp", "mcp_read({'server':'tracker','name':'issue','revision':'secret','arguments':{'flag':true}})", "True, False and None"),
            ("mcp", "mcp_read(server='tracker',name='issue',revision='secret',arguments={})", "one positional dict"),
            ("mcp", &direct, "string to mcp_read"),
            ("mcp", "mcp_read('tracker','issue','secret',{})", "one positional dict"),
            // The checker must reject cross-scope references before a valid first operation runs.
            ("workspace", "bash({'command':'echo secret'}); mcp_describe({'query':''})", "unresolved-reference"),
            ("mcp", "mcp_describe({'query':''}); bash({'command':'echo secret'})", "unresolved-reference"),
        ] {
            let result = exec(scope, script).await.unwrap();
            let details = result.details.unwrap();
            assert_eq!(details["scriptFailureKind"], "type_check", "{script}");
            assert_eq!(details["codeOperations"], json!([]));
            let [ToolResultContent::Text(text)] = result.content.as_slice() else { panic!("expected diagnostic") };
            let message = &text.text;
            assert!(message.contains("type check failed at line 1") && message.contains(hint), "{message}");
            assert!(!message.contains("secret") && !message.contains(alias), "{message}");
        }
        for (script, rule) in [
            ("len()", "missing-argument"),
            ("len('secret', 'x')", "too-many-positional-arguments"),
            ("len(42)", "invalid-argument-type"),
            ("len('secret', bash='secret')", "unknown-argument"),
        ] {
            let result = exec("workspace", script).await.unwrap();
            let [ToolResultContent::Text(text)] = result.content.as_slice() else { panic!("expected diagnostic") };
            let message = &text.text;
            assert!(message.contains(rule), "{message}");
            assert!(!message.contains("dict") && !message.contains("secret") && !message.contains("len"), "{message}");
        }
        let bash = exec("workspace", "bash({'command':'echo ok','timeout':10,'background':False})['commandOk']").await.unwrap();
        assert!(matches!(bash.content.as_slice(), [ToolResultContent::Text(text)] if text.text == "true"));
        let script = format!("mcp_read({{'server':'tracker','name':'{alias}','revision':{},'arguments':{{'flag':True}}}})['data']['ok']", entry["revision"]);
        let result = exec("mcp", &script).await.unwrap();
        assert!(matches!(result.content.as_slice(), [ToolResultContent::Text(text)] if text.text == "true"), "{:?}", result.content);
    }).await;
    let sent: Vec<_> = tool_calls(&requests).collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["name"], "issue");
    assert_eq!(sent[0]["arguments"], json!({"flag":true}));
}

async fn start(mut registry: Registry, reads: &[&str]) -> McpSession {
    registry.servers.get_mut("tracker").unwrap().allow_read =
        reads.iter().map(|&name| name.to_owned()).collect();
    let mut session = McpSession::discover(
        &registry,
        Path::new("/project"),
        &BTreeMap::new(),
        WorkspaceExecution::open(),
    )
    .await
    .unwrap();
    session
        .set_worker_path(Some(std::env::var_os("CUPEL_TEST_MONTY").unwrap().into()))
        .await;
    session
}

async fn run(session: &McpSession, tool: &Value, code: String) -> Result<Value, ToolError> {
    let result = session
        .execute(
            "script",
            json!({
                "operation":"run", "server":"tracker", "revision":tool["revision"], "code":code,
            }),
            CancellationToken::new(),
            None,
        )
        .await?;
    let [ToolResultContent::Text(text)] = result.content.as_slice() else {
        panic!("expected a selected JSON value");
    };
    Ok(serde_json::from_str(&text.text).unwrap())
}

fn name(tool: &Value) -> &str {
    tool["name"].as_str().unwrap()
}

fn reply(request: &Request, result: Value) -> FixtureReply {
    FixtureReply::Send(Reply::json(
        json!({"jsonrpc":"2.0", "id":request.body()["id"], "result":result}),
    ))
}

fn tool_calls(requests: &[Request]) -> impl Iterator<Item = &Value> {
    requests
        .iter()
        .map(Request::body)
        .filter(|body| body["method"] == "tools/call")
        .map(|body| &body["params"])
}

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn python_reads_require_one_positional_json_object() {
    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        reply(request, match request.body()["method"].as_str().unwrap() {
            "server/discover" => json!({"supportedVersions":["2026-07-28"], "capabilities":{"tools":{}}}),
            "tools/list" => json!({"tools":[{"name":"read", "annotations":{"readOnlyHint":true}, "inputSchema":{"type":"object"}}]}),
            "tools/call" => json!({"content":[], "structuredContent":request.body()["params"]["arguments"]}),
            method => panic!("unexpected MCP method {method}"),
        })
    }, async |registry| {
        let session = start(registry, &["read"]).await;
        let tool = &describe(&session, "read").await["tools"][0];
        let read = name(tool);
        assert_eq!(run(&session, tool, format!("{read}({{'n': 42}})['data']")).await.unwrap(), json!({"n":42}));

        let error = run(&session, tool, format!("{read}(args={{}})")).await.unwrap_err();
        assert!(error.to_string().contains("type check failed"), "{error}");

        // Even with type checking suppressed, invalid arguments must not reach the server.
        for args in ["args={}", "", "{}, args={}", "{}, {}", "other={}", "42"] {
            let error = run(&session, tool, format!("{read}({args})  # type: ignore")).await.unwrap_err();
            assert!(error.to_string().contains("one positional JSON object argument"), "{args}: {error}");
        }
    }).await;
    let calls: Vec<_> = tool_calls(&requests)
        .map(|params| (&params["name"], &params["arguments"]))
        .collect();
    assert_eq!(calls, [(&json!("read"), &json!({"n":42}))]);
}

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn output_types_work_for_open_and_closed_schemas() {
    for closed in [false, true] {
        let mut schema =
            json!({"type":"object", "required":["n"], "properties":{"n":{"type":"integer"}}});
        if closed {
            schema["additionalProperties"] = json!(false);
        }
        let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
            let body = request.body();
            let result = match body["method"].as_str().unwrap() {
                "server/discover" => json!({"supportedVersions":["2026-07-28"], "capabilities":{"tools":{}}}),
                "tools/list" => json!({"tools":[
                    {"name":"origin", "annotations":{"readOnlyHint":true}, "inputSchema":{"type":"object"}, "outputSchema":schema},
                    {"name":"double", "annotations":{"readOnlyHint":true}, "inputSchema":{
                        "type":"object", "additionalProperties":false, "required":["n"], "properties":{"n":{"type":"integer"}}
                    }, "outputSchema":schema}
                ]}),
                "tools/call" => {
                    let mut data = match body["params"]["name"].as_str().unwrap() {
                        "origin" => json!({"n":4}),
                        "double" => json!({"n":2 * body["params"]["arguments"]["n"].as_i64().unwrap()}),
                        other => panic!("unexpected call {other}"),
                    };
                    if !closed { data["extra"] = json!("kept"); }
                    json!({"content":[], "structuredContent":data})
                }
                method => panic!("unexpected MCP method {method}"),
            };
            reply(request, result)
        }, async |registry| {
            let session = start(registry, &["origin", "double"]).await;
            let origin = &describe(&session, "origin").await["tools"][0];
            let double = &describe(&session, "double").await["tools"][0];
            let origin_name = name(origin);
            let double_name = name(double);
            assert_eq!(run(&session, origin, format!("{origin_name}({{}})['data']['n'] + 1")).await.unwrap(), 5);
            let select = if closed { "data" } else { "{'n': data['n'], 'extra': data.get('extra')}" };
            let result = run(&session, origin, format!("n = {origin_name}({{}})['data']['n']\ndata = {double_name}({{'n':n}})['data']\n{select}")).await.unwrap();
            assert_eq!(result, if closed { json!({"n":8}) } else { json!({"n":8,"extra":"kept"}) });
        }).await;
        let calls: Vec<_> = tool_calls(&requests)
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(calls, ["origin", "origin", "double"]);
    }
}

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn schema_less_data_can_be_narrowed_before_use() {
    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        reply(request, match request.body()["method"].as_str().unwrap() {
            "server/discover" => json!({"supportedVersions":["2026-07-28"], "capabilities":{"tools":{}}}),
            "tools/list" => json!({"tools":[{"name":"read", "annotations":{"readOnlyHint":true}, "inputSchema":{"type":"object"}}]}),
            "tools/call" => json!({"content":[], "structuredContent":{"n":6}}),
            method => panic!("unexpected MCP method {method}"),
        })
    }, async |registry| {
        let session = start(registry, &["read"]).await;
        let tool = &describe(&session, "read").await["tools"][0];
        let read = name(tool);
        let script = format!("data = {read}({{}}).get('data')\nn = data.get('n') if isinstance(data, dict) else None\nn + 1 if isinstance(n, int) else None");
        assert_eq!(run(&session, tool, script).await.unwrap(), 7);
    }).await;
    assert_eq!(tool_calls(&requests).count(), 1);
}

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn discovery_explains_generic_input_declarations() {
    let small = json!({"type":"object", "required":["query"], "properties":{
        "query":{"type":"string", "minLength":1, "enum":["keyword"]},
        "order":{"type":"string", "enum":["asc", "desc"], "default":"asc"}
    }});
    let mut large = small.clone();
    large["$defs"] =
        json!({"QueryAlias":{"$ref":"#/$defs/Query"}, "Query":small["properties"]["query"]});
    large["properties"]["query"] = json!({"$ref":"#/$defs/QueryAlias"});
    for field in 0..64 {
        large["properties"][format!("z_optional_{field:02}")] =
            json!({"type":"string", "description":"x".repeat(64)});
    }
    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        reply(request, match request.body()["method"].as_str().unwrap() {
            "server/discover" => json!({"supportedVersions":["2026-07-28"], "capabilities":{"tools":{}}}),
            "tools/list" => json!({"tools":[
                {"name":"small", "annotations":{"readOnlyHint":true}, "inputSchema":small},
                {"name":"large", "annotations":{"readOnlyHint":true}, "inputSchema":large},
            ]}),
            "tools/call" => json!({"content":[], "structuredContent":request.body()["params"]["arguments"]}),
            method => panic!("unexpected MCP method {method}"),
        })
    }, async |registry| {
        let session = start(registry, &["small", "large"]).await;
        for wire in ["small", "large"] {
            let catalog = describe(&session, wire).await;
            let tool = &catalog["tools"][0];
            assert!(catalog["python"].as_str().unwrap().contains("args: dict[str, JsonValue]"));
            let schema = &tool["inputSchema"];
            assert_eq!(tool["inputSchemaPartial"].as_bool(), (wire == "large").then_some(true));
            assert!(schema.to_string().len() <= 2048);
            assert_eq!(schema["required"], small["required"]);
            for key in ["query", "order"] {
                assert_eq!(schema["properties"][key], small["properties"][key]);
            }
            let read = name(tool);
            for invalid in ["{}", "{'query': 'keyword', 'order': 'invalid'}"] {
                let error = run(&session, tool, format!("{read}({invalid})")).await.unwrap_err();
                assert!(error.to_string().contains("input schema"), "{error}");
            }
            let key = schema["required"][0].as_str().unwrap();
            let args = json!({ key: schema["properties"][key]["enum"][0], "order": schema["properties"]["order"]["default"] });
            assert_eq!(run(&session, tool, format!("{read}({args})['data']")).await.unwrap(), args);
        }
    }).await;
    assert_eq!(tool_calls(&requests).count(), 2);
}

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn conditional_catalog_verifies_every_page_and_guards_dispatch() {
    let remote = Cell::new("one");
    let torn = Cell::new(false);
    let invalid_ack = Cell::new(false);
    let race = Cell::new(false);
    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        let body = request.body();
        let method = body["method"].as_str().unwrap();
        let params = &body["params"];
        let condition = params["_meta"][CATALOG_REVISION_EXTENSION]["ifRevision"].as_str();
        let result = match method {
            "server/discover" => json!({"supportedVersions":["2026-07-28"], "capabilities":{
                "tools":{}, "extensions":{CATALOG_REVISION_EXTENSION:{"version":1}}
            }}),
            "tools/list" => {
                let revision = remote.get();
                match (params["cursor"].as_str(), condition) {
                    (None, Some(_)) if invalid_ack.get() => json!({"_meta": {CATALOG_REVISION_EXTENSION: {"revision":"wrong", "unchanged":true}}}),
                    (None, Some(known)) if known == revision => {
                        if race.replace(false) { remote.set("three"); }
                        json!({"_meta": {CATALOG_REVISION_EXTENSION: {"revision":revision, "unchanged":true}}})
                    }
                    (None, _) => json!({"nextCursor":"last", "_meta":{CATALOG_REVISION_EXTENSION:{"revision":revision}}, "tools":[
                        {"name":"first", "annotations":{"readOnlyHint":true}, "inputSchema":{"type":"object"}},
                    ]}),
                    (Some("last"), None) => json!({"_meta": {CATALOG_REVISION_EXTENSION: {"revision":if torn.get() {"wrong"} else {revision}}}, "tools":[
                        {"name":"second", "description":revision, "annotations":{"readOnlyHint":true}, "inputSchema":{"type":"object"}},
                    ]}),
                    _ => panic!("unexpected list request: {params}"),
                }
            }
            "tools/call" => {
                let expected = condition.expect("call must carry the verified remote revision");
                if expected != remote.get() {
                    return FixtureReply::Send(Reply::json(json!({"jsonrpc":"2.0", "id":body["id"],
                        "error":{"code":-32074, "message":"catalog revision changed"}})));
                }
                json!({"content":[], "structuredContent":remote.get()})
            }
            _ => panic!("unexpected MCP method {method}"),
        };
        reply(request, result)
    }, async |registry| {
        let session = start(registry, &["second"]).await;
        let old = &describe(&session, "second").await["tools"][0];
        let code = format!("{}({{}})['data']", name(old));
        assert_eq!(run(&session, old, code.clone()).await.unwrap(), "one");

        invalid_ack.set(true);
        assert!(run(&session, old, code.clone()).await.unwrap_err().to_string().contains("could not verify"));
        invalid_ack.set(false);
        remote.set("two");
        torn.set(true);
        assert!(run(&session, old, code.clone()).await.unwrap_err().to_string().contains("could not verify"));
        assert_eq!(describe(&session, "second").await["tools"][0]["revision"], old["revision"]);
        torn.set(false);
        assert!(run(&session, old, code.clone()).await.unwrap_err().to_string().contains("catalog changed"));
        let next = &describe(&session, "second").await["tools"][0];
        assert_eq!(next["description"], "two");
        assert_ne!(next["revision"], old["revision"]);
        assert_eq!(run(&session, next, code.clone()).await.unwrap(), "two");
        race.set(true);
        let error = run(&session, next, code).await.unwrap_err().to_string();
        assert!(error.contains("#1 rejected") && error.contains("no calls were replayed"), "{error}");
    }).await;
    let calls: Vec<_> = tool_calls(&requests)
        .map(|p| {
            p["_meta"][CATALOG_REVISION_EXTENSION]["ifRevision"]
                .as_str()
                .unwrap()
        })
        .collect();
    assert_eq!(calls, ["one", "two", "two"]);
    let lists: Vec<_> = requests
        .iter()
        .map(Request::body)
        .filter(|b| b["method"] == "tools/list")
        .map(|b| {
            (
                b["params"]["cursor"].as_str(),
                b["params"]["_meta"][CATALOG_REVISION_EXTENSION]["ifRevision"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        lists,
        [
            (None, None),
            (Some("last"), None),
            (None, Some("one")),
            (None, Some("one")),
            (None, Some("one")),
            (Some("last"), None),
            (None, Some("one")),
            (Some("last"), None),
            (None, Some("two")),
            (None, Some("two")),
        ]
    );
}

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn scripted_reads_have_a_separate_bounded_deadline() {
    use tokio::time::{self, Duration};

    let (send, mut calls) = tokio::sync::mpsc::unbounded_channel();
    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        reply(request, match request.body()["method"].as_str().unwrap() {
            "server/discover" => json!({"supportedVersions":["2026-07-28"], "capabilities":{"tools":{}}}),
            "tools/list" => json!({"tools":[{"name":"lookup", "annotations":{"readOnlyHint":true}, "inputSchema":{"type":"object"}}]}),
            "tools/call" => return FixtureReply::Stream(send.clone()),
            method => panic!("unexpected MCP method {method}"),
        })
    }, async |registry| {
        let session = start(registry, &["lookup"]).await;
        let tool = &describe(&session, "lookup").await["tools"][0];
        for seconds in [2, 31] {
            let args = json!({"server":"tracker", "name":name(tool), "revision":tool["revision"], "arguments":{}});
            let cancel = CancellationToken::new();
            let read = session.scripted_read(args, &cancel);
            tokio::pin!(read);
            let (request, mut socket) = tokio::select! {
                result = &mut read => panic!("read ended before dispatch: {result:?}"),
                call = calls.recv() => call.unwrap(),
            };
            time::pause();
            time::advance(Duration::from_secs(seconds)).await;
            time::resume();
            if seconds == 2 {
                Reply::json(json!({"jsonrpc":"2.0", "id":request["id"], "result":{"content":[], "structuredContent":42}}))
                    .write(&mut socket).await;
                assert_eq!(read.await.unwrap()["data"], 42);
            } else {
                let error = time::timeout(Duration::from_secs(1), read).await.unwrap().unwrap_err();
                assert_eq!(error.category(), "timeout");
                assert!(error.to_string().contains("MCP read timed out"));
            }
        }
    }).await;
    assert_eq!(tool_calls(&requests).count(), 2);
}

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn script_diagnostics_preserve_call_counts_without_revealing_data() {
    let ((), requests) = with_fixture(&[("tracker", AuthMethod::None)], &["tracker"], |request| {
        reply(request, match request.body()["method"].as_str().unwrap() {
            "server/discover" => json!({"supportedVersions":["2026-07-28"], "capabilities":{"tools":{}}}),
            "tools/list" => json!({"tools":[{"name":"read", "annotations":{"readOnlyHint":true}, "inputSchema":{"type":"object"}, "outputSchema":{"type":"string"}}]}),
            "tools/call" => json!({"content":[], "structuredContent":"wire-secret"}),
            method => panic!("unexpected MCP method {method}"),
        })
    }, async |registry| {
        let session = start(registry, &["read"]).await;
        let tool = &describe(&session, "read").await["tools"][0];
        let read = name(tool);
        let padding = "\n".repeat(10);
        for (code, diagnostic) in [
            ("if 'script-secret'\n    pass".into(), "syntax error at line 1"),
            (format!("{padding}if 'script-secret'\n    pass"), "syntax error at line 11"),
            (format!("{padding}'script-secret' + 1"), "type check failed at line 11"),
            (format!("value = {read}({{}})['data']\nprint('stdout-secret')\nraise ValueError(value)"), "runtime error"),
        ] {
            let error = run(&session, tool, code).await.unwrap_err().to_string();
            assert!(error.contains(diagnostic), "{error}");
            assert!(!error.contains("-secret"), "{error}");
        }
        let repeat = |count| format!("for i in range({count}):\n    {read}({{'i': i, 'token': 'argument-secret'}})\n{count}");
        assert_eq!(run(&session, tool, repeat(8)).await.unwrap(), 8);
        let error = run(&session, tool, repeat(9)).await.unwrap_err().to_string();
        assert!(error.contains("host call limit"), "{error}");
        assert_eq!(error.matches(" completed").count(), 8, "{error}");
        assert!(error.ends_with("no calls were replayed"), "{error}");
        assert!(!error.contains("-secret"), "{error}");
    }).await;
    let indexes: Vec<_> = tool_calls(&requests)
        .map(|p| p["arguments"]["i"].as_u64())
        .collect();
    assert_eq!(
        indexes,
        std::iter::once(None)
            .chain((0..8).map(Some))
            .chain((0..8).map(Some))
            .collect::<Vec<_>>()
    );
}
