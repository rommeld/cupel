use std::ffi::OsString;
use std::io::Write as _;
use std::path::Path;

use cupel_coding_agent::mcp::{AuthMethod, Server, register_server, serve_broker};
use cupel_coding_agent::resources;

use crate::AppError;

const USAGE: &str = "usage: cupel mcp add <name> --url <https-url> [--broker | --anonymous | --oauth | --oauth-client-id <id> [--oauth-client-secret <secret>] | --bearer-token-env-var <name>]\n       cupel mcp broker <upstream-registration> <loopback-port> --policy <file.json>";
const HELP: &str = "Register an HTTPS MCP server without connecting or signing in.\nThe default is dynamic OAuth client registration (--oauth). Use --oauth-client-id for a preregistered client.\nUse --anonymous for a server that does not require credentials or --broker for a separately hosted Cupel approval broker.\nA client secret is stored in the Cupel home config.toml. Command-line values may be visible to local processes.\nOpen /plugin to sign in if needed and enable the server.";

pub(crate) async fn run(args: impl Iterator<Item = OsString>) -> Result<(), AppError> {
    let args: Vec<String> = args
        .map(|arg| {
            arg.into_string()
                .map_err(|_invalid| AppError::Arguments("MCP arguments must be valid UTF-8".into()))
        })
        .collect::<Result<_, _>>()?;
    let mut args = args.iter().map(String::as_str);
    let action = args.next();
    if matches!(action, Some("--help" | "-h"))
        || (matches!(action, Some("add" | "broker"))
            && args.clone().any(|arg| matches!(arg, "--help" | "-h")))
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
    let (mut oauth, mut anonymous, mut broker) = (false, false, false);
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
    let next_step = if server.auth() == AuthMethod::OAuth {
        "Sign in and enable it in /plugin."
    } else {
        "Enable it in /plugin."
    };
    register_server(&home()?, name, server)?;
    let _ = writeln!(std::io::stdout(), "Registered {name}. {next_step}");
    Ok(())
}

fn home() -> Result<std::path::PathBuf, AppError> {
    resources::config_home().ok_or_else(|| {
        AppError::Arguments("set CUPEL_HOME or HOME to a Cupel home directory".into())
    })
}
