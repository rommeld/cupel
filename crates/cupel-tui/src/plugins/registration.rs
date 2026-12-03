use cupel_coding_agent::mcp::{AuthMethod, PluginEdit, PluginEditError, PluginRow, Server};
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
    Review(Server),
    Remove,
}

struct Draft {
    url: String,
    auth: usize,
    field: Field,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Id,
    Endpoint,
    Auth,
}

impl RegistrationFlow {
    pub(super) fn register() -> Self {
        Self {
            id: String::new(),
            original: None,
            enabled: false,
            stage: Stage::Draft(Draft {
                url: String::new(),
                auth: 0,
                field: Field::Id,
            }),
        }
    }

    pub(super) fn edit(row: &PluginRow<'_>) -> Option<Self> {
        let url = row.server.url()?;
        let auth = AUTH_METHODS
            .iter()
            .position(|method| *method == row.server.auth())
            .unwrap_or(0);
        Some(Self {
            id: row.id.to_owned(),
            original: Some(row.server.clone()),
            enabled: row.enabled,
            stage: Stage::Draft(Draft {
                url: url.as_str().to_owned(),
                auth,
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

    pub(super) fn on_event(&mut self, event: &Event) -> Result<Action, PluginEditError> {
        if let Stage::Draft(draft) = &mut self.stage {
            if let Event::Paste(text) = event {
                if let Some(field) = draft.text_field(&mut self.id) {
                    let remaining = MAX_FIELD_CHARS.saturating_sub(field.chars().count());
                    field.extend(text.chars().filter(|ch| !ch.is_control()).take(remaining));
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
                        Field::Endpoint => Field::Auth,
                        Field::Auth if self.original.is_none() => Field::Id,
                        Field::Id | Field::Auth => Field::Endpoint,
                    };
                }
                KeyCode::Left if draft.field == Field::Auth => {
                    draft.auth = (draft.auth + AUTH_METHODS.len() - 1) % AUTH_METHODS.len();
                }
                KeyCode::Right if draft.field == Field::Auth => {
                    draft.auth = (draft.auth + 1) % AUTH_METHODS.len();
                }
                KeyCode::Enter => {
                    self.stage =
                        Stage::Review(Server::registration(&draft.url, AUTH_METHODS[draft.auth])?);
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

        if !matches!(event, Event::Key(key) if key.kind == KeyEventKind::Press && key.code == KeyCode::Enter && key.modifiers.is_empty())
        {
            return Ok(Action::KeepOpen);
        }
        let change = match &self.stage {
            Stage::Draft(_) => return Ok(Action::KeepOpen),
            Stage::Review(server) if self.original.is_some() => PluginEdit::Edit(server.clone()),
            Stage::Review(server) => PluginEdit::Register(server.clone()),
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
                lines.push(Line::from(if self.original.is_some() {
                    "Edit registration"
                } else {
                    "Register a plugin"
                }));
                for (field, caption) in [
                    (Field::Id, format!("ID: {id}")),
                    (
                        Field::Endpoint,
                        format!("HTTPS endpoint: {}", label(&draft.url)),
                    ),
                    (
                        Field::Auth,
                        format!(
                            "Authentication: {} (←/→)",
                            AUTH_METHODS[draft.auth].as_str()
                        ),
                    ),
                ] {
                    lines.push(Line::styled(
                        caption,
                        if field == draft.field {
                            theme.popup_selected
                        } else {
                            theme.popup_row
                        },
                    ));
                }
                lines.push(Line::from(
                    "Tab next field · Ctrl+U clear field · Enter review · Esc cancel",
                ));
                if self.original.is_none() {
                    lines.push(Line::from(
                        "For a local command, run cupel mcp add <name> -- <command> [args...]",
                    ));
                }
            }
            Stage::Review(server) => {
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
                    lines.push(binding("New", server));
                    lines.push(Line::from("New registrations start off."));
                }
                lines.push(Line::from("Enter confirm · Esc cancel"));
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
    fn text_field<'a>(&'a mut self, id: &'a mut String) -> Option<&'a mut String> {
        match self.field {
            Field::Id => Some(id),
            Field::Endpoint => Some(&mut self.url),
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
