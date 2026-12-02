use cupel_coding_agent::mcp::{AccountAction, AuthMethod, PluginRow};
use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::text::Line;

use crate::plugins::{Action, label};
use crate::theme::Theme;

const MAX_TOKEN_BYTES: usize = 8192;

pub(super) struct AccountForm {
    id: String,
    endpoint: String,
    input: AccountAction,
}

impl AccountForm {
    pub(super) fn new(row: &PluginRow<'_>, signing_out: bool) -> Self {
        let input = if signing_out {
            AccountAction::SignOut
        } else if row.server.auth() == AuthMethod::OAuth {
            AccountAction::SignIn
        } else {
            AccountAction::SetToken(String::new())
        };
        Self {
            id: row.id.to_owned(),
            endpoint: row.server.url().as_str().to_owned(),
            input,
        }
    }

    pub(super) fn on_event(&mut self, event: &Event) -> Action {
        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press
            && key.code == KeyCode::Enter
            && key.modifiers.is_empty()
        {
            let action = match &mut self.input {
                AccountAction::SignOut => AccountAction::SignOut,
                AccountAction::SignIn => AccountAction::SignIn,
                AccountAction::SetToken(token) if !token.is_empty() => {
                    AccountAction::SetToken(std::mem::take(token))
                }
                AccountAction::SetToken(_) => return Action::KeepOpen,
            };
            return Action::Account {
                id: self.id.clone(),
                action,
            };
        }
        if let AccountAction::SetToken(token) = &mut self.input {
            match event {
                Event::Paste(text)
                    if token.len() + text.len() <= MAX_TOKEN_BYTES
                        && text.bytes().all(|byte| byte.is_ascii_graphic()) =>
                {
                    token.push_str(text);
                }
                Event::Key(key)
                    if key.kind == KeyEventKind::Press
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    match key.code {
                        KeyCode::Backspace => {
                            token.pop();
                        }
                        KeyCode::Char(ch)
                            if ch.is_ascii_graphic() && token.len() < MAX_TOKEN_BYTES =>
                        {
                            token.push(ch);
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        Action::KeepOpen
    }

    pub(super) fn render(&self, lines: &mut Vec<Line<'_>>, theme: &Theme) {
        let action = match self.input {
            AccountAction::SignIn => "Sign in using your browser",
            AccountAction::SetToken(_) => "Set token",
            AccountAction::SignOut => "Sign out in all sessions",
        };
        lines.push(Line::from(format!("{action}: {}", label(&self.id))));
        lines.push(Line::from(format!("Endpoint: {}", self.endpoint)));
        if !matches!(self.input, AccountAction::SignOut) {
            lines.push(Line::from("Only sign in from a trusted workspace. Local commands can access saved credentials on ordinary installations."));
        }
        if let AccountAction::SetToken(token) = &self.input {
            lines.push(Line::styled(
                format!("Token: {}", "•".repeat(token.len().min(32))),
                theme.popup_selected,
            ));
        }
        lines.push(Line::from("Enter confirm · Esc cancel"));
    }
}

#[cfg(test)]
mod tests {
    use cupel_coding_agent::mcp::{AccountStatus, SelectionSource, Server, ServerStatus};
    use ratatui::crossterm::event::KeyEvent;

    use super::*;

    #[test]
    fn token_paste_is_masked_and_only_leaves_the_form_as_an_account_action() {
        let server =
            Server::registration("https://example.invalid/mcp", AuthMethod::Bearer).unwrap();
        let row = PluginRow {
            id: "tracker",
            server: &server,
            enabled: true,
            source: SelectionSource::Session,
            connection: ServerStatus::AuthenticationRequired,
            account: AccountStatus::SignInRequired,
        };
        let mut form = AccountForm::new(&row, false);
        let secret = "synthetic_token";
        assert!(matches!(
            form.on_event(&Event::Paste(secret.into())),
            Action::KeepOpen
        ));
        let mut lines = Vec::new();
        form.render(&mut lines, &crate::theme::CUPEL);
        let screen = lines
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!screen.contains(secret));
        assert!(screen.contains(&"•".repeat(secret.len())));
        let enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(form.on_event(&enter), Action::Account { id, action: AccountAction::SetToken(token) } if id == "tracker" && token == secret)
        );
        assert!(matches!(form.on_event(&enter), Action::KeepOpen));
    }
}
