#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::error::Error;
    use std::fmt::Write as _;
    use std::fs;
    use std::path::{MAIN_SEPARATOR, Path, PathBuf};

    use cupel_coding_agent::mcp::{
        AuthMethod, ConfigError, LoadError, Registry, SelectionSource, SessionOverride,
    };

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("cupel-mcp-{}", getrandom::u64().unwrap()));
            fs::DirBuilder::new().create(&path).unwrap();
            Self(path)
        }

        fn directory(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(&path).unwrap();
            path.canonicalize().unwrap()
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn effective<'registry>(
        registry: &'registry Registry,
        project: &Path,
        session: &BTreeMap<String, SessionOverride>,
    ) -> Vec<(&'registry str, SelectionSource)> {
        registry
            .resolve(project, session)
            .unwrap()
            .into_iter()
            .filter(|selection| selection.enabled)
            .map(|selection| (selection.id, selection.source))
            .collect()
    }

    #[test]
    fn defaults_are_exact_and_session_choices_do_not_persist() {
        let root = TempRoot::new();
        let home = root.directory("home");
        let payments = root.directory("payments");
        let child = root.directory("payments/child");
        let other = root.directory("other");
        let mut config = format!(
            r#"
[unrelated]
setting = true

[mcp]
default = ["notion", "cf-docs"]
[mcp.servers.notion]
url = "https://mcp.notion.com/mcp"
auth = "oauth"
[mcp.servers.cf-docs]
url = "https://docs.mcp.cloudflare.com/mcp"
auth = "none"
[mcp.servers.github]
url = "https://api.githubcopilot.com/mcp/"
auth = "bearer"
[mcp.servers.database]
url = "https://db.example/mcp?project_ref=payments&read_only=true"
auth = "authorization-apikey"
[mcp.projects.{payments:?}]
enable = ["github"]
disable = ["notion"]
"#,
        );
        for index in 0..96 {
            writeln!(
            config,
            "[mcp.servers.other-{index}]\nurl = \"https://fixture-{index}.invalid/mcp\"\nauth = \"x-api-key\""
        )
        .unwrap();
        }
        let path = home.join("config.toml");
        fs::write(&path, &config).unwrap();
        let registry = Registry::load(Some(&home)).unwrap();

        let inherit = BTreeMap::new();
        let rows = registry.resolve(&payments, &inherit).unwrap();
        assert_eq!(rows.len(), 100);
        let notion = rows.iter().find(|row| row.id == "notion").unwrap();
        assert_eq!(
            (notion.enabled, notion.source),
            (false, SelectionSource::Project)
        );
        let database = rows.iter().find(|row| row.id == "database").unwrap();
        assert_eq!(
            (database.enabled, database.source),
            (false, SelectionSource::DefaultOff)
        );
        assert_eq!(database.server.auth(), AuthMethod::AuthorizationApiKey);
        assert_eq!(
            database.server.url().unwrap().query(),
            Some("project_ref=payments&read_only=true")
        );

        let project_defaults = [
            ("cf-docs", SelectionSource::Global),
            ("github", SelectionSource::Project),
        ];
        let global_defaults = [
            ("cf-docs", SelectionSource::Global),
            ("notion", SelectionSource::Global),
        ];
        assert_eq!(effective(&registry, &payments, &inherit), project_defaults);

        let mut session = BTreeMap::from([("github".to_owned(), SessionOverride::Off)]);
        assert_eq!(
            effective(&registry, &payments, &session),
            [global_defaults[0]]
        );
        session.insert("notion".to_owned(), SessionOverride::On);
        assert_eq!(
            effective(&registry, &payments, &session),
            [global_defaults[0], ("notion", SelectionSource::Session)]
        );

        let reopened = Registry::load(Some(&home)).unwrap();
        assert_eq!(effective(&reopened, &payments, &inherit), project_defaults);
        assert_eq!(effective(&reopened, &other, &inherit), global_defaults);
        assert_eq!(effective(&reopened, &child, &inherit), global_defaults);
        assert_eq!(fs::read_to_string(&path).unwrap(), config);
    }

    #[test]
    fn missing_home_config_does_not_fall_back_to_project() {
        let root = TempRoot::new();
        let project = root.directory("project");
        let project_config = root.directory("project/.cupel");
        fs::write(
        project_config.join("config.toml"),
        "[mcp]\ndefault = ['injected']\n[mcp.servers.injected]\nurl = 'https://repo.invalid/mcp'\nauth = 'none'\n",
    )
    .unwrap();

        let home = root.0.join("missing-home");
        let registry = Registry::load(Some(&home)).unwrap();
        assert!(
            registry
                .resolve(&project, &BTreeMap::new())
                .unwrap()
                .is_empty()
        );
        assert!(!home.exists());
    }

    #[test]
    fn invalid_defaults_reject_the_snapshot_instead_of_inheriting() {
        let root = TempRoot::new();
        let home = root.directory("home");
        let project = root.directory("project");
        let path = home.join("config.toml");
        let server = "[mcp.servers.a]\nurl = 'https://a.invalid/mcp'\nauth = 'none'\n";
        let marker = "FIXTURE_MARKER";
        let unknown = format!("https://example.invalid/mcp?token={marker}");
        let disable_unknown = format!("disable = [{unknown:?}]");
        let conflict_unknown = format!("enable = [{unknown:?}]\n{disable_unknown}");
        for (global, project_override, expected_scope) in [
            ("a", "enable = ['a']\ndisable = ['a']", None),
            (unknown.as_str(), "enable = ['a']", Some("global defaults")),
            ("a", disable_unknown.as_str(), Some("project defaults")),
            ("a", conflict_unknown.as_str(), Some("project defaults")),
        ] {
            let config = format!(
                "[mcp]\ndefault = ['{global}']\n{server}[mcp.projects.{project:?}]\n{project_override}\n"
            );
            fs::write(&path, &config).unwrap();
            let error = Registry::load(Some(&home)).unwrap_err();
            match (&error, expected_scope) {
                (
                    LoadError::Invalid {
                        source: ConfigError::ConflictingProjectDefaults { .. },
                        ..
                    },
                    None,
                ) => {}
                (
                    LoadError::Invalid {
                        source: ConfigError::UnknownServer { .. },
                        ..
                    },
                    Some(scope),
                ) => {
                    assert_redacted_reference(&error, scope, &unknown, marker);
                }
                _ => panic!("unexpected error for {expected_scope:?}: {error}"),
            }
            assert_eq!(fs::read_to_string(&path).unwrap(), config);
        }

        fs::write(&path, server).unwrap();
        let registry = Registry::load(Some(&home)).unwrap();
        let session = BTreeMap::from([(unknown.clone(), SessionOverride::Off)]);
        let error = registry.resolve(&project, &session).unwrap_err();
        assert!(matches!(error, ConfigError::UnknownServer { .. }));
        assert_redacted_reference(&error, "session overrides", &unknown, marker);
    }

    fn assert_redacted_reference(error: &impl Error, scope: &str, url: &str, marker: &str) {
        for (format, diagnostic) in [
            ("Display", error.to_string()),
            ("Debug", format!("{error:?}")),
        ] {
            assert!(
                diagnostic.contains(scope),
                "{format} diagnostic omitted scope {scope}"
            );
            assert!(
                !diagnostic.contains(url) && !diagnostic.contains(marker),
                "{format} diagnostic leaked the unknown registration in {scope}"
            );
        }
    }

    #[test]
    fn noncanonical_project_keys_do_not_fall_back_to_global_defaults() {
        let root = TempRoot::new();
        let home = root.directory("home");
        let project = root.directory("payments");
        let child = root.directory("payments/child");
        let absent = project.join("not-checked-out");
        let path = home.join("config.toml");
        let config_for = |key: &str| {
            format!(
                r#"
[mcp]
default = ["db"]
[mcp.servers.db]
url = "https://db.invalid/mcp"
auth = "none"
[mcp.projects.{key:?}]
disable = ["db"]
[mcp.projects.{child:?}]
enable = ["db"]
[mcp.projects.{absent:?}]
disable = ["db"]
"#,
            )
        };

        let key = project.to_str().unwrap();
        fs::write(&path, config_for(key)).unwrap();
        let registry = Registry::load(Some(&home)).unwrap();
        let inherit = BTreeMap::new();
        let selections = registry.resolve(&project, &inherit).unwrap();
        assert_eq!(selections.len(), 1);
        let db = &selections[0];
        assert_eq!(
            (db.id, db.enabled, db.source),
            ("db", false, SelectionSource::Project)
        );
        assert_eq!(
            effective(&registry, &child, &inherit),
            [("db", SelectionSource::Project)]
        );

        let sep = MAIN_SEPARATOR;
        for malformed in [
            format!("{key}{sep}"),
            format!("{key}{sep}."),
            format!("{key}{sep}{sep}child"),
            format!("{key}{sep}..{sep}payments"),
        ] {
            let config = config_for(&malformed);
            fs::write(&path, &config).unwrap();
            let Err(error) = Registry::load(Some(&home)) else {
                panic!("accepted project key {malformed:?}");
            };
            assert!(
                error
                    .to_string()
                    .contains("exact canonical session directory"),
                "{error}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), config);
        }
    }

    #[test]
    fn invalid_endpoints_and_unsupported_fields_are_rejected_without_echoing_values() {
        let root = TempRoot::new();
        let home = root.directory("home");
        let path = home.join("config.toml");
        let prefix = "[mcp.servers.a]\nauth = 'none'\n";
        let invalid_config = [
            "url = 'http://a.invalid/mcp'\n",
            "url = 'https:///a.invalid/mcp'\n",
            "url = 'https://user:fake-secret@a.invalid/mcp'\n",
            "url = 'https://@a.invalid/mcp'\n",
            "url = 'https://a.invalid/mcp#fake-secret'\n",
            "url = 'https://a.invalid/mcp?token=fake-secret'\n",
            "url = 'https://a.invalid/mcp?read_only=fake-secret'\n",
            "url = 'https://a.invalid/mcp?project_ref='\n",
            "url = 'https://a.invalid/mcp?read_only=true&read_only=false'\n",
            "url = 'https://a.invalid/${fake-secret}'\n",
        ];
        let unsupported_config = [
            "url = 'https://a.invalid/mcp'\nheaders = { authorization = 'fake-secret' }\n",
            "url = 'https://a.invalid/mcp'\ncommand = 'fake-secret'\n",
            "command = 'fake-secret'\nargs = ['mcp']\nenv = { KEY = 'fake-secret' }\n",
            "url = ['fake-secret'\n",
        ];
        let cases = invalid_config
            .into_iter()
            .map(|entry| (entry, false))
            .chain(unsupported_config.into_iter().map(|entry| (entry, true)));
        for (entry, syntax_error) in cases {
            let config = format!("{prefix}{entry}");
            fs::write(&path, &config).unwrap();
            let error = Registry::load(Some(&home)).unwrap_err();
            match &error {
                LoadError::Invalid {
                    source: ConfigError::InvalidToml { .. },
                    ..
                } if syntax_error => {}
                LoadError::Invalid {
                    source: ConfigError::InvalidEndpoint { .. },
                    ..
                } if !syntax_error => {}
                other_error => panic!("unexpected error for {entry}: {other_error:?}"),
            }
            assert!(!format!("{error} {error:?}").contains("fake-secret"));
            assert_eq!(fs::read_to_string(&path).unwrap(), config);
        }
    }

    #[test]
    fn foreign_mcp_tables_are_rejected_with_cupel_config_guidance() {
        let root = TempRoot::new();
        let home = root.directory("home");
        let path = home.join("config.toml");
        let cupel = "[mcp]\ndefault = ['a']\n[mcp.servers.a]\nurl = 'https://a.invalid/mcp'\nauth = 'none'\n";
        for (table, native_config) in [
            ("mcp_servers", ""),
            ("mcpServers", ""),
            ("mcp_servers", cupel),
        ] {
            let config = format!(
                "{native_config}[{table}.playwright]\ncommand = 'fixture-helper'\nargs = ['FIXTURE_MARKER']\n"
            );
            fs::write(&path, config).unwrap();

            let Err(error) = Registry::load(Some(&home)) else {
                panic!("accepted foreign table {table}");
            };
            let message = error.to_string();
            for expected in [table, "[mcp.servers.<id>]", "HTTPS", "url", "auth"] {
                assert!(
                    message.contains(expected),
                    "expected {expected:?} in {message}"
                );
            }
            let diagnostic = format!("{error} {error:?}");
            for value in ["playwright", "fixture-helper", "FIXTURE_MARKER"] {
                assert!(
                    !diagnostic.contains(value),
                    "diagnostic included contents of {table}"
                );
            }
        }
    }
}
