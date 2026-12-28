//! Plain mode, a line based REPL on a TTY, or one prompt from piped stdin.
//!
//! Used when stdout is not a terminal (pipes, CI) or with plain mode. Output
//! is unstyled and can be captured; `/clear` only affects an interactive terminal.

use std::io::{IsTerminal as _, Write as _};
use std::path::Path;

use futures_util::StreamExt as _;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _};

use cupel_agent::{Agent, AgentEvent, AgentEventStream, AgentMessage};
use cupel_core::types::{AssistantMessageEvent, Message, StopReason, ToolResultContent};

use crate::modes::SessionMeta;
#[cfg(unix)]
use crate::modes::TerminationSignals;
use crate::program_status::{Record, RecordId, Reporter, State};
use crate::session::SessionRecorder;

mod trajectory;
use trajectory::Trajectory;

struct PlainStatus {
    reporter: Reporter,
    record: Record,
}

impl PlainStatus {
    fn new(meta: &SessionMeta, session_id: &str) -> Self {
        Self {
            reporter: Reporter::for_stdout(),
            record: Record {
                id: RecordId::session(session_id, &meta.cwd),
                state: State::Idle,
                title: None,
                message: None,
            },
        }
    }

    fn set(&mut self, state: State) {
        self.record.state = state;
        self.reporter
            .sync(&mut std::io::stdout().lock(), [self.record.clone()]);
    }
}

enum PlainError {
    Run(String),
    Output(std::io::Error),
    #[cfg(unix)]
    Signal(i32),
}

fn write_output(
    mut writer: impl std::io::Write,
    args: std::fmt::Arguments<'_>,
) -> std::io::Result<()> {
    writer.write_fmt(args)?;
    writer.flush()
}

fn output(args: std::fmt::Arguments<'_>) -> Result<(), PlainError> {
    write_output(std::io::stdout().lock(), args).map_err(PlainError::Output)
}

#[derive(Debug, PartialEq, Eq)]
enum PlainCommand {
    Quit,
    Help,
    Clear,
    Undo(crate::undo::UndoCommand),
    TuiOnly,
    Prompt,
}

fn plain_command(name: &str) -> PlainCommand {
    match name {
        "quit" | "exit" => PlainCommand::Quit,
        "help" => PlainCommand::Help,
        "clear" => PlainCommand::Clear,
        "changes" => PlainCommand::Undo(crate::undo::UndoCommand::Changes),
        "undo" => PlainCommand::Undo(crate::undo::UndoCommand::Undo),
        _ if crate::commands::BUILTIN_COMMANDS
            .iter()
            .any(|command| command.name == name) =>
        {
            PlainCommand::TuiOnly
        }
        _ => PlainCommand::Prompt,
    }
}

// Keep exactly one blank line between reasoning and the next output.
// Deltas may split the final newlines across multiple events.
fn reasoning_newlines(previous: usize, delta: &str) -> usize {
    if delta.bytes().all(|byte| byte == b'\n') {
        (previous + delta.len()).min(2)
    } else {
        delta
            .bytes()
            .rev()
            .take_while(|byte| *byte == b'\n')
            .count()
            .min(2)
    }
}

fn reasoning_separator(newlines: usize) -> &'static str {
    match newlines {
        0 => "\n\n",
        1 => "\n",
        _ => "",
    }
}

fn turn_failure(reason: StopReason, message: Option<&str>) -> Option<String> {
    let fallback = match reason {
        StopReason::Error => "model request failed",
        StopReason::Aborted => "model request aborted",
        _ => return None,
    };
    Some(
        message
            .filter(|text| !text.is_empty())
            .unwrap_or(fallback)
            .to_string(),
    )
}

async fn read_prompt(
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    piped: bool,
) -> Result<Option<String>, String> {
    let mut text = String::new();
    let bytes = if piped {
        reader.read_to_string(&mut text).await
    } else {
        reader.read_line(&mut text).await
    }
    .map_err(|error| error.to_string())?;
    Ok((bytes != 0).then_some(text))
}

pub async fn run(
    mut agent: Agent,
    meta: &SessionMeta,
    mut recorder: SessionRecorder,
    trajectory_path: Option<&Path>,
) -> Result<(), String> {
    let mut events = None;
    let benchmark = trajectory::BenchmarkEnvironment::for_session(&recorder, trajectory_path)?;
    let mut trajectory = trajectory_path
        .map(|path| Trajectory::new(&agent, meta, &recorder, path, benchmark))
        .transpose()?;
    let mut status = PlainStatus::new(meta, recorder.session_id());
    status.set(State::Idle);
    let result = run_session(
        &mut agent,
        meta,
        &mut recorder,
        trajectory.as_mut(),
        &mut events,
        &mut status,
    )
    .await;
    if result.is_err() {
        agent.abort();
    }
    match &result {
        Ok(()) => {} // Leave the last done/error report intact at EOF or /quit.
        Err(PlainError::Run(_)) => status.set(State::Error),
        Err(PlainError::Output(error)) if error.kind() == std::io::ErrorKind::BrokenPipe => {
            status.set(State::Idle);
        }
        Err(PlainError::Output(_)) => status.set(State::Error),
        #[cfg(unix)]
        Err(PlainError::Signal(_)) => status.set(State::Idle),
    }
    // Cancellation must finish killing detached tool process groups before
    // exit. Keep the stream so finalized messages are not lost on shutdown.
    agent.wait_for_idle().await;
    if let Some(mut events) = events {
        while let Some(event) = events.next().await {
            record_event(&mut recorder, trajectory.as_mut(), &event);
        }
    }
    recorder.end_session().await;

    let export = trajectory_path
        .zip(trajectory)
        .map_or(Ok(()), |(path, trajectory)| {
            trajectory
                .write(path)
                .map_err(|error| format!("cannot export trajectory to {}: {error}", path.display()))
        });
    let report_export_error = || {
        if let Err(error) = &export {
            let _ = writeln!(std::io::stderr().lock(), "error: {error}");
        }
    };
    match result {
        Ok(()) => export,
        Err(PlainError::Output(error)) if error.kind() == std::io::ErrorKind::BrokenPipe => export,
        Err(PlainError::Output(error)) => {
            report_export_error();
            Err(format!("failed to write plain-mode output: {error}"))
        }
        Err(PlainError::Run(error)) => {
            report_export_error();
            Err(error)
        }
        #[cfg(unix)]
        Err(PlainError::Signal(signal)) => {
            report_export_error();
            std::process::exit(128 + signal)
        }
    }
}

fn record_event(
    recorder: &mut SessionRecorder,
    trajectory: Option<&mut Trajectory>,
    event: &AgentEvent,
) {
    if let Some(trajectory) = trajectory {
        trajectory.record(event);
    }
    match event {
        AgentEvent::MessageEnd { message } => recorder.record(message),
        AgentEvent::AgentEnd { .. } => recorder.on_agent_end(),
        _ => {}
    }
}

async fn run_session(
    agent: &mut Agent,
    meta: &SessionMeta,
    recorder: &mut SessionRecorder,
    mut trajectory: Option<&mut Trajectory>,
    active_events: &mut Option<AgentEventStream>,
    status: &mut PlainStatus,
) -> Result<(), PlainError> {
    output(format_args!(
        "cupel - {} ({})\n",
        meta.model_name, meta.provider
    ))?;
    let tools = agent
        .tools()
        .iter()
        .map(|tool| tool.name())
        .collect::<Vec<_>>()
        .join(", ");
    output(format_args!(
        "tools: {tools} | cwd: {} | 'exit' to quit\n\n",
        meta.cwd
    ))?;
    // Non empty history at startup = a resumed session (seeded via
    // AgentOptions.messages in main).
    let restored = agent.state().messages.len();
    if restored > 0 {
        output(format_args!("resumed session ({restored} messages)\n\n"))?;
    }

    #[cfg(unix)]
    let mut signals =
        TerminationSignals::new().map_err(|error| PlainError::Run(error.to_string()))?;
    let mut last_run_error = None;
    let piped = !std::io::stdin().is_terminal();
    let mut reader = tokio::io::BufReader::new(tokio::io::stdin());
    loop {
        if !piped {
            output(format_args!("> "))?;
        }

        #[cfg(unix)]
        let read = tokio::select! {
            biased;
            signal = signals.recv() => return Err(PlainError::Signal(signal)),
            read = read_prompt(&mut reader, piped) => read.map_err(PlainError::Run)?,
        };
        #[cfg(not(unix))]
        let read = read_prompt(&mut reader, piped)
            .await
            .map_err(PlainError::Run)?;
        let Some(line) = read else {
            break; // EOF (Ctrl D on a TTY, or the end of a pipe)
        };
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        if input == "exit" || input == "quit" {
            break;
        }

        // Slash commands, only supported built ins run locally. TUI only
        // built ins show a notice, unknown commands and prompt templates
        // retain their usual behavior.
        let mut prompt = input.to_string();
        if let Some(rest) = input.strip_prefix('/') {
            let (name, args) = rest
                .split_once(char::is_whitespace)
                .map_or((rest, ""), |(name, args)| (name, args.trim()));
            match plain_command(name) {
                PlainCommand::Quit => break,
                PlainCommand::Clear => {
                    if !args.is_empty() {
                        output(format_args!("usage: /clear (no arguments)\n"))?;
                    } else if !piped && std::io::stdout().is_terminal() {
                        // Erase the viewport and move home, leaving scrollback alone.
                        output(format_args!("\x1b[2J\x1b[H"))?;
                    } else {
                        output(format_args!("/clear requires an interactive terminal\n"))?;
                    }
                    continue;
                }
                PlainCommand::Undo(command) => {
                    if args.is_empty() {
                        let result = crate::undo::execute_command(command, agent, recorder).await;
                        output(format_args!("{}\n", result.unwrap_or_else(|error| error)))?;
                    } else {
                        output(format_args!("usage: /{name} (no arguments)\n"))?;
                    }
                    continue;
                }
                PlainCommand::Help => {
                    for line in crate::commands::BUILTIN_COMMANDS
                        .iter()
                        .filter(|c| plain_command(c.name) != PlainCommand::TuiOnly)
                        .filter_map(crate::commands::BuiltinCommand::help_line)
                    {
                        output(format_args!("{line}\n"))?;
                    }
                    for t in meta
                        .templates
                        .iter()
                        .filter(|t| plain_command(&t.name) == PlainCommand::Prompt)
                    {
                        output(format_args!("  /{}  - {}\n", t.name, t.description))?;
                    }
                    output(format_args!("\n"))?;
                    continue;
                }
                PlainCommand::TuiOnly => {
                    if matches!(name, "model" | "provider") {
                        output(format_args!(
                            "/{name} is TUI-only; use --model <id> at startup in plain mode\n"
                        ))?;
                    } else {
                        output(format_args!(
                            "/{name} is TUI-only; use cupel in an interactive terminal\n"
                        ))?;
                    }
                    continue;
                }
                PlainCommand::Prompt => {
                    if let Some(expanded) =
                        crate::commands::expand_prompt_template(input, &meta.templates)
                    {
                        prompt = expanded;
                    }
                }
            }
        }

        // First real agent interaction, scaffold the project .cupel/
        // directory (idempotent, never fails). Deferred until here rather
        // than startup so plain mode with empty input etc. leave no trace.
        crate::resources::ensure_project_dot_cupel(std::path::Path::new(&meta.cwd));
        // Transcript + hooks, creates the transcript lazily, settles any
        // pending stop hook, fires session start (once) and
        // user prompt submit before the run begins.
        status.set(State::Working);
        recorder.before_prompt(&prompt).await;

        *active_events = Some(
            agent
                .prompt_text(&prompt)
                .map_err(|e| PlainError::Run(e.to_string()))?,
        );
        let events = active_events.as_mut().expect("just started a run");
        // Retry/compaction can recover from an earlier failed turn. Only
        // the final turn of the last run determines the process exit code.
        last_run_error = None;

        // Render the event stream without terminal styling. Text deltas
        // print incrementally, tool calls appear as one liners.
        let mut in_thinking = false;
        let mut thinking_newlines = 0;
        loop {
            #[cfg(unix)]
            let event = tokio::select! {
                biased;
                signal = signals.recv() => return Err(PlainError::Signal(signal)),
                event = events.next() => event,
            };
            #[cfg(not(unix))]
            let event = events.next().await;
            let Some(event) = event else {
                last_run_error = Some("agent event stream closed before completion".into());
                break;
            };
            record_event(recorder, trajectory.as_deref_mut(), &event);
            match event {
                AgentEvent::MessageUpdate { event } => match event {
                    AssistantMessageEvent::TextDelta { delta, .. } => {
                        if in_thinking {
                            output(format_args!("{}", reasoning_separator(thinking_newlines)))?;
                            in_thinking = false;
                        }
                        output(format_args!("{delta}"))?;
                    }
                    AssistantMessageEvent::ThinkingDelta { delta, .. } => {
                        if !in_thinking {
                            thinking_newlines = 0;
                        }
                        thinking_newlines = reasoning_newlines(thinking_newlines, &delta);
                        in_thinking = true;
                        output(format_args!("{delta}"))?;
                    }
                    AssistantMessageEvent::ToolCallEnd { tool_call, .. } => {
                        if in_thinking {
                            output(format_args!("{}", reasoning_separator(thinking_newlines)))?;
                            in_thinking = false;
                        } else {
                            output(format_args!("\n"))?;
                        }
                        output(format_args!(
                            "[{}]\n",
                            agent.describe_tool_call(&tool_call.name, &tool_call.arguments)
                        ))?;
                    }
                    _ => {}
                },
                AgentEvent::ToolExecutionEnd {
                    result, is_error, ..
                } => {
                    let audit = super::code_audit(result.details.as_ref());
                    let scripted = result
                        .details
                        .as_ref()
                        .is_some_and(|details| details.get("codeOperations").is_some());
                    if is_error {
                        output(format_args!("error: "))?;
                    }
                    if let Some(diff) = result
                        .details
                        .as_ref()
                        .and_then(|d| d.get("diff"))
                        .and_then(serde_json::Value::as_str)
                    {
                        for line in diff.lines() {
                            output(format_args!("{line}\n"))?;
                        }
                    }
                    if !audit.is_empty() {
                        output(format_args!("{audit}"))?;
                    }
                    if scripted
                        || result
                            .details
                            .as_ref()
                            .and_then(|details| details["diff"].as_str())
                            .is_none()
                    {
                        let text: String = result
                            .content
                            .iter()
                            .filter_map(|c| match c {
                                ToolResultContent::Text(t) => Some(t.text.as_str()),
                                ToolResultContent::Image(_) => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        let preview: Vec<&str> = text.lines().take(10).collect();
                        let more = text.lines().count().saturating_sub(preview.len());
                        output(format_args!("{}\n", preview.join("\n")))?;
                        if more > 0 {
                            output(format_args!("... ({more} more lines)\n"))?;
                        }
                    }
                }
                AgentEvent::TurnEnd { message, .. } => {
                    let ended_thinking = in_thinking;
                    if in_thinking {
                        output(format_args!("{}", reasoning_separator(thinking_newlines)))?;
                        in_thinking = false;
                    }
                    if let AgentMessage::Llm(Message::Assistant(assistant)) = message.as_ref() {
                        let prefix = if ended_thinking { "" } else { "\n" };
                        last_run_error =
                            turn_failure(assistant.stop_reason, assistant.error_message.as_deref());
                        if assistant.stop_reason == StopReason::Length {
                            let _ = writeln!(
                                std::io::stderr().lock(),
                                "error: response was truncated before completion \
                                (output token limit)"
                            );
                        }
                        let usage = &assistant.usage;
                        output(format_args!(
                            "{prefix}[{} in / {} out / {} cached, ${:.4}]\n",
                            usage.input, usage.output, usage.cache_read, usage.cost.total
                        ))?;
                    }
                }
                AgentEvent::CompactionStart { .. } => {
                    output(format_args!("compacting context...\n"))?;
                }
                AgentEvent::CompactionEnd {
                    tokens_before,
                    tokens_after,
                    error,
                    summary,
                    ..
                } => match error {
                    None => {
                        output(format_args!(
                            "context compacted: ~{}k -> ~{}k tokens\n",
                            tokens_before / 1000,
                            tokens_after / 1000
                        ))?;
                        // The checkpoint the agent works from now.
                        if let Some(summary) = summary {
                            output(format_args!("{summary}\n\n"))?;
                        }
                    }
                    Some(error) => output(format_args!("compaction failed: {error}\n"))?,
                },
                AgentEvent::AutoRetry {
                    attempt,
                    max_attempts,
                    delay_ms,
                    error_message,
                } => {
                    if in_thinking {
                        output(format_args!("{}", reasoning_separator(thinking_newlines)))?;
                        in_thinking = false;
                    }
                    output(format_args!(
                        "retrying in {:.1}s (attempt {attempt}/{max_attempts}): \
                         {error_message}\n",
                        delay_ms as f64 / 1000.0
                    ))?;
                }
                AgentEvent::MessageEnd { .. }
                | AgentEvent::SteeringInterrupted
                | AgentEvent::FollowUpStart
                | AgentEvent::RequestMetrics { .. }
                | AgentEvent::TurnStart
                | AgentEvent::ToolExecutionStart { .. }
                | AgentEvent::ToolExecutionUpdate { .. }
                | AgentEvent::ThinkingBlocksRemoved { .. } => {}
                AgentEvent::AgentEnd { .. } => break,
            }
        }
        agent.wait_for_idle().await;
        status.set(if last_run_error.is_some() {
            State::Error
        } else {
            State::Done
        });
        output(format_args!("\n"))?;
    }

    // main formats errors on stderr and returns a nonzero exit status.
    last_run_error.map_or(Ok(()), |error| Err(PlainError::Run(error)))
}

#[cfg(test)]
mod tests {
    use crate::modes::plain::{
        PlainCommand, plain_command, read_prompt, reasoning_newlines, reasoning_separator,
        turn_failure, write_output,
    };
    use cupel_core::types::StopReason;

    struct FailingWriter {
        kind: std::io::ErrorKind,
        fail_on_flush: bool,
    }

    impl std::io::Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.fail_on_flush {
                Ok(buf.len())
            } else {
                Err(self.kind.into())
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(self.kind.into())
        }
    }

    #[test]
    fn output_preserves_text_and_reports_write_and_flush_errors() {
        let mut bytes = Vec::new();
        write_output(&mut bytes, format_args!("{}\n", "hello")).unwrap();
        assert_eq!(bytes, b"hello\n");
        for kind in [
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::PermissionDenied,
        ] {
            for fail_on_flush in [false, true] {
                let writer = FailingWriter {
                    kind,
                    fail_on_flush,
                };
                assert_eq!(
                    write_output(writer, format_args!("hello"))
                        .unwrap_err()
                        .kind(),
                    kind
                );
            }
        }
    }

    #[test]
    fn only_terminal_model_failures_produce_an_error() {
        assert_eq!(
            turn_failure(StopReason::Error, Some("provider returned HTTP 400")),
            Some("provider returned HTTP 400".into())
        );
        assert_eq!(
            turn_failure(StopReason::Aborted, None),
            Some("model request aborted".into())
        );
        assert_eq!(
            turn_failure(StopReason::Error, None),
            Some("model request failed".into())
        );
        assert_eq!(
            turn_failure(StopReason::Error, Some("")),
            Some("model request failed".into())
        );
        // A later successful turn clears an error from an earlier retry.
        let mut last_error = turn_failure(StopReason::Error, Some("retryable"));
        assert!(last_error.is_some());
        last_error = turn_failure(StopReason::Stop, None);
        assert!(last_error.is_none());
        assert!(turn_failure(StopReason::ToolUse, None).is_none());
    }

    #[tokio::test]
    async fn piped_input_is_one_multiline_prompt_but_tty_input_is_line_based() {
        let mut piped = std::io::Cursor::new("first\nsecond\n");
        assert_eq!(
            read_prompt(&mut piped, true).await.unwrap().as_deref(),
            Some("first\nsecond\n")
        );
        assert!(read_prompt(&mut piped, true).await.unwrap().is_none());

        let mut tty = std::io::Cursor::new("first\nsecond\n");
        assert_eq!(
            read_prompt(&mut tty, false).await.unwrap().as_deref(),
            Some("first\n")
        );
        assert_eq!(
            read_prompt(&mut tty, false).await.unwrap().as_deref(),
            Some("second\n")
        );
        assert!(read_prompt(&mut tty, false).await.unwrap().is_none());
    }

    proptest::proptest! {
        #[test]
        fn prop_pipe_is_one_prompt_independent_of_line_boundaries(text in "(?s).{1,120}") {
            let mut pipe = std::io::Cursor::new(text.as_bytes());
            let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
            let input = rt.block_on(read_prompt(&mut pipe, true)).unwrap();
            assert_eq!(input.as_deref(), Some(text.as_str()));
            assert!(rt.block_on(read_prompt(&mut pipe, true)).unwrap().is_none());
        }

        #[test]
        fn prop_reasoning_separator_is_independent_of_chunking(parts in proptest::collection::vec("[a-z\\n]{0,8}", 0..16)) {
            let count = parts.iter().fold(0, |previous, part| reasoning_newlines(previous, part));
            let output = parts.concat();
            let trailing = output.len() - output.trim_end_matches('\n').len();
            assert_eq!(reasoning_separator(count).len(), 2_usize.saturating_sub(trailing));
        }
    }

    proptest::proptest! {
        #[test]
        fn prop_plain_exit_status_depends_on_terminal_reason_not_error_text(reason in "(?s).{0,80}") {
            for stop in [StopReason::Error, StopReason::Aborted] {
                let failure = turn_failure(stop, Some(&reason)).unwrap();
                assert!(!failure.is_empty());
                if !reason.is_empty() { assert_eq!(failure, reason); }
            }
            for stop in [StopReason::Stop, StopReason::ToolUse, StopReason::Length] {
                assert_eq!(turn_failure(stop, Some(&reason)), None);
            }
        }
    }

    #[test]
    fn plain_help_only_advertises_supported_builtins() {
        let supported: Vec<_> = crate::commands::BUILTIN_COMMANDS
            .iter()
            .filter(|command| plain_command(command.name) != PlainCommand::TuiOnly)
            .map(|command| command.name)
            .collect();
        assert_eq!(
            supported,
            ["help", "clear", "changes", "undo", "quit", "exit"]
        );
        for name in [
            "new",
            "model",
            "provider",
            "login",
            "logout",
            "thinking",
            "themes",
            "preset",
            "sessions",
            "hot-reload",
            "usage",
        ] {
            assert_eq!(plain_command(name), PlainCommand::TuiOnly, "{name}");
        }
        assert_eq!(plain_command("unknown"), PlainCommand::Prompt);
        assert_eq!(plain_command("review"), PlainCommand::Prompt);
    }

    #[test]
    fn quit_and_exit_are_local_quit_commands() {
        for name in ["quit", "exit"] {
            assert_eq!(plain_command(name), PlainCommand::Quit, "{name}");
        }
        for name in ["ex", "exiting", "quitting"] {
            assert_eq!(plain_command(name), PlainCommand::Prompt, "{name}");
        }
    }

    #[test]
    fn reasoning_spacing_handles_split_and_existing_newlines() {
        let mut newlines = reasoning_newlines(0, "summary\n");
        newlines = reasoning_newlines(newlines, "\n");
        assert_eq!(reasoning_separator(newlines), "");
        assert_eq!(
            reasoning_separator(reasoning_newlines(0, "summary\n")),
            "\n"
        );
        assert_eq!(
            reasoning_separator(reasoning_newlines(0, "summary")),
            "\n\n"
        );
        assert_eq!(reasoning_newlines(2, "more"), 0);
    }
}
