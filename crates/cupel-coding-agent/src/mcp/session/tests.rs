use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt as _;
use std::sync::atomic::AtomicUsize;

use crate::auth::mcp::{HttpIssuer, Store};
use crate::mcp::account;
use crate::mcp::broker::OAuthUpstream;
use crate::mcp::tests::{ExportDir, describe};
use crate::mcp::{AccountAction, AccountStatus, Plugins, SelectionSource};
use crate::tools::ask_user::{AskUserTool, QuestionReceiver};

use super::*;

#[tokio::test]
#[ignore = "requires the pinned Monty runtime binary in CUPEL_TEST_MONTY"]
async fn code_mode_rechecks_read_permission_after_oauth_refresh() {
    for revoke in [false, true] {
        let root = ExportDir::new();
        let home = root.path().join("home");
        DirBuilder::new().mode(0o700).create(&home).unwrap();
        let config_path = home.join("config.toml");
        let binding = format!(
            "[mcp.servers.tracker]\nurl = {:?}\nauth = 'oauth'\n",
            OAuthUpstream::ENDPOINT
        );
        fs::write(&config_path, format!("{binding}allow_read = ['lookup']\n")).unwrap();
        let registry = Registry::load(Some(&home)).unwrap();
        let registration = &registry.servers["tracker"];
        let upstream = OAuthUpstream::new(home.clone(), "lookup", true);
        let (connection, catalog) = upstream.connect(registration).await;
        let ready = ReadyServer {
            connection,
            catalog: SyncMutex::new(Arc::new(CatalogSnapshot::new(
                "tracker",
                catalog,
                registration,
            ))),
            skills: Mutex::default(),
            skill_warning: None,
            dispatch: Mutex::default(),
            registration: registration.clone(),
            retired: AtomicBool::new(false),
        };
        let mut session = McpSession {
            servers: BTreeMap::from([(
                "tracker".into(),
                Arc::new(ServerState::Ready(Box::new(ready))),
            )]),
            ..McpSession::default()
        };
        session.track_registry(move || Registry::load(Some(&home)));
        session
            .set_worker_path(Some(std::env::var_os("CUPEL_TEST_MONTY").unwrap().into()))
            .await;
        let catalog = describe(&session, "lookup").await;
        let tool = &catalog["tools"][0];
        let name = tool["name"].as_str().unwrap();
        let run = session.execute(
            "read",
            json!({
                "operation":"run", "server":"tracker", "revision":tool["revision"],
                "code":format!("{{'$block': {name}({{}})['blocks'][0]['handle']}}"),
            }),
            CancellationToken::new(),
            None,
        );
        let change = upstream.during_refresh(|| {
            if revoke {
                fs::write(config_path, binding).unwrap();
            }
        });
        let (result, ()) =
            time::timeout(Duration::from_secs(5), async { tokio::join!(run, change) })
                .await
                .expect("refresh must complete");
        assert_eq!(upstream.calls(), usize::from(!revoke));
        if revoke {
            let error = result.unwrap_err().to_string();
            assert!(
                error.contains("not sent") && !error.contains("private fixture result"),
                "{error}"
            );
        } else {
            assert!(
                matches!(result.unwrap().content.as_slice(), [ToolResultContent::Text(t)] if t.text == "private fixture result")
            );
        }
    }
}

#[tokio::test]
async fn environment_token_is_bound_to_its_registration_and_not_saved() {
    const TOKEN: &str = "CUPEL_TEST_MCP_ENV_BEARER";
    const VALUE: &str = "synthetic-test-bearer";
    if std::env::var(TOKEN).as_deref() != Ok(VALUE) {
        // Isolate the launch environment from parallel tests.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "mcp::session::tests::environment_token_is_bound_to_its_registration_and_not_saved",
            ])
            .env(TOKEN, VALUE)
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }
    let home = ExportDir::new();
    let path = home.path().join("config.toml");
    let config = format!(
        "[mcp.servers.tracker]\nurl = 'https://tracker.invalid/mcp'\nauth = 'bearer'\nbearer_token_env_var = '{TOKEN}'\n"
    );
    fs::write(&path, &config).unwrap();
    let registry = Registry::load(Some(home.path())).unwrap();
    let server = &registry.servers["tracker"];
    let account = Account::connect(home.path(), "tracker", server)
        .await
        .unwrap();
    let request = || reqwest::Request::new(reqwest::Method::POST, server.url().unwrap().clone());
    let result = account
        .send(
            request(),
            || true,
            async |request| {
                let header = &request.headers()[reqwest::header::AUTHORIZATION];
                assert!(header.is_sensitive());
                assert_eq!(header, "Bearer synthetic-test-bearer");
                Err(AuthError::ResponseLost)
            },
        )
        .await;
    assert!(matches!(result, Err(AuthError::ResponseLost)));
    fs::write(path, config.replace(TOKEN, "OTHER_TOKEN")).unwrap();
    let result = account
        .send(
            request(),
            || true,
            async |_| panic!("sent after the credential source changed"),
        )
        .await;
    assert!(matches!(result, Err(AuthError::Changed)));
    assert!(!home.path().join("auth.json").exists());
}

#[tokio::test]
async fn account_actions_are_gated_and_sign_out_invalidates_two_sessions() {
    let root = ExportDir::new();
    let home = root.path().join("home");
    let original = "[mcp]\ndefault = ['tracker']\n[mcp.servers.tracker]\nurl = 'https://tracker.invalid/mcp'\nauth = 'bearer'\n";
    let config = PluginConfig {
        registry: Registry::parse(original).unwrap(),
        project: root.path().to_owned(),
        project_settings: None,
        home: Some(home.clone()),
        overrides: SessionOverrides::default(),
    };
    let (ask, _questions) = AskUserTool::new();
    let workspace = WorkspaceExecution::open();
    DirBuilder::new().mode(0o700).create(&home).unwrap();
    let path = home.join("config.toml");
    fs::write(&path, original).unwrap();
    let mut session = McpSession::connect(config.clone(), workspace)
        .await
        .unwrap();
    assert_eq!(
        session.statuses().next(),
        Some(("tracker", ServerStatus::AuthenticationRequired))
    );
    assert!(
        !session.trusted_accounts(),
        "plain mode must not manage accounts"
    );
    session
        .configure_skills(&mut Vec::new(), Some(ask.sender()))
        .await;
    assert!(session.mutation_channel().is_none());
    let login = Plugins::new(session);
    assert!(login.can_manage_accounts());
    assert!(matches!(
        login
            .manage_account(
                "tracker",
                AccountAction::SetToken("synthetic-secret".into()),
                |_| panic!("static token opened browser")
            )
            .await,
        Ok("MCP token saved")
    ));

    let mut sessions = Vec::new();
    for _ in 0..2 {
        let registration = config.registry.servers["tracker"].clone();
        let account = Account::connect(&home, "tracker", &registration)
            .await
            .unwrap();
        let connection = Connection::new(
            http::client(None).unwrap(),
            registration.url().unwrap().clone(),
            Some(account),
        );
        let server = ReadyServer {
            connection,
            catalog: SyncMutex::new(Arc::new(CatalogSnapshot::new(
                "tracker",
                DiscoveredTools::default(),
                &registration,
            ))),
            skills: Mutex::default(),
            skill_warning: None,
            dispatch: Mutex::default(),
            registration,
            retired: AtomicBool::new(false),
        };
        let mut session = McpSession {
            config: Some(config.clone()),
            servers: BTreeMap::from([(
                "tracker".to_owned(),
                Arc::new(ServerState::Ready(Box::new(server))),
            )]),
            workspace,
            ..McpSession::default()
        };
        session
            .configure_skills(&mut Vec::new(), Some(ask.sender()))
            .await;
        sessions.push(Plugins::new(session));
    }
    for plugins in &sessions {
        let row = plugins.rows().next().unwrap();
        assert!(matches!(row.connection, ServerStatus::Ready { .. }));
        assert_eq!(row.account, AccountStatus::SignedIn);
    }
    let notice = sessions[0]
        .manage_account("tracker", AccountAction::SignOut, |_| {
            panic!("logout opened browser")
        })
        .await
        .unwrap();
    assert!(!notice.contains("synthetic-secret"));
    for plugins in &sessions {
        let row = plugins.rows().next().unwrap();
        assert_eq!(row.account, AccountStatus::SignInRequired);
        assert_eq!(row.connection, ServerStatus::AuthenticationRequired);
        assert_eq!((row.enabled, row.source), (true, SelectionSource::Global));
    }
    assert_eq!(fs::read_to_string(path).unwrap(), original);
}

#[tokio::test]
async fn revoking_a_grouped_write_approval_prompts_in_an_open_session() {
    let root = ExportDir::new();
    let home = root.path().join("home");
    let project = root.path().join("project");
    let other_project = root.path().join("other-project");
    DirBuilder::new().mode(0o700).create(&home).unwrap();
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&other_project).unwrap();
    let config = "[mcp.servers.tracker]\nurl = 'https://tracker.invalid/mcp'\nauth = 'bearer'\nall_tools = true\n";
    fs::write(home.join("config.toml"), config).unwrap();
    let registry = Registry::load(Some(&home)).unwrap();
    let registration = &registry.servers["tracker"];
    account::edit(
        &home,
        "tracker",
        registration,
        AccountAction::SetToken("first-token".into()),
    )
    .await
    .unwrap();

    let revised = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let issuer = HttpIssuer::with_send({
        let revised = Arc::clone(&revised);
        let calls = Arc::clone(&calls);
        move |request| {
            let body: Value =
                serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
            let result = match body["method"].as_str().unwrap() {
                "server/discover" => {
                    json!({"supportedVersions": [http::MODERN_VERSION], "capabilities": {"tools": {}}})
                }
                "tools/list" => {
                    let description = if revised.load(Ordering::Relaxed) {
                        "Rename an issue (revised)"
                    } else {
                        "Rename an issue"
                    };
                    json!({"tools": [
                        {"name": "issue.rename", "description": description, "inputSchema": {"type": "object"}},
                        {"name": "issue.archive", "inputSchema": {"type": "object"}},
                    ]})
                }
                "tools/call" => {
                    calls.fetch_add(1, Ordering::Relaxed);
                    json!({"content": [{"type": "text", "text": "updated"}]})
                }
                method => panic!("unexpected MCP method: {method}"),
            };
            let reply = json!({"jsonrpc": "2.0", "id": body["id"], "result": result});
            std::future::ready(Ok(hyper::Response::builder()
                .header("content-type", "application/json")
                .body(reply.to_string())
                .unwrap()
                .into()))
        }
    });
    let start = async |project: &Path| {
        let account = Account::connect_with_store(&home, "tracker", registration, || {
            Store::open_with_http(&home, issuer.clone())
        })
        .await
        .unwrap();
        let (connection, catalog) = Connection::discover_with_access(
            http::client(None).unwrap(),
            registration.url().unwrap().clone(),
            Some(account),
            HttpAccess::AllTools,
            false,
        )
        .await
        .unwrap();
        let ready = ReadyServer {
            connection,
            catalog: SyncMutex::new(Arc::new(CatalogSnapshot::new(
                "tracker",
                catalog,
                registration,
            ))),
            skills: Mutex::default(),
            skill_warning: None,
            dispatch: Mutex::default(),
            registration: registration.clone(),
            retired: AtomicBool::new(false),
        };
        let mut session = McpSession {
            config: Some(PluginConfig {
                registry: registry.clone(),
                project: project.canonicalize().unwrap(),
                project_settings: None,
                home: Some(home.clone()),
                overrides: SessionOverrides::default(),
            }),
            servers: BTreeMap::from([(
                "tracker".into(),
                Arc::new(ServerState::Ready(Box::new(ready))),
            )]),
            workspace: WorkspaceExecution::open(),
            ..McpSession::default()
        };
        let (ask, questions) = AskUserTool::new();
        session
            .configure_skills(&mut Vec::new(), Some(ask.sender()))
            .await;
        (Plugins::new(session), questions)
    };
    let call = async |plugins: &Plugins, name: &str| {
        plugins
            .tool()
            .unwrap()
            .execute(
                "write",
                json!({
                    "operation": "call", "server": "tracker", "name": name, "arguments": {},
                }),
                CancellationToken::new(),
                None,
            )
            .await
    };
    let review = async |plugins: &Plugins, questions: &mut QuestionReceiver, name: &str, choice| {
        let respond = async {
            let question = questions.recv().await.unwrap();
            assert_eq!(
                question.question().options[2].label,
                "Always allow this tool in this project"
            );
            question.answer(Answer::Picked(choice));
        };
        time::timeout(Duration::from_secs(5), async {
            tokio::join!(call(plugins, name), respond).0
        })
        .await
        .expect("write must prompt for approval")
    };

    let rename = "issue.rename";
    let archive = "issue.archive";
    let (first, mut questions) = start(&project).await;
    review(&first, &mut questions, rename, 2).await.unwrap();
    first
        .manage_account(
            "tracker",
            AccountAction::SetToken("second-token".into()),
            |_| panic!("setting a token opened the browser"),
        )
        .await
        .unwrap();

    let (live, mut questions) = start(&project).await;
    review(&live, &mut questions, rename, 2).await.unwrap();
    review(&live, &mut questions, archive, 2).await.unwrap();
    revised.store(true, Ordering::Relaxed);
    let error = call(&live, rename).await.unwrap_err();
    assert!(error.to_string().contains("catalog changed"), "{error}");
    review(&live, &mut questions, rename, 2).await.unwrap();

    let (elsewhere, mut other_questions) = start(&other_project).await;
    review(&elsewhere, &mut other_questions, rename, 2)
        .await
        .unwrap();
    let grants = live.write_grants().unwrap();
    let targets: Vec<_> = grants.iter().map(|grant| grant.target().2).collect();
    assert_eq!(targets, [archive, rename]);
    live.revoke_write_grant(&grants[1]).unwrap();
    let remaining = live.write_grants().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].target().2, archive);
    let before = calls.load(Ordering::Relaxed);
    assert!(review(&live, &mut questions, rename, 0).await.is_err());
    assert_eq!(
        calls.load(Ordering::Relaxed),
        before,
        "a revoked write was sent upstream"
    );
    for (plugins, name) in [(&live, archive), (&elsewhere, rename)] {
        time::timeout(Duration::from_secs(5), call(plugins, name))
            .await
            .expect("an unrelated remembered approval was revoked")
            .unwrap();
    }
}
