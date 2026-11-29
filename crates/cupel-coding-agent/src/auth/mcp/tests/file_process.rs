use std::io::Write as _;
use std::process::Stdio;

use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdout, Command};

use super::*;

const HOME_ENV: &str = "CUPEL_TEST_FILE_CREDENTIAL_HOME";
const ROLE_ENV: &str = "CUPEL_TEST_FILE_CREDENTIAL_ROLE";
const WORKER: &str = "auth::mcp::tests::file_process::credential_worker";

fn binding() -> Binding {
    Binding::new(
        "tracker",
        RESOURCE,
        "a",
        Method::OAuth {
            issuer: ISSUER.to_owned(),
            client_id: "fixture-client".to_owned(),
        },
    )
    .unwrap()
}

fn grant(access: &str, expires_ms: u64) -> OAuthGrant {
    OAuthGrant {
        access: access.to_owned(),
        refresh: Some("synthetic-refresh".to_owned()),
        expires_ms: Some(expires_ms),
        scopes: BTreeSet::new(),
        client_secret: None,
    }
}

fn launch(home: &Path, role: &str) -> (Child, BufReader<ChildStdout>) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", WORKER, "--nocapture"])
        .env(HOME_ENV, home)
        .env(ROLE_ENV, role)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    (child, output)
}

async fn expect_marker(output: &mut BufReader<ChildStdout>, marker: &str) {
    let mut lines = output.lines();
    while let Some(line) = lines.next_line().await.unwrap() {
        if line.contains(marker) {
            return;
        }
    }
    panic!("credential subprocess exited before {marker}");
}

fn signal(marker: &str) {
    let mut output = std::io::stdout().lock();
    writeln!(output, "{marker}").unwrap();
    output.flush().unwrap();
}

#[tokio::test]
async fn credential_worker() {
    let Some(home) = std::env::var_os(HOME_ENV) else {
        return;
    };
    let home = std::path::PathBuf::from(home);
    let role = std::env::var(ROLE_ENV).unwrap();
    let store = Store::synthetic(&home).unwrap();
    let binding = binding();
    let checked = Cell::new(false);
    let header = dispatch_and_observe(
        &store,
        &binding,
        request(RESOURCE),
        || {
            if role == "contender" && !checked.replace(true) {
                let lock = store.refresh_lock_file(&binding).unwrap();
                assert!(
                    matches!(lock.try_lock(), Err(TryLockError::WouldBlock)),
                    "another process must still own the refresh lock"
                );
                signal("contender saw locked expired binding");
            }
            2
        },
        async |_| {
            assert_eq!(
                role, "first",
                "a second or restarted process tried to refresh"
            );
            signal("first started refresh");
            let mut release = String::new();
            std::io::stdin().read_line(&mut release).unwrap();
            assert_eq!(release.trim(), "release");
            Ok(grant("fresh", 600))
        },
        authorization,
    )
    .await
    .unwrap();
    assert_eq!(header, "Bearer fresh");
    signal("credential dispatched");
}

#[tokio::test]
async fn versioned_file_serializes_refresh_across_processes_and_reuses_it_after_restart() {
    let home = TestHome::new();
    let store = Store::synthetic(home.path()).unwrap();
    store
        .install(binding(), Grant::OAuth(grant("expired", 1)))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        let (mut first, mut first_output) = launch(home.path(), "first");
        expect_marker(&mut first_output, "first started refresh").await;
        let (mut second, mut second_output) = launch(home.path(), "contender");
        expect_marker(&mut second_output, "contender saw locked expired binding").await;
        first
            .stdin
            .take()
            .unwrap()
            .write_all(b"release\n")
            .await
            .unwrap();
        expect_marker(&mut first_output, "credential dispatched").await;
        expect_marker(&mut second_output, "credential dispatched").await;
        assert!(first.wait().await.unwrap().success());
        assert!(second.wait().await.unwrap().success());
        let (mut restarted, mut restart_output) = launch(home.path(), "restart");
        expect_marker(&mut restart_output, "credential dispatched").await;
        assert!(restarted.wait().await.unwrap().success());
    })
    .await
    .unwrap();
}
