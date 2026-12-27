use cupel_coding_agent::mcp::{AuthMethod, PluginEdit, PluginRow, Plugins, Server};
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

pub(super) struct RegistrationFlow {
    id: String,
    original: Option<Server>,
    enabled: bool,
    stage: Stage,
}

enum Stage {
    Draft(Draft),
    Review(Server, Draft),
    Remove,
}

#[derive(Clone)]
struct Draft {
    target: String,
    transport: Transport,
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
}

impl RegistrationFlow {
    pub(super) fn register(transport: Transport) -> Self {
        Self {
            id: String::new(),
            original: None,
            enabled: false,
            stage: Stage::Draft(Draft {
                target: String::new(),
                transport,
                field: Field::Id,
            }),
        }
    }

    pub(super) fn edit(row: &PluginRow<'_>) -> Option<Self> {
        let url = row.server.url()?;
        Some(Self {
            id: row.id.to_owned(),
            original: Some(row.server.clone()),
            enabled: row.enabled,
            stage: Stage::Draft(Draft {
                target: url.as_str().to_owned(),
                transport: Transport::Https(row.server.auth()),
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
                        Field::Endpoint if matches!(draft.transport, Transport::Local) => Field::Id,
                        Field::Endpoint => Field::Auth,
                        Field::Auth if self.original.is_none() => Field::Id,
                        Field::Id | Field::Auth => Field::Endpoint,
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
                KeyCode::Enter => {
                    if self.original.is_none() {
                        plugins
                            .check_new_id(&self.id)
                            .map_err(|error| error.to_string())?;
                    }
                    self.stage = Stage::Review(draft.server()?, draft.clone());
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
            Stage::Review(server, _) if self.original.is_some() => PluginEdit::Edit(server.clone()),
            Stage::Review(server, _) => PluginEdit::Register(server.clone()),
            Stage::Remove => PluginEdit::Remove,
        };
        Ok(Action::Apply {
            id: self.id.clone(),
            change,
            disables: self.enabled,
        })
    }

    pub(super) fn render(&self, lines: &mut Vec<Line<'_>>, theme: &Theme) {
        let id = label(&self.id);
        match &self.stage {
            Stage::Draft(draft) => {
                lines.push(Line::from(match draft.transport {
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
                match draft.transport {
                    Transport::Https(auth) => {
                        row(Field::Endpoint, format!("HTTPS endpoint: {target}"));
                        row(
                            Field::Auth,
                            format!("Authentication: {} (←/→)", auth.as_str()),
                        );
                        lines.push(Line::from(match auth {
                            AuthMethod::None => {
                                "For public servers. Choose oauth for browser sign-in."
                            }
                            AuthMethod::OAuth => "Sign in with your browser after saving.",
                            AuthMethod::Broker => "Use a Cupel approval broker.",
                            _ => "Use Set token after saving. Do not enter a key in the URL.",
                        }));
                    }
                    Transport::Local => {
                        row(Field::Endpoint, format!("Command: {target}"));
                        lines.push(Line::from(
                            "Quote arguments with spaces. No shell expansion.",
                        ));
                        lines.push(Line::from("Example: my-server --folder 'Project Files'"));
                        lines.push(Line::from(
                            "Arguments are visible in config.toml. Do not paste secrets.",
                        ));
                    }
                }
                lines.push(Line::from(
                    "Tab next field · Ctrl+U clear field · Enter review · Esc cancel",
                ));
            }
            Stage::Review(server, _) => {
                lines.push(Line::from(format!("Review registration: {id}")));
                if let Some(original) = &self.original {
                    lines.push(binding("Current", original));
                    lines.push(binding("Proposed", server));
                    if original.url() != server.url() || original.auth() != server.auth() {
                        lines.push(Line::from(
                            "Changing the binding clears its tool grants and session override.",
                        ));
                    }
                } else {
                    if server.stdio().is_some() {
                        lines.push(Line::from("Only enable commands you trust. Cupel will run this program and allow all its tools."));
                    }
                    lines.push(binding("New", server));
                    lines.push(Line::from(
                        "New registrations start off. Project settings apply next session.",
                    ));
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
            Field::Auth => None,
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
