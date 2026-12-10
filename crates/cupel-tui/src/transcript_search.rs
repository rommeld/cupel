//! Literal matches in the transcript's rendered rows, independent of the prompt editor.

use std::ops::Range;

use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::text::Line;
use unicode_width::UnicodeWidthStr as _;

use crate::terminal_text;

pub struct Hit {
    pub row: usize,
    pub columns: Range<usize>,
}

#[derive(Default)]
pub struct TranscriptSearch {
    query: String,
    hits: Vec<Hit>,
    selected: usize,
}

impl TranscriptSearch {
    pub fn current(&self) -> Option<&Hit> {
        self.hits.get(self.selected)
    }

    pub fn status(&self) -> String {
        if self.query.is_empty() {
            " Find: ".to_owned()
        } else if self.hits.is_empty() {
            format!(" No matches · Find: {}", self.query)
        } else {
            format!(
                " {}/{} · Find: {}",
                self.selected + 1,
                self.hits.len(),
                self.query
            )
        }
    }

    /// Keep the unchanged prefix when streaming output only dirties the tail.
    pub fn refresh(&mut self, lines: &[Line<'_>], from: usize) {
        self.hits
            .truncate(self.hits.partition_point(|hit| hit.row < from));
        if !self.query.is_empty() {
            for (row, line) in lines.iter().enumerate().skip(from) {
                let text = line.to_string();
                let mut end_byte = 0;
                let mut end_col = 0;
                for (byte, found) in text.match_indices(&self.query) {
                    let start = end_col + text[end_byte..byte].width();
                    end_col = start + found.width();
                    end_byte = byte + found.len();
                    self.hits.push(Hit {
                        row,
                        columns: start..end_col,
                    });
                }
            }
        }
        self.selected = self.selected.min(self.hits.len().saturating_sub(1));
    }

    pub fn on_event(&mut self, event: &Event, lines: &[Line<'_>]) {
        match event {
            Event::Paste(text) => self
                .query
                .extend(terminal_text::sanitize(text).chars().filter(|c| *c != '\n')),
            Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
                KeyCode::Enter | KeyCode::Up | KeyCode::Down if !self.hits.is_empty() => {
                    let previous =
                        key.code == KeyCode::Up || key.modifiers.contains(KeyModifiers::SHIFT);
                    self.selected = if previous && self.selected == 0 {
                        self.hits.len() - 1
                    } else if previous {
                        self.selected - 1
                    } else {
                        (self.selected + 1) % self.hits.len()
                    };
                    return;
                }
                KeyCode::Backspace => {
                    self.query.pop();
                }
                KeyCode::Char(c)
                    if !c.is_control() && (key.modifiers - KeyModifiers::SHIFT).is_empty() =>
                {
                    self.query.push(c);
                }
                _ => return,
            },
            _ => return,
        }
        self.selected = 0;
        self.refresh(lines, 0);
    }
}
