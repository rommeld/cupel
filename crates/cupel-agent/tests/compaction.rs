//! End to end tests of context compaction, using a mock provider that
//! serves both request kinds the loop makes, summarization calls
//! (recognized by the summarization system prompt) and normal turn calls.

// Integration test files are compiled as their own crate in test mode, the
// "tests outside #[cfg(test)]" restriction lint does not apply.
#![allow(clippy::tests_outside_test_module)]

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use tokio_util::sync::CancellationToken;

use cupel_agent::{
    Agent, AgentEvent, AgentHooks, AgentLoopConfig, AgentMessage, AgentOptions, CompactionConfig,
    CompactionReason, NoHooks, RetryConfig, ToolExecutionMode,
    agent_loop::{agent_event_channel, agent_loop},
    compaction::{
        COMPACTION_MARKER, ELIDED_TOOL_RESULT, SUMMARIZATION_SYSTEM_PROMPT, compact,
        estimate_context_tokens, should_compact,
    },
    types::AgentContext,
};
use cupel_core::{
    event_stream::{AssistantMessageStream, assistant_message_channel},
    options_util,
    provider::{Provider, Registry},
    types::{
        Api, AssistantContent, AssistantMessage, Context, Message, Model, ModelCost, StopReason,
        StreamOptions, TextContent, ToolCall, ToolResultContent, ToolResultMessage, Usage,
        UserContentBody, now_ms,
    },
};

/// Serves summarization requests with a fixed summary, records every turn
/// request's message list. Optionally fails the first N turn requests.
struct CompactionAwareProvider {
    turn_calls: AtomicU32,
    summarization_calls: AtomicU32,
    summarization_max_tokens: Mutex<Vec<Option<u64>>>,
    fail_first_turns: u32,
    turn_error: &'static str,
    fail_summarization: bool,
    truncate_checkpoint: AtomicBool,
    wait_at_checkpoint: Option<Arc<tokio::sync::Notify>>,
    summary_requests: Mutex<Vec<Context>>,
    minimum_turn_output: u64,
    seen_turn_requests: Mutex<Vec<(String, usize)>>,
    seen_turn_messages: Mutex<Vec<Vec<Message>>>,
}

impl CompactionAwareProvider {
    fn new(fail_first_turns: u32, turn_error: &'static str) -> Self {
        Self {
            turn_calls: AtomicU32::new(0),
            summarization_calls: AtomicU32::new(0),
            summarization_max_tokens: Mutex::new(Vec::new()),
            fail_first_turns,
            turn_error,
            fail_summarization: false,
            truncate_checkpoint: AtomicBool::new(false),
            wait_at_checkpoint: None,
            summary_requests: Mutex::new(Vec::new()),
            minimum_turn_output: 0,
            seen_turn_requests: Mutex::new(Vec::new()),
            seen_turn_messages: Mutex::new(Vec::new()),
        }
    }
}

fn assistant(model: &Model, content: Vec<AssistantContent>) -> AssistantMessage {
    AssistantMessage {
        content,
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        response_model: None,
        response_id: None,
        replay_items: None,
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        error_message: None,
        error_kind: None,
        timestamp: now_ms(),
    }
}

impl Provider for CompactionAwareProvider {
    fn api(&self) -> &str {
        "mock"
    }

    fn stream(
        &self,
        model: &Model,
        context: Context,
        options: StreamOptions,
    ) -> AssistantMessageStream {
        let (stream, sink) = assistant_message_channel();
        let _ = sink.start();

        // Summarization requests are recognizable by their system prompt.
        if context.system_prompt.as_deref() == Some(SUMMARIZATION_SYSTEM_PROMPT) {
            self.summarization_calls.fetch_add(1, Ordering::SeqCst);
            self.summarization_max_tokens
                .lock()
                .expect("test mutex")
                .push(options.max_tokens);
            assert!(
                options_util::estimate_context_tokens_unanchored(&context)
                    + options.max_tokens.unwrap()
                    <= model.context_window,
                "checkpoint input must leave room for its capped output"
            );
            self.summary_requests.lock().unwrap().push(context);
            if let Some(ready) = &self.wait_at_checkpoint {
                ready.notify_one();
                let cancel = options.signal.unwrap();
                tokio::spawn(async move {
                    cancel.cancelled().await;
                    drop(sink);
                });
                return stream;
            }
            if self.fail_summarization {
                let message = AssistantMessage {
                    stop_reason: StopReason::Error,
                    error_message: Some("summarization unavailable".into()),
                    ..assistant(model, Vec::new())
                };
                let _ = sink.error(StopReason::Error, message);
                return stream;
            }
            let mut message = assistant(
                model,
                vec![AssistantContent::Text(TextContent::plain(
                    "## Goal\nSummarized history.",
                ))],
            );
            if self.truncate_checkpoint.load(Ordering::SeqCst) {
                message.stop_reason = StopReason::Length;
                message.content = vec![AssistantContent::Text(TextContent::plain(
                    "Partial summary",
                ))];
                message.usage = Usage {
                    input: 400,
                    output: options.max_tokens.unwrap(),
                    cache_read: 17,
                    cache_write: 3,
                    ..Usage::default()
                };
            }
            let _ = sink.done(message.stop_reason, message);
            return stream;
        }

        // A turn request, record what the loop actually sent.
        let margin = options_util::context_safety_tokens(model.context_window);
        let output = options.max_tokens.unwrap();
        assert!(
            output >= self.minimum_turn_output,
            "the reply reserve must stay intact"
        );
        assert!(
            options_util::estimate_context_tokens_unanchored(&context) + output + margin
                <= model.context_window,
            "the rendered turn must leave room for its requested output"
        );
        let first_text = context
            .messages
            .first()
            .and_then(|m| match m {
                Message::User(user) => match &user.content {
                    UserContentBody::Text(text) => Some(text.clone()),
                    UserContentBody::Blocks(_) => None,
                },
                _ => None,
            })
            .unwrap_or_default();
        self.seen_turn_requests
            .lock()
            .expect("test mutex")
            .push((first_text, context.messages.len()));
        self.seen_turn_messages
            .lock()
            .expect("test mutex")
            .push(context.messages.clone());

        let call = self.turn_calls.fetch_add(1, Ordering::SeqCst);
        if call < self.fail_first_turns {
            let message = AssistantMessage {
                stop_reason: StopReason::Error,
                error_message: Some(self.turn_error.to_string()),
                ..assistant(model, Vec::new())
            };
            let _ = sink.error(StopReason::Error, message);
        } else {
            let mut message = assistant(
                model,
                vec![AssistantContent::Text(TextContent::plain("done"))],
            );
            // Anchor later prompts to the request that actually went out.
            message.usage = Usage {
                input: options_util::estimate_context_tokens(&context),
                output: 1,
                total_tokens: options_util::estimate_context_tokens(&context) + 1,
                ..Usage::default()
            };
            let _ = sink.done(StopReason::Stop, message);
        }
        stream
    }
}

fn mock_model(context_window: u64) -> Model {
    Model {
        id: "mock-model".into(),
        name: "Mock".into(),
        api: Api::from("mock"),
        provider: cupel_core::types::Provider::from("mock"),
        base_url: String::new(),
        reasoning: false,
        thinking_level_map: None,
        input: vec![cupel_core::types::InputModality::Text],
        cost: ModelCost::default(),
        context_window,
        max_context_window: None,
        max_tokens: 4096,
        headers: None,
        compat: None,
    }
}

async fn run_with(
    provider: Arc<CompactionAwareProvider>,
    context_window: u64,
    compaction: CompactionConfig,
    old_messages: Vec<AgentMessage>,
) -> Vec<AgentEvent> {
    let mut registry = Registry::new();
    registry.register(provider);

    let config = AgentLoopConfig {
        model: mock_model(context_window),
        thinking_level: None,
        api_key: Some("test".into()),
        session_id: None,
        temperature: None,
        max_tokens: None,
        tool_execution: ToolExecutionMode::Parallel,
        retry: RetryConfig {
            max_retries: 0, // isolate compaction from transient retry
            base_delay_ms: 1,
        },
        compaction,
    };
    let context = AgentContext {
        system_prompt: String::new(),
        messages: old_messages,
        tools: Vec::new(),
    };

    let (mut events, sink) = agent_event_channel();
    let loop_task = tokio::spawn(agent_loop(
        vec![AgentMessage::user_text("current question")],
        context,
        config,
        Arc::new(NoHooks),
        Arc::new(registry),
        CancellationToken::new(),
        sink,
    ));
    let mut collected = Vec::new();
    while let Some(event) = events.next().await {
        collected.push(event);
    }
    loop_task.await.expect("loop task completes");
    collected
}

fn stateful_agent(
    provider: Arc<CompactionAwareProvider>,
    context_window: u64,
    messages: Vec<AgentMessage>,
) -> Agent {
    let mut registry = Registry::new();
    registry.register(provider);
    let mut options = AgentOptions::new(mock_model(context_window), Arc::new(registry));
    options.messages = messages;
    options.compaction = CompactionConfig {
        enabled: true,
        reserve_tokens: 1000,
        keep_recent_tokens: 500,
    };
    options.retry.max_retries = 0;
    Agent::new(options)
}

async fn prompt_agent(agent: &mut Agent, text: &str) -> Vec<AgentEvent> {
    let mut events = agent.prompt_text(text).expect("agent is idle");
    let mut collected = Vec::new();
    while let Some(event) = events.next().await {
        collected.push(event);
    }
    agent.wait_for_idle().await;
    collected
}

/// Reconstruct the effective context from the replacement and later appends.
fn context_after_compaction(events: &[AgentEvent]) -> Vec<AgentMessage> {
    let mut messages = Vec::new();
    for event in events {
        match event {
            AgentEvent::CompactionEnd {
                messages: replacement,
                ..
            } => messages.clone_from(replacement),
            AgentEvent::MessageEnd { message } => messages.push(message.clone()),
            _ => {}
        }
    }
    messages
}

fn compaction_events(events: &[AgentEvent]) -> Vec<(CompactionReason, bool)> {
    let mut out = Vec::new();
    let mut pending: Option<CompactionReason> = None;
    for event in events {
        match event {
            AgentEvent::CompactionStart { reason } => pending = Some(*reason),
            AgentEvent::CompactionEnd { error, .. } => {
                if let Some(reason) = pending.take() {
                    out.push((reason, error.is_none()));
                }
            }
            _ => {}
        }
    }
    out
}

/// ~1000 estimated tokens of filler per message (4000 chars / 4).
fn big_history(count: usize) -> Vec<AgentMessage> {
    (0..count)
        .map(|i| AgentMessage::user_text(format!("message {i}: {}", "x".repeat(4000))))
        .collect()
}

#[tokio::test]
async fn checkpoints_cover_complete_messages_and_stop_when_the_turn_fits() {
    for (window, count, calls) in [(16_000, 16, 1), (3000, 5, 3), (3000, 8, 4)] {
        let provider = Arc::new(CompactionAwareProvider::new(0, ""));
        let history = big_history(count);
        let mut agent = stateful_agent(Arc::clone(&provider), window, history.clone());
        let events = prompt_agent(&mut agent, "current question").await;
        let summaries = provider.summary_requests.lock().unwrap();
        let requests = serde_json::to_string(&*summaries).unwrap();
        let retained = agent.state().messages;
        for original in history {
            let AgentMessage::Llm(Message::User(user)) = &original else {
                panic!("expected a user message")
            };
            let UserContentBody::Text(text) = &user.content else {
                panic!("expected text history")
            };
            assert_eq!(
                requests.matches(text).count() + usize::from(retained.contains(&original)),
                1,
                "{} must be summarized in full or retained verbatim",
                &text[..11]
            );
        }
        assert_eq!(summaries.len(), calls);
        assert_eq!(requests.matches("Summarized history.").count(), calls - 1);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event,
                    AgentEvent::MessageEnd { message: AgentMessage::Metadata { kind, .. } }
                    if kind == cupel_agent::compaction::USAGE_RECORD_KIND
                ))
                .count(),
            calls
        );
        assert_eq!(
            provider.turn_calls.load(Ordering::SeqCst),
            u32::from(count != 8)
        );
    }
}

#[tokio::test]
async fn threshold_compaction_uses_the_selected_routes_expanded_window() {
    let models = cupel_core::catalog::builtin_models();
    for (id, messages, expect_compaction) in [
        ("codex/gpt-6.2-sol", 520, false),
        ("codex/gpt-6.3-astra", 520, false),
        ("codex/gpt-6.3-astra", 880, true),
        ("gpt-6.3-astra", 880, false),
    ] {
        let provider = Arc::new(CompactionAwareProvider::new(0, ""));
        let mut model = models.iter().find(|m| m.id == id).expect(id).clone();
        model.api = Api::from(provider.api());
        let mut agent = stateful_agent(Arc::clone(&provider), 16_000, big_history(messages));
        agent.set_model(model);

        let events = prompt_agent(&mut agent, "current question").await;
        let compactions = compaction_events(&events);
        assert_eq!(!compactions.is_empty(), expect_compaction, "{id}");
        assert!(
            compactions
                .iter()
                .all(|event| *event == (CompactionReason::Threshold, true)),
            "{id}: {compactions:?}"
        );
        let requests = provider.seen_turn_requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "{id}");
        assert_eq!(
            requests[0].0.starts_with(COMPACTION_MARKER),
            expect_compaction,
            "{id}"
        );
        if !expect_compaction {
            assert_eq!(requests[0].1, messages + 1, "{id}: full history retained");
        }
    }
}

#[tokio::test]
async fn threshold_compaction_shrinks_the_request() {
    let provider = Arc::new(CompactionAwareProvider::new(0, ""));
    // Window 3000, reserve capped at 750 → threshold 2250 estimated tokens.
    // Five ~1000 token messages of history is well past that.
    let config = CompactionConfig {
        enabled: true,
        reserve_tokens: 1000,
        keep_recent_tokens: 500,
    };
    let events = run_with(Arc::clone(&provider), 3000, config, big_history(5)).await;

    assert_eq!(
        compaction_events(&events),
        vec![(CompactionReason::Threshold, true); 3]
    );
    // Exactly one turn request, and it was the compacted one, it starts with
    // the summary marker and carries far fewer messages than 5 + prompt.
    let seen = provider.seen_turn_requests.lock().expect("test mutex");
    assert_eq!(seen.len(), 1);
    let (first_text, message_count) = &seen[0];
    assert!(
        first_text.starts_with(COMPACTION_MARKER),
        "request should start with the summary, got: {first_text:.60}"
    );
    assert_eq!(
        *message_count, 4,
        "expected summary, two untouched messages and prompt"
    );
    assert!(matches!(events.last(), Some(AgentEvent::AgentEnd { .. })));
    // Each checkpoint fits one complete history message in this window.
    assert_eq!(provider.summarization_calls.load(Ordering::SeqCst), 3);
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::CompactionEnd { summary: Some(summary), .. } if !summary.is_empty()
    )));
}

#[tokio::test]
async fn default_compaction_fits_a_small_context_window() {
    let provider = Arc::new(CompactionAwareProvider::new(0, ""));
    let events = run_with(
        Arc::clone(&provider),
        4096,
        CompactionConfig::default(),
        big_history(4),
    )
    .await;

    assert_eq!(
        compaction_events(&events),
        vec![(CompactionReason::Threshold, true); 2]
    );
    assert_eq!(provider.summarization_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *provider
            .summarization_max_tokens
            .lock()
            .expect("test mutex"),
        vec![Some(819); 2],
        "summary output is limited to 80% of the 1024-token reserve"
    );
    let seen = provider.seen_turn_requests.lock().expect("test mutex");
    assert_eq!(seen.len(), 1);
    assert!(seen[0].0.starts_with(COMPACTION_MARKER));
    assert_eq!(
        seen[0].1, 4,
        "summary + two recent messages + current question"
    );
}

#[tokio::test]
async fn threshold_without_a_cut_point_emits_no_compaction_events() {
    let provider = Arc::new(CompactionAwareProvider::new(0, ""));
    // Exact usage can exceed the threshold even when all message bodies
    // fit inside the keep window (e.g. a large system prompt/tool schemas).
    let mut previous = assistant(
        &mock_model(4096),
        vec![AssistantContent::Text(TextContent::plain(
            "previous answer",
        ))],
    );
    previous.usage.input = 3900;
    let events = run_with(
        Arc::clone(&provider),
        4096,
        CompactionConfig::default(),
        vec![
            AgentMessage::user_text("previous question"),
            AgentMessage::Llm(Message::Assistant(previous)),
        ],
    )
    .await;

    assert!(events.iter().all(|e| !matches!(
        e,
        AgentEvent::CompactionStart { .. } | AgentEvent::CompactionEnd { .. }
    )));
    assert_eq!(provider.summarization_calls.load(Ordering::SeqCst), 0);
    assert_eq!(provider.turn_calls.load(Ordering::SeqCst), 1);
    let seen = provider.seen_turn_requests.lock().expect("test mutex");
    assert_eq!(seen[0].1, 3, "history stays intact");
}

#[tokio::test]
async fn overflow_without_a_cut_point_emits_no_compaction_events() {
    let provider = Arc::new(CompactionAwareProvider::new(
        1,
        "prompt is too long: 5000 tokens > 4096 maximum",
    ));
    let events = run_with(
        Arc::clone(&provider),
        4096,
        CompactionConfig::default(),
        Vec::new(),
    )
    .await;

    assert!(events.iter().all(|e| !matches!(
        e,
        AgentEvent::CompactionStart { .. } | AgentEvent::CompactionEnd { .. }
    )));
    assert_eq!(provider.summarization_calls.load(Ordering::SeqCst), 0);
    assert_eq!(provider.turn_calls.load(Ordering::SeqCst), 1);
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::MessageEnd { message: AgentMessage::Llm(Message::Assistant(a)) }
            if a.error_message.as_deref() == Some(provider.turn_error)
    )));
}

/// ~1000 estimated tokens of tool result filler per message, prefixed by a
/// user message so the cut point has a boundary to land on.
fn tool_heavy_history(count: usize) -> Vec<AgentMessage> {
    let mut messages = vec![AgentMessage::user_text("please read the files")];
    for i in 0..count {
        messages.push(AgentMessage::Llm(Message::ToolResult(
            cupel_core::types::ToolResultMessage {
                tool_call_id: format!("call_{i}"),
                tool_name: "read".into(),
                content: vec![cupel_core::types::ToolResultContent::Text(
                    TextContent::plain("y".repeat(4000)),
                )],
                details: None,
                is_error: false,
                timestamp: now_ms(),
            },
        )));
    }
    messages
}

#[tokio::test]
async fn tool_heavy_history_compacts_without_a_summarization_call() {
    let provider = Arc::new(CompactionAwareProvider::new(0, ""));
    // Same threshold as above (window 3000, reserve capped at 750), but the
    // bulk is tool output, so the free pruning tier alone must reclaim it.
    let config = CompactionConfig {
        enabled: true,
        reserve_tokens: 1000,
        keep_recent_tokens: 500,
    };
    let events = run_with(Arc::clone(&provider), 3000, config, tool_heavy_history(5)).await;

    // Compaction ran and succeeded...
    assert_eq!(
        compaction_events(&events),
        vec![(CompactionReason::Threshold, true)]
    );
    // ...with zero LLM cost, no summarization request ever hit the provider.
    assert_eq!(provider.summarization_calls.load(Ordering::SeqCst), 0);

    // The turn request kept the full message count. Only bodies were elided,
    // and no summary message was spliced in.
    let seen = provider.seen_turn_requests.lock().expect("test mutex");
    assert_eq!(seen.len(), 1);
    let (first_text, message_count) = &seen[0];
    assert!(
        !first_text.starts_with(COMPACTION_MARKER),
        "no summary should exist on the pruning-only path"
    );
    assert_eq!(*message_count, 7, "1 user + 5 results + new prompt");
    assert!(matches!(events.last(), Some(AgentEvent::AgentEnd { .. })));
}

#[tokio::test]
async fn pruning_invalidates_usage_anchors_in_the_kept_tail() {
    let model = mock_model(16_000);
    let usage = Usage {
        input: 147_000,
        output: 1000,
        cache_read: 1000,
        cache_write: 1000,
        total_tokens: 150_000,
        context_tokens: Some(15_000),
        ..Usage::default()
    };
    let mut old = assistant(&model, Vec::new());
    old.usage = Usage {
        total_tokens: 0,
        context_tokens: None,
        ..usage.clone()
    };
    let mut recent = assistant(
        &model,
        vec![AssistantContent::Text(TextContent::plain("recent answer"))],
    );
    recent.usage = usage;
    let mut messages = tool_heavy_history(13);
    messages.insert(1, AgentMessage::Llm(Message::Assistant(old)));
    messages.push(AgentMessage::user_text("recent question"));
    messages.push(AgentMessage::Llm(Message::Assistant(recent)));
    let mut context = AgentContext {
        system_prompt: "s".repeat(4000),
        messages,
        tools: Vec::new(),
    };
    let config = CompactionConfig::default();
    assert_eq!(estimate_context_tokens(&context), 15_000);
    assert!(should_compact(15_000, model.context_window, &config));

    let AgentMessage::Llm(Message::Assistant(recent)) = context.messages.last_mut().unwrap() else {
        panic!("expected the most recent reply");
    };
    recent.usage.context_tokens = Some(8000);
    let retained_messages = context.messages.len();
    for stop_reason in [StopReason::Error, StopReason::Aborted] {
        let mut failed = assistant(
            &model,
            vec![AssistantContent::Text(TextContent::plain(
                "x".repeat(100_000),
            ))],
        );
        failed.stop_reason = stop_reason;
        failed.usage.context_tokens = Some(100_000);
        context
            .messages
            .push(AgentMessage::Llm(Message::Assistant(failed)));
    }
    assert!(!should_compact(
        estimate_context_tokens(&context),
        model.context_window,
        &config
    ));
    let request = Context {
        system_prompt: Some(context.system_prompt.clone()),
        messages: NoHooks.convert_to_llm(&context.messages).await,
        tools: None,
    };
    assert_eq!(options_util::estimate_context_tokens(&request), 8000);
    context.messages.truncate(retained_messages);
    let AgentMessage::Llm(Message::Assistant(recent)) = context.messages.last_mut().unwrap() else {
        panic!("expected the most recent reply");
    };
    recent.usage.context_tokens = Some(15_000);

    // An empty registry makes any unnecessary summarization call fail.
    let outcome = compact(
        &mut context,
        &Arc::new(Registry::new()),
        &model,
        None,
        &config,
        &CancellationToken::new(),
    )
    .await
    .expect("pruning alone suffices despite the retained usage anchor");

    assert_eq!(outcome.pruned_tool_results, 13);
    assert_eq!(outcome.summarized_messages, 0);
    assert!(outcome.summary.is_none());
    assert_eq!(outcome.tokens_before, 15_000);
    assert!(outcome.tokens_after < outcome.tokens_before);
    assert!(!should_compact(
        outcome.tokens_after,
        model.context_window,
        &config
    ));
    assert_eq!(context.messages.len(), 17, "pruning preserves all messages");
    for message in &context.messages {
        if let AgentMessage::Llm(Message::Assistant(a)) = message {
            assert_eq!(a.usage, Usage::default(), "no older anchor may take over");
        }
    }

    // The first provider request after pruning must use the new estimate
    // too, leaving the full output budget rather than clamping it to 1.
    let request = Context {
        system_prompt: Some(context.system_prompt.clone()),
        messages: NoHooks.convert_to_llm(&context.messages).await,
        tools: None,
    };
    assert_eq!(
        options_util::estimate_context_tokens(&request),
        outcome.tokens_after
    );
    assert_eq!(
        options_util::clamp_max_tokens_to_context(&model, &request, model.max_tokens),
        model.max_tokens
    );
}

#[tokio::test]
async fn summarization_invalidates_usage_anchor_in_the_kept_tail() {
    let model = mock_model(16_000);
    let provider = Arc::new(CompactionAwareProvider::new(0, ""));
    let mut registry = Registry::new();
    registry.register(Arc::<CompactionAwareProvider>::clone(&provider));
    let mut recent = assistant(
        &model,
        vec![AssistantContent::Text(TextContent::plain("recent answer"))],
    );
    recent.usage = Usage {
        input: 14_000,
        output: 1000,
        total_tokens: 15_000,
        ..Usage::default()
    };
    let mut messages = big_history(16);
    messages.push(AgentMessage::user_text("recent question"));
    messages.push(AgentMessage::Llm(Message::Assistant(recent)));
    let mut context = AgentContext {
        system_prompt: String::new(),
        messages,
        tools: Vec::new(),
    };
    let config = CompactionConfig::default();
    let outcome = compact(
        &mut context,
        &Arc::new(registry),
        &model,
        None,
        &config,
        &CancellationToken::new(),
    )
    .await
    .expect("summarization succeeds");

    assert_eq!(provider.summarization_calls.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.pruned_tool_results, 0);
    assert!(outcome.summarized_messages > 0);
    assert!(outcome.summary.is_some());
    assert_eq!(outcome.tokens_before, 15_000);
    assert!(outcome.tokens_after < outcome.tokens_before);
    assert!(!should_compact(
        outcome.tokens_after,
        model.context_window,
        &config
    ));
    let Some(AgentMessage::Llm(Message::Assistant(retained))) = context.messages.last() else {
        panic!("recent assistant message must be retained");
    };
    assert_eq!(retained.usage, Usage::default());
    assert_eq!(
        retained.content,
        vec![AssistantContent::Text(TextContent::plain("recent answer"))]
    );
}

#[tokio::test]
async fn overflow_error_triggers_reactive_compaction_and_recovery() {
    // The provider rejects the first turn request the way Anthropic does.
    let provider = Arc::new(CompactionAwareProvider::new(
        1,
        "prompt is too long: 250000 tokens > 200000 maximum",
    ));
    // Threshold generous enough that proactive compaction does not fire
    // (window 100k), so only the reactive path runs.
    let config = CompactionConfig {
        enabled: true,
        reserve_tokens: 1000,
        keep_recent_tokens: 500,
    };
    let events = run_with(Arc::clone(&provider), 100_000, config, big_history(4)).await;

    assert_eq!(
        compaction_events(&events),
        vec![(CompactionReason::Overflow, true)]
    );
    // Turn 1 failed with overflow, turn 2 (compacted) succeeded.
    assert_eq!(provider.turn_calls.load(Ordering::SeqCst), 2);
    let seen = provider.seen_turn_requests.lock().expect("test mutex");
    assert!(seen[1].0.starts_with(COMPACTION_MARKER));
    // The run recovered, last assistant message is a success.
    let recovered = events.iter().rev().find_map(|e| match e {
        AgentEvent::MessageEnd {
            message: AgentMessage::Llm(Message::Assistant(a)),
        } => Some(a.stop_reason),
        _ => None,
    });
    assert_eq!(recovered, Some(StopReason::Stop));
}

async fn assert_compaction_persists(reason: CompactionReason) {
    let fail_first_turns = u32::from(reason == CompactionReason::Overflow);
    let window = if fail_first_turns == 0 { 3000 } else { 100_000 };
    let provider = Arc::new(CompactionAwareProvider::new(
        fail_first_turns,
        "prompt is too long: 250000 tokens > 200000 maximum",
    ));
    let mut agent = stateful_agent(Arc::clone(&provider), window, big_history(5));
    let first = prompt_agent(&mut agent, "current question").await;
    let checkpoints = if reason == CompactionReason::Threshold {
        3
    } else {
        1
    };
    assert_eq!(
        compaction_events(&first),
        vec![(reason, true); checkpoints],
        "first prompt must compact for the expected reason"
    );

    let retained = agent.state().messages;
    assert_eq!(
        retained,
        context_after_compaction(&first),
        "state must apply the replacement before later message appends"
    );
    assert!(
        retained
            .iter()
            .filter(|m| matches!(m, AgentMessage::Llm(_)))
            .count()
            < 7,
        "old history must be replaced, not appended"
    );
    assert!(
        matches!(
            &retained[0],
            AgentMessage::Llm(Message::User(user))
                if matches!(&user.content, UserContentBody::Text(text) if text.starts_with(COMPACTION_MARKER))
        ),
        "retained history must start with the summary"
    );
    // Legacy summary prose is a context replacement. Only its usage is
    // recorded, alongside the prompt, original responses and overflow errors.
    assert_eq!(
        first
            .iter()
            .filter(|e| matches!(e, AgentEvent::MessageEnd { .. }))
            .count(),
        2 + checkpoints + fail_first_turns as usize,
        "recording events must contain one usage record per checkpoint"
    );

    let second = prompt_agent(&mut agent, "next question").await;
    assert!(
        compaction_events(&second).is_empty(),
        "next prompt must not compact the same history again"
    );
    assert_eq!(
        provider.summarization_calls.load(Ordering::SeqCst),
        checkpoints as u32,
        "no repeated summarization on the second prompt"
    );
    assert_eq!(
        provider.turn_calls.load(Ordering::SeqCst),
        2 + fail_first_turns,
        "only the first prompt may need an overflow retry"
    );
    let expected = NoHooks.convert_to_llm(&retained).await;
    let seen = provider.seen_turn_messages.lock().expect("test mutex");
    let request = seen.last().expect("second prompt request");
    assert_eq!(
        &request[..expected.len()],
        expected.as_slice(),
        "next request must replay the compacted state"
    );
    assert_eq!(
        request.len(),
        expected.len() + 1,
        "only the new prompt is added"
    );
}

/// A resumed transcript keeps every message, but its newest reply reports the
/// usage of the compacted request the original run sent. That number must not
/// hide the reloaded history, the first prompt estimates from content and
/// compacts, and the reply it gets makes usage trustworthy again.
#[tokio::test]
async fn seeded_history_does_not_trust_usage_it_did_not_observe() {
    let provider = Arc::new(CompactionAwareProvider::new(0, ""));
    // Leave room for the follow-up alongside two retained history messages.
    let model = mock_model(3200);
    let mut history = big_history(5);
    let mut reply = assistant(
        &model,
        vec![AssistantContent::Text(TextContent::plain("done"))],
    );
    // Window 3200, threshold 2400, five ~1000 token messages exceed it, but
    // this anchor from a compacted request says the context held 200 tokens.
    reply.usage.input = 200;
    reply.usage.total_tokens = 20_000;
    reply.usage.context_tokens = Some(200);
    history.push(AgentMessage::Llm(Message::Assistant(reply)));
    let mut agent = stateful_agent(Arc::clone(&provider), model.context_window, history);

    let first = prompt_agent(&mut agent, "next question").await;
    assert_eq!(
        compaction_events(&first),
        vec![(CompactionReason::Threshold, true); 3],
        "the reloaded history must be estimated from its content"
    );

    // The reply to the compacted request reports the real size again.
    let second = prompt_agent(&mut agent, "and then?").await;
    assert!(compaction_events(&second).is_empty());
    assert_eq!(provider.summarization_calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn compaction_persists_in_state_and_the_next_prompt() {
    for reason in [CompactionReason::Threshold, CompactionReason::Overflow] {
        assert_compaction_persists(reason).await;
    }
}

#[tokio::test]
async fn pruning_persists_even_when_summarization_fails() {
    for fail_summarization in [false, true] {
        let mut provider = CompactionAwareProvider::new(0, "");
        provider.fail_summarization = fail_summarization;
        let provider = Arc::new(provider);
        let mut history = tool_heavy_history(5);
        if fail_summarization {
            // Pruning alone cannot remove this user text bulk, so the
            // summarization tier runs and fails after the tool bodies changed.
            history.splice(..0, big_history(5));
        }
        let mut agent = stateful_agent(Arc::clone(&provider), 3000, history);
        let first = prompt_agent(&mut agent, "current question").await;
        assert_eq!(
            compaction_events(&first),
            vec![(CompactionReason::Threshold, !fail_summarization)]
        );
        let retained = agent.state().messages;
        assert_eq!(retained, context_after_compaction(&first));
        let results: Vec<_> = retained
            .iter()
            .filter_map(|message| match message {
                AgentMessage::Llm(Message::ToolResult(result)) => Some(result),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 5);
        for result in results {
            assert_eq!(
                result.content,
                vec![cupel_core::types::ToolResultContent::Text(
                    TextContent::plain(ELIDED_TOOL_RESULT)
                )]
            );
        }
        assert_eq!(
            provider.summarization_calls.load(Ordering::SeqCst),
            u32::from(fail_summarization)
        );

        let next = prompt_agent(&mut agent, "next question").await;
        let expected = NoHooks.convert_to_llm(&retained).await;
        let seen = provider.seen_turn_messages.lock().expect("test mutex");
        if fail_summarization {
            assert!(seen.is_empty(), "an oversized request must not be sent");
            assert!(next.iter().any(|event| matches!(event,
                AgentEvent::MessageEnd { message: AgentMessage::Llm(Message::Assistant(reply)) }
                if reply.error_message.as_deref().is_some_and(|error| error.contains("context limit:"))
            )));
        } else {
            let request = seen.last().expect("second prompt request");
            assert_eq!(&request[..expected.len()], expected.as_slice());
        }
    }
}

struct SavedSession;

#[async_trait::async_trait]
impl AgentHooks for SavedSession {
    fn refold_checkout(&self) -> Option<&str> {
        Some("/checkout")
    }

    async fn request_messages(&self) -> Vec<AgentMessage> {
        vec![AgentMessage::user_text(
            "REQUEST_ONLY: use the existing naming convention",
        )]
    }
}

fn saved_reads(model: &Model, label: &str) -> Vec<AgentMessage> {
    let mut history = Vec::new();
    for (revision, text) in [
        ("old", label.repeat(9_000)),
        ("fresh", format!("current {label}")),
    ] {
        let id = format!("{label}-{revision}");
        let mut reply = assistant(
            model,
            vec![AssistantContent::ToolCall(ToolCall {
                id: id.clone(),
                name: "read".into(),
                arguments: serde_json::json!({"path":label}),
                thought_signature: None,
            })],
        );
        reply.stop_reason = StopReason::ToolUse;
        history.push(AgentMessage::Llm(Message::Assistant(reply)));
        history.push(AgentMessage::Llm(Message::ToolResult(ToolResultMessage {
            tool_call_id: id, tool_name: "read".into(), is_error: false, timestamp: now_ms(),
            content: vec![ToolResultContent::Text(TextContent::plain(format!("[Observation: {revision}]\n\n{text}")))],
            details: Some(serde_json::json!({"checkout":"/checkout", "path":label, "observation":revision, "revision":revision})),
        })));
    }
    history.push(AgentMessage::Llm(Message::Assistant(assistant(
        model,
        vec![AssistantContent::Text(TextContent::plain("recent reply"))],
    ))));
    history
}

fn saved_agent(provider: Arc<CompactionAwareProvider>, system: String) -> Agent {
    let mut registry = Registry::new();
    registry.register(provider);
    let model = mock_model(4096);
    let mut options = AgentOptions::new(model.clone(), Arc::new(registry));
    options.system_prompt = system;
    options.hooks = Arc::new(SavedSession);
    options.messages = vec![AgentMessage::user_text(
        "PROTECTED: do not modify the source",
    )];
    options.messages.extend(saved_reads(&model, "first-giant"));
    Agent::new(options)
}

#[tokio::test]
async fn saved_checkpoint_prioritizes_large_reads_over_a_full_batch_of_small_ones() {
    let provider = Arc::new(CompactionAwareProvider::new(0, ""));
    let model = mock_model(4096);
    let mut registry = Registry::new();
    registry.register(Arc::clone(&provider) as Arc<dyn Provider>);
    let mut options = AgentOptions::new(model.clone(), Arc::new(registry));
    options.hooks = Arc::new(SavedSession);
    for i in 0..5 {
        let mut batch = saved_reads(&model, "file");
        let AgentMessage::Llm(Message::ToolResult(result)) = &mut batch[1] else {
            panic!("expected a read result")
        };
        result.content = vec![ToolResultContent::Text(TextContent::plain(format!(
            "[Observation: old]\n\nrow {i}"
        )))];
        options.messages.extend(batch.drain(..2));
    }
    options.messages.extend(saved_reads(&model, "file"));
    let mut agent = Agent::new(options);
    let events = prompt_agent(&mut agent, "Continue").await;
    assert_eq!(
        compaction_events(&events),
        [(CompactionReason::Threshold, true)]
    );
    assert_eq!(provider.summarization_calls.load(Ordering::SeqCst), 1);
    let turns = provider.seen_turn_messages.lock().unwrap();
    assert_eq!(turns.len(), 1);
    let sent = serde_json::to_string(&turns[0]).unwrap();
    assert!(sent.contains("current file") && !sent.contains(&"file".repeat(200)));
}

#[tokio::test]
async fn checkpoint_bounds_giant_turns_and_only_sends_new_coverage() {
    let provider = Arc::new(CompactionAwareProvider::new(0, ""));
    let mut agent = saved_agent(Arc::clone(&provider), "Fixed prompt".into());
    for (index, label) in ["first-giant", "second-giant"].into_iter().enumerate() {
        if index != 0 {
            for record in saved_reads(&mock_model(4096), label) {
                agent.push_message(record);
            }
        }
        let events = prompt_agent(&mut agent, "Keep working on the assignment").await;
        assert_eq!(
            compaction_events(&events),
            [(CompactionReason::Threshold, true)]
        );
        let summaries = provider.summary_requests.lock().unwrap();
        assert_eq!(summaries.len(), index + 1);
        let prompt = serde_json::to_string(&summaries[index].messages).unwrap();
        assert!(
            prompt.contains(label)
                && !prompt.contains("PROTECTED:")
                && !prompt.contains("REQUEST_ONLY:")
        );
        assert!(
            !prompt.contains(&label.repeat(200)),
            "oversized source must be excerpted"
        );
        assert_eq!(prompt.matches("Summarized history.").count(), index);
        if index != 0 {
            assert!(
                !prompt.contains("first-giant"),
                "previously covered text must not be sent again"
            );
        }
        let requests = provider.seen_turn_messages.lock().unwrap();
        let model_request = serde_json::to_string(&requests[index]).unwrap();
        assert!(model_request.contains("PROTECTED:") && model_request.contains("REQUEST_ONLY:"));
        assert!(
            model_request.contains(&format!("current {label}"))
                && model_request.contains("recent reply")
        );
    }
}

#[tokio::test]
async fn fixed_prompt_over_limit_never_dispatches_even_a_checkpoint() {
    let provider = Arc::new(CompactionAwareProvider::new(0, ""));
    let mut agent = saved_agent(Arc::clone(&provider), "fixed system prompt ".repeat(4_000));
    let events = prompt_agent(&mut agent, "Start").await;
    assert!(events.iter().any(|event| matches!(event,
        AgentEvent::MessageEnd { message: AgentMessage::Llm(Message::Assistant(reply)) }
        if reply.error_message.as_deref().is_some_and(|error| error.contains("system and tool-schema tokens") && error.contains("protected conversation"))
    )));
    assert_eq!(provider.summarization_calls.load(Ordering::SeqCst), 0);
    assert_eq!(provider.turn_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn truncated_checkpoint_keeps_the_prior_projection_and_reports_usage() {
    let provider = Arc::new(CompactionAwareProvider::new(0, ""));
    let mut agent = saved_agent(Arc::clone(&provider), "Fixed prompt".into());
    prompt_agent(&mut agent, "Start").await;
    for record in saved_reads(&mock_model(4096), "second-giant") {
        agent.push_message(record);
    }
    let prior = agent.state().messages;
    provider.truncate_checkpoint.store(true, Ordering::SeqCst);
    let events = prompt_agent(&mut agent, "Continue").await;
    assert_eq!(
        compaction_events(&events),
        [(CompactionReason::Threshold, false)]
    );
    assert!(events.iter().any(|event| matches!(event,
        AgentEvent::CompactionEnd { summary: None, usage: Some(usage), tokens_before, tokens_after, messages, .. }
        if usage.input == 400 && usage.output == 819 && usage.cache_read == 17
            && usage.cache_write == 3 && tokens_before == tokens_after && messages.starts_with(&prior)
    )));
    assert_eq!(
        provider.turn_calls.load(Ordering::SeqCst),
        1,
        "only the initial fitting turn was dispatched"
    );
}

#[tokio::test]
async fn optional_labels_do_not_block_ten_latest_reads_that_fit() {
    for distinct_paths in [true, false] {
        // All distinct paths protects every read. With one path, older
        // revisions are eligible for labels but the labels must be optional.
        let provider = Arc::new(CompactionAwareProvider {
            minimum_turn_output: 1024,
            ..CompactionAwareProvider::new(0, "")
        });
        let model = mock_model(4096);
        let mut registry = Registry::new();
        registry.register(Arc::<CompactionAwareProvider>::clone(&provider));
        let mut options = AgentOptions::new(model.clone(), Arc::new(registry));
        options.hooks = Arc::new(SavedSession);
        let mut reads = Vec::new();
        for i in 0..10 {
            let label = format!("latest-{i}");
            let mut batch = saved_reads(&model, &label);
            let AgentMessage::Llm(Message::ToolResult(result)) = &mut batch[1] else {
                panic!("expected a read result");
            };
            let path = if distinct_paths {
                label.as_str()
            } else {
                "one-file"
            };
            result.details = Some(
                serde_json::json!({"checkout":"/checkout", "path":path, "observation":label, "revision":label}),
            );
            result.content = vec![ToolResultContent::Text(TextContent::plain(format!(
                "[Observation: {label}]\n\n{}",
                "x".repeat(980)
            )))];
            reads.push(result.clone());
            options.messages.extend(batch.drain(..2));
        }
        let mut agent = Agent::new(options);
        let events = prompt_agent(&mut agent, "Continue").await;
        assert!(compaction_events(&events).is_empty());
        let requests = provider.seen_turn_messages.lock().unwrap();
        let [request] = requests.as_slice() else {
            panic!("one fitting request must be dispatched: {events:?}")
        };
        let results: Vec<_> = request
            .iter()
            .filter_map(|message| match message {
                Message::ToolResult(result) => Some(result.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            results, reads,
            "records stay verbatim, without references or labels"
        );
    }
}

#[tokio::test]
async fn cancelled_checkpoint_leaves_coverage_and_never_dispatches_a_turn() {
    let ready = Arc::new(tokio::sync::Notify::new());
    let mut provider = CompactionAwareProvider::new(0, "");
    provider.wait_at_checkpoint = Some(Arc::clone(&ready));
    let provider = Arc::new(provider);
    let mut agent = saved_agent(Arc::clone(&provider), "Fixed prompt".into());
    let original = agent.state().messages;
    let mut events = agent.prompt_text("Start").unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), ready.notified())
        .await
        .unwrap();
    agent.abort();
    let mut done = Vec::new();
    while let Some(event) = events.next().await {
        done.push(event);
    }
    agent.wait_for_idle().await;
    assert_eq!(
        compaction_events(&done),
        [(CompactionReason::Threshold, false)]
    );
    assert_eq!(&agent.state().messages[..original.len()], &original);
    assert_eq!(provider.turn_calls.load(Ordering::SeqCst), 0);
}
