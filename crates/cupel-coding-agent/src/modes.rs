//! Frontends ("modes") for the coding agent,
//!
//! * [`plain`], a line based REPL on a TTY, or one prompt from piped stdin
//!
//! The ratatui TUI lives in the TUI crate, which builds on this
//! one. Both consume the same `Agent`, a mode is
//! purely a presentation layer over the agent's event stream.

pub mod plain;

/// Termination signals shared by the frontends so they can shut down cleanly.
/// On non Unix platforms, reception stays pending.
pub struct TerminationSignals {
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
    #[cfg(unix)]
    hup: tokio::signal::unix::Signal,
    #[cfg(unix)]
    int: tokio::signal::unix::Signal,
}

impl TerminationSignals {
    /// Register handlers before entering a frontend's input loop.
    pub fn new() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};

            Ok(Self {
                term: signal(SignalKind::terminate())?,
                hup: signal(SignalKind::hangup())?,
                int: signal(SignalKind::interrupt())?,
            })
        }
        #[cfg(not(unix))]
        Ok(Self {})
    }

    /// Wait for SIGTERM, SIGHUP or SIGINT, returning its signal number.
    pub async fn recv(&mut self) -> i32 {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.term.recv() => 15,
                _ = self.hup.recv() => 1,
                _ = self.int.recv() => 2,
            }
        }
        #[cfg(not(unix))]
        std::future::pending().await
    }
}

/// Static session info the frontends display (header/footer), plus the
/// command resources both frontends dispatch against.
pub struct SessionMeta {
    pub model_name: String,
    pub provider: String,
    pub cwd: String,
    pub templates: Vec<crate::commands::PromptTemplate>,
    pub models: Vec<cupel_core::types::Model>,
    pub home: Option<std::path::PathBuf>,
    pub settings: crate::settings::Settings,
    pub startup_warning: Option<String>,
    pub warnings: Vec<String>,
    pub context_files: Vec<crate::resources::ContextFile>,
    pub skills: Vec<crate::skills::Skill>,
    pub plugins: crate::mcp::Plugins,
    pub base_system_prompt: String,
}

impl SessionMeta {
    /// The session's base instructions with the current skill catalog.
    #[must_use]
    pub fn system_prompt(&self) -> String {
        crate::system_prompt::with_skill_catalog(&self.base_system_prompt, &self.skills)
    }
}

#[must_use]
pub fn code_operation_diagnostic(operation: &serde_json::Value) -> Option<&str> {
    operation["outcome"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .or_else(|| {
            if matches!(operation["tool"].as_str(), Some("bash" | "jobs"))
                && operation["commandOk"] == false
            {
                operation["output"]
                    .as_str()
                    .filter(|text| !text.trim().is_empty())
            } else {
                None
            }
        })
}

#[must_use]
pub fn code_audit(details: Option<&serde_json::Value>) -> String {
    use std::fmt::Write as _;
    let Some(operations) = details.and_then(|details| details["codeOperations"].as_array()) else {
        return String::new();
    };
    let mut audit = String::new();
    for operation in operations {
        let name = operation["tool"].as_str().unwrap_or("operation");
        let description = operation["description"].as_str().unwrap_or(name);
        let status = operation["status"].as_str().unwrap_or("unconfirmed");
        let _ = write!(audit, "{description}: ");
        let job = &operation["job"];
        if let Some(id) = job["id"].as_str() {
            let _ = write!(audit, "job {id} ");
        }
        if operation["timedOut"] == true || job["state"] == "timedOut" {
            let _ = write!(audit, "timed out");
        } else if let Some(exit) = operation["exitCode"]
            .as_i64()
            .or_else(|| job["exit"]["exitCode"].as_i64())
        {
            let _ = write!(audit, "exit {exit}");
        } else if let Some(signal) = job["exit"]["signal"].as_i64() {
            let _ = write!(audit, "signal {signal}");
        } else {
            let _ = write!(audit, "{}", job["state"].as_str().unwrap_or(status));
        }
        if operation["truncated"] == true {
            let _ = write!(audit, " (output truncated)");
        }
        audit.push('\n');
        if let Some(outcome) = code_operation_diagnostic(operation) {
            let _ = writeln!(audit, "{outcome}");
        }
    }
    audit
}

pub(crate) fn tool_failure_categories(name: &str, ok: bool, text: &str) -> Vec<&'static str> {
    let mut categories = Vec::new();
    if name == "apply_patch" && !ok && text.contains("Stale source observation") {
        categories.push("stale_edit");
    }
    if matches!(name, "bash" | "jobs") {
        if text
            .lines()
            .any(|line| line.trim_start().starts_with("error: could not compile "))
        {
            categories.push("compilation_failure");
        }
        if text.lines().map(str::trim).any(|line| {
            matches!(
                line,
                "running 0 tests" | "no tests ran" | "collected 0 items"
            ) || line.starts_with("no tests ran in ")
        }) {
            categories.push("empty_test_run");
        }
    }
    categories
}
