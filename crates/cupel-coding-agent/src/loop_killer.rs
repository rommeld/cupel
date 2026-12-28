//! The loop killer, blocks a tool call that repeats backt to back with identical
//! arguments more often than settings allow, and steers the model onto a new track via
//! the error text it receives instead of a result.
//!
//! Detection is deliberately consecutive only, `read x, edit x, read x` is a legitimate
//! verification loop and must stay allowed. Any different call resets the chain. The
//! canoncial key is `name + argumetns JSON`. Sort object keys recursively before
//! serializing, another workspace dependency can enable serde_json's preserve_order
//! feature.
//!
//! Why a veto (and not the alternatives), injecting a steering message would be
//! silently dropped (the Agent's RunHooks decorator does not forward
//! steering_messages, yet), and should_stop_after_turn would end the run without any
//! event, causing a silent stop the user cannot distinguish from a finished answer.
//! The before_tool_call veto is the machnism the bash guard already proves out, the
//! model sees an error tool result and the run continues, redirected.

use std::sync::Mutex;

use cupel_core::types::ToolCall;

/// Consecutive repeat tracker. One per session, shared across runs (a
/// /hot reald rebuilds it, which also resets the chain).
pub struct LoopKiller {
    limit: Option<u32>,
    state: Mutex<RepeatState>,
}

#[derive(Default)]
struct RepeatState {
    last_key: Option<String>,
    seen: u32,
}

impl LoopKiller {
    #[must_use]
    pub fn new(limit: Option<u32>) -> Self {
        Self {
            limit,
            state: Mutex::new(RepeatState::default()),
        }
    }

    /// Record one request tool call, Some(reason) = block this one.
    ///
    /// With maxRepeats = N the first N identical consecutive calls run,
    /// the N+1th (and every further identical repeat) is blocked.
    /// Blocked attempts keep counting. Hammering the same call after a
    /// block stays blocked until the model tries something else.
    pub fn note_call(&self, tool_call: &ToolCall) -> Option<String> {
        // Disabled killer, not even the bookkeeping runs.
        let limit = self.limit?;
        let mut arguments = tool_call.arguments.clone();
        arguments.sort_all_objects();
        let key = format!("{}\n{arguments}", tool_call.name);
        let seen = {
            // Tight lock scope, compare and count only, no I/O, no await.
            let mut state = self.state.lock().expect("loop killer state poisoned");
            if state.last_key.as_deref() == Some(key.as_str()) {
                state.seen += 1;
            } else {
                state.last_key = Some(key);
                state.seen = 1;
            }
            state.seen
        };
        (seen > limit).then(|| {
            // Every wrapped line ends in ` \`. A bare line break inside a
            // string literal stays in the text, plus the next line's
            // indentation, a `\` directly before the break drops both. The
            // space before `\` is what keeps two words apart.
            format!(
                "Loop killer: this exact call ({} with identical arguments) has now been \
                requested {seen} times in a row; settings allow {limit} repeats \
                (loopKiller.maxRepeats). Repeating it will keep producing the same \
                result. Take a DIFFERENT approach: change the arguments, use another \
                tool, work with what you already learned, or ask user how to \
                proceed.",
                tool_call.name
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            thought_signature: None,
            id: "call_1".into(),
            name: name.into(),
            arguments: args,
        }
    }

    proptest::proptest! {
        #[test]
        fn prop_only_consecutive_equivalent_calls_count(limit in 1_u32..12, path in "(?s).{1,32}") {
            let killer = LoopKiller::new(Some(limit));
            for pass in 0..3 {
                for i in 0..limit + 3 {
                    let mut request = call("read", serde_json::json!({"path":path, "pass":pass}));
                    request.id = i.to_string();
                    let veto = killer.note_call(&request);
                    assert_eq!(veto.is_some(), i >= limit);
                    if let Some(reason) = veto {
                        assert_eq!(reason.lines().count(), 1);
                    }
                }
            }
        }
    }

    #[test]
    fn allows_up_to_the_limit_then_blocks() {
        let killer = LoopKiller::new(Some(2));
        let c = call("read", serde_json::json!({"path": "x"}));
        assert!(killer.note_call(&c).is_none());
        assert!(killer.note_call(&c).is_none());
        let reason = killer.note_call(&c).expect("third identical call blocks");
        assert!(reason.contains("Loop killer"), "{reason}");
        // One paragraph, no line breaks. the Debug formatted reason (Debug) prints the
        // string escaped, so a stray line break shows up as `\n`.
        assert!(!reason.contains('\n'), "{reason:?}");
        assert!(
            killer.note_call(&c).is_some(),
            "stays blocked while hammering"
        );
    }

    #[test]
    fn a_different_call_resets_the_chain() {
        let killer = LoopKiller::new(Some(1));
        let a = call("read", serde_json::json!({"path": "a"}));
        let b = call("read", serde_json::json!({"path": "b"}));
        assert!(killer.note_call(&a).is_none());
        assert!(killer.note_call(&b).is_none(), "different args = new chain");
        assert!(killer.note_call(&a).is_none(), "read-edit-read stays legal");
        assert!(killer.note_call(&a).is_some(), "now a consecutive repeat");
    }

    #[test]
    fn key_ignores_argument_order_and_call_id() {
        let killer = LoopKiller::new(Some(1));
        let mut first = call(
            "grep",
            serde_json::json!({"pattern": "x", "path": "src", "nested": [{"a": 1, "b": 2}]}),
        );
        first.id = "call_1".into();
        let mut second = call(
            "grep",
            serde_json::json!({"nested": [{"b": 2, "a": 1}], "path": "src", "pattern": "x"}),
        );
        second.id = "call_2".into();
        assert!(killer.note_call(&first).is_none());
        assert!(
            killer.note_call(&second).is_some(),
            "new id + reordered keys must still count as the same call"
        );
    }

    #[test]
    fn disabled_killer_never_blocks() {
        let killer = LoopKiller::new(None);
        let c = call("read", serde_json::json!({"path": "x"}));
        for _ in 0..100 {
            assert!(killer.note_call(&c).is_none());
        }
    }
}
