use std::time::{Duration, Instant};

use cupel_agent::agent_loop::{AgentEventSink, agent_event_channel};
use cupel_agent::{AgentEvent, AgentMessage, AgentToolResult};
use cupel_coding_agent::session::load_transcript;
use cupel_core::types::{AssistantMessageEvent, StopReason, ToolCall};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind,
};

use crate::app::{App, Status};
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
