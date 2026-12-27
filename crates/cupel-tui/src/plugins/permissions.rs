use std::collections::BTreeSet;

use cupel_coding_agent::mcp::{
    AuthMethod, DiscoveredTool, PluginEdit, PluginRow, Plugins, ServerStatus, ToolPolicy,
};
use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind};
use ratatui::text::Line;

use super::{Action, label};
use crate::theme::Theme;

pub(super) fn cycle(policy: &ToolPolicy, reverse: bool) -> ToolPolicy {
    match (policy, reverse) {
        (ToolPolicy::ReadOnly, false) | (ToolPolicy::Custom(_), true) => ToolPolicy::ReadWrite,
        (ToolPolicy::ReadWrite, false) | (ToolPolicy::ReadOnly, true) => {
            ToolPolicy::Custom(BTreeSet::new())
        }
        _ => ToolPolicy::ReadOnly,
    }
}

pub(super) fn hint(policy: &ToolPolicy) -> &'static str {
    match policy {
        ToolPolicy::ReadOnly => "Only declared reads. Writes and unknown tools are blocked.",
        ToolPolicy::ReadWrite => "Allow requests for all tools. Confirm every change.",
        ToolPolicy::Custom(_) => {
            "Choose tools with Space after connecting. New tools start blocked."
        }
    }
}

pub(super) struct Permissions {
    id: String,
    tools: Vec<DiscoveredTool>,
    status: &'static str,
    broker: bool,
    original: Option<ToolPolicy>,
    policy: Option<ToolPolicy>,
    custom: BTreeSet<String>,
    selected: usize,
    review: bool,
}

impl Permissions {
    pub(super) fn open(row: &PluginRow<'_>, plugins: &Plugins) -> Self {
        let status = match row.connection {
            ServerStatus::Ready { .. } => "Connected",
            ServerStatus::Disabled => "Off. Choose Session → On to discover tools.",
            ServerStatus::AuthenticationRequired => {
                "Authentication required. Check credentials and sign in."
            }
            ServerStatus::Unavailable => "Unavailable. Check the connection warning and retry.",
        };
        let policy = row.server.permissions().cloned();
        Self {
            id: row.id.to_owned(),
            tools: plugins.discovered_tools(row.id).unwrap_or_default(),
            status,
            broker: row.server.auth() == AuthMethod::Broker,
            original: policy.clone(),
            custom: BTreeSet::new(),
            policy,
            selected: 0,
            review: false,
        }
    }

    fn toggle(&mut self) {
        let Some(tool) = self.tools.get(self.selected) else {
            return;
        };
        if !matches!(self.policy, Some(ToolPolicy::Custom(_))) {
            let allowed = self
                .tools
                .iter()
                .filter(|t| {
                    self.policy
                        .as_ref()
                        .is_some_and(|p| p.permits(&t.name, t.declared_read))
                })
                .map(|t| t.name.clone())
                .collect();
            self.policy = Some(ToolPolicy::Custom(allowed));
        }
        if let Some(ToolPolicy::Custom(names)) = &mut self.policy
            && !names.remove(&tool.name)
        {
            names.insert(tool.name.clone());
        }
    }

    pub(super) fn on_event(&mut self, event: &Event) -> Action {
        let Event::Key(key) = event else {
            return Action::KeepOpen;
        };
        if key.kind != KeyEventKind::Press {
            return Action::KeepOpen;
        }
        if key.code == KeyCode::Esc {
            return Action::Close;
        }
        if self.review {
            if key.code == KeyCode::Backspace {
                self.review = false;
            } else if key.code == KeyCode::Enter
                && key.modifiers.is_empty()
                && let Some(policy) = &self.policy
            {
                return Action::Apply {
                    id: self.id.clone(),
                    change: Box::new(PluginEdit::Permissions(policy.clone())),
                    disables: false,
                };
            }
            return Action::KeepOpen;
        }
        match key.code {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                self.selected = (self.selected + 1).min(self.tools.len().saturating_sub(1));
            }
            KeyCode::Left | KeyCode::Right if !self.broker => {
                let mut next = self
                    .policy
                    .as_ref()
                    .map_or(ToolPolicy::ReadOnly, |current| {
                        cycle(current, key.code == KeyCode::Left)
                    });
                if let Some(ToolPolicy::Custom(names)) = self.policy.take() {
                    self.custom = names;
                }
                if matches!(next, ToolPolicy::Custom(_)) {
                    next = ToolPolicy::Custom(std::mem::take(&mut self.custom));
                }
                self.policy = Some(next);
            }
            KeyCode::Char(' ') if !self.broker => self.toggle(),
            KeyCode::Enter if self.policy != self.original => self.review = true,
            KeyCode::Enter => return Action::Close,
            _ => {}
        }
        Action::KeepOpen
    }

    pub(super) fn render(&self, lines: &mut Vec<Line<'_>>, height: u16, theme: &Theme) {
        lines.push(Line::from(format!(
            "Tools & permissions: {} · {} · {} tools",
            label(&self.id),
            self.status,
            self.tools.len()
        )));
        if self.broker {
            lines.push(Line::from(
                "Broker policy controls access. ↑/↓ browse · Esc back",
            ));
        } else {
            let preset = self
                .policy
                .as_ref()
                .map_or("Existing settings", ToolPolicy::label);
            let count = self
                .policy
                .as_ref()
                .map(|p| {
                    let selected = self
                        .tools
                        .iter()
                        .filter(|tool| p.permits(&tool.name, tool.declared_read))
                        .count();
                    format!(" · {selected} selected")
                })
                .unwrap_or_default();
            lines.push(Line::styled(
                format!("Access: {preset} (←/→){count}"),
                theme.popup_selected,
            ));
            if self.review {
                lines.push(Line::from(
                    "Changes apply to this server in ALL projects and reconnect it if on.",
                ));
                lines.push(Line::from("Enter save · Backspace edit · Esc cancel"));
            } else {
                lines.push(Line::from(self.policy.as_ref().map_or(
                    "Choose a preset to replace the current tool rules.",
                    hint,
                )));
                lines.push(Line::from(
                    "↑/↓ select · Space toggle · Enter review/done · Esc back",
                ));
            }
        }
        lines.push(Line::from(
            "Read hints are server claims. Tool access depends on your account.",
        ));
        let window = usize::from(height.saturating_sub(9)).max(1);
        let start = self.selected.saturating_sub(window - 1);
        for (index, tool) in self.tools.iter().enumerate().skip(start).take(window) {
            let kind = if tool.declared_read {
                "read"
            } else {
                "write/unknown"
            };
            let access = self.policy.as_ref().map_or("—", |p| {
                if p.permits(&tool.name, tool.declared_read) {
                    "Request"
                } else {
                    "Blocked"
                }
            });
            let style = if index == self.selected {
                theme.popup_selected
            } else {
                theme.popup_row
            };
            lines.push(Line::styled(
                format!("{access:7}  {kind:13}  {}", tool.name.escape_debug()),
                style,
            ));
        }
    }
}
