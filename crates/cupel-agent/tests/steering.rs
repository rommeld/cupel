//! Steering against a scripted provider, a message steered in while the
//! model streams cuts that reply short, one steered in while a tool runs
//! waits for the tool and interrupts nothing.

// Integration test files under tests/ are compiled as their own crate and
// only ever built in test mode, so the "tests outside #[cfg(test)]"
// restriction lint does not apply here.
#![allow(clippy::tests_outside_test_module)]

use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use cupel_agent::{
    Agent, AgentEvent, AgentMessage, AgentOptions,
    agent::Delivery,
    types::{AgentTool, AgentToolResult, ToolError, ToolUpdateFn},
};
use cupel_core::{
    event_stream::{AssistantMessageStream, assistant_message_channel},
    provider::{Provider, Registry},
    types::{
        Api, AssistantContent, AssistantMessage, Context, Message, Model, ModelCost, StopReason,
        StreamOptions, TextContent, ToolCall, Usage, UserContentBody, now_ms,
    },
};

/// What the provider does on one call.
#[derive(Clone, Copy)]
enum Reply {
    Streaming(StopReason),
    Stop,
    Retry,
    Stalled,
    Tool,
}

/// A provider that plays one scripted reply per call and records every
/// context it was sent.
struct ScriptedProvider {
    replies: Mutex<Vec<Reply>>,
    contexts: Arc<Mutex<Vec<Context>>>,
    resume: Arc<Notify>,
}

fn message(model: &Model, content: Vec<AssistantContent>, stop: StopReason) -> AssistantMessage {
    AssistantMessage {
        content,
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        response_model: None,
        response_id: None,
        replay_items: None,
        usage: Usage::default(),
        stop_reason: stop,
        error_message: (stop == StopReason::Aborted).then(|| "request was aborted".to_string()),
        error_kind: None,
        timestamp: now_ms(),
    }
}

impl Provider for ScriptedProvider {
    fn api(&self) -> &str {
        "mock"
    }

    fn stream(
        &self,
        model: &Model,
        context: Context,
        options: StreamOptions,
    ) -> AssistantMessageStream {
        self.contexts.lock().unwrap().push(context);
        let reply = self.replies.lock().unwrap().remove(0);
        let (stream, sink) = assistant_message_channel();
        let model = model.clone();
        let signal = options.signal.unwrap_or_default();
        let resume = Arc::clone(&self.resume);
        tokio::spawn(async move {
            let _ = sink.start();
            if let Reply::Streaming(_) = reply {
                let _ = sink.text_delta(0, "first word".into());
                tokio::select! {
                    () = signal.cancelled() => {
                        let aborted = message(&model, vec![], StopReason::Aborted);
                        let _ = sink.error(StopReason::Aborted, aborted);
                        return;
                    }
                    () = resume.notified() => {}
                }
            }
            match reply {
                Reply::Stalled => {
                    let _ = sink.text_delta(0, "first word".into());
                    core::future::pending::<()>().await;
                }
                Reply::Tool | Reply::Streaming(StopReason::ToolUse) => {
                    let call = AssistantContent::ToolCall(ToolCall {
                        thought_signature: None,
                        id: "call_1".into(),
                        name: "wait".into(),
                        arguments: serde_json::json!({}),
                    });
                    let done = message(&model, vec![call], StopReason::ToolUse);
                    let _ = sink.done(StopReason::ToolUse, done);
                }
                Reply::Retry => {
                    let mut error = message(&model, vec![], StopReason::Error);
                    error.error_kind = Some(cupel_core::types::ErrorKind::Transport);
                    let _ = sink.error(StopReason::Error, error);
                }
                Reply::Stop | Reply::Streaming(_) => {
                    let content = vec![AssistantContent::Text(TextContent::plain(
                        "first word and last",
                    ))];
                    let _ = sink.done(StopReason::Stop, message(&model, content, StopReason::Stop));
                }
            }
        });
        stream
    }
}

struct WaitTool(Arc<Notify>);

#[async_trait::async_trait]
impl AgentTool for WaitTool {
    fn name(&self) -> &str {
        "wait"
    }
    fn description(&self) -> &str {
        "wait"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(
        &self,
        _tool_call_id: &str,
        _args: serde_json::Value,
        cancel: CancellationToken,
        _on_update: Option<ToolUpdateFn>,
    ) -> Result<AgentToolResult, ToolError> {
        tokio::select! {
            () = cancel.cancelled() => Ok(AgentToolResult::text("cancelled")),
            () = self.0.notified() => {
                Ok(AgentToolResult::text("finished"))
            }
        }
    }
}

fn mock_model() -> Model {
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
        context_window: 100_000,
        max_context_window: None,
        max_tokens: 4096,
        headers: None,
        compat: None,
    }
}

/// An agent on the scripted provider, plus the contexts it will record.
fn agent_with(replies: Vec<Reply>) -> (Agent, Arc<Mutex<Vec<Context>>>, Arc<Notify>) {
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let resume = Arc::new(Notify::new());
    let mut registry = Registry::new();
    registry.register(Arc::new(ScriptedProvider {
        replies: Mutex::new(replies),
        contexts: Arc::clone(&contexts),
        resume: Arc::clone(&resume),
    }));
    let mut options = AgentOptions::new(mock_model(), Arc::new(registry));
    options.api_key = Some("test".into());
    options.tools = vec![Arc::new(WaitTool(Arc::clone(&resume)))];
    (Agent::new(options), contexts, resume)
}

/// One short line per message, for readable assertions.
fn describe(message: &Message) -> String {
    match message {
        Message::User(user) => match &user.content {
            UserContentBody::Text(text) => format!("user:{text}"),
            UserContentBody::Blocks(_) => "user:(blocks)".to_string(),
        },
        Message::Assistant(assistant) => format!("assistant:{:?}", assistant.stop_reason),
        Message::ToolResult(result) => format!("tool:{:?}", result.content),
    }
}

#[tokio::test]
async fn steering_cuts_a_streaming_reply_short() {
    let (mut agent, contexts, _) =
        agent_with(vec![Reply::Streaming(StopReason::Stop), Reply::Stop]);
    let mut events = agent.prompt_text("build it").expect("not busy");

    let mut ended = Vec::new();
    let mut agent_ends = 0;
    let mut steered = false;
    while let Some(event) = events.next().await {
        match event {
            // The first word proves the reply is streaming, steer now.
            AgentEvent::MessageUpdate { .. } if !steered => {
                agent.steer_next(AgentMessage::user_text("keep the tests"));
                agent.steer(AgentMessage::user_text("use the other file"));
                steered = true;
            }
            AgentEvent::MessageEnd {
                message: AgentMessage::Llm(message),
            } => ended.push(describe(&message)),
            AgentEvent::AgentEnd { .. } => agent_ends += 1,
            _ => {}
        }
    }
    agent.wait_for_idle().await;

    assert_eq!(
        ended,
        [
            "user:build it",
            "assistant:Aborted",
            "user:keep the tests",
            "user:use the other file",
            "assistant:Stop",
        ]
    );
    assert_eq!(agent_ends, 1, "steering continues the run");
    let sent = contexts.lock().unwrap();
    assert_eq!(sent.len(), 2);
    let messages = &sent[1].messages;
    assert_eq!(
        messages[messages.len() - 2..]
            .iter()
            .map(describe)
            .collect::<Vec<_>>(),
        ["user:keep the tests", "user:use the other file"]
    );
    assert!(agent.take_steering().is_empty(), "queue drained");
}

#[tokio::test]
async fn steering_waits_for_a_running_tool_and_interrupts_nothing() {
    let (mut agent, contexts, resume) = agent_with(vec![Reply::Tool, Reply::Stop, Reply::Stop]);
    let mut events = agent.prompt_text("build it").expect("not busy");

    let mut ended = Vec::new();
    while let Some(event) = events.next().await {
        match event {
            AgentEvent::ToolExecutionStart { .. } => {
                agent.follow_up(AgentMessage::user_text("later"));
                agent.steer_next(AgentMessage::user_text("check empty input"));
                agent.steer(AgentMessage::user_text("also add a test"));
                resume.notify_one();
            }
            AgentEvent::MessageEnd {
                message: AgentMessage::Llm(message),
            } => ended.push(describe(&message)),
            _ => {}
        }
    }
    agent.wait_for_idle().await;

    // The tool ran to the end, the steering message followed its result,
    // and the next reply finished, the signal left behind by `steer` did
    // not cut it short once its message was delivered.
    assert_eq!(
        ended,
        [
            "user:build it",
            "assistant:ToolUse",
            r#"tool:[Text(TextContent { text: "finished", text_signature: None })]"#,
            "user:check empty input",
            "user:also add a test",
            "assistant:Stop",
            "user:later",
            "assistant:Stop",
        ]
    );
    let sent = contexts.lock().unwrap();
    assert_eq!(sent.len(), 3);
    for (request, length) in [(&sent[1], 5), (&sent[2], 7)] {
        assert_eq!(
            request.messages.iter().map(describe).collect::<Vec<_>>(),
            ended[..length]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn abort_bounds_the_wait_for_a_stalled_provider() {
    let (mut agent, contexts, _) = agent_with(vec![Reply::Stalled]);
    let mut events = agent.prompt_text("build it").unwrap();
    while let Some(event) = events.next().await {
        if matches!(event, AgentEvent::MessageUpdate { .. }) {
            break;
        }
    }
    let start = tokio::time::Instant::now();
    agent.abort();
    tokio::time::timeout(std::time::Duration::from_secs(2), agent.wait_for_idle())
        .await
        .expect("provider held the run open after abort");
    assert_eq!(start.elapsed(), std::time::Duration::from_secs(1));
    assert_eq!(contexts.lock().unwrap().len(), 1);
    let remaining = events.collect::<Vec<_>>().await;
    assert!(matches!(remaining.as_slice(), [
        AgentEvent::MessageEnd { message: AgentMessage::Llm(Message::Assistant(reply)) },
        AgentEvent::TurnEnd { tool_results, .. },
        AgentEvent::AgentEnd { .. },
    ] if reply.stop_reason == StopReason::Aborted && tool_results.is_empty()));
}

#[tokio::test]
async fn abort_still_ends_a_steered_run() {
    let (mut agent, contexts, _) =
        agent_with(vec![Reply::Streaming(StopReason::Stop), Reply::Stop]);
    let mut events = agent.prompt_text("build it").expect("not busy");

    let mut ended = Vec::new();
    let mut steered = false;
    while let Some(event) = events.next().await {
        match event {
            // Steer and abort at the same moment, abort wins.
            AgentEvent::MessageUpdate { .. } if !steered => {
                agent.steer(AgentMessage::user_text("use the other file"));
                agent.abort();
                steered = true;
            }
            AgentEvent::MessageEnd {
                message: AgentMessage::Llm(message),
            } => ended.push(describe(&message)),
            _ => {}
        }
    }
    agent.wait_for_idle().await;

    assert_eq!(ended, ["user:build it", "assistant:Aborted"]);
    assert_eq!(contexts.lock().unwrap().len(), 1, "no second request");
    // The run never took the message. A frontend hands it back to the user.
    assert_eq!(agent.take_steering().len(), 1);
}

#[tokio::test]
async fn clarification_timing_across_modes() {
    for (mode, requests, cancelled, first_seen, tools) in [
        (Delivery::Steer, 2, 1, 2, 0),
        (Delivery::SteerNext, 2, 0, 2, 1),
        (Delivery::Queue, 3, 0, 3, 1),
    ] {
        let (mut agent, contexts, resume) = agent_with(vec![
            Reply::Streaming(StopReason::ToolUse),
            Reply::Stop,
            Reply::Stop,
        ]);
        let mut events = agent.prompt_text("build it").unwrap();
        let mut aborted = 0;
        let mut executed = 0;
        let mut interruptions = 0;
        while let Some(event) = events.next().await {
            match event {
                AgentEvent::MessageUpdate { .. } => {
                    agent.enqueue(AgentMessage::user_text("Also test empty input"), mode);
                    if mode != Delivery::Steer {
                        resume.notify_one();
                    }
                }
                AgentEvent::ToolExecutionStart { .. } => {
                    executed += 1;
                    resume.notify_one();
                }
                AgentEvent::SteeringInterrupted => interruptions += 1,
                AgentEvent::MessageEnd {
                    message: AgentMessage::Llm(Message::Assistant(reply)),
                } if reply.stop_reason == StopReason::Aborted => aborted += 1,
                _ => {}
            }
        }
        agent.wait_for_idle().await;
        let sent = contexts.lock().unwrap();
        assert_eq!(
            (sent.len(), aborted, interruptions, executed),
            (requests, cancelled, cancelled, tools),
            "{mode:?}"
        );
        for (index, request) in sent.iter().enumerate() {
            let messages: Vec<_> = request.messages.iter().map(describe).collect();
            assert_eq!(messages[0], "user:build it");
            assert_eq!(
                messages
                    .iter()
                    .filter(|s| *s == "user:Also test empty input")
                    .count(),
                usize::from(index + 1 >= first_seen),
                "{mode:?}: {messages:?}"
            );
            if mode == Delivery::SteerNext && index == 1 {
                assert_eq!(messages.len(), 4);
                assert_eq!(messages[1], "assistant:ToolUse");
                assert!(messages[2].contains("finished"));
                assert_eq!(messages[3], "user:Also test empty input");
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn steer_next_extends_a_final_reply_or_joins_a_retry_once() {
    for reply in [Reply::Streaming(StopReason::Stop), Reply::Retry] {
        let (mut agent, contexts, resume) = agent_with(vec![reply, Reply::Stop]);
        let mut events = agent.prompt_text("build it").unwrap();
        while let Some(event) = events.next().await {
            if matches!(
                event,
                AgentEvent::MessageUpdate { .. } | AgentEvent::AutoRetry { .. }
            ) {
                agent.steer_next(AgentMessage::user_text("clarify"));
                resume.notify_one();
            }
            assert!(!matches!(event, AgentEvent::SteeringInterrupted));
        }
        agent.wait_for_idle().await;
        let sent = contexts.lock().unwrap();
        assert_eq!(sent.len(), 2);
        let next: Vec<_> = sent[1].messages.iter().map(describe).collect();
        assert_eq!(next.last().unwrap(), "user:clarify");
        assert_eq!(next.iter().filter(|s| *s == "user:clarify").count(), 1);
        if matches!(reply, Reply::Streaming(_)) {
            assert_eq!(next, ["user:build it", "assistant:Stop", "user:clarify"]);
        }
    }
}

#[tokio::test]
async fn steering_during_credential_lookup_reaches_the_tool_result_request() {
    #[derive(Default)]
    struct Credentials {
        calls: std::sync::atomic::AtomicUsize,
        checking: Notify,
        resume: Notify,
    }
    #[async_trait::async_trait]
    impl cupel_agent::AgentHooks for Credentials {
        async fn api_key(&self, _: &str) -> Option<String> {
            if self
                .calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                == 1
            {
                self.checking.notify_one();
                self.resume.notified().await;
            }
            None
        }
    }
    let (mut agent, contexts, tool) = agent_with(vec![Reply::Tool, Reply::Stop, Reply::Stop]);
    let gate = Arc::new(Credentials::default());
    agent.set_hooks(Arc::clone(&gate) as Arc<dyn cupel_agent::AgentHooks>);
    let events = agent.prompt_text("build it").unwrap();
    tool.notify_one();
    gate.checking.notified().await;
    agent.steer_next(AgentMessage::user_text("clarify"));
    gate.resume.notify_one();
    let events = events.collect::<Vec<_>>().await;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::SteeringInterrupted))
    );
    let sent = contexts.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent[1].messages.iter().map(describe).collect::<Vec<_>>(),
        [
            "user:build it",
            "assistant:ToolUse",
            r#"tool:[Text(TextContent { text: "finished", text_signature: None })]"#,
            "user:clarify",
        ]
    );
}

#[tokio::test]
async fn steering_wins_at_the_final_follow_up_check() {
    #[derive(Default)]
    struct FinalCheck {
        checking: Notify,
        resume: Notify,
    }
    #[async_trait::async_trait]
    impl cupel_agent::AgentHooks for FinalCheck {
        async fn follow_up_messages(&self) -> Vec<AgentMessage> {
            self.checking.notify_one();
            self.resume.notified().await;
            vec![]
        }
    }
    let (mut agent, contexts, _) = agent_with(vec![Reply::Stop, Reply::Stop, Reply::Stop]);
    let gate = Arc::new(FinalCheck::default());
    agent.set_hooks(Arc::clone(&gate) as Arc<dyn cupel_agent::AgentHooks>);
    agent.follow_up(AgentMessage::user_text("later"));
    let mut events = agent.prompt_text("build it").unwrap();
    gate.checking.notified().await;
    agent.steer_next(AgentMessage::user_text("clarify"));
    gate.resume.notify_one();
    loop {
        tokio::select! {
            () = gate.checking.notified() => gate.resume.notify_one(),
            event = events.next() => if event.is_none() { break; },
        }
    }
    let sent = contexts.lock().unwrap();
    assert_eq!(sent.len(), 3);
    assert_eq!(describe(sent[1].messages.last().unwrap()), "user:clarify");
    assert_eq!(describe(sent[2].messages.last().unwrap()), "user:later");
}

#[tokio::test]
async fn reset_does_not_send_pending_input_to_an_unrelated_task() {
    let (mut agent, contexts, _) = agent_with(vec![Reply::Stop, Reply::Stop]);
    agent.steer(AgentMessage::user_text("old steer"));
    agent.steer_next(AgentMessage::user_text("old clarification"));
    agent.follow_up(AgentMessage::user_text("old task"));
    agent.reset();
    let _ = agent
        .prompt_text("new task")
        .unwrap()
        .collect::<Vec<_>>()
        .await;
    let sent = contexts.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].messages.iter().map(describe).collect::<Vec<_>>(),
        ["user:new task"]
    );
}
