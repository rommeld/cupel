//! Session ingredients, everything a fresh agent session loads from disk,
//! assembled in one place so startup (`run`) and the TUI's
//! hot reload produce byte identical results. Before this module the
//! assembly lived inline in main.rs. Hot reload would have had to copy
//! it, and the two paths would drift.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use tokio::sync::Mutex;

use cupel_agent::AgentHooks;
use cupel_agent::types::{AgentTool, BeforeToolCallResult};
use cupel_core::types::{AssistantMessage, Model, ToolCall};

use crate::commands::PromptTemplate;
use crate::guard::BashGuard;
use crate::instruction_cache::InstructionCache;
use crate::jobs::Jobs;
use crate::loop_killer::LoopKiller;
use crate::mcp::{McpSession, Plugins, SessionOverrides, SkillPolicy, StartupError};
use crate::search::GrepSearch;
use crate::settings::Settings;
use crate::skills::{self, Skill};
use crate::source_observations::SourceObservations;
use crate::system_prompt;
use crate::tools::{
    apply_patch::ApplyPatchTool,
    ask_user::{AskUserTool, QuestionReceiver},
    bash::BashTool,
    explore::{Actions, ExploreTool},
    grep::GrepTool,
    jobs::JobsTool,
    read::ReadTool,
    restore_history::RestoreHistoryTool,
};
use crate::workspace_execution::WorkspaceExecution;

/// Which frontend a session runs in. Only the TUI can answer a question while a run
/// waits for it, so only the TUI gets the `ask_user` tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frontend {
    Plain,
    Tui,
}

/// The reloadable parts of a session, all derived from `~/.cupel` +
/// `<cwd>/.cupel` + the cwd itself.
#[allow(
    clippy::partial_pub_fields,
    reason = "The cache is internal to tool binding"
)]
pub struct Ingredients {
    pub base_system_prompt: String,
    pub skills: Vec<Skill>,
    pub tools: Vec<Arc<dyn AgentTool>>,
    pub templates: Vec<PromptTemplate>,
    pub models: Vec<Model>,
    pub hooks: SessionHooks,
    pub settings: Settings,
    pub context_files: Vec<crate::resources::ContextFile>,
    pub warnings: Vec<String>,
    pub questions: Option<QuestionReceiver>,
    pub workspace_execution: WorkspaceExecution,
    pub plugins: Plugins,
    instructions: Arc<Mutex<InstructionCache>>,
}

impl Ingredients {
    /// The startup prompt, including skill metadata but not skill instructions.
    #[must_use]
    pub fn system_prompt(&self) -> String {
        system_prompt::with_skill_catalog(&self.base_system_prompt, &self.skills)
    }

    pub async fn use_freihaendig(
        &mut self,
        recorder: &crate::session::SessionRecorder,
        cwd: &Path,
    ) -> Result<(), &'static str> {
        let worker = crate::mcp::worker::verified_path().await;
        let reader = ReadTool::new(cwd).with_instructions(Arc::clone(&self.instructions));
        let guard = Arc::clone(&self.hooks.guard);
        let mut actions = code_actions(
            cwd,
            &recorder.source_observations(),
            &recorder.jobs(),
            &recorder.undo(),
            guard,
        );
        actions.skills.clone_from(&self.skills);
        actions.skill_policy = Some(recorder.remote_skill_policy());
        actions.plugins = Some(recorder.code_plugins());
        let tool = workspace_code(
            cwd,
            reader,
            &recorder.source_observations(),
            actions,
            worker,
        )?;
        recorder.bind_code_plugins(self.plugins.clone());
        let tool = match recorder.worker() {
            Some(worker) => worker.code_tool(
                tool,
                self.hooks.guard.patterns(),
                recorder.remote_skill_policy(),
            ),
            None => tool,
        };
        self.tools = vec![tool];
        self.base_system_prompt = system_prompt::build(cwd, &["code"], &self.context_files, true);
        Ok(())
    }

    pub fn block_freihaendig(&mut self, cwd: &Path, reason: &'static str) {
        self.tools.clear();
        self.base_system_prompt = system_prompt::build(cwd, &["code"], &self.context_files, true);
        self.hooks.profile_problem = Some(reason);
        self.warnings.push(reason.to_owned());
    }

    pub fn benchmark_bash_only(&mut self, cwd: &Path) -> Result<(), &'static str> {
        let worker = self
            .hooks
            .worker
            .as_ref()
            .filter(|_| self.workspace_execution.is_protected())
            .ok_or("the Bash-only benchmark requires a bound protected workspace worker")?;
        self.tools = vec![worker.foreground_bash(cwd)];
        self.base_system_prompt = system_prompt::build(cwd, &["bash"], &self.context_files, true);
        Ok(())
    }

    /// Startup and reload bind tools to the recorder's journal and live source
    /// observations. Unbound tools remain useful for standalone callers/tests.
    pub fn bind_session(&mut self, recorder: &crate::session::SessionRecorder, cwd: &Path) {
        let undo = recorder.undo();
        let bound = workspace_tools(
            cwd,
            ReadTool::new(cwd).with_instructions(Arc::clone(&self.instructions)),
            Some(&undo),
            &recorder.source_observations(),
            &recorder.jobs(),
        );
        for tool in bound {
            if let Some(slot) = self.tools.iter_mut().find(|t| t.name() == tool.name()) {
                *slot = match recorder.worker() {
                    Some(worker) => worker.tool(tool),
                    None => tool,
                };
            }
        }
        self.hooks.worker = recorder.worker().cloned();
        if let Some(meter) = &mut self.hooks.meter {
            meter.resume(recorder.transcript());
        }
        self.hooks.undo = Some(undo);
        self.hooks.skill_policy = Some(recorder.remote_skill_policy());
        self.tools
            .retain(|tool| tool.name() != cupel_agent::refold::RESTORE_TOOL);
        self.hooks.refold_checkout = None;
        if let Some(path) = recorder.transcript()
            && let Ok(checkout) = cwd.canonicalize()
            && let Some(checkout) = checkout.to_str()
        {
            self.hooks.refold_checkout = Some(checkout.to_owned());
            self.tools.push(Arc::new(RestoreHistoryTool::new(
                path,
                recorder.session_id(),
                cwd,
            )));
        }
        self.plugins.bind(recorder);
    }
}

/// Load every ingredient fresh from disk (and the bounded ollama probe).
/// Parameterized on `home` instead of reading `CUPEL_HOME` so hot reload
/// and tests share the exact code path with startup.
pub async fn load(
    cwd: &Path,
    home: Option<PathBuf>,
    registry: &cupel_core::provider::Registry,
    frontend: Frontend,
) -> Ingredients {
    load_with_plugin_overrides(
        cwd,
        home,
        registry,
        frontend,
        &mut SessionOverrides::default(),
    )
    .await
}

pub async fn load_with_plugin_overrides(
    cwd: &Path,
    home: Option<PathBuf>,
    registry: &cupel_core::provider::Registry,
    frontend: Frontend,
    overrides: &mut SessionOverrides,
) -> Ingredients {
    let home = home.as_deref();
    load_with_mcp(
        cwd,
        home,
        registry,
        frontend,
        async |workspace, defaults| {
            McpSession::load(home, cwd, overrides, workspace, defaults).await
        },
    )
    .await
}

pub(crate) async fn load_with_mcp(
    cwd: &Path,
    home: Option<&Path>,
    registry: &cupel_core::provider::Registry,
    frontend: Frontend,
    load_mcp: impl AsyncFnOnce(
        WorkspaceExecution,
        Option<BTreeSet<String>>,
    ) -> Result<McpSession, StartupError>,
) -> Ingredients {
    let (mut ingredients, discovery) = prepare(cwd, home, registry, frontend).await;
    let (mut mcp, (models, warnings)) = tokio::join!(
        discovery.mcp.finish(load_mcp),
        discovery.ollama.load(registry),
    );
    ingredients.models.extend(models);
    ingredients.warnings.extend(warnings);
    ingredients.warnings.append(&mut mcp.warnings);
    ingredients.skills = mcp.skills;
    ingredients.plugins = mcp.plugins;
    ingredients.hooks.skill_policy = ingredients.plugins.skill_policy();
    ingredients.tools.extend(ingredients.plugins.tool());
    ingredients
}

/// Discovery that can run after the frontend is ready to accept input.
pub struct Discovery {
    pub mcp: McpDiscovery,
    pub ollama: crate::models::OllamaDiscovery,
}

pub struct McpDiscovery {
    workspace: WorkspaceExecution,
    defaults: Option<BTreeSet<String>>,
    approval: Option<tokio::sync::mpsc::UnboundedSender<crate::tools::ask_user::PendingQuestion>>,
    skills: Vec<Skill>,
}

pub struct DiscoveredMcp {
    pub plugins: Plugins,
    pub skills: Vec<Skill>,
    pub warnings: Vec<String>,
}

impl DiscoveredMcp {
    pub fn bind_session(&self, recorder: &crate::session::SessionRecorder) {
        self.plugins.bind(recorder);
    }
}

impl McpDiscovery {
    pub async fn load(
        self,
        home: Option<&Path>,
        cwd: &Path,
        overrides: &mut SessionOverrides,
    ) -> DiscoveredMcp {
        self.finish(async |workspace, defaults| {
            McpSession::load(home, cwd, overrides, workspace, defaults).await
        })
        .await
    }

    async fn finish(
        self,
        load_mcp: impl AsyncFnOnce(
            WorkspaceExecution,
            Option<BTreeSet<String>>,
        ) -> Result<McpSession, StartupError>,
    ) -> DiscoveredMcp {
        let Self {
            workspace,
            defaults,
            approval,
            mut skills,
        } = self;
        let (plugins, warnings) = match load_mcp(workspace, defaults).await {
            Ok(mut mcp) => {
                let warnings = mcp.warnings().collect();
                mcp.configure_skills(&mut skills, approval).await;
                (Plugins::new(mcp), warnings)
            }
            Err(error) => (Plugins::default(), vec![error.to_string()]),
        };
        DiscoveredMcp {
            plugins,
            skills,
            warnings,
        }
    }
}

/// Local session ingredients. The caller must finish MCP discovery and bind
/// its result before sending the first request.
pub async fn prepare(
    cwd: &Path,
    home: Option<&Path>,
    registry: &cupel_core::provider::Registry,
    frontend: Frontend,
) -> (Ingredients, Discovery) {
    let workspace_execution = WorkspaceExecution::open();
    let roots = crate::resources::roots_for(home.map(Path::to_path_buf), cwd);
    let templates = crate::commands::load_prompt_templates(&roots);
    let (skills, skill_warnings) = skills::discover(home, cwd);
    let (instructions, context_files, guide_warnings) =
        InstructionCache::load(&roots, &skills).await;
    let instructions = Arc::new(Mutex::new(instructions));
    let (home_settings, mut warnings) = crate::settings::load_home_settings(home);
    warnings.extend(skill_warnings);
    warnings.extend(guide_warnings);
    let (project_settings, project_warnings) = crate::settings::load_project_settings(cwd);
    warnings.extend(project_warnings);
    warnings.extend(crate::settings::project_settings_warning(cwd));
    let mcp_defaults = match project_settings.project_mcp_defaults() {
        Ok(defaults) => defaults,
        Err(reason) => {
            let path = crate::settings::project_settings_path(cwd);
            warnings.push(format!(
                "warning: ignoring mcp in {}: {reason}",
                path.display()
            ));
            None
        }
    };
    let (models, ollama) =
        crate::models::prepare_catalog(registry, home, cwd, &home_settings, &mut warnings);
    let (guard, guard_warnings) = BashGuard::from_config(home, cwd);
    warnings.extend(guard_warnings);
    let settings = Settings::layered(home_settings, project_settings);
    let mut hooks = SessionHooks::new(
        guard,
        LoopKiller::new(settings.loop_killer_max_repeats()),
        home.map(Path::to_path_buf),
    );
    if settings.experiment("resourceMeter") {
        hooks.meter = Some(crate::usage::ResourceMeter::new(&models));
    }

    let mut tools = coding_tools_with_reader(
        cwd,
        ReadTool::new(cwd).with_instructions(Arc::clone(&instructions)),
    );
    if WorkspaceExecution::requested() {
        let unbound = Arc::new(crate::workspace_worker::Client::default());
        tools = tools
            .into_iter()
            .map(|schema| unbound.tool(schema))
            .collect();
    }
    let ask_user = match frontend {
        Frontend::Tui => Some(AskUserTool::new()),
        Frontend::Plain => None,
    };
    let mcp = McpDiscovery {
        workspace: workspace_execution,
        defaults: mcp_defaults,
        approval: ask_user.as_ref().map(|(ask, _)| ask.sender()),
        skills: skills.clone(),
    };
    let questions = ask_user.map(|(tool, questions)| {
        tools.push(Arc::new(tool));
        questions
    });
    // Full descriptions travel in the tool schemas.
    let tool_names: Vec<&str> = tools.iter().map(|tool| tool.name()).collect();

    let ingredients = Ingredients {
        base_system_prompt: system_prompt::build(
            cwd,
            &tool_names,
            &context_files,
            settings.experiment("descriptivePrompt"),
        ),
        skills,
        context_files,
        tools,
        templates,
        models,
        hooks,
        settings,
        warnings,
        questions,
        workspace_execution,
        plugins: Plugins::default(),
        instructions,
    };
    (ingredients, Discovery { mcp, ollama })
}

/// The coding tools available to a session.
#[must_use]
pub fn coding_tools(cwd: &Path) -> Vec<Arc<dyn AgentTool>> {
    coding_tools_with_reader(cwd, ReadTool::new(cwd))
}

fn coding_tools_with_reader(cwd: &Path, reader: ReadTool) -> Vec<Arc<dyn AgentTool>> {
    workspace_tools(cwd, reader, None, &Arc::default(), &Arc::default())
}

pub(crate) fn workspace_code(
    cwd: &Path,
    reader: ReadTool,
    observations: &Arc<SourceObservations>,
    actions: Actions,
    worker: Option<PathBuf>,
) -> Result<Arc<dyn AgentTool>, &'static str> {
    let worker = worker.ok_or(
        "Freihaendig requires a working copy of the pinned Monty worker beside the Cupel executable",
    )?;
    let grep = Arc::new(GrepTool::new(cwd, Arc::new(GrepSearch::new(cwd))).with_history_identity());
    let reader = Arc::new(reader.with_observations(Arc::clone(observations)));
    Ok(Arc::new(
        ExploreTool::new(cwd, reader, grep, worker).with_actions(actions),
    ))
}

pub(crate) fn code_actions(
    cwd: &Path,
    observations: &Arc<SourceObservations>,
    jobs: &Arc<Jobs>,
    undo: &Arc<crate::undo::UndoJournal>,
    guard: Arc<BashGuard>,
) -> Actions {
    Actions {
        tools: vec![
            Arc::new(BashTool::new(cwd).with_jobs(Arc::clone(jobs))),
            Arc::new(JobsTool::new(Arc::clone(jobs))),
            Arc::new(
                ApplyPatchTool::new(cwd)
                    .with_observations(Arc::clone(observations))
                    .with_undo(Arc::clone(undo))
                    .observed_updates_only(),
            ),
        ],
        guard,
        skills: Vec::new(),
        skill_policy: None,
        plugins: None,
    }
}

pub(crate) fn workspace_tools(
    cwd: &Path,
    reader: ReadTool,
    undo: Option<&Arc<crate::undo::UndoJournal>>,
    observations: &Arc<SourceObservations>,
    jobs: &Arc<Jobs>,
) -> Vec<Arc<dyn AgentTool>> {
    let backend = Arc::new(GrepSearch::new(cwd));
    let mut patch = ApplyPatchTool::new(cwd).with_observations(Arc::clone(observations));
    if let Some(undo) = undo {
        patch = patch.with_undo(Arc::clone(undo));
    }
    let reader = Arc::new(reader.with_observations(Arc::clone(observations)));
    let grep = Arc::new(GrepTool::new(cwd, backend).with_history_identity());
    let mut tools: Vec<Arc<dyn AgentTool>> = vec![
        Arc::<ReadTool>::clone(&reader),
        Arc::new(BashTool::new(cwd).with_jobs(Arc::clone(jobs))),
        Arc::new(patch),
        Arc::<GrepTool>::clone(&grep),
        Arc::new(JobsTool::new(Arc::clone(jobs))),
    ];
    if let Some(worker) = crate::mcp::worker::installed_path() {
        tools.push(Arc::new(ExploreTool::new(cwd, reader, grep, worker)));
    }
    tools
}

/// Session policy for tool calls, credentials, undo, and request history.
pub struct SessionHooks {
    guard: Arc<BashGuard>,
    loop_killer: LoopKiller,
    home: Option<PathBuf>,
    http: OnceLock<reqwest::Client>,
    undo: Option<Arc<crate::undo::UndoJournal>>,
    worker: Option<Arc<crate::workspace_worker::Client>>,
    skill_policy: Option<Arc<SkillPolicy>>,
    refold_checkout: Option<String>,
    meter: Option<crate::usage::ResourceMeter>,
    request_metrics: bool,
    profile_problem: Option<&'static str>,
}

impl SessionHooks {
    #[must_use]
    pub fn new(guard: BashGuard, loop_killer: LoopKiller, home: Option<PathBuf>) -> Self {
        Self {
            guard: Arc::new(guard),
            loop_killer,
            home,
            http: OnceLock::new(),
            undo: None,
            worker: None,
            skill_policy: None,
            refold_checkout: None,
            meter: None,
            request_metrics: false,
            profile_problem: None,
        }
    }

    pub fn enable_request_metrics(&mut self) {
        self.request_metrics = true;
    }
}

#[async_trait]
impl AgentHooks for SessionHooks {
    async fn model_request_problem(&self) -> Option<String> {
        self.profile_problem.map(str::to_owned)
    }

    fn request_metrics(&self) -> bool {
        self.request_metrics
    }

    fn observe_final_message(&self, message: &cupel_agent::AgentMessage) {
        if let Some(meter) = &self.meter {
            meter.record(message);
        }
    }

    fn request_tail(&self, model: &Model, tokens: u64) -> Option<String> {
        self.meter.as_ref()?.reading(model, tokens)
    }

    fn refold_checkout(&self) -> Option<&str> {
        self.refold_checkout.as_deref()
    }

    fn preserve_context_records(&self) -> bool {
        true
    }

    async fn on_user_messages(&self, messages: &[cupel_agent::AgentMessage]) {
        if messages.iter().any(|message| {
            matches!(
                message,
                cupel_agent::AgentMessage::Llm(cupel_core::types::Message::User(_))
            )
        }) && let Some(undo) = &self.undo
        {
            if let Some(worker) = &self.worker {
                worker
                    .notify(crate::workspace_worker::Request::BeginTurn)
                    .await;
            } else {
                undo.begin_turn().await;
            }
        }
    }

    /// The agent loop calls this before every provider request (types.rs,
    /// "Resolve an API key for a provider right before each call"). The
    /// designed home for expiring OAuth tokens. Key based providers
    /// return None here and keep riding AgentOptions.api_key.
    async fn api_key(&self, provider: &str) -> Option<String> {
        if provider != cupel_core::types::Provider::OPENAI_CODEX {
            return None;
        }
        crate::auth::openai_codex_access_token(
            self.home.as_deref(),
            self.http.get_or_init(reqwest::Client::new),
        )
        .await
    }
    async fn before_tool_call(
        &self,
        assistant: &AssistantMessage,
        tool_call: &ToolCall,
    ) -> Option<BeforeToolCallResult> {
        // The killer observes every request call first, including ones
        // the guard is about to veto, a model hammering a denied bash
        // command is looping too, and each guard block would otherwise
        // reset nothing while the loop spins forever. Once the killer
        // trips, its message takes over, "take a different approach"
        // redirects harder than the guard's per command veto, which is
        // exactly what a stuck model needs to hear.
        if let Some(reason) = self.loop_killer.note_call(tool_call) {
            return Some(BeforeToolCallResult {
                block: true,
                reason: Some(reason),
            });
        }
        if !matches!(
            tool_call.name.as_str(),
            "mcp" | "read" | "grep" | "ask_user" | "code"
        ) && self
            .skill_policy
            .as_ref()
            .is_some_and(|policy| policy.active())
        {
            return Some(BeforeToolCallResult {
                block: true,
                reason: Some(
                    "this tool is blocked for the rest of the session after MCP skill activation"
                        .into(),
                ),
            });
        }
        self.guard.before_tool_call(assistant, tool_call).await
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[tokio::test]
    async fn load_picks_up_every_cupel_layer() {
        let root = std::env::temp_dir().join("cupel-bootstrap-load");
        let _ = std::fs::remove_dir_all(&root);
        let (home, cwd) = (root.join("home"), root.join("proj"));
        std::fs::create_dir_all(home.join("prompts")).unwrap();
        std::fs::create_dir_all(cwd.join(".cupel")).unwrap();
        std::fs::write(home.join("AGENTS.md"), "ALWAYS SAY PING").unwrap();
        std::fs::write(home.join("prompts/greet.md"), "Greet $1.").unwrap();
        std::fs::write(
            cwd.join(".cupel/settings.json"),
            r#"{"loopKiller": {"maxRepeats": 2}}"#,
        )
        .unwrap();
        std::fs::write(
            cwd.join(".cupel/models.json"),
            serde_json::json!([{
                "id": "local-test", "name": "Local", "api": "openai-completions",
                "provider": "test-local", "baseUrl": "http://localhost:9/v1",
                "reasoning": false, "input": ["text"],
                "cost": {"input": 0, "output": 0, "cachedRead": 0, "cachedWrite": 0},
                "contextWindow": 4096, "maxTokens": 4096,
                "compat": {"requiresApiKey": false}
            }])
            .to_string(),
        )
        .unwrap();
        std::fs::write(cwd.join(".cupel/bash-deny"), "git\\s+push\\s+--force\n").unwrap();
        std::fs::write(
            home.join("settings.json"),
            r#"{"providers": {"test-local": "k-1"}}"#,
        )
        .unwrap();

        let registry = cupel_core::default_registry();
        let restricted = load(&cwd, Some(home.clone()), &registry, Frontend::Plain).await;
        assert!(!restricted.models.iter().any(|m| m.id == "local-test"));
        crate::project_trust::save(&home, &cwd, crate::project_trust::ProjectTrust::Trusted)
            .unwrap();
        let ingredients = load(&cwd, Some(home), &registry, Frontend::Plain).await;

        assert!(ingredients.system_prompt().contains("ALWAYS SAY PING"));
        assert!(ingredients.templates.iter().any(|t| t.name == "greet"));
        assert!(ingredients.models.iter().any(|m| m.id == "local-test"));
        assert_eq!(ingredients.tools.len(), 5);
        assert!(ingredients.warnings.is_empty());
        assert_eq!(ingredients.settings.api_key("test-local"), Some("k-1"));
        assert_eq!(ingredients.settings.loop_killer_max_repeats(), Some(2));
        assert_eq!(ingredients.settings.api_key("test-local"), Some("k-1"));
        // The guard carries defaults and the project rule.
        // (Verified through the public hook in guard.rs tests, here the
        // cheap signal is that construction succeeded with both layers.)
    }

    #[tokio::test]
    async fn load_collects_warnings_from_both_config_layers_once() {
        let root = std::env::temp_dir().join("cupel-bootstrap-warnings");
        let _ = std::fs::remove_dir_all(&root);
        let (home, cwd) = (root.join("home"), root.join("proj"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(cwd.join(".cupel")).unwrap();
        let broken_files = [
            home.join("settings.json"),
            cwd.join(".cupel/settings.json"),
            home.join("models.json"),
            cwd.join(".cupel/models.json"),
        ];
        for path in &broken_files {
            std::fs::write(path, "{broken").unwrap();
        }
        std::fs::write(home.join("bash-deny"), "[home-rule\n").unwrap();
        std::fs::write(cwd.join(".cupel/bash-deny"), "[project-rule\n").unwrap();

        let registry = cupel_core::default_registry();
        let ingredients = load(&cwd, Some(home.clone()), &registry, Frontend::Plain).await;
        assert_eq!(ingredients.settings, Settings::default());
        assert_eq!(ingredients.warnings.len(), 6, "{:?}", ingredients.warnings);
        for path in broken_files {
            assert_eq!(
                ingredients
                    .warnings
                    .iter()
                    .filter(|warning| { warning.contains(&path.display().to_string()) })
                    .count(),
                1,
                "each broken layer is reported once"
            );
        }
        for pattern in ["[home-rule", "[project-rule"] {
            assert!(
                ingredients
                    .warnings
                    .iter()
                    .any(|warning| warning.contains(pattern))
            );
        }

        // Project credentials remain ignored and the notice never includes keys.
        std::fs::write(
            cwd.join(".cupel/settings.json"),
            r#"{"providers":{"fixture":"do-not-display-this-key"}}"#,
        )
        .unwrap();
        let ingredients = load(&cwd, Some(home), &registry, Frontend::Plain).await;
        assert_eq!(ingredients.settings.api_key("fixture"), None);
        assert!(
            ingredients
                .warnings
                .iter()
                .any(|warning| warning.contains("API keys belong"))
        );
        assert!(
            ingredients
                .warnings
                .iter()
                .all(|warning| !warning.contains("do-not-display-this-key"))
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn only_the_tui_gets_the_ask_user_tool() {
        let root = std::env::temp_dir().join("cupel-bootstrap-ask-user");
        let _ = std::fs::remove_dir_all(&root);
        let (home, cwd) = (root.join("home"), root.join("proj"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let registry = cupel_core::default_registry();

        let tui = load(&cwd, Some(home.clone()), &registry, Frontend::Tui).await;
        assert!(tui.tools.iter().any(|tool| tool.name() == "ask_user"));
        assert!(tui.questions.is_some());
        assert!(tui.system_prompt().contains("\n- ask_user\n\nGuidelines:"));
        assert!(tui.system_prompt().contains("\n- Use ask_user "));

        let plain = load(&cwd, Some(home), &registry, Frontend::Plain).await;
        assert!(plain.tools.iter().all(|tool| tool.name() != "ask_user"));
        assert!(plain.questions.is_none());
        assert!(!plain.system_prompt().contains("ask_user"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_jobs_report_exit_and_output_and_reset_without_a_transcript() {
        use std::pin::pin;
        use std::time::Duration;

        use serde_json::json;
        use tokio_util::sync::CancellationToken;

        async fn call(
            tool: &dyn AgentTool,
            args: serde_json::Value,
        ) -> cupel_agent::AgentToolResult {
            tool.execute("test", args, CancellationToken::new(), None)
                .await
                .unwrap()
        }

        let cwd = std::env::temp_dir().join(format!("cupel-bootstrap-jobs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(&cwd).unwrap();
        let registry = cupel_core::default_registry();
        let mut ingredients = load(&cwd, None, &registry, Frontend::Plain).await;
        let mut recorder = crate::session::SessionRecorder::new(None, &cwd, "test-jobs", "mock");
        ingredients.bind_session(&recorder, &cwd);
        let bash = ingredients
            .tools
            .iter()
            .find(|tool| tool.name() == "bash")
            .unwrap();
        let jobs = ingredients
            .tools
            .iter()
            .find(|tool| tool.name() == "jobs")
            .unwrap();

        let start = tokio::time::timeout(Duration::from_secs(5), call(bash.as_ref(), json!({
            "command": "while [ ! -f release ]; do sleep 0.05; done; printf stdout; printf stderr >&2; exit 7",
            "background": true,
            "timeout": 20,
        }))).await.unwrap();
        let details = start.details.unwrap();
        let id = details["id"].as_str().unwrap();
        assert!(
            recorder.jobs().require_idle().is_err(),
            "job must outlive its start call"
        );

        let snapshot = call(jobs.as_ref(), json!({"action":"status", "id":id})).await;
        let cupel_core::types::ToolResultContent::Text(body) = &snapshot.content[0] else {
            panic!("expected a JSON status response");
        };
        let parsed: serde_json::Value = serde_json::from_str(&body.text).unwrap();
        assert_eq!(parsed["state"], "running");
        assert_eq!(Some(parsed), snapshot.details);

        let args = json!({"action":"wait", "id":id});
        let cancel = CancellationToken::new();
        let mut waiting = pin!(jobs.execute("wait", args.clone(), cancel.clone(), None));
        assert!(futures_util::poll!(waiting.as_mut()).is_pending());
        cancel.cancel();
        let error = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("canceling an active wait should return promptly")
            .unwrap_err();
        assert_eq!(error.to_string(), "Operation aborted");

        let mut waiting = pin!(call(jobs.as_ref(), args.clone()));
        assert!(
            futures_util::poll!(waiting.as_mut()).is_pending(),
            "canceling the first wait must leave the command running until release"
        );
        call(bash.as_ref(), json!({"command": ": > release"})).await;
        let output = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("an active wait should return when the job finishes");
        let status = output.details.unwrap();
        assert_eq!(status["state"], "exited");
        assert_eq!(status["exit"]["exitCode"], 7);
        assert!(
            matches!(&output.content[0], cupel_core::types::ToolResultContent::Text(text)
            if text.text.contains("stdout") && text.text.contains("stderr"))
        );
        let mut finished = pin!(call(jobs.as_ref(), args));
        assert!(futures_util::poll!(finished.as_mut()).is_ready());

        let start = call(
            bash.as_ref(),
            json!({"command":"sleep 30", "background":true}),
        )
        .await;
        let details = start.details.unwrap();
        let live_id = details["id"].as_str().unwrap();
        let old_jobs = recorder.jobs();
        tokio::time::timeout(Duration::from_secs(5), recorder.reset_jobs())
            .await
            .unwrap();
        assert!(
            old_jobs.require_idle().is_ok(),
            "reset waits for the running process to stop"
        );
        for id in [live_id, id] {
            let result = jobs
                .execute(
                    "old-job",
                    json!({"action":"status", "id":id}),
                    CancellationToken::new(),
                    None,
                )
                .await;
            assert!(result.is_err(), "reset invalidated {id}");
        }
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[tokio::test]
    async fn skills_are_discovered_as_metadata_and_read_on_demand() {
        use cupel_core::types::ToolResultContent;
        use tokio_util::sync::CancellationToken;

        let root =
            std::env::temp_dir().join(format!("cupel-bootstrap-skills-{}", std::process::id()));
        let (home, cwd) = (root.join("home"), root.join("proj"));
        let fixtures: [(&Path, &str, &[u8]); 10] = [
            (&home, "skills/review/SKILL.md", b"---\nname: review-pr\ndescription: Global review\n---\nGlobal body"),
            (&home, "skills/format/SKILL.md", b"---\nname: format\ndescription: Global formatting\n---\n\xff"),
            (&home, "skills/optional/SKILL.md", b"---\nname: extra-checks\ndescription: Global extra checks\n---\n"),
            (&cwd, ".cupel/skills/local-extra/SKILL.md", b"---\nname: extra-checks\ndescription: Project extra checks\ndisable: true\n---\n"),
            (&cwd, ".cupel/skills/local-review/SKILL.md", b"---\r\nname: review-pr\r\ndescription: >\r\n  Review for regressions\r\n  and missing tests.\r\n---\r\nProject review body"),
            (&cwd, ".cupel/skills/legacy/SKILL.md", b"---\nname: legacy\ndescription: Legacy skill\ndisable: 'true'\n---\n"),
            (&cwd, ".cupel/skills/broken-format/SKILL.md", b"---\nname: format\ndescription: [invalid\n---\n"),
            (&cwd, ".cupel/skills/unfinished/SKILL.md", b"---\nname: unfinished\ndescription: Unfinished header\n---not-a-fence\n"),
            (&cwd, ".cupel/skills/blank/SKILL.md", b"---\nname: blank\ndescription: '  '\n---\n"),
            (&cwd, "skills/not-a-root/SKILL.md", b"---\nname: not-a-root\ndescription: Not a skill root\n---\n"),
        ];
        for (base, relative_path, content) in fixtures {
            let path = base.join(relative_path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }

        let registry = cupel_core::default_registry();
        let mut ingredients = load(&cwd, Some(home), &registry, Frontend::Tui).await;
        let recorder = crate::session::SessionRecorder::new(None, &cwd, "skills", "mock");
        ingredients.bind_session(&recorder, &cwd);
        assert_eq!(ingredients.skills.len(), 4);
        let prompt = ingredients.system_prompt();
        assert!(
            prompt.contains("Global formatting"),
            "the invalid project override must not hide the home skill"
        );
        assert!(prompt.contains("Project extra checks"));
        assert!(prompt.contains("Legacy skill"));
        assert!(prompt.contains("Review for regressions and missing tests."));
        for excluded in [
            "Global review",
            "Global body",
            "Project review body",
            "Global extra checks",
            "not-a-root",
        ] {
            assert!(
                !prompt.contains(excluded),
                "unexpected in startup prompt: {excluded}"
            );
        }
        assert_eq!(ingredients.warnings.len(), 3, "{:?}", ingredients.warnings);
        for invalid in ["broken-format", "unfinished", "blank"] {
            assert!(
                ingredients
                    .warnings
                    .iter()
                    .any(|warning| warning.contains(invalid))
            );
        }

        let selected = prompt
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|entry| entry["name"] == "review-pr")
            .unwrap();
        let path = selected["path"].as_str().unwrap();
        assert!(Path::new(path).is_absolute());
        let reader = ingredients
            .tools
            .iter()
            .find(|tool| tool.name() == "read")
            .unwrap();
        let result = reader
            .execute(
                "read-skill",
                serde_json::json!({"path": path}),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        assert!(
            matches!(&result.content[0], ToolResultContent::Text(text) if text.text.contains("Project review body"))
        );
        assert_eq!(result.details.unwrap()["skill"], "review-pr");

        let result = reader
            .execute(
                "not-a-skill-load",
                serde_json::json!({"path": "skills/not-a-root/SKILL.md"}),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        assert!(result.details.unwrap().get("skill").is_none());

        for (args, field) in [
            (serde_json::json!({"path": path, "limit": 0}), "limit"),
            (serde_json::json!({"path": path, "offset": 0}), "offset"),
        ] {
            let error = reader
                .execute("not-a-skill-load", args, CancellationToken::new(), None)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("{field} must be at least 1")),
                "{error}"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn binding_preserves_observations_across_reload_but_not_resume() {
        use serde_json::json;
        use tokio_util::sync::CancellationToken;

        let root = std::env::temp_dir().join(format!(
            "cupel-bootstrap-observations-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("file"), "old\n").unwrap();
        let registry = cupel_core::default_registry();
        let mut ingredients =
            load(&root, Some(root.join("home")), &registry, Frontend::Plain).await;
        let recorder = crate::session::SessionRecorder::new(None, &root, "same-session", "mock");
        ingredients.bind_session(&recorder, &root);
        let reader = ingredients
            .tools
            .iter()
            .find(|tool| tool.name() == "read")
            .unwrap();
        let read = reader
            .execute(
                "read",
                json!({"path": "file"}),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        let id = read.details.unwrap()["observation"]
            .as_str()
            .unwrap()
            .to_string();

        ingredients.tools = coding_tools(&root);
        ingredients.bind_session(&recorder, &root);
        let patcher = ingredients
            .tools
            .iter()
            .find(|tool| tool.name() == "apply_patch")
            .unwrap();
        let input = "*** Begin Patch\n*** Update File: file\n@@\n-old\n+new\n*** End Patch";
        patcher
            .execute(
                "patch",
                json!({"input": input, "expectedObservations": [id.clone()]}),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(root.join("file")).unwrap(), "new\n");

        let resumed = crate::session::SessionRecorder::new(None, &root, "same-session", "mock");
        ingredients.bind_session(&resumed, &root);
        let patcher = ingredients
            .tools
            .iter()
            .find(|tool| tool.name() == "apply_patch")
            .unwrap();
        let error = patcher
            .execute(
                "patch",
                json!({"input": input, "expectedObservations": [id]}),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("unavailable or expired"), "{error}");
        assert_eq!(std::fs::read_to_string(root.join("file")).unwrap(), "new\n");
        std::fs::remove_dir_all(root).unwrap();
    }
}
