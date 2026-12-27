use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cupel_coding_agent::program_status::{Record, RecordId};
use cupel_coding_agent::update::Version;
use cupel_core::types::ModelThinkingLevel;
use futures_util::FutureExt as _;

use crate::app::{App, ReloadTarget, ThemeRequest};
use crate::theme::{self, Theme};

const MAX_READY_EVENTS: usize = 32_768;
const READY_EVENT_BUDGET: Duration = Duration::from_millis(8);

pub struct Sessions {
    pub app: App,
    pub theme: Arc<Theme>,
}

/// How cupel starts again on a new release, the binary, its arguments, and what to
/// say on the terminal before it happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restart {
    pub binary: PathBuf,
    pub args: Vec<String>,
    pub note: String,
}

impl Sessions {
    #[must_use]
    pub fn new(mut app: App) -> Self {
        let theme = theme::from_settings(&app.themes, app.meta.settings.theme.as_deref())
            .unwrap_or_else(|warning| {
                app.notice(warning);
                Arc::clone(&app.themes[0])
            });
        Self { app, theme }
    }

    #[must_use]
    pub fn active(&self) -> &App {
        &self.app
    }

    pub fn active_mut(&mut self) -> &mut App {
        &mut self.app
    }

    #[must_use]
    pub fn status_record(&self) -> Record {
        let (state, message) = self.app.program_status();
        Record {
            id: RecordId::session(self.app.recorder.session_id(), &self.app.meta.cwd),
            state,
            title: Some("origin".to_string()),
            message,
        }
    }

    /// Apply ready events in order, leaving the rest queued for the next turn.
    /// Only the readiness probe bypasses Tokio's receive budget. The TUI
    /// limits the batch independently so it can check input and redraw.
    pub async fn drain_ready_events(&mut self) {
        let started = Instant::now();
        for _ in 0..MAX_READY_EVENTS {
            let Some(event) = tokio::task::unconstrained(self.app.next_event()).now_or_never()
            else {
                break;
            };
            self.app.on_event(event).await;
            if started.elapsed() >= READY_EVENT_BUDGET {
                break;
            }
        }
    }

    pub async fn reload(mut self, target: ReloadTarget) -> Self {
        let previous_setting = self.app.meta.settings.theme.clone();
        self.app = self.app.hot_reload(target).await;
        let configured = self.app.meta.settings.theme.as_deref();
        if configured != previous_setting.as_deref() {
            match theme::from_settings(&self.app.themes, configured) {
                Ok(theme) => self.theme = theme,
                Err(warning) => {
                    self.theme = Arc::clone(&self.app.themes[0]);
                    self.app.notice(warning);
                }
            }
        } else if let Some(theme) = theme::find(&self.app.themes, &self.theme.id) {
            // Show the active theme's new version after re reading the files.
            // If its file disappeared or broke, keep the current look until a switch.
            self.theme = theme;
        }
        self
    }

    pub async fn shutdown(&mut self) {
        self.app.cancel_startup();
        if self.app.is_running() {
            self.app.abort_run();
        }
        self.app.agent.abort();
        self.app.login = None;
        self.app.question = None;
        self.app.agent.wait_for_idle().await;
        self.app.recorder.end_session().await;
    }

    pub fn restart(&self, binary: &Path, version: &Version) -> Result<Restart, String> {
        if let Some(blocker) = self.app.restart_blocker() {
            return Err(format!("the session {blocker}"));
        }
        let state = self.app.agent.state();
        // The words the thinking option takes. No level is off.
        let thinking = state
            .thinking_level
            .map_or("off", |level| ModelThinkingLevel::from(level).as_str());
        let mut args = vec![
            "--model".to_string(),
            state.model.id,
            "--thinking".to_string(),
            thinking.to_string(),
        ];
        if !self.app.freihaendig() {
            args.push("--direct-tools".into());
        }
        let note = if state.messages.is_empty() {
            format!("cupel {version} is installed - restarting")
        } else {
            let id = self.app.recorder.session_id();
            args.extend(["--resume".to_string(), id.to_string()]);
            format!("cupel {version} is installed - restarting and resuming session")
        };
        Ok(Restart {
            binary: binary.to_path_buf(),
            args,
            note,
        })
    }

    pub fn on_theme_request(&mut self, request: ThemeRequest) {
        match request {
            ThemeRequest::List => {
                let mut lines = vec!["themes (/themes <id>):".to_string()];
                for theme in &self.app.themes {
                    let marker = if theme.id == self.theme.id { "*" } else { " " };
                    let source = theme
                        .file
                        .as_ref()
                        .map(|path| format!(" - {}", path.display()))
                        .unwrap_or_default();
                    lines.push(format!(
                        "{marker} {:<10} {} ({}){source}",
                        theme.id, theme.name, theme.appearance
                    ));
                }
                self.app.notice(lines.join("\n"));
            }
            ThemeRequest::Apply(theme) => {
                // A failed save must not undo the switch for this run.
                let saved = cupel_coding_agent::settings::save_theme(
                    self.app.meta.home.as_deref(),
                    &theme.id,
                );
                let note = match saved {
                    Ok(path) => {
                        self.app.meta.settings.theme = Some(theme.id.to_string());
                        format!(
                            "theme switched to {} (saved to {})",
                            theme.name,
                            path.display()
                        )
                    }
                    Err(error) => format!(
                        "theme switched to {} for this run only - not saved: {error}",
                        theme.name
                    ),
                };
                self.theme = theme;
                self.app.notice(note);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use cupel_agent::{Agent, AgentMessage, AgentOptions};
    use cupel_coding_agent::program_status::State;
    use cupel_coding_agent::update::Version;

    use crate::app::{App, Status};
    use crate::sessions::Sessions;
    use crate::ui::tests::{test_app, test_app_with_home};

    const BINARY: &str = "/tmp/new/cupel";

    #[tokio::test]
    async fn shutdown_preserves_completed_status_but_cancels_work_and_login() {
        for (answer, state) in [(Status::Done, State::Done), (Status::Failed, State::Error)] {
            let mut sessions = Sessions::new(test_app());
            sessions.active_mut().last_answer = answer;
            sessions.shutdown().await;
            assert_eq!(sessions.status_record().state, state);
        }

        let mut busy = test_app();
        let (events, _sink) = cupel_agent::agent_loop::agent_event_channel();
        busy.run_events = Some(events);
        let (flow, _events, _cancel, _code) = crate::login::stub_flow();
        busy.login = Some(flow);
        let mut sessions = Sessions::new(busy);
        sessions.shutdown().await;
        assert_eq!(sessions.status_record().state, State::Idle);
        assert_eq!(sessions.active().last_answer, Status::Cancelled);
        assert!(sessions.active().login.is_none());
    }

    fn version() -> Version {
        Version::new(99, 0, 0)
    }

    fn model() -> String {
        cupel_core::catalog::builtin_models().remove(0).id
    }

    fn temp_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("cupel-restart-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    /// Two prompts in memory, `saved` of them in the transcript, thinking at high.
    fn with_history(root: &Path, id: &str, saved: usize) -> App {
        let mut app = test_app_with_home(root, id);
        let history = vec![
            AgentMessage::user_text("fix the bug"),
            AgentMessage::user_text("and add a test"),
        ];
        for message in &history[..saved] {
            app.recorder.record(message);
        }
        let mut options = AgentOptions::new(app.agent.state().model, app.agent.registry());
        options.messages = history;
        options.thinking_level = Some(cupel_core::types::ThinkingLevel::High);
        App::new(Agent::new(options), app.meta, app.recorder)
    }

    #[test]
    fn a_fresh_session_restarts_without_resume() {
        let sessions = Sessions::new(test_app());
        let restart = sessions.restart(Path::new(BINARY), &version()).unwrap();
        assert_eq!(restart.binary, Path::new(BINARY));
        let model = model();
        assert_eq!(
            restart.args,
            ["--model", &model, "--thinking", "off", "--direct-tools"]
        );
        assert_eq!(restart.note, "cupel 99.0.0 is installed - restarting");
    }

    #[test]
    fn a_conversation_comes_back_with_its_id_model_and_thinking_level() {
        let root = temp_root("resume");
        let sessions = Sessions::new(with_history(&root, "cupel-7", 2));
        let restart = sessions.restart(Path::new(BINARY), &version()).unwrap();
        let model = model();
        let args = [
            "--model",
            &model,
            "--thinking",
            "high",
            "--direct-tools",
            "--resume",
            "cupel-7",
        ];
        assert_eq!(restart.args, args);
        let note = "cupel 99.0.0 is installed - restarting and resuming session";
        assert_eq!(restart.note, note);
    }

    #[test]
    fn update_resumes_a_freihaendig_session_in_the_same_profile() {
        let project = tempfile::tempdir().unwrap();
        let mut app = with_history(project.path(), "cupel-9", 2);
        app.meta.base_system_prompt =
            "You are a coding assistant in cupel.\n\nAvailable tools:\n- code\n".into();
        let restart = Sessions::new(app)
            .restart(Path::new(BINARY), &version())
            .unwrap();
        assert_eq!(
            restart.args,
            [
                "--model",
                &model(),
                "--thinking",
                "high",
                "--resume",
                "cupel-9"
            ]
        );
    }

    #[tokio::test]
    async fn startup_keeps_remote_skills_in_the_ui_and_out_of_code_requests() {
        use cupel_coding_agent::{
            bootstrap::DiscoveredMcp,
            mcp::{Plugins, SessionOverrides},
            skills::{Skill, SkillOrigin},
        };

        let mut app = test_app();
        let base = "You are a coding assistant in cupel.\n\nAvailable tools:\n- code\n\nFixture instructions.";
        app.meta.base_system_prompt = base.into();
        app.agent.set_system_prompt(base.into());
        app.on_event(crate::app::AppEvent::Startup(crate::startup::Event::Mcp(
            Ok((
                DiscoveredMcp {
                    plugins: Plugins::default(),
                    warnings: Vec::new(),
                    skills: vec![
                        Skill {
                            name: "local-fixture".into(),
                            description: "Find local instructions".into(),
                            origin: SkillOrigin::Local {
                                path: "/fixture/SKILL.md".into(),
                            },
                        },
                        Skill {
                            name: "remote-fixture".into(),
                            description: "Find remote instructions".into(),
                            origin: SkillOrigin::Mcp {
                                server: "fixture".into(),
                                uri: "skill://fixture/SKILL.md".into(),
                            },
                        },
                    ],
                },
                SessionOverrides::default(),
            )),
        )))
        .await;
        app.refresh_mcp_skill_prompt();
        assert_eq!(app.meta.skills.len(), 2);
        assert_eq!(app.agent.state().system_prompt, base);
        assert_eq!(app.meta.system_prompt(), base);
    }

    #[test]
    fn a_restart_never_loses_what_is_not_on_disk() {
        let root = temp_root("blocked");
        let sessions = Sessions::new(with_history(&root, "cupel-8", 1));
        let reason = sessions.restart(Path::new(BINARY), &version());
        assert_eq!(
            reason.unwrap_err(),
            "the session has history its transcript file lacks"
        );

        let mut sessions = Sessions::new(test_app());
        sessions.active_mut().input.insert_str("half a thought");
        let reason = sessions.restart(Path::new(BINARY), &version());
        assert_eq!(
            reason.unwrap_err(),
            "the session has unsent text in its input box"
        );

        let mut sessions = Sessions::new(test_app());
        let (events, _sink) = cupel_agent::agent_loop::agent_event_channel();
        sessions.active_mut().run_events = Some(events);
        let reason = sessions.restart(Path::new(BINARY), &version());
        assert_eq!(reason.unwrap_err(), "the session is still working");

        let mut sessions = Sessions::new(test_app());
        let (flow, _events, _cancel, _code) = crate::login::stub_flow();
        sessions.active_mut().login = Some(flow);
        let reason = sessions.restart(Path::new(BINARY), &version());
        assert_eq!(reason.unwrap_err(), "the session waits for a login");
    }
}
