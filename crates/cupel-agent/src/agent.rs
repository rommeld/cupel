//! Stateful wrapper around the low level agent loop.
//!
//! Concurrency model, the run executes on a spawned Tokio task, so
//! everything the run touches lives behind `Arc`s. State sits in
//! `Arc<Mutex<...>>` with short lock scopes, the queues likewise. `prompt`
//! hands back an [`AgentEventStream`]. The caller consumes events at its
//! own pace while the internal forwarder keeps [`AgentState`] up to date.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use cupel_core::{
    provider::Registry,
    types::{Message, Model, StopReason, ThinkingLevel},
};

use crate::agent_loop::{AgentEventSink, AgentEventStream, agent_event_channel, run_with_input};
use crate::types::{
    AgentContext, AgentEvent, AgentHooks, AgentLoopConfig, AgentMessage, AgentTool, NoHooks,
    RetryConfig, ToolExecutionMode,
};

/// Snapshot of the agent's public state. Cheap to clone except `messages`.
#[derive(Clone)]
pub struct AgentState {
    pub system_prompt: String,
    pub model: Model,
    pub thinking_level: Option<ThinkingLevel>,
    pub messages: Vec<AgentMessage>,
    pub is_streaming: bool,
    pub pending_tool_calls: HashSet<String>,
    pub error_message: Option<String>,
}

pub struct AgentOptions {
    pub system_prompt: String,
    pub model: Model,
    pub thinking_level: Option<ThinkingLevel>,
    pub tools: Vec<Arc<dyn AgentTool>>,
    pub hooks: Arc<dyn AgentHooks>,
    pub registry: Arc<Registry>,
    pub api_key: Option<String>,
    pub session_id: Option<String>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub tool_execution: ToolExecutionMode,
    pub retry: RetryConfig,
    pub compaction: crate::compaction::CompactionConfig,
    pub messages: Vec<AgentMessage>,
}

impl AgentOptions {
    #[must_use]
    pub fn new(model: Model, registry: Arc<Registry>) -> Self {
        Self {
            system_prompt: String::new(),
            model,
            thinking_level: None,
            tools: Vec::new(),
            hooks: Arc::new(NoHooks),
            registry,
            api_key: None,
            session_id: None,
            temperature: None,
            max_tokens: None,
            tool_execution: ToolExecutionMode::default(),
            retry: RetryConfig::default(),
            compaction: crate::compaction::CompactionConfig::default(),
            messages: Vec::new(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(
        "agent is already processing a prompt; use follow_up() to queue a message, or wait for completion"
    )]
    Busy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Queue,
    Steer,
    SteerNext,
}

#[derive(Default)]
struct Pending {
    revision: u64,
    steering: Vec<(Delivery, AgentMessage)>,
    follow_ups: VecDeque<AgentMessage>,
}

impl Pending {
    fn take_steering(&mut self) -> Vec<AgentMessage> {
        self.steering
            .drain(..)
            .map(|(_, message)| message)
            .collect()
    }
}

pub struct Agent {
    state: Arc<Mutex<AgentState>>,
    tools: Vec<Arc<dyn AgentTool>>,
    pending: Arc<Mutex<Pending>>,
    steering_signal: Arc<Notify>,
    hooks: Arc<dyn AgentHooks>,
    registry: Arc<Registry>,
    api_key: Option<String>,
    session_id: Option<String>,
    temperature: Option<f64>,
    max_tokens: Option<u64>,
    tool_execution: ToolExecutionMode,
    retry: RetryConfig,
    compaction: crate::compaction::CompactionConfig,
    unverified_usage: Arc<AtomicBool>,
    active: Option<(CancellationToken, tokio::task::JoinHandle<()>)>,
}

impl Agent {
    #[must_use]
    pub fn new(options: AgentOptions) -> Self {
        let unverified_usage = Arc::new(AtomicBool::new(!options.messages.is_empty()));
        Self {
            state: Arc::new(Mutex::new(AgentState {
                system_prompt: options.system_prompt,
                model: options.model,
                thinking_level: options.thinking_level,
                messages: options.messages,
                is_streaming: false,
                pending_tool_calls: HashSet::new(),
                error_message: None,
            })),
            tools: options.tools,
            pending: Arc::default(),
            steering_signal: Arc::new(Notify::new()),
            hooks: options.hooks,
            registry: options.registry,
            api_key: options.api_key,
            session_id: options.session_id,
            temperature: options.temperature,
            max_tokens: options.max_tokens,
            tool_execution: options.tool_execution,
            retry: options.retry,
            compaction: options.compaction,
            unverified_usage,
            active: None,
        }
    }

    /// Restore legacy application records as local-only data without changing usage anchors.
    pub fn promote_custom_metadata(&self, kinds: &[&str]) -> Result<(), String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_error| "agent state lock poisoned while restoring metadata")?;
        for message in &mut state.messages {
            if let AgentMessage::Custom {
                kind,
                payload,
                timestamp,
            } = message
                && kinds.contains(&kind.as_str())
            {
                *message = AgentMessage::metadata(std::mem::take(kind), payload.take(), *timestamp);
            }
        }
        Ok(())
    }

    /// Snapshot of the current state.
    #[must_use]
    pub fn state(&self) -> AgentState {
        self.state
            .lock()
            .expect("agent state lock poisoned")
            .clone()
    }

    /// Borrows the message history without cloning it.
    ///
    /// The callback runs with the state locked and must not reenter the agent.
    ///
    /// # Errors
    ///
    /// Returns an error if the state lock is poisoned.
    pub fn with_messages<T>(
        &self,
        read: impl FnOnce(&[AgentMessage]) -> T,
    ) -> Result<T, &'static str> {
        let state = self
            .state
            .lock()
            .map_err(|_error| "agent state lock poisoned while reading messages")?;
        Ok(read(&state.messages))
    }

    /// Switch the model for future requests (an in flight run keeps the
    /// model it started with, the next run picks this up).
    pub fn set_model(&self, model: Model) {
        self.state.lock().expect("agent state lock poisoned").model = model;
    }

    /// Replace the system prompt for future runs. A run in flight keeps the
    /// prompt it started with.
    pub fn set_system_prompt(&self, system_prompt: String) {
        self.state
            .lock()
            .expect("agent state lock poisoned")
            .system_prompt = system_prompt;
    }

    /// Swap the fallback API key used by future runs (the TUI's /provider
    /// and cross provider /model switches). A run already in flight keeps
    /// the key it was started with, hook provided keys still win.
    pub fn set_api_key(&mut self, api_key: Option<String>) {
        self.api_key = api_key;
    }

    #[must_use]
    pub fn tools(&self) -> &[Arc<dyn AgentTool>] {
        &self.tools
    }

    #[must_use]
    pub fn hooks(&self) -> Arc<dyn AgentHooks> {
        Arc::clone(&self.hooks)
    }

    pub fn set_hooks(&mut self, hooks: Arc<dyn AgentHooks>) {
        self.hooks = hooks;
    }

    /// Changes apply to the next run and invalidate the prior usage anchor.
    pub fn set_tools(&mut self, tools: Vec<Arc<dyn AgentTool>>) {
        self.tools = tools;
        self.unverified_usage.store(true, Ordering::SeqCst);
    }

    /// The fallback API key future runs will use. This is the read half of
    /// `set_api_key`, so frontends and tests can verify which
    /// credential a reload or switch resolved without sending a request.
    #[must_use]
    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    /// The provider registry this agent dispatches through. Cheap (Arc
    /// clone), letting a frontend rebuild an agent for the TUI's /hot reload
    /// without re plumbing the registry from startup.
    #[must_use]
    pub fn registry(&self) -> Arc<Registry> {
        Arc::clone(&self.registry)
    }

    /// One line describung a tool call for a UI. The tool's own
    /// `describe_call` or just the name for a tool the agent does not have.
    #[must_use]
    pub fn describe_tool_call(&self, name: &str, args: &serde_json::Value) -> String {
        self.tools
            .iter()
            .find(|tool| tool.name() == name)
            .map_or_else(|| name.to_string(), |tool| tool.describe_call(args))
    }

    /// Set the thinking level for future requests (`None` = off).
    pub fn set_thinking_level(&self, level: Option<ThinkingLevel>) {
        self.state
            .lock()
            .expect("agent state lock poisoned")
            .thinking_level = level;
    }

    /// The thinking level future runs will use. This is the read half of
    /// `set_thinking_level`, for status displays. A cheap
    /// copy read under the lock, deliberately not a full state()
    /// snapshot (which clones the message history).
    #[must_use]
    pub fn thinking_level(&self) -> Option<ThinkingLevel> {
        self.state
            .lock()
            .expect("agent state lock poisoned")
            .thinking_level
    }

    /// The thinking level the next request really uses, the requested one,
    /// except "off" on a model that cannot turn reasoning off, which gets its
    /// lowest level instead.
    #[must_use]
    pub fn effective_thinking_level(&self) -> Option<ThinkingLevel> {
        let state = self.state.lock().expect("agent state lock poisoned");
        cupel_core::model::effective_thinking_level(&state.model, state.thinking_level)
    }

    /// The current model's context window.
    #[must_use]
    pub fn context_window(&self) -> u64 {
        self.state
            .lock()
            .expect("agent state lock poisoned")
            .model
            .context_window
    }

    /// The current model's optional ceiling, which may exceed its planning window.
    #[must_use]
    pub fn max_context_window(&self) -> Option<u64> {
        self.state
            .lock()
            .expect("agent state lock poisoned")
            .model
            .max_context_window
    }

    /// Whether discovery supplied an assumed context window rather than a known limit.
    #[must_use]
    pub fn context_window_is_assumed(&self) -> bool {
        self.state
            .lock()
            .expect("agent state lock poisoned")
            .model
            .compat
            .as_ref()
            .and_then(|compat| compat.get("contextWindowAssumed"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    }

    /// Whether the current model supports reasoning at all.
    #[must_use]
    pub fn model_supports_reasoning(&self) -> bool {
        self.state
            .lock()
            .expect("agent state lock poisoned")
            .model
            .reasoning
    }

    #[must_use]
    pub fn model_uses_persistent_reasoning(&self) -> bool {
        let state = self.state.lock().expect("agent state lock poisoned");
        cupel_core::providers::openai_responses::uses_persistent_reasoning(&state.model)
    }

    pub fn reset(&self) {
        drop(self.withdraw_inputs());
        {
            let mut state = self.state.lock().expect("agent state lock poisoned");
            state.messages.clear();
            state.error_message = None;
        }
        self.unverified_usage.store(false, Ordering::SeqCst);
    }

    /// Append an external exchange between runs for the next request.
    pub fn push_message(&self, message: AgentMessage) {
        self.state
            .lock()
            .expect("agent state lock poisoned")
            .messages
            .push(message);
    }

    /// Restore a model-visible handoff between runs at its durable history position.
    /// Insertion changes inference history, so old provider usage must be rechecked.
    pub fn insert_message(&self, index: usize, message: AgentMessage) -> Result<(), String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_error| "agent state lock poisoned while restoring history")?;
        if index > state.messages.len() {
            return Err("restored message index exceeds history length".into());
        }
        state.messages.insert(index, message);
        self.unverified_usage.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn edit_pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        let mut pending = self.pending.lock().expect("queue lock poisoned");
        pending.revision += 1;
        pending
    }

    /// Queue a message to run once the agent would otherwise stop.
    /// Meant to be called while a run is active. The loop takes one
    /// queued message each time the model has finished, so every
    /// message gets its own complete answer.
    pub fn follow_up(&self, message: AgentMessage) {
        self.enqueue(message, Delivery::Queue);
    }

    /// Take the oldest queued follow up out of the queue. A run can end
    /// with messages still waiting. Queued after the loop's last look at
    /// the queue, or behind a run that ended in an error. A frontend then
    /// starts the next run with this message.
    #[must_use]
    pub fn take_follow_up(&self) -> Option<AgentMessage> {
        self.edit_pending().follow_ups.pop_front()
    }

    /// Drop every queued follow up. The user took the queued prompts back
    /// into the editor.
    pub fn clear_follow_ups(&self) {
        self.edit_pending().follow_ups.clear();
    }

    /// Steer the active run. The message goes in before the model's next request, and
    /// a reply that is streaming right now is cut short so that request comes at once.
    /// Tools that are already running finish first. Unlike a follow up, every waiting
    /// steering message is delivered at the same moment.
    pub fn steer(&self, message: AgentMessage) {
        self.enqueue(message, Delivery::Steer);
    }

    pub fn steer_next(&self, message: AgentMessage) {
        self.enqueue(message, Delivery::SteerNext);
    }

    pub fn enqueue(&self, message: AgentMessage, delivery: Delivery) {
        let mut pending = self.edit_pending();
        match delivery {
            Delivery::Queue => pending.follow_ups.push_back(message),
            Delivery::Steer | Delivery::SteerNext => pending.steering.push((delivery, message)),
        }
        if delivery == Delivery::Steer {
            self.steering_signal.notify_one();
        }
    }

    #[must_use]
    pub fn pending_inputs(&self) -> Vec<(Delivery, AgentMessage)> {
        let pending = self.pending.lock().expect("queue lock poisoned");
        let mut inputs = pending.steering.clone();
        inputs.extend(
            pending
                .follow_ups
                .iter()
                .cloned()
                .map(|message| (Delivery::Queue, message)),
        );
        inputs
    }

    #[must_use]
    pub fn withdraw_inputs(&self) -> Vec<AgentMessage> {
        let mut pending = self.edit_pending();
        let mut inputs = pending.take_steering();
        inputs.extend(pending.follow_ups.drain(..));
        inputs
    }

    /// Take every waiting steering message out of the queue. Like follow ups, they can
    /// outlive a run that ended before the loop looked at them. A frontend then starts
    /// the next run with them.
    #[must_use]
    pub fn take_steering(&self) -> Vec<AgentMessage> {
        self.edit_pending().take_steering()
    }

    /// Drop every waiting steering message. The user took the prompts back into the
    /// editor.
    pub fn clear_steering(&self) {
        self.edit_pending().steering.clear();
    }

    /// Cancellation token of the active run, if any (e.g. for a Ctrl C
    /// handler).
    #[must_use]
    pub fn cancel_token(&self) -> Option<CancellationToken> {
        self.active.as_ref().map(|(token, _)| token.clone())
    }

    /// Abort the current run, if one is active.
    pub fn abort(&self) {
        if let Some((token, _)) = &self.active {
            token.cancel();
        }
    }

    /// Wait until the active run (if any) has fully finished.
    pub async fn wait_for_idle(&mut self) {
        if let Some((_, handle)) = self.active.take() {
            let _ = handle.await;
        }
    }

    /// Start a run with a plain text prompt.
    ///
    /// Returns the run's event stream. Consume it (or drop it, since state still
    /// updates) and call `wait_for_idle` before the next prompt.
    pub fn prompt_text(&mut self, text: impl Into<String>) -> Result<AgentEventStream, AgentError> {
        self.prompt(vec![AgentMessage::user_text(text)])
    }

    /// Start a run with prepared prompt messages.
    pub fn prompt(&mut self, prompts: Vec<AgentMessage>) -> Result<AgentEventStream, AgentError> {
        self.start(prompts, false)
    }

    pub fn prompt_pending(&mut self) -> Result<AgentEventStream, AgentError> {
        self.start(Vec::new(), true)
    }

    fn start(
        &mut self,
        prompts: Vec<AgentMessage>,
        idle: bool,
    ) -> Result<AgentEventStream, AgentError> {
        if self
            .active
            .as_ref()
            .is_some_and(|(_, handle)| !handle.is_finished())
        {
            return Err(AgentError::Busy);
        }

        let (public_stream, public_sink) = agent_event_channel();
        let (internal_stream, internal_sink) = agent_event_channel();
        let cancel = CancellationToken::new();

        // Snapshot everything the run needs.
        let (context, config) = {
            let state = self.state.lock().expect("agent state lock poisoned");
            let mut messages = state.messages.clone();
            if self.unverified_usage.load(Ordering::SeqCst) {
                crate::compaction::invalidate_usage_anchors(&mut messages);
            }
            (
                AgentContext {
                    system_prompt: state.system_prompt.clone(),
                    messages,
                    tools: self.tools.clone(),
                },
                AgentLoopConfig {
                    model: state.model.clone(),
                    // The run uses what the model can do, the state keeps
                    // what was asked for, so a later model switch can honour it.
                    thinking_level: cupel_core::model::effective_thinking_level(
                        &state.model,
                        state.thinking_level,
                    ),
                    api_key: self.api_key.clone(),
                    session_id: self.session_id.clone(),
                    temperature: self.temperature,
                    max_tokens: self.max_tokens,
                    tool_execution: self.tool_execution,
                    retry: self.retry,
                    compaction: self.compaction,
                },
            )
        };

        let input = RunInput {
            hooks: Arc::clone(&self.hooks),
            idle,
            pending: Arc::clone(&self.pending),
            steering_signal: Arc::clone(&self.steering_signal),
        };
        let registry = Arc::clone(&self.registry);

        {
            let mut state = self.state.lock().expect("agent state lock poisoned");
            state.is_streaming = true;
            state.error_message = None;
        }

        // Task 1, the loop itself, emitting into the internal channel.
        let loop_cancel = cancel.clone();
        tokio::spawn(async move {
            let _ = run_with_input(
                prompts,
                context,
                config,
                input,
                registry,
                loop_cancel,
                internal_sink,
            )
            .await;
        });

        // Task 2, the forwarder reduces every event into AgentState,
        // then re emits it to the caller.
        let state = Arc::clone(&self.state);
        let unverified_usage = Arc::clone(&self.unverified_usage);
        let handle = tokio::spawn(async move {
            forward_events(internal_stream, &state, &unverified_usage, &public_sink).await;
            let mut state = state.lock().expect("agent state lock poisoned");
            state.is_streaming = false;
            state.pending_tool_calls.clear();
        });

        self.active = Some((cancel, handle));
        Ok(public_stream)
    }
}

/// Reduce loop events into shared state, then forward them.
async fn forward_events(
    mut events: AgentEventStream,
    state: &Arc<Mutex<AgentState>>,
    unverified_usage: &AtomicBool,
    sink: &AgentEventSink,
) {
    while let Some(event) = events.next().await {
        {
            let mut state = state.lock().expect("agent state lock poisoned");
            match &event {
                AgentEvent::MessageEnd { message } => {
                    if reports_context_size(message) {
                        unverified_usage.store(false, Ordering::SeqCst);
                    }
                    state.messages.push(message.clone());
                }
                AgentEvent::CompactionEnd { messages, .. }
                | AgentEvent::ThinkingBlocksRemoved { messages } => {
                    state.messages.clone_from(messages);
                }
                AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
                    state.pending_tool_calls.insert(tool_call_id.clone());
                }
                AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                    state.pending_tool_calls.remove(tool_call_id);
                }
                AgentEvent::TurnEnd { message, .. } => {
                    if let AgentMessage::Llm(Message::Assistant(assistant)) = message.as_ref() {
                        state.error_message.clone_from(&assistant.error_message);
                    }
                }
                _ => {}
            }
        }
        sink.emit(event);
    }
}

/// A successful reply with provider usage measures the context this agent
/// actually sent. Same test as the usage anchor in
/// `estimate_context_tokens`.
fn reports_context_size(message: &AgentMessage) -> bool {
    let AgentMessage::Llm(Message::Assistant(assistant)) = message else {
        return false;
    };
    if matches!(
        assistant.stop_reason,
        StopReason::Error | StopReason::Aborted
    ) {
        return false;
    }
    assistant.usage.context_size() > 0
}

pub(crate) struct RunInput {
    hooks: Arc<dyn AgentHooks>,
    idle: bool,
    pending: Arc<Mutex<Pending>>,
    steering_signal: Arc<Notify>,
}

pub(crate) struct Batch {
    pub revision: u64,
    pub follow_up: bool,
    pub messages: Vec<AgentMessage>,
}

pub(crate) enum Reservation {
    Steering(Vec<(Delivery, AgentMessage)>),
    FollowUp(Box<AgentMessage>),
}

impl RunInput {
    pub(crate) fn hooks(&self) -> &dyn AgentHooks {
        self.hooks.as_ref()
    }

    pub(crate) fn starts_idle(&self) -> bool {
        self.idle
    }

    pub(crate) fn new(hooks: Arc<dyn AgentHooks>) -> Self {
        Self {
            hooks,
            idle: false,
            pending: Arc::default(),
            steering_signal: Arc::default(),
        }
    }

    pub(crate) fn snapshot(&self, idle: bool) -> Batch {
        let pending = self.pending.lock().expect("queue lock poisoned");
        let follow_up = idle && pending.steering.is_empty() && !pending.follow_ups.is_empty();
        let messages = if follow_up {
            pending.follow_ups.front().cloned().into_iter().collect()
        } else {
            pending.steering.iter().map(|(_, m)| m.clone()).collect()
        };
        Batch {
            revision: pending.revision,
            follow_up,
            messages,
        }
    }

    pub(crate) fn dispatch<T, E>(
        &self,
        batch: &Batch,
        start: impl FnOnce() -> Result<T, E>,
    ) -> Result<Option<(T, Reservation)>, E> {
        let mut pending = self.pending.lock().expect("queue lock poisoned");
        if pending.revision != batch.revision {
            return Ok(None);
        }
        let stream = start()?;
        let reserved = if batch.follow_up {
            Reservation::FollowUp(Box::new(
                pending.follow_ups.pop_front().expect("unchanged follow-up"),
            ))
        } else {
            Reservation::Steering(core::mem::take(&mut pending.steering))
        };
        Ok(Some((stream, reserved)))
    }

    pub(crate) fn restore_unsent(&self, reserved: Reservation) {
        let mut pending = self.pending.lock().expect("queue lock poisoned");
        match reserved {
            Reservation::FollowUp(message) => pending.follow_ups.push_front(*message),
            Reservation::Steering(mut messages) => {
                messages.append(&mut pending.steering);
                pending.steering = messages;
            }
        }
    }

    pub(crate) async fn steering_arrived(&self) {
        let own = async {
            loop {
                self.steering_signal.notified().await;
                // A permit can be older than the queue's last drain. The message it
                // announced went out at a turn boundary already. Only a waiting
                // message is worth an interruption.
                let waiting = self
                    .pending
                    .lock()
                    .expect("queue lock poisoned")
                    .steering
                    .iter()
                    .any(|(mode, _)| *mode == Delivery::Steer);
                if waiting {
                    return;
                }
            }
        };
        // Whichever source has something first.
        tokio::select! {
            () = own => {}
            () = self.hooks.steering_arrived() => {}
        }
    }
}
