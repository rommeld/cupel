use cupel_coding_agent::mcp::{
    AccountAction, AccountStatus, AuthMethod, PluginChange, PluginEdit, PluginRow, PluginView,
    Plugins, SelectionSource,
};
use cupel_coding_agent::mcp::{ReadGrant, ServerStatus, SessionOverride, WriteGrant};
use ratatui::Frame;
use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};

use crate::theme::Theme;

mod permissions;
mod registration;
use permissions::Permissions;
use registration::{RegistrationFlow, Transport};
mod account;
use account::AccountForm;
mod events;
pub(crate) use events::EventLoad;
use events::{EventBrowser, SavedSubscriptions};

const CHOICES: [(&str, PluginChange); 8] = [
    ("Session → Inherit", PluginChange::Session(None)),
    (
        "Session → On",
        PluginChange::Session(Some(SessionOverride::On)),
    ),
    (
        "Session → Off",
        PluginChange::Session(Some(SessionOverride::Off)),
    ),
    (
        "Default → This project → Inherit",
        PluginChange::Project(None),
    ),
    (
        "Default → This project → On",
        PluginChange::Project(Some(SessionOverride::On)),
    ),
    (
        "Default → This project → Off",
        PluginChange::Project(Some(SessionOverride::Off)),
    ),
    ("Default → All projects → On", PluginChange::Global(true)),
    ("Default → All projects → Off", PluginChange::Global(false)),
];

#[derive(Default)]
pub(crate) struct Popup {
    query: String,
    selected: usize,
    choice: Option<(String, usize)>,
    registration: Option<RegistrationFlow>,
    permissions: Option<Permissions>,
    account: Option<AccountForm>,
    grants: Option<GrantList>,
    events: Option<EventBrowser>,
    subscriptions: Option<SavedSubscriptions>,
    error: Option<String>,
}

struct GrantList {
    entries: Vec<Approval>,
    selected: usize,
}

enum Approval {
    Read(ReadGrant),
    Write(WriteGrant),
}

pub(crate) enum Action {
    KeepOpen,
    Close,
    Apply {
        id: String,
        change: Box<PluginEdit>,
        disables: bool,
    },
    Account {
        id: String,
        action: AccountAction,
    },
}

enum MenuAction {
    Select(PluginChange),
    Edit,
    Remove,
    SignIn,
    SignOut,
    Events,
    Permissions,
}

fn account_action(row: &PluginRow<'_>, plugins: &Plugins) -> Option<&'static str> {
    if !plugins.can_manage_accounts() || !row.server.has_managed_account() {
        return None;
    }
    Some(if row.server.auth() == AuthMethod::OAuth {
        "Sign in"
    } else {
        "Set token"
    })
}

fn actions(
    row: &PluginRow<'_>,
    plugins: &Plugins,
) -> impl Iterator<Item = (&'static str, MenuAction)> {
    CHOICES
        .iter()
        .map(|(name, change)| (*name, MenuAction::Select(*change)))
        .chain(
            row.server
                .url()
                .map(|_| ("Edit registration", MenuAction::Edit)),
        )
        .chain([("Remove registration", MenuAction::Remove)])
        .chain(
            plugins
                .event_servers()
                .iter()
                .any(|id| id == row.id)
                .then_some(("Browse event types", MenuAction::Events)),
        )
        .chain(
            account_action(row, plugins)
                .map(|account| {
                    [
                        (account, MenuAction::SignIn),
                        ("Sign out", MenuAction::SignOut),
                    ]
                })
                .into_iter()
                .flatten(),
        )
        .chain([("Tools & permissions", MenuAction::Permissions)])
        .chain(
            row.server
                .stdio()
                .map(|_| ("Edit command", MenuAction::Edit)),
        )
}

impl Popup {
    pub(crate) fn command(args: &str, plugins: &Plugins) -> Self {
        if matches!(args, "add" | "add-local") {
            let transport = if args == "add" {
                Transport::Https(AuthMethod::OAuth)
            } else {
                Transport::Local
            };
            return Self {
                registration: Some(RegistrationFlow::register(transport, true)),
                ..Self::default()
            };
        }
        if let Some(id) = args.strip_prefix("permissions ") {
            return Self::tools(id.trim(), plugins, false);
        }
        Self::search(args)
    }

    pub(crate) fn tools(id: &str, plugins: &Plugins, sign_in: bool) -> Self {
        let mut popup = Self::search(id);
        if let Some(row) = plugins.rows().find(|row| row.id == id) {
            if sign_in
                && matches!(row.connection, ServerStatus::AuthenticationRequired)
                && account_action(&row, plugins).is_some()
            {
                popup.account = Some(AccountForm::new(&row, false));
            } else {
                popup.permissions = Some(Permissions::open(&row, plugins));
            }
        } else {
            popup.error("Server not found. Check the ID or reload.".into());
        }
        popup
    }

    pub(crate) fn search(query: &str) -> Self {
        Self {
            query: label(query).chars().take(256).collect(),
            ..Self::default()
        }
    }

    pub(crate) fn error(&mut self, error: String) {
        self.error = Some(error);
    }

    pub(crate) async fn next_event(&mut self) -> EventLoad {
        match &mut self.events {
            Some(events) => events.next_event().await,
            None => std::future::pending().await,
        }
    }

    pub(crate) fn finish_event_load(&mut self, result: EventLoad) {
        if let Some(events) = &mut self.events {
            events.finish(result);
        }
    }

    fn matching<'a>(&self, rows: impl Iterator<Item = PluginRow<'a>>) -> Vec<PluginRow<'a>> {
        let query = self.query.to_lowercase();
        let mut matches: Vec<_> = rows
            .filter(|row| {
                row.id.to_lowercase().contains(&query)
                    || row.server.display_target().to_lowercase().contains(&query)
            })
            .collect();
        // `/mcp <id>` should highlight that server, not an earlier URL match.
        if let Some(exact) = matches.iter().position(|row| row.id == self.query) {
            matches[..=exact].rotate_right(1);
        }
        matches
    }

    pub(crate) fn on_event(&mut self, event: &Event, plugins: &Plugins) -> Action {
        if let Some(permissions) = &mut self.permissions {
            let action = permissions.on_event(event);
            if matches!(action, Action::Close) {
                self.permissions = None;
                self.error = None;
                return Action::KeepOpen;
            }
            return action;
        }
        if let Some(subscriptions) = &mut self.subscriptions {
            if !subscriptions.on_event(event, plugins) {
                self.subscriptions = None;
            }
            return Action::KeepOpen;
        }
        if let Some(events) = &mut self.events {
            if !events.on_event(event, plugins) {
                self.events = None;
            }
            return Action::KeepOpen;
        }
        if let Some(grants) = &mut self.grants {
            if let Event::Key(key) = event
                && key.kind == KeyEventKind::Press
            {
                self.error = None;
                match key.code {
                    KeyCode::Esc => self.grants = None,
                    KeyCode::Up => grants.selected = grants.selected.saturating_sub(1),
                    KeyCode::Down => {
                        grants.selected =
                            (grants.selected + 1).min(grants.entries.len().saturating_sub(1));
                    }
                    KeyCode::Delete => {
                        if let Some(grant) = grants.entries.get(grants.selected) {
                            let revoked = match grant {
                                Approval::Read(read) => plugins.revoke_read_grant(read),
                                Approval::Write(write) => plugins.revoke_write_grant(write),
                            };
                            match revoked {
                                Ok(()) => {
                                    grants.entries.remove(grants.selected);
                                    grants.selected =
                                        grants.selected.min(grants.entries.len().saturating_sub(1));
                                }
                                Err(error) => self.error = Some(error.to_string()),
                            }
                        }
                    }
                    _ => {}
                }
            }
            return Action::KeepOpen;
        }
        if let Some(account) = &mut self.account {
            if matches!(event, Event::Key(key) if key.kind == KeyEventKind::Press && key.code == KeyCode::Esc)
            {
                self.account = None;
                return Action::KeepOpen;
            }
            return account.on_event(event);
        }
        if let Some(registration) = &mut self.registration {
            self.error = None;
            if matches!(event, Event::Key(key) if key.kind == KeyEventKind::Press && key.code == KeyCode::Esc)
            {
                self.registration = None;
                return Action::KeepOpen;
            }
            return match registration.on_event(event, plugins) {
                Ok(action) => action,
                Err(error) => {
                    self.error(error);
                    Action::KeepOpen
                }
            };
        }
        if let Event::Paste(text) = event {
            if self.choice.is_none() {
                self.query
                    .extend(text.chars().filter(|ch| !ch.is_control()).take(256));
                self.selected = 0;
            }
            return Action::KeepOpen;
        }
        let Event::Key(key) = event else {
            return Action::KeepOpen;
        };
        if key.kind != KeyEventKind::Press {
            return Action::KeepOpen;
        }
        self.error = None;
        if let Some((id, choice)) = &mut self.choice {
            match key.code {
                KeyCode::Esc => self.choice = None,
                KeyCode::Up => *choice = choice.saturating_sub(1),
                KeyCode::Down => {
                    if let Some(row) = plugins.rows().find(|row| row.id == id) {
                        *choice = (*choice + 1).min(actions(&row, plugins).count() - 1);
                    }
                }
                KeyCode::Enter => {
                    if let Some(row) = plugins.rows().find(|row| row.id == id)
                        && let Some((_, action)) = actions(&row, plugins).nth(*choice)
                    {
                        match action {
                            MenuAction::Select(change) => {
                                if let Some((enabled, _)) = plugins.preview(id, change) {
                                    return Action::Apply {
                                        id: row.id.to_owned(),
                                        change: Box::new(PluginEdit::Selection(change)),
                                        disables: row.enabled && !enabled,
                                    };
                                }
                            }
                            MenuAction::Permissions => {
                                self.permissions = Some(Permissions::open(&row, plugins));
                                return Action::KeepOpen;
                            }
                            MenuAction::Edit => {
                                self.registration = RegistrationFlow::edit(&row);
                                return Action::KeepOpen;
                            }
                            MenuAction::Remove => {
                                self.registration = Some(RegistrationFlow::remove(&row));
                                return Action::KeepOpen;
                            }
                            MenuAction::Events => {
                                self.events = Some(EventBrowser::open(&row, plugins));
                                return Action::KeepOpen;
                            }
                            MenuAction::SignIn | MenuAction::SignOut => {
                                self.account = Some(AccountForm::new(
                                    &row,
                                    matches!(action, MenuAction::SignOut),
                                ));
                                return Action::KeepOpen;
                            }
                        }
                    }
                    self.choice = None;
                }
                _ => {}
            }
        } else {
            match key.code {
                KeyCode::Esc => return Action::Close,
                KeyCode::Char('r') if key.modifiers == KeyModifiers::CONTROL => {
                    self.registration = Some(RegistrationFlow::register(
                        Transport::Https(AuthMethod::None),
                        false,
                    ));
                }
                KeyCode::Char('l') if key.modifiers == KeyModifiers::CONTROL => {
                    self.registration = Some(RegistrationFlow::register(Transport::Local, false));
                }
                KeyCode::Char('p') if key.modifiers == KeyModifiers::CONTROL => {
                    if let Some(row) = self.matching(plugins.rows()).get(self.selected) {
                        self.permissions = Some(Permissions::open(row, plugins));
                    }
                }
                KeyCode::Char('a') if key.modifiers == KeyModifiers::CONTROL => {
                    if let Some(row) = self.matching(plugins.rows()).get(self.selected)
                        && account_action(row, plugins).is_some()
                    {
                        self.account = Some(AccountForm::new(row, false));
                    }
                }
                KeyCode::Char('e') if key.modifiers == KeyModifiers::CONTROL => {
                    self.subscriptions = Some(SavedSubscriptions::open(plugins));
                }
                KeyCode::Char('g') if key.modifiers == KeyModifiers::CONTROL => {
                    let mut entries = Vec::new();
                    match plugins.read_grants() {
                        Ok(reads) => entries.extend(reads.into_iter().map(Approval::Read)),
                        Err(error) => self.error = Some(error.to_string()),
                    }
                    match plugins.write_grants() {
                        Ok(writes) => entries.extend(writes.into_iter().map(Approval::Write)),
                        Err(error) => self.error = Some(error.to_string()),
                    }
                    self.grants = Some(GrantList {
                        entries,
                        selected: 0,
                    });
                }
                KeyCode::Up => self.selected = self.selected.saturating_sub(1),
                KeyCode::Down => {
                    let count = self.matching(plugins.rows()).len();
                    self.selected = (self.selected + 1).min(count.saturating_sub(1));
                }
                KeyCode::Backspace => {
                    self.query.pop();
                    self.selected = 0;
                }
                KeyCode::Char(ch)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.query.push(ch);
                    self.selected = 0;
                }
                KeyCode::Enter => {
                    let rows = self.matching(plugins.rows());
                    self.selected = self.selected.min(rows.len().saturating_sub(1));
                    if let Some(row) = rows.get(self.selected) {
                        self.choice = Some((row.id.to_owned(), 0));
                    } else if self.query.is_empty() {
                        self.registration = Some(RegistrationFlow::register(
                            Transport::Https(AuthMethod::OAuth),
                            true,
                        ));
                    }
                }
                _ => {}
            }
        }
        Action::KeepOpen
    }

    pub(crate) fn render(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: &Theme,
        plugins: &Plugins,
        view: &PluginView<'_>,
    ) {
        let area = area.inner(ratatui::layout::Margin::new(2, 1));
        let block = Block::bordered().title(" MCP plugins ").style(theme.popup);
        let inner = block.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(block, area);
        if let Some(lines) = self
            .events
            .as_ref()
            .and_then(|events| events.review_lines(inner))
            .or_else(|| self.subscriptions.as_ref()?.review_lines(inner))
        {
            frame.render_widget(Paragraph::new(lines).style(theme.popup), inner);
            return;
        }
        let project = plugins.project().map_or_else(
            || "(unavailable)".into(),
            |path| label(&path.to_string_lossy()),
        );
        let rows = self.matching(view.rows());
        let mut lines = vec![Line::from(format!("Project: {project}"))];
        if let Some(permissions) = &self.permissions {
            permissions.render(&mut lines, inner.height, theme);
        } else if let Some(account) = &self.account {
            account.render(&mut lines, theme);
        } else if let Some(registration) = &self.registration {
            registration.render(&mut lines, theme);
        } else if let Some(events) = &self.events {
            events.render(&mut lines, inner, theme);
        } else if let Some(subscriptions) = &self.subscriptions {
            subscriptions.render(&mut lines, inner, theme);
        } else if let Some(grants) = &self.grants {
            lines.push(Line::from("Remembered approvals"));
            lines.push(Line::from(
                "↑/↓ select · Delete revoke all versions · Esc back",
            ));
            if grants.entries.is_empty() && self.error.is_none() {
                lines.push(Line::from("No remembered approvals in this project."));
            }
            let window = usize::from(inner.height.saturating_sub(4) / 2).max(1);
            let start = grants.selected.saturating_sub(window - 1);
            for (index, grant) in grants.entries.iter().enumerate().skip(start).take(window) {
                let style = if index == grants.selected {
                    theme.popup_selected
                } else {
                    theme.popup_row
                };
                let (kind, (registration, endpoint, tool)) = match grant {
                    Approval::Read(read) if read.configured() => {
                        ("Read + allow_read", read.target())
                    }
                    Approval::Read(read) => ("Read", read.target()),
                    Approval::Write(write) => ("Write", write.target()),
                };
                lines.push(Line::styled(
                    format!("{kind} · {} · {}", label(registration), label(tool)),
                    style,
                ));
                lines.push(Line::styled(format!("  {}", label(endpoint)), style));
            }
        } else if let Some((id, choice)) = &self.choice {
            if let Some(row) = rows.iter().find(|row| row.id == id) {
                render_change(&mut lines, row, *choice, plugins, inner, theme);
            } else {
                lines.push(Line::from(
                    "Registration changed. Press Esc to return to the list.",
                ));
            }
        } else {
            lines.push(Line::from(format!("Search: {}", label(&self.query))));
            lines.push(Line::from(
                "Ctrl+R add HTTPS · Ctrl+L add local · Ctrl+G approvals · Ctrl+E events",
            ));
            if !rows.is_empty() {
                let selected = self.selected.min(rows.len() - 1);
                let account = account_action(&rows[selected], plugins)
                    .map(|action| format!(" · Ctrl+A {action}"))
                    .unwrap_or_default();
                lines.push(Line::from(format!(
                    "↑/↓ select · Enter actions · Ctrl+P tools{account} · Esc close"
                )));
                let window = usize::from(inner.height.saturating_sub(5) / 2).max(1);
                let start = selected.saturating_sub(window - 1);
                for (index, item) in rows.iter().enumerate().skip(start).take(window) {
                    let style = if index == selected {
                        theme.popup_selected
                    } else {
                        theme.popup_row
                    };
                    lines.push(Line::styled(row_label(item), style));
                    lines.push(Line::styled(
                        format!("  {}", label(&item.server.display_target())),
                        style,
                    ));
                }
            } else {
                lines.push(Line::from(if self.query.is_empty() {
                    "No servers yet. Enter guided setup (/mcp add) · Esc close"
                } else {
                    "No matching servers. Backspace to change the search · Esc close"
                }));
            }
        }
        if let Some(error) = &self.error {
            lines.insert(1, Line::from(error.as_str()).style(theme.error));
        }
        frame.render_widget(
            Paragraph::new(lines)
                .style(theme.popup)
                .wrap(Wrap { trim: false }),
            inner,
        );
    }
}

fn render_change(
    lines: &mut Vec<Line<'_>>,
    row: &PluginRow<'_>,
    choice: usize,
    plugins: &Plugins,
    inner: Rect,
    theme: &Theme,
) {
    lines.push(Line::from(row_label(row)));
    let target = label(&row.server.display_target());
    if row.server.stdio().is_some() {
        lines.push(Line::from(format!("Local command: {target}")));
    } else {
        lines.push(Line::from(format!("Endpoint: {target}")));
    }
    lines.push(Line::from(plugins.write_status(row)));
    if let Some((_, change)) = CHOICES.get(choice)
        && let Some((enabled, source)) = plugins.preview(row.id, *change)
    {
        lines.push(Line::from(format!(
            "After applying: {}",
            selection_label(enabled, source)
        )));
    }
    lines.push(Line::from("↑/↓ choose · Enter select · Esc back"));
    let window = usize::from(inner.height.saturating_sub(8)).max(1);
    let start = choice.saturating_sub(window - 1);
    for (index, (label, _)) in actions(row, plugins).enumerate().skip(start).take(window) {
        lines.push(Line::from(label).style(if index == choice {
            theme.popup_selected
        } else {
            theme.popup_row
        }));
    }
}

fn row_label(row: &PluginRow<'_>) -> String {
    let connection = match row.connection {
        ServerStatus::Ready { tool_count, .. } => format!("Connected · {tool_count} tools"),
        ServerStatus::Disabled => "Not connected".into(),
        ServerStatus::Unavailable => "Unavailable".into(),
        ServerStatus::AuthenticationRequired => "Blocked".into(),
    };
    let account = match row.account {
        _ if row.server.stdio().is_some() => "Local process",
        AccountStatus::Anonymous => "Anonymous",
        AccountStatus::SignedIn => "Signed in",
        AccountStatus::SignInRequired => "Sign-in required",
        AccountStatus::Environment => "Environment token",
        AccountStatus::Broker => "Policy broker",
    };
    format!(
        "{} · {} · {connection} · {account}",
        label(row.id),
        selection_label(row.enabled, row.source)
    )
}

pub(crate) fn label(id: &str) -> String {
    crate::terminal_text::sanitize(id)
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
                ' '
            } else {
                ch
            }
        })
        .collect()
}

fn selection_label(enabled: bool, source: SelectionSource) -> String {
    let source = match source {
        SelectionSource::Session => "Session",
        SelectionSource::Project => "Project default",
        SelectionSource::ProjectSettings => "Project settings",
        SelectionSource::Global => "Global default",
        SelectionSource::DefaultOff => "No default",
    };
    format!("{} ({source})", if enabled { "On" } else { "Off" })
}
