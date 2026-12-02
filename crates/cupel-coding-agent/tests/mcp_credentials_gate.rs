#[cfg(test)]
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use cupel_coding_agent::auth::mcp::{AuthError, Store};

    #[test]
    fn ordinary_installation_requires_a_private_credential_directory() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt as _;
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).unwrap();
        let id = URL_SAFE_NO_PAD.encode(nonce);
        let home = std::env::temp_dir().join(format!("cupel-private-auth-{id}"));
        fs::DirBuilder::new().create(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(Store::open(&home), Err(AuthError::Store(_))));
        assert!(!home.join("auth.json").exists());
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        Store::open(&home).unwrap();
        fs::remove_dir_all(&home).unwrap();
    }
}
