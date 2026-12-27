use super::permissions;
use cupel_coding_agent::mcp::{
    AuthMethod, PluginChange, PluginEdit, PluginRow, Plugins, Server, SessionOverride, ToolPolicy,
};
use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::text::Line;

use crate::plugins::{Action, label};
use crate::theme::Theme;

const AUTH_METHODS: [AuthMethod; 6] = [
    AuthMethod::None,
    AuthMethod::OAuth,
    AuthMethod::Bearer,
    AuthMethod::XApiKey,
    AuthMethod::AuthorizationApiKey,
    AuthMethod::Broker,
];
const MAX_FIELD_CHARS: usize = 2048;
const SCOPES: [(&str, Option<PluginChange>); 4] = [
    ("Off · save only", None),
    (
        "This session",
        Some(PluginChange::Session(Some(SessionOverride::On))),
    ),
    (
        "This project",
        Some(PluginChange::Project(Some(SessionOverride::On))),
    ),
    ("All projects", Some(PluginChange::Global(true))),
];

pub(super) struct RegistrationFlow {
    id: String,
    original: Option<Server>,
    enabled: bool,
    stage: Stage,
}

enum Stage {
    Draft(Draft),
    Review(Box<Server>, Draft),
    Remove,
}

#[derive(Clone)]
struct Draft {
    target: String,
    transport: Transport,
    policy: ToolPolicy,
    scope: usize,
    field: Field,
}

#[derive(Clone, Copy)]
pub(super) enum Transport {
    Https(AuthMethod),
    Local,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Id,
    Endpoint,
    Auth,
    Access,
    Scope,
}

impl RegistrationFlow {
    pub(super) fn register(transport: Transport, connect: bool) -> Self {
        Self {
            id: String::new(),
            original: None,
            enabled: false,
            stage: Stage::Draft(Draft {
                target: String::new(),
                transport,
                policy: ToolPolicy::ReadOnly,
                scope: usize::from(connect),
                field: Field::Id,
            }),
        }
    }

    pub(super) fn edit(row: &PluginRow<'_>) -> Option<Self> {
        let (target, transport) = if let Some(url) = row.server.url() {
            (url.as_str().to_owned(), Transport::Https(row.server.auth()))
        } else {
            let (command, args) = row.server.stdio()?;
            (
                shlex::try_join(std::iter::once(command).chain(args.iter().map(String::as_str)))
                    .ok()?,
                Transport::Local,
            )
        };
        Some(Self {
            id: row.id.to_owned(),
            original: Some(row.server.clone()),
            enabled: row.enabled,
            stage: Stage::Draft(Draft {
                target,
                transport,
                policy: row
                    .server
                    .permissions()
                    .cloned()
                    .unwrap_or(ToolPolicy::ReadOnly),
                scope: 0,
                field: Field::Endpoint,
            }),
        })
    }

    pub(super) fn remove(row: &PluginRow<'_>) -> Self {
        Self {
            id: row.id.to_owned(),
            original: Some(row.server.clone()),
            enabled: row.enabled,
            stage: Stage::Remove,
        }
    }

    pub(super) fn on_event(&mut self, event: &Event, plugins: &Plugins) -> Result<Action, String> {
        if let Stage::Draft(draft) = &mut self.stage {
            if let Event::Paste(text) = event {
                if let Some(field) = draft.text_field(&mut self.id) {
                    let text = text.trim_end_matches(['\r', '\n']);
                    let remaining = MAX_FIELD_CHARS.saturating_sub(field.chars().count());
                    if text.chars().any(char::is_control) || text.chars().count() > remaining {
                        return Err(format!(
                            "Paste one line, up to {remaining} more characters."
                        ));
                    }
                    field.push_str(text);
                }
                return Ok(Action::KeepOpen);
            }
            let Event::Key(key) = event else {
                return Ok(Action::KeepOpen);
            };
            if key.kind != KeyEventKind::Press {
                return Ok(Action::KeepOpen);
            }
            match key.code {
                KeyCode::Tab => {
                    draft.field = match draft.field {
                        Field::Endpoint if matches!(draft.transport, Transport::Https(_)) => {
                            Field::Auth
                        }
                        Field::Endpoint | Field::Auth if self.original.is_some() => Field::Endpoint,
                        Field::Auth if draft.broker() => Field::Scope,
                        Field::Endpoint | Field::Auth => Field::Access,
                        Field::Access => Field::Scope,
                        Field::Scope => Field::Id,
                        Field::Id => Field::Endpoint,
                    };
                }
                KeyCode::Left | KeyCode::Right if draft.field == Field::Auth => {
                    if let Transport::Https(auth) = &mut draft.transport {
                        let step = if key.code == KeyCode::Left {
                            AUTH_METHODS.len() - 1
                        } else {
                            1
                        };
                        let current = AUTH_METHODS
                            .iter()
                            .position(|method| method == auth)
                            .unwrap_or(0);
                        *auth = AUTH_METHODS[(current + step) % AUTH_METHODS.len()];
                    }
                }
                KeyCode::Left | KeyCode::Right if draft.field == Field::Access => {
                    draft.policy = permissions::cycle(&draft.policy, key.code == KeyCode::Left);
                }
                KeyCode::Left | KeyCode::Right if draft.field == Field::Scope => {
                    let step = if key.code == KeyCode::Left {
                        SCOPES.len() - 1
                    } else {
                        1
                    };
                    draft.scope = (draft.scope + step) % SCOPES.len();
                }
                KeyCode::Char('l')
                    if key.modifiers == KeyModifiers::CONTROL && self.original.is_none() =>
                {
                    draft.transport = match draft.transport {
                        Transport::Https(_) => Transport::Local,
                        Transport::Local => Transport::Https(AuthMethod::OAuth),
                    };
                    draft.target.clear();
                    draft.field = if self.id.is_empty() {
                        Field::Id
                    } else {
                        Field::Endpoint
                    };
                }
                KeyCode::Enter => {
                    if self.original.is_none() {
                        plugins
                            .check_new_id(&self.id)
                            .map_err(|error| error.to_string())?;
                    }
                    let mut server = draft.server()?;
                    if !draft.broker()
                        && self
                            .original
                            .as_ref()
                            .is_none_or(|s| s.permissions().is_some())
                    {
                        server = server
                            .with_permissions(draft.policy.clone())
                            .map_err(|error| error.to_string())?;
                    }
                    self.stage = Stage::Review(Box::new(server), draft.clone());
                }
                _ => {
                    let Some(field) = draft.text_field(&mut self.id) else {
                        return Ok(Action::KeepOpen);
                    };
                    match key.code {
                        KeyCode::Backspace => {
                            field.pop();
                        }
                        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                            field.clear();
                        }
                        KeyCode::Char(ch)
                            if !ch.is_control()
                                && !key
                                    .modifiers
                                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                                && field.chars().count() < MAX_FIELD_CHARS =>
                        {
                            field.push(ch);
                        }
                        _ => {}
                    }
                }
            }
            return Ok(Action::KeepOpen);
        }

        if let Stage::Review(_, draft) = &self.stage
            && matches!(event, Event::Key(key) if key.kind == KeyEventKind::Press && key.code == KeyCode::Backspace)
        {
            self.stage = Stage::Draft(draft.clone());
            return Ok(Action::KeepOpen);
        }
        if !matches!(event, Event::Key(key) if key.kind == KeyEventKind::Press && key.code == KeyCode::Enter && key.modifiers.is_empty())
        {
            return Ok(Action::KeepOpen);
        }
        let change = match &self.stage {
            Stage::Draft(_) => return Ok(Action::KeepOpen),
            Stage::Review(server, _) if self.original.is_some() => {
                PluginEdit::Edit(*server.clone())
            }
            Stage::Review(server, draft) => match SCOPES[draft.scope].1 {
                Some(scope) => PluginEdit::Setup(*server.clone(), scope),
                None => PluginEdit::Register(*server.clone()),
            },
            Stage::Remove => PluginEdit::Remove,
        };
        Ok(Action::Apply {
            id: self.id.clone(),
            change: Box::new(change),
            disables: self.enabled,
        })
    }

    pub(super) fn render(&self, lines: &mut Vec<Line<'_>>, theme: &Theme) {
        let id = label(&self.id);
        match &self.stage {
            Stage::Draft(draft) => {
                lines.push(Line::from(match draft.transport {
                    Transport::Local if self.original.is_some() => "Edit local command",
                    Transport::Local => "Add a local MCP server",
                    Transport::Https(_) if self.original.is_some() => "Edit registration",
                    Transport::Https(_) => "Add an HTTPS MCP server",
                }));
                let mut row = |field, caption: String| {
                    lines.push(Line::styled(
                        caption,
                        if field == draft.field {
                            theme.popup_selected
                        } else {
                            theme.popup_row
                        },
                    ));
                };
                row(Field::Id, format!("ID: {id}"));
                let target = label(&draft.target);
                let help = match draft.transport {
                    Transport::Https(auth) => {
                        row(Field::Endpoint, format!("HTTPS endpoint: {target}"));
                        row(
                            Field::Auth,
                            format!("Authentication: {} (←/→)", auth.as_str()),
                        );
                        match auth {
                            AuthMethod::None => {
                                "For public servers. Choose oauth for browser sign-in."
                            }
                            AuthMethod::OAuth => "Sign in with your browser after saving.",
                            AuthMethod::Broker => "The broker controls tool access.",
                            _ => "Enter a token after saving. Do not enter a key in the URL.",
                        }
                    }
                    Transport::Local => {
                        row(Field::Endpoint, format!("Command: {target}"));
                        "Quote spaces: my-server --folder 'Project Files'. No shell expansion."
                    }
                };
                if self.original.is_none() {
                    if !draft.broker() {
                        row(
                            Field::Access,
                            format!("Access: {} (←/→)", draft.policy.label()),
                        );
                    }
                    row(
                        Field::Scope,
                        format!("Enable for: {} (←/→)", SCOPES[draft.scope].0),
                    );
                }
                lines.push(Line::from(help));
                if matches!(draft.transport, Transport::Local) {
                    lines.push(Line::from(
                        "Arguments are stored in plain text. Do not paste secrets.",
                    ));
                }
                if self.original.is_none() {
                    if !draft.broker() {
                        lines.push(Line::from(permissions::hint(&draft.policy)));
                    }
                    lines.push(Line::from("Ctrl+L switch HTTPS/local (clears target)"));
                }
                lines.push(Line::from(
                    "Tab next field · Ctrl+U clear field · Enter review · Esc cancel",
                ));
            }
            Stage::Review(server, draft) => {
                lines.push(Line::from(format!("Review registration: {id}")));
                if let Some(original) = &self.original {
                    lines.push(binding("Current", original));
                    lines.push(binding("Proposed", server));
                    if server.stdio().is_some() {
                        lines.push(Line::from("Only use commands you trust. Editing an enabled command can run it immediately."));
                    }
                    if original.url() != server.url()
                        || original.auth() != server.auth()
                        || original.stdio() != server.stdio()
                    {
                        lines.push(Line::from(
                            "Changing the binding clears its tool grants and session override.",
                        ));
                    }
                } else {
                    if server.stdio().is_some() {
                        lines.push(Line::from("Only enable commands you trust. Tool limits do not sandbox the process."));
                    }
                    lines.push(binding("New", server));
                    if let Some(policy) = server.permissions() {
                        lines.push(Line::from(format!(
                            "Access: {} · {}",
                            policy.label(),
                            permissions::hint(policy)
                        )));
                        lines.push(Line::from("Read hints are server claims, not a guarantee."));
                    }
                    if draft.scope == 0 {
                        lines.push(Line::from(
                            "New registrations start off. Project settings apply next session.",
                        ));
                    } else {
                        lines.push(Line::from(format!(
                            "Enable for: {} · Connect and discover tools now",
                            SCOPES[draft.scope].0
                        )));
                    }
                }
                lines.push(Line::from("Enter confirm · Backspace edit · Esc cancel"));
            }
            Stage::Remove => {
                lines.push(Line::from(format!("Remove registration: {id}?")));
                if let Some(original) = &self.original {
                    lines.push(binding("Current", original));
                }
                lines.push(Line::from(
                    "Removes its defaults in all projects and stops use in live sessions.",
                ));
                lines.push(Line::from("Enter remove · Esc cancel"));
            }
        }
    }
}

impl Draft {
    fn broker(&self) -> bool {
        matches!(self.transport, Transport::Https(AuthMethod::Broker))
    }

    fn server(&self) -> Result<Server, String> {
        match self.transport {
            Transport::Https(auth) => Server::registration(&self.target, auth),
            Transport::Local => {
                let words = shlex::split(&self.target)
                    .ok_or("Check for an unclosed quote or trailing backslash.")?;
                let mut words = words.into_iter();
                let command = words
                    .next()
                    .ok_or("Enter the local server command and any arguments.")?;
                Server::stdio_registration(command, words.collect())
            }
        }
        .map_err(|error| error.to_string())
    }

    fn text_field<'a>(&'a mut self, id: &'a mut String) -> Option<&'a mut String> {
        match self.field {
            Field::Id => Some(id),
            Field::Endpoint => Some(&mut self.target),
            Field::Auth | Field::Access | Field::Scope => None,
        }
    }
}

fn binding(caption: &str, server: &Server) -> Line<'static> {
    let target = label(&server.display_target());
    if server.stdio().is_some() {
        return Line::from(format!("{caption}: {target} · stdio"));
    }
    Line::from(format!(
        "{caption}: {} · {}",
        target,
        server.auth().as_str()
    ))
}
