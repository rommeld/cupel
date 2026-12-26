//! The low level agent loop, stream an assistant response, execute its tool
//! calls, feed the results back, repeat until the model stops asking for
//! tools (and no queued messages remain).
//!
//! Cloning the whole message per delta is
//! wasteful in Rust, instead `MessageUpdate` carries the raw
//! provider event and consumers accumulate exactly the state they render.

use std::sync::Arc;

use futures_util::StreamExt as _;
use futures_util::future::{Either, join_all, ready};
use tokio_util::sync::CancellationToken;

use cupel_core::{
    error::{InferenceError, MessageStreamError},
    event_stream::AssistantMessageStream,
    provider::Registry,
    providers::error_message,
    types::{
        AssistantContent, AssistantMessage, AssistantMessageEvent, Context, ErrorKind, Message,
        StopReason, StreamOptions, ToolCall, ToolResultMessage, now_ms,
    },
};

use crate::agent::RunInput;
use crate::compaction;
use crate::refold;
use crate::request::{self, RequestBudget};
use crate::types::{
    AgentContext, AgentEvent, AgentHooks, AgentLoopConfig, AgentMessage, AgentTool,
    AgentToolResult, CompactionReason, ToolError, ToolExecutionMode, ToolUpdateFn,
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
    context: AgentContext,
    config: AgentLoopConfig,
    hooks: Arc<dyn AgentHooks>,
    registry: Arc<Registry>,
    cancel: CancellationToken,
    sink: AgentEventSink,
) -> Vec<AgentMessage> {
    run_with_input(
        prompts,
        context,
        config,
        RunInput::new(hooks),
        registry,
        cancel,
        sink,
    )
    .await
}

pub(crate) async fn run_with_input(
    prompts: Vec<AgentMessage>,
    mut context: AgentContext,
    config: AgentLoopConfig,
    input: RunInput,
    registry: Arc<Registry>,
    cancel: CancellationToken,
    sink: AgentEventSink,
) -> Vec<AgentMessage> {
    let hooks = input.hooks();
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
    let mut new_messages = Vec::new();
    if !prompts.is_empty() {
        hooks.on_user_messages(&prompts).await;
    }

    for prompt in prompts {
        record_message(&mut context, &mut new_messages, &sink, prompt);
    }

    run_loop(
        context,
        &mut new_messages,
        config,
        input,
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
    input: RunInput,
    registry: Arc<Registry>,
    cancel: CancellationToken,
    sink: &AgentEventSink,
) {
    let hooks = input.hooks();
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
    let mut idle = input.starts_idle();

    // Outer loop, restarts when follow up messages arrive after the agent
    // would otherwise stop.
    loop {
        // Inner loop, one iteration = one "turn" (assistant response plus
        // its tool executions).
        loop {
            let mut messages = hooks.steering_messages().await;
            let allow_follow_up = idle && messages.is_empty();
            let mut batch = input.snapshot(allow_follow_up);
            let mut follow_up = false;
            if allow_follow_up && (batch.messages.is_empty() || batch.follow_up) {
                messages = hooks.follow_up_messages().await;
                follow_up = !messages.is_empty();
                batch = input.snapshot(allow_follow_up);
            }
            if idle && messages.is_empty() && batch.messages.is_empty() {
                return;
            }
            let request_messages = hooks.request_messages().await;
            let retry_limit = recovery_limit.take();
            let scheduled = turns_since_rebuild >= refold::CHUNK_TURNS;
            if scheduled {
                turns_since_rebuild = 0;
            }
            let turn = cancel.child_token();
            let credentials = tokio::sync::OnceCell::new();
            let dispatched = loop {
                let mut pending = messages.clone();
                pending.append(&mut batch.messages);
                let scope = RequestScope {
                    config: &config,
                    hooks,
                    registry: &registry,
                    cancel: &turn,
                    sink,
                    extra: &request_messages,
                    pending: &pending,
                    budget: &budget,
                    checkout,
                };
                let (request, options, tokens, tail_tokens) = match scope
                    .prepare_dispatch(
                        &mut context,
                        &mut closed_prefix,
                        retry_limit,
                        scheduled,
                        &credentials,
                    )
                    .await
                {
                    Ok(prepared) => prepared,
                    Err(error) => break Err(error),
                };
                let started = input.dispatch(&batch, || {
                    if turn.is_cancelled() {
                        return Err(InferenceError::Aborted);
                    }
                    let measured = hooks.request_metrics().then(|| {
                        let prefix = serde_json::to_vec(&(&request.system_prompt, &request.tools));
                        let full = serde_json::to_vec(&request);
                        (
                            prefix.map_or(0, |bytes| bytes.len()),
                            full.map_or(0, |bytes| bytes.len()),
                        )
                    });
                    let stream = registry.stream(&config.model, request, options)?;
                    if let Some((fixed_prefix_bytes, request_bytes)) = measured {
                        sink.emit(AgentEvent::RequestMetrics {
                            context_tokens: tokens,
                            fixed_prefix_bytes,
                            request_bytes,
                            tail_tokens,
                        });
                    }
                    Ok(stream)
                });
                match started {
                    Err(error) => break Err(error),
                    Ok(None) => {
                        batch = input.snapshot(allow_follow_up);
                        if idle && messages.is_empty() && batch.messages.is_empty() {
                            return;
                        }
                    }
                    Ok(Some((stream, reserved))) => break Ok((stream, tokens, pending, reserved)),
                }
            };
            idle = false;
            sink.emit(AgentEvent::TurnStart);
            let (response, dispatched_tokens) = match dispatched {
                Ok((stream, tokens, pending, reserved)) => {
                    let acknowledge = async |unsent| {
                        if unsent {
                            input.restore_unsent(reserved);
                            return;
                        }
                        if follow_up || batch.follow_up {
                            sink.emit(AgentEvent::FollowUpStart);
                        }
                        if !pending.is_empty() {
                            hooks.on_user_messages(&pending).await;
                        }
                        for message in pending {
                            record_message(&mut context, new_messages, sink, message);
                        }
                    };
                    (
                        stream_assistant_response(&input, sink, stream, &turn, acknowledge).await,
                        Some(tokens),
                    )
                }
                Err(error) => (Err(error), None),
            };
            let mut message = response.unwrap_or_else(|error| error_message(&config.model, &error));
            if turn.is_cancelled() && message.stop_reason != StopReason::Aborted {
                message.stop_reason = StopReason::Aborted;
                message.error_kind = Some(ErrorKind::Aborted);
                message.error_message = Some(InferenceError::Aborted.to_string());
            }
            let interrupted = turn.is_cancelled() && !cancel.is_cancelled();
            if interrupted {
                sink.emit(AgentEvent::SteeringInterrupted);
            }
            let reply = AgentMessage::Llm(Message::Assistant(message.clone()));
            hooks.observe_final_message(&reply);
            record_message(&mut context, new_messages, sink, reply.clone());
            let failed = matches!(message.stop_reason, StopReason::Error | StopReason::Aborted);
            let batch = if failed {
                ExecutedToolCallBatch::default()
            } else {
                execute_tool_calls(
                    &context,
                    &message,
                    config.tool_execution,
                    hooks,
                    &cancel,
                    sink,
                )
                .await
            };
            for result in &batch.messages {
                record_message(
                    &mut context,
                    new_messages,
                    sink,
                    AgentMessage::Llm(Message::ToolResult(result.clone())),
                );
            }
            sink.emit(AgentEvent::TurnEnd {
                message: Box::new(reply),
                tool_results: batch.messages.clone(),
            });

            if cancel.is_cancelled() {
                return;
            }

            // Steering cut this reply short. The partial reply stays in the transcript
            // but never goes over the wire again (aborted turns are skipped when
            // messages are converted for the provider). Its tool calls were never
            // executed. The next request carries the steering messages instead.
            if interrupted {
                tracing::info!("reply interrupted by steering");
                // Request again even if the user took the message back in the
                // meantime, the interrupted reply still needs an answer.
                continue;
            }

            if failed {
                tracing::warn!(
                    stop_reason = ?message.stop_reason,
                    error = message.error_message.as_deref().unwrap_or(""),
                    "turn failed"
                );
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

            if hooks
                .should_stop_after_turn(&message, &batch.messages)
                .await
            {
                break;
            }

            if !batch.continue_turns {
                break;
            }
        }

        idle = true;
    }
}

struct RequestScope<'a> {
    config: &'a AgentLoopConfig,
    hooks: &'a dyn AgentHooks,
    registry: &'a Arc<Registry>,
    cancel: &'a CancellationToken,
    sink: &'a AgentEventSink,
    extra: &'a [AgentMessage],
    pending: &'a [AgentMessage],
    budget: &'a RequestBudget,
    checkout: Option<&'a str>,
}

impl RequestScope<'_> {
    async fn prepare_dispatch(
        &self,
        context: &mut AgentContext,
        prefix: &mut Option<refold::Prefix>,
        retry_limit: Option<u64>,
        scheduled: bool,
        credentials: &tokio::sync::OnceCell<Option<String>>,
    ) -> Result<(Context, StreamOptions, u64, u64), InferenceError> {
        let (request, tokens, tail_tokens) = self
            .prepare(context, prefix, retry_limit, scheduled)
            .await?;
        if let Some(problem) = self.hooks.model_request_problem().await {
            return Err(InferenceError::Config(problem));
        }
        let api_key = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(InferenceError::Aborted),
            key = credentials.get_or_init(|| self.hooks.api_key(self.config.model.provider.as_str())) => key.clone().or_else(|| self.config.api_key.clone()),
        };
        let options = stream_options(
            self.config,
            api_key,
            self.cancel,
            self.budget.output_room(tokens),
        );
        Ok((request, options, tokens, tail_tokens))
    }

    async fn render_for_budget(
        &self,
        context: &AgentContext,
        prefix: Option<&refold::Prefix>,
        sufficient: impl FnOnce(u64) -> bool,
    ) -> (Context, u64, u64) {
        let mut request =
            request::render(context, self.hooks, self.pending, self.extra, prefix, true).await;
        let (tokens, tail_tokens) =
            request::measure_and_append_tail(&mut request, self.hooks, &self.config.model);
        if !sufficient(tokens) && prefix.is_some_and(|prefix| !prefix.turn_labels.is_empty()) {
            // T labels invite future folds but are not needed to interpret this
            // request. Keep the paired O labels and preview references intact.
            let mut unlabelled =
                request::render(context, self.hooks, self.pending, self.extra, prefix, false).await;
            let (unlabelled_tokens, tail) =
                request::measure_and_append_tail(&mut unlabelled, self.hooks, &self.config.model);
            if unlabelled_tokens < tokens {
                return (unlabelled, unlabelled_tokens, tail);
            }
        }
        (request, tokens, tail_tokens)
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
    ) -> Result<(Context, u64, u64), InferenceError> {
        if self.cancel.is_cancelled() {
            return Err(InferenceError::Aborted);
        }
        let acceptable =
            |tokens| self.budget.fits(tokens) && retry_limit.is_none_or(|limit| tokens < limit);
        if scheduled {
            *prefix = self.prefix(context);
        }
        let (mut request, mut tokens, mut tail_tokens) = self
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
                (request, tokens, tail_tokens) = self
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
                let (folded, folded_tokens, folded_tail) = self
                    .render_for_budget(&candidate, candidate_prefix.as_ref(), target)
                    .await;
                if folded_tokens < tokens {
                    *context = candidate;
                    *prefix = candidate_prefix;
                    request = folded;
                    tokens = folded_tokens;
                    tail_tokens = folded_tail;
                }
            }
        }
        if target(tokens) || (!rebuilt && acceptable(tokens)) {
            return Ok((request, tokens, tail_tokens));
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
                let Some((compacted, after, tail, succeeded)) = self
                    .checkpoint(context, prefix, tokens, retry_limit, last)
                    .await
                else {
                    break;
                };
                (request, tokens, tail_tokens) = (compacted, after, tail);
                if acceptable(tokens) || !succeeded || self.cancel.is_cancelled() {
                    break;
                }
            }
        }
        if self.cancel.is_cancelled() {
            return Err(InferenceError::Aborted);
        }
        if acceptable(tokens) {
            Ok((request, tokens, tail_tokens))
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
            &request::render(
                &protected,
                self.hooks,
                self.pending,
                self.extra,
                None,
                false,
            )
            .await,
        ))
    }

    async fn checkpoint(
        &self,
        context: &mut AgentContext,
        prefix: &mut Option<refold::Prefix>,
        before: u64,
        retry_limit: Option<u64>,
        last_attempt: bool,
    ) -> Option<(Context, u64, u64, bool)> {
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
        let usage = match &outcome {
            Ok((outcome, _)) => outcome.usage.as_ref(),
            Err(error) => error.usage(),
        };
        let model = &self.config.model;
        let usage_record = usage.map(|usage| AgentMessage::metadata(
            compaction::USAGE_RECORD_KIND,
            serde_json::json!({"provider": model.provider.as_str(), "model": model.id, "usage": usage}),
            now_ms(),
        ));
        if let Some(record) = &usage_record {
            self.hooks.observe_final_message(record);
        }
        let candidate_prefix = self.prefix(&candidate);
        let (request, after, tail) = self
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
        let usage = usage.cloned();
        let (error, summary, record) = match outcome {
            Ok((outcome, record)) if reduced => {
                let fits = self.budget.fits(after) && retry_limit.is_none_or(|limit| after < limit);
                let error = (last_attempt && !fits).then(|| format!("partial reduction ({before} to {after} estimated tokens); the request still does not fit"));
                (error, outcome.summary, record)
            }
            Ok(_) => (
                Some("checkpoint did not reduce the rendered request".into()),
                None,
                None,
            ),
            Err(error) => (Some(error.to_string()), None, None),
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
            usage,
            messages: context.messages.clone(),
        });
        // All frontends persist MessageEnd. Record reported usage whether or
        // not coverage advanced, then record coverage only if installed.
        for message in usage_record.into_iter().chain(record) {
            context.messages.push(message.clone());
            self.sink.emit(AgentEvent::MessageEnd { message });
        }
        reduced.then_some((request, after, tail, succeeded))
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

fn stream_options(
    config: &AgentLoopConfig,
    api_key: Option<String>,
    cancel: &CancellationToken,
    output_room: Option<u64>,
) -> StreamOptions {
    StreamOptions {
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
        signal: Some(cancel.child_token()),
        session_id: config.session_id.clone(),
        reasoning: config.thinking_level,
        ..StreamOptions::default()
    }
}

async fn stream_assistant_response(
    input: &RunInput,
    sink: &AgentEventSink,
    mut stream: AssistantMessageStream,
    cancel: &CancellationToken,
    acknowledge: impl AsyncFnOnce(bool),
) -> Result<AssistantMessage, InferenceError> {
    // One wait for the whole reply. pin! fixes the future in place, so each pass of
    // the loop below polls the same wait through `&mut` instead of starting a new one.
    let mut steering = core::pin::pin!(input.steering_arrived());
    let mut cancellation_deadline = core::pin::pin!(async {
        cancel.cancelled().await;
        tokio::time::sleep(core::time::Duration::from_secs(1)).await;
    });

    let mut acknowledge = Some(acknowledge);
    let message = loop {
        let event = tokio::select! {
            biased;
            () = &mut cancellation_deadline => Err(InferenceError::Aborted),
            () = &mut steering, if !cancel.is_cancelled() => {
                cancel.cancel();
                continue;
            }
            event = stream.next() => event.ok_or_else(|| InferenceError::from(MessageStreamError::ClosedBeforeTerminalEvent)),
        };
        if let Some(acknowledge) = acknowledge.take() {
            let unsent = matches!(
                &event,
                Ok(AssistantMessageEvent::Error { error, .. })
                    if error.error_kind == Some(ErrorKind::Config)
            );
            acknowledge(unsent).await;
        }
        match event? {
            AssistantMessageEvent::Start => {}
            AssistantMessageEvent::Done { message, .. }
            | AssistantMessageEvent::Error { error: message, .. } => break message,
            other if !cancel.is_cancelled() => {
                sink.emit(AgentEvent::MessageUpdate { event: other });
            }
            _ => {}
        }
    };
    input.hooks().observe_usage(Some(&message.usage)).await;
    Ok(message)
}

fn record_message(
    context: &mut AgentContext,
    new_messages: &mut Vec<AgentMessage>,
    sink: &AgentEventSink,
    message: AgentMessage,
) {
    context.messages.push(message.clone());
    new_messages.push(message.clone());
    sink.emit(AgentEvent::MessageEnd { message });
}

#[derive(Default)]
struct ExecutedToolCallBatch {
    messages: Vec<ToolResultMessage>,
    continue_turns: bool,
}

struct FinalizedToolCall {
    tool_call_id: String,
    tool_name: String,
    result: AgentToolResult,
    is_error: bool,
}

async fn execute_tool_calls(
    context: &AgentContext,
    assistant: &AssistantMessage,
    mode: ToolExecutionMode,
    hooks: &dyn AgentHooks,
    cancel: &CancellationToken,
    sink: &AgentEventSink,
) -> ExecutedToolCallBatch {
    let calls: Vec<_> = assistant
        .content
        .iter()
        .filter_map(|block| {
            let AssistantContent::ToolCall(call) = block else {
                return None;
            };
            let tool = context.tools.iter().find(|tool| tool.name() == call.name);
            Some((call, tool.map(Arc::as_ref)))
        })
        .collect();
    // One sequential only tool in the batch forces sequential execution for
    // the whole batch (a mutating tool next to a read only one, say).
    let sequential = mode == ToolExecutionMode::Sequential
        || calls.iter().any(|(_, tool)| {
            tool.is_some_and(|t| t.execution_mode() == Some(ToolExecutionMode::Sequential))
        });
    let mut finalized = Vec::new();
    let mut pending = Vec::new();
    for (call, tool) in calls {
        let work = match prepare_tool_call(tool, assistant, call, hooks, cancel).await {
            Ok(tool) => Either::Left(execute_prepared(tool, call, cancel, sink)),
            Err(error) => Either::Right(ready(finalize(call, Err(error), sink))),
        };
        if sequential {
            finalized.push(work.await);
        } else {
            pending.push(work);
        }
    }
    let finalized = if sequential {
        finalized
    } else {
        join_all(pending).await
    };

    ExecutedToolCallBatch {
        continue_turns: finalized.iter().any(|call| !call.result.terminate),
        messages: finalized.into_iter().map(tool_result_message).collect(),
    }
}

async fn prepare_tool_call<'a>(
    tool: Option<&'a dyn AgentTool>,
    assistant: &AssistantMessage,
    tool_call: &ToolCall,
    hooks: &dyn AgentHooks,
    cancel: &CancellationToken,
) -> Result<&'a dyn AgentTool, ToolError> {
    if cancel.is_cancelled() {
        return Err("Operation aborted".into());
    }
    let tool = tool.ok_or_else(|| format!("Tool {} not found", tool_call.name))?;

    // Arguments must at least be a JSON object, field level validation is
    // the tool's own serde deserialization.
    if !tool_call.arguments.is_object() {
        return Err(format!("Tool {} arguments must be a JSON object", tool_call.name).into());
    }

    let before = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err("Operation aborted".into()),
        before = hooks.before_tool_call(assistant, tool_call) => before,
    };
    if let Some(blocked) = before.filter(|before| before.block) {
        return Err(blocked
            .reason
            .unwrap_or_else(|| "Tool execution was blocked".into())
            .into());
    }
    Ok(tool)
}

async fn execute_prepared(
    tool: &dyn AgentTool,
    tool_call: &ToolCall,
    cancel: &CancellationToken,
    sink: &AgentEventSink,
) -> FinalizedToolCall {
    if cancel.is_cancelled() {
        return finalize(tool_call, Err("Operation aborted".into()), sink);
    }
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

    let started = std::time::Instant::now();
    tracing::debug!(tool = %tool_call.name, tool_call_id = %tool_call.id, "tool execution start");
    let result = tool
        .execute(
            &tool_call.id,
            tool_call.arguments.clone(),
            cancel.clone(),
            Some(on_update),
        )
        .await;
    tracing::info!(
        tool = %tool_call.name,
        duration_ms = started.elapsed().as_millis() as u64,
        is_error = result.is_err(),
        "tool executed"
    );
    finalize(tool_call, result, sink)
}

fn finalize(
    tool_call: &ToolCall,
    outcome: Result<AgentToolResult, ToolError>,
    sink: &AgentEventSink,
) -> FinalizedToolCall {
    let failed = outcome.is_err();
    let result = outcome.unwrap_or_else(AgentToolResult::from_tool_error);
    let is_error = failed
        || (tool_call.name == "code"
            && result
                .details
                .as_ref()
                .is_some_and(|details| details["scriptFailed"] == true));
    sink.emit(AgentEvent::ToolExecutionEnd {
        tool_call_id: tool_call.id.clone(),
        tool_name: tool_call.name.clone(),
        result: result.clone(),
        is_error,
    });
    FinalizedToolCall {
        tool_call_id: tool_call.id.clone(),
        tool_name: tool_call.name.clone(),
        result,
        is_error,
    }
}

fn tool_result_message(finalized: FinalizedToolCall) -> ToolResultMessage {
    ToolResultMessage {
        tool_call_id: finalized.tool_call_id,
        tool_name: finalized.tool_name,
        content: finalized.result.content,
        details: finalized.result.details,
        is_error: finalized.is_error,
        timestamp: now_ms(),
    }
}
