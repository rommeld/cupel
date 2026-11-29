#[cfg(test)]
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use cupel_coding_agent::auth::mcp::{AuthError, Store};
    use cupel_coding_agent::workspace_execution::WorkspaceExecution;

    #[test]
    fn unsupported_installation_rejects_credentials_before_opening_storage() {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).unwrap();
        let id = URL_SAFE_NO_PAD.encode(nonce);
        let home = std::env::temp_dir().join(format!("cupel-no-credential-io-{id}"));
        assert!(!home.exists(), "fixture must begin with no home directory");
        let opened = Store::open(&home, WorkspaceExecution::open());
        assert!(matches!(opened, Err(AuthError::Unsupported(_))));
        assert!(!home.exists(), "unsupported MCP touched credential storage");
    }
}
