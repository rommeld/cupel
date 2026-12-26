//! Runs bash in the agent's working directory, streaming
//! stdout+stderr into a bounded accumulator. The design constraints all come
//! from real agent behavior,
//!
//! * **Bounded memory, full fidelity.** A command can print gigabytes. The
//!   accumulator keeps only a rolling tail in memory. The model gets the
//!   last 2000 lines or 50 KB, since errors tend to be at the end. It spills
//!   the complete output to a temp file the moment limits are exceeded, so the
//!   truncation notice can say "Full output, /tmp/...".
//! * **Clean up before reaping.** Unix commands use the job supervisor. It can
//!   stop the original process session on timeout or cancellation before
//!   the shell's process ID can be recycled.
//! * **Exit codes are errors.** A non zero exit becomes an error tool result
//!   (with the output attached) so the model *sees* failure as failure.
//! * **The shell's exit ends the call, not the pipes'.** A background
//!   process (`server &`) inherits stdout/stderr and can hold them open for
//!   hours. Once the shell exits, reading stops as soon as the pipes stay
//!   quiet for 500 ms, the background process itself keeps running.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(any(test, not(unix)))]
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use cupel_agent::types::{AgentTool, AgentToolResult, ToolError, ToolFailure, ToolUpdateFn};

use crate::jobs::Jobs;
#[cfg(unix)]
use crate::jobs::{CaptureUpdate, YieldOutcome};
#[cfg(not(unix))]
use crate::process::output_chunks;
#[cfg(any(test, not(unix)))]
use crate::process::{EXIT_STDIO_GRACE, OutputChunk};
use crate::tools::bash_spill::{Spill, SpillChunk};
use crate::truncate::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, TruncatedBy, TruncationOptions, TruncationResult,
    format_size, truncate_tail,
};

/// Minimum interval between streamed progress updates to the UI.
const UPDATE_THROTTLE: Duration = Duration::from_millis(100);
const MAX_TIMEOUT_SECONDS: f64 = 14_400.0;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashArgs {
    command: String,
    timeout: Option<f64>,
    #[serde(default)]
    background: bool,
    yield_after_ms: Option<u64>,
}

fn parse_timeout(seconds: f64) -> Result<Duration, ToolError> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return Err("timeout must be a positive finite number of seconds".into());
    }
    if seconds > MAX_TIMEOUT_SECONDS {
        return Err(format!("timeout cannot exceed {MAX_TIMEOUT_SECONDS} seconds").into());
    }
    let duration = Duration::try_from_secs_f64(seconds)?;
    if duration.is_zero() {
        return Err("timeout must round to at least one nanosecond".into());
    }
    Ok(duration)
}

/// Streaming output tracker with bounded memory (see module docs).
pub(crate) struct OutputAccumulator {
    max_lines: usize,
    max_bytes: usize,
    tail: Vec<u8>,
    tail_at_line_boundary: bool,
    total_bytes: usize,
    completed_lines: usize,
    has_open_line: bool,
    current_line_bytes: usize,
    pending: Vec<u8>,
    spill: Option<Spill>,
    incomplete: bool,
    #[cfg(unix)]
    last_progress: Option<tokio::time::Instant>,
}

impl OutputAccumulator {
    pub(crate) fn new() -> Self {
        Self {
            max_lines: DEFAULT_MAX_LINES,
            max_bytes: DEFAULT_MAX_BYTES,
            tail: Vec::new(),
            tail_at_line_boundary: true,
            total_bytes: 0,
            completed_lines: 0,
            has_open_line: false,
            current_line_bytes: 0,
            pending: Vec::new(),
            spill: None,
            incomplete: false,
            #[cfg(unix)]
            last_progress: None,
        }
    }

    #[cfg(unix)]
    pub(crate) fn mark_incomplete(&mut self) {
        self.incomplete = true;
    }

    fn total_lines(&self) -> usize {
        self.completed_lines + usize::from(self.has_open_line)
    }

    pub(crate) fn append(&mut self, data: &[u8]) -> Option<SpillChunk> {
        let was_over_limits = self.over_limits();
        self.total_bytes += data.len();

        // Line accounting, count newlines, track the open last line's size
        // (needed for the "line is 3MB" message when one line eats the budget).
        let mut last_newline = None;
        for (i, byte) in data.iter().enumerate() {
            if *byte == b'\n' {
                self.completed_lines += 1;
                last_newline = Some(i);
            }
        }
        match last_newline {
            None => {
                self.current_line_bytes += data.len();
                self.has_open_line = !data.is_empty() || self.has_open_line;
            }
            Some(i) => {
                self.current_line_bytes = data.len() - i - 1;
                self.has_open_line = self.current_line_bytes > 0;
            }
        }

        // Rolling tail with a trim threshold above the display budget so we
        // always have at least max_bytes of complete lines to show.
        self.tail.extend_from_slice(data);
        let rolling_cap = self.max_bytes * 2;
        if self.tail.len() > rolling_cap * 2 {
            let mut start = self.tail.len() - rolling_cap;
            // Never cut a UTF 8 character in half (continuation bytes are
            // 0b10xx_xxxx).
            while start < self.tail.len() && crate::truncate::is_utf8_continuation(self.tail[start])
            {
                start += 1;
            }
            self.tail_at_line_boundary = start == 0 || self.tail[start - 1] == b'\n';
            self.tail.drain(..start);
        }

        // Full output preservation, buffer in memory until limits trip, then
        // spill everything to a temp file and stream into it from then on.
        if let Some(spill) = &self.spill {
            return Some(spill.chunk(data.to_vec()));
        }
        if !was_over_limits {
            self.pending.extend_from_slice(data);
            if self.over_limits() {
                return self.spill_pending();
            }
        }
        None
    }

    fn spill_pending(&mut self) -> Option<SpillChunk> {
        self.spill = Spill::start();
        let pending = std::mem::take(&mut self.pending);
        self.spill.as_ref().map(|spill| spill.chunk(pending))
    }

    fn over_limits(&self) -> bool {
        self.total_bytes > self.max_bytes || self.total_lines() > self.max_lines
    }

    /// Current display view, tail truncated text plus truncation metadata
    /// with true totals (the tail alone under counts what scrolled past).
    fn snapshot(&self) -> (String, TruncationResult) {
        let mut text = String::from_utf8_lossy(&self.tail).into_owned();
        if !self.tail_at_line_boundary
            && let Some(newline) = text.find('\n')
            && newline + 1 < text.len()
        {
            text = text[newline + 1..].to_string();
        }
        let mut truncation = truncate_tail(
            &text,
            TruncationOptions {
                max_lines: Some(self.max_lines),
                max_bytes: Some(self.max_bytes),
            },
        );
        // Overlay the real totals, the tail buffer only saw part of it all.
        truncation.truncated |= self.over_limits();
        truncation.total_lines = self.total_lines();
        truncation.total_bytes = self.total_bytes;
        if truncation.truncated && truncation.truncated_by.is_none() {
            truncation.truncated_by = Some(if self.total_bytes > self.max_bytes {
                TruncatedBy::Bytes
            } else {
                TruncatedBy::Lines
            });
        }
        let content = truncation.content.clone();
        (content, truncation)
    }

    #[cfg(unix)]
    pub(crate) fn progress(&mut self) -> Option<String> {
        if self
            .last_progress
            .is_some_and(|last| last.elapsed() < UPDATE_THROTTLE)
        {
            return None;
        }
        self.last_progress = Some(tokio::time::Instant::now());
        Some(self.snapshot().0)
    }
}

pub struct BashTool {
    cwd: PathBuf,
    description: String,
    jobs: Option<Arc<Jobs>>,
    foreground_only: bool,
}

impl BashTool {
    #[must_use]
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self::configured(cwd.into(), false)
    }

    pub(crate) fn foreground_only(cwd: &Path) -> Self {
        Self::configured(cwd.to_path_buf(), true)
    }

    fn configured(cwd: PathBuf, foreground_only: bool) -> Self {
        let mut description = format!(
            "Execute a bash command in the current working directory. Foreground output is \
             truncated to the last {DEFAULT_MAX_LINES} lines or {}KB (whichever is hit first). \
             If truncated, full foreground output is saved to a temp file.",
            DEFAULT_MAX_BYTES / 1024
        );
        if foreground_only {
            description
                .push_str(" Commands run in the foreground until exit, timeout, or cancellation.");
        } else {
            description.push_str(
                " On Unix, set yield_after_ms to wait briefly and get a job ID if the command \
                 is still running. Use jobs wait when you need the result. Published jobs \
                 capture a 64 KiB combined stdout/stderr tail.",
            );
        }
        Self {
            cwd,
            description,
            jobs: None,
            foreground_only,
        }
    }

    #[must_use]
    pub(crate) fn with_jobs(mut self, jobs: Arc<Jobs>) -> Self {
        self.jobs = Some(jobs);
        self
    }
}

fn is_executable(path: &Path) -> bool {
    path.metadata().is_ok_and(|metadata| {
        if !metadata.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            metadata.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    })
}

fn resolve_shell(system_bash: &Path, path: Option<&OsStr>) -> PathBuf {
    if is_executable(system_bash) {
        return system_bash.to_path_buf();
    }
    path.and_then(|path| {
        std::env::split_paths(path)
            .map(|dir| dir.join("bash"))
            .filter(|candidate| is_executable(candidate))
            // PATH entries can be relative to cupel's process directory,
            // commands execute with the agent's (possibly different) cwd.
            .find_map(|candidate| candidate.canonicalize().ok())
    })
    .unwrap_or_else(|| PathBuf::from("sh"))
}

#[cfg(any(test, not(unix)))]
async fn next_output_chunk(
    rx: &mut mpsc::Receiver<OutputChunk>,
    shell_exited: bool,
) -> Option<OutputChunk> {
    if shell_exited {
        tokio::time::timeout(EXIT_STDIO_GRACE, rx.recv())
            .await
            .ok()
            .flatten()
    } else {
        rx.recv().await
    }
}

pub(crate) enum RunOutcome {
    Exited(Option<i32>),
    Aborted,
    TimedOut,
    #[cfg(unix)]
    Failed,
}

#[async_trait::async_trait]
impl AgentTool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        let mut schema = json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Bash command to execute"
                },
                "timeout": {
                    "type": "number",
                    "exclusiveMinimum": 0,
                    "maximum": MAX_TIMEOUT_SECONDS,
                    "description": "Time limit in seconds, even if the command yields. Accepts fractional seconds. Omit for no deadline."
                },
                "background": {
                    "type": "boolean",
                    "description": "Start a managed session job and return its ID immediately (Unix only). The ID does not indicate readiness. Use jobs wait for the result. Cannot be combined with yield_after_ms."
                },
                "yield_after_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Wait up to this many milliseconds for a normal Bash result (Unix only, no default). If still running, return the job ID and output tail; use jobs wait for the result. Cannot be combined with background: true."
                }
            },
            "required": ["command"]
        });
        if self.foreground_only
            && let Some(properties) = schema["properties"].as_object_mut()
        {
            properties.remove("background");
            properties.remove("yield_after_ms");
            properties["timeout"]["description"] = json!(
                "Time limit in seconds. Accepts fractional seconds. Omit for no command deadline."
            );
        }
        schema
    }

    /// `$ <command>` indicates that the command ran and is
    /// shown verbatim. The timeout rides along when the model set one.
    fn describe_call(&self, args: &Value) -> String {
        let Some(command) = args.get("command").and_then(Value::as_str) else {
            return self.name().to_string();
        };
        if args.get("background").and_then(Value::as_bool) == Some(true) {
            return match args.get("timeout").and_then(Value::as_f64) {
                Some(timeout) => format!("$ {command} (background, timeout {timeout}s)"),
                None => format!("$ {command} (background)"),
            };
        }
        if let Some(wait) = args.get("yield_after_ms").and_then(Value::as_u64) {
            return match args.get("timeout").and_then(Value::as_f64) {
                Some(timeout) => format!("$ {command} (yield after {wait}ms, timeout {timeout}s)"),
                None => format!("$ {command} (yield after {wait}ms)"),
            };
        }
        match args.get("timeout").and_then(Value::as_f64) {
            Some(timeout) => format!("$ {command} (timeout {timeout}s)"),
            None => format!("$ {command}"),
        }
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        args: Value,
        cancel: CancellationToken,
        on_update: Option<ToolUpdateFn>,
    ) -> Result<AgentToolResult, ToolError> {
        if self.foreground_only
            && (args.get("background").is_some() || args.get("yield_after_ms").is_some())
        {
            return Err("This Bash tool supports foreground commands only".into());
        }
        let args: BashArgs = serde_json::from_value(args)?;
        let timeout = args.timeout.map(parse_timeout).transpose()?;
        if args.background && args.yield_after_ms.is_some() {
            return Err("Cannot combine background: true with yield_after_ms".into());
        }
        if !self.cwd.exists() {
            return Err(format!(
                "Working directory does not exist: {}\nCannot execute bash commands.",
                self.cwd.display()
            )
            .into());
        }
        if cancel.is_cancelled() {
            return Err("Operation aborted".into());
        }
        let managed = args.background || args.yield_after_ms.is_some();
        #[cfg(not(unix))]
        if managed {
            return Err("Managed jobs are supported only on Unix".into());
        }

        // Commands are written for bash, regardless of the user's login shell.
        let shell = resolve_shell(Path::new("/bin/bash"), std::env::var_os("PATH").as_deref());
        let mut command = tokio::process::Command::new(shell);
        command
            .arg("-c")
            .arg(&args.command)
            .current_dir(&self.cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        #[cfg(unix)]
        if managed {
            let jobs = self
                .jobs
                .as_ref()
                .ok_or("No managed job session is bound")?;
            if let Some(wait_ms) = args.yield_after_ms {
                let outcome = jobs
                    .start_yielding(
                        command,
                        &args.command,
                        timeout,
                        Duration::from_millis(wait_ms),
                        &cancel,
                        on_update,
                    )
                    .await?;
                let snapshot = match outcome {
                    YieldOutcome::Finished {
                        outcome,
                        output,
                        cleanup_error,
                    } => {
                        return finish_output(
                            *output,
                            outcome,
                            args.timeout,
                            cleanup_error.as_deref(),
                            self.jobs.as_deref(),
                        )
                        .await;
                    }
                    YieldOutcome::Yielded(snapshot) => snapshot,
                };
                let output = if snapshot.output.is_empty() {
                    "(no output captured)"
                } else {
                    &snapshot.output
                };
                let mut result = AgentToolResult::text(format!(
                    "{}\nUse jobs wait when you need the result.\n\n{output}",
                    snapshot.details
                ));
                result.details = Some(snapshot.details);
                return Ok(result);
            }
            let id = jobs.start(command, &args.command, timeout, &cancel).await?;
            let mut result = AgentToolResult::text(format!(
                "Started managed job {id}. This confirms spawn only; use jobs wait for completion or jobs output for the current tail."
            ));
            result.details = Some(json!({"id": id}));
            return Ok(result);
        }

        let deadline = timeout
            .map(|duration| {
                tokio::time::Instant::now()
                    .checked_add(duration)
                    .ok_or("timeout deadline is out of range")
            })
            .transpose()?;
        #[cfg(unix)]
        {
            let output = std::sync::Mutex::new(OutputAccumulator::new());
            let capture = |update: CaptureUpdate<'_>| {
                if let Ok(mut output) = output.lock() {
                    match update {
                        CaptureUpdate::Bytes(bytes) => {
                            let spill = output.append(bytes);
                            if let Some(on_update) = &on_update
                                && let Some(text) = output.progress()
                            {
                                on_update(AgentToolResult::text(text));
                            }
                            return spill;
                        }
                        CaptureUpdate::Incomplete => output.mark_incomplete(),
                    }
                }
                None
            };
            let (outcome, cleanup_error) =
                crate::jobs::run_foreground(command, deadline, &cancel, capture).await?;
            let output = output
                .into_inner()
                .map_err(|error| format!("foreground output unavailable: {error}"))?;
            finish_output(
                output,
                outcome,
                args.timeout,
                cleanup_error.as_deref(),
                self.jobs.as_deref(),
            )
            .await
        }
        #[cfg(not(unix))]
        run_non_unix(
            command,
            deadline,
            &cancel,
            on_update,
            args.timeout,
            self.jobs.as_deref(),
        )
        .await
    }
}

#[cfg(not(unix))]
async fn run_non_unix(
    mut command: tokio::process::Command,
    deadline: Option<tokio::time::Instant>,
    cancel: &CancellationToken,
    on_update: Option<ToolUpdateFn>,
    timeout_seconds: Option<f64>,
    jobs: Option<&Jobs>,
) -> Result<AgentToolResult, ToolError> {
    let mut child = command
        .spawn()
        .map_err(|e| format!("Failed to run shell: {e}"))?;

    // stdout and stderr are read on their own tasks feeding one channel,
    // preserving arrival order well enough for interleaved output.
    let mut rx = output_chunks(&mut child);

    let mut output = OutputAccumulator::new();
    // Backdated so the first chunk sends an update immediately, falls
    // back to "now" on platforms where Instant can't go that far back.
    let mut last_update = std::time::Instant::now()
        .checked_sub(UPDATE_THROTTLE)
        .unwrap_or_else(std::time::Instant::now);

    let mut exited: Option<std::process::ExitStatus> = None;

    // Main loop, pump output chunks, racing cancellation, the timeout,
    // and the shell's own exit.
    let mut outcome: Option<RunOutcome> = None;
    while outcome.is_none() {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let _ = child.start_kill();
                outcome = Some(RunOutcome::Aborted);
            }
            () = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => {
                let _ = child.start_kill();
                outcome = Some(RunOutcome::TimedOut);
            }
            // Each chunk starts a fresh quiet interval after shell exit.
            chunk = next_output_chunk(&mut rx, exited.is_some()) => {
                match chunk {
                    Some(chunk) => {
                        if let Some(mut spill) = output.append(chunk.as_bytes()) {
                            spill.send().await;
                        }
                        if let Some(on_update) = &on_update
                            && last_update.elapsed() >= UPDATE_THROTTLE
                        {
                            last_update = std::time::Instant::now();
                            let (content, _) = output.snapshot();
                            on_update(AgentToolResult::text(content));
                        }
                    }
                    // Both pipes closed, or the exited shell's pipes stayed quiet.
                    None => {
                        let status = match exited {
                            Some(status) => status,
                            None => child.wait().await?,
                        };
                        outcome = Some(RunOutcome::Exited(status.code()));
                    }
                }
            }
            // The shell exited, but a background process it started
            // (`server &`) may hold the pipes open for hours. Don't wait
            // for them to close, start the quiet timer instead.
            status = child.wait(), if exited.is_none() => {
                exited = Some(status?);
            }
        }
    }

    // After a kill, drain whatever was already in flight and reap the
    // child so it doesn't linger as a zombie.
    if !matches!(outcome, Some(RunOutcome::Exited(_))) {
        while let Ok(Some(chunk)) =
            tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
        {
            if let Some(mut spill) = output.append(chunk.as_bytes()) {
                spill.send().await;
            }
        }
        // Bounded reap, if the process somehow survived both kills, give
        // up after a beat instead of hanging the turn. The OS reaps the
        // zombie when cupel exits, which beats a frozen agent.
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    }

    let outcome = outcome.ok_or("Shell finished without an outcome")?;
    finish_output(output, outcome, timeout_seconds, None, jobs).await
}

async fn finish_output(
    mut output: OutputAccumulator,
    outcome: RunOutcome,
    timeout_seconds: Option<f64>,
    cleanup_error: Option<&str>,
    jobs: Option<&Jobs>,
) -> Result<AgentToolResult, ToolError> {
    let (content, truncation) = output.snapshot();
    if truncation.truncated
        && !output.over_limits()
        && let Some(mut chunk) = output.spill_pending()
    {
        chunk.send().await;
    }
    // A path returned to the caller outlives the accumulator. An undisclosed
    // spill (for example, when a command yields) is deleted on drop.
    let full_output_path = if let Some(spill) = output.spill.take() {
        spill.finish().await.and_then(|log| log.publish(jobs))
    } else {
        None
    };
    let mut text = if content.is_empty() {
        String::new()
    } else {
        content
    };
    let mut details: Option<Value> = None;

    if truncation.truncated {
        let start_line = truncation.total_lines - truncation.output_lines + 1;
        let end_line = truncation.total_lines;
        let path_note = full_output_path
            .as_ref()
            .map_or_else(String::new, |p| format!(" Full output: {}", p.display()));
        let notice = if truncation.last_line_partial {
            let line_size = if output.current_line_bytes > truncation.output_bytes {
                format!(" (raw line is {})", format_size(output.current_line_bytes))
            } else {
                String::new()
            };
            format!(
                "[Showing last {} of line {end_line}{line_size}.{path_note}]",
                format_size(truncation.output_bytes),
            )
        } else if truncation.truncated_by == Some(TruncatedBy::Lines) {
            format!(
                "[Showing lines {start_line}-{end_line} of {}.{path_note}]",
                truncation.total_lines
            )
        } else {
            format!(
                "[Showing lines {start_line}-{end_line} of {} ({} limit).{path_note}]",
                truncation.total_lines,
                format_size(DEFAULT_MAX_BYTES),
            )
        };
        text = if text.is_empty() {
            notice
        } else {
            format!("{text}\n\n{notice}")
        };
        details = Some(json!({
            "truncated": true,
            "totalLines": truncation.total_lines,
            "fullOutputPath": full_output_path.map(|p| p.display().to_string()),
        }));
    }

    // Failure paths return Err so the loop marks the result as an error.
    let append_status = |text: &str, status: &str| {
        if text.is_empty() {
            status.to_string()
        } else {
            format!("{text}\n\n{status}")
        }
    };
    if output.incomplete {
        text = append_status(&text, "[Output capture was incomplete]");
    }
    if let Some(error) = cleanup_error {
        text = append_status(&text, &format!("[Job cleanup was incomplete: {error}]"));
    }
    let failure = |reason: String, status: &str| {
        let mut details = details
            .clone()
            .unwrap_or_else(|| json!({"truncated": false}));
        details["captureIncomplete"] = json!(output.incomplete);
        details["timedOut"] = json!(matches!(outcome, RunOutcome::TimedOut));
        if let RunOutcome::Exited(code) = outcome {
            details["exitCode"] = json!(code);
        }
        ToolFailure {
            reason,
            message: append_status(&text, status),
            details: Some(details),
        }
        .into()
    };
    match outcome {
        RunOutcome::Aborted => Err(failure("aborted".into(), "Command aborted")),
        RunOutcome::TimedOut => Err(failure(
            "timed out".into(),
            &format!(
                "Command timed out after {} seconds",
                timeout_seconds.unwrap_or(0.0)
            ),
        )),
        #[cfg(unix)]
        RunOutcome::Failed => Err(failure(
            "shell supervision failed".into(),
            "Failed to supervise shell",
        )),
        RunOutcome::Exited(code) if code != Some(0) => {
            let code_text = code.map_or_else(|| "killed by signal".to_string(), |c| c.to_string());
            let reason =
                code.map_or_else(|| "killed by signal".into(), |code| format!("exit {code}"));
            Err(failure(
                reason,
                &format!("Command exited with code {code_text}"),
            ))
        }
        _ => Ok(AgentToolResult {
            content: vec![cupel_core::types::ToolResultContent::Text(
                cupel_core::types::TextContent::plain(if text.is_empty() {
                    "(no output)".to_string()
                } else {
                    text
                }),
            )],
            details,
            terminate: false,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cupel_core::types::ToolResultContent;
    #[cfg(unix)]
    use cupel_core::types::now_ms;

    fn tool() -> BashTool {
        BashTool::new(std::env::temp_dir())
    }

    async fn run(args: Value) -> Result<String, String> {
        let result = tool()
            .execute("c", args, CancellationToken::new(), None)
            .await
            .map_err(|e| e.to_string())?;
        let ToolResultContent::Text(text) = &result.content[0] else {
            return Err("expected text".to_string());
        };
        Ok(text.text.clone())
    }

    #[tokio::test]
    async fn foreground_only_bash_rejects_managed_arguments_before_spawn() {
        let cwd = tempfile::tempdir().unwrap();
        let tool = BashTool::foreground_only(cwd.path()).with_jobs(Arc::default());
        let schema = tool.parameters();
        assert!(schema["properties"].get("background").is_none());
        assert!(schema["properties"].get("yield_after_ms").is_none());
        assert!(!tool.description().contains("jobs wait"));
        for args in [
            json!({"command":"touch forbidden", "background":true}),
            json!({"command":"touch forbidden", "yield_after_ms":0}),
        ] {
            let error = tool
                .execute("managed", args, CancellationToken::new(), None)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("foreground commands only"));
            assert!(!cwd.path().join("forbidden").exists());
        }
        let result = tool
            .execute(
                "blocking",
                json!({"command":"printf done", "timeout":2}),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(result.content, AgentToolResult::text("done").content);
    }

    #[test]
    fn describe_call_is_the_shell_line() {
        let tool = BashTool::new("/tmp");
        assert_eq!(
            tool.describe_call(&json!({"command": "cargo test -p cupel-core"})),
            "$ cargo test -p cupel-core"
        );
        assert_eq!(
            tool.describe_call(&json!({"command": "sleep 5", "timeout": 30})),
            "$ sleep 5 (timeout 30s)"
        );
        // Arguments still streaming in (or malformed), the bare name.
        assert_eq!(tool.describe_call(&json!({})), "bash");
    }

    #[cfg(unix)]
    #[test]
    fn shell_selection_prefers_executable_bash_over_path_and_falls_back_to_sh() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = std::env::temp_dir().join(format!(
            "cupel-shell-selection-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let preferred = root.join("system-bash");
        let from_path = bin.join("bash");
        let path = std::env::join_paths([&bin]).unwrap();

        std::fs::write(&from_path, "").unwrap();
        assert_eq!(resolve_shell(&preferred, Some(&path)), PathBuf::from("sh"));
        std::fs::set_permissions(&from_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            resolve_shell(&preferred, Some(&path)),
            from_path.canonicalize().unwrap()
        );

        std::fs::write(&preferred, "").unwrap();
        std::fs::set_permissions(&preferred, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(resolve_shell(&preferred, Some(&path)), preferred);
        assert_eq!(resolve_shell(&preferred, None), preferred);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn runs_bash_syntax_instead_of_the_login_shell() {
        let out = run(
            json!({"command": "for i in 1 2 3; do echo $i; done; echo BASH_VERSION=$BASH_VERSION"}),
        )
        .await
        .unwrap();
        assert!(out.contains("1\n2\n3\n"), "got: {out}");
        assert!(
            out.contains("BASH_VERSION=") && !out.contains("BASH_VERSION=\n"),
            "got: {out}"
        );
    }

    #[tokio::test]
    async fn captures_stdout_and_stderr() {
        let out = run(json!({"command": "echo out; echo err >&2"}))
            .await
            .unwrap();
        assert!(out.contains("out"), "got: {out}");
        assert!(out.contains("err"), "got: {out}");
    }

    #[tokio::test]
    async fn captures_background_stdout_and_stderr() {
        let out = run(json!({
            "command": "sh -c 'echo background-out; echo background-err >&2' & echo started"
        }))
        .await
        .unwrap();
        assert!(out.contains("started"), "got: {out}");
        assert!(out.contains("background-out"), "got: {out}");
        assert!(out.contains("background-err"), "got: {out}");
    }

    #[tokio::test]
    async fn nonzero_exit_is_an_error_with_output() {
        let err = run(json!({"command": "echo boom; exit 3"}))
            .await
            .unwrap_err();
        assert!(err.contains("boom"), "got: {err}");
        assert!(err.contains("exited with code 3"), "got: {err}");
    }

    #[tokio::test]
    async fn empty_output_reports_no_output() {
        let out = run(json!({"command": "true"})).await.unwrap();
        assert_eq!(out, "(no output)");
    }

    #[tokio::test]
    async fn timeout_kills_the_command() {
        let started = std::time::Instant::now();
        let err = run(json!({"command": "sleep 5", "timeout": 0.2}))
            .await
            .unwrap_err();
        assert!(err.contains("timed out"), "got: {err}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "kill was not prompt"
        );
    }

    #[tokio::test]
    async fn abort_kills_the_command() {
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel_clone.cancel();
        });
        let err = tool()
            .execute("c", json!({"command": "sleep 5"}), cancel, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("aborted"), "got: {err}");
    }

    #[tokio::test]
    async fn background_process_does_not_hold_the_call_open() {
        // `sleep 10 &` inherits the pipes and keeps them open for 10 s. The
        // call must end right after the shell exits, with the shell's code.
        let started = std::time::Instant::now();
        let out = run(json!({"command": "sleep 10 & echo started"}))
            .await
            .unwrap();
        assert!(out.contains("started"), "got: {out}");
        let err = run(json!({"command": "sleep 10 & exit 3"}))
            .await
            .unwrap_err();
        assert!(err.contains("exited with code 3"), "got: {err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "waited for the background process"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn output_after_the_shell_exits_is_kept() {
        // Drive the same output channel with virtual time: OS scheduling gaps
        // must not determine whether this quiet-interval regression passes.
        let (tx, mut rx) = mpsc::channel(1);
        let writer = tokio::spawn(async move {
            for tick in 1..=10 {
                tokio::time::sleep(EXIT_STDIO_GRACE / 2).await;
                tx.send(OutputChunk::Stdout(format!("tick{tick}\n").into_bytes()))
                    .await
                    .unwrap();
            }
        });
        let started = tokio::time::Instant::now();
        for tick in 1..=10 {
            let chunk = next_output_chunk(&mut rx, true)
                .await
                .expect("each output chunk must restart the quiet interval");
            assert_eq!(chunk.as_bytes(), format!("tick{tick}\n").as_bytes());
        }
        assert!(started.elapsed() > EXIT_STDIO_GRACE);
        assert!(next_output_chunk(&mut rx, true).await.is_none());
        writer.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_background_output_stops_after_the_grace_interval() {
        let (_tx, mut rx) = mpsc::channel(1);
        let started = tokio::time::Instant::now();
        assert!(next_output_chunk(&mut rx, true).await.is_none());
        assert_eq!(started.elapsed(), EXIT_STDIO_GRACE);
    }

    #[tokio::test(start_paused = true)]
    async fn output_before_shell_exit_can_wait_longer_than_the_grace_interval() {
        let (tx, mut rx) = mpsc::channel(1);
        let writer = tokio::spawn(async move {
            tokio::time::sleep(EXIT_STDIO_GRACE * 2).await;
            tx.send(OutputChunk::Stderr(b"still running\n".to_vec()))
                .await
                .unwrap();
        });
        let chunk = next_output_chunk(&mut rx, false).await.unwrap();
        assert_eq!(chunk.as_bytes(), b"still running\n");
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn long_output_truncates_to_tail_and_saves_full_output() {
        let jobs = Arc::new(Jobs::default());
        let tool = tool().with_jobs(Arc::clone(&jobs));
        let error = tool
            .execute(
                "log",
                json!({"command": "seq 1 3000; exit 3"}),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("exited with code 3"), "{error}");
        assert!(!error.contains("\n1\n"), "head should be gone");
        let (_, path) = error.split_once(" Full output: ").unwrap();
        let (path, _) = path.split_once("]\n\n").unwrap();
        let data = std::fs::read_to_string(path).unwrap();
        jobs.shutdown().await;
        assert_eq!(data.lines().count(), 3000);
        assert!(data.starts_with("1\n2\n") && data.ends_with("2999\n3000\n"));
        assert!(!Path::new(path).exists());
    }

    #[tokio::test]
    async fn decoded_output_truncation_reports_and_saves_original_bytes() {
        let jobs = Jobs::default();
        let mut raw = b"prefix: ".to_vec();
        raw.extend(std::iter::repeat_n(0xff, 20_000));
        assert!(raw.len() < DEFAULT_MAX_BYTES);
        let mut output = OutputAccumulator::new();
        assert!(output.append(&raw).is_none());
        let result = finish_output(output, RunOutcome::Exited(Some(0)), None, None, Some(&jobs))
            .await
            .unwrap();
        let details = result
            .details
            .expect("decoded text exceeds the display limit");
        assert_eq!(details["truncated"], true);
        assert_eq!(details["totalLines"], 1);
        let path = details["fullOutputPath"].as_str().expect("full log path");
        assert_eq!(std::fs::read(path).unwrap(), raw);
        let ToolResultContent::Text(text) = &result.content[0] else {
            panic!("expected text output");
        };
        let (display, notice) = text.text.split_once("\n\n[Showing ").unwrap();
        assert_eq!(display, "\u{fffd}".repeat(DEFAULT_MAX_BYTES / 3));
        assert!(notice.contains(&format!("Full output: {path}")));
    }

    #[tokio::test]
    async fn valid_utf8_split_across_chunks_is_unchanged() {
        let prefix = "x".repeat(DEFAULT_MAX_BYTES - 2);
        let mut first_chunk = prefix.as_bytes().to_vec();
        first_chunk.push(0xc3);
        let mut output = OutputAccumulator::new();
        assert!(output.append(&first_chunk).is_none());
        assert!(output.append(b"\xa9").is_none());
        let result = finish_output(output, RunOutcome::Exited(Some(0)), None, None, None)
            .await
            .unwrap();
        assert!(result.details.is_none());
        let ToolResultContent::Text(text) = &result.content[0] else {
            panic!("expected text output");
        };
        assert_eq!(text.text, format!("{prefix}é"));
    }
}
