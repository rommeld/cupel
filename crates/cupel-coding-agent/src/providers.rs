//! Provider credential resolution, shared by startup (`select_model` in
//! main.rs) and the runtime `/provider` + `/model` built ins. This module
//! knows which environment variable each provider reads and how the
//! key sources layer, session entered key > exported env var >
//! `~/.cupel/settings.json` (see `settings`).
//!
//! Note on `export`, keys entered at runtime cannot be written back into
//! the process environment. `set_var` is unsafe in edition 2024
//! (not thread safe) and this workspace forbids unsafe code. Runtime keys
//! therefore live in the frontend's session state, settings.json is the
//! persistent home for keys, and exported variables remain a startup time
//! override (the 12 factor convention, env beats file config).

use cupel_core::types::Model;

/// The environment variable a provider reads its API key from, `None` for
/// providers with their own credential mechanism (Bedrock's AWS chain).
#[must_use]
pub fn env_var_name(provider: &str) -> Option<&'static str> {
    match provider {
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        "openai" => Some("OPENAI_API_KEY"),
        "fireworks" => Some("FIREWORKS_API_KEY"),
        "openrouter" => Some("OPENROUTER_API_KEY"),
        "google" => Some("GEMINI_API_KEY"),
        "xai" => Some("XAI_API_KEY"),
        _ => None,
    }
}

/// The bearer token variable a provider reads before its API key variable.
#[must_use]
pub fn env_token_var_name(provider: &str) -> Option<&'static str> {
    match provider {
        "anthropic" => Some("ANTHROPIC_AUTH_TOKEN"),
        _ => None,
    }
}

/// The exported key and its source variable, preferring the bearer token.
/// Google follows its SDK convention: GOOGLE_API_KEY precedes GEMINI_API_KEY.
#[must_use]
pub fn exported_key(provider: &str) -> Option<(&'static str, String)> {
    exported_key_with(provider, |var| std::env::var(var).ok())
}

fn exported_key_with(
    provider: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<(&'static str, String)> {
    if provider == "google"
        && let Some(key) = lookup("GOOGLE_API_KEY")
    {
        return Some(("GOOGLE_API_KEY", key));
    }
    [env_token_var_name(provider), env_var_name(provider)]
        .into_iter()
        .flatten()
        .find_map(|var| lookup(var).map(|key| (var, key)))
}

/// The exported API key for a provider, if any.
#[must_use]
pub fn env_api_key(provider: &str) -> Option<String> {
    exported_key(provider).map(|(_, key)| key)
}

/// The pure precedence core, an exported env var beats the settings file.
/// Parameterized (like resolve_config_home) so tests can prove
/// the order without reading process global env vars. This is the only
/// env free place where the prcedence is provable.
#[must_use]
pub fn resolve_key_layers(env: Option<String>, settings: Option<&str>) -> Option<String> {
    env.or_else(|| settings.map(str::to_string))
}

/// Startup side key resoultion, env var first, then settings.json. The
/// TUI layers session entered keys on top of this (resolve_key).
#[must_use]
pub fn resolve_api_key(provider: &str, settings: &crate::settings::Settings) -> Option<String> {
    resolve_key_layers(env_api_key(provider), settings.api_key(provider))
}

/// Whether the AWS credential chain has anything to work with. (Bedrock
/// resolves credentials inside the provider, this only decides whether to
/// offer Bedrock as a usable default.) `AWS_BEARER_TOKEN_BEDROCK` counts,
/// with it the SDK sends a bearer token (a Bedrock API key, or an LLM
/// gateway's key) and needs no other AWS credentials.
#[must_use]
pub fn has_aws_credentials() -> bool {
    std::env::var("AWS_ACCESS_KEY_ID").is_ok()
        || std::env::var("AWS_PROFILE").is_ok()
        || std::env::var("AWS_BEARER_TOKEN_BEDROCK").is_ok()
}

/// The distinct providers of the given catalog, in catalog order, each
/// with its first (= default) model. Drives `/provider` listing, switching,
/// and argument autocomplete. Takes the merged catalog (SessionMeta.models)
/// so user defined and discovered providers appear alongside built ins.
#[must_use]
pub fn catalog_providers(models: &[Model]) -> Vec<(String, Model)> {
    let mut providers: Vec<(String, Model)> = Vec::new();
    for model in models {
        let name = model.provider.as_str().to_string();
        if !providers.iter().any(|(existing, _)| *existing == name) {
            providers.push((name, model.clone()));
        }
    }
    providers
}

/// Whether a model's endpoint takes no API key at all (compat
/// `requiresApiKey` set to false for local servers like ollama/llama server).
/// Only the Chat Completions provider honors that knob (see cupel core's
/// CompletionsCompat), so on any other API a row still needs its key.
/// A non boolean value is rejected there too, so both agree.
#[must_use]
pub fn is_keyless(model: &Model) -> bool {
    model.api.as_str() == cupel_core::types::Api::OPENAI_COMPLETIONS
        && model
            .compat
            .as_ref()
            .and_then(|compat| compat.get("requiresApiKey"))
            .and_then(serde_json::Value::as_bool)
            == Some(false)
}

/// A provider counts as keyless when every one of its models is. This drives
/// the `/provider` status line and select_model's last resort local
/// default. (A mixed provider still needs its key.)
#[must_use]
pub fn provider_is_keyless(models: &[Model], provider: &str) -> bool {
    let mut any = false;
    for model in models.iter().filter(|m| m.provider.as_str() == provider) {
        if !is_keyless(model) {
            return false;
        }
        any = true;
    }
    any
}

/// Whether `/provider <name> <key>` has anywhere to put a key, everything
/// except amazon bedrock (its AWS chain has no key slot) and all keyless
/// local providers. Custom models.json providers do qualify. Session
/// memory and settings.jons are per provider id maps, unlike the closed
/// env_var_name match that used to gate this (and locked custom providers
/// out of keys entirely).
#[must_use]
pub fn takes_api_key(models: &[Model], provider: &str) -> bool {
    // openai codex authenticates with /login (OAuth tokens in auth.json),
    // a pasted key has no slot there, exactly like Bedrock's AWS chain.
    provider != "amazon-bedrock"
        && provider != "openai-codex"
        && !provider_is_keyless(models, provider)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_var_names_match_the_documented_providers() {
        assert_eq!(env_var_name("anthropic"), Some("ANTHROPIC_API_KEY"));
        assert_eq!(env_var_name("openai"), Some("OPENAI_API_KEY"));
        assert_eq!(env_var_name("fireworks"), Some("FIREWORKS_API_KEY"));
        assert_eq!(env_var_name("openrouter"), Some("OPENROUTER_API_KEY"));
        assert_eq!(env_var_name("google"), Some("GEMINI_API_KEY"));
        assert_eq!(env_var_name("xai"), Some("XAI_API_KEY"));
        // Bedrock has no key variable because the AWS chain handles it.
        assert_eq!(env_var_name("amazon-bedrock"), None);
        assert_eq!(env_var_name("unknown"), None);
    }

    #[test]
    fn google_keys_follow_the_sdk_precedence() {
        assert_eq!(
            exported_key_with("google", |var| Some(format!("key from {var}"))),
            Some(("GOOGLE_API_KEY", "key from GOOGLE_API_KEY".to_string()))
        );
        assert_eq!(
            exported_key_with("google", |var| {
                (var == "GEMINI_API_KEY").then(|| "gemini key".to_string())
            }),
            Some(("GEMINI_API_KEY", "gemini key".to_string()))
        );
        assert_eq!(exported_key_with("google", |_| None), None);
    }

    #[test]
    fn google_is_selectable_with_a_saved_api_key() {
        let models = cupel_core::catalog::builtin_models();
        let providers = catalog_providers(&models);
        let (_, model) = providers
            .iter()
            .find(|(provider, _)| provider == "google")
            .expect("Google appears in provider listing and autocomplete");
        assert_eq!(model.id, "gemini-4-carbon");
        assert!(takes_api_key(&models, "google"));
        assert!(!provider_is_keyless(&models, "google"));
        let mut settings = crate::settings::Settings::default();
        settings
            .providers
            .insert("google".to_string(), "saved Google key".to_string());
        assert_eq!(
            resolve_key_layers(None, settings.api_key("google")),
            Some("saved Google key".to_string())
        );
        let google_models: Vec<Model> = models
            .into_iter()
            .filter(|model| model.provider.as_str() == "google")
            .collect();
        let (default, key) =
            crate::startup::select_model(None, &google_models, &settings, None).expect("saved key");
        assert_eq!(default.id, "gemini-4-carbon");
        assert!(key.is_some());
        for id in ["gemini-4-argon", "gemini-4-hydrogen", "gemini-4-neon"] {
            let (selected, _) =
                crate::startup::select_model(Some(id), &google_models, &settings, None)
                    .expect("explicit Gemini 4 model");
            assert_eq!(selected.id, id);
        }
    }

    #[test]
    fn the_bearer_token_beats_the_api_key() {
        let everything = |var: &str| Some(format!("value of {var}"));
        assert_eq!(
            exported_key_with("anthropic", everything),
            Some((
                "ANTHROPIC_AUTH_TOKEN",
                "value of ANTHROPIC_AUTH_TOKEN".to_string()
            ))
        );
        let key_only = |var: &str| (var == "ANTHROPIC_API_KEY").then(|| "sk-key".to_string());
        assert_eq!(
            exported_key_with("anthropic", key_only),
            Some(("ANTHROPIC_API_KEY", "sk-key".to_string()))
        );
        assert_eq!(
            exported_key_with("openai", everything).map(|(var, _)| var),
            Some("OPENAI_API_KEY")
        );
        assert_eq!(exported_key_with("anthropic", |_| None), None);
    }

    #[test]
    fn catalog_providers_are_distinct_with_a_default_model() {
        let providers = catalog_providers(&cupel_core::catalog::builtin_models());
        assert!(providers.len() >= 4, "anthropic/openai/bedrock/fireworks");
        // Catalog order, anthropic first, and each provider appears once.
        assert_eq!(providers[0].0, "anthropic");
        let mut names: Vec<&str> = providers.iter().map(|(n, _)| n.as_str()).collect();
        names.dedup();
        assert_eq!(names.len(), providers.len(), "no duplicates");
        // The default model actually belongs to its provider.
        for (name, model) in &providers {
            assert_eq!(model.provider.as_str(), name);
        }
    }

    #[test]
    fn openai_and_codex_default_to_gpt_61_sol() {
        let providers = catalog_providers(&cupel_core::catalog::builtin_models());
        for (provider, id) in [
            ("openai", "gpt-6.1-sol"),
            ("openai-codex", "codex/gpt-6.1-sol"),
        ] {
            let (_, model) = providers
                .iter()
                .find(|(name, _)| name == provider)
                .expect("built-in provider");
            assert_eq!(model.id, id, "{provider}");
        }
    }

    /// A local OpenAI compatible row, the only API that honors `requiresApiKey`.
    fn completions_row() -> Model {
        let mut model = cupel_core::catalog::builtin_models().remove(0);
        model.api = cupel_core::types::Api::from(cupel_core::types::Api::OPENAI_COMPLETIONS);
        model
    }

    #[test]
    fn keyless_detection_reads_the_compat_flag() {
        let mut model = completions_row();
        assert!(!is_keyless(&model), "no requiresApiKey = key required");
        model.compat = Some(serde_json::json!({"requiresApiKey": false}));
        assert!(is_keyless(&model));
        model.compat = Some(serde_json::json!({"requiresApiKey": true}));
        assert!(!is_keyless(&model));
        // The adapter rejects a non boolean value, so this is not keyless either.
        model.compat = Some(serde_json::json!({"requiresApiKey": "false"}));
        assert!(!is_keyless(&model));

        // Other adapters never skip the key, so the flag means nothing there.
        let mut anthropic = cupel_core::catalog::builtin_models().remove(0);
        anthropic.compat = Some(serde_json::json!({"requiresApiKey": false}));
        assert!(!is_keyless(&anthropic));

        // A provider is keyless only when all of its models are.
        let mut keyless = completions_row();
        keyless.id = "local".into();
        keyless.provider = cupel_core::types::Provider::from("ollama");
        keyless.compat = Some(serde_json::json!({"requiresApiKey": false}));
        let mut keyed = keyless.clone();
        keyed.id = "local-2".into();
        keyed.compat = None;

        assert!(provider_is_keyless(
            std::slice::from_ref(&keyless),
            "ollama"
        ));
        assert!(!provider_is_keyless(&[keyless.clone(), keyed], "ollama"));
        assert!(
            !provider_is_keyless(&[keyless], "unknown"),
            "no models = not keyless"
        );
    }

    #[test]
    fn key_precedence_env_beats_settings() {
        assert_eq!(
            resolve_key_layers(Some("env-key".into()), Some("file-key")),
            Some("env-key".to_string())
        );
        assert_eq!(
            resolve_key_layers(None, Some("file-key")),
            Some("file-key".to_string())
        );
        assert_eq!(resolve_key_layers(None, None), None);
    }

    #[test]
    fn takes_api_key_rejects_only_bedrock_and_keyless() {
        let models = cupel_core::catalog::builtin_models();
        assert!(takes_api_key(&models, "anthropic"));
        assert!(
            takes_api_key(&models, "custom-proxy"),
            "no env var needed anymore"
        );
        assert!(!takes_api_key(&models, "amazon-bedrock"));
        assert!(!takes_api_key(&models, "openai-codex"), "/login, not keys");

        let mut keyless = completions_row();
        keyless.provider = cupel_core::types::Provider::from("ollama");
        keyless.compat = Some(serde_json::json!({"requiresApiKey": false}));
        assert!(!takes_api_key(&[keyless], "ollama"));
    }
}
