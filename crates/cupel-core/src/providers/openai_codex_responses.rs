//! ChatGPT Codex backend provider for the `OpenAI` Responses dialect behind
//! a ChatGPT Plus/Pro subscription.
//!
//! The stream is the plain Responses SSE stream, what differs is
//! everything around it,
//!
//! * **URL**, `{base_url}/codex/responses` on the ChatGPT backend API,
//!   not `api.openai.com/v1/responses`.
//! * **Auth**, the bearer token is a ChatGPT OAuth access token (see
//!   `openai_codex`), and the backend additionally demands
//!   the ChatGPT account id header, extracted from that very token's
//!   JWT claim on every request.
//! * **Body**, `store` set to false is mandatory (the backend rejects true),
//!   the system prompt travels in the `instructions` field instead of a
//!   leading message item, and there is no `max_output_tokens` because the
//!   backend manages the output budget itself.
//!
//! This implementation uses SSE (which the backend fully supports), not WebSocket
//! transport. It also omits zstd request compression and the tool search machinery.
//! Service tiers come from the catalog, a row's compat `serviceTier` goes out as the
//! `service_tier` body field (the Ultrafast rows).

use serde_json::{Value, json};

use crate::providers::http_client::HttpClient;
use crate::{
    error::{InferenceError, Result},
    event_stream::AssistantMessageStream,
    oauth::openai_codex::{ORIGINATOR, account_id_from_access_token},
    provider::Provider,
    providers::{
        EffortStyle, apply_custom_headers,
        openai_responses::{
            apply_persistent_reasoning, convert_items, normalize_id_part, openai_compat,
            process_response_stream, short_hash, uses_persistent_reasoning,
        },
        send_request, spawn_provider_stream, thinking_effort,
    },
    types::{Api, AssistantMessage, Context, Model, StreamOptions},
};

pub struct OpenAiCodexResponsesProvider {
    http: HttpClient,
}

impl OpenAiCodexResponsesProvider {
    #[must_use]
    pub fn new() -> Self {
        Self {
            http: HttpClient::new(),
        }
    }
}

impl Default for OpenAiCodexResponsesProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl Provider for OpenAiCodexResponsesProvider {
    fn api(&self) -> &str {
        Api::OPENAI_CODEX_RESPONSES
    }

    fn stream(
        &self,
        model: &Model,
        context: Context,
        options: StreamOptions,
    ) -> AssistantMessageStream {
        let http = self.http.clone();
        spawn_provider_stream(model, move |model, sink| async move {
            run(&http, &model, &context, &options, &sink).await
        })
    }

    fn compat_problems(&self, model: &Model) -> Vec<String> {
        // Both Responses providers share the same compatibility settings.
        crate::providers::openai_responses::compat_problems(model)
    }
}

#[tracing::instrument(name = "openai_codex_request", skip_all, fields(model = %model.id))]
async fn run(
    http: &HttpClient,
    model: &Model,
    context: &Context,
    options: &StreamOptions,
    sink: &crate::event_stream::EventSink,
) -> Result<()> {
    let api_key = options
        .api_key
        .clone()
        .ok_or_else(|| InferenceError::MissingApiKey(model.provider.as_str().to_string()))?;
    // The backend routes by account, the id lives inside the access
    // token, so a non JWT "key" (someone pasted an sk ... API key) is
    // caught here with a pointer at the fix, not with the server 401.
    let account_id = account_id_from_access_token(&api_key).ok_or_else(|| {
        InferenceError::Config(
            "openai-codex needs a ChatGPT login, not an API key - run /login openai-codex"
                .to_string(),
        )
    })?;

    let body = build_request_body(model, context, options);
    // TRACE only, request bodies contain the user's code and prompts.
    tracing::trace!(body = %body, "request body");
    if tracing::enabled!(target: "cupel_core::request_size", tracing::Level::DEBUG)
        && let Ok(bytes) = serde_json::to_vec(&body)
    {
        tracing::debug!(target: "cupel_core::request_size", wire_request_bytes = bytes.len(), "Codex request size");
    }

    let mut req = http.post(&resolve_codex_url(&model.base_url))?;
    for (name, value) in codex_headers(&api_key, &account_id, options.session_id.as_deref()) {
        req = req.header(name, value);
    }
    req = apply_custom_headers(req, model, options);
    if let Some(timeout) = options.timeout_ms {
        req = req.timeout(core::time::Duration::from_millis(timeout));
    }

    let response = send_request(req.json(&body), options)
        .await
        .map_err(with_login_hint)?;

    // Same stream, same decoder as api.openai.com.
    process_response_stream(response, model, options, sink).await
}

/// `{base_url}/codex/responses`, tolerating a base that already carries
/// part of the path.
fn resolve_codex_url(base_url: &str) -> String {
    let normalized = base_url.trim_end_matches('/');
    if normalized.ends_with("/codex/responses") {
        return normalized.to_string();
    }
    if normalized.ends_with("/codex") {
        return format!("{normalized}/responses");
    }
    format!("{normalized}/codex/responses")
}

/// The headers the Codex backend requires, as data so tests can read
/// them. session and client request id headers give the backend cache
/// affinity.
fn codex_headers(
    api_key: &str,
    account_id: &str,
    session_id: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("authorization", format!("Bearer {api_key}")),
        ("chatgpt-account-id", account_id.to_string()),
        ("originator", ORIGINATOR.to_string()),
        ("user-agent", format!("cupel/{}", env!("CARGO_PKG_VERSION"))),
        ("openai-beta", "responses=experimental".to_string()),
        ("accept", "text/event-stream".to_string()),
        ("content-type", "application/json".to_string()),
    ];
    if let Some(session_id) = session_id {
        let clamped = clamp_cache_key(session_id);
        headers.push(("session-id", clamped.clone()));
        headers.push(("x-client-request-id", clamped));
    }
    headers
}

/// The backend answers 401 when the ChatGPT login behind the token was
/// revoked or ran out early, so say what fixes it. The kind stays HTTP 401,
/// so the turn is still not retried.
fn with_login_hint(error: InferenceError) -> InferenceError {
    match error {
        InferenceError::ApiStatus { status: 401, body } => InferenceError::ApiStatus {
            status: 401,
            body: format!(
                "{body} (the ChatGPT login was rejected; run /login openai-codex in the TUI)"
            ),
        },
        other => other,
    }
}

/// The API caps cache keys at 64 chars (same clamp as openai_responses).
fn clamp_cache_key(session_id: &str) -> String {
    session_id.chars().take(64).collect()
}

fn build_request_body(model: &Model, context: &Context, options: &StreamOptions) -> Value {
    use crate::types::CacheRetention;

    let compat = openai_compat(model);
    let mut body = json!({
        "model": compat.wire_model(model),
    // The backend rejects storetrue ("Store must be set to false").
        // Stateless mode is not a choice.
        "store": false,
        "stream": true,
        // The system prompt is part of the `instructions`, never as an
        // input item.
        "instructions": context
            .system_prompt
            .clone()
            .unwrap_or_else(|| "You are a helpful assistant.".to_string()),
        "input": Value::Array(convert_items(model, context, normalize_tool_call_id_codex)),
        "text": {"verbosity": "low"},
    // Stateless mode always replays encrypted reasoning.
        "include": ["reasoning.encrypted_content"],
        "tool_choice": "auto",
        "parallel_tool_calls": true,
    });

    let cache_retention = options.cache_retention.unwrap_or(CacheRetention::Short);
    if cache_retention != CacheRetention::None
        && let Some(session_id) = &options.session_id
    {
        body["prompt_cache_key"] = json!(clamp_cache_key(session_id));
    }
    if let Some(temperature) = options.temperature
        && compat.supports_temperature()
    {
        body["temperature"] = json!(temperature);
    }
    if let Some(service_tier) = compat.service_tier() {
        body["service_tier"] = json!(service_tier);
    }

    if let Some(tools) = &context.tools
        && !tools.is_empty()
    {
        body["tools"] = Value::Array(
            tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                        "strict": Value::Null,
                    })
                })
                .collect(),
        );
    }

    // The subscription backend omits reasoning when off, it does not share
    // the plain Responses API's default off effort "none".
    if uses_persistent_reasoning(model) {
        apply_persistent_reasoning(&mut body);
    } else if let Some(effort) = thinking_effort(model, options.reasoning, EffortStyle::OpenAi) {
        body["reasoning"] = json!({"effort": effort, "summary": "auto"});
    }
    body
}

/// Codex's tool call id normalization is same as openai_responses mechanics,
/// but ids minted by the plain `openai` provider count as family, not foreign.
fn normalize_tool_call_id_codex(id: &str, _model: &Model, source: &AssistantMessage) -> String {
    let Some((call_id, item_id)) = id.split_once('|') else {
        return normalize_id_part(id);
    };
    let normalized_call_id = normalize_id_part(call_id);
    let is_foreign = !matches!(
        source.provider.as_str(),
        crate::types::Provider::OPENAI | crate::types::Provider::OPENAI_CODEX
    );
    let mut normalized_item_id = if is_foreign {
        format!("fc_{}", short_hash(item_id))
    } else {
        normalize_id_part(item_id)
    };
    if !normalized_item_id.starts_with("fc_") {
        normalized_item_id = normalize_id_part(&format!("fc_{normalized_item_id}"));
    }
    format!("{normalized_call_id}|{normalized_item_id}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        AssistantContent, InputModality, Message, ModelCost, Provider, StopReason, TextContent,
        ThinkingLevel, ThinkingLevelMap, Tool, Usage, UserContentBody, UserMessage, now_ms,
    };

    #[test]
    fn a_rejected_login_points_at_login_without_becoming_retryable() {
        let error = with_login_hint(InferenceError::ApiStatus {
            status: 401,
            body: "unauthorized".to_string(),
        });
        assert_eq!(
            error.kind(),
            crate::types::ErrorKind::HttpStatus { status: 401 }
        );
        assert!(error.to_string().contains("/login openai-codex"), "{error}");

        let other = with_login_hint(InferenceError::ApiStatus {
            status: 403,
            body: "forbidden".to_string(),
        });
        assert_eq!(other.to_string(), "provider returned HTTP 403: forbidden");
    }

    /// A Codex fixture, reasoning on, the minimal→low rename pinned,
    /// ChatGPT backend base URL, and optional compat left unset.
    fn codex_model() -> Model {
        let mut map = ThinkingLevelMap::new();
        map.insert("minimal".to_string(), Some("low".to_string()));
        Model {
            id: "gpt-6-sol".to_string(),
            name: "GPT-6 Sol".to_string(),
            api: Api::from(Api::OPENAI_CODEX_RESPONSES),
            provider: Provider::from(Provider::OPENAI_CODEX),
            base_url: "https://chatgpt.com/backend-api".to_string(),
            reasoning: true,
            thinking_level_map: Some(map),
            input: vec![InputModality::Text, InputModality::Image],
            cost: ModelCost::default(),
            context_window: 272_000,
            max_context_window: None,
            max_tokens: 128_000,
            headers: None,
            compat: None,
        }
    }

    fn context_with_prompt() -> Context {
        Context {
            system_prompt: Some("You are cupel.".to_string()),
            messages: vec![Message::User(UserMessage {
                content: UserContentBody::Text("hi".to_string()),
                timestamp: now_ms(),
            })],
            tools: None,
        }
    }

    #[test]
    fn codex_url_tolerates_partial_bases() {
        assert_eq!(
            resolve_codex_url("https://chatgpt.com/backend-api"),
            "https://chatgpt.com/backend-api/codex/responses"
        );
        assert_eq!(
            resolve_codex_url("https://chatgpt.com/backend-api/codex/"),
            "https://chatgpt.com/backend-api/codex/responses"
        );
        assert_eq!(
            resolve_codex_url("https://proxy.example/codex/responses"),
            "https://proxy.example/codex/responses"
        );
    }

    #[test]
    fn body_moves_the_system_prompt_into_instructions() {
        let model = codex_model();
        let body = build_request_body(&model, &context_with_prompt(), &StreamOptions::default());
        assert_eq!(body["instructions"], json!("You are cupel."));
        // The input carries the user message but no system/developer item.
        let input = body["input"].as_array().expect("input array");
        assert!(
            input
                .iter()
                .all(|item| item["role"] != json!("system") && item["role"] != json!("developer")),
            "system prompt must not appear as an item: {input:?}"
        );
        assert_eq!(input.len(), 1, "just the user message");

        // No system prompt at all, still send the field with fallback text.
        let body = build_request_body(
            &model,
            &Context {
                system_prompt: None,
                messages: Vec::new(),
                tools: None,
            },
            &StreamOptions::default(),
        );
        assert_eq!(body["instructions"], json!("You are a helpful assistant."));
    }

    #[test]
    fn body_pins_the_codex_invariants() {
        let model = codex_model();
        let options = StreamOptions {
            max_tokens: Some(4096),
            session_id: Some("session-abc".to_string()),
            ..StreamOptions::default()
        };
        let body = build_request_body(&model, &context_with_prompt(), &options);
        assert_eq!(body["store"], json!(false));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["text"], json!({"verbosity": "low"}));
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["tool_choice"], json!("auto"));
        assert_eq!(body["parallel_tool_calls"], json!(true));
        assert_eq!(body["prompt_cache_key"], json!("session-abc"));
        // max_tokens was set in the options but must not be sent.
        assert!(body.get("max_output_tokens").is_none());
    }

    #[test]
    fn reasoning_maps_levels_and_omits_off() {
        let model = codex_model();
        let context = context_with_prompt();

        let options = StreamOptions {
            reasoning: Some(ThinkingLevel::Medium),
            ..StreamOptions::default()
        };
        let body = build_request_body(&model, &context, &options);
        assert_eq!(
            body["reasoning"],
            json!({"effort": "medium", "summary": "auto"})
        );

        // The catalog pins minimal → "low" (the backend has no minimal).
        let options = StreamOptions {
            reasoning: Some(ThinkingLevel::Minimal),
            ..StreamOptions::default()
        };
        let body = build_request_body(&model, &context, &options);
        assert_eq!(
            body["reasoning"],
            json!({"effort": "low", "summary": "auto"})
        );

        // Off omits the parameter entirely rather than sending effort "none".
        let body = build_request_body(&model, &context, &StreamOptions::default());
        assert!(body.get("reasoning").is_none());
        // Encrypted reasoning stays included even with thinking off.
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    }

    #[test]
    fn astra_on_codex_sends_max_and_no_temperature() {
        // The pinned codex/gpt 6 astra row, minimal → low like every
        // Codex row, off unsupported, max kept by omission, no temperature.
        let mut model = codex_model();
        model.id = "codex/gpt-6-astra".to_string();
        let mut map = ThinkingLevelMap::new();
        map.insert("off".to_string(), None);
        map.insert("minimal".to_string(), Some("low".to_string()));
        model.thinking_level_map = Some(map);
        model.compat = Some(json!({
            "requestModel": "gpt-6-astra",
            "supportsTemperature": false,
        }));
        let options = StreamOptions {
            reasoning: Some(ThinkingLevel::Max),
            temperature: Some(0.2),
            ..StreamOptions::default()
        };
        let body = build_request_body(&model, &context_with_prompt(), &options);
        assert_eq!(body["model"], json!("gpt-6-astra"));
        assert_eq!(
            body["reasoning"],
            json!({"effort": "max", "summary": "auto"})
        );
        assert!(body.get("temperature").is_none(), "{body}");

        // A custom row with max → null clamps max down to xhigh,
        // the level below it on the scale.
        let mut limited = codex_model();
        limited
            .thinking_level_map
            .as_mut()
            .expect("map")
            .insert("max".to_string(), None);
        let body = build_request_body(&limited, &context_with_prompt(), &options);
        assert_eq!(body["reasoning"]["effort"], json!("xhigh"));
        // ...and without the knob the temperature still goes out.
        assert_eq!(body["temperature"], json!(0.2));
    }

    #[test]
    fn tools_carry_an_explicit_null_strict() {
        let model = codex_model();
        let mut context = context_with_prompt();
        context.tools = Some(vec![Tool {
            name: "read".to_string(),
            description: "Read a file".to_string(),
            parameters: json!({"type": "object"}),
        }]);
        let body = build_request_body(&model, &context, &StreamOptions::default());
        let tool = &body["tools"][0];
        assert_eq!(tool["type"], json!("function"));
        assert_eq!(tool["name"], json!("read"));
        // Present and null, get() distinguishes that from absent.
        assert!(tool.get("strict").is_some_and(Value::is_null));
    }

    #[test]
    fn headers_carry_identity_and_session_affinity() {
        let headers = codex_headers("token-1", "acc-1", Some("session-xyz"));
        let get = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(get("authorization"), Some("Bearer token-1"));
        assert_eq!(get("chatgpt-account-id"), Some("acc-1"));
        assert_eq!(get("originator"), Some("cupel"));
        assert_eq!(get("openai-beta"), Some("responses=experimental"));
        assert_eq!(get("accept"), Some("text/event-stream"));
        assert_eq!(get("session-id"), Some("session-xyz"));
        assert_eq!(get("x-client-request-id"), Some("session-xyz"));
        assert!(get("user-agent").is_some_and(|ua| ua.starts_with("cupel/")));
        // No session id, no affinity headers.
        assert!(
            codex_headers("t", "a", None)
                .iter()
                .all(|(key, _)| *key != "session-id")
        );
    }

    #[tokio::test]
    async fn missing_access_token_emits_login_guidance() {
        use crate::error::MessageStreamError;
        use crate::provider::Provider as _;
        use crate::types::ErrorKind;

        let error = OpenAiCodexResponsesProvider::new()
            .stream(
                &codex_model(),
                context_with_prompt(),
                StreamOptions::default(),
            )
            .result()
            .await
            .unwrap_err();
        let MessageStreamError::ProviderError { reason, message } = error else {
            panic!("expected a missing-credential error");
        };
        assert_eq!(reason, StopReason::Error);
        assert_eq!(message.error_kind, Some(ErrorKind::Config));
        assert!(
            message
                .error_message
                .as_deref()
                .is_some_and(|text| text.contains("/login openai-codex"))
        );
    }

    #[test]
    fn tool_call_ids_from_the_openai_family_stay_usable() {
        let model = codex_model();
        let assistant_from = |provider: &str| AssistantMessage {
            content: vec![AssistantContent::Text(TextContent::plain(""))],
            api: Api::from(Api::OPENAI_RESPONSES),
            provider: Provider::from(provider),
            model: "gpt-6-sol".to_string(),
            response_model: None,
            response_id: None,
            replay_items: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            error_kind: None,
            timestamp: now_ms(),
        };

        // openai and openai codex ids pass through by name...
        for family in ["openai", "openai-codex"] {
            assert_eq!(
                normalize_tool_call_id_codex("call_1|fc_abc", &model, &assistant_from(family)),
                "call_1|fc_abc"
            );
        }
        // ...anthropic minted ids are re derived as fc_<hash>.
        let foreign =
            normalize_tool_call_id_codex("toolu_1|toolu_1", &model, &assistant_from("anthropic"));
        let (call_id, item_id) = foreign.split_once('|').expect("two halves");
        assert_eq!(call_id, "toolu_1");
        assert!(item_id.starts_with("fc_"), "{item_id}");
        assert_ne!(item_id, "fc_toolu_1", "hash-derived, not renamed");
    }

    #[test]
    fn the_wire_model_comes_from_the_compat_blob() {
        let mut model = codex_model();
        // Without the knob the id goes out verbatim (user models.json).
        let body = build_request_body(&model, &context_with_prompt(), &StreamOptions::default());
        assert_eq!(body["model"], json!("gpt-6-sol"));
        // Catalog rows carry codex/ namespaced ids plus the real name.
        model.id = "codex/gpt-6-sol".to_string();
        assert!(!crate::providers::openai_responses::wire_model_matches_catalog(&model));
        model.compat = Some(json!({"requestModel": "gpt-6-sol"}));
        let body = build_request_body(&model, &context_with_prompt(), &StreamOptions::default());
        assert_eq!(body["model"], json!("gpt-6-sol"));
        assert!(crate::providers::openai_responses::wire_model_matches_catalog(&model));
    }

    #[test]
    fn ultrafast_row_sends_the_service_tier() {
        let models = crate::catalog::builtin_models();
        for base in ["gpt-6.1-sol", "gpt-6.2-sol", "gpt-6.2-astra"] {
            let id = format!("codex/{base}-ultrafast");
            let model = models.iter().find(|m| m.id == id).expect("ultrafast row");
            let body = build_request_body(model, &context_with_prompt(), &StreamOptions::default());
            assert_eq!(body["model"], json!(base));
            assert_eq!(body["service_tier"], json!("ultrafast"));
        }
        // Standard rows leave the field out, the backend then uses the
        // account's default tier.
        let body = build_request_body(
            &codex_model(),
            &context_with_prompt(),
            &StreamOptions::default(),
        );
        assert!(body.get("service_tier").is_none(), "{body}");
    }

    #[test]
    fn compat_problems_name_each_bad_key_once() {
        // The catalog loader turns every problem into a startup warning,
        // so a key read by two compat structs would be reported twice.
        use crate::provider::Provider as _;

        let mut model = codex_model();
        model.compat = Some(json!({"requestModel": 5, "serviceTier": true}));
        let problems = OpenAiCodexResponsesProvider::new().compat_problems(&model);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].starts_with("requestModel:"), "{problems:?}");
        assert!(problems[1].starts_with("serviceTier:"), "{problems:?}");
    }

    #[test]
    fn a_request_reports_each_compat_problem_once() {
        // A shared parse means one warning per bad key and request.
        let mut model = codex_model();
        model.compat = Some(json!({"supportsTemperature": "no", "serviceTier": "ultrafast"}));
        let options = StreamOptions {
            temperature: Some(0.2),
            ..StreamOptions::default()
        };
        let warnings = crate::providers::tests::compat_warnings_during(|| {
            build_request_body(&model, &context_with_prompt(), &options);
        });
        assert_eq!(warnings, 1);
    }
}
