//! Build once, validate, and dispatch that same provider context.

use cupel_core::options_util;
use cupel_core::types::{
    Context, Message, Model, TextContent, Tool, ToolResultContent, UserContent, UserContentBody,
    UserMessage,
};

use crate::compaction;
use crate::refold;
use crate::types::{AgentContext, AgentHooks, AgentLoopConfig, AgentMessage};

pub(crate) struct RequestBudget {
    window: u64,
    margin: u64,
    reserve: u64,
}

impl RequestBudget {
    pub(crate) fn new(config: &AgentLoopConfig) -> Self {
        let window = config.model.context_window;
        let desired = config.max_tokens.unwrap_or(config.model.max_tokens).max(1);
        Self {
            window,
            margin: options_util::context_safety_tokens(window),
            reserve: config
                .compaction
                .reserve_tokens
                .max(128)
                .min((window / 4).max(1))
                .min(desired),
        }
    }

    pub(crate) fn fits(&self, tokens: u64) -> bool {
        self.window == 0
            || tokens
                .saturating_add(self.margin)
                .saturating_add(self.reserve)
                <= self.window
    }

    pub(crate) fn target(&self, tokens: u64) -> bool {
        self.fits(tokens.saturating_add((self.window / 16).clamp(64, 2048)))
    }

    pub(crate) fn output_room(&self, tokens: u64) -> Option<u64> {
        (self.window != 0).then(|| {
            self.window
                .saturating_sub(self.margin)
                .saturating_sub(tokens)
        })
    }

    pub(crate) fn problem(&self, request: &Context, protected: Option<u64>) -> String {
        let fixed = estimate_fixed(request);
        let history = estimate(request).saturating_sub(fixed);
        let protected = protected
            .map(|total| {
                format!(
                    ", {} protected conversation and request-only tokens",
                    total.saturating_sub(fixed)
                )
            })
            .unwrap_or_default();
        format!(
            "context limit: estimated {fixed} system and tool-schema tokens + {history} conversation and request-only tokens{protected}; need {} reply tokens and {} estimation margin in the {}-token window",
            self.reserve, self.margin, self.window
        )
    }
}

pub(crate) fn estimate_fixed(request: &Context) -> u64 {
    estimate(&Context {
        system_prompt: request.system_prompt.clone(),
        messages: Vec::new(),
        tools: request.tools.clone(),
    })
}

pub(crate) fn estimate(context: &Context) -> u64 {
    // Include per-message framing not in the content-only estimate. Errored
    // assistant turns are not replayed by the provider adapters.
    let frames = context.messages.iter().filter(|message| {
        !matches!(message, Message::Assistant(a) if matches!(a.stop_reason, cupel_core::types::StopReason::Error | cupel_core::types::StopReason::Aborted))
    }).count() as u64;
    options_util::estimate_context_tokens_unanchored(context)
        .saturating_add(frames.saturating_mul(4))
}

pub(crate) fn measure_and_append_tail(
    request: &mut Context,
    hooks: &dyn AgentHooks,
    model: &Model,
) -> (u64, u64) {
    let before = estimate(request);
    let Some(text) = hooks.request_tail(model, before) else {
        return (before, 0);
    };
    let block = TextContent::plain(text);
    let last = request.messages.iter_mut().rfind(|message| {
        !matches!(message, Message::Assistant(a) if matches!(a.stop_reason, cupel_core::types::StopReason::Error | cupel_core::types::StopReason::Aborted))
    });
    match last {
        Some(Message::ToolResult(result)) => result.content.push(ToolResultContent::Text(block)),
        Some(Message::User(user)) => {
            if let UserContentBody::Text(text) = &mut user.content {
                user.content = UserContentBody::Blocks(vec![UserContent::Text(
                    TextContent::plain(std::mem::take(text)),
                )]);
            }
            if let UserContentBody::Blocks(blocks) = &mut user.content {
                blocks.push(UserContent::Text(block));
            }
        }
        _ => request.messages.push(Message::User(UserMessage {
            content: UserContentBody::Text(block.text),
            timestamp: 0,
        })),
    }
    let after = estimate(request);
    (after, after.saturating_sub(before))
}

pub(crate) async fn render(
    context: &AgentContext,
    hooks: &dyn AgentHooks,
    pending: &[AgentMessage],
    request_messages: &[AgentMessage],
    closed_prefix: Option<&refold::Prefix>,
    turn_labels: bool,
) -> Context {
    let mut history = context.messages.clone();
    history.extend_from_slice(pending);
    let mut transformed = hooks.transform_context(history).await;
    let prefix = closed_prefix.filter(|prefix| {
        (!prefix.edits.is_empty() || (turn_labels && !prefix.turn_labels.is_empty()))
            && transformed.get(..prefix.end) == context.messages.get(..prefix.end)
    });
    // Supplemental state is background for the current assignment. Appending
    // it after tool results creates a new user turn and can restart old work.
    let assignment = transformed
        .iter()
        .rposition(|message| matches!(message, AgentMessage::Llm(Message::User(_))))
        .unwrap_or(0);
    let extras = assignment..assignment + request_messages.len();
    drop(transformed.splice(assignment..assignment, request_messages.iter().cloned()));
    let checkout = hooks.refold_checkout();
    if checkout.is_some() {
        for message in &mut transformed {
            if let Some(projected) = refold::render_note(message) {
                *message = projected;
            }
        }
    }
    if checkout.is_some() || !request_messages.is_empty() {
        compaction::invalidate_usage_anchors(&mut transformed);
    }
    let mut messages = hooks.convert_to_llm(&transformed).await;
    if let Some(prefix) = prefix {
        let end = prefix.end
            + if assignment < prefix.end {
                extras.len()
            } else {
                0
            };
        let expected = transformed[..end]
            .iter()
            .enumerate()
            .filter_map(|(index, m)| match m {
                AgentMessage::Llm(message) => Some((index, message)),
                _ => None,
            });
        let len = expected.clone().count();
        if messages.get(..len).is_some_and(|actual| {
            actual
                .iter()
                .eq(expected.clone().map(|(_, message)| message))
        }) {
            for (actual, (index, _)) in messages.iter_mut().zip(expected) {
                if extras.contains(&index) {
                    continue;
                }
                let source = if index >= extras.end {
                    index - extras.len()
                } else {
                    index
                };
                if let Message::ToolResult(result) = actual {
                    if let Some(content) = prefix.edits.get(&source) {
                        result.content.clone_from(content);
                    }
                    if turn_labels
                        && let Some(label) = prefix.turn_labels.get(&source)
                        && let [cupel_core::types::ToolResultContent::Text(text)] =
                            result.content.as_mut_slice()
                    {
                        text.text.push_str(label);
                    }
                }
            }
        }
    }
    Context {
        system_prompt: if checkout.is_some() {
            let instructions = if context
                .tools
                .iter()
                .any(|tool| tool.name() == refold::RESTORE_TOOL)
            {
                refold::INSTRUCTIONS
            } else {
                refold::WITHOUT_RESTORE
            };
            Some(format!("{}\n\n{instructions}", context.system_prompt))
        } else {
            (!context.system_prompt.is_empty()).then(|| context.system_prompt.clone())
        },
        messages,
        tools: (!context.tools.is_empty()).then(|| {
            context
                .tools
                .iter()
                .map(|tool| Tool {
                    name: tool.name().to_owned(),
                    description: tool.description().to_owned(),
                    parameters: tool.parameters(),
                })
                .collect()
        }),
    }
}
