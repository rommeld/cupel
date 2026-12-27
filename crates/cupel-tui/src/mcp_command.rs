use std::ffi::OsString;
use std::io::Write as _;
use std::path::Path;

use cupel_coding_agent::mcp::{
    AuthMethod, Registry, Server, ToolPolicy, register_server, serve_broker,
};
use cupel_coding_agent::resources;

use crate::AppError;

const USAGE: &str = "usage: cupel mcp [list]
       cupel mcp add <name> [--url] <https-url> [options]
       cupel mcp add <name> [preset] -- <command> [args...]
       cupel mcp broker <upstream-registration> <loopback-port> --policy <file.json>
       cupel mcp event-worker <loopback-port>";
const HELP: &str = "Examples:
  cupel mcp add tracker https://example.com/mcp --read-write
  cupel mcp add docs https://example.com/docs --anonymous --read-only
  cupel mcp add local --custom -- my-server --stdio

Permission presets (choose one, not for brokers):
  --read-only                   Only tools the server declares read-only
  --read-write                  Ask before each write or unclassified call
  --custom                      Block all until selected in /mcp permissions <name>
Presets require interactive approval for new calls. Read hints are not guarantees.

HTTPS options:
  --oauth                       Sign in with OAuth (default)
  --oauth-client-id <id>        Use a preregistered OAuth client
  --oauth-client-secret <key>   Stored in config.toml; command lines may be visible to others
  --anonymous                   Connect without credentials
  --bearer-token-env-var <name> Read the token from an environment variable
  --broker                      Use a Cupel approval broker
  --all-tools                   Ask before calls outside approved reads (not for brokers)

Adding a server does not connect to it. Open /mcp in Cupel to sign in and enable it.
For guided setup and automatic discovery, use /mcp add inside Cupel.
Only enable local commands you trust. Without a preset all local tools can run.
Use cupel mcp list to check project defaults without connecting.";

pub(crate) async fn run(args: impl Iterator<Item = OsString>) -> Result<(), AppError> {
    let args: Vec<String> = args
        .map(|arg| {
            arg.into_string()
                .map_err(|_invalid| AppError::Arguments("MCP arguments must be valid UTF-8".into()))
        })
        .collect::<Result<_, _>>()?;
    let mut args = args.iter().map(String::as_str);
    let action = args.next();
    if action == Some("event-worker") {
        let usage = "usage: cupel mcp event-worker <loopback-port>";
        if matches!(args.clone().next(), Some("-h" | "--help")) {
            let _ = writeln!(std::io::stdout(), "{usage}");
            return Ok(());
        }
        let port = args
            .next()
            .and_then(|s| s.parse().ok())
            .filter(|_| args.next().is_none())
            .ok_or_else(|| AppError::Arguments(usage.into()))?;
        let project = std::env::current_dir().map_err(AppError::CurrentDirectory)?;
        // The MCP subcommands run before normal TUI tracing is configured. Do not
        // enable provider or HTTP diagnostics in the unattended service log.
        tracing_subscriber::fmt()
            .with_env_filter("cupel_coding_agent::mcp::session::event_service=info")
            .with_writer(std::io::stderr)
            .try_init()
            .map_err(|_subscriber| {
                AppError::Session("cannot initialize event worker logging".into())
            })?;
        return cupel_coding_agent::mcp::serve_events(&home()?, &project, port)
            .await
            .map_err(|error| AppError::Session(error.to_string()));
    }
    if matches!(action, Some("--help" | "-h"))
        || (matches!(action, Some("list" | "add" | "broker"))
            && args
                .clone()
                .take_while(|arg| *arg != "--")
                .any(|arg| matches!(arg, "--help" | "-h")))
    {
        let _ = writeln!(std::io::stdout(), "{USAGE}\n\n{HELP}");
        return Ok(());
    }
    if matches!(action, None | Some("list")) && args.clone().next().is_none() {
        return list();
    }
    if action == Some("broker") {
        let (Some(id), Some(port), Some("--policy"), Some(policy), None) = (
            args.next(),
            args.next(),
            args.next(),
            args.next(),
            args.next(),
        ) else {
            return Err(AppError::Arguments(USAGE.into()));
        };
        let port = port
            .parse()
            .map_err(|_port| AppError::Arguments(USAGE.into()))?;
        return serve_broker(&home()?, id, port, Path::new(policy))
            .await
            .map_err(AppError::Broker);
    }
    if action != Some("add") {
        return Err(AppError::Arguments(USAGE.into()));
    }
    let name = args
        .next()
        .filter(|name| !name.starts_with('-'))
        .ok_or_else(|| AppError::Arguments(USAGE.into()))?;
    let server = registration(args)?;
    let next_step = if server.auth() == AuthMethod::OAuth {
        "Sign in, then choose Session → On to try it."
    } else {
        "Choose Session → On to try it."
    };
    register_server(&home()?, name, server)?;
    let _ = writeln!(
        std::io::stdout(),
        "Registered {name}. Open /mcp {name} in Cupel. {next_step} Ctrl+P shows tools and permissions."
    );
    Ok(())
}

fn list() -> Result<(), AppError> {
    let registry =
        Registry::load(Some(&home()?)).map_err(cupel_coding_agent::mcp::PluginEditError::from)?;
    let project = std::env::current_dir().map_err(AppError::CurrentDirectory)?;
    let rows = registry
        .defaults_for_project(&project)
        .map_err(|error| AppError::Session(error.to_string()))?;
    let mut out = std::io::stdout().lock();
    if rows.is_empty() {
        let _ = writeln!(
            out,
            "No MCP servers registered. Open /mcp in Cupel or run cupel mcp add --help."
        );
        return Ok(());
    }
    let _ = writeln!(
        out,
        "MCP defaults for this directory (not live connections):"
    );
    for row in rows {
        // Local arguments and URLs may contain sensitive values.
        let transport = if row.server.stdio().is_some() {
            "local command"
        } else {
            "HTTPS"
        };
        let state = if row.enabled { "On" } else { "Off" };
        let _ = writeln!(
            out,
            "  {state:<3}  {} · {transport} · auth: {} · {}",
            row.id.escape_debug(),
            row.server.auth().as_str(),
            row.server
                .permissions()
                .map_or("no preset", ToolPolicy::label)
        );
    }
    let _ = writeln!(
        out,
        "Open /mcp in Cupel to sign in, enable servers or change defaults."
    );
    Ok(())
}

fn registration<'a>(args: impl Iterator<Item = &'a str>) -> Result<Server, AppError> {
    let mut policy = None;
    let (mut oauth, mut anonymous, mut broker, mut all_tools) = (false, false, false, false);
    let mut args = args.peekable();
    let mut url = args.next_if(|arg| arg.contains("://") && !arg.starts_with('-'));
    let (mut client_id, mut secret, mut bearer) = (None, None, None);
    while let Some(flag) = args.next() {
        let slot = match flag {
            "--read-only" | "--read-write" | "--custom" => {
                if policy.is_some() {
                    return Err(AppError::Arguments("choose one permission preset".into()));
                }
                policy = Some(match flag {
                    "--read-only" => ToolPolicy::ReadOnly,
                    "--read-write" => ToolPolicy::ReadWrite,
                    _ => ToolPolicy::Custom(std::collections::BTreeSet::new()),
                });
                continue;
            }
            "--" => {
                if url.is_some() || client_id.is_some() || secret.is_some() || bearer.is_some()
                    || oauth || anonymous || broker || all_tools {
                    return Err(AppError::Arguments("HTTPS options cannot be used with a local command".into()));
                }
                let command = args.next().ok_or_else(|| AppError::Arguments("expected an MCP command after --".into()))?;
                let server = Server::stdio_registration(command.to_owned(), args.map(str::to_owned).collect())?;
                return match policy {
                    Some(preset) => Ok(server.with_permissions(preset)?),
                    None => Ok(server),
                };
            }
            "--url" => &mut url,
            "--oauth-client-id" => &mut client_id,
            "--oauth-client-secret" => &mut secret,
            "--bearer-token-env-var" => &mut bearer,
            "--oauth" if !oauth => {
                oauth = true;
                continue;
            }
            "--anonymous" if !anonymous => {
                anonymous = true;
                continue;
            }
            "--broker" if !broker => {
                broker = true;
                continue;
            }
            "--all-tools" if !all_tools => {
                all_tools = true;
                continue;
            }
            "--oauth" | "--anonymous" | "--broker" | "--all-tools" => {
                return Err(AppError::Arguments(format!("repeated option: {flag}")));
            }
            _ => return Err(AppError::Arguments(
                "Expected an HTTPS URL or option. Use -- before a local command. See cupel mcp add --help.".into(),
            )),
        };
        if slot.is_some() {
            return Err(AppError::Arguments(format!("repeated option: {flag}")));
        }
        *slot = Some(
            args.next()
                .filter(|value| !value.trim().is_empty() && !value.starts_with("--"))
                .ok_or_else(|| AppError::Arguments(format!("{flag} requires a value")))?,
        );
    }
    let url = url.ok_or_else(|| {
        AppError::Arguments(
            "Provide an HTTPS URL or use -- before a local command. See cupel mcp add --help."
                .into(),
        )
    })?;
    if secret.is_some() && client_id.is_none() {
        return Err(AppError::Arguments(
            "--oauth-client-secret requires --oauth-client-id".into(),
        ));
    }
    if broker && (anonymous || bearer.is_some() || client_id.is_some() || oauth) {
        return Err(AppError::Arguments(
            "--broker cannot be combined with authentication options".into(),
        ));
    }
    let server = match (anonymous, bearer, client_id, oauth) {
        (false, None, None, false) if broker => Server::registration(url, AuthMethod::Broker)?,
        (true, None, None, false) => Server::registration(url, AuthMethod::None)?,
        (true, _, _, _) => {
            return Err(AppError::Arguments(
                "--anonymous cannot be combined with OAuth or bearer token options".into(),
            ));
        }
        (false, None, Some(id), _) => {
            Server::oauth_registration(url, id.to_owned(), secret.map(str::to_owned))?
        }
        (false, None, None, _) => Server::registration(url, AuthMethod::OAuth)?,
        (false, Some(variable), None, false) => {
            Server::bearer_registration(url, variable.to_owned())?
        }
        (false, Some(_), _, _) => {
            return Err(AppError::Arguments(
                "OAuth and bearer token options cannot be combined".into(),
            ));
        }
    };
    if let Some(preset) = policy {
        if all_tools {
            return Err(AppError::Arguments(
                "choose a preset or --all-tools, not both".into(),
            ));
        }
        Ok(server.with_permissions(preset)?)
    } else if all_tools {
        Ok(server.with_all_tools()?)
    } else {
        Ok(server)
    }
}

fn home() -> Result<std::path::PathBuf, AppError> {
    resources::config_home().ok_or_else(|| {
        AppError::Arguments("set CUPEL_HOME or HOME to a Cupel home directory".into())
    })
}
