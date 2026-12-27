//! Process configuration, session working directories arrive over ACP.

use std::path::PathBuf;

use cupel_coding_agent::startup::ThinkingChoice;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Worker {
    Read,
    Edit,
}

#[derive(Clone, Default)]
pub(crate) struct Config {
    pub model: Option<String>,
    pub thinking: ThinkingChoice,
    pub home: Option<PathBuf>,
    pub worker: Option<Worker>,
    pub freihaendig: bool,
}

pub(crate) const HELP: &str = "usage: cupel-acp [--model <id>] [--thinking off|minimal|low|medium|high|xhigh|max] [--worker read|edit | --freihaendig]\n\nRuns ACP v1 over stdin/stdout. Configure credentials through Cupel's environment\nor home configuration. Session directories come from the ACP client.\nWorker mode omits shell, hooks, and MCP. Run it inside an external sandbox.\n";

pub(crate) fn parse(args: impl Iterator<Item = String>) -> Result<Option<Config>, String> {
    let mut config = Config::default();
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--model" | "-m" => config.model = Some(args.next().ok_or("--model requires a value")?),
            "--freihaendig" => config.freihaendig = true,
            "--thinking" | "-t" => {
                config.thinking = args.next().ok_or("--thinking requires a value")?.parse()?;
            }
            "--worker" => {
                config.worker = Some(match args.next().as_deref() {
                    Some("read") => Worker::Read,
                    Some("edit") => Worker::Edit,
                    _ => return Err("--worker requires read or edit".into()),
                });
            }
            "--help" | "-h" => return Ok(None),
            _ => return Err(format!("unknown argument: {arg}")),
        }
    }
    if config.freihaendig && config.worker.is_some() {
        return Err("--freihaendig cannot be combined with --worker".into());
    }
    config.home = cupel_coding_agent::resources::config_home();
    Ok(Some(config))
}
