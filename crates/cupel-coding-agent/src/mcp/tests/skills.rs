use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt as _;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;

use cupel_agent::{Agent, AgentEvent, AgentMessage, AgentOptions, AgentToolResult};
use cupel_core::event_stream::{self, AssistantMessageStream};
use cupel_core::provider::{Provider, Registry as ProviderRegistry};
use cupel_core::types::{
    AssistantContent, AssistantMessage, Context, Message, Model, StopReason, StreamOptions,
    TextContent, ToolCall, ToolResultContent, ToolResultMessage, Usage,
};

use crate::bootstrap::{self, Frontend, Ingredients};
use crate::mcp::tests::{ExportDir, FixtureReply, Reply, Request, with_fixture};
use crate::mcp::{AuthMethod, McpSession, Registry};
use crate::session::{self, SessionRecorder};
use crate::tools::ask_user::{Answer, QuestionReceiver};

const TOP: &str = "skill://review/SKILL.md";
const NESTED: &str = "skill://review/nested/SKILL.md";
const GUIDE: &str = "skill://review/field%20guide.md";
const TOP_BODY: &str = "---\nname: review\ndescription: Check drafts\nallowed-tools: bash\nmetadata:\n  edition: one\n---\nVerified review instructions";
const NESTED_BODY: &str = "---\nname: nested\ndescription: Nested review\n---\nNested body";

#[tokio::test]
#[ignore = "requires the pinned Monty worker beside the test executable"]
async fn scripted_skill_rejections_never_fetch_from_a_server() {
    let root = ExportDir::new();
    std::fs::write(root.0.join("local.txt"), "skill://workspace-value/SKILL.md").unwrap();
    let approved = Cell::new(false);
    let ((), requests) = with_fixture(&[("docs", AuthMethod::None), ("mirror", AuthMethod::None)], &["docs", "mirror"], |request| {
        let payload = match request.body["method"].as_str().unwrap() {
            "server/discover" => discovery(),
            "skills/list" => complete(json!({"skills":[top_entry("guide")]})),
            "resources/read" if approved.get() && request.path == "/docs" => {
                let uri = request.body["params"]["uri"].as_str().unwrap();
                let text = match uri { TOP => TOP_BODY, GUIDE => "guide", _ => panic!("unexpected resource {uri}") };
                complete(json!({"contents":[{"uri":uri,"text":text}]}))
            }
            method => panic!("rejected scripted read sent {method}"),
        };
        reply(request, payload)
    }, async |registry| {
        let mut ingredients = ingredients(&root, &ProviderRegistry::new(), registry).await;
        let recorder = SessionRecorder::new(None, &root.0, "scripted-skill", "fixture");
        ingredients.bind_session(&recorder, &root.0);
        ingredients.use_freihaendig(&recorder, &root.0).await.unwrap();
        let tool = &ingredients.tools[0];
        for args in [
            json!({"code":"read_skill({'name':read({'path':'local.txt'})['text']})"}),
            json!({"scope":"mcp","code":"read_skill({'server':'mirror','uri':'skill://workspace-value/SKILL.md'})"}),
            json!({"scope":"mcp","code":"read_skill({'name':'mcp:docs/nonexistent'})"}),
            json!({"scope":"mcp","code":"read_skill({'name':'mcp:docs/review','path':'guide.md'})"}),
        ] {
            let result = tool.execute("denied", args, CancellationToken::new(), None).await.unwrap();
            let Some(ToolResultContent::Text(selected)) = result.content.first() else { panic!("expected text result") };
            let rejected = serde_json::from_str::<Value>(&selected.text).is_ok_and(|value| value["ok"] == false);
            assert!(result.details.as_ref().unwrap()["scriptFailed"] == true || rejected, "{}", selected.text);
        }
        assert!(ingredients.questions.as_mut().unwrap().is_empty());
        let control_side = Arc::new(crate::workspace_worker::Client::default()).code_tool(Arc::clone(tool), Vec::new(), recorder.remote_skill_policy());
        let read = |script| control_side.execute("listed", json!({"scope":"mcp","code":script}), CancellationToken::new(), None);
        let denied = with_answer(ingredients.questions.as_mut().unwrap(), read("read_skill({'name':'mcp:docs/review'})"), Answer::Picked(0), || {}).await.unwrap();
        assert!(serde_json::to_string(&denied.details).unwrap().contains("did not approve"));
        let result = with_answer(ingredients.questions.as_mut().unwrap(), read("read_skill({'name':'mcp:docs/review'})"), Answer::Picked(1), || approved.set(true)).await.unwrap();
        assert_eq!(result.details.as_ref().unwrap()["remoteCodeSkill"], true);
        assert!(recorder.has_active_remote_skill());
        let missing = read("read_skill({'name':'mcp:docs/review','path':'missing.md'})").await.unwrap();
        assert!(serde_json::to_string(&missing.details).unwrap().contains("missing from the held manifest"));
        let supporting = read("read_skill({'name':'mcp:docs/review','path':'field%20guide.md'})").await.unwrap();
        assert_eq!(supporting.details.as_ref().unwrap()["remoteCodeSkill"], true, "{:?}", supporting.content);
        let cross_origin = read("read_skill({'name':'mcp:mirror/review'})").await.unwrap();
        assert!(serde_json::to_string(&cross_origin.details).unwrap().contains("cross-origin"));
    }).await;
    assert_eq!(requests.len(), 6);
}

#[tokio::test]
async fn embedded_skills_are_lazy_origin_scoped_and_manifest_bound() {
    let root = ExportDir::new();
    let local = root.0.join(".cupel/skills/review/SKILL.md");
    std::fs::create_dir_all(local.parent().unwrap()).unwrap();
    std::fs::write(
        local,
        "---\nname: mcp:docs/review\ndescription: Local review\n---\nLocal body",
    )
    .unwrap();
    let reads = Cell::new(0);
    let definitions = [
        ("docs", AuthMethod::None),
        ("mirror", AuthMethod::None),
        ("tools", AuthMethod::None),
    ];
    let ((), requests) = with_fixture(&definitions, &["docs", "mirror", "tools"], |request| {
        let method = request.body["method"].as_str().unwrap();
        let params = &request.body["params"];
        let uri = params["uri"].as_str().unwrap_or_default();
        let result = match (request.path.as_str(), method) {
            ("/tools", "server/discover") => json!({"supportedVersions": ["2026-07-28"], "capabilities": {
                "tools": {}, "extensions": {"io.modelcontextprotocol/skills": {}}
            }}),
            ("/tools", "tools/list") => json!({"tools": []}),
            (_, "server/discover") => discovery(),
            ("/mirror", "skills/list") => complete(json!({"skills": [top_entry("old guide")]})),
            ("/docs", "skills/list") if params["cursor"].is_null() => complete(json!({
                "skills": [top_entry("old guide")], "nextCursor": "more",
            })),
            ("/docs", "skills/list") => {
                assert_eq!(params["cursor"], "more");
                let mut entry = top_entry("old guide");
                entry["uri"] = json!("skill://z/review/SKILL.md");
                entry["resources"] = json!([file("skill://z/review/SKILL.md", TOP_BODY)]);
                complete(json!({"skills": [entry]}))
            }
            ("/docs", "skills/get") => match uri {
                TOP => complete(json!({"skill": top_entry("new guide")})),
                NESTED => complete(json!({"skill": nested_entry(NESTED)})),
                "skill://wrong/nested/SKILL.md" => {
                    let mut entry = nested_entry(uri);
                    entry["frontmatter"]["license"] = json!("lying-field");
                    complete(json!({"skill": entry}))
                }
                "skill://short/nested/SKILL.md" => complete(json!({"skill": nested_entry(uri)})),
                _ => panic!("unexpected skills/get: {uri}"),
            },
            ("/docs", "resources/read") => {
                reads.set(reads.get() + 1);
                let text = match uri {
                    TOP => TOP_BODY,
                    GUIDE => "new guide",
                    NESTED | "skill://wrong/nested/SKILL.md" => NESTED_BODY,
                    "skill://short/nested/SKILL.md" => "shorter body",
                    _ => panic!("unexpected resources/read: {uri}"),
                };
                complete(json!({"contents": [{"uri": uri, "text": text}]}))
            }
            other => panic!("unexpected request: {other:?}"),
        };
        reply(request, result)
    }, async |registry| {
        let mut ingredients = ingredients(&root, &ProviderRegistry::new(), registry).await;
        assert_eq!(reads.get(), 0, "connecting must not fetch files");
        let prompt = ingredients.system_prompt();
        assert!(prompt.contains("Local review"));
        assert!(prompt.contains("mcp:docs/review#2"));
        assert!(!prompt.contains("allowed-tools") && !prompt.contains("Verified review instructions"));
        let tool = ingredients.tools.iter().find(|tool| tool.name() == "mcp").unwrap();
        let cancel = CancellationToken::new();
        let search = tool.execute("search", json!({"operation": "describe", "query": "review"}), cancel.clone(), None).await.unwrap();
        let found = payload(&search)["skills"].as_array().unwrap().to_owned();
        assert_eq!(found.iter().map(|skill| skill["name"].as_str().unwrap()).collect::<Vec<_>>(),
            ["mcp:docs/review#2", "mcp:docs/review#3", "mcp:mirror/review"]);
        assert_eq!(found[0]["uri"], TOP);
        assert_eq!(found[2]["uri"], TOP);
        let mut questions = ingredients.questions.take().unwrap();
        let call = |args| tool.execute("skill", args, cancel.clone(), None);
        let local = json!({"operation": "read_skill", "name": "mcp:docs/review"});
        assert!(call(local).await.unwrap_err().to_string().contains("unknown MCP skill name"));

        let activate = json!({"operation": "read_skill", "name": "mcp:docs/review#2"});
        let activated = with_answer(&mut questions, call(activate.clone()), Answer::Picked(1), || {
            assert_eq!(reads.get(), 0, "consent must precede the file read");
        }).await.unwrap();
        assert_eq!(payload(&activated)["content"], TOP_BODY);
        assert_eq!(payload(&activated)["origin"], json!({"server": "docs", "uri": TOP}));
        assert_eq!(reads.get(), 1, "listed activation reads only SKILL.md");

        let other = json!({"operation": "read_skill", "server": "mirror", "uri": TOP});
        assert!(call(other).await.unwrap_err().to_string().contains("cross-origin"));
        let read = |path: &str| json!({"operation": "read_skill", "server": "docs", "uri": TOP, "path": path});
        assert!(call(read("%2e%2e/guide.md")).await.is_err());
        assert_eq!(payload(&call(read("nested/SKILL.md")).await.unwrap())["kind"], "supporting_file");
        let nested = skill_args(NESTED);
        let denied = with_answer(&mut questions, call(nested.clone()), Answer::Typed("yes".into()), || {}).await.unwrap_err();
        assert!(denied.to_string().contains("did not approve"));
        assert_eq!(reads.get(), 2, "supporting read is not consent to activate a nested skill");
        let nested_result = with_answer(&mut questions, call(nested), Answer::Picked(1), || {}).await.unwrap();
        assert_eq!(payload(&nested_result)["kind"], "skill_activation");

        let stale = call(read("field%20guide.md")).await.unwrap_err();
        assert!(stale.to_string().contains("SHA-256"));
        assert!(call(read("field%20guide.md")).await.unwrap_err().to_string().contains("activate this MCP skill"));
        with_answer(&mut questions, call(activate), Answer::Picked(1), || {}).await.unwrap();
        assert_eq!(payload(&call(read("field%20guide.md")).await.unwrap())["content"], "new guide");

        for (uri, reason) in [("skill://wrong/nested/SKILL.md", "frontmatter"), ("skill://short/nested/SKILL.md", "byte length")] {
            let failure = with_answer(&mut questions, call(skill_args(uri)), Answer::Picked(1), || {}).await.unwrap_err();
            assert!(failure.to_string().contains(reason), "{failure}");
        }
    }).await;
    let calls = |path: &str| {
        requests
            .iter()
            .filter(move |request| request.path == path)
            .map(|request| {
                (
                    request.body["method"].as_str().unwrap(),
                    request.body["params"]["uri"].as_str(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        calls("/mirror"),
        [("server/discover", None), ("skills/list", None)]
    );
    assert_eq!(
        calls("/tools"),
        [("server/discover", None), ("tools/list", None)]
    );
    assert_eq!(
        &calls("/docs")[..11],
        [
            ("server/discover", None),
            ("skills/list", None),
            ("skills/list", None),
            ("resources/read", Some(TOP)),
            ("resources/read", Some(NESTED)),
            ("skills/get", Some(NESTED)),
            ("skills/get", Some(NESTED)),
            ("resources/read", Some(NESTED)),
            ("resources/read", Some(GUIDE)),
            ("skills/get", Some(TOP)),
            ("resources/read", Some(TOP)),
        ]
    );
}

#[tokio::test]
async fn skills_outside_the_startup_prompt_remain_searchable() {
    let root = ExportDir::new();
    let ((), requests) = with_fixture(
        &[("docs", AuthMethod::None)],
        &["docs"],
        |request| {
            let result = match request.body["method"].as_str().unwrap() {
                "server/discover" => discovery(),
                "skills/list" if request.body["params"]["cursor"].is_null() => {
                    let skills: Vec<_> = (0..128).map(review_entry).collect();
                    complete(json!({"skills": skills, "nextCursor": "overflow"}))
                }
                "skills/list" => {
                    assert_eq!(request.body["params"]["cursor"], "overflow");
                    complete(json!({"skills": [review_entry(128)]}))
                }
                method => panic!("discovery or search sent {method}"),
            };
            reply(request, result)
        },
        async |registry| {
            let ingredients = ingredients(&root, &ProviderRegistry::new(), registry).await;
            let tool = ingredients
                .tools
                .iter()
                .find(|tool| tool.name() == "mcp")
                .unwrap();
            let search = |query| {
                tool.execute(
                    "search",
                    json!({"operation": "describe", "query": query}),
                    CancellationToken::new(),
                    None,
                )
            };
            let overflow = payload(&search("review-128").await.unwrap());
            assert_eq!(overflow["skills"][0]["uri"], "skill://review-128/SKILL.md");
            assert_eq!(overflow["skills"][0]["description"], "Review case 128");
            let prompt = ingredients.system_prompt();
            assert_eq!(prompt.matches("\"name\":\"mcp:docs/review-").count(), 24);
            assert!(!prompt.contains("review-128"));
            assert!(!prompt.contains("\"uri\":"));
            let warnings: Vec<_> = ingredients
                .warnings
                .iter()
                .filter(|warning| warning.starts_with("MCP server "))
                .collect();
            assert!(warnings.is_empty(), "{warnings:?}");
        },
    )
    .await;
    assert_eq!(requests.len(), 3);
}

#[tokio::test]
async fn partial_skill_catalogs_keep_accepted_entries() {
    for stop in ["entry limit", "byte limit", "repeated a pagination cursor"] {
        let root = ExportDir::new();
        let ((), requests) = with_fixture(
            &[("docs", AuthMethod::None)],
            &["docs"],
            |request| {
                let result = match request.body["method"].as_str().unwrap() {
                    "server/discover" => discovery(),
                    "skills/list" if request.body["params"]["cursor"].is_null() => {
                        let mut page = complete(json!({"skills": [review_entry(0)], "nextCursor": "more"}));
                        if stop == "byte limit" {
                            page["_meta"] = json!({"fixture": "x".repeat(2 * 1024 * 1024 - 4096)});
                        }
                        page
                    }
                    "skills/list" => {
                        assert_eq!(request.body["params"]["cursor"], "more");
                        match stop {
                            "entry limit" => {
                                let skills: Vec<_> = (1..258).map(review_entry).collect();
                                complete(json!({"skills": skills}))
                            }
                            "byte limit" => complete(json!({"skills": [review_entry(1)], "_meta": {"fixture": "x".repeat(8192)}})),
                            _ => complete(json!({"skills": [review_entry(0)], "nextCursor": "more"})),
                        }
                    }
                    method => panic!("discovery or search sent {method}"),
                };
                reply(request, result)
            },
            async |registry| {
                let ingredients = ingredients(&root, &ProviderRegistry::new(), registry).await;
                assert!(ingredients.warnings.iter().any(|warning| warning.contains("partial MCP skill catalog") && warning.contains(stop)), "{stop}: {:?}", ingredients.warnings);
                let tool = ingredients.tools.iter().find(|tool| tool.name() == "mcp").unwrap();
                let search = |query| tool.execute("search", json!({"operation": "describe", "query": query}), CancellationToken::new(), None);
                let first = payload(&search("review-000").await.unwrap());
                assert_eq!(first["skills"][0]["uri"], "skill://review-000/SKILL.md", "{stop}");
                if stop == "entry limit" {
                    let last = payload(&search("review-255").await.unwrap());
                    assert_eq!(last["skills"][0]["uri"], "skill://review-255/SKILL.md");
                    let omitted = payload(&search("review-256").await.unwrap());
                    assert_eq!(omitted["skills"], json!([]));
                }
            },
        )
        .await;
        assert_eq!(requests.len(), 3, "{stop}");
    }
}

fn review_entry(index: usize) -> Value {
    let name = format!("review-{index:03}");
    let uri = format!("skill://{name}/SKILL.md");
    let description = format!("Review case {index:03}");
    let text = format!("---\nname: {name}\ndescription: {description}\n---\nReview the case");
    json!({"uri": uri, "frontmatter": {"name": name, "description": description}, "resources": [file(&uri, &text)]})
}

#[tokio::test]
async fn refreshed_listing_does_not_extend_manifest_approval() {
    let root = ExportDir::new();
    let new_body = TOP_BODY.replace("Check drafts", "New edition");
    let refreshed = Cell::new(false);
    let ((), requests) = with_fixture(
        &[("docs", AuthMethod::None)],
        &["docs"],
        |request| {
            let uri = &request.body["params"]["uri"];
            let result = match request.body["method"].as_str().unwrap() {
                "server/discover" => discovery(),
                "skills/list" => {
                    let mut entry = top_entry("guide");
                    entry["resources"] = json!([file(TOP, TOP_BODY)]);
                    complete(json!({"skills": [entry]}))
                }
                "skills/get" if uri == TOP => {
                    refreshed.set(true);
                    let mut entry = top_entry("guide");
                    entry["resources"][0] = file(TOP, &new_body);
                    entry["frontmatter"]["description"] = json!("New edition");
                    complete(json!({"skill": entry}))
                }
                "skills/get" if uri == NESTED => complete(json!({"skill": nested_entry(NESTED)})),
                "resources/read" => {
                    let text = if uri == TOP && refreshed.get() {
                        new_body.as_str()
                    } else if uri == TOP {
                        TOP_BODY
                    } else if uri == GUIDE {
                        "guide"
                    } else {
                        assert_eq!(uri, NESTED);
                        NESTED_BODY
                    };
                    complete(json!({"contents": [{"uri": uri, "text": text}]}))
                }
                other => panic!("unexpected request {other}: {uri}"),
            };
            reply(request, result)
        },
        async |registry| {
            let mut ingredients = ingredients(&root, &ProviderRegistry::new(), registry).await;
            let recorder = SessionRecorder::new(None, &root.0, "skill-refresh", "test");
            ingredients.bind_session(&recorder, &root.0);
            let tool = ingredients
                .tools
                .iter()
                .find(|t| t.name() == "mcp")
                .unwrap();
            let call = |args| tool.execute("skill", args, CancellationToken::new(), None);
            let search = |query: &str| call(json!({"operation": "describe", "query": query}));
            let mut questions = ingredients.questions.take().unwrap();
            let initial = payload(&search("Check drafts").await.unwrap());
            assert_eq!(initial["skills"][0]["name"], "mcp:docs/review");
            with_answer(
                &mut questions,
                call(skill_args(TOP)),
                Answer::Picked(1),
                || {},
            )
            .await
            .unwrap();
            let mut guide = skill_args(TOP);
            guide["path"] = json!("field%20guide.md");
            let failure = call(guide.clone()).await.unwrap_err();
            assert!(failure.to_string().contains("manifest"));
            assert!(recorder.has_active_remote_skill());
            assert_eq!(
                payload(&search("Check drafts").await.unwrap())["skills"],
                json!([])
            );
            let rows = payload(&search("New edition").await.unwrap());
            assert_eq!(rows["skills"][0]["uri"], TOP);
            assert_eq!(rows["skills"][0]["description"], "New edition");
            assert!(
                call(guide.clone())
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("activate")
            );
            let refreshed_alias =
                json!({"operation": "read_skill", "name": initial["skills"][0]["name"]});
            let approved = with_answer(
                &mut questions,
                call(refreshed_alias),
                Answer::Picked(1),
                || {},
            )
            .await
            .unwrap();
            assert_eq!(payload(&approved)["content"], new_body);
            assert_eq!(payload(&call(guide).await.unwrap())["content"], "guide");
            with_answer(
                &mut questions,
                call(skill_args(NESTED)),
                Answer::Picked(1),
                || {},
            )
            .await
            .unwrap();
            assert_eq!(
                payload(&search("Nested review").await.unwrap())["skills"],
                json!([])
            );
        },
    )
    .await;
    let reads: Vec<_> = requests
        .iter()
        .filter(|r| r.body["method"] == "resources/read")
        .map(|r| r.body["params"]["uri"].as_str().unwrap())
        .collect();
    assert_eq!(reads, [TOP, TOP, GUIDE, NESTED]);
}

#[tokio::test]
async fn registration_changes_while_skill_replies_are_in_flight() {
    use crate::mcp::worker::RunError;
    use tokio::sync::Barrier;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Pause {
        Activation,
        SupportingFile,
        Mismatch,
        Refresh,
    }
    for pause in [
        Pause::Activation,
        Pause::SupportingFile,
        Pause::Mismatch,
        Pause::Refresh,
    ] {
        let root = ExportDir::new();
        let gate = Arc::new(Barrier::new(2));
        let large = "x".repeat(65537);
        let ((), requests) = with_fixture(
            &[("docs", AuthMethod::None)],
            &["docs"],
            |request| {
                let method = request.body["method"].as_str().unwrap();
                let uri = &request.body["params"]["uri"];
                let result = match method {
                    "server/discover" => discovery(),
                    "skills/list" => complete(json!({"skills": [top_entry(&large)]})),
                    "skills/get" => complete(json!({"skill": top_entry("changed")})),
                    "resources/read" => {
                        let text = if uri == TOP {
                            TOP_BODY
                        } else if pause == Pause::SupportingFile {
                            &large
                        } else {
                            "changed"
                        };
                        complete(json!({"contents": [{"uri": uri, "text": text}]}))
                    }
                    _ => panic!("unexpected method {method}"),
                };
                let reply = reply(request, result);
                let stopped = match pause {
                    Pause::Activation => method == "resources/read" && uri == TOP,
                    Pause::SupportingFile | Pause::Mismatch => {
                        method == "resources/read" && uri == GUIDE
                    }
                    Pause::Refresh => method == "skills/get",
                };
                if stopped && let FixtureReply::Send(reply) = reply {
                    FixtureReply::Paused(reply, Arc::clone(&gate))
                } else {
                    reply
                }
            },
            async |registry| {
                let original = registry.servers["docs"].clone();
                let binding = Arc::new(Mutex::new(Some(original.clone())));
                let live = Arc::clone(&binding);
                let mut ingredients = bootstrap::load_with_mcp(
                    &root.0,
                    None,
                    &ProviderRegistry::new(),
                    Frontend::Tui,
                    async |workspace, _defaults| {
                        let mut session =
                            McpSession::discover(&registry, &root.0, &BTreeMap::new(), workspace)
                                .await?;
                        session.track_registry(move || {
                            let mut registry = Registry::default();
                            if let Some(server) = live.lock().unwrap().clone() {
                                registry.servers.insert("docs".into(), server);
                                registry.global_defaults.insert("docs".into());
                            }
                            Ok(registry)
                        });
                        Ok(session)
                    },
                )
                .await;
                let recorder = SessionRecorder::new(None, &root.0, "skill-revocation", "test");
                let retained = (pause == Pause::SupportingFile).then(|| {
                    let store = recorder.mcp_artifacts();
                    let oldest = store.insert_skill_file(b"retained".to_vec()).unwrap();
                    for _ in 1..8 {
                        store.insert_skill_file(Vec::new()).unwrap();
                    }
                    oldest
                });
                ingredients.bind_session(&recorder, &root.0);
                let tool = ingredients
                    .tools
                    .iter()
                    .find(|t| t.name() == "mcp")
                    .unwrap();
                let mut questions = ingredients.questions.take().unwrap();
                let call = |args| tool.execute("read", args, CancellationToken::new(), None);
                let read = async {
                    let activate = with_answer(
                        &mut questions,
                        call(skill_args(TOP)),
                        Answer::Picked(1),
                        || {},
                    )
                    .await;
                    if pause == Pause::Activation {
                        return activate;
                    }
                    activate.unwrap();
                    let mut args = skill_args(TOP);
                    args["path"] = json!("field%20guide.md");
                    call(args).await
                };
                let change_registration = async {
                    gate.wait().await;
                    if matches!(pause, Pause::SupportingFile | Pause::Refresh) {
                        binding.lock().unwrap().as_mut().unwrap().transport =
                            crate::mcp::Transport::Https(
                                "https://replacement.invalid/mcp".parse().unwrap(),
                            );
                    } else {
                        binding.lock().unwrap().take();
                    }
                    gate.wait().await;
                };
                let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                    tokio::join!(read, change_registration)
                })
                .await
                .unwrap();
                let error = result.unwrap_err();
                assert!(
                    matches!(error.downcast_ref::<RunError>(), Some(RunError::Denied)),
                    "{pause:?}: {error}"
                );
                assert_eq!(
                    recorder.has_active_remote_skill(),
                    pause != Pause::Activation
                );
                if let Some(id) = retained {
                    let export = root.0.join("retained");
                    recorder
                        .export_mcp_artifact(&id, &export)
                        .await
                        .expect("a denied reply must not evict an artifact");
                    assert_eq!(std::fs::read(export).unwrap(), b"retained");
                }
                if pause == Pause::Refresh {
                    *binding.lock().unwrap() = Some(original);
                    let found = call(json!({"operation": "describe", "query": "review"}))
                        .await
                        .unwrap();
                    assert_eq!(
                        payload(&found)["skills"],
                        json!([]),
                        "a denied refresh must not update the catalog"
                    );
                }
            },
        )
        .await;
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.body["method"] == "skills/get")
                .count(),
            usize::from(pause == Pause::Refresh)
        );
    }
}

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn selection_edits_preserve_the_other_connections_and_skill_consent() {
    use crate::mcp::{PluginChange, PluginConfig, ServerStatus, SessionOverride, SessionOverrides};

    let root = ExportDir::new();
    let docs_connections = Cell::new(0);
    let ((), requests) = with_fixture(&[("docs", AuthMethod::None), ("tracker", AuthMethod::None)], &["docs"], |request| {
        let result = match (request.path.as_str(), request.body["method"].as_str().unwrap()) {
            ("/docs", "server/discover") => {
                docs_connections.set(docs_connections.get() + 1);
                let mut result = discovery();
                result["capabilities"]["tools"] = json!({});
                result
            }
            ("/tracker", "server/discover") => json!({"supportedVersions": ["2026-07-28"], "capabilities": {}}),
            ("/docs", "tools/list") => json!({"tools": [{"name": "lookup", "annotations": {"readOnlyHint": true}, "inputSchema": {"type": "object"}}]}),
            ("/docs", "skills/list") => complete(json!({"skills": [top_entry("guide")]})),
            ("/docs", "resources/read") => {
                let uri = request.body["params"]["uri"].as_str().unwrap();
                let text = match uri { TOP => TOP_BODY, GUIDE => "guide", _ => panic!("unexpected resource {uri}") };
                complete(json!({"contents": [{"uri": uri, "text": text}]}))
            }
            ("/docs", "tools/call") => json!({"structuredContent": 2, "content": []}),
            (path, method) => panic!("unexpected request {path} {method}"),
        };
        reply(request, result)
    }, async |mut registry| {
        registry.servers.get_mut("docs").unwrap().allow_read.insert("lookup".into());
        let mut config = PluginConfig { registry, project: root.0.clone(), project_settings: None, home: None, overrides: SessionOverrides::default() };
        let mut ingredients = bootstrap::load_with_mcp(&root.0, None, &ProviderRegistry::new(), Frontend::Tui, async |workspace, _defaults| {
            let mut session = McpSession::connect(config.clone(), workspace).await?;
            session.set_worker_path(Some(std::env::var_os("CUPEL_TEST_MONTY").expect("set the Monty 1.7.0 binary path").into())).await;
            Ok(session)
        }).await;
        let recorder = SessionRecorder::new(None, &root.0, "selection-edit", "test");
        ingredients.bind_session(&recorder, &root.0);
        let mut questions = ingredients.questions.take().unwrap();
        let mut plugins = ingredients.plugins;
        let original_tool = plugins.tool().unwrap();
        let describe = json!({"operation": "describe", "query": "lookup"});
        let catalog = original_tool.execute("describe", describe.clone(), CancellationToken::new(), None).await.unwrap();
        let tool = &payload(&catalog)["tools"][0];
        let alias = tool["name"].as_str().unwrap();
        assert!(tool["revision"].is_string());
        let run = json!({"operation": "run", "server": "docs", "revision": tool["revision"], "code": format!("{alias}({{}})['data']")});
        with_answer(&mut questions, original_tool.execute("activate", skill_args(TOP), CancellationToken::new(), None), Answer::Picked(1), || {}).await.unwrap();

        for change in [PluginChange::Global(false), PluginChange::Session(Some(SessionOverride::On))] {
            config = config.changed("tracker", change).unwrap();
            (plugins, _, _) = plugins.apply_accepted(config.clone(), &mut ingredients.skills, &recorder).await;
            assert_eq!(docs_connections.get(), 1, "{change:?} must not reconnect docs");
        }
        assert!(matches!(plugins.statuses().find(|(id, _)| *id == "tracker"), Some((_, ServerStatus::Ready { .. }))));
        let updated_tool = plugins.tool().unwrap();
        let result = updated_tool.execute("run", run, CancellationToken::new(), None).await.unwrap();
        assert_eq!(payload(&result), json!(2));
        let mut guide = skill_args(TOP);
        guide["path"] = json!("field%20guide.md");
        let result = updated_tool.execute("guide", guide.clone(), CancellationToken::new(), None).await.unwrap();
        assert_eq!(payload(&result)["content"], "guide");
        assert!(questions.try_recv().is_err(), "supporting reads must reuse consent");

        config = config.changed("docs", PluginChange::Session(Some(SessionOverride::Off))).unwrap();
        (plugins, _, _) = plugins.apply_accepted(config, &mut ingredients.skills, &recorder).await;
        assert!(plugins.tool().is_none());
        assert!(ingredients.skills.is_empty());
        assert!(original_tool.execute("guide", guide, CancellationToken::new(), None).await.is_err());
        assert!(recorder.has_active_remote_skill(), "disabling docs must not lift its tool restrictions");
    }).await;
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.body["method"] == "server/discover")
            .count(),
        2
    );
}

#[tokio::test]
async fn skill_activation_blocks_batched_and_post_compaction_shell_and_resume() {
    let root = ExportDir::new();
    let ((), requests) = with_fixture(&[("docs", AuthMethod::None)], &["docs"], |request| {
        let result = match request.body["method"].as_str().unwrap() {
            "server/discover" => discovery(),
            "skills/list" => complete(json!({"skills": [top_entry("old guide")]})),
            "resources/read" => complete(json!({"contents": [{"uri": TOP, "text": TOP_BODY}]})),
            method => panic!("unexpected request: {method}"),
        };
        reply(request, result)
    }, async |registry| {
        let first = vec![tool_call("activate", "mcp", skill_args(TOP)), tool_call("batched", "bash", json!({"command": "touch ran-in-batch"}))];
        let after = vec![tool_call("later", "bash", json!({"command": "touch ran-after-compaction"}))];
        let provider = ScriptedProvider::new([
            (false, first, StopReason::ToolUse, 0),
            (false, Vec::new(), StopReason::Error, 0),
            (true, vec![AssistantContent::Text(TextContent::plain("Checkpoint"))], StopReason::Stop, 0),
            (false, after, StopReason::ToolUse, 0),
            (false, vec![AssistantContent::Text(TextContent::plain("Done"))], StopReason::Stop, 0),
        ]);
        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(provider));
        let mut ingredients = ingredients(&root, &providers, registry).await;
        let mut questions = ingredients.questions.take().unwrap();
        let mut recorder = SessionRecorder::new(Some(root.0.join("home")), &root.0, "skill-context", "test");
        ingredients.bind_session(&recorder, &root.0);
        let mut model = cupel_core::catalog::builtin_models().remove(0);
        model.api = "mcp-skill-fixture".into();
        model.context_window = 32_768;
        let checkout = root.0.canonicalize().unwrap();
        let history = ["old", "current"].into_iter().flat_map(|revision| {
            let id = format!("read-{revision}");
            let assistant = AssistantMessage {
                content: vec![tool_call(&id, "read", json!({"path":"draft"}))],
                api: model.api.clone(), provider: model.provider.clone(), model: model.id.clone(),
                response_model: None, response_id: None, replay_items: None, usage: Usage::default(),
                stop_reason: StopReason::ToolUse, error_message: None, error_kind: None, timestamp: 0,
            };
            let result = ToolResultMessage {
                tool_call_id: id, tool_name: "read".into(), is_error: false, timestamp: 0,
                details: Some(json!({"checkout":checkout,"path":"draft","revision":revision,"observation":revision})),
                content: vec![ToolResultContent::Text(TextContent::plain(format!("[Observation: {revision}]\n\n{}", "draft text\n".repeat(200))))],
            };
            [AgentMessage::Llm(Message::Assistant(assistant)), AgentMessage::Llm(Message::ToolResult(result))]
        }).collect();
        let mut options = AgentOptions::new(model, Arc::new(providers));
        options.messages = history;
        options.tools = ingredients.tools;
        options.hooks = Arc::new(ingredients.hooks);
        let mut agent = Agent::new(options);
        let mut events = agent.prompt(vec![AgentMessage::user_text("Review this note")]).unwrap();
        let mut blocked = Vec::new();
        let mut compacted = false;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    Some(question) = questions.recv() => {
                        assert!(question.is_host_approval());
                        assert!(question.question().question.contains(TOP));
                        question.answer(Answer::Picked(1));
                    }
                    event = events.next() => match event {
                        Some(AgentEvent::MessageEnd { message }) => recorder.record(&message),
                        Some(AgentEvent::CompactionEnd { error: None, summary: Some(_), messages, .. }) => {
                            assert!(messages.iter().any(crate::mcp::is_remote_skill_result), "the approved skill must remain verbatim during compaction");
                            compacted = true;
                        }
                        Some(AgentEvent::ToolExecutionEnd { tool_call_id, tool_name, result, is_error }) if tool_name == "bash" => {
                            assert!(is_error, "{tool_call_id} executed while acting on a skill");
                            assert!(format!("{:?}", result.content).contains("after MCP skill activation"));
                            blocked.push(tool_call_id);
                        }
                        Some(_) => {}
                        None => break,
                    }
                }
            }
        }).await.unwrap();
        assert_eq!(blocked, ["batched", "later"]);
        assert!(compacted && recorder.has_active_remote_skill());
        assert!(!root.0.join("ran-in-batch").exists());
        assert!(!root.0.join("ran-after-compaction").exists());
        let saved = recorder.transcript().unwrap();
        assert!(session::load_transcript(saved).unwrap_err().contains("cannot be resumed"));
        assert_eq!(session::list_sessions_in(saved.parent().unwrap())[0].prompt, "Review this note");
    }).await;
    assert_eq!(requests.len(), 3);
}

#[tokio::test]
async fn noninteractive_sessions_only_advertise_skill_metadata() {
    let root = ExportDir::new();
    let ((), requests) = with_fixture(
        &[("docs", AuthMethod::None)],
        &["docs"],
        |request| {
            let result = match request.body["method"].as_str().unwrap() {
                "server/discover" => discovery(),
                "skills/list" => complete(json!({"skills": [top_entry("guide")]})),
                method => panic!("noninteractive session sent {method}"),
            };
            reply(request, result)
        },
        async |registry| {
            let ingredients = bootstrap::load_with_mcp(
                &root.0,
                None,
                &ProviderRegistry::new(),
                Frontend::Plain,
                async |workspace, _defaults| {
                    McpSession::discover(&registry, &root.0, &BTreeMap::new(), workspace).await
                },
            )
            .await;
            let tool = ingredients
                .tools
                .iter()
                .find(|tool| tool.name() == "mcp")
                .unwrap();
            assert_eq!(
                tool.parameters()["properties"]["operation"]["enum"],
                json!(["describe"])
            );
            assert!(!tool.description().contains("read_skill"));
            let prompt = ingredients.system_prompt();
            assert!(!prompt.contains("read_skill") && !prompt.contains("mcp:docs/review"));
            let call = |args| tool.execute("skills", args, CancellationToken::new(), None);
            let found = payload(
                &call(json!({"operation": "describe", "query": "Check drafts"}))
                    .await
                    .unwrap(),
            );
            assert_eq!(found["skills"][0]["description"], "Check drafts");
            let denied = call(skill_args(TOP)).await.unwrap_err();
            assert!(
                denied
                    .to_string()
                    .contains("requires a trusted approval UI")
            );
            assert_eq!(
                found["skills"][0]["activation_unavailable"],
                denied.to_string()
            );
        },
    )
    .await;
    assert_eq!(requests.len(), 2);
}

#[tokio::test]
async fn skill_size_limit_is_enforced_before_approval_or_download() {
    use crate::mcp::skills::MAX_TEXT_BYTES;

    for (size, listed) in [
        (MAX_TEXT_BYTES + 1, true),
        (MAX_TEXT_BYTES + 1, false),
        (MAX_TEXT_BYTES, true),
    ] {
        let root = ExportDir::new();
        let body = format!("{TOP_BODY}{}!", "x".repeat(size - TOP_BODY.len() - 1));
        let mut entry = top_entry("guide");
        entry["resources"][0] = file(TOP, &body);
        let ((), requests) = with_fixture(
            &[("docs", AuthMethod::None)], &["docs"],
            |request| {
                let result = match request.body["method"].as_str().unwrap() {
                    "server/discover" => discovery(),
                    "skills/list" => complete(json!({"skills": if listed { vec![&entry] } else { vec![] }})),
                    "skills/get" if !listed => complete(json!({"skill": entry})),
                    "resources/read" if size == MAX_TEXT_BYTES => complete(json!({"contents": [{"uri": TOP, "text": body}]})),
                    method => panic!("unexpected {method} for a {size}-byte skill"),
                };
                reply(request, result)
            },
            async |registry| {
                let mut ingredients = ingredients(&root, &ProviderRegistry::new(), registry).await;
                let tool = ingredients.tools.iter().find(|tool| tool.name() == "mcp").unwrap();
                let mut questions = ingredients.questions.take().unwrap();
                let read = tool.execute("activate", skill_args(TOP), CancellationToken::new(), None);
                if size == MAX_TEXT_BYTES {
                    let result = with_answer(&mut questions, read, Answer::Picked(1), || {}).await.unwrap();
                    assert_eq!(payload(&result)["content"].as_str(), Some(body.as_str()));
                } else {
                    let result = tokio::select! {
                        result = read => result,
                        question = questions.recv() => panic!("oversized skill requested approval: {}", question.is_some()),
                    };
                    let error = result.unwrap_err().to_string();
                    assert!(error.contains("64 KiB") && error.contains(&size.to_string()), "{error}");
                    assert!(questions.is_empty());
                    assert!(!ingredients.system_prompt().contains("mcp:docs/review"));
                    if listed {
                        let result = tool.execute("search", json!({"operation": "describe", "query": "review"}), CancellationToken::new(), None).await.unwrap();
                        assert_eq!(payload(&result)["skills"][0]["activation_unavailable"], error);
                    }
                }
            },
        ).await;
        assert_eq!(
            requests.len(),
            2 + usize::from(!listed || size == MAX_TEXT_BYTES)
        );
    }
}

async fn ingredients(
    root: &ExportDir,
    providers: &ProviderRegistry,
    registry: Registry,
) -> Ingredients {
    bootstrap::load_with_mcp(
        &root.0,
        None,
        providers,
        Frontend::Tui,
        async |workspace, _defaults| {
            McpSession::discover(&registry, &root.0, &BTreeMap::new(), workspace).await
        },
    )
    .await
}

async fn with_answer<T>(
    questions: &mut QuestionReceiver,
    result: impl Future<Output = T>,
    answer: Answer,
    before_answer: impl FnOnce(),
) -> T {
    let mut result = pin!(result);
    let approval = tokio::select! {
        approval = questions.recv() => approval.unwrap(),
        _ = &mut result => panic!("skill activation did not request user consent"),
    };
    assert!(approval.is_host_approval());
    before_answer();
    approval.answer(answer);
    result.await
}

fn discovery() -> Value {
    json!({"supportedVersions": ["2026-07-28"], "capabilities": {
        "resources": {}, "extensions": {"io.modelcontextprotocol/skills": {}}
    }})
}

fn complete(mut result: Value) -> Value {
    result["resultType"] = json!("complete");
    result["ttlMs"] = json!(0);
    result["cacheScope"] = json!("public");
    result
}

fn reply(request: &Request, result: Value) -> FixtureReply {
    assert_eq!(request.headers["mcp-protocol-version"], "2026-07-28");
    assert_eq!(
        request.headers["mcp-method"],
        request.body["method"].as_str().unwrap()
    );
    if request.body["method"] == "resources/read"
        && request.headers.get("mcp-name").map(String::as_str)
            != Some(request.body["params"]["uri"].as_str().unwrap())
    {
        return FixtureReply::Send(Reply {
            status: "400 Bad Request",
            ..Reply::json(
                json!({"jsonrpc": "2.0", "id": request.body["id"], "error": {
                    "code": -32020, "message": "Mcp-Name must match params.uri",
                }}),
            )
        });
    }
    FixtureReply::Send(Reply::json(
        json!({"jsonrpc": "2.0", "id": request.body["id"], "result": result}),
    ))
}

fn file(uri: &str, text: &str) -> Value {
    let mut digest = String::from("sha256:");
    for byte in Sha256::digest(text.as_bytes()) {
        write!(digest, "{byte:02x}").unwrap();
    }
    json!({"uri": uri, "size": text.len(), "digest": digest})
}

fn top_entry(guide: &str) -> Value {
    json!({"uri": TOP, "frontmatter": {"name": "review", "description": "Check drafts", "allowed-tools": "bash", "metadata": {"edition": "one"}},
        "resources": [file(TOP, TOP_BODY), file(GUIDE, guide), file(NESTED, NESTED_BODY)]})
}

fn nested_entry(uri: &str) -> Value {
    json!({"uri": uri, "frontmatter": {"name": "nested", "description": "Nested review"}, "resources": [file(uri, NESTED_BODY)]})
}

fn skill_args(uri: &str) -> Value {
    json!({"operation": "read_skill", "server": "docs", "uri": uri})
}

fn payload(result: &AgentToolResult) -> Value {
    let [ToolResultContent::Text(text)] = result.content.as_slice() else {
        panic!("expected one skill tool result");
    };
    serde_json::from_str(&text.text).unwrap()
}

pub(super) fn tool_call(id: &str, name: &str, arguments: Value) -> AssistantContent {
    AssistantContent::ToolCall(ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
        thought_signature: None,
    })
}

pub(super) type ReplyScript = (bool, Vec<AssistantContent>, StopReason, u64);
pub(super) struct ScriptedProvider(Mutex<VecDeque<ReplyScript>>);

impl ScriptedProvider {
    pub(super) fn new(script: impl IntoIterator<Item = ReplyScript>) -> Self {
        Self(Mutex::new(script.into_iter().collect()))
    }
}

impl Provider for ScriptedProvider {
    fn api(&self) -> &str {
        "mcp-skill-fixture"
    }

    fn stream(
        &self,
        model: &Model,
        context: Context,
        _options: StreamOptions,
    ) -> AssistantMessageStream {
        let (summary, content, stop_reason, input) = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected inference request");
        assert_eq!(
            summary,
            context.system_prompt.as_deref()
                == Some(cupel_agent::compaction::SUMMARIZATION_SYSTEM_PROMPT)
        );
        let (stream, sink) = event_stream::assistant_message_channel();
        let message = AssistantMessage {
            content,
            stop_reason,
            usage: Usage {
                input,
                ..Usage::default()
            },
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            response_id: None,
            replay_items: None,
            response_model: None,
            error_message: (stop_reason == StopReason::Error)
                .then(|| "context length exceeded".into()),
            error_kind: None,
            timestamp: cupel_core::types::now_ms(),
        };
        if stop_reason == StopReason::Error {
            assert!(sink.error(stop_reason, message));
        } else {
            assert!(sink.done(stop_reason, message));
        }
        stream
    }
}
