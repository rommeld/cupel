use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use cupel_agent::agent_loop::{AgentEventSink, agent_event_channel};
use cupel_agent::{Agent, AgentEvent, AgentMessage, AgentOptions, AgentToolResult};
use cupel_coding_agent::session::load_transcript;
use cupel_core::event_stream::{AssistantMessageStream, assistant_message_channel};
use cupel_core::provider::{Provider, Registry};
use cupel_core::types::{
    AssistantContent, AssistantMessage, AssistantMessageEvent, Context, ErrorKind, Model,
    StopReason, StreamOptions, TextContent, ToolCall, Usage, now_ms,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind,
};

use crate::app::{App, AppEvent, Status};
use crate::drain_terminal_events;
use crate::sessions::Sessions;
use crate::transcript::Cell;
use crate::ui::{
    render_sessions,
    tests::{assistant_message, test_app, test_app_with_home},
};

const TOOL_ID: &str = "fixture-tool";
const HISTORY_LINES: usize = 80;

fn start_tool(sink: &AgentEventSink) {
    sink.emit(AgentEvent::MessageUpdate {
        event: AssistantMessageEvent::ToolCallEnd {
            content_index: 0,
            tool_call: ToolCall {
                id: TOOL_ID.into(),
                name: "synthetic".into(),
                arguments: serde_json::json!({}),
                thought_signature: None,
            },
        },
    });
    sink.emit(AgentEvent::ToolExecutionStart {
        tool_call_id: TOOL_ID.into(),
        tool_name: "synthetic".into(),
    });
}

fn delta(sink: &AgentEventSink, text: &str) {
    sink.emit(AgentEvent::MessageUpdate {
        event: AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: text.into(),
        },
    });
}

fn progress(sink: &AgentEventSink, text: &str) {
    sink.emit(AgentEvent::ToolExecutionUpdate {
        tool_call_id: TOOL_ID.into(),
        tool_name: "synthetic".into(),
        partial: AgentToolResult::text(text),
    });
}

fn scroll_up() -> Event {
    Event::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 4,
        row: 4,
        modifiers: KeyModifiers::NONE,
    })
}

fn escape() -> Event {
    Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
}

fn streaming_session(mut app: App) -> (Sessions, AgentEventSink) {
    for i in 0..HISTORY_LINES {
        app.transcript.push(Cell::Notice {
            text: format!("History line {i}"),
        });
    }
    let (events, sink) = agent_event_channel();
    app.run_events = Some(events);
    (Sessions::new(app), sink)
}

#[tokio::test]
async fn scroll_and_cancel_with_agent_events_still_queued() {
    let root = tempfile::tempdir().unwrap();
    let app = test_app_with_home(root.path(), "streaming");
    let path = app.recorder.sessions_dir().unwrap().join("streaming.jsonl");
    app.agent
        .follow_up(AgentMessage::user_text("queued prompt"));
    let (mut sessions, sink) = streaming_session(app);
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();

    start_tool(&sink);
    let mut expected = String::new();
    for i in 0..16_384 {
        let text = format!("{i} ");
        delta(&sink, &text);
        progress(&sink, "in progress");
        expected.push_str(&text);
    }
    sink.emit(AgentEvent::ToolExecutionEnd {
        tool_call_id: TOOL_ID.into(),
        tool_name: "synthetic".into(),
        result: AgentToolResult::text("tool completed"),
        is_error: false,
    });
    let message = assistant_message(&expected, StopReason::Stop, 0);
    sink.emit(AgentEvent::MessageEnd {
        message: message.clone(),
    });

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tx.send(scroll_up()).unwrap();
    tx.send(escape()).unwrap();
    sessions.drain_ready_events().await;
    assert!(
        !path.exists(),
        "one pass must leave the finalized message queued"
    );

    terminal
        .draw(|frame| render_sessions(frame, &mut sessions))
        .unwrap();
    drain_terminal_events(&mut rx, &mut sessions, &mut None);
    assert!(sessions.active().scroll_from_bottom > 0);
    assert_eq!(sessions.active().last_answer, Status::Cancelled);
    assert_eq!(sessions.active().input.text(), "queued prompt");

    sink.emit(AgentEvent::AgentEnd {
        messages: Vec::new(),
    });
    while sessions.active().is_running() {
        sessions.drain_ready_events().await;
    }

    let app = sessions.active();
    assert!(matches!(
        &app.transcript.cells()[HISTORY_LINES..],
        [Cell::Tool { live: None, result: Some(result), .. }, Cell::Answer { text }]
            if result.text == "tool completed" && !result.is_error && *text == expected
    ));
    assert_eq!(app.last_answer, Status::Cancelled);
    assert_eq!(load_transcript(&path).unwrap().1, [message]);
}

const RAW_TRANSPORT_ERROR: &str = "HTTP transport error: fixture connection reset";

struct RetryProvider {
    retry_error: Option<(ErrorKind, &'static str)>,
    calls: AtomicUsize,
}

impl Provider for RetryProvider {
    fn api(&self) -> &str {
        "retry-fixture"
    }

    fn stream(&self, model: &Model, _: Context, _: StreamOptions) -> AssistantMessageStream {
        let (stream, sink) = assistant_message_channel();
        let _ = sink.start();
        let mut reply = AssistantMessage {
            content: Vec::new(),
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
        };
        let error = if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
            Some((ErrorKind::Transport, RAW_TRANSPORT_ERROR))
        } else {
            self.retry_error
        };
        if let Some((kind, text)) = error {
            reply.stop_reason = StopReason::Error;
            reply.error_kind = Some(kind);
            reply.error_message = Some(text.into());
            let _ = sink.error(StopReason::Error, reply);
        } else {
            reply
                .content
                .push(AssistantContent::Text(TextContent::plain("recovered")));
            let _ = sink.text_delta(0, "recovered".into());
            let _ = sink.done(StopReason::Stop, reply);
        }
        stream
    }
}

#[tokio::test]
async fn unsent_steering_returns_to_the_editor_on_abort_or_dispatch_failure() {
    use crate::app::Delivery;
    use cupel_core::types::Api;
    use tokio::sync::Notify;

    #[derive(Default)]
    struct Gate {
        lookup: Notify,
        resume: Notify,
    }
    #[async_trait::async_trait]
    impl cupel_agent::AgentHooks for Gate {
        async fn api_key(&self, _: &str) -> Option<String> {
            self.lookup.notify_one();
            self.resume.notified().await;
            None
        }
    }

    for (api, expected_error) in [
        (None, None),
        (Some("unregistered"), Some("no API provider registered")),
        (Some(Api::ANTHROPIC_MESSAGES), Some("no API key")),
        (
            Some(Api::OPENAI_CODEX_RESPONSES),
            Some("needs a ChatGPT login"),
        ),
    ] {
        let (mut app, requests) = answering_app();
        let model = app.agent.state().model;
        let abort = api.is_none();
        if let Some(api) = api {
            let mut failing = model.clone();
            failing.api = api.into();
            app.agent.set_model(failing);
            if api == Api::OPENAI_CODEX_RESPONSES {
                app.agent.set_api_key(Some("not-a-login-token".into()));
            }
        }
        let gate = Arc::new(Gate::default());
        app.agent
            .set_hooks(Arc::clone(&gate) as Arc<dyn cupel_agent::AgentHooks>);
        app.start_run("original");
        app.send("later", Delivery::Queue);
        app.send("clarify", Delivery::SteerNext);
        app.send("also", Delivery::SteerNext);
        app.on_terminal_event(Event::Paste("draft".into()));
        gate.lookup.notified().await;
        let waiting = crate::ui::tests::draw(&mut app, 80, 20);
        assert!(waiting.contains("Steer next: clarify"), "{waiting}");
        assert!(waiting.contains("Steer next: also"), "{waiting}");
        assert!(waiting.contains("Follow-up: later"), "{waiting}");
        if abort {
            app.on_terminal_event(escape());
        }
        // Only gate this run. An unexpected follow-up must fail the assertion, not hang.
        app.agent.set_hooks(Arc::new(cupel_agent::NoHooks));
        gate.resume.notify_one();
        while app.is_running() {
            let event = app.next_event().await;
            app.on_event(event).await;
        }
        assert_eq!(app.input.text(), "clarify\n\nalso\n\nlater\n\ndraft");
        if let Some(expected_error) = expected_error {
            assert!(
                app.agent
                    .state()
                    .error_message
                    .as_deref()
                    .is_some_and(|e| e.contains(expected_error))
            );
        }
        assert!(requests.lock().unwrap().is_empty());
        assert!(app.agent.pending_inputs().is_empty());
        assert_eq!(
            app.last_answer,
            if abort {
                Status::Cancelled
            } else {
                Status::Failed
            }
        );
        app.agent.set_model(model);
        app.agent.set_api_key(None);
        app.start_run("unrelated");
        while app.is_running() {
            let event = app.next_event().await;
            app.on_event(event).await;
        }
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0]
                .messages
                .iter()
                .cloned()
                .map(AgentMessage::Llm)
                .filter_map(crate::app::prompt_text)
                .collect::<Vec<_>>(),
            ["original", "unrelated"]
        );
    }
}

pub(crate) fn answering_app() -> (App, Arc<std::sync::Mutex<Vec<Context>>>) {
    struct Recorder(Arc<std::sync::Mutex<Vec<Context>>>);
    impl Provider for Recorder {
        fn api(&self) -> &str {
            "recorder"
        }

        fn stream(&self, _: &Model, context: Context, _: StreamOptions) -> AssistantMessageStream {
            self.0.lock().unwrap().push(context);
            let (stream, sink) = assistant_message_channel();
            let AgentMessage::Llm(cupel_core::types::Message::Assistant(reply)) =
                assistant_message("ok", StopReason::Stop, 0)
            else {
                panic!("expected reply")
            };
            assert!(sink.done(StopReason::Stop, reply));
            stream
        }
    }
    let app = test_app();
    let mut model = app.agent.state().model;
    let requests = Arc::default();
    let provider = Recorder(Arc::clone(&requests));
    model.api = provider.api().into();
    let mut registry = Registry::new();
    registry.register(Arc::new(
        cupel_core::providers::anthropic::AnthropicProvider::new(),
    ));
    registry.register(Arc::new(
        cupel_core::providers::openai_codex_responses::OpenAiCodexResponsesProvider::new(),
    ));
    registry.register(Arc::new(provider));
    (
        App::new(
            Agent::new(AgentOptions::new(model, Arc::new(registry))),
            app.meta,
            app.recorder,
        ),
        requests,
    )
}

#[tokio::test]
async fn terminal_failure_starts_the_next_enter_queued_prompt_once() {
    let mut app = test_app();
    let provider = Arc::new(RetryProvider {
        retry_error: None,
        calls: AtomicUsize::new(0),
    });
    let mut model = app.agent.state().model;
    model.api = provider.api().into();
    let mut registry = Registry::new();
    registry.register(Arc::<RetryProvider>::clone(&provider));
    let mut options = AgentOptions::new(model, Arc::new(registry));
    options.retry.max_retries = 0;
    app.agent = Agent::new(options);
    app.start_run("first");
    app.on_terminal_event(Event::Paste("next".into()));
    app.on_terminal_event(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    while app.is_running() {
        let event = app.next_event().await;
        app.on_event(event).await;
    }
    assert_eq!(provider.calls.load(Ordering::Relaxed), 2);
    assert_eq!(app.last_answer, Status::Done);
    assert!(app.input.is_empty());
    assert_eq!(
        app.agent
            .state()
            .messages
            .into_iter()
            .filter_map(crate::app::prompt_text)
            .collect::<Vec<_>>(),
        ["first", "next"]
    );
}

#[tokio::test]
async fn transport_errors_only_reach_the_transcript_if_retries_fail() {
    const FAILURE_NOTICE: &str = "Connection to the provider failed. Please try again.";
    fn errors(app: &App) -> Vec<&str> {
        app.transcript
            .cells()
            .iter()
            .filter_map(|cell| match cell {
                Cell::Error { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    const OTHER_ERROR: &str = "Persistent response ended without replayable output items";
    for (retry_error, expected_errors) in [
        (None, &[][..]),
        (
            Some((ErrorKind::Transport, RAW_TRANSPORT_ERROR)),
            &[FAILURE_NOTICE][..],
        ),
        (
            Some((
                ErrorKind::NonReplayable,
                "Persistent response interrupted: HTTP transport error: fixture connection reset",
            )),
            &[FAILURE_NOTICE][..],
        ),
        (
            Some((ErrorKind::NonReplayable, OTHER_ERROR)),
            &[OTHER_ERROR][..],
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let app = test_app_with_home(root.path(), "retry");
        let path = app.recorder.sessions_dir().unwrap().join("retry.jsonl");
        let provider = Arc::new(RetryProvider {
            retry_error,
            calls: AtomicUsize::new(0),
        });
        let mut model = app.agent.state().model;
        model.api = provider.api().into();
        let mut registry = Registry::new();
        registry.register(Arc::<RetryProvider>::clone(&provider));
        let registry = Arc::new(registry);
        let mut options = AgentOptions::new(model.clone(), Arc::clone(&registry));
        options.retry.max_retries = 1;
        options.retry.base_delay_ms = 0;
        let mut app = App::new(Agent::new(options), app.meta, app.recorder);
        app.start_run("hello");

        let mut retries = 0;
        while app.is_running() {
            let event = app.next_event().await;
            let retry = matches!(event, AppEvent::Agent(Some(AgentEvent::AutoRetry { .. })));
            app.on_event(event).await;
            assert!(!app.transcript.cells().iter().any(|cell| matches!(cell,
                Cell::Error { text } | Cell::Notice { text } if text.contains(RAW_TRANSPORT_ERROR)
            )));
            if retry {
                retries += 1;
                assert_eq!(app.activity_label(), "retrying");
                assert!(
                    errors(&app).is_empty(),
                    "the failed attempt must not be shown"
                );
                assert!(app.transcript.cells().iter().any(|cell| matches!(cell,
                    Cell::Notice { text } if text == "retrying in 0.0s (attempt 1/1)"
                )));
            }
        }
        assert_eq!(retries, 1);
        assert_eq!(provider.calls.load(Ordering::Relaxed), 2);
        assert_eq!(errors(&app), expected_errors);
        assert_eq!(
            app.last_answer,
            if retry_error.is_none() {
                Status::Done
            } else {
                Status::Failed
            }
        );
        if retry_error.is_none() {
            assert!(app.transcript.cells().iter().any(|cell| matches!(cell,
                Cell::Answer { text } if text == "recovered"
            )));
        }

        let mut options = AgentOptions::new(model, registry);
        options.messages = load_transcript(&path).unwrap().1;
        let resumed = App::new(Agent::new(options), app.meta, app.recorder);
        assert_eq!(errors(&resumed), expected_errors);
    }
}

/// Preload the backlog so every receive is ready until the consumer catches up.
/// Queue input just after the point where a turn would check terminal events.
#[tokio::test]
#[ignore = "manual latency measurement; run in release mode with --nocapture"]
async fn measure_streaming_passes() {
    for pairs in [32_usize, 4_096, 65_536] {
        for _ in 0..5 {
            let (mut sessions, sink) = streaming_session(test_app());
            let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let mut draw = |sessions: &mut Sessions| {
                terminal
                    .draw(|frame| render_sessions(frame, sessions))
                    .unwrap();
            };
            draw(&mut sessions);

            start_tool(&sink);
            let snapshot = "working through the fixture output\n".repeat(128);
            for i in 0..pairs {
                let text = if (i + 1).is_multiple_of(64) {
                    "x\n"
                } else {
                    "x"
                };
                delta(&sink, text);
                progress(&sink, &snapshot);
            }
            let start = Instant::now();
            tx.send(scroll_up()).unwrap();
            tx.send(escape()).unwrap();
            sessions.drain_ready_events().await;
            let first_drain = start.elapsed();
            draw(&mut sessions);
            let mut pending = None;
            drain_terminal_events(&mut rx, &mut sessions, &mut pending);
            assert!(sessions.active().scroll_from_bottom > 0);
            assert_eq!(sessions.active().last_answer, Status::Cancelled);
            let cancel_dispatch = start.elapsed();
            let pass = Instant::now();
            sessions.drain_ready_events().await;
            let second_drain = pass.elapsed();
            draw(&mut sessions);
            let scroll_frame = start.elapsed();

            sink.emit(AgentEvent::AgentEnd {
                messages: Vec::new(),
            });
            let mut max_drain = first_drain.max(second_drain);
            let mut frames = 2;
            while sessions.active().is_running() {
                let pass = Instant::now();
                sessions.drain_ready_events().await;
                max_drain = max_drain.max(pass.elapsed());
                draw(&mut sessions);
                frames += 1;
            }
            let ms = |d: Duration| d.as_secs_f64() * 1_000.0;
            eprintln!(
                "{pairs} pairs: first/max drain {:.2}/{:.2} ms, scroll frame {:.2} ms, Esc dispatch {:.2} ms, {:.2} ms to finish ({frames} frames)",
                ms(first_drain),
                ms(max_drain),
                ms(scroll_frame),
                ms(cancel_dispatch),
                ms(start.elapsed()),
            );
        }
    }
}
