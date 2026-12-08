use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt as _;

use crate::mcp::tests::ExportDir;
use crate::mcp::{AccountAction, AccountStatus, Plugins, SelectionSource};
use crate::tools::ask_user::AskUserTool;

use super::*;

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
