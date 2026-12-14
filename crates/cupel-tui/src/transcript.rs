//! The transcript render model.
//!
//! Agent events describe *what happened*, the transcript describes *what to
//! draw*. Keeping a separate render model (a `Vec<Cell>`) instead of drawing
//! straight from `AgentMessage`s has two payoffs,
//!
//! 1. Streaming deltas mutate the last cell in place (append to the text
//!    being typed out) instead of re deriving the whole view per event.
//! 2. UI only state (tool results attached to their calls, expansion
//!    ) has an obvious home that the agent knows nothing about.
//!
//! The view is one column, cells render top to bottom in the order they
//! happened, tool calls inline between the reasoning that triggered them
//! and the prose that follows. `to_lines` flattens the cells
//! into styled lines plus a line→cell map for mouse hit testing.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use cupel_coding_agent::mcp::ServerStatus;
use cupel_coding_agent::skills::{Skill, SkillOrigin};

use crate::terminal_text::sanitize;
use crate::theme::Theme;

use std::time::{Duration, Instant};

const TOOL_PREVIEW_LINES: usize = 6;
/// The live prompt and submitted requests share a gutter. `$` denotes shell calls.
pub(crate) const PROMPT: &str = " ❯ ";

/// Tool output visibility. Diffs remain visible in every mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolDisplay {
    #[default]
    Preview,
    Collapsed,
    Full,
}

impl ToolDisplay {
    #[must_use]
    pub fn next(self) -> Self {
        match self {
            Self::Preview => Self::Collapsed,
            Self::Collapsed => Self::Full,
            Self::Full => Self::Preview,
        }
    }
}

/// One visual block in the conversation.
pub enum Cell {
    User {
        text: String,
    },
    Assistant {
        text: String,
    },
    Answer {
        text: String,
    },
    Thinking {
        text: String,
        collapsed: bool,
    },
    Tool {
        id: String,
        name: String,
        call: String,
        display: ToolDisplay,
        started_at: Option<Instant>,
        live: Option<String>,
        result: Option<ToolOutcome>,
    },
    Error {
        text: String,
    },
    Notice {
        text: String,
    },
    LoadedResources {
        text: String,
        skills_start: Option<usize>,
    },
    Usage {
        text: String,
    },
    Summary {
        text: String,
    },
}

impl Cell {
    /// Columns reserved on each side for the border and any extra padding.
    pub(crate) fn frame_inset(&self, width: usize) -> usize {
        // The transcript has a one-column margin on either side of the terminal.
        if width < 30 {
            return 0;
        }
        match self {
            Self::User { .. } => 1, // The prompt gutter and trailing space already pad the body.
            Self::Answer { .. } => 2,
            _ => 0,
        }
    }
}

pub struct ToolOutcome {
    pub text: String,
    pub is_error: bool,
    pub failure_reason: Option<String>,
    pub diff: Option<String>,
    pub skill: Option<String>,
    pub took: Option<Duration>,
}

/// The rendered column plus its hit test map, rebuilt every frame.
pub struct Rendered {
    pub lines: Vec<Line<'static>>,
    pub cell_at: Vec<Option<usize>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CellSpan {
    /// Start index of this cell's own lines in `lines` (after any leading spacer).
    start: usize,
    /// Number of this cell's own lines (`0` if the cell rendered empty).
    len: usize,
    /// Whether a blank spacer line sits at `start - 1`.
    has_spacer: bool,
}

impl CellSpan {
    fn slot_start(self) -> usize {
        self.start - usize::from(self.has_spacer)
    }

    fn slot_end(self) -> usize {
        self.start + self.len
    }

    fn slot_len(self) -> usize {
        self.len + usize::from(self.has_spacer)
    }
}

/// Incremental layout cache for [`Transcript::sync_rendered`].
#[derive(Default)]
pub struct TranscriptCache {
    initialized: bool,
    width: usize,
    theme: Option<Theme>,
    selected: Option<usize>,
    spans: Vec<CellSpan>,
    running_clocks: Vec<(usize, String)>,
}

impl TranscriptCache {
    pub fn clear(&mut self) {
        self.initialized = false;
        self.spans.clear();
        self.running_clocks.clear();
    }

    /// First line and line count for `cell`, or `None` when empty or out of bounds.
    #[must_use]
    pub fn cell_range(&self, cell: usize) -> Option<(usize, usize)> {
        let span = self.spans.get(cell)?;
        (span.len > 0).then_some((span.start, span.len))
    }
}

#[derive(Default)]
enum Dirty {
    #[default]
    Clean,
    Cells(Vec<usize>),
    Rebuild,
}

#[derive(Default)]
pub struct Transcript {
    cells: Vec<Cell>,
    reasoning_collapsed: bool,
    dirty: Dirty,
    running_tools: Vec<usize>,
}

impl Transcript {
    #[must_use]
    pub fn from_cells(cells: Vec<Cell>) -> Self {
        let mut transcript = Self {
            cells,
            reasoning_collapsed: false,
            dirty: Dirty::Rebuild,
            running_tools: Vec::new(),
        };
        transcript.rebuild_running_tools();
        transcript
    }

    #[must_use]
    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    #[must_use]
    pub fn reasoning_collapsed(&self) -> bool {
        self.reasoning_collapsed
    }

    pub fn push(&mut self, cell: Cell) {
        let index = self.cells.len();
        if is_running_tool(&cell) {
            self.running_tools.push(index);
        }
        self.cells.push(cell);
        self.mark_dirty(index);
    }

    pub fn insert(&mut self, index: usize, cell: Cell) {
        self.cells.insert(index, cell);
        self.rebuild_running_tools();
        self.dirty = Dirty::Rebuild;
    }

    pub(crate) fn set_loaded_resources<'a>(
        &mut self,
        statuses: impl Iterator<Item = (&'a str, ServerStatus<'a>)>,
        skills: &[Skill],
    ) {
        let mcps: Vec<_> = statuses
            .filter_map(|(id, status)| match status {
                ServerStatus::Ready { title, .. } => Some((id, title)),
                _ => None,
            })
            .collect();
        let mut skills = skills
            .iter()
            .filter(|skill| match &skill.origin {
                SkillOrigin::Mcp { server, .. } => mcps.iter().any(|(id, _)| *id == server),
                SkillOrigin::Local { .. } => true,
            })
            .peekable();
        let mut text = String::new();
        let mut skills_start = None;
        if !mcps.is_empty() {
            text.push_str("Loaded MCPs");
            for (id, title) in &mcps {
                text.push_str(&format!("\n* {} [{title}]", crate::plugins::label(id)));
            }
        }
        if skills.peek().is_some() {
            if !text.is_empty() {
                text.push('\n');
                skills_start = Some(text.len());
            }
            text.push_str("Loaded skills");
            for skill in skills {
                text.push_str(&format!("\n* {} [{}]", skill.name, skill.description));
            }
        }
        if let Some((index, (previous, previous_start))) =
            self.cells
                .iter()
                .enumerate()
                .find_map(|(index, cell)| match cell {
                    Cell::LoadedResources { text, skills_start } => {
                        Some((index, (text, *skills_start)))
                    }
                    _ => None,
                })
        {
            if *previous != text || previous_start != skills_start {
                self.cells[index] = Cell::LoadedResources { text, skills_start };
                self.mark_dirty(index);
            }
        } else if !text.is_empty() {
            self.push(Cell::LoadedResources { text, skills_start });
        }
    }

    pub fn clear(&mut self) {
        self.cells.clear();
        self.running_tools.clear();
        self.dirty = Dirty::Rebuild;
    }

    fn mark_dirty(&mut self, index: usize) {
        match &mut self.dirty {
            Dirty::Rebuild => {}
            Dirty::Clean => self.dirty = Dirty::Cells(vec![index]),
            Dirty::Cells(indices) => {
                if indices.last() != Some(&index) {
                    indices.push(index);
                }
            }
        }
    }

    fn rebuild_running_tools(&mut self) {
        self.running_tools.clear();
        for (index, cell) in self.cells.iter().enumerate() {
            if is_running_tool(cell) {
                self.running_tools.push(index);
            }
        }
    }

    /// Append a delta to the last assistant cell, creating one if the last
    /// cell is something else (e.g. the first delta after a tool result).
    pub fn append_assistant(&mut self, delta: &str) {
        let last = self.cells.len().checked_sub(1);
        if let Some(index) = last
            && let Cell::Assistant { text } = &mut self.cells[index]
        {
            text.push_str(delta);
            self.mark_dirty(index);
        } else {
            self.push(Cell::Assistant {
                text: delta.to_string(),
            });
        }
    }

    /// Same, for thinking deltas.
    pub fn append_thinking(&mut self, delta: &str) {
        let last = self.cells.len().checked_sub(1);
        if let Some(index) = last
            && let Cell::Thinking { text, .. } = &mut self.cells[index]
        {
            text.push_str(delta);
            self.mark_dirty(index);
        } else {
            self.push(Cell::Thinking {
                text: delta.to_string(),
                collapsed: self.reasoning_collapsed,
            });
        }
    }

    /// Append a new empty thinking cell and return its index.
    pub fn push_thinking(&mut self) -> usize {
        let index = self.cells.len();
        self.push(Cell::Thinking {
            text: String::new(),
            collapsed: self.reasoning_collapsed,
        });
        index
    }

    /// Append a delta to an existing thinking cell by index.
    pub fn append_thinking_at(&mut self, index: usize, delta: &str) {
        if let Some(Cell::Thinking { text, .. }) = self.cells.get_mut(index) {
            text.push_str(delta);
            self.mark_dirty(index);
        }
    }

    /// Replace the text of an existing thinking cell by index.
    pub fn set_thinking_at(&mut self, index: usize, content: String) {
        if let Some(Cell::Thinking { text, .. }) = self.cells.get_mut(index) {
            *text = content;
            self.mark_dirty(index);
        }
    }

    /// Toggle one reasoning disclosure without affecting tool previews.
    pub fn toggle_reasoning(&mut self, index: usize) {
        if let Some(Cell::Thinking { collapsed, .. }) = self.cells.get_mut(index) {
            *collapsed = !*collapsed;
            self.mark_dirty(index);
        }
    }

    /// Ctrl+R also sets the visibility of reasoning blocks streamed next.
    pub fn toggle_all_reasoning(&mut self) {
        self.reasoning_collapsed = !self.reasoning_collapsed;
        let collapsed_target = self.reasoning_collapsed;
        let mut changed = Vec::new();
        for (index, cell) in self.cells.iter_mut().enumerate() {
            if let Cell::Thinking { collapsed, .. } = cell {
                *collapsed = collapsed_target;
                changed.push(index);
            }
        }
        for index in changed {
            self.mark_dirty(index);
        }
    }

    /// The index of the tool cell for a call id. Searches from the end.
    fn tool_index(&self, tool_call_id: &str) -> Option<usize> {
        self.cells
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, cell)| {
                matches!(cell, Cell::Tool { id, .. } if id == tool_call_id).then_some(index)
            })
    }

    /// The loop started executing a call. Start the clock.
    pub fn mark_tool_started(&mut self, tool_call_id: &str) {
        if let Some(index) = self.tool_index(tool_call_id) {
            if let Cell::Tool {
                started_at, result, ..
            } = &mut self.cells[index]
            {
                *started_at = Some(Instant::now());
                if result.is_none() && !self.running_tools.contains(&index) {
                    self.running_tools.push(index);
                }
            }
            self.mark_dirty(index);
        }
    }

    /// A progress snapshot from a running tool.
    pub fn attach_tool_progress(&mut self, tool_call_id: &str, text: String) {
        if let Some(index) = self.tool_index(tool_call_id) {
            let mut updated = false;
            if let Cell::Tool {
                live, result: None, ..
            } = &mut self.cells[index]
            {
                *live = Some(text);
                updated = true;
            }
            if updated {
                self.mark_dirty(index);
            }
        }
    }

    /// Attach a finished result to its tool cell (matched by call id). The
    /// cell's clock, if it was started, becomes the outcome's `took`.
    pub fn attach_tool_result(&mut self, tool_call_id: &str, mut outcome: ToolOutcome) {
        if let Some(index) = self.tool_index(tool_call_id) {
            if let Cell::Tool {
                started_at,
                live,
                result,
                ..
            } = &mut self.cells[index]
            {
                outcome.took = started_at.map(|started| started.elapsed());
                *live = None;
                *result = Some(outcome);
            }
            self.running_tools.retain(|&running| running != index);
            self.mark_dirty(index);
        }
    }

    /// Clicking a tool opens its full result, or restores its preview.
    pub fn toggle_tool(&mut self, index: usize) {
        if let Some(Cell::Tool { display, .. }) = self.cells.get_mut(index) {
            *display = if *display == ToolDisplay::Full {
                ToolDisplay::Preview
            } else {
                ToolDisplay::Full
            };
            self.mark_dirty(index);
        }
    }

    /// Apply the global Ctrl+T display mode to existing tools.
    pub fn set_all_tools_display(&mut self, display: ToolDisplay) {
        let mut changed = Vec::new();
        for (index, cell) in self.cells.iter_mut().enumerate() {
            if let Cell::Tool { display: mode, .. } = cell {
                *mode = display;
                changed.push(index);
            }
        }
        for index in changed {
            self.mark_dirty(index);
        }
    }

    /// Promote the trailing assistant prose to an Answer cell. Called when
    /// a run ends, only then is "the last text the model wrote" known to
    /// be its final answer, during streaming every Assistant cell might
    /// still be followed by another tool call.
    ///
    /// Walks back over trailing bookkeeping (usage, notices) and stops at
    /// anything substantive, a run that ended in an Error cell keeps its
    /// plain cells. There is no "answer" to celebrate.
    pub fn promote_final_answer(&mut self) {
        let mut promoted = None;
        for (index, cell) in self.cells.iter_mut().enumerate().rev() {
            match cell {
                Cell::Usage { .. } | Cell::Notice { .. } | Cell::LoadedResources { .. } => {}
                Cell::Assistant { text } => {
                    // take() moves the String out (leaving an empty one
                    // behind) so the cell can be replaced without cloning
                    // the text.
                    let text = core::mem::take(text);
                    *cell = Cell::Answer { text };
                    promoted = Some(index);
                    break;
                }
                _ => break,
            }
        }
        if let Some(index) = promoted {
            self.mark_dirty(index);
        }
    }

    /// Flatten every cell into styled, wrapped lines for the given inner
    /// width. `selected` tints that cell's lines so the user sees what
    /// Ctrl+O would copy. Called once per frame, the event loop batches ready
    /// background events so buffered deltas do not each rebuild the lines.
    /// All text is sanitized before layout, raw cells remain unchanged for
    /// streaming, session history, and explicit clipboard copying.
    #[must_use]
    pub fn to_lines(&self, width: u16, selected: Option<usize>, theme: &Theme) -> Rendered {
        let width = width.max(10) as usize;
        let mut rendered = Rendered {
            lines: Vec::new(),
            cell_at: Vec::new(),
        };
        for (index, cell) in self.cells.iter().enumerate() {
            let mut lines = render_cell(cell, width, selected == Some(index), theme);
            if lines.is_empty() {
                continue;
            }
            // A blank spacer between cells, but not at the very top.
            if !rendered.lines.is_empty() {
                rendered.lines.push(Line::default());
                rendered.cell_at.push(None);
            }
            rendered
                .cell_at
                .extend(std::iter::repeat_n(Some(index), lines.len()));
            rendered.lines.append(&mut lines);
        }
        rendered
    }

    /// Incrementally synchronize cached rendered `lines` and `cell_at` with
    /// the current transcript state. Returns `true` when any line was updated.
    /// When a mutation is needed, `before_mutate` runs before `lines` changes
    /// with the earliest line index that may be affected.
    pub fn sync_rendered<F>(
        &mut self,
        cache: &mut TranscriptCache,
        lines: &mut Vec<Line<'static>>,
        cell_at: &mut Vec<Option<usize>>,
        width: u16,
        selected: Option<usize>,
        theme: &Theme,
        before_mutate: F,
    ) -> bool
    where
        F: FnOnce(usize, &[Line<'static>]),
    {
        let width = width.max(10) as usize;
        let expected_len = cache.spans.last().copied().map_or(0, CellSpan::slot_end);
        let full_rebuild = !cache.initialized
            || cache.width != width
            || cache.theme.as_ref() != Some(theme)
            || matches!(self.dirty, Dirty::Rebuild)
            || cache.spans.len() > self.cells.len()
            || lines.len() != expected_len
            || cell_at.len() != expected_len;

        if full_rebuild {
            before_mutate(0, lines);
            lines.clear();
            cell_at.clear();
            cache.spans.clear();
            cache.spans.reserve(self.cells.len());
            for (index, cell) in self.cells.iter().enumerate() {
                let mut cell_rendered = render_cell(cell, width, selected == Some(index), theme);
                append_rendered_cell(lines, cell_at, &mut cache.spans, index, &mut cell_rendered);
            }
            cache.initialized = true;
            cache.width = width;
            cache.theme = Some(theme.clone());
            cache.selected = selected;
            self.refresh_running_clocks(cache);
            self.dirty = Dirty::Clean;
            return true;
        }

        let mut dirty = match core::mem::take(&mut self.dirty) {
            Dirty::Cells(indices) => indices,
            Dirty::Clean | Dirty::Rebuild => Vec::new(),
        };

        if cache.selected != selected {
            if let Some(previous) = cache.selected
                && previous < self.cells.len()
            {
                dirty.push(previous);
            }
            if let Some(current) = selected
                && current < self.cells.len()
            {
                dirty.push(current);
            }
        }

        for &index in &self.running_tools {
            let current = running_clock_text(&self.cells[index]);
            let previous = cache
                .running_clocks
                .iter()
                .find(|(cached_index, _)| *cached_index == index)
                .map(|(_, clock)| clock.as_str());
            if current.as_deref() != previous {
                dirty.push(index);
            }
        }

        if cache.spans.len() < self.cells.len() {
            dirty.extend(cache.spans.len()..self.cells.len());
        }

        dirty.retain(|&index| index < self.cells.len());
        dirty.sort_unstable();
        dirty.dedup();

        if dirty.is_empty() {
            cache.selected = selected;
            if self.running_tools.is_empty() && !cache.running_clocks.is_empty() {
                cache.running_clocks.clear();
            }
            return false;
        }

        let first_dirty = dirty[0];
        let earliest_line = if first_dirty < cache.spans.len() {
            cache.spans[first_dirty].slot_start()
        } else {
            lines.len()
        };
        before_mutate(earliest_line, lines);

        if first_dirty >= cache.spans.len().saturating_sub(1) {
            let tail_start = first_dirty.min(cache.spans.len());
            if tail_start < cache.spans.len() {
                let truncate_to = cache.spans[tail_start].slot_start();
                lines.truncate(truncate_to);
                cell_at.truncate(truncate_to);
                cache.spans.truncate(tail_start);
            }
            for (index, cell) in self.cells.iter().enumerate().skip(tail_start) {
                let mut cell_rendered = render_cell(cell, width, selected == Some(index), theme);
                append_rendered_cell(lines, cell_at, &mut cache.spans, index, &mut cell_rendered);
            }
        } else if dirty.len() <= 4 {
            for index in dirty {
                let mut cell_rendered =
                    render_cell(&self.cells[index], width, selected == Some(index), theme);
                if index < cache.spans.len() {
                    splice_rendered_cell(
                        lines,
                        cell_at,
                        &mut cache.spans,
                        index,
                        &mut cell_rendered,
                    );
                } else {
                    append_rendered_cell(
                        lines,
                        cell_at,
                        &mut cache.spans,
                        index,
                        &mut cell_rendered,
                    );
                }
            }
        } else {
            let old_lines = core::mem::take(lines);
            let old_spans = core::mem::take(&mut cache.spans);
            cell_at.clear();
            let mut old_iter = old_lines.into_iter();
            let mut consumed = 0_usize;
            let mut dirty_cursor = 0_usize;
            cache.spans.reserve(self.cells.len());
            for (index, cell) in self.cells.iter().enumerate() {
                let is_dirty = dirty
                    .get(dirty_cursor)
                    .is_some_and(|&dirty_index| dirty_index == index);
                if is_dirty {
                    dirty_cursor += 1;
                }
                let mut cell_rendered = if !is_dirty && index < old_spans.len() {
                    let span = old_spans[index];
                    for _ in consumed..span.start {
                        let _ = old_iter.next();
                    }
                    consumed = span.slot_end();
                    old_iter.by_ref().take(span.len).collect()
                } else {
                    render_cell(cell, width, selected == Some(index), theme)
                };
                append_rendered_cell(lines, cell_at, &mut cache.spans, index, &mut cell_rendered);
            }
        }

        cache.selected = selected;
        self.refresh_running_clocks(cache);
        true
    }

    fn refresh_running_clocks(&self, cache: &mut TranscriptCache) {
        cache.running_clocks.clear();
        for &index in &self.running_tools {
            if let Some(clock) = running_clock_text(&self.cells[index]) {
                cache.running_clocks.push((index, clock));
            }
        }
    }

    /// The raw text a copy places on the clipboard. The unrendered cell
    /// content (no marker, no wrapping, markdown source exactly as
    /// the model wrote it). Tool cells return None, a click on them toggles
    /// the preview instead of selecting, so they stay out of the copy
    /// feature.
    #[must_use]
    pub fn copy_text(&self, index: usize) -> Option<&str> {
        match self.cells.get(index)? {
            Cell::User { text }
            | Cell::Assistant { text }
            | Cell::Answer { text }
            | Cell::Thinking { text, .. }
            | Cell::Error { text }
            | Cell::Notice { text }
            | Cell::LoadedResources { text, .. }
            | Cell::Usage { text }
            | Cell::Summary { text } => Some(text),
            Cell::Tool { .. } => None,
        }
    }
}

fn is_running_tool(cell: &Cell) -> bool {
    matches!(
        cell,
        Cell::Tool {
            started_at: Some(_),
            result: None,
            ..
        }
    )
}

fn running_clock_text(cell: &Cell) -> Option<String> {
    match cell {
        Cell::Tool {
            display,
            started_at: Some(started),
            result: None,
            ..
        } if *display != ToolDisplay::Collapsed => Some(format_seconds(started.elapsed())),
        _ => None,
    }
}

/// Styled and wrapped lines for one cell, reserving room for any frame without
/// putting its glyphs in the text used by search or drag-to-copy.
fn render_cell(cell: &Cell, width: usize, selected: bool, theme: &Theme) -> Vec<Line<'static>> {
    let inset = cell.frame_inset(width);
    let mut lines = cell_lines(cell, width - 2 * inset, theme);
    if lines.is_empty() {
        return lines;
    }
    if inset > 0 {
        for line in &mut lines {
            let trailing = width.saturating_sub(inset + line.width());
            line.spans.insert(0, Span::raw(" ".repeat(inset)));
            line.spans.push(Span::raw(" ".repeat(trailing)));
        }
    }
    if selected {
        // Spans can carry their own panel colors. Apply the selection to
        // both layers so the highlight stays legible across inline styles.
        for line in &mut lines {
            line.style = line.style.patch(theme.selected);
            for span in &mut line.spans {
                span.style = span.style.patch(theme.selected);
            }
        }
    }
    if inset > 0 {
        // Border rows share the cell's hit target, but not its selection tint.
        let edge = Line::styled(" ".repeat(width), theme.base);
        lines.insert(0, edge.clone());
        lines.push(edge);
    } else if matches!(cell, Cell::User { .. }) {
        // Keep the existing padding on a request when there's no room for a frame.
        let surface = if selected {
            theme.task.patch(theme.selected)
        } else {
            theme.task
        };
        let (top, bottom) = if surface.bg.is_some() {
            ("▄", "▀")
        } else {
            (" ", " ")
        };
        let style = Style {
            fg: surface.bg,
            ..theme.base
        };
        lines.insert(0, Line::styled(top.repeat(width), style));
        lines.push(Line::styled(bottom.repeat(width), style));
    }
    lines
}

fn append_rendered_cell(
    lines: &mut Vec<Line<'static>>,
    cell_at: &mut Vec<Option<usize>>,
    spans: &mut Vec<CellSpan>,
    index: usize,
    cell_rendered: &mut Vec<Line<'static>>,
) {
    let len = cell_rendered.len();
    if len == 0 {
        spans.push(CellSpan {
            start: lines.len(),
            len: 0,
            has_spacer: false,
        });
        return;
    }
    let has_spacer = !lines.is_empty();
    if has_spacer {
        lines.push(Line::default());
        cell_at.push(None);
    }
    let start = lines.len();
    cell_at.extend(std::iter::repeat_n(Some(index), len));
    lines.append(cell_rendered);
    spans.push(CellSpan {
        start,
        len,
        has_spacer,
    });
}

fn splice_rendered_cell(
    lines: &mut Vec<Line<'static>>,
    cell_at: &mut Vec<Option<usize>>,
    spans: &mut [CellSpan],
    index: usize,
    cell_rendered: &mut Vec<Line<'static>>,
) {
    let old_span = spans[index];
    let old_slot_start = old_span.slot_start();
    let old_slot_end = old_span.slot_end();
    let old_slot_len = old_span.slot_len();
    let has_prev_non_empty = old_slot_start > 0;

    let new_len = cell_rendered.len();
    let new_has_spacer = new_len > 0 && has_prev_non_empty;
    let new_slot_len = new_len + usize::from(new_has_spacer);

    let mut replacement_lines = Vec::with_capacity(new_slot_len);
    let mut replacement_cells = Vec::with_capacity(new_slot_len);
    if new_has_spacer {
        replacement_lines.push(Line::default());
        replacement_cells.push(None);
    }
    replacement_lines.append(cell_rendered);
    replacement_cells.extend(std::iter::repeat_n(Some(index), new_len));

    lines.splice(old_slot_start..old_slot_end, replacement_lines);
    cell_at.splice(old_slot_start..old_slot_end, replacement_cells);

    spans[index] = CellSpan {
        start: old_slot_start + usize::from(new_has_spacer),
        len: new_len,
        has_spacer: new_has_spacer,
    };

    if new_slot_len != old_slot_len {
        for span in &mut spans[index + 1..] {
            shift_span_start(span, new_slot_len, old_slot_len);
        }
    }

    // If this cell became or stopped being the first non-empty cell, the next
    // non-empty cell must gain or lose its leading spacer.
    if !has_prev_non_empty
        && (old_span.len == 0) != (new_len == 0)
        && let Some(offset) = spans[index + 1..].iter().position(|span| span.len > 0)
    {
        let next = index + 1 + offset;
        if new_len > 0 {
            let insert_at = spans[next].start;
            lines.insert(insert_at, Line::default());
            cell_at.insert(insert_at, None);
            spans[next].has_spacer = true;
            for span in &mut spans[next..] {
                span.start += 1;
            }
        } else {
            let remove_at = spans[next].start - 1;
            lines.remove(remove_at);
            cell_at.remove(remove_at);
            spans[next].has_spacer = false;
            for span in &mut spans[next..] {
                span.start -= 1;
            }
        }
    }
}

fn shift_span_start(span: &mut CellSpan, new_len: usize, old_len: usize) {
    if new_len >= old_len {
        span.start += new_len - old_len;
    } else {
        span.start -= old_len - new_len;
    }
}

/// Styled, wrapped lines for one cell. Tool cells delegate to
/// [`tool_lines`], everything else is conversation.
fn cell_lines(cell: &Cell, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    match cell {
        Cell::User { text } => {
            out.extend(user_lines(text, width, theme));
        }
        Cell::Assistant { text } => {
            // Assistant prose is markdown, the base style keeps the cell
            // identity (markdown accents patch onto it).
            out.extend(crate::markdown::render(text, width, theme.assistant, theme));
        }
        Cell::Answer { text } => {
            out.push(plain_header("cupel:", width, theme.answer_label));
            out.extend(crate::markdown::render(text, width, theme.answer, theme));
            for line in &mut out {
                line.style = theme.answer.patch(line.style);
            }
        }
        Cell::Thinking { text, collapsed } => {
            out.extend(reasoning_lines(text, *collapsed, width, theme));
        }
        Cell::Error { text } => {
            push_wrapped(&mut out, &format!("error: {text}"), width, theme.error);
        }
        Cell::Notice { text } => {
            push_wrapped(&mut out, text, width, theme.notice);
        }
        Cell::LoadedResources { text, skills_start } => {
            if let Some(start) = *skills_start {
                let (mcps, skills) = text.split_at(start);
                loaded_rows(&mut out, mcps, width, theme);
                out.push(Line::styled("─".repeat(width), theme.notice));
                loaded_rows(&mut out, skills, width, theme);
            } else {
                loaded_rows(&mut out, text, width, theme);
            }
        }
        Cell::Usage { text } => {
            push_wrapped(&mut out, text, width, theme.detail);
        }
        Cell::Summary { text } => {
            push_wrapped(&mut out, "[context summary]", width, theme.notice);
            out.extend(crate::markdown::render(text, width, theme.reasoning, theme));
        }
        Cell::Tool { .. } => out.extend(tool_lines(cell, width, theme)),
    }
    out
}

fn loaded_rows(out: &mut Vec<Line<'static>>, text: &str, width: usize, theme: &Theme) {
    let Some((heading, items)) = text.split_once('\n') else {
        return;
    };
    push_wrapped(
        out,
        heading,
        width,
        theme.notice.add_modifier(Modifier::BOLD),
    );
    for item in items.lines() {
        let item = sanitize(item.strip_prefix("* ").unwrap_or(item));
        let chunks = wrap_line(&item, width.saturating_sub(2));
        for (index, chunk) in chunks.into_iter().enumerate() {
            let prefix = if index == 0 { "* " } else { "  " };
            out.push(Line::styled(format!("{prefix}{chunk}"), theme.notice));
        }
    }
}

fn reasoning_lines(text: &str, collapsed: bool, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let text = sanitize(text);
    let text = text.trim();
    if text.is_empty() {
        return Vec::new();
    }
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    let title = reasoning_title(first.trim());
    let marker = if collapsed { '▸' } else { '▾' };
    let label = title.map_or_else(
        || format!("{marker} Reasoning"),
        |title| format!("{marker} Reasoning · {title}"),
    );
    // Keep the disclosure row a single physical line, even for long headings.
    let header = crate::markdown::render(&label, width, theme.reasoning_header, theme)
        .into_iter()
        .next()
        .unwrap_or_default();
    let mut lines = vec![header];
    if !collapsed {
        let body = if title.is_some() {
            rest.trim_start()
        } else {
            text
        };
        if !body.is_empty() {
            for mut line in
                crate::markdown::render(body, width.saturating_sub(2), theme.reasoning, theme)
            {
                // Reserve bold for the disclosure header, not provider Markdown.
                line.style = line.style.remove_modifier(Modifier::BOLD);
                for span in &mut line.spans {
                    span.style = span.style.remove_modifier(Modifier::BOLD);
                }
                line.spans.insert(0, Span::raw("  "));
                lines.push(line);
            }
        }
    }
    lines
}

/// Only promote a leading, complete provider heading; never summarize the body.
fn reasoning_title(line: &str) -> Option<&str> {
    let title = line
        .strip_prefix("**")
        .and_then(|text| text.strip_suffix("**"))
        .filter(|text| !text.contains("**"))
        .or_else(|| {
            let text = line.trim_start_matches('#');
            let hashes = line.len() - text.len();
            (1..=6).contains(&hashes).then_some(text)?.strip_prefix(' ')
        })?
        .trim();
    (!title.is_empty()).then_some(title)
}

/// Align wrapped requests with the text after the live prompt.
fn user_lines(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let gutter = PROMPT.width();
    let content_width = width.saturating_sub(gutter + 1).max(1);
    crate::markdown::render(text, content_width, theme.task, theme)
        .into_iter()
        .enumerate()
        .map(|(index, mut line)| {
            let trailing = width.saturating_sub(gutter + line.width());
            line.style = theme.task.patch(line.style);
            let prefix = if index == 0 {
                Span::styled(PROMPT, theme.prompt)
            } else {
                Span::raw(" ".repeat(gutter))
            };
            line.spans.insert(0, prefix);
            line.spans.push(Span::raw(" ".repeat(trailing)));
            line
        })
        .collect()
}

/// Styled, wrapped lines for one tool cell, the call's header line, then
/// the result. The full output already went to the model. The preview is a
/// digest, and the marker line says how to see the rest.
fn tool_lines(cell: &Cell, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let Cell::Tool {
        name,
        call,
        display,
        started_at,
        live,
        result,
        ..
    } = cell
    else {
        return Vec::new();
    };
    let mut out: Vec<Line<'static>> = Vec::new();
    if let Some(skill) = result.as_ref().and_then(|outcome| outcome.skill.as_deref()) {
        out.push(plain_header(skill, width, theme.reasoning_header));
    }
    let has_diff = matches!(result, Some(ToolOutcome { diff: Some(_), .. }));
    let collapsed = *display == ToolDisplay::Collapsed && !has_diff;
    let header_start = out.len();
    let gutter = if width >= 4 { 2 } else { 0 };
    let body_width = width - gutter;
    let reason = result
        .as_ref()
        .and_then(|r| r.failure_reason.as_deref())
        .and_then(|reason| failure_suffix(reason, body_width, theme));
    let call_width = body_width - reason.as_ref().map_or(0, Line::width);
    if collapsed {
        out.push(plain_header(call, call_width, theme.tool_header));
    } else {
        push_wrapped(&mut out, call, call_width, theme.tool_header);
    }
    if let Some(reason) = reason
        && let Some(first) = out.get_mut(header_start)
    {
        first.spans.extend(reason.spans);
    }
    if gutter > 0 {
        let (mark, accent) = match result {
            Some(outcome) if outcome.is_error => ("× ", theme.error),
            Some(_) => ("✓ ", theme.diff_add),
            None if started_at.is_some() => ("◌ ", theme.notice),
            None => ("· ", theme.chrome),
        };
        for (index, line) in out[header_start..].iter_mut().enumerate() {
            let prefix = if index == 0 { mark } else { "  " };
            line.spans.insert(0, Span::styled(prefix, accent));
        }
    }
    if collapsed {
        return out;
    }
    match result {
        None => {
            if let Some(live) = live {
                let live = sanitize(live);
                let lines: Vec<&str> = live.lines().collect();
                let hidden = if *display == ToolDisplay::Full {
                    0
                } else {
                    lines.len().saturating_sub(TOOL_PREVIEW_LINES)
                };
                for line in &lines[hidden..] {
                    push_tool_detail(&mut out, line, width, theme.detail);
                }
            }
            let waiting = match started_at {
                Some(started) => format!("... running {}", format_seconds(started.elapsed())),
                None => "...".to_string(),
            };
            push_tool_detail(&mut out, &waiting, width, theme.detail);
        }
        Some(ToolOutcome {
            diff: Some(diff), ..
        }) => push_diff(&mut out, diff, width, theme),
        Some(outcome) => {
            let style = if outcome.is_error {
                theme.error
            } else {
                theme.detail
            };
            // Strip whole sequences before previewing, an OSC payload can
            // span lines, including lines hidden by the preview window.
            let text = sanitize(&outcome.text);
            let lines: Vec<&str> = text.lines().collect();
            let hidden = lines.len().saturating_sub(TOOL_PREVIEW_LINES);
            if *display == ToolDisplay::Full || hidden == 0 {
                for line in &lines {
                    push_tool_detail(&mut out, line, width, style);
                }
            } else if previews_the_tail(name) {
                push_tool_detail(
                    &mut out,
                    &format!("... ({hidden} earlier lines, click to expand)"),
                    width,
                    theme.detail,
                );
                for line in &lines[hidden..] {
                    push_tool_detail(&mut out, line, width, style);
                }
            } else {
                for line in &lines[..TOOL_PREVIEW_LINES] {
                    push_tool_detail(&mut out, line, width, style);
                }
                push_tool_detail(
                    &mut out,
                    &format!("... ({hidden} more lines, click to expand)"),
                    width,
                    theme.detail,
                );
            }
            if let Some(took) = outcome.took
                && previews_the_tail(name)
            {
                push_tool_detail(
                    &mut out,
                    &format!("took {}", format_seconds(took)),
                    width,
                    theme.detail,
                );
            }
        }
    }
    out
}

/// Leave at least half the row for the call. Mark a clipped reason explicitly:
/// a truncated exit code must not look like a different exit code.
fn failure_suffix(reason: &str, width: usize, theme: &Theme) -> Option<Line<'static>> {
    let reason = sanitize(reason);
    let reason = reason.lines().next()?.trim();
    let budget = (width / 2).saturating_sub(3).min(48);
    if reason.is_empty() || budget < 2 {
        return None;
    }
    let clipped = Line::raw(reason).width() > budget;
    let mut suffix = plain_header(reason, budget - usize::from(clipped), theme.error);
    suffix.spans.insert(0, Span::styled(" · ", theme.chrome));
    if clipped {
        suffix.spans.push(Span::styled("…", theme.error));
    }
    Some(suffix)
}

/// Keep a header on one row. Sanitize before taking the first line (OSC can span rows).
fn plain_header(text: &str, width: usize, style: Style) -> Line<'static> {
    let text = sanitize(text);
    let mut columns = 0;
    let header: String = text
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take_while(|c| {
            columns += c.width().unwrap_or(0);
            columns <= width
        })
        .collect();
    Line::from(Span::styled(header, style))
}

fn format_seconds(duration: Duration) -> String {
    format!("{:.1}s", duration.as_secs_f64())
}

/// Which tool's output is read from the end. Only the shell_ a build or
/// test run buries its verdict under hundreds of progress lines.
fn previews_the_tail(tool_name: &str) -> bool {
    tool_name == "bash"
}

/// Diff lines, styled by their first byte. The patch tool's diff format
/// (text_diff.rs) puts the marker first.
/// a removed line numbered 12, `+12 new`, `12 context`, and a `   ...` row between hunks.
fn push_diff(out: &mut Vec<Line<'static>>, diff: &str, width: usize, theme: &Theme) {
    let diff = sanitize(diff);
    for line in diff.lines() {
        let style = match line.as_bytes().first() {
            Some(b'+') => theme.diff_add,
            Some(b'-') => theme.diff_del,
            _ => theme.diff_ctx,
        };
        push_tool_detail(out, line, width, style);
    }
}

/// Tie every physical output row to its call without spending another line.
fn push_tool_detail(out: &mut Vec<Line<'static>>, text: &str, width: usize, style: Style) {
    let text = sanitize(text);
    let rail = if width >= 4 { "│ " } else { "" };
    for logical in text.split('\n') {
        for chunk in wrap_line(logical, width - rail.chars().count()) {
            out.push(Line::from(Span::styled(format!("{rail}{chunk}"), style)));
        }
    }
}

/// Wrap `text` to `width` display columns and append the resulting lines,
/// all sharing one style.
fn push_wrapped(out: &mut Vec<Line<'static>>, text: &str, width: usize, style: Style) {
    let text = sanitize(text);
    for logical in text.split('\n') {
        for chunk in wrap_line(logical, width) {
            out.push(Line::from(Span::styled(chunk, style)));
        }
    }
}

/// Greedy word wrap by display width.
///
/// Why not a crate, `textwrap` exists, but this is ~30 lines, teaches how
/// display column math works (a CJK char occupies 2 columns), and gives us
/// the exact break behavior we want (hard split words longer than the line).
#[must_use]
pub fn wrap_line(line: &str, width: usize) -> Vec<String> {
    if line.is_empty() {
        return vec![String::new()];
    }
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_width = 0_usize;

    // Split into "words" that keep their trailing spaces, so rejoining
    // preserves spacing exactly.
    for word in split_keeping_spaces(line) {
        let word_width: usize = word.chars().map(|c| c.width().unwrap_or(0)).sum();

        if current_width + word_width <= width {
            current.push_str(word);
            current_width += word_width;
            continue;
        }
        // The word doesn't fit on this line. Emit the line (if non empty)
        // and start fresh.
        if !current.is_empty() {
            out.push(core::mem::take(&mut current));
            current_width = 0;
        }
        // A word longer than the whole line gets hard split by columns.
        if word_width > width {
            for c in word.chars() {
                let w = c.width().unwrap_or(0);
                if current_width + w > width && !current.is_empty() {
                    out.push(core::mem::take(&mut current));
                    current_width = 0;
                }
                current.push(c);
                current_width += w;
            }
        } else {
            current.push_str(word);
            current_width = word_width;
        }
    }
    if !current.is_empty() || out.is_empty() {
        out.push(current);
    }
    out
}

/// Split `"foo bar  baz"` into `["foo ", "bar  ", "baz"]` words own their
/// trailing whitespace so wrapping never eats spacing.
fn split_keeping_spaces(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut in_space = false;
    for (i, c) in line.char_indices() {
        if c == ' ' {
            in_space = true;
        } else if in_space {
            out.push(&line[start..i]);
            start = i;
            in_space = false;
        }
    }
    out.push(&line[start..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::CUPEL;

    /// Extract the plain text from a ratatui `Line` (concatenated span content).
    fn line_text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn wrap_short_line_passes_through() {
        assert_eq!(wrap_line("hello world", 20), vec!["hello world"]);
    }

    #[test]
    fn wrap_breaks_at_word_boundary() {
        assert_eq!(
            wrap_line("hello brave new world", 11),
            vec!["hello ", "brave new ", "world"]
        );
    }

    #[test]
    fn wrap_hard_splits_long_words() {
        assert_eq!(wrap_line("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn wrap_counts_wide_chars_as_two_columns() {
        // Each CJK char is 2 columns, 4 columns fit 2 chars.
        assert_eq!(wrap_line("日本語だ", 4), vec!["日本", "語だ"]);
    }

    #[test]
    fn wrap_empty_line_stays_a_line() {
        assert_eq!(wrap_line("", 10), vec![""]);
    }

    #[test]
    fn streaming_deltas_append_to_last_cell() {
        let mut transcript = Transcript::default();
        transcript.append_assistant("Hel");
        transcript.append_assistant("lo");
        assert_eq!(transcript.cells.len(), 1);
        let Some(Cell::Assistant { text }) = transcript.cells.last() else {
            panic!("expected assistant cell");
        };
        assert_eq!(text, "Hello");
    }

    #[test]
    fn assistant_prose_is_upright_with_markdown_emphasis() {
        let mut transcript = Transcript::default();
        transcript.append_assistant("Checking **the code** now.");
        let rendered = transcript.to_lines(80, None, &CUPEL);
        assert_eq!(line_text(&rendered.lines[0]), "Checking the code now.");
        for span in &rendered.lines[0].spans {
            assert_eq!(span.style.fg, CUPEL.assistant.fg);
            assert!(
                !span
                    .style
                    .add_modifier
                    .contains(ratatui::style::Modifier::ITALIC)
            );
        }
        assert!(rendered.lines[0].spans.iter().any(|span| {
            span.content == "the code"
                && span
                    .style
                    .add_modifier
                    .contains(ratatui::style::Modifier::BOLD)
        }));
    }

    #[test]
    fn user_messages_render_fenced_code_with_vertical_padding() {
        let source = "plain **bold** and *italic* with `code`\n```rust\nfn main() {}\n```";
        let transcript = Transcript {
            cells: vec![Cell::User {
                text: source.into(),
            }],
            ..Transcript::default()
        };
        let rendered = transcript.to_lines(48, None, &CUPEL);
        assert_eq!(
            rendered.lines.len(),
            4,
            "two content rows and two padding strips"
        );
        assert_eq!(rendered.cell_at, vec![Some(0); 4]);
        for line in &rendered.lines {
            assert_eq!(line.width(), 48, "the surface fills the column");
        }
        for index in [0, 3] {
            let line = &rendered.lines[index];
            assert_eq!(line_text(line), " ".repeat(48));
            assert_eq!(line.style, CUPEL.base);
        }
        for line in &rendered.lines[1..3] {
            assert_eq!(line.style.fg, CUPEL.task.fg);
            assert_eq!(line.style.bg, CUPEL.task.bg);
        }
        let prose = &rendered.lines[1];
        assert_eq!(
            line_text(prose).trim_end(),
            "  ❯ plain bold and italic with code"
        );
        assert_eq!(prose.spans[0].content, " ", "space for the left border");
        assert_eq!(prose.spans[1].content, " ❯ ");
        assert_eq!(prose.spans[1].style, CUPEL.prompt);
        for span in &prose.spans[2..] {
            let expected = match span.content.as_ref() {
                "code" => CUPEL.task.patch(CUPEL.md_code),
                "bold" => CUPEL.task.patch(CUPEL.md_bold),
                "italic" => CUPEL.task.patch(CUPEL.md_italic),
                _ => CUPEL.task,
            };
            assert_eq!(prose.style.patch(span.style), expected);
        }
        let fenced = &rendered.lines[2];
        assert_eq!(line_text(fenced).trim(), "fn main() {}");
        let code = fenced
            .spans
            .iter()
            .find(|span| span.content.contains("fn"))
            .unwrap();
        assert_eq!(code.style.bg, CUPEL.md_code_block.bg);
        assert_ne!(code.style.fg, CUPEL.md_code_block.fg);
        assert_eq!(
            transcript.copy_text(0),
            Some(source),
            "copy keeps Markdown source"
        );
    }

    #[test]
    fn incomplete_user_markdown_renders_like_answers_and_copies_verbatim() {
        for source in [
            "```rust\n    let x = 1;\n    let y = 2;",
            "    let x = 1;\n    let y = 2;\n```",
            "````rust\n    let x = 1;\n```",
            "```rust\n    let x = 1;\n```not a closer",
            "# Task\nKeep **this** and `unclosed\n- item",
        ] {
            let transcript = Transcript {
                cells: vec![Cell::User {
                    text: source.into(),
                }],
                ..Transcript::default()
            };
            let rendered = transcript.to_lines(48, None, &CUPEL);
            let rows = &rendered.lines[1..rendered.lines.len() - 1];
            let answer = crate::markdown::render(source, 42, CUPEL.answer, &CUPEL);
            assert_eq!(rows.len(), answer.len());
            for (row, expected) in rows.iter().zip(answer) {
                let text: String = line_text(row).chars().skip(4).collect();
                assert_eq!(text.trim_end(), line_text(&expected).trim_end());
            }
            assert_eq!(transcript.copy_text(0), Some(source));
        }
    }

    #[test]
    fn fenced_code_works_in_user_prompts_assistant_messages_and_answers() {
        let source = "````unknown-language\n    **literal**\n\n```not a closer\n````\n**prose**";
        for cell in [
            Cell::User {
                text: source.into(),
            },
            Cell::Assistant {
                text: source.into(),
            },
            Cell::Answer {
                text: source.into(),
            },
        ] {
            let is_user = matches!(cell, Cell::User { .. });
            let transcript = Transcript {
                cells: vec![cell],
                ..Transcript::default()
            };
            for theme in crate::theme::example_themes() {
                let rendered = transcript.to_lines(32, None, &theme);
                assert!(rendered.lines.iter().all(|line| line.width() <= 32));
                for word in ["**literal**", "```not a closer"] {
                    let span = rendered
                        .lines
                        .iter()
                        .flat_map(|line| &line.spans)
                        .find(|span| span.content.contains(word))
                        .unwrap();
                    assert_eq!(span.style, theme.md_code_block, "{}: {word}", theme.id);
                }
                let prose = rendered
                    .lines
                    .iter()
                    .flat_map(|line| &line.spans)
                    .find(|span| span.content == "prose")
                    .unwrap();
                assert!(
                    prose
                        .style
                        .add_modifier
                        .contains(ratatui::style::Modifier::BOLD)
                );
                if is_user {
                    assert_eq!(
                        line_text(&rendered.lines[1]).trim_end(),
                        "  ❯      **literal**"
                    );
                    assert_eq!(line_text(&rendered.lines[2]), " ".repeat(32));
                    assert!(rendered.lines.iter().all(|line| line.width() == 32));
                }
            }
            let rendered = transcript.to_lines(12, None, &CUPEL);
            assert!(rendered.lines.iter().all(|line| line.width() <= 12));
            assert_eq!(transcript.copy_text(0), Some(source));
        }
    }

    #[test]
    fn user_messages_wrap_wide_characters_with_horizontal_padding() {
        let transcript = Transcript {
            cells: vec![Cell::User {
                text: "日本語日本語".into(),
            }],
            ..Transcript::default()
        };
        let rendered = transcript.to_lines(11, None, &CUPEL);
        assert_eq!(rendered.lines.len(), 4);
        assert_eq!(line_text(&rendered.lines[1]), " ❯ 日本語  ");
        assert_eq!(line_text(&rendered.lines[2]), "   日本語  ");
        assert!(rendered.lines.iter().all(|line| line.width() == 11));
    }

    #[test]
    fn user_messages_reserve_padding_on_both_sides_when_wrapping() {
        let transcript = Transcript {
            cells: vec![Cell::User {
                text: "abcdefghijklm".into(),
            }],
            ..Transcript::default()
        };
        let rendered = transcript.to_lines(16, None, &CUPEL);
        assert_eq!(rendered.lines.len(), 4);
        assert_eq!(line_text(&rendered.lines[1]), " ❯ abcdefghijkl ");
        assert_eq!(line_text(&rendered.lines[2]), "   m            ");
        assert_eq!(rendered.cell_at, vec![Some(0); 4]);
    }

    #[test]
    fn user_message_marker_appears_once_and_continuations_align() {
        let source = "hello brave new world\nnext line";
        let transcript = Transcript {
            cells: vec![Cell::User {
                text: source.into(),
            }],
            ..Transcript::default()
        };
        let rendered = transcript.to_lines(16, None, &CUPEL);
        let lines: Vec<String> = rendered.lines[1..rendered.lines.len() - 1]
            .iter()
            .map(|line| line_text(line).trim_end().to_string())
            .collect();
        assert_eq!(
            lines,
            vec![" ❯ hello brave", "   new world", "   next line"]
        );
        assert!(rendered.lines.iter().all(|line| line.width() == 16));
        assert_eq!(rendered.cell_at, vec![Some(0); 5]);
        assert_eq!(transcript.copy_text(0), Some(source));
    }

    #[test]
    fn user_horizontal_padding_survives_markdown_themes_selection_and_narrow_columns() {
        let source = "# Task\n日本語日本語 **bold**\n- list item\n```rust\nlet value = 42;\n```";
        let transcript = Transcript {
            cells: vec![Cell::User {
                text: source.into(),
            }],
            ..Transcript::default()
        };
        for theme in crate::theme::example_themes() {
            for width in [10, 16, 80] {
                for selected in [None, Some(0)] {
                    let rendered = transcript.to_lines(width, selected, &theme);
                    for line in &rendered.lines[1..rendered.lines.len() - 1] {
                        let text = line_text(line);
                        assert!(
                            text.starts_with(' ') && text.ends_with(' '),
                            "{} at {width}: {text:?}",
                            theme.id
                        );
                        assert_eq!(
                            line.width(),
                            usize::from(width),
                            "{}: padding stays inside the column",
                            theme.id
                        );
                    }
                }
            }
        }
        assert_eq!(transcript.copy_text(0), Some(source));
    }

    #[test]
    fn selected_user_messages_highlight_prose_and_code_but_not_padding() {
        let transcript = Transcript {
            cells: vec![Cell::User {
                text: "**bold**\n```rust\nlet x = 1;\n```".into(),
            }],
            ..Transcript::default()
        };
        let rendered = transcript.to_lines(40, Some(0), &CUPEL);
        for index in [0, rendered.lines.len() - 1] {
            assert_eq!(rendered.lines[index].style, CUPEL.base);
        }
        for line in &rendered.lines[1..rendered.lines.len() - 1] {
            assert_eq!(line.style.fg, CUPEL.selected.fg);
            assert!(
                line.spans
                    .iter()
                    .all(|span| span.style.fg == CUPEL.selected.fg)
            );
        }
    }

    #[test]
    fn user_padding_preserves_the_surrounding_background_in_every_theme() {
        let transcript = Transcript {
            cells: vec![Cell::User {
                text: "task".into(),
            }],
            ..Transcript::default()
        };
        for theme in crate::theme::example_themes() {
            for selected in [None, Some(0)] {
                let rendered = transcript.to_lines(16, selected, &theme);
                let surface = if selected.is_some() {
                    theme.task.patch(theme.selected)
                } else {
                    theme.task
                };
                let content = &rendered.lines[1];
                assert_eq!(content.style.bg, surface.bg, "{}", theme.id);
                assert!(
                    content
                        .spans
                        .iter()
                        .all(|span| content.style.patch(span.style).bg == surface.bg)
                );
                for (index, symbol) in [(0, "▄"), (2, "▀")] {
                    let line = &rendered.lines[index];
                    let symbol = if surface.bg.is_some() { symbol } else { " " };
                    assert_eq!(line_text(line), symbol.repeat(16));
                    assert_eq!(line.style.fg, surface.bg, "{}", theme.id);
                    assert_eq!(line.style.bg, theme.base.bg, "{}", theme.id);
                }
            }
        }
    }

    #[test]
    fn thinking_then_text_makes_two_cells() {
        let mut transcript = Transcript::default();
        transcript.append_thinking("hmm");
        transcript.append_assistant("answer");
        assert_eq!(transcript.cells.len(), 2);
    }

    #[test]
    fn tool_result_attaches_by_id() {
        let mut transcript = Transcript::default();
        transcript.cells.push(Cell::Tool {
            id: "call_1".into(),
            name: "grep".into(),
            call: "{}".into(),
            display: ToolDisplay::Preview,
            started_at: None,
            live: None,
            result: None,
        });
        transcript.attach_tool_result(
            "call_1",
            ToolOutcome {
                text: "hit".into(),
                is_error: false,
                failure_reason: None,
                diff: None,
                skill: None,
                took: None,
            },
        );
        let Some(Cell::Tool {
            result: Some(outcome),
            ..
        }) = transcript.cells.last()
        else {
            panic!("expected tool cell with result");
        };
        assert_eq!(outcome.text, "hit");
    }

    /// A finished bash cell with ten numbered output lines.
    fn bash_cell(display: ToolDisplay) -> Cell {
        Cell::Tool {
            id: "1".into(),
            name: "bash".into(),
            call: "$ cargo test".into(),
            display,
            started_at: None,
            live: None,
            result: Some(ToolOutcome {
                text: (1..=10)
                    .map(|i| format!("line {i}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                is_error: false,
                failure_reason: None,
                diff: None,
                skill: None,
                took: None,
            }),
        }
    }

    #[test]
    fn bash_previews_the_tail_and_files_the_head() {
        let texts: Vec<String> = tool_lines(&bash_cell(ToolDisplay::Preview), 60, &CUPEL)
            .iter()
            .map(line_text)
            .collect();
        assert_eq!(texts[0], "✓ $ cargo test");
        assert_eq!(texts[1], "│ ... (4 earlier lines, click to expand)");
        assert_eq!(texts[2], "│ line 5");
        assert_eq!(texts.last().unwrap(), "│ line 10");

        let mut read = bash_cell(ToolDisplay::Preview);
        if let Cell::Tool { name, .. } = &mut read {
            *name = "read".into();
        }
        let texts: Vec<String> = tool_lines(&read, 60, &CUPEL)
            .iter()
            .map(line_text)
            .collect();
        assert_eq!(texts[1], "│ line 1");
        assert_eq!(texts[6], "│ line 6");
        assert_eq!(texts[7], "│ ... (4 more lines, click to expand)");
    }

    #[test]
    fn tool_details_keep_the_output_rail_on_every_wrapped_line() {
        for display in [ToolDisplay::Preview, ToolDisplay::Full] {
            for output in [
                "ok",
                "日本語abcdefghijklmnop\n\n    nested\none\ntwo\nthree\nfour\n日本語abcdefghijklmnop",
            ] {
                for (live, result) in [
                    (
                        None,
                        Some(ToolOutcome {
                            text: output.into(),
                            is_error: false,
                            failure_reason: None,
                            diff: None,
                            skill: None,
                            took: Some(Duration::from_secs(1)),
                        }),
                    ),
                    (Some(output.into()), None),
                    (
                        None,
                        Some(ToolOutcome {
                            text: String::new(),
                            is_error: false,
                            failure_reason: None,
                            diff: Some(format!("+1 {output}")),
                            skill: None,
                            took: None,
                        }),
                    ),
                ] {
                    let mark = if result.is_some() { '✓' } else { '◌' };
                    let cell = Cell::Tool {
                        id: "1".into(),
                        name: "bash".into(),
                        call: "$ true".into(),
                        display,
                        started_at: Some(Instant::now()),
                        live,
                        result,
                    };
                    for width in [10, 60] {
                        let lines = tool_lines(&cell, width, &CUPEL);
                        let texts: Vec<String> = lines.iter().map(line_text).collect();
                        assert_eq!(texts[0], format!("{mark} $ true"));
                        assert!(
                            texts[1..].iter().all(|text| text.starts_with("│ ")),
                            "{display:?} at {width}: {texts:?}"
                        );
                        assert!(
                            lines.iter().all(|line| line.width() <= width),
                            "{display:?} at {width}: {texts:?}"
                        );
                        if output == "ok" {
                            assert!(texts[1] == "│ ok" || texts[1] == "│ +1 ok", "{texts:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_running_tool_shows_its_latest_output_and_a_clock() {
        let mut t = Transcript::default();
        let mut cell = bash_cell(ToolDisplay::Preview);
        if let Cell::Tool { result, .. } = &mut cell {
            *result = None;
        }
        t.cells.push(cell);
        t.mark_tool_started("1");
        t.attach_tool_progress("1", "a\nb\nc\nd\ne\nf\ng".into());

        let texts: Vec<String> = tool_lines(&t.cells[0], 60, &CUPEL)
            .iter()
            .map(line_text)
            .collect();
        assert_eq!(texts[1], "│ b", "the snapshot's tail, six lines");
        assert_eq!(texts[6], "│ g");
        assert!(texts[7].starts_with("│ ... running "), "{texts:?}");

        t.attach_tool_result(
            "1",
            ToolOutcome {
                text: "g".into(),
                is_error: false,
                failure_reason: None,
                diff: None,
                skill: None,
                took: None,
            },
        );
        let texts: Vec<String> = tool_lines(&t.cells[0], 60, &CUPEL)
            .iter()
            .map(line_text)
            .collect();
        assert_eq!(texts, vec!["✓ $ cargo test", "│ g", "│ took 0.0s"]);
        assert!(matches!(&t.cells[0], Cell::Tool { live: None, .. }));
    }

    #[test]
    fn expansion_shows_every_line_and_toggles_per_cell_or_for_all() {
        let texts: Vec<String> = tool_lines(&bash_cell(ToolDisplay::Full), 60, &CUPEL)
            .iter()
            .map(line_text)
            .collect();
        assert_eq!(texts.len(), 11, "header + all ten lines");
        assert!(!texts.iter().any(|t| t.contains("expand")));

        let mut t = Transcript::default();
        t.cells.push(bash_cell(ToolDisplay::Preview));
        t.cells.push(bash_cell(ToolDisplay::Preview));
        t.toggle_tool(1);
        assert!(matches!(
            t.cells[0],
            Cell::Tool {
                display: ToolDisplay::Preview,
                ..
            }
        ));
        assert!(matches!(
            t.cells[1],
            Cell::Tool {
                display: ToolDisplay::Full,
                ..
            }
        ));
        t.set_all_tools_display(ToolDisplay::Full);
        assert!(matches!(
            t.cells[0],
            Cell::Tool {
                display: ToolDisplay::Full,
                ..
            }
        ));
        t.set_all_tools_display(ToolDisplay::Preview);
        assert!(matches!(
            t.cells[1],
            Cell::Tool {
                display: ToolDisplay::Preview,
                ..
            }
        ));
    }

    #[test]
    fn diff_replaces_result_text_and_colors_by_marker() {
        let mut cell = Cell::Tool {
            id: "1".into(),
            name: "apply_patch".into(),
            call: "{}".into(),
            display: ToolDisplay::Preview,
            started_at: None,
            live: None,
            result: Some(ToolOutcome {
                text: "Success. Updated the following files:\nM a.rs".into(),
                is_error: false,
                failure_reason: None,
                diff: Some(" 1 fn main() {\n-2     old();\n+2     new();\n 3 }".into()),
                skill: None,
                took: None,
            }),
        };
        let lines = tool_lines(&cell, 40, &CUPEL);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(texts[0], "✓ {}");
        assert_eq!(texts[1], "│  1 fn main() {");
        assert_eq!(texts[2], "│ -2     old();");
        assert_eq!(texts[3], "│ +2     new();");
        assert_eq!(texts[4], "│  3 }");
        assert_eq!(lines[1].spans[0].style, CUPEL.diff_ctx);
        assert_eq!(lines[2].spans[0].style, CUPEL.diff_del);
        assert_eq!(lines[3].spans[0].style, CUPEL.diff_add);
        assert_eq!(lines[4].spans[0].style, CUPEL.diff_ctx);
        assert!(
            !texts.iter().any(|t| t.contains("Updated the following")),
            "the confirmation line is for the model, not the screen"
        );
        for width in [1, 12, 40] {
            if let Cell::Tool { display, .. } = &mut cell {
                *display = ToolDisplay::Preview;
            }
            let expected = tool_lines(&cell, width, &CUPEL);
            for mode in [ToolDisplay::Collapsed, ToolDisplay::Full] {
                if let Cell::Tool { display, .. } = &mut cell {
                    *display = mode;
                }
                assert_eq!(
                    tool_lines(&cell, width, &CUPEL),
                    expected,
                    "diff changed in {mode:?} mode at width {width}"
                );
            }
        }
    }

    #[test]
    fn collapsed_tools_use_one_sanitized_display_width_limited_header() {
        let mut cell = bash_cell(ToolDisplay::Collapsed);
        if let Cell::Tool { call, .. } = &mut cell {
            *call = "\x1b]52;c;hidden\npayload\x07日本語 long command\nsecond line".into();
        }
        for (width, expected) in [(0, ""), (1, ""), (4, "✓ 日"), (7, "✓ 日本")] {
            let lines = tool_lines(&cell, width, &CUPEL);
            assert_eq!(lines.len(), 1);
            assert_eq!(line_text(&lines[0]), expected);
            assert_eq!(lines[0].spans.last().unwrap().style, CUPEL.tool_header);
        }
        for result in [
            None,
            Some(ToolOutcome {
                text: "failure output".into(),
                is_error: true,
                failure_reason: None,
                diff: None,
                skill: None,
                took: Some(Duration::from_secs(1)),
            }),
        ] {
            let mark = if result.is_some() { '×' } else { '◌' };
            if let Cell::Tool {
                result: outcome,
                live,
                started_at,
                ..
            } = &mut cell
            {
                *outcome = result;
                *live = Some("live output".into());
                *started_at = Some(Instant::now());
            }
            let lines = tool_lines(&cell, 80, &CUPEL);
            assert_eq!(lines.len(), 1);
            assert_eq!(line_text(&lines[0]), format!("{mark} 日本語 long command"));
        }
        if let Cell::Tool {
            result: Some(outcome),
            ..
        } = &mut cell
        {
            outcome.failure_reason = Some("\x1b]52;c;hidden\npayload\x07exit 101".into());
        }
        for (width, suffix) in [(22, " · exit 1…"), (80, " · exit 101")] {
            let lines = tool_lines(&cell, width, &CUPEL);
            assert_safe(&lines);
            assert_eq!(lines.len(), 1);
            assert!(lines[0].width() <= width);
            assert!(line_text(&lines[0]).ends_with(suffix));
        }
    }

    #[test]
    fn full_tool_display_includes_all_live_output_and_click_opens_collapsed_tools() {
        let mut t = Transcript::default();
        let mut cell = bash_cell(ToolDisplay::Collapsed);
        if let Cell::Tool { result, live, .. } = &mut cell {
            *result = None;
            *live = Some("a\nb\nc\nd\ne\nf\ng".into());
        }
        t.cells.push(cell);
        assert_eq!(tool_lines(&t.cells[0], 60, &CUPEL).len(), 1);
        t.toggle_tool(0);
        let lines = tool_lines(&t.cells[0], 60, &CUPEL);
        assert_eq!(
            lines.len(),
            9,
            "header + seven live rows + running indicator"
        );
        assert_eq!(line_text(&lines[1]), "│ a");
        t.toggle_tool(0);
        assert!(matches!(
            t.cells[0],
            Cell::Tool {
                display: ToolDisplay::Preview,
                ..
            }
        ));
    }

    #[test]
    fn promote_final_answer_targets_trailing_prose_only() {
        let mut t = Transcript::default();
        t.cells.push(Cell::User {
            text: "task".into(),
        });
        t.append_assistant("mid-turn note");
        t.cells.push(Cell::Tool {
            id: "1".into(),
            name: "read".into(),
            call: "{}".into(),
            display: ToolDisplay::Preview,
            started_at: None,
            live: None,
            result: None,
        });
        t.append_assistant("the final answer");
        t.cells.push(Cell::Usage {
            text: "[usage]".into(),
        });

        t.promote_final_answer();

        assert!(
            matches!(t.cells.last(), Some(Cell::Usage { .. })),
            "usage stays last"
        );
        assert!(matches!(&t.cells[3], Cell::Answer { text } if text == "the final answer"));
        assert!(
            matches!(&t.cells[1], Cell::Assistant { text } if text == "mid-turn note"),
            "mid-turn prose must stay plain"
        );
    }

    #[test]
    fn promote_final_answer_skips_error_runs() {
        let mut t = Transcript::default();
        t.append_assistant("half an answer");
        t.cells.push(Cell::Error {
            text: "boom".into(),
        });
        t.promote_final_answer();
        assert!(!t.cells.iter().any(|c| matches!(c, Cell::Answer { .. })));
    }

    fn tool(id: &str) -> Cell {
        Cell::Tool {
            id: id.into(),
            name: "grep".into(),
            call: "{}".into(),
            display: ToolDisplay::Preview,
            started_at: None,
            live: None,
            result: None,
        }
    }

    #[test]
    fn thinking_renders_as_markdown() {
        use ratatui::style::Modifier;
        let mut t = Transcript::default();
        t.append_thinking("**Reading the parser**\n\nThe `parse` function is long.");
        let rendered = t.to_lines(60, None, &CUPEL);
        let texts: Vec<String> = rendered.lines.iter().map(line_text).collect();
        assert_eq!(
            texts,
            vec![
                "▾ Reasoning · Reading the parser",
                "  The parse function is long."
            ]
        );
        let title = &rendered.lines[0].spans[0];
        assert!(!title.style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(title.style.fg, CUPEL.reasoning_header.fg);
    }

    #[test]
    fn tools_render_inline_in_event_order() {
        let mut t = Transcript::default();
        t.append_thinking("let me look");
        t.cells.push(tool("1"));
        t.append_assistant("found it");
        let texts: Vec<String> = t
            .to_lines(40, None, &CUPEL)
            .lines
            .iter()
            .map(line_text)
            .collect();
        // One column, a blank spacer between cells, no band rule anywhere.
        assert_eq!(
            texts,
            vec![
                "▾ Reasoning",
                "  let me look",
                "",
                "· {}",
                "│ ...",
                "",
                "found it"
            ]
        );
    }

    #[test]
    fn cell_map_points_clicks_at_the_right_cell() {
        let mut t = Transcript::default();
        t.append_thinking("short");
        t.cells.push(tool("1"));
        t.append_thinking("after");
        let rendered = t.to_lines(40, None, &CUPEL);
        assert_eq!(rendered.cell_at.len(), rendered.lines.len());
        assert_eq!(rendered.cell_at[0], Some(0), "the thinking line");
        assert_eq!(rendered.cell_at[1], Some(0), "the thinking body");
        assert_eq!(rendered.cell_at[2], None, "the spacer is chrome");
        assert_eq!(rendered.cell_at[3], Some(1), "the tool's header line");
        assert_eq!(
            *rendered.cell_at.last().unwrap(),
            Some(2),
            "the second thought"
        );
    }

    #[test]
    fn selected_cell_lines_carry_the_highlight_foreground() {
        let mut t = Transcript::default();
        t.append_assistant("hello world");
        let selected = t.to_lines(40, Some(0), &CUPEL);
        assert_eq!(selected.lines[0].style.fg, CUPEL.selected.fg);
        let unselected = t.to_lines(40, None, &CUPEL);
        assert_eq!(unselected.lines[0].style.fg, None);
    }

    #[test]
    fn copy_text_returns_raw_text_for_conversation_cells_only() {
        let mut t = Transcript::default();
        t.cells.push(Cell::User {
            text: "the task".into(),
        });
        t.cells.push(tool("1"));
        assert_eq!(t.copy_text(0), Some("the task"));
        assert_eq!(t.copy_text(1), None, "tool cells stay out of copy");
        assert_eq!(t.copy_text(9), None, "out of range is a soft None");
    }

    fn assert_safe(lines: &[Line<'_>]) {
        for span in lines.iter().flat_map(|line| &line.spans) {
            assert!(
                span.content.chars().all(|c| !c.is_control()),
                "terminal control survived in {:?}",
                span.content
            );
        }
    }

    #[test]
    fn read_and_bash_expand_tabs_and_strip_terminal_commands() {
        let raw = "\tgo build ./...\n\x1b[31mred\x1b[0m\x1b]52;c;clipboard-payload\x07\u{009b}2J\0\x08\r\u{0085}";
        for name in ["read", "bash"] {
            for display in [ToolDisplay::Preview, ToolDisplay::Full] {
                let cell = Cell::Tool {
                    id: "1".into(),
                    name: name.into(),
                    call: "\x1b]0;evil-title\x07read\tMakefile".into(),
                    display,
                    started_at: None,
                    live: None,
                    result: Some(ToolOutcome {
                        text: raw.into(),
                        is_error: false,
                        failure_reason: None,
                        diff: None,
                        skill: None,
                        took: None,
                    }),
                };
                let lines = tool_lines(&cell, 80, &CUPEL);
                assert_safe(&lines);
                let texts: Vec<String> = lines.iter().map(line_text).collect();
                assert_eq!(texts[0], "✓ read    Makefile");
                assert_eq!(texts[1], "│     go build ./...");
                assert_eq!(texts[2], "│ red");
                assert!(
                    matches!(&cell, Cell::Tool { result: Some(outcome), .. } if outcome.text == raw)
                );
            }
        }
    }

    #[test]
    fn every_conversation_cell_is_sanitized_before_wrapping() {
        let raw =
            "before\x1b]52;c;clipboard-payload\nsecond payload line\x1b\\\tafter\u{009b}31m\x7f";
        let t = Transcript {
            cells: vec![
                Cell::User { text: raw.into() },
                Cell::Assistant { text: raw.into() },
                Cell::Answer { text: raw.into() },
                Cell::Thinking {
                    text: raw.into(),
                    collapsed: false,
                },
                Cell::Error { text: raw.into() },
                Cell::Notice { text: raw.into() },
                Cell::Usage { text: raw.into() },
                Cell::Summary { text: raw.into() },
            ],
            ..Transcript::default()
        };
        for width in [10, 80] {
            let rendered = t.to_lines(width, Some(0), &CUPEL);
            assert_safe(&rendered.lines);
            let text: String = rendered.lines.iter().map(line_text).collect();
            assert!(!text.contains("payload"), "{text}");
            assert_eq!(rendered.lines.len(), rendered.cell_at.len());
        }
        assert_eq!(
            t.copy_text(0),
            Some(raw),
            "rendering must not change the source"
        );
    }

    #[test]
    fn tool_progress_previews_and_diffs_strip_whole_multiline_sequences() {
        let raw =
            "\x1b]52;c;hidden\npayload\npayload\npayload\npayload\npayload\npayload\x07\tvisible";
        let mut t = Transcript::default();
        let mut cell = bash_cell(ToolDisplay::Preview);
        if let Cell::Tool { result, .. } = &mut cell {
            *result = None;
        }
        t.cells.push(cell);
        t.attach_tool_progress("1", raw.into());
        let lines = tool_lines(&t.cells[0], 80, &CUPEL);
        assert_safe(&lines);
        assert_eq!(line_text(&lines[1]), "│     visible");
        assert!(
            !lines
                .iter()
                .map(line_text)
                .collect::<String>()
                .contains("payload")
        );

        t.attach_tool_result(
            "1",
            ToolOutcome {
                text: raw.into(),
                is_error: true,
                failure_reason: None,
                diff: None,
                skill: None,
                took: None,
            },
        );
        let lines = tool_lines(&t.cells[0], 80, &CUPEL);
        assert_safe(&lines);
        assert_eq!(line_text(&lines[1]), "│     visible");

        let mut lines = Vec::new();
        push_diff(
            &mut lines,
            "\x1b[31m+1\tnew\x1b[0m\n-2 old\x1b]52;c;payload\nmore\x07",
            80,
            &CUPEL,
        );
        assert_safe(&lines);
        assert_eq!(line_text(&lines[0]), "│ +1  new");
        assert_eq!(lines[0].spans[0].style, CUPEL.diff_add);
        assert_eq!(line_text(&lines[1]), "│ -2 old");
        assert_eq!(lines[1].spans[0].style, CUPEL.diff_del);
    }

    #[test]
    fn streaming_sequences_are_stripped_across_deltas_without_changing_raw_text() {
        let mut t = Transcript::default();
        t.append_assistant("before\x1b]52;c;");
        assert_eq!(
            t.to_lines(80, None, &CUPEL)
                .lines
                .iter()
                .map(line_text)
                .collect::<String>(),
            "before"
        );
        t.append_assistant("payload\nmore\x1b");
        assert_eq!(
            t.to_lines(80, None, &CUPEL)
                .lines
                .iter()
                .map(line_text)
                .collect::<String>(),
            "before"
        );
        t.append_assistant("\\after");
        assert_eq!(
            t.to_lines(80, None, &CUPEL)
                .lines
                .iter()
                .map(line_text)
                .collect::<String>(),
            "beforeafter"
        );
        assert_eq!(
            t.copy_text(0),
            Some("before\x1b]52;c;payload\nmore\x1b\\after")
        );

        t.append_thinking("\u{009b}3");
        t.append_thinking("1mvisible\u{009b}0m");
        let rendered = t.to_lines(80, None, &CUPEL);
        assert_safe(&rendered.lines);
        assert_eq!(line_text(rendered.lines.last().unwrap()), "  visible");
    }

    #[test]
    fn crossterm_byte_output_never_contains_injected_osc_or_sgr() {
        use ratatui::backend::CrosstermBackend;
        use ratatui::layout::Rect;
        use ratatui::widgets::Paragraph;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let mut t = Transcript::default();
        t.cells.push(tool("1"));
        t.attach_tool_result("1", ToolOutcome {
            text: "\tgo build ./...\n\x1b[31mred\x1b[0m\x1b]52;c;c3RvbGVu\x07\u{009d}52;c;c3RvbGVu\u{009c}".into(),
            is_error: false,
            failure_reason: None,
            diff: None,
            skill: None,
            took: None,
        });
        let mut bytes = Vec::new();
        {
            let backend = CrosstermBackend::new(&mut bytes);
            let mut terminal = Terminal::with_options(
                backend,
                TerminalOptions {
                    viewport: Viewport::Fixed(Rect::new(0, 0, 80, 12)),
                },
            )
            .unwrap();
            terminal
                .draw(|frame| {
                    let rendered = t.to_lines(frame.area().width, None, &CUPEL);
                    frame.render_widget(Paragraph::new(rendered.lines), frame.area());
                })
                .unwrap();
        }
        let output = String::from_utf8(bytes).unwrap();
        // Buffer diffing may skip blank cells with cursor moves, so words
        // need not be adjacent in the backend's byte stream.
        for word in ["go", "build", "./...", "red"] {
            assert!(output.contains(word), "{output:?}");
        }
        assert!(!output.contains('\t'), "{output:?}");
        assert!(!output.contains("\x1b]52;"), "{output:?}");
        assert!(!output.contains("\x1b[31m"), "{output:?}");
        assert!(!output.contains("c3RvbGVu"), "{output:?}");
        assert!(
            !output
                .chars()
                .any(|c| ('\u{007f}'..='\u{009f}').contains(&c))
        );
    }

    #[test]
    fn sync_rendered_matches_to_lines_across_incremental_mutations_and_reuses_cache() {
        #[derive(Default)]
        struct Harness {
            transcript: Transcript,
            cache: TranscriptCache,
            lines: Vec<Line<'static>>,
            cell_at: Vec<Option<usize>>,
        }
        impl Harness {
            fn check(
                &mut self,
                width: u16,
                selected: Option<usize>,
                theme: &Theme,
                expect_change: bool,
                step: &str,
            ) {
                let mut callback_ran = false;
                let changed = self.transcript.sync_rendered(
                    &mut self.cache,
                    &mut self.lines,
                    &mut self.cell_at,
                    width,
                    selected,
                    theme,
                    |_, _| callback_ran = true,
                );
                assert_eq!(changed, expect_change, "{step}: changed mismatch");
                assert_eq!(callback_ran, expect_change, "{step}: callback mismatch");
                let fresh = self.transcript.to_lines(width, selected, theme);
                assert_eq!(self.lines, fresh.lines, "{step}: lines diverged");
                assert_eq!(self.cell_at, fresh.cell_at, "{step}: cell_at diverged");
            }
        }

        let mut h = Harness::default();

        // Empty initial sync, then unchanged no-op.
        h.check(60, None, &CUPEL, true, "init empty");
        h.check(60, None, &CUPEL, false, "noop empty");

        // Empty thinking cell at index 0 followed by a non-empty cell, then
        // transitioning cell 0 empty -> non-empty -> empty -> non-empty.
        let thinking_0 = h.transcript.push_thinking();
        h.transcript.push(Cell::User {
            text: "first prompt".into(),
        });
        h.check(60, None, &CUPEL, true, "empty leading thinking");
        h.transcript
            .append_thinking_at(thinking_0, "**Plan**\nstep 1");
        h.check(60, None, &CUPEL, true, "leading thinking became non-empty");
        h.transcript.set_thinking_at(thinking_0, "   ".into());
        h.check(60, None, &CUPEL, true, "leading thinking became empty");
        h.transcript
            .set_thinking_at(thinking_0, "**Plan**\nstep 2".into());
        h.check(60, None, &CUPEL, true, "leading thinking restored");

        // Tail streaming + running tool lifecycle.
        h.transcript.push(tool("call_1"));
        h.check(60, None, &CUPEL, true, "tool pushed");
        h.transcript.mark_tool_started("call_1");
        h.check(60, None, &CUPEL, true, "tool started");
        h.transcript
            .attach_tool_progress("call_1", "line 1\nline 2".into());
        h.check(60, None, &CUPEL, true, "tool progress");
        h.transcript.attach_tool_result(
            "call_1",
            ToolOutcome {
                text: "done\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7".into(),
                is_error: false,
                failure_reason: None,
                diff: None,
                skill: None,
                took: None,
            },
        );
        h.check(60, None, &CUPEL, true, "tool result");
        h.check(60, None, &CUPEL, false, "idle after tool result");

        // Streaming assistant text at the tail must not claim earlier lines changed.
        let prev_len = h.lines.len();
        h.transcript.append_assistant("partial ");
        let mut earliest = None;
        assert!(h.transcript.sync_rendered(
            &mut h.cache,
            &mut h.lines,
            &mut h.cell_at,
            60,
            None,
            &CUPEL,
            |line, _| earliest = Some(line),
        ));
        assert_eq!(
            earliest,
            Some(prev_len),
            "tail append should only touch lines at/after previous end"
        );
        h.transcript.append_assistant("**answer**");
        h.check(60, None, &CUPEL, true, "tail delta");
        h.transcript.push(Cell::Usage {
            text: "[10 in / 5 out]".into(),
        });
        h.transcript.promote_final_answer();
        h.check(60, None, &CUPEL, true, "promote final answer");

        // Selection changes and single-cell toggles.
        h.check(60, Some(1), &CUPEL, true, "select user cell");
        h.check(60, Some(1), &CUPEL, false, "same selection noop");
        h.check(60, Some(3), &CUPEL, true, "move selection");
        h.transcript.toggle_tool(2);
        h.check(60, Some(3), &CUPEL, true, "toggle one tool");
        h.transcript.toggle_reasoning(0);
        h.check(60, Some(3), &CUPEL, true, "toggle one reasoning");

        // Multi-cell (> 4) global toggle path.
        for i in 0..6 {
            h.transcript.push(bash_cell(ToolDisplay::Preview));
            h.transcript.append_thinking(&format!("thought {i}"));
        }
        h.check(60, None, &CUPEL, true, "many cells pushed");
        h.transcript.set_all_tools_display(ToolDisplay::Collapsed);
        h.check(60, None, &CUPEL, true, "collapse all tools");
        h.transcript.toggle_all_reasoning();
        h.check(60, None, &CUPEL, true, "toggle all reasoning");
        h.check(60, None, &CUPEL, false, "unchanged after global toggles");

        // Resize and theme change (including same-id edited theme).
        h.check(32, None, &CUPEL, true, "width resize");
        let mut edited_theme = CUPEL.clone();
        edited_theme.answer = Style::new().fg(ratatui::style::Color::Green);
        h.check(32, None, &edited_theme, true, "edited theme");
        h.check(32, None, &edited_theme, false, "same edited theme noop");

        // Insert at front and clear.
        h.transcript.insert(
            0,
            Cell::Notice {
                text: "prepended".into(),
            },
        );
        h.check(32, None, &edited_theme, true, "insert at 0");
        h.transcript.clear();
        h.check(32, None, &edited_theme, true, "clear");
    }
}
