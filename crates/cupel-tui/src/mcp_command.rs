use std::ffi::OsString;
use std::io::Write as _;
use std::path::Path;

use cupel_coding_agent::mcp::{AuthMethod, Server, register_server, serve_broker};
use cupel_coding_agent::resources;

use crate::AppError;

const USAGE: &str = "usage: cupel mcp add <name> -- <command> [args...]\n       cupel mcp add <name> --url <https-url> [--all-tools] [--broker | --anonymous | --oauth | --oauth-client-id <id> [--oauth-client-secret <secret>] | --bearer-token-env-var <name>]\n       cupel mcp broker <upstream-registration> <loopback-port> --policy <file.json>\n       cupel mcp event-worker <loopback-port>";
const HELP: &str = "Cupel launches an enabled local MCP command over stdio in a trusted project. The agent can call every tool it provides.\nFor a hosted HTTPS server, --all-tools lets the TUI ask for confirmation before any call outside the approved reads.\nHTTPS authentication defaults to OAuth. Use --oauth-client-id for a preregistered client, --anonymous for public access, or --broker for a Cupel approval broker.\nA client secret is stored in the Cupel home config.toml. Command-line values may be visible to local processes.\nOpen /plugin to sign in if needed and enable the registration.";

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
        || (matches!(action, Some("add" | "broker"))
            && args
                .clone()
                .take_while(|arg| *arg != "--")
                .any(|arg| matches!(arg, "--help" | "-h")))
    {
        let _ = writeln!(std::io::stdout(), "{USAGE}\n\n{HELP}");
        return Ok(());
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
    let server = if args.clone().next() == Some("--") {
        args.next();
        let command = args
            .next()
            .ok_or_else(|| AppError::Arguments("expected an MCP command after --".into()))?;
        Server::stdio_registration(command.to_owned(), args.map(str::to_owned).collect())?
    } else {
        remote_registration(args)?
    };
    let next_step = if server.auth() == AuthMethod::OAuth {
        "Sign in and enable it in /plugin."
    } else {
        "Enable it in /plugin."
    };
    register_server(&home()?, name, server)?;
    let _ = writeln!(std::io::stdout(), "Registered {name}. {next_step}");
    Ok(())
}

fn remote_registration<'a>(mut args: impl Iterator<Item = &'a str>) -> Result<Server, AppError> {
    let (mut oauth, mut anonymous, mut broker, mut all_tools) = (false, false, false, false);
    let (mut url, mut client_id, mut secret, mut bearer) = (None, None, None, None);
    while let Some(flag) = args.next() {
        let slot = match flag {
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
            _ => return Err(AppError::Arguments(USAGE.into())),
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
    let url = url.ok_or_else(|| AppError::Arguments("--url is required".into()))?;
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
    if all_tools {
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
