use std::cell::{Cell, RefCell};
use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt as _;
use std::sync::Arc;

use tokio::sync::Barrier;

use crate::mcp::{PluginConfig, Plugins, SessionOverrides};
use crate::tools::ask_user::{Answer, AskUserTool, QuestionReceiver};

use super::*;

async fn start(
    home: &Path,
    project: &Path,
    registry: Registry,
    tui: bool,
) -> (Plugins, QuestionReceiver) {
    let mut session = McpSession::connect(
        PluginConfig {
            registry: registry.clone(),
            project: project.canonicalize().unwrap(),
            project_settings: None,
            home: Some(home.to_owned()),
            overrides: SessionOverrides::default(),
        },
        WorkspaceExecution::open(),
    )
    .await
    .unwrap();
    session.track_registry(move || Ok(registry.clone()));
    let (ask, questions) = AskUserTool::new();
    session
        .configure_skills(&mut Vec::new(), tui.then(|| ask.sender()))
        .await;
    (Plugins::new(session), questions)
}

fn rename(title: &str) -> Value {
    json!({"operation":"call", "server":"tracker", "name":"issue.rename", "arguments":{"title":title}})
}

async fn review(
    plugins: &Plugins,
    questions: &mut QuestionReceiver,
    call: Value,
    answer: usize,
) -> Result<cupel_agent::types::AgentToolResult, cupel_agent::types::ToolError> {
    let tool = plugins.tool().unwrap();
    let submit = tool.execute("write", call, CancellationToken::new(), None);
    let respond = async {
        let pending = questions.recv().await.unwrap();
        assert_eq!(pending.question().recommended(), 0);
        assert_eq!(
            pending.question().options[2].label,
            "Always allow this tool in this project"
        );
        assert!(pending.question().question.contains("Project: "));
        assert!(
            pending
                .question()
                .question
                .contains("with different arguments")
        );
        pending.answer(Answer::Picked(answer));
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(submit, respond).0
    })
    .await
    .expect("an ungranted write must wait for review")
}

#[tokio::test]
async fn guided_permissions_filter_discovery_and_guard_dispatch_even_with_prior_grants() {
    use crate::mcp::ToolPolicy;
    let root = ExportDir::new();
    let project = root.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let home = root.path().join("home");
    DirBuilder::new().mode(0o700).create(&home).unwrap();
    let ((), requests) = with_fixture(
        &[("tracker", AuthMethod::None)], &["tracker"],
        |request| {
            let result = match request.body["method"].as_str().unwrap() {
                "server/discover" => json!({"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}),
                "tools/list" => json!({"tools": [
                    {"name":"lookup", "annotations":{"readOnlyHint":true}, "inputSchema":{"type":"object"}},
                    {"name":"issue.rename", "inputSchema":{"type":"object"}},
                    {"name":"delete", "annotations":{"readOnlyHint":true,"destructiveHint":true}, "inputSchema":{"type":"object"}},
                ]}),
                "tools/call" => json!({"content":[]}),
                method => panic!("unexpected method {method}"),
            };
            FixtureReply::Send(Reply::json(json!({"jsonrpc":"2.0", "id":request.body["id"], "result":result})))
        },
        async |mut registry| {
            let registration=registry.servers.get_mut("tracker").unwrap();
            registration.all_tools=true;
            registration.allow_read.insert("lookup".into());
            let (legacy, mut questions) = start(&home, &project, registry.clone(), true).await;
            review(&legacy, &mut questions, rename("legacy"), 2).await.unwrap();
            let read=json!({"operation":"call", "server":"tracker", "name":"lookup", "arguments":{}});
            for policy in [ToolPolicy::ReadOnly, ToolPolicy::Custom(["issue.rename".to_owned()].into()), ToolPolicy::ReadWrite] {
                registry.servers.get_mut("tracker").unwrap().permissions=Some(policy.clone());
                let (plugins, mut questions) = start(&home, &project, registry.clone(), true).await;
                assert_eq!(plugins.discovered_tools("tracker").unwrap().len(),3);
                let tool=plugins.tool().unwrap();
                let description=describe(tool.as_ref(), "").await;
                let names:Vec<_>=description["tools"].as_array().unwrap().iter().map(|t|t["name"].as_str().unwrap()).collect();
                let call=async |args| tool.execute("test",args,CancellationToken::new(),None).await;
                if policy==ToolPolicy::ReadOnly {
                    assert_eq!(names,["lookup"]);
                    assert!(call(rename("blocked")).await.is_err());
                    assert!(call(json!({"operation":"mutate","server":"tracker","name":"issue.rename","arguments":{}})).await.is_err());
                    assert!(questions.try_recv().is_err());
                    continue;
                }
                if matches!(policy,ToolPolicy::Custom(_)) {
                    assert_eq!(names,["issue.rename"]);
                    assert!(call(read.clone()).await.is_err());
                }
                for answer in [0,1] {
                    let respond=async {
                        let pending=questions.recv().await.unwrap();
                        assert_eq!(pending.question().options.len(),2);
                        pending.answer(Answer::Picked(answer));
                    };
                    let result=tokio::time::timeout(Duration::from_secs(3),async {tokio::join!(call(rename("reviewed")),respond).0}).await.unwrap();
                    assert_eq!(result.is_ok(),answer==1);
                }
            }
        }
    ).await;
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.body["method"] == "tools/call")
            .count(),
        3
    );
}

#[tokio::test]
async fn remembered_writes_match_scope_after_restart_and_stop_before_dispatch_on_revocation() {
    let root = ExportDir::new();
    let home = root.path().join("home");
    DirBuilder::new().mode(0o700).create(&home).unwrap();
    let project = root.path().join("project");
    let other_project = root.path().join("other-project");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&other_project).unwrap();
    let definition = Cell::new("Rename an issue");
    let pause = RefCell::<Option<Arc<Barrier>>>::new(None);
    let ((), requests) = with_fixture(
        &[("tracker", AuthMethod::None), ("other", AuthMethod::None)],
        &["tracker"],
        |request| {
            let result = match request.body["method"].as_str().unwrap() {
                "server/discover" => json!({"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}),
                "tools/list" => json!({"tools": [
                    {"name":"issue.rename", "title":definition.get(), "inputSchema":{"type":"object"}},
                    {"name":"issue.archive", "inputSchema":{"type":"object"}},
                ]}),
                "tools/call" => json!({"content":[]}),
                method => panic!("unexpected method {method}"),
            };
            let reply = Reply::json(json!({"jsonrpc":"2.0", "id":request.body["id"], "result":result}));
            if request.body["method"] == "tools/list" && let Some(barrier) = pause.take() {
                return FixtureReply::Paused(reply, barrier);
            }
            FixtureReply::Send(reply)
        },
        async |mut registry| {
            registry.servers.get_mut("tracker").unwrap().all_tools = true;
            let (initial, mut questions) = start(&home, &project, registry.clone(), true).await;
            assert!(review(&initial, &mut questions, rename("cancelled"), 0).await.is_err());
            assert!(initial.write_grants().unwrap().is_empty());

            let locked = home.join("mcp-write-grants.lock");
            fs::create_dir_all(&locked).unwrap();
            let error = review(&initial, &mut questions, rename("unsaved"), 2).await.unwrap_err();
            assert!(error.to_string().contains("could not save MCP write approval"));
            fs::remove_dir(&locked).unwrap();
            assert!(initial.write_grants().unwrap().is_empty());

            review(&initial, &mut questions, rename("initial"), 2).await.unwrap();
            drop(initial);
            let (reopened, mut questions) = start(&home, &project, registry.clone(), true).await;
            let saved = reopened.write_grants().unwrap();
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[0].target().2, "issue.rename");
            let tool = reopened.tool().unwrap();
            tokio::time::timeout(Duration::from_secs(5), tool.execute("remembered", rename("after restart"), CancellationToken::new(), None)).await.unwrap().unwrap();
            assert!(questions.try_recv().is_err());

            let mut other_tool = rename("different tool");
            other_tool["name"] = json!("issue.archive");
            assert!(review(&reopened, &mut questions, other_tool, 0).await.is_err());

            let (elsewhere, mut other_questions) = start(&home, &other_project, registry.clone(), true).await;
            assert!(elsewhere.write_grants().unwrap().is_empty());
            assert!(review(&elsewhere, &mut other_questions, rename("different project"), 0).await.is_err());

            let mut rebound = registry.clone();
            rebound.servers.get_mut("tracker").unwrap().binding_revision = Some("new-registration".into());
            let (rebound, mut other_questions) = start(&home, &project, rebound, true).await;
            assert!(review(&rebound, &mut other_questions, rename("different registration"), 0).await.is_err());

            let mut moved = registry.clone();
            moved.servers.get_mut("tracker").unwrap().transport = registry.servers["other"].transport.clone();
            let (moved, mut other_questions) = start(&home, &project, moved, true).await;
            assert!(review(&moved, &mut other_questions, rename("different endpoint"), 0).await.is_err());

            let (headless, _) = start(&home, &project, registry.clone(), false).await;
            assert!(headless.tool().unwrap().execute("plain", rename("headless"), CancellationToken::new(), None).await.is_err());

            definition.set("Updated definition");
            let error = tool.execute("changed", rename("changed mid-session"), CancellationToken::new(), None).await.unwrap_err();
            assert!(error.to_string().contains("catalog changed"));
            assert!(review(&reopened, &mut questions, rename("new definition"), 0).await.is_err());

            definition.set("Rename an issue");
            let (live, mut live_questions) = start(&home, &project, registry, true).await;
            let live_tool = live.tool().unwrap();
            let barrier = Arc::new(Barrier::new(2));
            pause.replace(Some(Arc::clone(&barrier)));
            let call = live_tool.execute("revoked", rename("revoked while verifying"), CancellationToken::new(), None);
            let revoke = async {
                barrier.wait().await;
                reopened.revoke_write_grant(&saved[0]).unwrap();
                barrier.wait().await;
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(call, revoke) }).await.unwrap();
            assert!(result.unwrap_err().to_string().contains("approval changed"));
            assert!(live.write_grants().unwrap().is_empty());
            assert!(review(&live, &mut live_questions, rename("after revocation"), 0).await.is_err());
        },
    ).await;
    let writes: Vec<_> = requests
        .iter()
        .filter(|r| r.body["method"] == "tools/call")
        .map(|r| {
            (
                &r.path,
                &r.body["params"]["name"],
                &r.body["params"]["arguments"],
            )
        })
        .collect();
    assert_eq!(
        writes,
        [
            (
                &"/tracker".to_owned(),
                &json!("issue.rename"),
                &json!({"title":"initial"})
            ),
            (
                &"/tracker".to_owned(),
                &json!("issue.rename"),
                &json!({"title":"after restart"})
            ),
        ]
    );
}
