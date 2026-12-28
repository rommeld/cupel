//! Context overflow detection.
//!
//! When the transcript outgrows the model's context window, providers fail
//! in three different ways. The caller must recognize all of them to
//! trigger compaction instead of surfacing a dead end error,
//!
//! 1. **Error based** (most providers), `stop_reason` set to `Error` with a
//!    provider specific message ("prompt is too long", "exceeds the context
//!    window", ...). Matched against a pattern table below.
//! 2. **Silent acceptance** (z.ai style), the request "succeeds" but
//!    `usage.input` exceeds the context window.
//! 3. **Silent truncation** (Xiaomi MiMo style), input is truncated to fill
//!    the window exactly, leaving no room to generate. This is detected as
//!    `stop_reason` set to `Length` with zero output and a full window.
//!
//! Pattern matching uses the same compression trick as `retry`
//! (lowercase, alphanumerics only) instead of regexes.

use crate::retry::{compress, legacy_http_status};
use crate::types::{AssistantMessage, ErrorKind, StopReason};

/// Overflow indicators. Multi part entries require all parts present.
/// Comments name the provider whose wording each entry matches.
const OVERFLOW_PATTERNS: &[&[&str]] = &[
    &["promptistoolong"],                      // Anthropic (token overflow)
    &["requesttoolarge"],                      // Anthropic (byte overflow, HTTP 413)
    &["inputistoolongforrequestedmodel"],      // Amazon Bedrock
    &["exceedsthecontextwindow"],              // OpenAI (Completions & Responses)
    &["exceeds", "maximumcontextlength"],      // OpenAI compatible proxies (LiteLLM)
    &["inputtokencount", "exceedsthemaximum"], // Google (Gemini)
    &["maximumpromptlengthis"],                // xAI (Grok)
    &["reducethelengthofthemessages"],         // Groq
    &["maximumcontextlengthis", "tokens"],     // OpenRouter (most backends)
    &["exceeds", "maximumallowedinputlength"], // OpenRouter/Poolside
    &["islongerthanthemodelscontextlength"],   // Together AI
    &["exceedsthelimitof"],                    // GitHub Copilot
    &["exceedstheavailablecontextsize"],       // llama.cpp server
    &["greaterthanthecontextlength"],          // LM Studio
    &["contextwindowexceedslimit"],            // MiniMax
    &["exceededmodeltokenlimit"],              // Kimi For Coding
    &["prompthas", "tokensbuttheconfiguredcontextsizeis"], // DS4 server
    &["modelcontextwindowexceeded"],           // Bedrock/z.ai finish reason as text
    &["prompttoolongexceeded", "contextlength"], // Ollama explicit overflow
    &["contextlengthexceeded"],                // generic fallback
    &["toomanytokens"],                        // generic fallback
    &["tokenlimitexceeded"],                   // generic fallback
];

/// Messages matching these are not overflow even when an overflow pattern
/// also matches. Example, Bedrock throttling says "Too many tokens, please
/// wait before trying again" because that's rate limiting, not overflow.
const NON_OVERFLOW_PATTERNS: &[&str] = &[
    "throttling",
    "serviceunavailable",
    "ratelimit",
    "toomanyrequests",
];

/// Overflow errors arrive as provider text or as HTTP 400, 413 or 422. A
/// rate limit can use the same words ("too many tokens"), so an explicit
/// status outside that set rules overflow out, whether it comes from the
/// error kind or from a status wrapper in the text ("Error Code 429, ...").
/// The retry check reads the status the same way.
fn may_report_overflow(kind: Option<ErrorKind>, error_message: &str) -> bool {
    let status = match kind {
        Some(ErrorKind::HttpStatus { status }) => Some(status),
        Some(ErrorKind::Provider) | None => legacy_http_status(error_message),
        Some(
            ErrorKind::Transport
            | ErrorKind::Aborted
            | ErrorKind::Config
            | ErrorKind::NonReplayable,
        ) => return false,
    };
    status.is_none_or(|status| matches!(status, 400 | 413 | 422))
}

/// Does this assistant message indicate the request overflowed the model's
/// context window? `context_window` (tokens) enables the silent overflow
/// checks, pass 0 to skip them.
#[must_use]
pub fn is_context_overflow(message: &AssistantMessage, context_window: u64) -> bool {
    // Case 1, explicit overflow error.
    if message.stop_reason == StopReason::Error
        && let Some(error_message) = &message.error_message
        && may_report_overflow(message.error_kind, error_message)
    {
        let compressed = compress(error_message);
        let is_non_overflow = NON_OVERFLOW_PATTERNS
            .iter()
            .any(|pattern| compressed.contains(pattern));
        if !is_non_overflow
            && OVERFLOW_PATTERNS
                .iter()
                .any(|parts| parts.iter().all(|part| compressed.contains(part)))
        {
            return true;
        }
    }

    if context_window == 0 {
        return false;
    }
    // Continuations can bill the same input repeatedly. Their retained context,
    // when reported, is authoritative for the silent-overflow heuristics.
    let context_tokens = message
        .usage
        .context_tokens
        .unwrap_or(message.usage.input + message.usage.cache_read);

    // Case 2, silent acceptance means "success" with more input than fits.
    if message.stop_reason == StopReason::Stop && context_tokens > context_window {
        return true;
    }

    // Case 3, silent truncation means the window is full and generation got
    // zero tokens of room.
    if message.stop_reason == StopReason::Length
        && message.usage.output == 0
        && context_tokens as f64 >= context_window as f64 * 0.99
    {
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Api, Provider, Usage};

    fn message(stop_reason: StopReason, error: Option<&str>, usage: Usage) -> AssistantMessage {
        AssistantMessage {
            content: Vec::new(),
            api: Api::from(Api::ANTHROPIC_MESSAGES),
            provider: Provider::from(Provider::ANTHROPIC),
            model: "m".into(),
            response_model: None,
            response_id: None,
            replay_items: None,
            usage,
            stop_reason,
            error_message: error.map(str::to_string),
            error_kind: None,
            timestamp: 0,
        }
    }

    #[test]
    fn provider_overflow_errors_are_detected() {
        for error in [
            "prompt is too long: 213462 tokens > 200000 maximum",
            "413 {\"error\":{\"type\":\"request_too_large\"}}",
            "Input is too long for requested model.",
            "Your input exceeds the context window of this model",
            "Requested token count exceeds the model's maximum context length of 131072 tokens",
            "The input token count (1196265) exceeds the maximum number of tokens allowed",
            "This model's maximum prompt length is 131072",
            "Please reduce the length of the messages or completion",
            "This endpoint's maximum context length is 8192 tokens",
            "context_length_exceeded",
        ] {
            assert!(
                is_context_overflow(
                    &message(StopReason::Error, Some(error), Usage::default()),
                    200_000
                ),
                "expected overflow: {error}"
            );
        }
    }

    #[test]
    fn throttling_that_mentions_tokens_is_not_overflow() {
        // Bedrock, matches "too many tokens" but the prefix excludes it.
        assert!(!is_context_overflow(
            &message(
                StopReason::Error,
                Some("Throttling error: Too many tokens, please wait before trying again."),
                Usage::default(),
            ),
            200_000
        ));
        assert!(!is_context_overflow(
            &message(
                StopReason::Error,
                Some("Bedrock error: ThrottlingException: Too many tokens"),
                Usage::default(),
            ),
            200_000
        ));
    }

    proptest::proptest! {
        #[test]
        fn prop_http_decisions_respect_status_not_body_digits(extra in 0_u32..1_000_000, other in 400_u16..600) {
            use crate::retry::is_retryable_assistant_error as retry;
            for status in [400, 408, 413, 422, 429, 500, other] {
                let transient = matches!(status, 408 | 429 | 500..=599);
                for prefix in ["HTTP", "provider returned HTTP", "Error Code"] {
                    let body = format!("{prefix} {status}: prompt is too long: {extra} tokens, id 503");
                    let mut msg = message(StopReason::Error, Some(&body), Usage::default());
                    for kind in [None, Some(ErrorKind::Provider), Some(ErrorKind::HttpStatus { status })] {
                        msg.error_kind = kind;
                        assert_eq!(retry(&msg), transient, "{body}");
                        assert_eq!(is_context_overflow(&msg, 1), matches!(status, 400 | 413 | 422), "{body}");
                    }
                }
            }
        }

        #[test]
        fn prop_retained_context_overrides_billing(window in 1_u64..2_000_000, billed in 0_u64..10_000_000) {
            for retained in [0, window - 1, window, window + 1] {
                let usage = Usage { input: billed, total_tokens: billed, context_tokens: Some(retained), ..Usage::default() };
                assert_eq!(usage.context_size(), retained);
                assert_eq!(is_context_overflow(&message(StopReason::Stop, None, usage), window), retained > window);
            }
        }
    }

    #[test]
    fn status_wrappers_in_the_text_decide_like_error_kinds() {
        // A gateway reports a rate limit mid stream with overflow like words,
        // the 429 makes it a retry, not a compaction.
        let rate_limit = message(
            StopReason::Error,
            Some("Error Code 429: Too many tokens, please wait before trying again."),
            Usage::default(),
        );
        assert!(!is_context_overflow(&rate_limit, 200_000));
        assert!(crate::retry::is_retryable_assistant_error(&rate_limit));

        for wrapped in [
            "Error Code 400: prompt is too long: 250000 tokens > 200000 maximum",
            "provider returned HTTP 413: request too large",
        ] {
            assert!(
                is_context_overflow(
                    &message(StopReason::Error, Some(wrapped), Usage::default()),
                    200_000
                ),
                "{wrapped}"
            );
        }
    }

    #[test]
    fn only_request_and_provider_errors_can_be_explicit_overflow() {
        for (kind, expected) in [
            (ErrorKind::Aborted, false),
            (ErrorKind::Config, false),
            (ErrorKind::NonReplayable, false),
            (ErrorKind::Transport, false),
            (ErrorKind::HttpStatus { status: 401 }, false),
            (ErrorKind::HttpStatus { status: 403 }, false),
            (ErrorKind::HttpStatus { status: 429 }, false),
            (ErrorKind::HttpStatus { status: 503 }, false),
            (ErrorKind::HttpStatus { status: 400 }, true),
            (ErrorKind::HttpStatus { status: 413 }, true),
            (ErrorKind::HttpStatus { status: 422 }, true),
            (ErrorKind::Provider, true),
        ] {
            let mut message = message(
                StopReason::Error,
                Some("prompt is too long"),
                Usage::default(),
            );
            message.error_kind = Some(kind);
            assert_eq!(is_context_overflow(&message, 200_000), expected, "{kind:?}");
        }
    }

    #[test]
    fn silent_overflow_is_detected_via_usage() {
        let mut usage = Usage {
            input: 190_000,
            cache_read: 20_000,
            ..Usage::default()
        };
        assert!(is_context_overflow(
            &message(StopReason::Stop, None, usage.clone()),
            200_000
        ));
        usage.context_tokens = Some(40_000);
        assert!(!is_context_overflow(
            &message(StopReason::Stop, None, usage.clone()),
            200_000
        ));
        assert!(is_context_overflow(
            &message(StopReason::Error, Some("prompt is too long"), usage),
            200_000
        ));
    }

    #[test]
    fn silent_truncation_is_detected_via_full_window_and_zero_output() {
        let mut usage = Usage {
            input: 199_500,
            output: 0,
            ..Usage::default()
        };
        assert!(is_context_overflow(
            &message(StopReason::Length, None, usage.clone()),
            200_000
        ));
        usage.context_tokens = Some(40_000);
        assert!(!is_context_overflow(
            &message(StopReason::Length, None, usage),
            200_000
        ));
        // Same shape but output was generated, an ordinary length stop.
        let usage = Usage {
            input: 199_500,
            output: 400,
            ..Usage::default()
        };
        assert!(!is_context_overflow(
            &message(StopReason::Length, None, usage),
            200_000
        ));
    }

    #[test]
    fn ordinary_errors_are_not_overflow() {
        assert!(!is_context_overflow(
            &message(StopReason::Error, Some("overloaded"), Usage::default()),
            200_000
        ));
    }
}
