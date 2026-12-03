#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    use cupel_coding_agent::mcp::{AuthMethod, Registry};

    struct Home(PathBuf);

    impl Home {
        fn new(case: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("cupel-cli-mcp-{}-{case}", std::process::id()));
            fs::DirBuilder::new().create(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn add(home: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_cupel"))
            .env("CUPEL_HOME", home)
            .args(["mcp", "add", "example", "--url", "https://mcp.invalid"])
            .args(args)
            .output()
            .unwrap()
    }

    #[test]
    fn registration_defaults_to_oauth_without_signing_in() {
        let cases: [(&str, &[&str], AuthMethod); 3] = [
            ("default", &[], AuthMethod::OAuth),
            ("anonymous", &["--anonymous"], AuthMethod::None),
            ("broker", &["--broker"], AuthMethod::Broker),
        ];
        for (case, flags, expected_auth) in cases {
            let home = Home::new(case);
            let output = add(&home.0, flags);
            assert!(
                output.status.success(),
                "{case}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let registry = Registry::load(Some(&home.0)).unwrap();
            let rows = registry
                .resolve(&home.0, &std::collections::BTreeMap::new())
                .unwrap();
            let [row] = rows.as_slice() else {
                panic!("expected one registration for {case}");
            };
            assert_eq!(row.server.auth(), expected_auth, "{case}");
            assert!(!row.enabled);
            assert!(!home.0.join("auth.json").exists());
        }
    }

    #[test]
    fn confidential_registration_is_private_additive_and_never_echoes_the_secret() {
        let home = Home::new("confidential");
        let config = home.0.join("config.toml");
        let original = "# preserve this comment\n[unrelated]\noption = 3\n";
        fs::write(&config, original).unwrap();
        let secret = "test-only-'s\\ecret";
        let flags = [
            "--oauth-client-id",
            "my-client",
            "--oauth-client-secret",
            secret,
        ];
        let rejected = add(&home.0, &["--oauth-client-secret", secret]);
        assert!(!rejected.status.success());
        assert_eq!(fs::read_to_string(&config).unwrap(), original);
        let accepted = add(&home.0, &flags);
        assert!(
            accepted.status.success(),
            "{}",
            String::from_utf8_lossy(&accepted.stderr)
        );
        let written = fs::read_to_string(&config).unwrap();
        assert!(written.starts_with(original));
        let registry = Registry::load(Some(&home.0)).unwrap();
        let rows = registry
            .resolve(&home.0, &std::collections::BTreeMap::new())
            .unwrap();
        assert!(!rows[0].enabled);
        assert!(rows[0].server.has_managed_account());
        assert!(written.contains("client_secret"));
        assert!(!format!("{registry:?}").contains(secret));
        assert_eq!(
            fs::metadata(&config).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!home.0.join("auth.json").exists());
        let duplicate = add(&home.0, &flags);
        assert!(!duplicate.status.success());
        assert_eq!(written, fs::read_to_string(&config).unwrap());
        for output in [accepted, rejected, duplicate] {
            assert!(!String::from_utf8_lossy(&output.stdout).contains(secret));
            assert!(!String::from_utf8_lossy(&output.stderr).contains(secret));
        }
    }
}
