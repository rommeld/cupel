use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt as _;

use crate::mcp::tests::ExportDir;
use crate::mcp::{AccountAction, AccountStatus, Plugins, SelectionSource};
use crate::tools::ask_user::AskUserTool;

use super::*;

#[tokio::test]
async fn account_actions_are_gated_and_sign_out_invalidates_two_sessions() {
    let root = ExportDir::new();
    let home = root.path().join("home");
    let original = "[mcp]\ndefault = ['tracker']\n[mcp.servers.tracker]\nurl = 'https://tracker.invalid/mcp'\nauth = 'bearer'\n";
    let config = PluginConfig {
        registry: Registry::parse(original).unwrap(),
        project: root.path().to_owned(),
        home: Some(home.clone()),
        overrides: SessionOverrides::default(),
    };
    let (ask, _questions) = AskUserTool::new();
    let mut session = McpSession::connect(config.clone(), WorkspaceExecution::open())
        .await
        .unwrap();
    session
        .configure_skills(&mut Vec::new(), Some(ask.sender()))
        .await;
    let unsupported = Plugins::new(session);
    assert!(!unsupported.can_manage_accounts());
    for action in [
        AccountAction::SetToken("not-a-real-token".to_owned()),
        AccountAction::SignIn,
        AccountAction::SignOut,
    ] {
        assert!(matches!(
            unsupported
                .manage_account("tracker", action, |_| panic!("unsupported browser login"))
                .await,
            Err(AccountError::Auth(AuthError::Unsupported(_)))
        ));
        assert!(!home.exists(), "unsupported account action touched storage");
    }

    let workspace = WorkspaceExecution::synthetic();
    DirBuilder::new().mode(0o700).create(&home).unwrap();
    let path = home.join("config.toml");
    fs::write(&path, original).unwrap();
    let mut session = McpSession::connect(config.clone(), workspace)
        .await
        .unwrap();
    session
        .configure_skills(&mut Vec::new(), Some(ask.sender()))
        .await;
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
        let account = Account::connect(&home, workspace, "tracker", &registration)
            .await
            .unwrap();
        let connection = Connection::new(
            http::client(None).unwrap(),
            registration.url().clone(),
            Some(account),
        );
        let server = ReadyServer {
            connection,
            catalog: SyncMutex::new(Arc::new(CatalogSnapshot::new(
                "tracker",
                DiscoveredTools::default(),
                &registration.allow_read,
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
