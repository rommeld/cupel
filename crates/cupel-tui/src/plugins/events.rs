use std::cell::Cell;

use cupel_coding_agent::mcp::{
    DeliveryMode, EventCatalog, EventError, EventPollReview, EventSubscription,
    EventSubscriptionEdit, PluginRow, Plugins,
};
use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::text::Line;
use tokio::task::{JoinError, JoinHandle};
use unicode_width::UnicodeWidthChar as _;

use crate::plugins::label;
use crate::theme::Theme;

pub(crate) enum Loaded {
    Catalog(EventCatalog),
    Review(Box<EventPollReview>),
}

pub(crate) type EventLoad = Result<Result<Loaded, EventError>, JoinError>;
const MAX_FILTER_BYTES: usize = 4096;

pub(super) struct EventBrowser {
    server: String,
    origin: String,
    load: Option<JoinHandle<Result<Loaded, EventError>>>,
    catalog: Option<EventCatalog>,
    error: Option<String>,
    selected: usize,
    detail: Option<usize>,
    filter: Option<String>,
    mode: DeliveryMode,
    webhook: bool,
    instructions: Option<String>,
    review: Option<Box<EventPollReview>>,
    review_offset: usize,
    review_end: Cell<Option<usize>>,
    review_can_save: Cell<bool>,
    saved: bool,
}

impl EventBrowser {
    pub(super) fn open(row: &PluginRow<'_>, plugins: &Plugins) -> Self {
        let mut browser = Self {
            server: row.id.to_owned(),
            origin: row.server.display_target(),
            load: None,
            catalog: None,
            error: None,
            selected: 0,
            detail: None,
            filter: None,
            mode: DeliveryMode::Poll,
            webhook: plugins.supports_webhook(row.id),
            instructions: None,
            review: None,
            review_offset: 0,
            review_end: Cell::new(None),
            review_can_save: Cell::new(false),
            saved: false,
        };
        browser.refresh(plugins);
        browser
    }

    fn refresh(&mut self, plugins: &Plugins) {
        if let Some(load) = self.load.take() {
            load.abort();
        }
        let id = self.server.clone();
        let plugins = plugins.clone();
        self.load = Some(tokio::spawn(async move {
            plugins.event_catalog(&id).await.map(Loaded::Catalog)
        }));
        self.catalog = None;
        self.error = None;
        self.selected = 0;
        self.detail = None;
    }

    pub(super) async fn next_event(&mut self) -> EventLoad {
        match &mut self.load {
            Some(load) => load.await,
            None => std::future::pending().await,
        }
    }

    pub(super) fn finish(&mut self, result: EventLoad) {
        self.load = None;
        match result {
            Ok(Ok(Loaded::Catalog(catalog))) => self.catalog = Some(catalog),
            Ok(Ok(Loaded::Review(review))) => {
                self.review = Some(review);
                self.review_offset = 0;
                self.review_end.set(None);
                self.review_can_save.set(false);
            }
            Ok(Err(error)) => self.error = Some(error.to_string()),
            Err(_) => self.error = Some("Event request interrupted.".to_owned()),
        }
    }

    pub(super) fn on_event(&mut self, event: &Event, plugins: &Plugins) -> bool {
        if matches!(event, Event::Resize(..)) {
            self.review_can_save.set(false);
        }
        if let Event::Paste(text) = event {
            if self.review.is_none()
                && self.load.is_none()
                && let Some(filter) = self.instructions.as_mut().or(self.filter.as_mut())
            {
                for ch in text.chars().filter(|ch| !ch.is_control()) {
                    if filter.len() + ch.len_utf8() > MAX_FILTER_BYTES {
                        break;
                    }
                    filter.push(ch);
                }
            }
            return true;
        }
        let Event::Key(key) = event else { return true };
        if key.kind != KeyEventKind::Press {
            return true;
        }
        if self.review.is_some() {
            match key.code {
                KeyCode::Esc => {
                    self.review = None;
                }
                KeyCode::Up => {
                    self.review_offset = self.review_offset.saturating_sub(1);
                    self.review_can_save.set(false);
                }
                KeyCode::Down => {
                    if let Some(end) = self.review_end.get() {
                        self.review_offset = (self.review_offset + 1).min(end);
                        self.review_can_save.set(false);
                    }
                }
                KeyCode::Char('y') if key.modifiers.is_empty() && self.review_can_save.get() => {
                    if let Some(review) = self.review.take() {
                        match plugins.save_event_poll(*review) {
                            Ok(()) => {
                                self.saved = true;
                                self.filter = None;
                            }
                            Err(error) => self.error = Some(error.to_string()),
                        }
                    }
                }
                _ => {}
            }
            return true;
        }
        if let Some(filter) = &mut self.filter {
            if self.load.is_some() && key.code != KeyCode::Esc {
                return true;
            }
            let input = self.instructions.as_mut().unwrap_or(filter);
            match key.code {
                KeyCode::Tab => {
                    self.instructions = if self.instructions.is_some() {
                        None
                    } else {
                        Some(String::new())
                    };
                }
                KeyCode::Esc => {
                    self.filter = None;
                    self.instructions = None;
                    if let Some(load) = self.load.take() {
                        load.abort();
                    }
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char(ch)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && input.len() + ch.len_utf8() <= MAX_FILTER_BYTES =>
                {
                    input.push(ch);
                }
                KeyCode::Enter if self.load.is_none() => {
                    self.error = None;
                    match serde_json::from_str(filter) {
                        Ok(arguments) => {
                            if let Some(name) = self
                                .catalog
                                .as_ref()
                                .and_then(|cat| cat.events.get(self.selected))
                                .map(|event| event.name().to_owned())
                            {
                                let id = self.server.clone();
                                let plugins = plugins.clone();
                                let mode = self.mode;
                                let instructions = self.instructions.clone();
                                self.load = Some(tokio::spawn(async move {
                                    plugins
                                        .review_event(&id, &name, arguments, mode, instructions)
                                        .await
                                        .map(Box::new)
                                        .map(Loaded::Review)
                                }));
                            }
                        }
                        Err(_) => {
                            self.error =
                                Some("Enter a JSON object for the event filter.".to_owned());
                        }
                    }
                }
                _ => {}
            }
            return true;
        }
        self.saved = false;
        if let Some(detail) = &mut self.detail {
            match key.code {
                KeyCode::Esc => self.detail = None,
                KeyCode::Char(ch @ ('n' | 'p' | 'w')) if key.modifiers.is_empty() => {
                    let mode = match ch {
                        'n' => DeliveryMode::Poll,
                        'p' => DeliveryMode::Push,
                        _ if self.webhook => DeliveryMode::Webhook,
                        _ => return true,
                    };
                    if !self
                        .catalog
                        .as_ref()
                        .and_then(|cat| cat.events.get(self.selected))
                        .is_some_and(|event| event.delivery().contains(&mode))
                    {
                        return true;
                    }
                    self.mode = mode;
                    self.instructions = None;
                    self.filter = Some(String::new());
                    self.error = None;
                }
                KeyCode::Up => *detail = detail.saturating_sub(1),
                KeyCode::Down => *detail = detail.saturating_add(1),
                _ => {}
            }
            return true;
        }
        match key.code {
            KeyCode::Esc => return false,
            KeyCode::Char('r') if key.modifiers.is_empty() => self.refresh(plugins),
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                if let Some(catalog) = &self.catalog {
                    self.selected = (self.selected + 1).min(catalog.events.len().saturating_sub(1));
                }
            }
            KeyCode::Enter
                if self
                    .catalog
                    .as_ref()
                    .is_some_and(|catalog| !catalog.events.is_empty()) =>
            {
                self.detail = Some(0);
            }
            _ => {}
        }
        true
    }

    pub(super) fn render(&self, lines: &mut Vec<Line<'_>>, area: Rect, theme: &Theme) {
        lines.push(Line::from(format!(
            "Events: {} · {}",
            label(&self.server),
            label(&self.origin)
        )));
        if let Some(error) = &self.error {
            lines.push(Line::styled(error.clone(), theme.error));
        }
        if self.load.is_some() {
            lines.push(Line::from("Refreshing event types…"));
        }
        if self.saved {
            lines.push(Line::from("Subscription saved. Press Esc to go back."));
        }
        if let Some(filter) = &self.filter {
            if let Some(instructions) = &self.instructions {
                lines.push(Line::from(
                    "Standing instructions for automatic turns · Tab notifications only",
                ));
                lines.push(Line::from(label(instructions)));
            } else {
                lines.push(Line::from(
                    "JSON filter, {} for none · Tab enable automatic turns",
                ));
            }
            lines.push(Line::from("Enter review · Esc cancel"));
            lines.push(Line::from(label(filter)));
            return;
        }
        if let Some(offset) = self.detail
            && let Some(event) = self
                .catalog
                .as_ref()
                .and_then(|catalog| catalog.events.get(self.selected))
        {
            let mut choices = Vec::new();
            if event.delivery().contains(&DeliveryMode::Poll) {
                choices.push("N poll");
            }
            if event.delivery().contains(&DeliveryMode::Push) {
                choices.push("P push");
            }
            if self.webhook && event.delivery().contains(&DeliveryMode::Webhook) {
                choices.push("W webhook");
            }
            if choices.is_empty() {
                choices.push("No supported delivery mode");
            }
            choices.push("↑/↓ scroll · Esc back");
            lines.push(Line::from(choices.join(" · ")));
            lines.push(Line::from(label(event.name())));
            let modes = event
                .delivery()
                .iter()
                .map(|mode| mode.as_str())
                .collect::<Vec<_>>();
            lines.push(Line::from(format!(
                "Server delivery modes: {}",
                modes.join(", ")
            )));
            let input = format!("Input schema:\n{:#}", event.input_schema());
            let payload = format!("Payload schema:\n{:#}", event.payload_schema());
            let detail = event
                .description()
                .into_iter()
                .chain(input.lines())
                .chain(payload.lines());
            let width = usize::from(area.width).max(1);
            let rows: Vec<_> = detail
                .flat_map(|line| {
                    let text: Vec<_> = label(line).chars().collect();
                    text.chunks(width)
                        .map(|row| row.iter().collect::<String>())
                        .collect::<Vec<_>>()
                })
                .collect();
            let height = usize::from(area.height).saturating_sub(lines.len()).max(1);
            let offset = offset.min(rows.len().saturating_sub(height));
            lines.extend(rows.into_iter().skip(offset).take(height).map(Line::from));
            return;
        }
        lines.push(Line::from(
            "↑/↓ select · Enter details · R refresh · Esc back",
        ));
        if let Some(catalog) = &self.catalog {
            if catalog.invalid_count > 0 {
                lines.push(Line::from(format!(
                    "Skipped invalid event types: {}",
                    catalog.invalid_count
                )));
            }
            if catalog.events.is_empty() {
                lines.push(Line::from("No event types available."));
            }
            let window = usize::from(area.height).saturating_sub(lines.len()).max(1);
            let start = self.selected.saturating_sub(window - 1);
            for (index, event) in catalog.events.iter().enumerate().skip(start).take(window) {
                let title = event.title().map_or_else(
                    || label(event.name()),
                    |title| format!("{} · {}", label(title), label(event.name())),
                );
                lines.push(Line::styled(
                    title,
                    if index == self.selected {
                        theme.popup_selected
                    } else {
                        theme.popup_row
                    },
                ));
            }
        }
    }

    pub(super) fn review_lines(&self, area: Rect) -> Option<Vec<Line<'static>>> {
        let review = self.review.as_ref()?;
        let height = usize::from(area.height).saturating_sub(1);
        if height == 0 || area.width < 18 {
            self.review_end.set(None);
            self.review_can_save.set(false);
            return Some(vec![Line::from(
                "Enlarge the terminal to review. Esc cancel.",
            )]);
        }
        let origin = format!("Events: {} · {}", label(&self.server), label(&self.origin));
        let project = format!("Project: {}", label(review.project()));
        let event = self
            .catalog
            .as_ref()
            .and_then(|cat| cat.events.get(self.selected));
        let event = event.map_or_else(String::new, |event| {
            format!("Event: {}", label(event.name()))
        });
        let arguments = filter_text(review.arguments());
        let mode = review.worker().map_or_else(
            || format!("Mode: {} while Cupel is open", review.mode().as_str()),
            |(origin, model)| {
                format!(
                    "Mode: webhook at {origin} · unattended worker · model {} · no tools",
                    label(model)
                )
            },
        );
        let action = review.instructions().map_or_else(
            || "Action: notification only".to_owned(),
            |text| {
                let scope = if review.worker().is_some() {
                    "even when Cupel is closed"
                } else {
                    "with normal session tools and grants"
                };
                format!("Action: automatic turns {scope}. Standing instructions: {text:?}")
            },
        );
        let rows = review_rows(
            area.width,
            [
                origin.as_str(),
                project.as_str(),
                event.as_str(),
                mode.as_str(),
                action.as_str(),
                "Replay limit: 5 minutes",
                arguments.as_str(),
            ],
        );
        let end = rows.len().saturating_sub(height);
        self.review_end.set(Some(end));
        let offset = self.review_offset.min(end);
        self.review_can_save.set(offset == end);
        let mut lines = vec![Line::from(if offset < end {
            "↓ more · Esc cancel"
        } else {
            "Y save · Esc cancel"
        })];
        lines.extend(rows.into_iter().skip(offset).take(height).map(Line::from));
        Some(lines)
    }
}

fn filter_text(arguments: &serde_json::Value) -> String {
    use std::fmt::Write as _;

    let mut rendered = "Filter: ".to_owned();
    for ch in arguments.to_string().chars() {
        if matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            || ch.is_control()
        {
            let _ = write!(rendered, "\\u{:04x}", u32::from(ch));
        } else {
            rendered.push(ch);
        }
    }
    rendered
}

fn review_rows<'a>(width: u16, details: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut rows = Vec::new();
    for line in details {
        let mut row = String::new();
        let mut used = 0;
        for ch in line.chars() {
            let columns = ch.width().unwrap_or_default();
            if used + columns > usize::from(width) {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            row.push(ch);
            used += columns;
        }
        rows.push(row);
    }
    rows
}

impl Drop for EventBrowser {
    fn drop(&mut self) {
        if let Some(load) = &self.load {
            load.abort();
        }
    }
}

#[derive(Default)]
pub(super) struct SavedSubscriptions {
    items: Vec<EventSubscription>,
    selected: usize,
    error: Option<String>,
    review: Option<SavedReview>,
}

struct SavedReview {
    id: String,
    deleting: bool,
    offset: usize,
    end: Cell<usize>,
    ready: Cell<bool>,
}

impl SavedSubscriptions {
    pub(super) fn open(plugins: &Plugins) -> Self {
        let mut list = Self::default();
        list.refresh(plugins);
        list
    }

    fn refresh(&mut self, plugins: &Plugins) {
        match plugins.event_subscriptions() {
            Ok(items) => {
                self.selected = self.selected.min(items.len().saturating_sub(1));
                self.items = items;
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    pub(super) fn on_event(&mut self, event: &Event, plugins: &Plugins) -> bool {
        if let Some(review) = &self.review
            && matches!(event, Event::Resize(..))
        {
            review.ready.set(false);
        }
        let Event::Key(key) = event else { return true };
        if key.kind != KeyEventKind::Press || !key.modifiers.is_empty() {
            return true;
        }
        if let Some(review) = &mut self.review {
            let edit = match key.code {
                KeyCode::Esc => {
                    self.review = None;
                    return true;
                }
                KeyCode::Up | KeyCode::Down => {
                    review.offset = if key.code == KeyCode::Up {
                        review.offset.saturating_sub(1)
                    } else {
                        (review.offset + 1).min(review.end.get())
                    };
                    review.ready.set(false);
                    None
                }
                KeyCode::Delete if !review.deleting && review.ready.get() => {
                    review.deleting = true;
                    review.ready.set(false);
                    None
                }
                KeyCode::Char('y') if review.deleting && review.ready.get() => {
                    Some(EventSubscriptionEdit::Delete)
                }
                KeyCode::Char(' ') if !review.deleting && review.ready.get() => self
                    .items
                    .iter()
                    .find(|item| item.id == review.id)
                    .map(|item| {
                        if item.enabled {
                            EventSubscriptionEdit::Pause
                        } else {
                            EventSubscriptionEdit::Resume
                        }
                    }),
                _ => None,
            };
            if let Some(edit) = edit {
                let result = plugins.edit_event_subscription(&review.id, edit);
                self.review = None;
                self.refresh(plugins);
                if let Err(error) = result {
                    self.error = Some(error.to_string());
                }
            }
            return true;
        }
        match key.code {
            KeyCode::Esc => return false,
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                self.selected = (self.selected + 1).min(self.items.len().saturating_sub(1));
            }
            KeyCode::Char('r') => self.refresh(plugins),
            KeyCode::Enter => {
                if let Some(item) = self.items.get(self.selected) {
                    self.review = Some(SavedReview {
                        id: item.id.clone(),
                        deleting: false,
                        offset: 0,
                        end: Cell::new(0),
                        ready: Cell::new(false),
                    });
                }
            }
            _ => {}
        }
        true
    }

    pub(super) fn review_lines(&self, area: Rect) -> Option<Vec<Line<'static>>> {
        use unicode_width::UnicodeWidthStr as _;

        let review = self.review.as_ref()?;
        let item = self.items.iter().find(|item| item.id == review.id)?;
        let title = format!(
            "{} · {} · {}",
            label(&item.server),
            label(&item.event),
            item.mode.as_str()
        );
        let id = format!("ID: {}", label(&item.id));
        let filter = filter_text(&item.arguments);
        let action = if item.removing {
            "Removal pending · Esc"
        } else if review.deleting {
            "Y delete · Esc cancel"
        } else if item.enabled {
            "Space Pause · Del · Esc"
        } else {
            "Space Resume · Del · Esc"
        };
        let height = usize::from(area.height).saturating_sub(1);
        if height == 0 || action.width() > usize::from(area.width) {
            review.ready.set(false);
            return Some(vec![Line::from("Enlarge terminal to review.")]);
        }
        let mut details = vec![
            title,
            id,
            item.instructions.as_deref().map_or_else(
                || "Notification only".into(),
                |text| format!("Automatic turns ({} pending): {text:?}", item.pending_turns),
            ),
        ];
        if let Some(expiry) = item.expires {
            details.push(if expiry == 0 {
                "Awaiting webhook registration".into()
            } else if expiry <= cupel_core::types::now_ms() {
                "Webhook lease expired".into()
            } else {
                "Webhook lease active".into()
            });
        }
        if let Some(summary) = &item.summary {
            details.push(format!("Worker output (untrusted): {}", label(summary)));
        }
        details.push(filter);
        let rows = review_rows(area.width, details.iter().map(String::as_str));
        let end = rows.len().saturating_sub(height);
        review.end.set(end);
        let offset = review.offset.min(end);
        review.ready.set(offset == end && !item.removing);
        let mut lines = vec![Line::from(if offset < end {
            "↓ more · Esc back"
        } else {
            action
        })];
        lines.extend(rows.into_iter().skip(offset).take(height).map(Line::from));
        Some(lines)
    }

    pub(super) fn render(&self, lines: &mut Vec<Line<'_>>, area: Rect, theme: &Theme) {
        lines.push(Line::from("Saved event subscriptions"));
        lines.push(Line::from(
            "↑/↓ select · Enter view filter and actions · R refresh · Esc back",
        ));
        if let Some(error) = &self.error {
            lines.push(Line::styled(error.clone(), theme.error));
        }
        if self.items.is_empty() {
            lines.push(Line::from("No saved subscriptions."));
        }
        let count = usize::from(area.height)
            .saturating_sub(lines.len())
            .saturating_div(3)
            .max(1);
        let start = self.selected.saturating_sub(count - 1);
        for (index, item) in self.items.iter().enumerate().skip(start).take(count) {
            let style = if index == self.selected {
                theme.popup_selected
            } else {
                theme.popup_row
            };
            lines.push(Line::styled(
                format!(
                    "{} · {} · {} · {}",
                    label(&item.server),
                    label(&item.event),
                    item.mode.as_str(),
                    if item.removing {
                        "Removing"
                    } else if !item.enabled {
                        "Paused"
                    } else if item.instructions.is_some() {
                        "Automatic turns"
                    } else {
                        "Notify"
                    }
                ),
                style,
            ));
            lines.push(Line::styled(
                format!(
                    "  Retained: {} · Gaps: {} · Dropped: {} · Last: {}",
                    item.queued,
                    item.gaps,
                    item.dropped,
                    item.last_delivery.as_deref().unwrap_or("never")
                ),
                style,
            ));
            if let Some(error) = &item.error {
                lines.push(Line::styled(format!("  {}", label(error)), theme.error));
            }
        }
    }
}
