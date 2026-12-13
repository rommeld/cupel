//! The low level agent loop, stream an assistant response, execute its tool
//! calls, feed the results back, repeat until the model stops asking for
//! tools (and no queued messages remain).
//!
//! Cloning the whole message per delta is
//! wasteful in Rust, instead `MessageUpdate` carries the raw
//! provider event and consumers accumulate exactly the state they render.

use std::sync::Arc;

use futures_util::StreamExt as _;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use cupel_core::{
    error::{InferenceError, MessageStreamError},
    provider::Registry,
    types::{
        AssistantContent, AssistantMessage, AssistantMessageEvent, Context, ErrorKind, Message,
        StopReason, StreamOptions, ToolCall, ToolResultMessage, now_ms,
    },
};

use crate::compaction;
use crate::refold;
use crate::request::{self, RequestBudget};
use crate::types::{
    AgentContext, AgentEvent, AgentHooks, AgentLoopConfig, AgentMessage, AgentTool,
    AgentToolResult, CompactionReason, ToolExecutionMode, ToolUpdateFn,
};

/// Consumer handle for a run's events. `AgentEnd` is the final event.
pub struct AgentEventStream {
    rx: tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
}

impl futures_core::Stream for AgentEventStream {
    type Item = AgentEvent;
    fn poll_next(
        mut self: core::pin::Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// Producer handle used inside the loop. Cloneable so concurrent tool
/// executions can emit events too.
#[derive(Clone)]
pub struct AgentEventSink {
    tx: tokio::sync::mpsc::UnboundedSender<AgentEvent>,
}

impl AgentEventSink {
    pub fn emit(&self, event: AgentEvent) {
        let _ = self.tx.send(event);
    }
}

#[must_use]
pub fn agent_event_channel() -> (AgentEventStream, AgentEventSink) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    (AgentEventStream { rx }, AgentEventSink { tx })
}

/// Returns all new messages the run produced (prompts included).
pub async fn agent_loop(
    prompts: Vec<AgentMessage>,
    mut context: AgentContext,
    config: AgentLoopConfig,
    hooks: Arc<dyn AgentHooks>,
    registry: Arc<Registry>,
    cancel: CancellationToken,
    sink: AgentEventSink,
) -> Vec<AgentMessage> {
    let cancel = cancel.child_token();
    let _bridge = CancellationBridge(hooks.cancellation_token().map(|scoped| {
        let cancel = cancel.clone();
        tokio::spawn(async move { tokio::select! { () = scoped.cancelled() => cancel.cancel(), () = cancel.cancelled() => {} } })
    }));
    for message in &mut context.messages {
        if let AgentMessage::Custom {
            kind,
            payload,
            timestamp,
        } = message
            && kind == compaction::USAGE_RECORD_KIND
        {
            *message = AgentMessage::metadata(std::mem::take(kind), payload.take(), *timestamp);
        }
    }
    let mut new_messages: Vec<AgentMessage> = prompts.clone();
    context.messages.extend(prompts.iter().cloned());
    hooks.on_user_messages(&prompts).await;

    for prompt in &prompts {
        sink.emit(AgentEvent::MessageEnd {
            message: prompt.clone(),
        });
    }

    run_loop(
        context,
        &mut new_messages,
        config,
        hooks,
        registry,
        cancel,
        &sink,
    )
    .await;

    sink.emit(AgentEvent::AgentEnd {
        messages: new_messages.clone(),
    });
    new_messages
}

struct CancellationBridge(Option<tokio::task::JoinHandle<()>>);
impl Drop for CancellationBridge {
    fn drop(&mut self) {
        if let Some(handle) = &self.0 {
            handle.abort();
        }
    }
}

#[allow(clippy::too_many_lines)]
#[tracing::instrument(name = "agent_run", skip_all, fields(
    model = %config.model.id,
    session_id = config.session_id.as_deref().unwrap_or("")
))]
async fn run_loop(
    mut context: AgentContext,
    new_messages: &mut Vec<AgentMessage>,
    config: AgentLoopConfig,
    hooks: Arc<dyn AgentHooks>,
    registry: Arc<Registry>,
    cancel: CancellationToken,
    sink: &AgentEventSink,
) {
    let budget = RequestBudget::new(&config);
    let checkout = hooks
        .refold_checkout()
        .filter(|_| config.compaction.enabled);
    if let Some(checkout) = checkout {
        refold::replay_checkpoints(&mut context.messages, checkout);
    }
    let mut closed_prefix = None;
    let mut turns_since_rebuild = refold::CHUNK_TURNS;
    // Consecutive transient failure retries so far, any successful response
    // resets it.
    let mut retry_attempt: u32 = 0;
    // Guard for reactive overflow compaction, at most once per failure
    // episode, or a provider that keeps rejecting would loop forever.
    let mut overflow_retry = false;
    let mut recovery_limit = None;
    // Same guard for stripping stale thinking blocks (see below).
    let mut thinking_stripped = false;
    // The user may have queued steering input while the previous run wound
    // down, check before the first request.
    let mut pending_messages = hooks.steering_messages().await;

    // Outer loop, restarts when follow up messages arrive after the agent
    // would otherwise stop.
    loop {
        let mut has_more_tool_calls = true;

        // Inner loop, one iteration = one "turn" (assistant response plus
        // its tool executions).
        while has_more_tool_calls || !pending_messages.is_empty() {
            // TODO, Cost reducition due to `.clone()`
            // Inject queued messages before the next assistant response.
            if !pending_messages.is_empty() {
                hooks.on_user_messages(&pending_messages).await;
            }
            for message in pending_messages.drain(..) {
                context.messages.push(message.clone());
                new_messages.push(message.clone());
                sink.emit(AgentEvent::MessageEnd { message });
            }

            let request_messages = hooks.request_messages().await;
            let retry_limit = recovery_limit.take();
            let scopes = RequestScope {
                config: &config,
                hooks: hooks.as_ref(),
                registry: &registry,
                cancel: &cancel,
                sink,
                extra: &request_messages,
                budget: &budget,
                checkout,
            };
            let scheduled = turns_since_rebuild >= refold::CHUNK_TURNS;
            let request = scopes
                .prepare(&mut context, &mut closed_prefix, retry_limit, scheduled)
                .await;
            if scheduled {
                turns_since_rebuild = 0;
            }
            sink.emit(AgentEvent::TurnStart);

            // This reply's own token. A child token is cancelled with its parent (Esc
            // still stops everything) but can also be cancelled alone. Steering does
            // that, and the run goes on.
            let turn = cancel.child_token();
            let (message, dispatched_tokens) = match request {
                Ok(request) => {
                    let tokens = request::estimate(&request);
                    (
                        stream_assistant_response(
                            &mut context,
                            &scopes,
                            request,
                            &turn,
                            budget.output_room(tokens),
                        )
                        .await,
                        Some(tokens),
                    )
                }
                Err(error) => {
                    let message = error_assistant_message(&config, &error);
                    emit_final_message(&mut context, sink, message.clone(), false);
                    (message, None)
                }
            };
            new_messages.push(AgentMessage::Llm(Message::Assistant(message.clone())));

            // Steering cut this reply short. The partial reply stays in the transcript
            // but never goes over the wire again (aborted turns are skipped when
            // messages are converted for the provider). Its tool calls were never
            // executed. The next request carries the steering messages instead.
            if message.stop_reason == StopReason::Aborted
                && turn.is_cancelled()
                && !cancel.is_cancelled()
            {
                tracing::info!("reply interrupted by steering");
                sink.emit(AgentEvent::TurnEnd {
                    message: Box::new(AgentMessage::Llm(Message::Assistant(message.clone()))),
                    tool_results: Vec::new(),
                });
                pending_messages = hooks.steering_messages().await;
                // Request again even if the user took the message back in the
                // meantime, the interrupted reply still needs an answer.
                has_more_tool_calls = true;
                continue;
            }

            if matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
                tracing::warn!(
                    stop_reason = ?message.stop_reason,
                    error = message.error_message.as_deref().unwrap_or(""),
                    "turn failed"
                );
                sink.emit(AgentEvent::TurnEnd {
                    message: Box::new(AgentMessage::Llm(Message::Assistant(message.clone()))),
                    tool_results: Vec::new(),
                });

                // The pre turn estimate is a heuristic, when it undershoots,
                // the provider rejects the request as too large. That error
                // is checked before transient retry. The waiting and resending the same oversized
                // request could never succeed. Compact, then re request
                // immediately (no backoff, the failure wasn't load related).
                if cupel_core::overflow::is_context_overflow(&message, config.model.context_window)
                {
                    if let Some(tokens) = dispatched_tokens
                        && config.compaction.enabled
                        && !overflow_retry
                        && !cancel.is_cancelled()
                    {
                        overflow_retry = true;
                        recovery_limit = Some(tokens);
                        has_more_tool_calls = true;
                        continue;
                    }
                    return;
                }

                // Preserved thinking, a thinking block is only valid in the
                // conversation that produced it. After cupel edited that
                // conversation (compaction, a resumed session's new date
                // line), the provider rejects every replayed block, and
                // resending the same request fails the same way. Drop the
                // thinking blocks (text and tool calls stay) and re request
                // immediately, once per failure episode. The anthropic
                // provider avoids this 400 where it can (`drop_block`), this
                // covers the rest (Sonnet 5.5's `between_tools`, Bedrock).
                if cupel_core::retry::is_thinking_binding_mismatch(&message)
                    && !thinking_stripped
                    && !cancel.is_cancelled()
                    && strip_thinking_blocks(&mut context)
                {
                    sink.emit(AgentEvent::ThinkingBlocksRemoved {
                        messages: context.messages.clone(),
                    });
                    tracing::warn!(
                        "thinking blocks bound to an edited history; retrying without them"
                    );
                    thinking_stripped = true;
                    has_more_tool_calls = true;
                    continue;
                }

                // The errored message stays in the transcript for honesty.
                // transform_messages already drops errored turns from what
                // goes over the wire, so the replayed request is clean.
                if cupel_core::retry::is_retryable_assistant_error(&message)
                    && retry_attempt < config.retry.max_retries
                    && !cancel.is_cancelled()
                {
                    retry_attempt += 1;
                    let delay_ms = config.retry.base_delay_ms * 2_u64.pow(retry_attempt - 1);
                    tracing::warn!(
                        attempt = retry_attempt,
                        max_attempts = config.retry.max_retries,
                        delay_ms,
                        "retrying after transient provider failure"
                    );
                    sink.emit(AgentEvent::AutoRetry {
                        attempt: retry_attempt,
                        max_attempts: config.retry.max_retries,
                        delay_ms,
                        error_message: message
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "Unknown error".to_string()),
                    });

                    // Abortable backoff, the user can still cancel mid wait.
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => return,
                        () = tokio::time::sleep(
                            core::time::Duration::from_millis(delay_ms),
                        ) => {}
                    }
                    // Re enter the turn loop, the context still ends with the
                    // user/tool result message that triggered this request.
                    // Forcing the flag keeps the `while` condition true even
                    // when this turn was entered via a steering message.
                    has_more_tool_calls = true;
                    continue;
                }
                return;
            }
            tracing::info!(
                stop_reason = ?message.stop_reason,
                input_tokens = message.usage.input,
                output_tokens = message.usage.output,
                cache_read_tokens = message.usage.cache_read,
                cost_usd = message.usage.cost.total,
                "turn complete"
            );
            // A successful response closes the retry/overflow episode.
            retry_attempt = 0;
            overflow_retry = false;
            thinking_stripped = false;
            turns_since_rebuild += 1;

            let tool_calls: Vec<ToolCall> = message
                .content
                .iter()
                .filter_map(|block| match block {
                    AssistantContent::ToolCall(tc) => Some(tc.clone()),
                    _ => None,
                })
                .collect();

            let mut tool_results: Vec<ToolResultMessage> = Vec::new();
            has_more_tool_calls = false;
            if !tool_calls.is_empty() {
                let batch = execute_tool_calls(
                    &context, &message, tool_calls, &config, &hooks, &cancel, sink,
                )
                .await;
                has_more_tool_calls = !batch.terminate;
                for result in batch.messages {
                    let message = AgentMessage::Llm(Message::ToolResult(result.clone()));
                    context.messages.push(message.clone());
                    new_messages.push(message.clone());
                    sink.emit(AgentEvent::MessageEnd { message });
                    tool_results.push(result);
                }
            }

            sink.emit(AgentEvent::TurnEnd {
                message: Box::new(AgentMessage::Llm(Message::Assistant(message.clone()))),
                tool_results: tool_results.clone(),
            });

            // A cancelled tool has finished cleaning up its child processes.
            // Do not start another model request even if it asked for more tools.
            if cancel.is_cancelled() {
                return;
            }

            if hooks.should_stop_after_turn(&message, &tool_results).await {
                break;
            }

            pending_messages = hooks.steering_messages().await;
        }

        // The agent would stop here, follow up messages restart it.
        let follow_ups = hooks.follow_up_messages().await;
        if follow_ups.is_empty() {
            break;
        }
        pending_messages = follow_ups;
    }
}

struct RequestScope<'a> {
    config: &'a AgentLoopConfig,
    hooks: &'a dyn AgentHooks,
    registry: &'a Arc<Registry>,
    cancel: &'a CancellationToken,
    sink: &'a AgentEventSink,
    extra: &'a [AgentMessage],
    budget: &'a RequestBudget,
    checkout: Option<&'a str>,
}

impl RequestScope<'_> {
    async fn render_for_budget(
        &self,
        context: &AgentContext,
        prefix: Option<&refold::Prefix>,
        sufficient: impl FnOnce(u64) -> bool,
    ) -> (Context, u64) {
        let request = request::render(context, self.hooks, self.extra, prefix, true).await;
        let tokens = request::estimate(&request);
        if !sufficient(tokens) && prefix.is_some_and(|prefix| !prefix.turn_labels.is_empty()) {
            // T labels invite future folds but are not needed to interpret this
            // request. Keep the paired O labels and preview references intact.
            let unlabelled = request::render(context, self.hooks, self.extra, prefix, false).await;
            let unlabelled_tokens = request::estimate(&unlabelled);
            if unlabelled_tokens < tokens {
                return (unlabelled, unlabelled_tokens);
            }
        }
        (request, tokens)
    }

    fn prefix(&self, context: &AgentContext) -> Option<refold::Prefix> {
        self.checkout
            .map(|checkout| refold::Prefix::new(&context.messages, checkout))
    }

    async fn prepare(
        &self,
        context: &mut AgentContext,
        prefix: &mut Option<refold::Prefix>,
        retry_limit: Option<u64>,
        scheduled: bool,
    ) -> Result<Context, InferenceError> {
        if self.cancel.is_cancelled() {
            return Err(InferenceError::Aborted);
        }
        let acceptable =
            |tokens| self.budget.fits(tokens) && retry_limit.is_none_or(|limit| tokens < limit);
        if scheduled {
            *prefix = self.prefix(context);
        }
        let (mut request, mut tokens) = self
            .render_for_budget(context, prefix.as_ref(), acceptable)
            .await;
        let forced = !acceptable(tokens);
        let target = |tokens| acceptable(tokens) && (!forced || self.budget.target(tokens));
        let mut rebuilt = false;
        if let Some(checkout) = self.checkout
            && (scheduled || forced)
        {
            if !scheduled {
                *prefix = self.prefix(context);
                (request, tokens) = self
                    .render_for_budget(context, prefix.as_ref(), target)
                    .await;
            }
            rebuilt = true;
            if let Some(messages) = prefix
                .as_ref()
                .and_then(|prefix| refold::fold(&context.messages, prefix.end, checkout))
            {
                let candidate = AgentContext {
                    messages,
                    ..context.clone()
                };
                let candidate_prefix = self.prefix(&candidate);
                let (folded, folded_tokens) = self
                    .render_for_budget(&candidate, candidate_prefix.as_ref(), target)
                    .await;
                if folded_tokens < tokens {
                    *context = candidate;
                    *prefix = candidate_prefix;
                    request = folded;
                    tokens = folded_tokens;
                }
            }
        }
        if target(tokens) || (!rebuilt && acceptable(tokens)) {
            return Ok(request);
        }
        let protected = self.protected_tokens(context, &request, tokens).await;
        if self.config.compaction.enabled
            && acceptable(protected.unwrap_or_else(|| request::estimate_fixed(&request)))
        {
            // Each checkpoint has its own admission, usage, and durable coverage.
            // Bound the cost of a single turn even for a huge resumed transcript.
            const MAX_CHECKPOINTS: usize = 4;
            for attempt in 1..=MAX_CHECKPOINTS {
                let last = attempt == MAX_CHECKPOINTS;
                let Some((compacted, succeeded)) = self
                    .checkpoint(context, prefix, tokens, retry_limit, last)
                    .await
                else {
                    break;
                };
                tokens = request::estimate(&compacted);
                request = compacted;
                if acceptable(tokens) || !succeeded || self.cancel.is_cancelled() {
                    break;
                }
            }
        }
        if self.cancel.is_cancelled() {
            return Err(InferenceError::Aborted);
        }
        if acceptable(tokens) {
            Ok(request)
        } else if retry_limit.is_some() {
            Err(InferenceError::Config(format!(
                "provider rejected the context and no smaller fitting request is available; {}",
                self.budget.problem(&request, protected)
            )))
        } else {
            Err(InferenceError::Config(
                self.budget.problem(&request, protected),
            ))
        }
    }

    async fn protected_tokens(
        &self,
        context: &AgentContext,
        request: &Context,
        tokens: u64,
    ) -> Option<u64> {
        let Some(checkout) = self.checkout else {
            return self.hooks.preserve_context_records().then_some(tokens);
        };
        let batches = refold::eligible(
            &context.messages,
            refold::closed_prefix(&context.messages),
            checkout,
        );
        if batches.is_empty() {
            return Some(request::estimate(request));
        }
        let mut protected = context.clone();
        for batch in batches.into_iter().rev() {
            protected.messages.drain(batch.range);
        }
        protected
            .messages
            .retain(|message| refold::checkpoint_text(message).is_none());
        Some(request::estimate(
            &request::render(&protected, self.hooks, self.extra, None, false).await,
        ))
    }

    async fn checkpoint(
        &self,
        context: &mut AgentContext,
        prefix: &mut Option<refold::Prefix>,
        before: u64,
        retry_limit: Option<u64>,
        last_attempt: bool,
    ) -> Option<(Context, bool)> {
        if let Some(checkout) = self.checkout {
            if refold::eligible(
                &context.messages,
                refold::closed_prefix(&context.messages),
                checkout,
            )
            .is_empty()
            {
                return None;
            }
        } else if self.hooks.preserve_context_records()
            || compaction::cut_index(
                context,
                self.config.model.context_window,
                &self.config.compaction,
            )
            .is_none()
        {
            return None;
        }
        let reason = if retry_limit.is_some() {
            CompactionReason::Overflow
        } else {
            CompactionReason::Threshold
        };
        self.sink.emit(AgentEvent::CompactionStart { reason });
        let mut candidate = context.clone();
        let config = self.config;
        let outcome = if let Some(checkout) = self.checkout {
            compaction::checkpoint_refold(
                &mut candidate,
                self.registry,
                config,
                self.cancel,
                self.hooks,
                checkout,
            )
            .await
            .map(|(outcome, record)| (outcome, Some(record)))
        } else {
            compaction::compact_with_hooks(
                &mut candidate,
                self.registry,
                &config.model,
                config.api_key.clone(),
                &config.compaction,
                self.cancel,
                self.hooks,
            )
            .await
            .map(|outcome| (outcome, None))
        };
        let candidate_prefix = self.prefix(&candidate);
        let (request, after) = self
            .render_for_budget(&candidate, candidate_prefix.as_ref(), |tokens| {
                self.budget.fits(tokens)
                    && tokens < before
                    && retry_limit.is_none_or(|limit| tokens < limit)
            })
            .await;
        // Legacy compaction can still prune tool output if its summary fails.
        let reduced = !self.cancel.is_cancelled()
            && after < before
            && (self.checkout.is_none() || outcome.is_ok());
        let succeeded = outcome.is_ok();
        let (error, summary, usage, record) = match outcome {
            Ok((outcome, record)) if reduced => {
                let fits = self.budget.fits(after) && retry_limit.is_none_or(|limit| after < limit);
                let error = (last_attempt && !fits).then(|| format!("partial reduction ({before} to {after} estimated tokens); the request still does not fit"));
                (error, outcome.summary, outcome.usage, record)
            }
            Ok((outcome, _)) => (
                Some("checkpoint did not reduce the rendered request".into()),
                None,
                outcome.usage,
                None,
            ),
            Err(error) => (Some(error.to_string()), None, error.usage().cloned(), None),
        };
        if reduced {
            *context = candidate;
            *prefix = candidate_prefix;
        }
        self.sink.emit(AgentEvent::CompactionEnd {
            tokens_before: before,
            tokens_after: if reduced { after } else { before },
            error,
            summary,
            usage: usage.clone(),
            messages: context.messages.clone(),
        });
        // All frontends persist MessageEnd. Record reported usage whether or
        // not coverage advanced, then record coverage only if installed.
        let model = &self.config.model;
        let usage_record = usage.map(|usage| AgentMessage::metadata(
            compaction::USAGE_RECORD_KIND,
            serde_json::json!({"provider": model.provider.as_str(), "model": model.id, "usage": usage}),
            now_ms(),
        ));
        for message in usage_record.into_iter().chain(record) {
            context.messages.push(message.clone());
            self.sink.emit(AgentEvent::MessageEnd { message });
        }
        reduced.then_some((request, succeeded))
    }
}

/// Remove thinking blocks from assistant turns without an exact replay history.
/// Return whether any blocks were removed. The caller emits the updated context.
/// The session log retains the original blocks recorded via `MessageEnd`.
fn strip_thinking_blocks(context: &mut AgentContext) -> bool {
    context
        .messages
        .iter_mut()
        .filter_map(|message| match message {
            AgentMessage::Llm(Message::Assistant(assistant)) => Some(assistant),
            _ => None,
        })
        .filter(|assistant| assistant.replay_items.is_none())
        .fold(false, |stripped, assistant| {
            let before = assistant.content.len();
            assistant
                .content
                .retain(|block| !matches!(block, AssistantContent::Thinking(_)));
            stripped || assistant.content.len() != before
        })
}

/// Stream one assistant response from the validated request.
///
/// Failures never propagate as `Err`, they come back as an
/// [`AssistantMessage`] with `stop_reason` set to `Error` or `Aborted`.
async fn stream_assistant_response(
    context: &mut AgentContext,
    scope: &RequestScope<'_>,
    llm_context: Context,
    cancel: &CancellationToken,
    output_room: Option<u64>,
) -> AssistantMessage {
    let RequestScope {
        config,
        hooks,
        registry,
        sink,
        ..
    } = *scope;

    // A checkpoint may have changed the session's inference allowance.
    if let Some(problem) = hooks.model_request_problem().await {
        let message = error_assistant_message(config, &InferenceError::Config(problem));
        emit_final_message(context, sink, message.clone(), false);
        return message;
    }

    // Resolve the API key fresh for every call (expiring OAuth tokens).
    let api_key = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            let message = error_assistant_message(config, &InferenceError::Aborted);
            emit_final_message(context, sink, message.clone(), false);
            return message;
        }
        key = hooks.api_key(config.model.provider.as_str()) => key.or_else(|| config.api_key.clone()),
    };

    let options = StreamOptions {
        temperature: config.temperature,
        max_tokens: output_room.map_or(config.max_tokens, |room| {
            Some(
                config
                    .max_tokens
                    .unwrap_or(config.model.max_tokens)
                    .min(room)
                    .max(1),
            )
        }),
        context_output_limit: output_room,
        api_key,
        signal: Some(cancel.clone()),
        session_id: config.session_id.clone(),
        reasoning: config.thinking_level,
        ..StreamOptions::default()
    };

    let stream = match registry.stream(&config.model, llm_context, options) {
        Ok(stream) => stream,
        Err(err) => {
            // No provider registered for this API. Synthesize the error
            // message the provider would have produced.
            let message = error_assistant_message(config, &err);
            emit_final_message(context, sink, message.clone(), false);
            return message;
        }
    };

    let mut stream = stream;
    let mut started = false;
    let mut final_message: Option<AssistantMessage> = None;
    // One wait for the whole reply. pin! fixes the future in place, so each pass of
    // the loop below polls the same wait through `&mut` instead of starting a new one.
    let mut steering = core::pin::pin!(hooks.steering_arrived());

    loop {
        tokio::select! {
            event = stream.next() => {
                let Some(event) = event else { break };
                match event {
                    AssistantMessageEvent::Start => {
                        started = true;
                    }
                    AssistantMessageEvent::Done { message, .. } => {
                        final_message = Some(message);
                        break;
                    }
                    AssistantMessageEvent::Error { error, .. } => {
                        final_message = Some(error);
                        break;
                    }
                    other => {
                         sink.emit(AgentEvent::MessageUpdate { event: other });
                    }
                }
            }
            // Cancel only this reply. The provider sees its signal fire and ends the
            // stream with an aborted message, which the arm above receives like any
            // other ending. The `if` switches this arm off once the token is
            // cancelled, a finished future must not be polled again.
            () = &mut steering, if !cancel.is_cancelled() => cancel.cancel(),
        }
    }

    let message = final_message.unwrap_or_else(|| {
        // Channel closed without a terminal event, a provider bug, but the
        // loop must still terminate cleanly.
        error_assistant_message(
            config,
            &InferenceError::Stream(MessageStreamError::ClosedBeforeTerminalEvent),
        )
    });
    hooks.observe_usage(Some(&message.usage)).await;
    emit_final_message(context, sink, message.clone(), started);
    message
}

/// An empty assistant message shell used for `MessageStart` announcements.
fn error_shell(config: &AgentLoopConfig) -> AssistantMessage {
    AssistantMessage {
        content: Vec::new(),
        api: config.model.api.clone(),
        provider: config.model.provider.clone(),
        model: config.model.id.clone(),
        response_model: None,
        response_id: None,
        replay_items: None,
        usage: cupel_core::types::Usage::default(),
        stop_reason: StopReason::Stop,
        error_message: None,
        error_kind: None,
        timestamp: now_ms(),
    }
}

fn error_assistant_message(config: &AgentLoopConfig, error: &InferenceError) -> AssistantMessage {
    let kind = error.kind();
    AssistantMessage {
        stop_reason: if kind == ErrorKind::Aborted {
            StopReason::Aborted
        } else {
            StopReason::Error
        },
        error_message: Some(error.to_string()),
        error_kind: Some(kind),
        ..error_shell(config)
    }
}

fn emit_final_message(
    context: &mut AgentContext,
    sink: &AgentEventSink,
    message: AssistantMessage,
    _already_started: bool,
) {
    context
        .messages
        .push(AgentMessage::Llm(Message::Assistant(message.clone())));
    sink.emit(AgentEvent::MessageEnd {
        message: AgentMessage::Llm(Message::Assistant(message)),
    });
}

struct ExecutedToolCallBatch {
    messages: Vec<ToolResultMessage>,
    terminate: bool,
}

struct FinalizedToolCall {
    tool_call: ToolCall,
    result: AgentToolResult,
    is_error: bool,
}

async fn execute_tool_calls(
    context: &AgentContext,
    assistant: &AssistantMessage,
    tool_calls: Vec<ToolCall>,
    config: &AgentLoopConfig,
    hooks: &Arc<dyn AgentHooks>,
    cancel: &CancellationToken,
    sink: &AgentEventSink,
) -> ExecutedToolCallBatch {
    // One sequential only tool in the batch forces sequential execution for
    // the whole batch (a mutating tool next to a read only one, say).
    let has_sequential_tool = tool_calls.iter().any(|tc| {
        context
            .tools
            .iter()
            .find(|t| t.name() == tc.name)
            .is_some_and(|t| t.execution_mode() == Some(ToolExecutionMode::Sequential))
    });

    if config.tool_execution == ToolExecutionMode::Sequential || has_sequential_tool {
        execute_tool_calls_sequential(context, assistant, tool_calls, hooks, cancel, sink).await
    } else {
        execute_tool_calls_parallel(context, assistant, tool_calls, hooks, cancel, sink).await
    }
}

async fn execute_tool_calls_sequential(
    context: &AgentContext,
    assistant: &AssistantMessage,
    tool_calls: Vec<ToolCall>,
    hooks: &Arc<dyn AgentHooks>,
    cancel: &CancellationToken,
    sink: &AgentEventSink,
) -> ExecutedToolCallBatch {
    let mut finalized_calls: Vec<FinalizedToolCall> = Vec::new();
    let mut messages: Vec<ToolResultMessage> = Vec::new();

    for tool_call in tool_calls {
        let finalized = match prepare_tool_call(context, assistant, &tool_call, hooks, cancel).await
        {
            Preparation::Immediate { result, is_error } => FinalizedToolCall {
                tool_call,
                result,
                is_error,
            },
            Preparation::Ready { tool, args } => {
                let executed = execute_prepared(&tool, &tool_call, args, cancel, sink).await;
                finalize_executed(tool_call, executed)
            }
        };

        sink.emit(AgentEvent::ToolExecutionEnd {
            tool_call_id: finalized.tool_call.id.clone(),
            tool_name: finalized.tool_call.name.clone(),
            result: finalized.result.clone(),
            is_error: finalized.is_error,
        });
        let message = tool_result_message(&finalized);
        messages.push(message);
        finalized_calls.push(finalized);

        if cancel.is_cancelled() {
            break;
        }
    }

    ExecutedToolCallBatch {
        terminate: should_terminate(&finalized_calls),
        messages,
    }
}

async fn execute_tool_calls_parallel(
    context: &AgentContext,
    assistant: &AssistantMessage,
    tool_calls: Vec<ToolCall>,
    hooks: &Arc<dyn AgentHooks>,
    cancel: &CancellationToken,
    sink: &AgentEventSink,
) -> ExecutedToolCallBatch {
    // Phase 1, prepare sequentially (start events + before hooks run in
    // assistant source order, so permission prompts appear predictably).
    // Preparation results are either finished outcomes or ready to run work.
    enum Entry {
        Finalized(FinalizedToolCall),
        Ready {
            tool: Arc<dyn AgentTool>,
            tool_call: ToolCall,
            args: Value,
        },
    }
    let mut entries: Vec<Entry> = Vec::new();

    for tool_call in tool_calls {
        match prepare_tool_call(context, assistant, &tool_call, hooks, cancel).await {
            Preparation::Immediate { result, is_error } => {
                // Preparation failures resolve immediately. Emit their end
                // event right now, in order.
                sink.emit(AgentEvent::ToolExecutionEnd {
                    tool_call_id: tool_call.id.clone(),
                    tool_name: tool_call.name.clone(),
                    result: result.clone(),
                    is_error,
                });
                entries.push(Entry::Finalized(FinalizedToolCall {
                    tool_call,
                    result,
                    is_error,
                }));
            }
            Preparation::Ready { tool, args } => entries.push(Entry::Ready {
                tool,
                tool_call,
                args,
            }),
        }
        if cancel.is_cancelled() {
            break;
        }
    }

    // Phase 2, run the ready entries concurrently. `ToolExecutionEnd` fires
    // in completion order (that's the point of parallel mode)...
    let mut ordered: Vec<Option<FinalizedToolCall>> = Vec::new();
    let mut running = futures_util::stream::FuturesUnordered::new();

    for entry in entries {
        match entry {
            Entry::Finalized(finalized) => ordered.push(Some(finalized)),
            Entry::Ready {
                tool,
                tool_call,
                args,
            } => {
                let slot = ordered.len();
                ordered.push(None);
                let cancel = cancel.clone();
                let sink = sink.clone();
                running.push(async move {
                    let executed = execute_prepared(&tool, &tool_call, args, &cancel, &sink).await;
                    let finalized = finalize_executed(tool_call, executed);
                    sink.emit(AgentEvent::ToolExecutionEnd {
                        tool_call_id: finalized.tool_call.id.clone(),
                        tool_name: finalized.tool_call.name.clone(),
                        result: finalized.result.clone(),
                        is_error: finalized.is_error,
                    });
                    (slot, finalized)
                });
            }
        }
    }
    while let Some((slot, finalized)) = running.next().await {
        ordered[slot] = Some(finalized);
    }

    // ...but tool result messages are emitted in assistant source order, so
    // the transcript stays aligned with the tool_use blocks.
    let finalized_calls: Vec<FinalizedToolCall> = ordered.into_iter().flatten().collect();
    let mut messages: Vec<ToolResultMessage> = Vec::new();
    for finalized in &finalized_calls {
        let message = tool_result_message(finalized);
        messages.push(message);
    }

    ExecutedToolCallBatch {
        terminate: should_terminate(&finalized_calls),
        messages,
    }
}

/// Outcome of the preflight phase for one tool call.
enum Preparation {
    Immediate {
        result: AgentToolResult,
        is_error: bool,
    },
    Ready {
        tool: Arc<dyn AgentTool>,
        args: Value,
    },
}

async fn prepare_tool_call(
    context: &AgentContext,
    assistant: &AssistantMessage,
    tool_call: &ToolCall,
    hooks: &Arc<dyn AgentHooks>,
    cancel: &CancellationToken,
) -> Preparation {
    let error = |text: String| Preparation::Immediate {
        result: AgentToolResult::failure(text, None),
        is_error: true,
    };

    let Some(tool) = context
        .tools
        .iter()
        .find(|t| t.name() == tool_call.name)
        .cloned()
    else {
        return error(format!("Tool {} not found", tool_call.name));
    };

    // Arguments must at least be a JSON object, field level validation is
    // the tool's own serde deserialization.
    if !tool_call.arguments.is_object() {
        return error(format!(
            "Tool {} arguments must be a JSON object",
            tool_call.name
        ));
    }

    if let Some(before) = hooks.before_tool_call(assistant, tool_call).await {
        if cancel.is_cancelled() {
            return error("Operation aborted".to_string());
        }
        if before.block {
            return error(
                before
                    .reason
                    .unwrap_or_else(|| "Tool execution was blocked".to_string()),
            );
        }
    }
    if cancel.is_cancelled() {
        return error("Operation aborted".to_string());
    }

    Preparation::Ready {
        tool,
        args: tool_call.arguments.clone(),
    }
}

async fn execute_prepared(
    tool: &Arc<dyn AgentTool>,
    tool_call: &ToolCall,
    args: Value,
    cancel: &CancellationToken,
    sink: &AgentEventSink,
) -> (AgentToolResult, bool) {
    sink.emit(AgentEvent::ToolExecutionStart {
        tool_call_id: tool_call.id.clone(),
        tool_name: tool_call.name.clone(),
    });
    let on_update: ToolUpdateFn = {
        let sink = sink.clone();
        let tool_call_id = tool_call.id.clone();
        let tool_name = tool_call.name.clone();
        Arc::new(move |partial| {
            sink.emit(AgentEvent::ToolExecutionUpdate {
                tool_call_id: tool_call_id.clone(),
                tool_name: tool_name.clone(),
                partial,
            });
        })
    };

    if cancel.is_cancelled() {
        return (
            AgentToolResult::failure("Operation aborted".into(), None),
            true,
        );
    }

    let started = std::time::Instant::now();
    tracing::debug!(tool = %tool_call.name, tool_call_id = %tool_call.id, "tool execution start");
    let (result, is_error) = match tool
        .execute(&tool_call.id, args, cancel.clone(), Some(on_update))
        .await
    {
        Ok(result) => (result, false),
        Err(err) => (AgentToolResult::from_tool_error(err), true),
    };
    tracing::info!(
        tool = %tool_call.name,
        duration_ms = started.elapsed().as_millis() as u64,
        is_error,
        "tool executed"
    );
    (result, is_error)
}

fn finalize_executed(
    tool_call: ToolCall,
    (result, is_error): (AgentToolResult, bool),
) -> FinalizedToolCall {
    FinalizedToolCall {
        tool_call,
        result,
        is_error,
    }
}

/// Early termination requires every tool in the batch to ask for it.
fn should_terminate(finalized: &[FinalizedToolCall]) -> bool {
    !finalized.is_empty() && finalized.iter().all(|f| f.result.terminate)
}

fn tool_result_message(finalized: &FinalizedToolCall) -> ToolResultMessage {
    ToolResultMessage {
        tool_call_id: finalized.tool_call.id.clone(),
        tool_name: finalized.tool_call.name.clone(),
        content: finalized.result.content.clone(),
        details: finalized.result.details.clone(),
        is_error: finalized.is_error,
        timestamp: now_ms(),
    }
}
