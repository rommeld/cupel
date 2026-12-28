//! Application state and event handling.
//!
//! The TUI is a classic reducer, two event sources (terminal input, agent
//! events) mutate one `App`, and the render pass in `ui.rs` draws whatever
//! the `App` currently says. No state lives in the widgets that's the
//! immediate mode contract that keeps ratatui apps easy to reason about.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;

use cupel_agent::{Agent, AgentEvent, AgentEventStream, AgentMessage};
use cupel_coding_agent::bootstrap::Frontend;
use cupel_coding_agent::commands;
use cupel_coding_agent::mcp::{
    AccountError, PluginEdit, PluginView, ServerStatus, SessionOverrides,
};
use cupel_coding_agent::modes::SessionMeta;
use cupel_coding_agent::program_status::{BlockedKind, State as ProgramState};
use cupel_coding_agent::session::SessionRecorder;
use cupel_coding_agent::settings::Preset;
use cupel_coding_agent::skills::SkillOrigin;
use cupel_coding_agent::system_prompt;
use cupel_coding_agent::tools::ask_user::{Answer, PendingQuestion, QuestionReceiver};
use cupel_coding_agent::usage::{HistoryUsage, UsageByModel, UsageTotals};
use cupel_core::types::{
    AssistantContent, AssistantMessageEvent, ErrorKind, Message, StopReason, ToolResultContent,
    UserContentBody,
};
use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use ratatui::layout::{Position, Rect};

use crate::autocomplete::{Autocomplete, Candidate, command_arg_token_at_cursor};
use crate::input::InputState;
use crate::login;
use crate::plugins::{Action, Popup};
use crate::startup::{self, Startup};
use crate::text_selection::{Point, TextSelection};
use crate::theme::Theme;
use crate::transcript::{Cell, ToolDisplay, ToolOutcome, Transcript, TranscriptCache};
use crate::transcript_search::TranscriptSearch;

use crate::usage::UsagePopup;

const DOUBLE_ESC_WINDOW: Duration = Duration::from_millis(500);

/// Activity borrows the viewport without changing the prompt or tail-follow state.
pub struct ActivityFocus {
    pub cell: usize,
    pub offset: usize,
}

#[expect(
    clippy::partial_pub_fields,
    reason = "plugin edits are driven by the app's terminal event handler"
)]
pub struct App {
    pub agent: Agent,
    pub meta: SessionMeta,
    pub transcript: Transcript,
    pub transcript_cache: TranscriptCache,
    /// Current turn's reasoning content indices mapped to transcript cells.
    pub thinking_cells: std::collections::HashMap<usize, usize>,
    pub input: InputState,
    /// First press of a possible double-Esc shortcut in this session.
    pub last_esc: Option<Instant>,
    pub autocomplete: Autocomplete,
    pub totals: UsageTotals,
    pub usage_by_model: UsageByModel,
    /// Time spent in completed agent runs in the current session/process.
    pub session_work_time: Duration,
    pub usage_popup: Option<UsagePopup>,
    pub run_events: Option<AgentEventStream>,
    pub scroll_from_bottom: usize,
    pub search: Option<TranscriptSearch>,
    pub activity_focus: Option<ActivityFocus>,
    /// Hit target of the last rendered jump-to-latest indicator.
    pub more_area: Rect,
    pub last_transcript_height: u16,
    pub last_total_lines: usize,
    pub transcript_anchor: Option<TranscriptAnchor>,
    pub should_quit: bool,
    pub recorder: SessionRecorder,
    pub pending_prompt: Option<String>,
    deferred_prompt_hooks: Vec<String>,
    opening_prompt_shown: bool,
    interrupted: bool,
    pub mouse_captured: bool,
    pub mouse_toggle_requested: bool,
    pub edit_draft_requested: bool,
    pub session_keys: std::collections::HashMap<String, String>,
    pub pending_reload: Option<ReloadTarget>,
    pub login: Option<login::LoginFlow>,
    pub selected_cell: Option<usize>,
    pub text_selection: Option<TextSelection>,
    pub last_transcript_lines: Vec<ratatui::text::Line<'static>>,
    pub tool_display: ToolDisplay,
    pub frame: usize,
    pub context_tokens: u64,
    pub pending_copy: Option<String>,
    pub last_line_cells: Vec<Option<usize>>,
    pub last_transcript_inner: Rect,
    pub last_input_inner: Rect,
    pub last_input_scroll: usize,
    pub input_scroll_override: Option<InputScroll>,
    pub last_input_max_scroll: usize,
    pub last_input_scrollbar_area: Rect,
    pub input_scrollbar_dragging: bool,
    pub last_scrollbar_area: Rect,
    pub scrollbar_dragging: bool,
    pub last_top_line: usize,
    pub last_answer: Status,
    pub update_requested: bool,
    pub pending_theme: Option<ThemeRequest>,
    pub themes: Vec<std::sync::Arc<Theme>>,
    pub activity: Activity,
    pub run_started: Option<Instant>,
    pub questions: Option<QuestionReceiver>,
    pub question: Option<OpenQuestion>,
    pending_transport_error: bool,
    pub pending_undo: Option<cupel_coding_agent::undo::UndoCommand>,
    pub pending_mcp_export: Option<(String, PathBuf)>,
    plugin_popup: Option<Popup>,
    pending_plugin: Option<(String, PluginEdit)>,
    plugin_account: Option<PluginAccountTask>,
    plugin_polls: Option<PluginPollTask>,
    plugin_overrides: SessionOverrides,
    startup: Startup,
    session_candidates: SessionCandidates,
}

/// A manually browsed prompt viewport, valid until the editing cursor changes.
pub struct InputScroll {
    pub offset: usize,
    pub cursor: usize,
}

/// A transcript position to place at a particular row on the next draw.
pub struct TranscriptAnchor {
    pub cell: usize,
    pub offset: usize,
    pub row: usize,
}

/// A question from the `ask_user` tool, on screen until it is answered.
pub struct OpenQuestion {
    pub pending: PendingQuestion,
    pub selected: usize,
    pub call_review: CallReview,
}

#[derive(Default)]
pub struct CallReview {
    pub viewport: Rect,
    pub offset: usize,
    pub page_rows: usize,
    pub can_approve: bool,
    pub can_remember: bool,
}

impl CallReview {
    #[must_use]
    pub fn allows(&self, choice: usize) -> bool {
        match choice {
            0 => true,
            1 => self.can_approve,
            2 | 3 => self.can_remember,
            _ => false,
        }
    }
}

/// What a running agent does right now. The input box title shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activity {
    Waiting,
    Thinking,
    Writing,
    CallingTool,
    Running(String),
    Retrying,
    Compacting,
}

/// `Display` gives every activity its label, so `format!("{activity}")` and
/// `.to_string()` both work.
impl core::fmt::Display for Activity {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Waiting => f.write_str("waiting for the model"),
            Self::Thinking => f.write_str("thinking"),
            Self::Writing => f.write_str("writing"),
            Self::CallingTool => f.write_str("writing a tool call"),
            Self::Running(tool) => write!(f, "running {tool}"),
            Self::Retrying => f.write_str("retrying"),
            Self::Compacting => f.write_str("compacting"),
        }
    }
}

pub use cupel_agent::agent::Delivery;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    New,
    Running,
    Asking,
    Done,
    Failed,
    Cancelled,
}

/// What a new session takes over from the session that opens it. The model with its
/// thinking level, the API keys entered with `/provider`, and the mouse state.
pub struct Carry {
    pub model: cupel_core::types::Model,
    pub thinking: Option<cupel_core::types::ThinkingLevel>,
    pub session_keys: std::collections::HashMap<String, String>,
    pub mouse_captured: bool,
    pub freihaendig: bool,
}

/// One wakeup from a background source (see `next_event`).
/// The size skew (AgentEvent is ~300 bytes, LoginEvent a Vec sized
/// String) is fine for a value that lives one loop turn on the stack
/// boxing would buy nothing but an allocation per event.
#[allow(clippy::large_enum_variant)]
pub enum AppEvent {
    Agent(Option<AgentEvent>),
    Login(Option<login::LoginEvent>),
    Question(Option<PendingQuestion>),
    Usage(Result<HistoryUsage, tokio::task::JoinError>),
    PluginAccount(Result<PluginAccountResult, tokio::task::JoinError>),
    PluginEvents(PluginEventsResult),
    PluginPoll(Option<()>),
    Startup(startup::Event),
    SessionCandidates(Vec<Candidate>),
}

#[derive(Default)]
enum SessionCandidates {
    #[default]
    Unrequested,
    Loading(tokio::sync::oneshot::Receiver<Vec<Candidate>>),
    Loaded,
}

pub struct PluginEventsResult(crate::plugins::EventLoad);

pub struct PluginAccountResult {
    id: String,
    result: Result<&'static str, AccountError>,
}

struct PluginAccountTask {
    task: tokio::task::JoinHandle<PluginAccountResult>,
    url: tokio::sync::watch::Receiver<String>,
}

impl Drop for PluginAccountTask {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct PluginPollTask {
    worker: tokio::task::JoinHandle<()>,
    notices: tokio::sync::mpsc::Receiver<()>,
}

impl PluginPollTask {
    fn start(plugins: &cupel_coding_agent::mcp::Plugins) -> Option<Self> {
        if plugins.event_servers().is_empty() {
            return None;
        }
        let plugins = plugins.clone();
        let (sender, notices) = tokio::sync::mpsc::channel(1);
        let worker = tokio::spawn(async move {
            if let Err(error) = plugins.run_event_polls(sender).await {
                tracing::warn!(%error, "MCP event polling stopped");
            }
        });
        Some(Self { worker, notices })
    }
}

impl Drop for PluginPollTask {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

/// What `/new` or hot reload asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadTarget {
    New,
    Current,
    Latest,
    Resume(String),
}

/// A `/themes` request handed to `Sessions` by the event loop. `Apply`
/// carries a resolved theme so an unknown id cannot reach the switch.
#[derive(Debug)]
pub enum ThemeRequest {
    List,
    Apply(std::sync::Arc<Theme>),
}

impl App {
    #[must_use]
    pub fn new(agent: Agent, meta: SessionMeta, recorder: SessionRecorder) -> Self {
        let mut command_candidates: Vec<Candidate> = commands::BUILTIN_COMMANDS
            .iter()
            .map(|c| Candidate {
                display: format!("{}  - {}", c.name, c.description),
                value: c.name.to_string(),
                is_dir: false,
            })
            .collect();
        for template in &meta.templates {
            command_candidates.push(Candidate {
                display: format!("{}  - {}", template.name, template.description),
                value: template.name.clone(),
                is_dir: false,
            });
        }
        // Argument value sets, after `/model ` the popup offers the catalog,
        // after `/thinking ` the levels no more typing ids from memory.
        // meta.models is the merged catalog (builtins + models.json +
        // discovered ollama models), resolved once at startup.
        let model_candidates = model_candidates(&meta.models);
        let thinking_candidates: Vec<Candidate> = [
            ("off", "no extended thinking"),
            ("minimal", "shortest thinking budget"),
            ("low", "small thinking budget"),
            ("medium", "moderate thinking budget"),
            ("high", "high thinking budget"),
            ("xhigh", "extra high thinking budget"),
            ("max", "maxium thinking budget"),
        ]
        .iter()
        .map(|(level, description)| Candidate {
            display: format!("{level}  - {description}"),
            value: (*level).to_string(),
            is_dir: false,
        })
        .collect();
        let provider_candidates = provider_candidates(&meta.models);
        let login_candidates = vec![Candidate {
            display:
                "openai-codex  - ChatGPT Plus/Pro browser login (append 'device' for headless)"
                    .to_string(),
            value: "openai-codex".to_string(),
            is_dir: false,
        }];
        // `/preset` offers the preset names from settings.json, sorted
        // (BTreeMap), each with what it switches to.
        let preset_candidates: Vec<Candidate> = meta
            .settings
            .presets
            .iter()
            .map(|(name, preset)| Candidate {
                display: format!("{name}  - {}", preset_summary(preset)),
                value: name.clone(),
                is_dir: false,
            })
            .collect();
        let (theme_files, theme_warnings) =
            cupel_coding_agent::themes::load_theme_files(meta.home.as_deref());
        let themes = crate::theme::registry(&theme_files);
        let theme_candidates: Vec<Candidate> = themes
            .iter()
            .map(|theme| Candidate {
                display: format!("{}  - {} ({})", theme.id, theme.name, theme.appearance),
                value: theme.id.to_string(),
                is_dir: false,
            })
            .collect();
        let logout_candidates = vec![Candidate {
            display: "openai-codex  - remove the stored ChatGPT login".to_string(),
            value: "openai-codex".to_string(),
            is_dir: false,
        }];
        let autocomplete = Autocomplete::new(&meta.cwd)
            .with_commands(command_candidates)
            .with_command_args("model", model_candidates)
            .with_command_args("thinking", thinking_candidates)
            .with_command_args("themes", theme_candidates)
            .with_command_args("preset", preset_candidates)
            .with_command_args("provider", provider_candidates)
            .with_command_args("login", login_candidates)
            .with_command_args("logout", logout_candidates)
            .with_command_args("hot-reload", Vec::new());
        // Restored history (a resume session) exists before the App does,
        // snapshot it so the transcript can replay it as cells.
        let history = agent.state().messages;
        let mut app = Self {
            agent,
            plugin_polls: PluginPollTask::start(&meta.plugins),
            meta,
            transcript: Transcript::default(),
            transcript_cache: TranscriptCache::default(),
            thinking_cells: std::collections::HashMap::new(),
            input: InputState::default(),
            last_esc: None,
            autocomplete,
            totals: UsageTotals::default(),
            usage_by_model: UsageByModel::default(),
            session_work_time: Duration::ZERO,
            usage_popup: None,
            run_events: None,
            scroll_from_bottom: 0,
            search: None,
            activity_focus: None,
            more_area: Rect::ZERO,
            last_transcript_height: 0,
            last_total_lines: 0,
            transcript_anchor: None,
            should_quit: false,
            recorder,
            pending_undo: None,
            pending_mcp_export: None,
            plugin_popup: None,
            pending_plugin: None,
            plugin_account: None,
            plugin_overrides: SessionOverrides::default(),
            startup: Startup::default(),
            session_candidates: SessionCandidates::default(),
            pending_prompt: None,
            deferred_prompt_hooks: Vec::new(),
            opening_prompt_shown: false,
            interrupted: false,
            mouse_captured: true,
            mouse_toggle_requested: false,
            edit_draft_requested: false,
            session_keys: std::collections::HashMap::new(),
            pending_reload: None,
            login: None,
            selected_cell: None,
            text_selection: None,
            last_transcript_lines: Vec::new(),
            tool_display: ToolDisplay::default(),
            frame: 0,
            context_tokens: 0,
            pending_copy: None,
            last_line_cells: Vec::new(),
            last_transcript_inner: Rect::ZERO,
            last_input_inner: Rect::ZERO,
            last_input_scroll: 0,
            input_scroll_override: None,
            last_input_max_scroll: 0,
            last_input_scrollbar_area: Rect::ZERO,
            input_scrollbar_dragging: false,
            last_scrollbar_area: Rect::ZERO,
            scrollbar_dragging: false,
            last_top_line: 0,
            last_answer: Status::New,
            update_requested: false,
            pending_theme: None,
            themes,
            activity: Activity::Waiting,
            run_started: None,
            question: None,
            questions: None,
            pending_transport_error: false,
        };
        app.replay_history(&history);
        for warning in std::mem::take(&mut app.meta.warnings) {
            app.notice(warning);
        }
        for warning in theme_warnings {
            app.notice(warning);
        }
        app.refresh_loaded_resources();
        // A startup condition (e.g. keyless start) also appears as a notice
        // instead of blocking the session.
        if let Some(warning) = app.meta.startup_warning.take() {
            app.notice(warning);
        }
        app.note_thinking_level();
        app
    }

    fn refresh_loaded_resources(&mut self) {
        self.transcript
            .set_loaded_resources(self.meta.plugins.statuses(), &self.meta.skills);
    }

    pub(crate) fn refresh_loaded_view(&mut self, view: &PluginView<'_>) {
        if self
            .transcript
            .cells()
            .iter()
            .any(|cell| matches!(cell, Cell::LoadedResources { .. }))
        {
            self.transcript
                .set_loaded_resources(view.statuses(), &self.meta.skills);
        }
    }

    pub(crate) fn refresh_mcp_skill_prompt(&self) {
        if self.freihaendig() {
            return;
        }
        if !self
            .meta
            .skills
            .iter()
            .any(|skill| matches!(&skill.origin, SkillOrigin::Mcp { .. }))
        {
            return;
        }
        let view = self.meta.plugins.view();
        let skills: Vec<_> = self
            .meta
            .skills
            .iter()
            .filter(|skill| match &skill.origin {
                SkillOrigin::Local { .. } => true,
                SkillOrigin::Mcp { server, .. } => view.statuses().any(|(id, status)| {
                    id == server && matches!(status, ServerStatus::Ready { .. })
                }),
            })
            .cloned()
            .collect();
        self.agent
            .set_system_prompt(system_prompt::with_skill_catalog(
                &self.meta.base_system_prompt,
                &skills,
            ));
    }

    pub(crate) fn plugin_popup(&self) -> Option<&Popup> {
        self.plugin_popup.as_ref()
    }

    /// Modal views handle events before the prompt and show their own controls.
    pub(crate) fn prompt_keys_active(&self) -> bool {
        self.usage_popup.is_none()
            && self.plugin_popup.is_none()
            && self.plugin_account.is_none()
            && self
                .question
                .as_ref()
                .and_then(|open| open.pending.mcp_review())
                .is_none()
    }

    pub(crate) fn plugin_account_prompt(&self) -> Option<String> {
        let url = self.plugin_account.as_ref()?.url.borrow();
        Some(if url.is_empty() {
            "Waiting for MCP account action · Esc close".into()
        } else {
            let url = url.as_str();
            format!("Open this URL in your browser on this machine:\n\n{url}\n\nEsc cancel")
        })
    }

    fn install_plugins(&mut self, plugins: cupel_coding_agent::mcp::Plugins) {
        self.plugin_polls = PluginPollTask::start(&plugins);
        self.meta.plugins = plugins;
        if self.freihaendig() {
            self.recorder.bind_code_plugins(self.meta.plugins.clone());
            self.refresh_loaded_resources();
            return;
        }
        let tools = self
            .agent
            .tools()
            .iter()
            .filter(|tool| tool.name() != "mcp")
            .cloned()
            .chain(self.meta.plugins.tool())
            .collect();
        self.agent.set_tools(tools);
        self.agent.set_system_prompt(self.meta.system_prompt());
        self.text_selection = None;
        self.selected_cell = None;
        self.transcript_anchor = None;
        self.refresh_loaded_resources();
    }

    pub(crate) fn freihaendig(&self) -> bool {
        self.agent.tools().iter().any(|tool| tool.name() == "code")
            || system_prompt::is_freihaendig(&self.meta.base_system_prompt)
    }

    pub(crate) async fn apply_pending_plugin(&mut self) {
        if self.is_running() {
            return;
        }
        let Some((id, change)) = self.pending_plugin.take() else {
            return;
        };
        let registered = matches!(change, PluginEdit::Register(_));
        let setup = matches!(change, PluginEdit::Setup(_, _));
        let permissions = matches!(change, PluginEdit::Permissions(_));
        let result = self
            .meta
            .plugins
            .apply(id.clone(), change, &mut self.meta.skills, &self.recorder)
            .await;
        match result {
            Ok((plugins, overrides, warnings)) => {
                self.plugin_overrides = overrides;
                self.install_plugins(plugins);
                if setup {
                    self.plugin_popup = Some(Popup::tools(&id, &self.meta.plugins, true));
                } else if permissions {
                    self.notice(format!(
                        "Saved tool permissions for {}.",
                        crate::plugins::label(&id)
                    ));
                } else if registered {
                    self.notice(format!("Registered {id}. Open /mcp {id} to sign in if needed and choose Session → On."));
                }
                for warning in warnings {
                    self.notice(warning);
                }
            }
            Err(error) => self
                .plugin_popup
                .get_or_insert_with(Popup::default)
                .error(error.to_string()),
        }
    }

    /// Say so when the model cannot do the thinking level that was asked for.
    /// Only "off" can differ (see `effective_thinking_level`), the footer
    /// shows the level that is really used.
    fn note_thinking_level(&mut self) {
        if !self.agent.model_uses_persistent_reasoning()
            && self.agent.thinking_level().is_none()
            && let Some(level) = self.agent.effective_thinking_level()
        {
            let level = cupel_core::types::ModelThinkingLevel::from(level);
            self.notice(format!(
                "{} cannot turn thinking off, using {}",
                self.meta.model_name,
                level.as_str()
            ));
        }
    }

    /// Rebuild transcript cells from restored history so a resumed session
    /// looks like it never ended. Mirrors the live `MessageEnd` /
    /// `ToolExecutionEnd` handling in `on_agent_event`, but reads finalized
    /// messages instead of streaming events.
    fn replay_history(&mut self, messages: &[AgentMessage]) {
        if messages.is_empty() {
            return;
        }
        self.transcript.push(Cell::Notice {
            text: format!(
                "resumed session {} ({} messages)",
                self.recorder.session_id(),
                messages.len()
            ),
        });
        for message in messages {
            match message {
                AgentMessage::Llm(Message::User(user)) => {
                    self.show_terminal_transport_error();
                    let text = match &user.content {
                        UserContentBody::Text(text) => text.clone(),
                        UserContentBody::Blocks(_) => "(rich message)".to_string(),
                    };
                    let cell = match text.strip_prefix(cupel_agent::compaction::COMPACTION_MARKER) {
                        Some(summary) => Cell::Summary {
                            text: summary.trim_start().to_string(),
                        },
                        None => Cell::User { text },
                    };
                    if matches!(cell, Cell::User { .. }) {
                        self.transcript.promote_final_answer();
                    }
                    self.transcript.push(cell);
                }
                AgentMessage::Llm(Message::Assistant(assistant)) => {
                    for content in &assistant.content {
                        let cell = match content {
                            AssistantContent::Thinking(t) => Cell::Thinking {
                                text: t.thinking.clone(),
                                collapsed: false,
                            },
                            AssistantContent::Text(t) => Cell::Assistant {
                                text: t.text.clone(),
                            },
                            AssistantContent::ToolCall(tool_call) => Cell::Tool {
                                id: tool_call.id.clone(),
                                name: tool_call.name.clone(),
                                call: self
                                    .agent
                                    .describe_tool_call(&tool_call.name, &tool_call.arguments),
                                display: self.tool_display,
                                started_at: None,
                                live: None,
                                result: None,
                            },
                        };
                        self.transcript.push(cell);
                    }
                    // Same error/usage bookkeeping as the live path, so
                    // /usage stays truthful across a resume.
                    self.account_assistant(assistant);
                }
                AgentMessage::Llm(Message::ToolResult(result)) => {
                    self.transcript.attach_tool_result(
                        &result.tool_call_id,
                        tool_outcome(&result.content, result.details.as_ref(), result.is_error),
                    );
                }
                AgentMessage::Custom { .. } | AgentMessage::Metadata { .. } => {
                    self.account_checkpoint(message);
                }
            }
        }
        self.show_terminal_transport_error();
        self.transcript.promote_final_answer();
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        self.run_events.is_some()
    }

    #[must_use]
    pub(crate) fn has_pending_loop_action(&self) -> bool {
        self.should_quit
            || self.pending_copy.is_some()
            || self.mouse_toggle_requested
            || self.edit_draft_requested
            || self.pending_reload.is_some()
            || self.update_requested
            || self.pending_theme.is_some()
            || self.pending_undo.is_some()
            || self.pending_mcp_export.is_some()
            || (self.pending_plugin.is_some() && !self.is_running())
            || (self.pending_prompt.is_some() && !self.startup.connecting_mcp())
    }

    #[must_use]
    pub fn status(&self) -> Status {
        if self.question.is_some() {
            Status::Asking
        } else if self.is_running() {
            Status::Running
        } else {
            self.last_answer
        }
    }

    #[must_use]
    pub fn program_status(&self) -> (ProgramState, Option<String>) {
        if let Some(login) = &self.login {
            return match login.state() {
                login::LoginState::Working => (ProgramState::Working, Some("logging in".into())),
                login::LoginState::Waiting => (
                    ProgramState::Blocked(BlockedKind::Auth),
                    Some("complete login".into()),
                ),
            };
        }
        if self.last_answer == Status::Cancelled {
            return (ProgramState::Idle, None);
        }
        if let Some(question) = &self.question {
            return (
                ProgramState::Blocked(BlockedKind::Question),
                Some(question.pending.question().question.clone()),
            );
        }
        match self.status() {
            Status::Running => (ProgramState::Working, Some(self.activity.to_string())),
            Status::Done => (ProgramState::Done, None),
            Status::Failed => (ProgramState::Error, None),
            Status::New | Status::Asking | Status::Cancelled => (ProgramState::Idle, None),
        }
    }

    /// What a restart would lose in this session, or `None` when nothing would. A
    /// restart keeps what is on disk and nothing else.
    #[must_use]
    pub fn restart_blocker(&self) -> Option<&'static str> {
        if self.is_running() || self.pending_prompt.is_some() {
            return Some("is still working");
        }
        if self.recorder.has_active_remote_skill() {
            return Some("used an MCP skill and cannot be resumed");
        }
        if !self.input.is_empty() {
            return Some("has unsent text in its input box");
        }
        if self.login.is_some() {
            return Some("waits for a login");
        }
        // the resume option brings back what the transcript holds. When that is less than the
        // history (persistence is off, a write failed), the rest would be lost.
        let history = self.agent.state().messages.len();
        let saved = self
            .recorder
            .transcript()
            .and_then(|path| cupel_coding_agent::session::load_transcript(path).ok())
            .map_or(0, |(_, messages)| messages.len());
        (saved < history).then_some("has history its transcript file lacks")
    }

    pub fn tick(&mut self) {
        self.frame = self.frame.wrapping_add(1);
    }

    pub fn on_terminal_event(&mut self, event: Event) {
        if self.plugin_account.is_some() {
            if matches!(event, Event::Key(key) if key.kind == KeyEventKind::Press && key.code == KeyCode::Esc)
            {
                self.plugin_account = None;
            }
            return;
        }
        if let Some(open) = &mut self.question
            && open.pending.mcp_review().is_some()
        {
            if let Event::Key(key) = event
                && key.kind == KeyEventKind::Press
            {
                match (key.code, key.modifiers) {
                    (KeyCode::Esc, _) => self.question = None,
                    (KeyCode::Up, KeyModifiers::NONE) => {
                        open.selected = open.selected.saturating_sub(1);
                    }
                    (KeyCode::Down, KeyModifiers::NONE) => {
                        open.selected =
                            (open.selected + 1).min(open.pending.question().options.len() - 1);
                    }
                    (KeyCode::PageUp | KeyCode::PageDown, KeyModifiers::NONE) => {
                        let review = &mut open.call_review;
                        let page_rows = std::mem::take(&mut review.page_rows);
                        review.offset = if key.code == KeyCode::PageUp {
                            review.offset.saturating_sub(page_rows)
                        } else {
                            review.offset.saturating_add(page_rows)
                        };
                        review.can_remember = false;
                    }
                    (KeyCode::Enter, KeyModifiers::NONE)
                        if open.call_review.allows(open.selected) =>
                    {
                        if let Some(open) = self.question.take() {
                            open.pending.answer(Answer::Picked(open.selected));
                        }
                    }
                    (KeyCode::Char('c'), KeyModifiers::CONTROL) => self.abort_run(),
                    _ => {}
                }
            } else if matches!(event, Event::Resize(..)) {
                open.call_review = CallReview::default();
            }
            return;
        }
        if let Some(popup) = &mut self.plugin_popup {
            match popup.on_event(&event, &self.meta.plugins) {
                Action::KeepOpen => {}
                Action::Close => self.plugin_popup = None,
                Action::Account { id, action } => {
                    if self.mode_change_busy() {
                        if let Some(popup) = &mut self.plugin_popup {
                            popup.error(
                                "Wait for the current turn before managing accounts.".into(),
                            );
                        }
                    } else {
                        let plugins = self.meta.plugins.clone();
                        self.plugin_popup = None;
                        let (sender, url) = tokio::sync::watch::channel(String::new());
                        let manual =
                            cupel_coding_agent::workspace_execution::WorkspaceExecution::requested(
                            );
                        let task = tokio::spawn(async move {
                            let result = plugins
                                .manage_account(&id, action, |target| {
                                    if !manual {
                                        login::open_browser(target);
                                    }
                                    sender.send_replace(target.to_owned());
                                })
                                .await;
                            PluginAccountResult { id, result }
                        });
                        self.plugin_account = Some(PluginAccountTask { task, url });
                    }
                }
                Action::Apply {
                    id,
                    change,
                    disables,
                } => {
                    if self.mode_change_busy() && !(disables && self.is_running()) {
                        if let Some(popup) = &mut self.plugin_popup {
                            popup.error(
                                "Wait for the current turn before editing this selection.".into(),
                            );
                        }
                    } else {
                        self.plugin_popup = None;
                        self.pending_plugin = Some((id, *change));
                        if self.is_running() {
                            self.abort_run();
                        }
                    }
                }
            }
            return;
        }
        // Count Esc before dispatch: dismissing a modal still counts as the first press.
        let mut double_esc = false;
        match &event {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                if key.code == KeyCode::Esc && key.modifiers.is_empty() {
                    let now = Instant::now();
                    double_esc = self
                        .last_esc
                        .replace(now)
                        .is_some_and(|previous| now.duration_since(previous) <= DOUBLE_ESC_WINDOW);
                } else {
                    self.last_esc = None;
                }
            }
            Event::Paste(_) | Event::Mouse(_) | Event::FocusLost => self.last_esc = None,
            _ => {}
        }
        if let Some(popup) = &mut self.usage_popup {
            self.scrollbar_dragging = false;
            self.input_scrollbar_dragging = false;
            if let Some(selection) = &mut self.text_selection {
                selection.dragging = false;
            }
            // Preserve process control and the existing mouse capture toggle.
            let global = matches!(
                &event,
                Event::Key(key) if key.kind == KeyEventKind::Press
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('c' | 'd' | 'y'))
            );
            if !global {
                if !matches!(&event, Event::Mouse(_) if !self.mouse_captured)
                    && popup.on_terminal_event(&event)
                {
                    self.usage_popup = None;
                }
                return;
            }
        }
        if self.handle_transcript_navigation(&event) {
            return;
        }
        match event {
            // Windows terminals report key releases too, only act on press.
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                self.input_scroll_override = None;
                self.input_scrollbar_dragging = false;
                self.on_key(key, double_esc);
            }
            Event::Paste(text) => {
                self.input_scroll_override = None;
                self.input_scrollbar_dragging = false;
                self.input.insert_str(&text);
                self.autocomplete
                    .refresh(self.input.text(), self.input.cursor());
            }
            // The wheel scrolls the transcript wherever the pointer is the
            // same clamped movement as PgUp/PgDn, at the conventional
            // 3 lines per notch step. Text selection and wheel scrolling share
            // capture; Ctrl+Y remains a native terminal selection fallback.
            Event::Mouse(mouse) if self.mouse_captured => match mouse.kind {
                MouseEventKind::ScrollUp => self.scroll_by(3),
                MouseEventKind::ScrollDown => self.scroll_by(-3),
                MouseEventKind::Down(MouseButton::Left) => {
                    self.cancel_mouse_drag();
                    self.scrollbar_dragging = self
                        .last_scrollbar_area
                        .contains(Position::new(mouse.column, mouse.row));
                    self.input_scrollbar_dragging = self
                        .last_input_scrollbar_area
                        .contains(Position::new(mouse.column, mouse.row));
                    if self.scrollbar_dragging {
                        self.scroll_to_scrollbar_row(mouse.row);
                    } else if self.input_scrollbar_dragging {
                        self.scroll_input_to_row(mouse.row);
                    } else {
                        self.text_selection = None;
                        if self
                            .last_transcript_inner
                            .contains(Position::new(mouse.column, mouse.row))
                        {
                            let point = self.selection_point(mouse.column, mouse.row);
                            self.text_selection = Some(TextSelection::new(
                                point,
                                usize::from(mouse.row - self.last_transcript_inner.y),
                            ));
                        }
                        self.click(mouse.column, mouse.row);
                    }
                }
                MouseEventKind::Drag(MouseButton::Left) if self.scrollbar_dragging => {
                    self.scroll_to_scrollbar_row(mouse.row);
                }
                MouseEventKind::Drag(MouseButton::Left) if self.input_scrollbar_dragging => {
                    self.scroll_input_to_row(mouse.row);
                }
                MouseEventKind::Drag(MouseButton::Left) => {
                    self.extend_text_selection(mouse.column, mouse.row);
                }
                MouseEventKind::Up(_) | MouseEventKind::Down(_) => {
                    if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
                        self.extend_text_selection(mouse.column, mouse.row);
                    }
                    self.cancel_mouse_drag();
                }
                _ => {}
            },
            // The next draw uses the new size; don't retain a drag on old geometry.
            Event::Resize(_, _) => {
                self.text_selection = None;
                self.cancel_mouse_drag();
            }
            Event::FocusLost => self.cancel_mouse_drag(),
            _ => {}
        }
    }

    fn handle_activity(&mut self, event: &Event) -> bool {
        if self.mouse_captured
            && let (Some(focus), Event::Mouse(mouse)) = (&mut self.activity_focus, event)
        {
            match mouse.kind {
                MouseEventKind::ScrollUp => {
                    focus.offset = focus.offset.saturating_sub(3);
                    return true;
                }
                MouseEventKind::ScrollDown => {
                    focus.offset = focus.offset.saturating_add(3);
                    return true;
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    let position = Position::new(mouse.column, mouse.row);
                    if self.last_input_inner.contains(position)
                        || self.last_scrollbar_area.contains(position)
                    {
                        self.activity_focus = None;
                    }
                }
                _ => {}
            }
        }
        let Event::Key(key) = event else {
            return self.activity_focus.is_some() && matches!(event, Event::Paste(_));
        };
        if key.kind != KeyEventKind::Press {
            return false;
        }
        let cells = self.transcript.cells();
        let tools = || {
            cells
                .iter()
                .enumerate()
                .filter_map(|(i, c)| matches!(c, Cell::Tool { .. }).then_some(i))
        };
        let Some(focus) = &mut self.activity_focus else {
            if key.code != KeyCode::F(6)
                || !key.modifiers.is_empty()
                || self.search.is_some()
                || self.question.is_some()
            {
                return false;
            }
            if let Some(cell) = tools().next_back() {
                self.activity_focus = Some(ActivityFocus { cell, offset: 0 });
                self.text_selection = None;
                self.cancel_mouse_drag();
            }
            return true;
        };
        if key.modifiers == KeyModifiers::CONTROL {
            match key.code {
                KeyCode::Char('c' | 'd' | 'y' | 't' | 'o') => return false,
                KeyCode::Char('f') | KeyCode::End => {
                    self.activity_focus = None;
                    return false;
                }
                _ => return true,
            }
        }
        if !key.modifiers.is_empty() {
            return true;
        }
        let current = focus.cell;
        let next = match key.code {
            KeyCode::F(6) | KeyCode::Esc => {
                self.activity_focus = None;
                self.last_esc = None;
                return true;
            }
            KeyCode::Up | KeyCode::Char('k') => tools().rfind(|i| *i < current),
            KeyCode::Down | KeyCode::Char('j') => tools().find(|i| *i > current),
            KeyCode::Home => tools().next(),
            KeyCode::End => tools().next_back(),
            // Put failures after the current card first, wrapping at the end.
            KeyCode::Char('f') => tools()
                .filter(|i| {
                    matches!(&cells[*i], Cell::Tool { result: Some(outcome), .. } if outcome.failed())
                })
                .min_by_key(|i| (*i <= current, *i)),
            KeyCode::Enter => {
                self.transcript.toggle_tool(current);
                focus.offset = 0;
                return true;
            }
            KeyCode::PageUp | KeyCode::PageDown => {
                let page = usize::from(self.last_transcript_height).saturating_sub(1).max(1);
                focus.offset = if key.code == KeyCode::PageUp {
                    focus.offset.saturating_sub(page)
                } else {
                    focus.offset.saturating_add(page)
                };
                return true;
            }
            _ => None,
        };
        if let Some(cell) = next {
            focus.cell = cell;
            focus.offset = 0;
        }
        true
    }

    fn handle_transcript_navigation(&mut self, event: &Event) -> bool {
        if self.handle_activity(event) {
            return true;
        }
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => match (key.code, key.modifiers) {
                (KeyCode::Char('f'), KeyModifiers::CONTROL) => {
                    self.cancel_mouse_drag();
                    self.search.get_or_insert_with(TranscriptSearch::default);
                    return true;
                }
                (KeyCode::End, KeyModifiers::CONTROL) => {
                    self.follow_latest();
                    return true;
                }
                (KeyCode::Esc, _) if self.search.is_some() => {
                    self.search = None;
                    return true;
                }
                (KeyCode::Char('c' | 'd' | 'y'), KeyModifiers::CONTROL) => return false,
                _ => {}
            },
            Event::Mouse(mouse)
                if self.mouse_captured
                    && mouse.kind == MouseEventKind::Down(MouseButton::Left)
                    && self
                        .more_area
                        .contains(Position::new(mouse.column, mouse.row)) =>
            {
                self.follow_latest();
                return true;
            }
            _ => {}
        }
        if let Some(search) = &mut self.search {
            search.on_event(event, &self.last_transcript_lines);
            return true;
        }
        false
    }

    fn follow_latest(&mut self) {
        self.activity_focus = None;
        self.search = None;
        self.transcript_anchor = None;
        self.scroll_from_bottom = 0;
        self.more_area = Rect::ZERO;
        self.cancel_mouse_drag();
    }

    pub(crate) fn steer_next_key(&self) -> (&'static str, char) {
        let configured = self
            .meta
            .settings
            .extra
            .get("steerNextKey")
            .and_then(serde_json::Value::as_str);
        let default = ("Ctrl+N", 'n');
        [
            default,
            ("Ctrl+B", 'b'),
            ("Ctrl+K", 'k'),
            ("Ctrl+P", 'p'),
            ("Ctrl+X", 'x'),
        ]
        .into_iter()
        .find(|(label, _)| configured.is_some_and(|key| key.eq_ignore_ascii_case(label)))
        .unwrap_or(default)
    }

    fn on_key(&mut self, key: KeyEvent, double_esc: bool) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if key.modifiers == KeyModifiers::CONTROL
            && key.code == KeyCode::Char(self.steer_next_key().1)
        {
            if self.question.is_some() {
                self.answer_question();
            } else {
                self.submit(Delivery::SteerNext);
            }
            return;
        }

        if key.code == KeyCode::Enter {
            // Alt+Enter is unbound. Handle prompt newlines before completion or
            // questions can consume Enter as acceptance or submission.
            if alt {
                return;
            }
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                self.input.insert('\n');
                self.refresh_autocomplete();
                return;
            }
        }

        // It consumes only the keys it needs, everything else (Ctrl C
        // included) falls through so session control never changes meaning.
        // Visible but  not merely open, a session with zero matches renders
        // nothing, and an invisible popup swallowing Enter would make a
        // typo'd `/model xyz` un submittable.
        // A fully typed `/hot-reload` runs on Enter. Tab or a space still
        // opens the opening-prompt suggestions for an explicit resume.
        let bare_reload = key.code == KeyCode::Enter && self.bare_hot_reload();
        if self.autocomplete.visible().is_some() && !bare_reload {
            match (key.code, ctrl, alt) {
                // Esc closes the popup it does not abort the run. A second
                // Esc (popup now closed) aborts as usual.
                (KeyCode::Esc, ..) => {
                    self.autocomplete.close();
                    return;
                }
                // Up/Down move the selection, not the prompt history.
                (KeyCode::Up, ..) => {
                    self.autocomplete.move_up();
                    return;
                }
                (KeyCode::Down, ..) => {
                    self.autocomplete.move_down();
                    return;
                }
                // Tab or Enter accept but Enter does not submit while open.
                (KeyCode::Tab, ..) | (KeyCode::Enter, false, false) => {
                    if let Some(completion) = self.autocomplete.accept(self.input.cursor()) {
                        self.input.replace_range(
                            completion.start,
                            completion.end,
                            &completion.insert,
                        );
                    }
                    // Refresh decides what happens next, a completed file no
                    // longer forms a token (trailing space) so the popup
                    // closes, a directory still does, so it keeps completing.
                    self.refresh_autocomplete();
                    return;
                }
                _ => {}
            }
        }

        // An open question takes the keys that answer it. Everything else works as
        // usual, typing writes an answer of one's own, Shift+Enter adds a line to it,
        // and Esc aborts the run.
        if let Some(open) = &mut self.question {
            let last = open.pending.question().options.len().saturating_sub(1);
            match (key.code, ctrl, alt) {
                (KeyCode::Up, _, false) => {
                    open.selected = open.selected.saturating_sub(1);
                    return;
                }
                (KeyCode::Down, _, false) => {
                    open.selected = (open.selected + 1).min(last);
                    return;
                }
                // Ctrl+Enter answers too, a steered prompt would wait behind the very
                // question it should answer.
                (KeyCode::Enter, ..) | (KeyCode::Char('j'), true, _) => {
                    self.answer_question();
                    return;
                }
                _ => {}
            }
        }

        match (key.code, ctrl, alt) {
            (KeyCode::Char('c'), true, _) => {
                if self.is_running() {
                    // First Ctrl C aborts the run, when idle it quits.
                    self.abort_run();
                } else {
                    self.should_quit = true;
                }
            }
            (KeyCode::Char('d'), true, _) if self.input.is_empty() && !self.is_running() => {
                self.should_quit = true;
            }
            // A waiting login is the newest interaction but the esc addresses
            // it first, a second esc then aborts the run as usual.
            (KeyCode::Esc, ..) if self.login.is_some() => {
                self.login = None; // Drop cancels the background task.
                self.notice("login cancelled");
            }
            (KeyCode::Esc, ..) if self.is_running() => self.abort_run(),
            (KeyCode::Esc, ..) if self.waiting_for_mcp() => {
                self.restore_queued();
                self.refresh_autocomplete();
            }
            (KeyCode::Esc, ..) => {
                self.selected_cell = None;
                self.text_selection = None;
                if double_esc {
                    self.input.clear();
                    self.autocomplete.close();
                    self.last_esc = None;
                }
            }

            // Ctrl+Y toggles "selection mode", mouse capture off so the
            // Terminal owns the mouse again (select + copy text natively),
            // then back on for wheel scrolling. Only requested here when the
            // event loop owns the terminal and issues the actual commands.
            (KeyCode::Char('y'), true, _) => self.mouse_toggle_requested = true,
            // Ctrl+O copies, the clicked block, or with nothing selected
            // * the latest answer, so the everyday "grab the result"
            // gesture needs no mouse at all.
            (KeyCode::Char('o'), true, _) => self.copy_selected(),
            (KeyCode::Char('g'), true, false) => {
                if self.recorder.has_active_remote_skill()
                    || cupel_coding_agent::workspace_execution::WorkspaceExecution::requested()
                {
                    self.notice("external editor unavailable in a restricted session; use the inline composer");
                } else {
                    self.edit_draft_requested = true;
                }
            }
            (KeyCode::Char('r'), true, _) => {
                self.anchor_transcript(self.last_top_line);
                self.transcript.toggle_all_reasoning();
            }
            // Ctrl+T cycles preview, one-line headers, and full output.
            (KeyCode::Char('t'), true, _) => {
                self.tool_display = self.tool_display.next();
                self.transcript.set_all_tools_display(self.tool_display);
            }
            (KeyCode::PageUp, ..) => {
                self.scroll_by(i64::from(self.last_transcript_height / 2).max(1));
            }
            (KeyCode::PageDown, ..) => {
                self.scroll_by(-i64::from(self.last_transcript_height / 2).max(1));
            }

            // Ctrl+Enter steers; keep Ctrl+J as an alternative binding.
            (KeyCode::Enter | KeyCode::Char('j'), true, _) => {
                self.submit(Delivery::Steer);
            }
            (KeyCode::Enter, ..) => self.submit(Delivery::Queue),
            (KeyCode::Backspace, ..) => {
                self.input.delete_back();
                self.refresh_autocomplete();
            }
            (KeyCode::Delete, ..) => {
                self.input.delete_forward();
                self.refresh_autocomplete();
            }
            (KeyCode::Left, true, _) | (KeyCode::Left, _, true) => {
                self.input.move_word_left();
                self.refresh_autocomplete_if_open();
            }
            (KeyCode::Right, true, _) | (KeyCode::Right, _, true) => {
                self.input.move_word_right();
                self.refresh_autocomplete_if_open();
            }
            (KeyCode::Left, ..) => {
                self.input.move_left();
                self.refresh_autocomplete_if_open();
            }
            (KeyCode::Right, ..) => {
                self.input.move_right();
                self.refresh_autocomplete_if_open();
            }
            (KeyCode::Home, ..) | (KeyCode::Char('a'), true, _) => {
                self.input.move_home();
                self.refresh_autocomplete_if_open();
            }
            (KeyCode::End, ..) | (KeyCode::Char('e'), true, _) => {
                self.input.move_end();
                self.refresh_autocomplete_if_open();
            }
            (KeyCode::Up, _, true) => {
                if self.restore_queued() == 0 {
                    self.notice("no queued messages to restore");
                }
            }
            (KeyCode::Up | KeyCode::Down, false, false) if key.modifiers.is_empty() => {
                let up = key.code == KeyCode::Up;
                if self.input.is_empty() || self.input.is_browsing_history() {
                    if up {
                        self.input.history_prev();
                    } else {
                        self.input.history_next();
                    }
                    self.autocomplete.close();
                } else {
                    self.input.move_vertical(
                        if up { -1 } else { 1 },
                        usize::from(self.last_input_inner.width),
                    );
                    self.refresh_autocomplete_if_open();
                }
            }
            (KeyCode::Char(c), false, false) => {
                self.input.insert(c);
                self.refresh_autocomplete();
            }
            _ => {}
        }
    }

    pub(crate) fn bare_hot_reload(&self) -> bool {
        self.input.text() == "/hot-reload"
    }

    /// Edits (typing, deleting, pasting) re evaluate the popup and may open
    /// a session but  completion is typing driven.
    fn refresh_autocomplete(&mut self) {
        if matches!(self.session_candidates, SessionCandidates::Unrequested)
            && command_arg_token_at_cursor(self.input.text(), self.input.cursor())
                .is_some_and(|(name, _, _)| name == "hot-reload")
        {
            self.session_candidates = match self.recorder.sessions_dir() {
                Some(dir) => {
                    let dir = dir.to_path_buf();
                    let (send, receive) = tokio::sync::oneshot::channel();
                    let _ = std::thread::Builder::new()
                        .name("session-completion".into())
                        .spawn(move || {
                            let _ = send.send(list_session_candidates(&dir));
                        });
                    SessionCandidates::Loading(receive)
                }
                None => SessionCandidates::Loaded,
            };
        }
        self.autocomplete
            .refresh(self.input.text(), self.input.cursor());
    }

    /// Cursor motion only keeps an already open session accurate (or closes
    /// it when the cursor leaves the token). Moving into an existing
    /// `@token` never surprise opens the popup.
    fn refresh_autocomplete_if_open(&mut self) {
        if self.autocomplete.is_open() {
            self.refresh_autocomplete();
        }
    }

    /// `/new` or hot reload, rebuild from `.cupel` configuration, consuming
    /// the old App and returning its replacement (the event loop rebinds).
    /// Failed resume keeps the old history and configuration.
    ///
    /// All modes keep the current model, thinking level, API keys entered with
    /// `/provider`, and mouse capture state.
    pub async fn hot_reload(mut self, target: ReloadTarget) -> Self {
        if self.mode_change_busy() {
            self.notice("reload requires idle work and empty prompt queues; retry when idle");
            return self;
        }
        let cwd = std::path::PathBuf::from(&self.meta.cwd);
        match target {
            ReloadTarget::New => self.reload_new(&cwd).await,
            ReloadTarget::Current => self.reload_in_place(&cwd).await,
            ReloadTarget::Latest => {
                let latest =
                    cupel_coding_agent::session::find_latest(self.meta.home.as_deref(), &cwd);
                match latest {
                    Some(path) if self.recorder.transcript() != Some(path.as_path()) => {
                        self.reload_transcript(&cwd, &path).await
                    }
                    // Keep live state when the newest transcript is already open
                    // or there is no saved session to resume.
                    _ => self.reload_in_place(&cwd).await,
                }
            }
            ReloadTarget::Resume(query) => self.reload_resume(&cwd, &query).await,
        }
    }

    /// `/new`, end the old session and rebuild with an unused id and no history.
    async fn reload_new(self, cwd: &std::path::Path) -> Self {
        let mut timestamp = cupel_core::types::now_ms();
        let session_id = loop {
            let id = format!("cupel-{timestamp}");
            // Rapid resets or a resumed session must never reuse a transcript.
            if id != self.recorder.session_id()
                && !self
                    .recorder
                    .sessions_dir()
                    .is_some_and(|dir| dir.join(format!("{id}.jsonl")).exists())
            {
                break id;
            }
            timestamp += 1;
        };
        let mut app = self.reload_session(cwd, session_id, Vec::new()).await;
        app.notice("new session");
        app
    }

    /// In-place hot reload, the running session continues same id, same
    /// history, same transcript file, and no session end hook (the session
    /// is not ending). Fresh templates, models, skills, bash deny rules, and
    /// tools are swapped in. Context files (AGENTS.md/CLAUDE.md) get delta
    /// treatment, the system prompt keeps the text embedded at session
    /// start, and only a unified diff of what changed on disk is appended
    /// to the conversation the full file is never sent twice.
    async fn reload_in_place(mut self, cwd: &std::path::Path) -> Self {
        if self.recorder.has_active_remote_skill() {
            self.notice("start a new session to reload configuration after MCP skill activation");
            return self;
        }
        self.cancel_startup();
        self.recorder.reset_jobs().await;
        let state = self.agent.state();
        let registry = self.agent.registry();
        let (mut ingredients, discovery) = cupel_coding_agent::bootstrap::prepare(
            cwd,
            self.meta.home.as_deref(),
            &registry,
            Frontend::Tui,
        )
        .await;
        ingredients.bind_session(&self.recorder, cwd);
        if self.freihaendig()
            && let Err(reason) = ingredients.use_freihaendig(&self.recorder, cwd).await
        {
            self.notice(reason);
            return self;
        }
        let startup = Startup::spawn(
            self.meta.home.clone(),
            cwd.to_path_buf(),
            discovery.mcp,
            self.plugin_overrides.clone(),
            Some(discovery.ollama),
            std::sync::Arc::clone(&registry),
        );
        let warning_suffix = if ingredients.warnings.is_empty() {
            ""
        } else {
            " with warnings"
        };

        // The delta between what the session started with and what is on
        // disk now, as a user message the next request will carry.
        let delta_message = cupel_coding_agent::resources::context_delta(
            &self.meta.context_files,
            &ingredients.context_files,
        )
        .map(AgentMessage::user_text);
        let mut seeded = state.messages.clone();
        if let Some(message) = &delta_message {
            seeded.push(message.clone());
        }

        let session_id = self.recorder.session_id().to_string();
        let mut options = cupel_agent::AgentOptions::new(state.model.clone(), registry);
        options.tools = ingredients.tools;
        options.hooks = std::sync::Arc::new(ingredients.hooks);
        let provider = state.model.provider.as_str();
        options.api_key = self.session_keys.get(provider).cloned().or_else(|| {
            cupel_coding_agent::providers::resolve_api_key(provider, &ingredients.settings)
        });
        options.thinking_level = state.thinking_level;
        options.tool_execution = cupel_agent::ToolExecutionMode::Parallel;
        options.session_id = Some(session_id);
        options.messages = seeded;

        let meta = cupel_coding_agent::modes::SessionMeta {
            model_name: state.model.name.clone(),
            provider: state.model.provider.as_str().to_string(),
            cwd: self.meta.cwd.clone(),
            templates: ingredients.templates,
            settings: ingredients.settings,
            models: ingredients.models,
            home: self.meta.home.clone(),
            startup_warning: None,
            warnings: ingredients.warnings,
            context_files: ingredients.context_files,
            skills: ingredients.skills,
            plugins: ingredients.plugins,
            base_system_prompt: if self.freihaendig() {
                ingredients.base_system_prompt
            } else {
                self.meta.base_system_prompt.clone()
            },
        };
        options.system_prompt = meta.system_prompt();

        // The session continues, retain its open transcript, started state,
        // and pending hook chain rather than creating a fresh recorder.
        let mut app = Self::new(cupel_agent::Agent::new(options), meta, self.recorder);
        app.set_startup(startup);
        app.session_work_time = self.session_work_time;
        app.questions = ingredients.questions;
        app.plugin_overrides = self.plugin_overrides;
        app.session_keys = self.session_keys;
        app.mouse_captured = self.mouse_captured;
        if let Some(message) = delta_message {
            // The transcript file gets the update too a later resume
            // replays the same conversation the model saw.
            app.recorder.record(&message);
            app.notice(format!(
                "configuration reloaded in place{warning_suffix} - context changes appended to the conversation"
            ));
        } else {
            app.notice(format!(
                "configuration reloaded in place{warning_suffix} - no context file changes"
            ));
        }
        app
    }

    /// Hot reload with an opening-prompt search, full rebuild with freshly loaded
    /// configuration (incl. a fresh system prompt a resumed session gets
    /// the current context files embedded), history seeded from that
    /// session's transcript.
    async fn reload_resume(mut self, cwd: &std::path::Path, query: &str) -> Self {
        // Resolve the target session before tearing anything down.
        let result = self
            .recorder
            .sessions_dir()
            .ok_or_else(|| "session persistence is disabled (no cupel home)".to_string())
            .and_then(|dir| cupel_coding_agent::session::find_session_in(dir, query));
        let path = match result {
            Ok(path) => path,
            Err(problem) => {
                self.notice(problem);
                return self;
            }
        };
        self.reload_transcript(cwd, &path).await
    }

    async fn reload_transcript(mut self, cwd: &std::path::Path, path: &std::path::Path) -> Self {
        let (session_id, seeded) = match cupel_coding_agent::session::load_transcript(path) {
            Ok((header, messages)) => (header.session_id, messages),
            Err(e) => {
                self.notice(format!("cannot resume {}: {e}", path.display()));
                return self;
            }
        };

        let mut app = self.reload_session(cwd, session_id, seeded).await;
        app.notice(".cupel configuration reloaded - resumed session");
        app
    }

    /// Full session rebuild shared by `/new` and hot reload into a saved session.
    async fn reload_session(
        mut self,
        cwd: &std::path::Path,
        session_id: String,
        seeded: Vec<AgentMessage>,
    ) -> Self {
        self.cancel_startup();
        // Close the old session cleanly, settles pending hooks and fires session end,
        // so external consumers see a real boundary.
        self.recorder.end_session().await;
        let carry = self.carry();
        let registry = self.agent.registry();
        Self::open(
            cwd,
            self.meta.home.clone(),
            registry,
            carry,
            session_id,
            seeded,
        )
        .await
    }

    /// What the new session carries over from the original session ([`Carry`]).
    #[must_use]
    pub fn carry(&self) -> Carry {
        let state = self.agent.state();
        Carry {
            model: state.model,
            thinking: state.thinking_level,
            session_keys: self.session_keys.clone(),
            mouse_captured: self.mouse_captured,
            freihaendig: self.freihaendig(),
        }
    }

    /// Build a session in `cwd` from freshly loaded configuration (the `.cupel`
    /// layers, context files and tools of that directory) plus what `carry` takes over.
    pub async fn open(
        cwd: &std::path::Path,
        home: Option<std::path::PathBuf>,
        registry: std::sync::Arc<cupel_core::provider::Registry>,
        carry: Carry,
        session_id: String,
        seeded: Vec<AgentMessage>,
    ) -> Self {
        let (mut ingredients, discovery) =
            cupel_coding_agent::bootstrap::prepare(cwd, home.as_deref(), &registry, Frontend::Tui)
                .await;
        let startup = Startup::spawn(
            home.clone(),
            cwd.to_path_buf(),
            discovery.mcp,
            SessionOverrides::default(),
            Some(discovery.ollama),
            std::sync::Arc::clone(&registry),
        );
        let recorder = cupel_coding_agent::session::SessionRecorder::new(
            home.clone(),
            cwd,
            &session_id,
            &carry.model.id,
        );
        ingredients.bind_session(&recorder, cwd);
        if carry.freihaendig
            && let Err(reason) = ingredients.use_freihaendig(&recorder, cwd).await
        {
            ingredients.block_freihaendig(cwd, reason);
        }

        let mut options = cupel_agent::AgentOptions::new(carry.model.clone(), registry);
        options.system_prompt = ingredients.system_prompt();
        options.tools = ingredients.tools;
        options.hooks = std::sync::Arc::new(ingredients.hooks);
        // Session entered keys still win, but the settings tier must come from the
        // fresh ingredients. A stale copy would lost hand edits.
        let provider = carry.model.provider.as_str();
        options.api_key = carry.session_keys.get(provider).cloned().or_else(|| {
            cupel_coding_agent::providers::resolve_api_key(provider, &ingredients.settings)
        });
        options.thinking_level = carry.thinking;
        options.tool_execution = cupel_agent::ToolExecutionMode::Parallel;
        options.session_id = Some(session_id.clone());
        options.messages = seeded;

        let meta = cupel_coding_agent::modes::SessionMeta {
            model_name: carry.model.name.clone(),
            provider: provider.to_string(),
            cwd: cwd.display().to_string(),
            templates: ingredients.templates,
            models: ingredients.models,
            settings: ingredients.settings,
            home,
            // A startup condition was already shown once and does not repeat in
            // sessions opend later.
            startup_warning: None,
            warnings: ingredients.warnings,
            context_files: ingredients.context_files,
            skills: ingredients.skills,
            plugins: ingredients.plugins,
            base_system_prompt: ingredients.base_system_prompt,
        };

        let mut app = Self::new(cupel_agent::Agent::new(options), meta, recorder);
        app.set_startup(startup);
        app.questions = ingredients.questions;
        app.session_keys = carry.session_keys;
        app.mouse_captured = carry.mouse_captured;
        app
    }

    /// Flip the mouse capture state and tell the user what changed. Called
    /// by the event loop after it issued the matching crossterm command,
    /// split from the key handler so the state logic is testable without a
    /// terminal. Returns the new state.
    pub fn apply_mouse_toggle(&mut self) -> bool {
        self.mouse_toggle_requested = false;
        self.mouse_captured = !self.mouse_captured;
        self.text_selection = None;
        self.cancel_mouse_drag();
        self.notice(if self.mouse_captured {
            "mouse capture on - wheel scrolls; drag selects text; ctrl+o copies"
        } else {
            "selection mode - select and copy with the mouse; ctrl+y to re-enable wheel scrolling"
        });
        self.mouse_captured
    }

    pub(crate) fn cancel_scrollbar_drag(&mut self) {
        self.scrollbar_dragging = false;
    }

    pub(crate) fn cancel_mouse_drag(&mut self) {
        self.cancel_scrollbar_drag();
        self.input_scrollbar_dragging = false;
        if let Some(popup) = &mut self.usage_popup {
            popup.cancel_scrollbar_drag();
        }
        if let Some(selection) = &mut self.text_selection {
            selection.dragging = false;
        }
    }

    fn selection_point(&self, column: u16, row: u16) -> Point {
        let inner = self.last_transcript_inner;
        Point {
            row: (self.last_top_line
                + usize::from(
                    row.saturating_sub(inner.y)
                        .min(inner.height.saturating_sub(1)),
                ))
            .min(self.last_total_lines.saturating_sub(1)),
            column: usize::from(
                column
                    .saturating_sub(inner.x)
                    .min(inner.width.saturating_sub(1)),
            ),
        }
    }

    fn extend_text_selection(&mut self, column: u16, row: u16) {
        let point = self.selection_point(column, row);
        if let Some(selection) = &mut self.text_selection
            && selection.dragging
        {
            selection.end = point;
            selection.pointer_row = usize::from(
                row.saturating_sub(self.last_transcript_inner.y)
                    .min(self.last_transcript_inner.height.saturating_sub(1)),
            );
            if selection.is_range() {
                self.selected_cell = None;
            }
        }
    }

    /// The render pass owns hit-test geometry; layout changes invalidate a drag.
    pub(crate) fn set_scrollbar_area(&mut self, area: Rect) {
        if self.last_scrollbar_area != area {
            self.cancel_scrollbar_drag();
        }
        self.last_scrollbar_area = area;
    }

    fn scroll_to_scrollbar_row(&mut self, row: u16) {
        let area = self.last_scrollbar_area;
        if area.is_empty() {
            return;
        }
        let span = usize::from(area.height.saturating_sub(1).max(1));
        let position = usize::from(row.saturating_sub(area.y)).min(span);
        let max = self
            .last_total_lines
            .saturating_sub(usize::from(self.last_transcript_height));
        self.transcript_anchor = None;
        self.scroll_from_bottom = max - max.saturating_mul(position) / span;
    }

    fn scroll_input_to_row(&mut self, row: u16) {
        let area = self.last_input_scrollbar_area;
        if area.is_empty() {
            return;
        }
        let span = usize::from(area.height.saturating_sub(1).max(1));
        let position = usize::from(row.saturating_sub(area.y)).min(span);
        let scroll = self.last_input_max_scroll.saturating_mul(position) / span;
        self.input_scroll_override = Some(InputScroll {
            offset: scroll,
            cursor: self.input.cursor(),
        });
    }

    /// A left click selects the block under the pointer (the Ctrl+O copy
    /// target), clicking it again or clicking chrome deselects. A
    /// click on a tool cell or reasoning header toggles its disclosure. Terminal
    /// coordinates resolve through the geometry the render pass saved,
    /// window top line + row offset = visual line, and the line→cell map
    /// says which block that is.
    fn click(&mut self, column: u16, row: u16) {
        let input = self.last_input_inner;
        if input.contains(Position { x: column, y: row }) {
            self.input.move_to_position(
                self.last_input_scroll + usize::from(row - input.y),
                usize::from(column - input.x),
                usize::from(input.width),
            );
            self.input_scroll_override = None;
            self.refresh_autocomplete_if_open();
            return;
        }
        let inner = self.last_transcript_inner;
        if !inner.contains(Position { x: column, y: row }) {
            return;
        }
        let line = self.last_top_line + (row - inner.y) as usize;
        let hit = self.last_line_cells.get(line).copied().flatten();
        if let Some(index) = hit
            && matches!(self.transcript.cells().get(index), Some(Cell::Tool { .. }))
        {
            if let Some(focus) = &mut self.activity_focus {
                focus.cell = index;
                focus.offset = 0;
            }
            self.transcript.toggle_tool(index);
            return;
        }
        if let Some(index) = hit
            && matches!(
                self.transcript.cells().get(index),
                Some(Cell::Thinking { .. })
            )
            && (line == 0 || self.last_line_cells[line - 1] != hit)
        {
            self.anchor_transcript(line);
            self.transcript.toggle_reasoning(index);
            return;
        }
        self.selected_cell = if hit == self.selected_cell { None } else { hit };
    }

    fn anchor_transcript(&mut self, line: usize) {
        let Some((line, cell)) = self
            .last_line_cells
            .iter()
            .enumerate()
            .skip(line)
            .find_map(|(line, cell)| cell.map(|cell| (line, cell)))
        else {
            return;
        };
        let first = self
            .transcript_cache
            .cell_range(cell)
            .map(|(start, _)| start)
            .unwrap_or_else(|| {
                self.last_line_cells
                    .iter()
                    .position(|entry| *entry == Some(cell))
                    .unwrap_or(line)
            });
        self.transcript_anchor = Some(TranscriptAnchor {
            cell,
            offset: line - first,
            row: line.saturating_sub(self.last_top_line),
        });
    }

    /// Ctrl+O copies a dragged range as displayed text, otherwise a block's raw
    /// text. The selected block wins, without a selection the most recent Answer is the
    /// target. Only queued here the event loop owns the terminal and
    /// emits the actual OSC 52 sequence (same split as the mouse toggle).
    fn copy_selected(&mut self) {
        if let Some(selection) = &self.text_selection
            && selection.is_range()
        {
            let text = selection.text(&self.last_transcript_lines);
            self.queue_copy(text);
            return;
        }
        let index = self.selected_cell.or_else(|| {
            self.transcript
                .cells()
                .iter()
                .rposition(|cell| matches!(cell, Cell::Answer { .. }))
        });
        let Some(index) = index else {
            self.notice("nothing to copy - click a block, or finish a turn for an answer");
            return;
        };
        // Tool cells are never selectable (a click toggles them instead),
        // so copy_text only misses on stale state fail soft.
        let Some(text) = self.transcript.copy_text(index).map(str::to_string) else {
            return;
        };
        self.queue_copy(text);
    }

    fn queue_copy(&mut self, text: String) {
        let chars = text.chars().count();
        self.pending_copy = Some(text);
        // "sent", not "copied", OSC 52 is fire and forget the terminal
        // decides whether it honors the sequence.
        self.notice(format!("sent {chars} chars to the clipboard (OSC 52)"));
    }

    fn scroll_by(&mut self, delta: i64) {
        let max = self
            .last_total_lines
            .saturating_sub(self.last_transcript_height as usize);
        let next = i64::try_from(self.scroll_from_bottom).unwrap_or(0) + delta;
        self.scroll_from_bottom = usize::try_from(next.max(0)).unwrap_or(0).min(max);
        if let Some(selection) = &mut self.text_selection
            && selection.dragging
        {
            let top = max - self.scroll_from_bottom;
            selection.end.row =
                (top + selection.pointer_row).min(self.last_total_lines.saturating_sub(1));
            if selection.is_range() {
                self.selected_cell = None;
            }
        }
    }

    /// Enter or Ctrl+Enter, dispatch commands locally, expand templates, or
    /// send the text as a prompt (queued or steered when a run is active).
    fn submit(&mut self, delivery: Delivery) {
        if self.pending_plugin.is_some() {
            return;
        }
        // Enter is consumed by the popup while open, so this is normally a
        // no op, so no code path can submit with a live session.
        self.autocomplete.close();
        let text = self.input.submit();
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        if trimmed == "exit" || trimmed == "quit" {
            self.should_quit = true;
            return;
        }

        // /command dispatch, built ins are UI local and never
        // reach the model, prompt templates expand into the prompt,
        // anything else falls through as literal text (a typo becomes a
        // question, not an error).
        if let Some(rest) = trimmed.strip_prefix('/') {
            if self.handle_builtin(rest) {
                self.scroll_from_bottom = 0;
                return;
            }
            let expanded = commands::expand_prompt_template(&trimmed, &self.meta.templates);
            if let Some(expanded) = expanded {
                self.send(&expanded, delivery);
                return;
            }
        }
        self.send(&trimmed, delivery);
    }

    /// Enter on an open question. Typed text is the answer, with nothing typed, the
    /// highlighted option is.
    fn answer_question(&mut self) {
        let Some(open) = self.question.take() else {
            return;
        };
        self.autocomplete.close();
        let typed = self.input.submit();
        let answer = match typed.trim() {
            "" => Answer::Picked(open.selected),
            text => Answer::Typed(text.to_string()),
        };
        open.pending.answer(answer);
    }

    /// Esc or Ctrl C while running. The queued and steered prompts go back
    /// into the input box first. An aborted run never reaches the point
    /// where it would take them, so they would sit in the agent's queues
    /// until the next run ends.
    pub(crate) fn abort_run(&mut self) {
        self.last_answer = Status::Cancelled;
        self.question = None;
        self.agent.abort();
        self.restore_queued();
    }

    /// Hand every waiting prompt back to the input box, steered ones first (they were
    /// due sooner), then queued ones, oldest first and ahead of whatever is typed.
    /// Returns how many came back.
    fn restore_queued(&mut self) -> usize {
        self.deferred_prompt_hooks.clear();
        let queued: Vec<String> = self
            .pending_prompt
            .take()
            .into_iter()
            .chain(
                self.agent
                    .withdraw_inputs()
                    .into_iter()
                    .filter_map(prompt_text),
            )
            .collect();
        self.restore_prompts(queued)
    }

    fn restore_prompts(&mut self, queued: Vec<String>) -> usize {
        let restored = queued.len();
        if restored > 0 {
            let typed = self.input.text().to_string();
            let typed_chars = typed.chars().count();
            let text = queued
                .into_iter()
                .chain([typed])
                .filter(|text| !text.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            // Replacing the whole buffer (char range 0..len) sets the
            // text and puts the cursor at its end.
            self.input.replace_range(0, typed_chars, &text);
        }
        restored
    }

    /// Route a prompt to the agent, new run when idle, queued or steered
    /// when busy.
    pub fn send(&mut self, text: &str, delivery: Delivery) {
        // A prompt is headed for the agent the "first interaction" moment
        // that scaffolds the project .cupel/ directory. Deliberately not at
        // startup (launching + quitting cupel must leave no trace), and not
        // for local built ins like /help. Idempotent and never fails, so
        // calling it on every send is fine.
        cupel_coding_agent::resources::ensure_project_dot_cupel(std::path::Path::new(
            &self.meta.cwd,
        ));
        if self.is_running() || self.pending_prompt.is_some() {
            self.agent.enqueue(AgentMessage::user_text(text), delivery);
            if self.pending_prompt.is_some() {
                self.deferred_prompt_hooks.push(text.to_string());
            } else {
                self.recorder.on_queued_prompt(text);
            }
        } else {
            self.pending_prompt = Some(text.to_string());
        }
        // New activity, snap back to following the output.
        self.scroll_from_bottom = 0;
    }

    /// Run the first submission's hooks before queuing any later submission hooks.
    pub(crate) async fn start_ready_prompt(&mut self) {
        if !self.startup.connecting_mcp()
            && let Some(prompt) = self.pending_prompt.take()
        {
            self.recorder.before_prompt(&prompt).await;
            for prompt in self.deferred_prompt_hooks.drain(..) {
                self.recorder.on_queued_prompt(&prompt);
            }
            self.start_run(&prompt);
        }
    }

    pub(crate) fn waiting_for_mcp(&self) -> bool {
        self.startup.connecting_mcp() && self.pending_prompt.is_some()
    }

    pub(crate) fn set_startup(&mut self, startup: Startup) {
        self.startup = startup;
    }

    pub(crate) fn cancel_startup(&mut self) {
        self.startup = Startup::default();
    }

    /// Start the agent run for a prompt (the async half of `send`).
    pub fn start_run(&mut self, text: &str) {
        self.refresh_mcp_skill_prompt();
        // The task leads the turn. `start_run`is the single funnel every
        // prompt goes through (typed prompts and expanded templates).
        self.transcript.push(Cell::User {
            text: text.to_string(),
        });
        match self.agent.prompt_text(text) {
            Ok(events) => self.begin_run(events, true),
            Err(err) => {
                self.last_answer = Status::Failed;
                self.transcript.push(Cell::Error {
                    text: err.to_string(),
                });
            }
        }
    }

    /// A run started, keep its events, start its clock, and wait for the model.
    fn begin_run(&mut self, events: AgentEventStream, opening_prompt_shown: bool) {
        self.opening_prompt_shown = opening_prompt_shown;
        self.interrupted = false;
        self.run_events = Some(events);
        self.run_started = Some(Instant::now());
        self.activity = Activity::Waiting;
        self.last_answer = Status::New;
    }

    /// Total agent run time, including the active run but excluding time between runs.
    #[must_use]
    pub fn working_time(&self) -> Duration {
        self.session_work_time
            + self
                .run_started
                .map(|started| started.elapsed())
                .unwrap_or_default()
    }

    /// The title's words, the headline of the reasoning while the model
    /// thinks (when it writes headlines), otherwise the activity.
    #[must_use]
    pub fn activity_label(&self) -> String {
        if self.question.is_some() {
            return "waiting for your answer".to_string();
        }
        self.activity.to_string()
    }

    fn account_checkpoint(&mut self, message: &AgentMessage) {
        if self.usage_by_model.record_checkpoint(message) {
            self.totals = self.usage_by_model.totals();
        }
    }

    fn account_assistant(&mut self, assistant: &cupel_core::types::AssistantMessage) {
        // Reported tokens are spent event if the response subsequently failed.
        self.usage_by_model.record(assistant);
        self.totals = self.usage_by_model.totals();
        self.pending_transport_error = false;
        if self.last_answer == Status::Cancelled {
            return;
        }
        if core::mem::take(&mut self.interrupted) {
            self.notice("interrupted to steer");
            return;
        }
        if matches!(
            assistant.stop_reason,
            StopReason::Error | StopReason::Aborted
        ) {
            self.last_answer = Status::Failed;
            let error = assistant
                .error_message
                .as_deref()
                .unwrap_or("unknown error");
            let is_transport = match assistant.error_kind {
                Some(ErrorKind::Transport) => true,
                Some(ErrorKind::NonReplayable) => {
                    error.starts_with("Persistent response interrupted: ")
                        || error.starts_with(concat!(
                            "Google generation interrupted after streaming output; ",
                            "automatic replay is unsafe: HTTP transport error: "
                        ))
                }
                None => error.starts_with("HTTP transport error: "),
                _ => false,
            };
            if assistant.stop_reason == StopReason::Error && is_transport {
                self.pending_transport_error = true;
                return;
            }
            self.transcript.push(Cell::Error {
                text: error.to_owned(),
            });
            return;
        }
        self.last_answer = Status::Done;
        if assistant.stop_reason == StopReason::Length {
            self.transcript.push(Cell::Error {
                text: "response was truncated before completion (output token limit)".to_string(),
            });
        }
        let usage = &assistant.usage;
        self.context_tokens = usage.context_size();
        // Reasoning tokens are part of `out`. Only some providers report them
        // separately, so the note appears only when there is a count.
        let reasoning = match usage.reasoning {
            Some(tokens) if tokens > 0 => {
                format!(" ({} reasoning)", crate::token_count::format(tokens))
            }
            _ => String::new(),
        };
        self.transcript.push(Cell::Usage {
            text: format!(
                "[{} in / {} out{reasoning} / {} cached, ${:.4}]",
                crate::token_count::format(usage.input),
                crate::token_count::format(usage.output),
                crate::token_count::format(usage.cache_read),
                usage.cost.total
            ),
        });
    }

    fn show_terminal_transport_error(&mut self) {
        if std::mem::take(&mut self.pending_transport_error)
            && self.last_answer != Status::Cancelled
        {
            self.transcript.push(Cell::Error {
                text: "Connection to the provider failed. Please try again.".into(),
            });
        }
    }

    pub fn notice(&mut self, text: impl Into<String>) {
        self.transcript.push(Cell::Notice { text: text.into() });
    }

    /// The API key for `provider`, a key entered this session wins, then
    /// the exported env var. Bedrock returns `None`. Its AWS credential
    /// chain resolves inside the provider itself.
    fn resolve_key(&self, provider: &str) -> Option<String> {
        self.session_keys.get(provider).cloned().or_else(|| {
            cupel_coding_agent::providers::resolve_api_key(provider, &self.meta.settings)
        })
    }

    /// Point the agent at `model` and re resolve the API key for its
    /// provider. Model and key must travel together, switching providers
    /// while keeping the old key would sign requests with the wrong
    /// credential.
    fn switch_model(&mut self, model: cupel_core::types::Model) {
        let provider = model.provider.as_str().to_string();
        self.meta.model_name = model.name.clone();
        self.meta.provider = provider.clone();
        self.agent.set_api_key(self.resolve_key(&provider));
        self.agent.set_model(model);
    }

    /// `/provider` list providers, or switch to one (optionally handing
    /// over an API key, which is kept for the session and saved to
    /// ~/.cupel/settings.json).
    fn handle_provider_command(&mut self, args: &str) {
        let mut parts = args.split_whitespace();
        let name = parts.next().unwrap_or("");
        let entered_key = parts.next();

        if name.is_empty() {
            let mut lines = vec!["providers (/provider <name> [api-key]):".to_string()];
            for (provider, model) in
                cupel_coding_agent::providers::catalog_providers(&self.meta.models)
            {
                // The order of these arms mirrors resolve_key's precedence
                // (session > env > settings) keep the two in sync, or the
                // listing lies about which key a request would use.
                let status = if provider == "amazon-bedrock" {
                    if cupel_coding_agent::providers::has_aws_credentials() {
                        "AWS credentials found".to_string()
                    } else {
                        "no AWS credentials".to_string()
                    }
                } else if provider == "openai-codex" {
                    // Subscription auth, the credential is a stored login,
                    // never a key mirror auth.json, not the key tiers.
                    if cupel_coding_agent::auth::has_credential(
                        self.meta.home.as_deref(),
                        &provider,
                    ) {
                        // A stored login, not proof that its refresh still works.
                        "ChatGPT login stored (/logout openai-codex)".to_string()
                    } else {
                        "not logged in - /login openai-codex".to_string()
                    }
                } else if cupel_coding_agent::providers::provider_is_keyless(
                    &self.meta.models,
                    &provider,
                ) {
                    // Local endpoints (ollama, llama server), requests go
                    // out anonymously, nothing to configure.
                    "local endpoint - no key required".to_string()
                } else if self.session_keys.contains_key(&provider) {
                    if self.meta.settings.api_key(&provider).is_some() {
                        "key entered this session & saved to settings.json".to_string()
                    } else {
                        "key entered this session".to_string()
                    }
                } else if let Some((var, _)) =
                    cupel_coding_agent::providers::exported_key(&provider)
                {
                    if self.meta.settings.api_key(&provider).is_some() {
                        format!("{var} exported (overrides settings.json)")
                    } else {
                        format!("{var} exported")
                    }
                } else if self.meta.settings.api_key(&provider).is_some() {
                    "key in settings.json".to_string()
                } else if let Some(var) = cupel_coding_agent::providers::env_var_name(&provider) {
                    format!("no key ({var} unset)")
                } else {
                    // Custom providers have no env var at all pointing at
                    // one would be misleading, /provider is ther channel.
                    format!("no key (set with /provider {provider} <api-key>")
                };
                lines.push(format!("  {provider}  - default {}, {status}", model.id));
            }
            self.notice(lines.join("\n"));
            return;
        }

        let Some((provider, model)) =
            cupel_coding_agent::providers::catalog_providers(&self.meta.models)
                .into_iter()
                .find(|(p, _)| p == name)
        else {
            self.notice(format!("unknown provider: {name} (/provider lists them)"));
            return;
        };

        let mut saved_note = String::new();
        if let Some(key) = entered_key {
            // Neither Bedrock (AWS chain) nor keyless local endpoints have
            // anywhere to put a key.
            if !cupel_coding_agent::providers::takes_api_key(&self.meta.models, &provider) {
                self.notice(format!("{provider} does not take an API key - key ignored"));
            } else {
                // Session memory first, the key must work for this session
                // even if the disk save below fails. Deliberately never
                // echoed back into the transcript.
                self.session_keys.insert(provider.clone(), key.to_string());
                // Persist. save_provider_key re reads the file itself and
                // refuses to clobber a malformed one, the in memory mirror
                // is updated only on sucess
                let saved = cupel_coding_agent::settings::save_provider_key(
                    self.meta.home.as_deref(),
                    &provider,
                    key,
                );
                match saved {
                    Ok(path) => {
                        // Mirror the write so the /provider listing (which
                        // reads meta.settings, never the disk) stays true.
                        self.meta
                            .settings
                            .providers
                            .insert(provider.clone(), key.to_string());
                        saved_note = format!("; key saved to {}", path.display());
                    }
                    // SaveError carries paths and parse reasons, never the
                    // key safe to interpolate.
                    Err(e) => self.notice(format!(
                        "warning: key not saved ({e}) - it stays active for this session only"
                    )),
                }
            }
        }

        // Describe where the credential comes from without echoing it.
        let key_source = if provider == "amazon-bedrock" {
            "AWS credential chain".to_string()
        } else if provider == "openai-codex" {
            if cupel_coding_agent::auth::has_credential(self.meta.home.as_deref(), &provider) {
                "using the stored ChatGPT login (tokens auto-refresh)".to_string()
            } else {
                "NOT logged in - requests will fail; run /login openai-codex".to_string()
            }
        } else if cupel_coding_agent::providers::provider_is_keyless(&self.meta.models, &provider) {
            "local endpoint - no key required".to_string()
        } else if self.session_keys.contains_key(&provider) {
            "using the key entered this session".to_string()
        } else if let Some((var, _)) = cupel_coding_agent::providers::exported_key(&provider) {
            format!("using exported {var}")
        } else if self.meta.settings.api_key(&provider).is_some() {
            "using the key from settings.json".to_string()
        } else {
            format!("NO KEY - requests will fail; set one with /provider {provider} <api-key>")
        };
        let model_id = model.id.clone();
        self.switch_model(model);
        self.notice(format!(
            "provider switched to {provider} (model {model_id}; {key_source} {saved_note})"
        ));
        self.note_thinking_level();
    }

    /// List presets or switch the model and thinking level for the next request.
    fn handle_preset_command(&mut self, name: &str) {
        if name.is_empty() {
            if self.meta.settings.presets.is_empty() {
                self.notice(
                    "no presets defined - add a \"model\" section to ~/.cupel/settings.json",
                );
                return;
            }
            let mut lines = vec!["presets (/preset <name>):".to_string()];
            for (name, preset) in &self.meta.settings.presets {
                lines.push(format!("  {name}  - {}", preset_summary(preset)));
            }
            self.notice(lines.join("\n"));
            return;
        }
        let Some(preset) = self.meta.settings.presets.get(name) else {
            self.notice(format!("unknown preset: {name} (/preset lists them)"));
            return;
        };
        let Some(model) = preset.find_model(&self.meta.models).cloned() else {
            self.notice(format!(
                "preset {name}: unknown model {:?}/{} (/model lists them)",
                preset.provider, preset.model
            ));
            return;
        };
        let thinking_level = preset.thinking_level.level();
        let summary = preset_summary(preset);
        self.switch_model(model);
        self.agent.set_thinking_level(thinking_level);
        self.notice(format!(
            "preset {name} activated: {summary} (takes effect next request)"
        ));
        self.note_thinking_level();
    }

    #[must_use]
    pub fn session_totals(&self) -> UsageTotals {
        self.totals
    }

    #[must_use]
    pub fn mode_change_busy(&self) -> bool {
        self.is_running()
            || self.plugin_account.is_some()
            || self.pending_plugin.is_some()
            || self.pending_prompt.is_some()
            || !self.agent.pending_inputs().is_empty()
    }

    /// Drop the rendered conversation and its hit-test state, not the session history.
    fn clear_output(&mut self) {
        self.follow_latest();
        self.transcript.clear();
        self.transcript_cache.clear();
        self.thinking_cells.clear();
        self.selected_cell = None;
        self.text_selection = None;
        self.last_transcript_lines.clear();
        self.last_line_cells.clear();
        self.last_total_lines = 0;
        self.last_top_line = 0;
        self.last_transcript_height = 0;
        self.last_transcript_inner = Rect::ZERO;
        self.last_scrollbar_area = Rect::ZERO;
        self.scrollbar_dragging = false;
    }

    /// Handle a built in `/command`. Returns false when the name isn't a
    /// built in (the caller then tries prompt templates).
    fn handle_builtin(&mut self, rest: &str) -> bool {
        let (name, args) = rest
            .split_once(char::is_whitespace)
            .map_or((rest, ""), |(n, a)| (n, a.trim()));

        match name {
            "help" => {
                let mut lines = vec!["commands:".to_string()];
                lines.extend(
                    commands::BUILTIN_COMMANDS
                        .iter()
                        .filter_map(commands::BuiltinCommand::help_line),
                );
                if !self.meta.templates.is_empty() {
                    lines.push("prompt templates:".to_string());
                    for t in &self.meta.templates {
                        lines.push(format!("  /{}  - {}", t.name, t.description));
                    }
                }
                lines.extend([
                    "prompt keys:".to_string(),
                    "  Enter        - send (queue while the agent is running)".to_string(),
                    "  Shift+Enter  - insert a newline".to_string(),
                    "  Ctrl+Enter   - steer now: interrupt the reply, not running tools".to_string(),
                    "  Ctrl+J       - steer now without modified Enter".to_string(),
                    format!("  {}       - steer next: finish this reply and its tools first", self.steer_next_key().0),
                    "               The current reply can still run commands before the next request.".to_string(),
                    "  Alt+Up      - edit pending messages, steering first, then queued messages".to_string(),
                    "  Esc         - abort and restore pending messages before your draft".to_string(),
                    "  Ctrl+G       - edit the draft in $VISUAL or $EDITOR without sending"
                        .to_string(),
                    "  Ctrl+F       - search the transcript; Enter next, Up previous, Esc close"
                        .to_string(),
                    "  Ctrl+End     - jump to the latest output (or click ↓ more)".to_string(),
                    "  Esc twice    - clear the unsent prompt when idle (within 500 ms)"
                        .to_string(),
                    "  Ctrl/Alt+Left/Right - jump by word".to_string(),
                    "  Up/Down      - move by line; browse history from an empty editor"
                        .to_string(),
                    "  Click input  - place the cursor (outside selection mode)".to_string(),
                    "  Modified Enter keys require a terminal with keyboard enhancement support."
                        .to_string(),
                ]);
                // Start at the command list, not the keyboard tips at the end.
                self.transcript_anchor = Some(TranscriptAnchor {
                    cell: self.transcript.cells().len(),
                    offset: 0,
                    row: 0,
                });
                self.notice(lines.join("\n"));
            }
            "undo" | "changes" => {
                if !args.is_empty() {
                    self.notice(format!("usage: /{name} (no arguments)"));
                } else if self.mode_change_busy() {
                    self.notice("cannot inspect or undo edits while the agent is working (esc to abort first)");
                } else {
                    self.pending_undo = Some(if name == "undo" {
                        cupel_coding_agent::undo::UndoCommand::Undo
                    } else {
                        cupel_coding_agent::undo::UndoCommand::Changes
                    });
                }
            }
            "mcp" | "plugin" => {
                if self.startup.connecting_mcp() {
                    self.notice("Connecting MCP servers; retry /mcp when discovery finishes.");
                } else if self.pending_plugin.is_none() {
                    self.cancel_mouse_drag();
                    self.last_esc = None;
                    self.plugin_popup = Some(if name == "mcp" {
                        Popup::command(args, &self.meta.plugins)
                    } else {
                        Popup::search(args)
                    });
                }
            }
            "mcp-export" => {
                let args = commands::parse_command_args(args);
                if let [id, path] = args.as_slice() {
                    let path = std::path::Path::new(&self.meta.cwd).join(path);
                    self.pending_mcp_export = Some((id.clone(), path));
                } else {
                    self.notice("usage: /mcp-export <id> <path>");
                }
            }
            "sessions" => {
                let mut lines = vec![
                    "saved sessions (/hot-reload resumes the latest; use /hot-reload <prompt search> or cupel --resume \"prompt search\" to choose):".to_string()
                ];
                match self.recorder.sessions_dir() {
                    None => lines.push(
                        "session persistence is disabled (no cupel home) - nothing to list"
                            .to_string(),
                    ),
                    Some(dir) => {
                        let sessions = cupel_coding_agent::session::search_sessions_in(dir, args);
                        lines.push(format!("sessions for this project ({}):", sessions.len()));
                        for s in &sessions {
                            let marker = if s.id == self.recorder.session_id() {
                                "*"
                            } else {
                                " "
                            };
                            lines.push(format!(
                                "{marker} {}  {} msgs  {}  {}",
                                cupel_coding_agent::session::date_ymd(s.started_at),
                                s.message_count,
                                s.model,
                                s.label,
                            ));
                        }
                    }
                }
                self.notice(lines.join("\n"));
            }
            "usage" => {
                // Derive the identiy even if a recorder write failure cleared its path.
                let exclude = cupel_coding_agent::session::sessions_dir(
                    self.meta.home.as_deref(),
                    std::path::Path::new(&self.meta.cwd),
                )
                .map(|dir| dir.join(format!("{}.jsonl", self.recorder.session_id())));
                self.usage_popup = Some(UsagePopup::new(
                    self.usage_by_model.clone(),
                    self.meta.home.clone(),
                    exclude,
                ));
            }
            "clear" => {
                if !args.is_empty() {
                    self.notice("usage: /clear (no arguments)");
                } else if self.is_running() {
                    self.notice(
                        "cannot clear output while the agent is working; try again when it finishes",
                    );
                } else {
                    self.clear_output();
                }
            }
            "new" => {
                if self.is_running() {
                    self.notice(
                        "cannot start a new session while the agent is working (esc to abort first)",
                    );
                } else {
                    // Ending hooks and rebuilding the recorder require async
                    // work, the event loop handles this like /hot reload.
                    self.pending_reload = Some(ReloadTarget::New);
                }
            }
            "model" => {
                if args.is_empty() {
                    let mut lines = vec!["available models (/model <id>):".to_string()];
                    for m in &self.meta.models {
                        lines.push(format!("  {}  ({})", m.id, m.provider.as_str()));
                    }
                    self.notice(lines.join("\n"));
                } else if let Some(model) = self.meta.models.iter().find(|m| m.id == args).cloned()
                {
                    self.switch_model(model);
                    self.notice(format!(
                        "model switched to {args} (takes effect next request)"
                    ));
                    self.note_thinking_level();
                } else {
                    self.notice(format!("unknown model: {args} (/model lists them)"));
                }
            }
            "provider" => self.handle_provider_command(args),
            "preset" => self.handle_preset_command(args),
            "login" => self.handle_login_command(args),
            "logout" => self.handle_logout_command(args),
            "hot-reload" => {
                if self.is_running() {
                    self.notice(
                        "cannot hot-reload while the agent is working (esc to abort first)",
                    );
                } else {
                    // The event loop picks this up and rebuilds the session
                    // (async work), see hot_reload.
                    self.pending_reload = Some(if args.is_empty() {
                        ReloadTarget::Latest
                    } else {
                        ReloadTarget::Resume(args.to_string())
                    });
                }
            }
            "thinking" if self.agent.model_uses_persistent_reasoning() => {
                let base = if self.meta.provider == cupel_core::types::Provider::OPENAI_CODEX {
                    "codex/gpt-6.3-astra"
                } else {
                    "gpt-6.3-astra"
                };
                self.notice(format!(
                    "Persistent mode does not use a thinking level. Switch to /model {base} to set one."
                ));
            }
            "thinking" => {
                let level = match args {
                    "off" => Some(None),
                    "minimal" => Some(Some(cupel_core::types::ThinkingLevel::Minimal)),
                    "low" => Some(Some(cupel_core::types::ThinkingLevel::Low)),
                    "medium" => Some(Some(cupel_core::types::ThinkingLevel::Medium)),
                    "high" => Some(Some(cupel_core::types::ThinkingLevel::High)),
                    "xhigh" => Some(Some(cupel_core::types::ThinkingLevel::XHigh)),
                    "max" => Some(Some(cupel_core::types::ThinkingLevel::Max)),
                    _ => None,
                };
                match level {
                    Some(level) => {
                        self.agent.set_thinking_level(level);
                        self.notice(format!("thinking level set to {args}"));
                        self.note_thinking_level();
                    }
                    None => self.notice(
                        "usage: /thinking off|minimal|low|medium|high|xhigh|max".to_string(),
                    ),
                }
            }
            "themes" if args.is_empty() => self.pending_theme = Some(ThemeRequest::List),
            "themes" => match crate::theme::find(&self.themes, args) {
                Some(theme) => self.pending_theme = Some(ThemeRequest::Apply(theme)),
                None => self.notice(format!("unknown theme: {args} (/themes lists them)")),
            },
            "quit" | "exit" => self.should_quit = true,
            "update" => self.update_requested = true,
            _ => return false,
        }
        true
    }

    pub async fn run_undo_command(&mut self, command: cupel_coding_agent::undo::UndoCommand) {
        if self.mode_change_busy() {
            self.notice(
                "cannot inspect or undo edits while the agent is working (esc to abort first)",
            );
            return;
        }
        let result =
            cupel_coding_agent::undo::execute_command(command, &mut self.agent, &mut self.recorder)
                .await;
        self.notice(result.unwrap_or_else(|error| error));
    }

    pub(crate) async fn export_mcp_artifact(&mut self, id: &str, path: &std::path::Path) {
        match self.recorder.export_mcp_artifact(id, path).await {
            Ok(()) => self.notice(format!(
                "saved MCP artifact to {}",
                crate::terminal_text::sanitize(&path.to_string_lossy())
            )),
            Err(error) => self.notice(error.to_string()),
        }
    }

    /// `/login` start a subscription login, or feed a pasted redirect
    /// into the one that is waiting.
    fn handle_login_command(&mut self, args: &str) {
        let mut parts = args.split_whitespace();
        let provider = parts.next().unwrap_or("");
        let argument = parts.next();

        if provider.is_empty() {
            self.notice(
                "subscription logins:\n  \
                 /login openai-codex          - ChatGPT Plus/Pro via browser\n  \
                 /login openai-codex device   - device-code login (headless)\n\
                 while a browser login waits, /login openai-codex <redirect-url> \
                 completes it manually",
            );
            return;
        }
        if provider != "openai-codex" {
            self.notice(format!(
                "unknown login provider: {provider} (/login lists them)"
            ));
            return;
        }

        match argument {
            None => self.start_login(login::spawn_browser(self.meta.home.clone()), "browser"),
            Some("device") => {
                self.start_login(login::spawn_device(self.meta.home.clone()), "device-code");
            }
            // Anything else is the manual fallback, the redirect URL (or
            // bare code) pasted into the flow that is waiting for it.
            Some(pasted) => match &mut self.login {
                Some(flow) => {
                    if flow.submit_manual_code(pasted) {
                        self.notice("code submitted - completing the login...");
                    } else {
                        self.notice(
                            "this login cannot take a pasted code (device flow, \
                             or one already arrived)",
                        );
                    }
                }
                None => {
                    self.notice("no login waiting - start one with /login openai-codex");
                }
            },
        }
    }

    /// Swap in a fresh login flow, a previous attempt is cancelled by
    /// the drop (login.rs).
    fn start_login(&mut self, flow: login::LoginFlow, kind: &str) {
        if self.login.take().is_some() {
            self.notice("previous login attempt cancelled");
        }
        self.notice(format!(
            "starting the {kind} login for openai-codex... (esc cancels)"
        ));
        self.login = Some(flow);
    }

    /// `/logout` list stored logins, or remove one from auth.json.
    fn handle_logout_command(&mut self, args: &str) {
        let name = args.trim();
        if name.is_empty() {
            let stored = cupel_coding_agent::auth::stored_providers(self.meta.home.as_deref());
            if stored.is_empty() {
                self.notice("no stored logins (/login adds one)");
            } else {
                let mut lines = vec!["stored logins (/logout <name>):".to_string()];
                for provider in stored {
                    lines.push(format!("  {provider}"));
                }
                self.notice(lines.join("\n"));
            }
            return;
        }
        match cupel_coding_agent::auth::delete_credential(self.meta.home.as_deref(), name) {
            Ok(true) => self.notice(format!("{name} logged out - credential removed")),
            Ok(false) => self.notice(format!("no stored login for {name} (/logout lists them)")),
            // SaveError never carries token values safe to show.
            Err(e) => self.notice(format!("logout failed: {e}")),
        }
    }

    /// A login event arrived (never blocks pure state + notices).
    pub fn on_login_event(&mut self, event: Option<login::LoginEvent>) {
        match event {
            Some(login::LoginEvent::Notice(text)) => self.notice(text),
            Some(login::LoginEvent::Progress(state, text)) => {
                if let Some(flow) = &mut self.login {
                    flow.on_progress(state);
                }
                self.notice(text);
            }
            Some(login::LoginEvent::Done(Ok(summary))) => {
                self.login = None;
                self.notice(format!(
                    "{summary}\nswitch with /provider openai-codex (default codex/gpt-6.1-sol)"
                ));
            }
            Some(login::LoginEvent::Done(Err(error))) => {
                self.login = None;
                self.notice(format!("login failed: {error}"));
            }
            // Channel closed without Done, the task was cancelled and its
            // final send raced the drop nothing to report.
            None => self.login = None,
        }
    }

    /// The `ask_user` tool asks. Until the answer, the question takes Up, Down and
    /// Enter (see `on_key`).
    pub fn on_question(&mut self, question: Option<PendingQuestion>) {
        let Some(pending) = question else {
            // Every sender is gone. Stop listening, a closed channel is always ready,
            // and the event loop would spin on it.
            self.questions = None;
            return;
        };
        if self.last_answer == Status::Cancelled {
            return;
        }
        let selected = pending.question().recommended();
        self.activity_focus = None;
        self.question = Some(OpenQuestion {
            pending,
            selected,
            call_review: CallReview::default(),
        });
        // The question builds on what the agent just wrote, show the end.
        if self.search.is_none() {
            self.scroll_from_bottom = 0;
        }
    }

    /// The background sources (the run, a login, the questions), multiplexed
    /// behind one `&mut self` future mod.rs cannot hold two `app.next_...()`
    /// branches in its select! (each would borrow `app` mutably). Inside the
    /// method the borrows split field by field, which is exactly what the
    /// borrow checker is happy to prove.
    pub async fn next_event(&mut self) -> AppEvent {
        let run_events = &mut self.run_events;
        let login = &mut self.login;
        let questions = &mut self.questions;
        let usage_popup = &mut self.usage_popup;
        let plugin_account = &mut self.plugin_account;
        let plugin_popup = &mut self.plugin_popup;
        let plugin_polls = &mut self.plugin_polls;
        let startup = &mut self.startup;
        let session_candidates = &mut self.session_candidates;
        tokio::select! {
            event = startup.next_event() => AppEvent::Startup(event),
            candidates = async {
                match session_candidates {
                    SessionCandidates::Loading(receive) => receive.await.unwrap_or_default(),
                    _ => std::future::pending().await,
                }
            } => AppEvent::SessionCandidates(candidates),
            event = async {
                match run_events {
                    Some(events) => events.next().await,
                    None => std::future::pending().await,
                }
            } => AppEvent::Agent(event),
            event = async {
                match login {
                    Some(flow) => flow.next_event().await,
                    None => std::future::pending().await,
                }
            } => AppEvent::Login(event),
            question = async {
                match questions {
                    Some(questions) => questions.recv().await,
                    None => std::future::pending().await,
                }
            } => AppEvent::Question(question),
            result = async {
                match usage_popup {
                    Some(popup) => popup.next_event().await,
                    None => std::future::pending().await,
                }
            } => AppEvent::Usage(result),
            result = async {
                match plugin_account {
                    Some(task) => (&mut task.task).await,
                    None => std::future::pending().await,
                }
            } => AppEvent::PluginAccount(result),
            result = async {
                match plugin_popup {
                    Some(popup) => popup.next_event().await,
                    None => std::future::pending().await,
                }
            } => AppEvent::PluginEvents(PluginEventsResult(result)),
            result = async {
                match plugin_polls {
                    Some(task) => task.notices.recv().await,
                    None => std::future::pending().await,
                }
            } => AppEvent::PluginPoll(result),
        }
    }

    pub async fn on_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::Startup(startup::Event::Mcp(Ok((result, overrides)))) => {
                result.bind_session(&self.recorder);
                self.plugin_overrides = overrides;
                self.meta.skills = result.skills;
                self.install_plugins(result.plugins);
                for warning in result.warnings {
                    self.notice(warning);
                }
            }
            AppEvent::Startup(startup::Event::Mcp(Err(error))) => {
                self.notice(format!("MCP discovery interrupted: {error}"));
            }
            AppEvent::Startup(startup::Event::Ollama(Ok((models, warnings)))) => {
                if !models.is_empty() {
                    self.meta.models.extend(models);
                    self.autocomplete
                        .set_command_args("model", model_candidates(&self.meta.models));
                    self.autocomplete
                        .set_command_args("provider", provider_candidates(&self.meta.models));
                    self.refresh_autocomplete_if_open();
                }
                for warning in warnings {
                    self.notice(warning);
                }
            }
            AppEvent::Startup(startup::Event::Ollama(Err(error))) => {
                self.notice(format!("Ollama discovery interrupted: {error}"));
            }
            AppEvent::SessionCandidates(candidates) => {
                self.session_candidates = SessionCandidates::Loaded;
                self.autocomplete.set_command_args("hot-reload", candidates);
                self.refresh_autocomplete_if_open();
            }
            AppEvent::Agent(event) => self.on_agent_event(event).await,
            AppEvent::Login(event) => self.on_login_event(event),
            AppEvent::Question(question) => self.on_question(question),
            AppEvent::PluginEvents(PluginEventsResult(result)) => {
                if let Some(popup) = &mut self.plugin_popup {
                    popup.finish_event_load(result);
                }
            }
            AppEvent::PluginPoll(Some(())) => {
                let plugins = self.meta.plugins.clone();
                if let Err(error) = plugins.dispatch_event_notices(|notice| {
                    let server = crate::plugins::label(&notice.server);
                    let event = crate::plugins::label(&notice.event);
                    let gap = if notice.gap {
                        " · replay gap reported"
                    } else {
                        ""
                    };
                    self.notice(format!(
                        "MCP Events: {server} · {event} · {} received{gap}",
                        notice.count
                    ));
                }) {
                    self.notice(format!("MCP Events: {error}"));
                }
                // Leave approved work durable until the interactive session is idle.
                if self.prompt_keys_active()
                    && !self.mode_change_busy()
                    && self.question.is_none()
                    && self.login.is_none()
                    && !self.has_pending_loop_action()
                    && let Ok(Some(turn)) = plugins.take_event_turn()
                {
                    let prompt = turn.prompt();
                    self.recorder.before_prompt(&prompt).await;
                    if !plugins.turn_current(&turn) {
                        return;
                    }
                    let original = self.agent.tools().to_vec();
                    let mut tools = original.clone();
                    tools.push(turn.tool(plugins));
                    self.agent.set_tools(tools);
                    self.start_run(&prompt);
                    // The running agent owns a snapshot. Later prompts get no event tool.
                    self.agent.set_tools(original);
                }
            }
            AppEvent::PluginPoll(None) => {
                self.plugin_polls = None;
                self.notice("MCP event polling stopped. Check saved subscriptions in /plugin.");
            }
            AppEvent::Usage(result) => {
                if let Some(popup) = &mut self.usage_popup {
                    popup.finish_loading(result);
                }
            }
            AppEvent::PluginAccount(result) => {
                self.plugin_account = None;
                match result {
                    Ok(PluginAccountResult {
                        id,
                        result: Ok(notice),
                    }) => {
                        let plugins = self
                            .meta
                            .plugins
                            .after_account_change(&id, &mut self.meta.skills, &self.recorder)
                            .await;
                        self.install_plugins(plugins);
                        self.notice(notice);
                        if self.meta.plugins.rows().any(|row| {
                            row.id == id && matches!(row.connection, ServerStatus::Ready { .. })
                        }) {
                            self.plugin_popup = Some(Popup::tools(&id, &self.meta.plugins, false));
                        }
                    }
                    Ok(PluginAccountResult {
                        result: Err(error), ..
                    }) => self.notice(error.to_string()),
                    Err(_join) => self.notice("MCP account action interrupted".to_owned()),
                }
            }
        }
    }

    /// Keep a reasoning block addressable after later text or tools arrive.
    fn ensure_thinking_cell(&mut self, content_index: usize) -> usize {
        *self
            .thinking_cells
            .entry(content_index)
            .or_insert_with(|| self.transcript.push_thinking())
    }

    pub async fn on_agent_event(&mut self, event: Option<AgentEvent>) {
        let Some(event) = event else {
            // Stream closed without AgentEnd (shouldn't happen, be robust).
            if self.last_answer != Status::Cancelled {
                self.last_answer = Status::Failed;
            }
            self.finish_run(true).await;
            return;
        };

        match event {
            AgentEvent::MessageUpdate { event } => match event {
                AssistantMessageEvent::TextDelta { delta, .. } => {
                    self.activity = Activity::Writing;
                    self.transcript.append_assistant(&delta);
                }
                AssistantMessageEvent::ThinkingStart { content_index } => {
                    let _ = self.ensure_thinking_cell(content_index);
                }
                AssistantMessageEvent::ThinkingDelta {
                    content_index,
                    delta,
                } => {
                    self.activity = Activity::Thinking;
                    let index = self.ensure_thinking_cell(content_index);
                    self.transcript.append_thinking_at(index, &delta);
                }
                AssistantMessageEvent::ThinkingEnd {
                    content_index,
                    content,
                } => {
                    let index = self.ensure_thinking_cell(content_index);
                    self.transcript.set_thinking_at(index, content);
                }
                AssistantMessageEvent::ToolCallStart { .. } => {
                    self.activity = Activity::CallingTool;
                }
                AssistantMessageEvent::ToolCallEnd { tool_call, .. } => {
                    let call = self
                        .agent
                        .describe_tool_call(&tool_call.name, &tool_call.arguments);
                    self.transcript.push(Cell::Tool {
                        id: tool_call.id,
                        name: tool_call.name,
                        call,
                        display: self.tool_display,
                        started_at: None,
                        live: None,
                        result: None,
                    });
                }
                _ => {}
            },
            // Every finalized message arrives here, user prompts included,
            // the run's own prompt and each queued prompt at the moment the
            // model receives it.
            AgentEvent::MessageEnd { message } => {
                // Every finalized message rides into the transcript file.
                self.recorder.record(&message);
                self.account_checkpoint(&message);
                if let AgentMessage::Llm(Message::Assistant(assistant)) = &message {
                    self.account_assistant(assistant);
                } else if let Some(text) = prompt_text(message)
                    && !core::mem::take(&mut self.opening_prompt_shown)
                {
                    self.transcript.push(Cell::User { text });
                }
            }
            AgentEvent::FollowUpStart => self.transcript.promote_final_answer(),
            AgentEvent::SteeringInterrupted => self.interrupted = true,
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
            } => {
                self.activity = Activity::Running(tool_name);
                self.transcript.mark_tool_started(&tool_call_id);
            }
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                partial,
                ..
            } => {
                let snapshot = tool_outcome(&partial.content, None, false).text;
                self.transcript
                    .attach_tool_progress(&tool_call_id, snapshot);
            }
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
                ..
            } => {
                self.transcript.attach_tool_result(
                    &tool_call_id,
                    tool_outcome(&result.content, result.details.as_ref(), is_error),
                );
            }
            AgentEvent::CompactionStart { reason } => {
                self.activity = Activity::Compacting;
                let cause = match reason {
                    cupel_agent::CompactionReason::Threshold => "context filling up",
                    cupel_agent::CompactionReason::Overflow => "context overflow",
                };
                self.transcript.push(Cell::Notice {
                    text: format!("compacting context ({cause})..."),
                });
            }
            AgentEvent::CompactionEnd {
                tokens_before,
                tokens_after,
                error,
                summary,
                ..
            } => {
                let text = match error {
                    None => {
                        self.context_tokens = tokens_after;
                        format!(
                            "context compacted: ~{}k -> ~{}k tokens",
                            tokens_before / 1000,
                            tokens_after / 1000,
                        )
                    }
                    Some(error) => format!("compaction failed: {error}"),
                };
                self.transcript.push(Cell::Notice { text });
                if let Some(summary) = summary {
                    self.transcript.push(Cell::Summary { text: summary });
                }
            }
            AgentEvent::AutoRetry {
                attempt,
                max_attempts,
                delay_ms,
                ..
            } => {
                self.pending_transport_error = false;
                self.activity = Activity::Retrying;
                self.transcript.push(Cell::Notice {
                    text: format!(
                        "retrying in {:.1}s (attempt {attempt}/{max_attempts})",
                        delay_ms as f64 / 1000.0
                    ),
                });
            }
            AgentEvent::AgentEnd { messages } => {
                let blocked = matches!(
                    messages.last(),
                    Some(AgentMessage::Llm(Message::Assistant(reply)))
                        if reply.error_kind == Some(ErrorKind::Config)
                );
                self.finish_run(blocked).await;
            }
            AgentEvent::TurnStart => {
                self.activity = Activity::Waiting;
                self.thinking_cells.clear();
            }
            AgentEvent::TurnEnd { .. }
            | AgentEvent::RequestMetrics { .. }
            | AgentEvent::ThinkingBlocksRemoved { .. } => {}
        }
    }

    async fn finish_run(&mut self, blocked: bool) {
        if self.last_answer == Status::New {
            self.last_answer = Status::Failed;
        }
        self.show_terminal_transport_error();
        // The trailing assistant prose was the run's fnal answer
        // promote it so the turn visibly ends with its results.
        self.transcript.promote_final_answer();
        // How long the run took, below its last answer.
        if let Some(started) = self.run_started.take() {
            let elapsed = started.elapsed();
            self.session_work_time += elapsed;
            self.transcript.push(Cell::Usage {
                text: format!("worked for {}", format_elapsed(elapsed)),
            });
        }
        self.run_events = None;
        // A run can end with its question still open (a crash, a closed event stream).
        // A question nobody waits for must not keep taking Enter.
        self.question = None;
        // Fire the `stop` hook without blocking the UI, the next prompt's
        // before_prompt (or session end) settles it.
        self.recorder.on_agent_end();
        // Joins the (already finished) run tasks so state flags settle.
        self.agent.wait_for_idle().await;
        if blocked || self.last_answer == Status::Cancelled {
            self.restore_queued();
            return;
        }
        if self.last_answer == Status::Failed {
            let steering = self
                .agent
                .take_steering()
                .into_iter()
                .filter_map(prompt_text)
                .collect();
            self.restore_prompts(steering);
        }
        if !self.agent.pending_inputs().is_empty() {
            self.refresh_mcp_skill_prompt();
            match self.agent.prompt_pending() {
                Ok(events) => self.begin_run(events, false),
                Err(err) => {
                    self.restore_queued();
                    self.last_answer = Status::Failed;
                    self.transcript.push(Cell::Error {
                        text: err.to_string(),
                    });
                }
            }
        }
    }
}

pub(crate) fn prompt_text(message: AgentMessage) -> Option<String> {
    if let AgentMessage::Llm(Message::User(user)) = message
        && let UserContentBody::Text(text) = user.content
    {
        Some(text)
    } else {
        None
    }
}

/// A duration the way a clock reads it, `42s`, `1m 05s`.
#[must_use]
pub fn format_elapsed(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    }
}

fn preset_summary(preset: &Preset) -> String {
    format!(
        "{}/{}, thinking {}",
        preset.provider,
        preset.model,
        preset.thinking_level.as_str(),
    )
}

fn model_candidates(models: &[cupel_core::types::Model]) -> Vec<Candidate> {
    models
        .iter()
        .map(|model| Candidate {
            display: format!("{}  ({})", model.id, model.provider.as_str()),
            value: model.id.clone(),
            is_dir: false,
        })
        .collect()
}

fn provider_candidates(models: &[cupel_core::types::Model]) -> Vec<Candidate> {
    cupel_coding_agent::providers::catalog_providers(models)
        .into_iter()
        .map(|(provider, model)| Candidate {
            display: format!("{provider}  (default {})", model.id),
            value: provider,
            is_dir: false,
        })
        .collect()
}

/// Opening-prompt completion candidates, newest first. Keep the full prompt as
/// the value so prompts sharing a truncated label remain distinguishable.
fn list_session_candidates(dir: &std::path::Path) -> Vec<Candidate> {
    cupel_coding_agent::session::opening_prompts_in(dir)
        .into_iter()
        .map(|session| Candidate {
            display: format!(
                "{}  {}",
                cupel_coding_agent::session::date_ymd(session.started_at),
                session.label
            ),
            value: session.prompt,
            is_dir: false,
        })
        .collect()
}

/// The transcript's view of a finished tool call, the text the model saw,
/// plus the diff an edit ships in its `details`. Shared by the live path
/// (ToolExecutionEnd) and the resume replay, so both show the same thing.
fn tool_outcome(
    content: &[ToolResultContent],
    details: Option<&serde_json::Value>,
    is_error: bool,
) -> ToolOutcome {
    let text: String = content
        .iter()
        .filter_map(|c| match c {
            ToolResultContent::Text(t) => Some(t.text.as_str()),
            ToolResultContent::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let code =
        details.and_then(|details| crate::transcript::CodeSummary::from_details(details, &text));
    let diff = details
        .and_then(|d| d.get("diff")?.as_str())
        .map(str::to_owned);
    let skill = details
        .filter(|_| !is_error)
        .and_then(|d| d.get("skill")?.as_str())
        .map(Box::from);
    ToolOutcome {
        code,
        text,
        is_error,
        failure_reason: details
            .filter(|_| is_error)
            .and_then(|d| d.get("failureReason")?.as_str())
            .map(str::to_owned),
        diff,
        skill,
        took: None,
    }
}
