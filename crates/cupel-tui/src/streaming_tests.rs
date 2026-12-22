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
    let mut app = test_app_with_home(root.path(), "streaming");
    let path = app.recorder.sessions_dir().unwrap().join("streaming.jsonl");
    app.queued.push("queued prompt".into());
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
