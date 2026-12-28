//! The render pass, `App` state in, one frame out.
//!
//! ratatui is immediate mode this function redescribes the entire screen every frame,
//! and the library diffs against the previous frame to emit minimal terminal writes.
//! So there is no "update the widget" anywhere, there is only state (in `App`) and
//! this projection of it.

use cupel_coding_agent::tools::ask_user::McpReview;
use cupel_coding_agent::usage::UsageTotals;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Padding, Paragraph, Scrollbar, ScrollbarOrientation,
    ScrollbarState,
};

use crate::app::{App, Delivery, format_elapsed, prompt_text};
use crate::input::InputLayout;
use crate::sessions::Sessions;
use crate::terminal_text::sanitize;
use crate::{theme::Theme, transcript};

const QUESTION_PADDING: u16 = 2;
const FRAMED_PROMPT_WIDTH: u16 = 32;

pub fn render_sessions(frame: &mut Frame<'_>, sessions: &mut Sessions) {
    let area = frame.area();
    frame.render_widget(Block::new().style(sessions.theme.base), area);
    render(frame, &mut sessions.app, area, &sessions.theme);
}

pub fn render(frame: &mut Frame<'_>, app: &mut App, area: Rect, theme: &Theme) {
    // Measure with the same prompt gutter used for editing and hit testing.
    let inner_width = input_inner(area).width.max(1) as usize;
    let input_lines = InputLayout::new(app.input.text(), inner_width)
        .lines()
        .len()
        .clamp(1, 5) as u16;
    let pending = app.agent.pending_inputs();
    let waiting = pending.len();
    let queued_lines = if waiting == 0 { 0 } else { waiting as u16 + 1 };
    // Reserve the editor, model status, footer, queues and one transcript row first.
    // The pane itself uses at most half the screen, its outside gaps are separate rows.
    let available = area.height.saturating_sub(
        queued_lines
            .saturating_add(input_lines + 2)
            .saturating_add(4),
    );
    let mcp_review = app
        .question
        .as_ref()
        .and_then(|open| open.pending.mcp_review());
    let question_gap = u16::from(mcp_review.is_none() && app.question.is_some() && available >= 9);
    let question_budget = (area.height / 2).min(available.saturating_sub(2 * question_gap));
    let question = if mcp_review.is_some() {
        None
    } else {
        question_pane(
            app,
            Rect {
                height: question_budget,
                ..area
            },
            theme,
        )
    };
    let question_rows = question.as_ref().map_or(0, |pane| pane.height);
    let [
        transcript_area,
        _,
        question_area,
        _,
        queued_area,
        activity_area,
        model_area,
        input_area,
        bottom_edge,
        footer_area,
    ] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(question_gap),
        Constraint::Length(question_rows),
        Constraint::Length(question_gap),
        Constraint::Length(queued_lines),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(input_lines),
        Constraint::Length(1),
        Constraint::Length(2),
    ])
    .areas(area);

    let plugins = app.meta.plugins.clone();
    let plugin_view = plugins.view();
    app.refresh_loaded_view(&plugin_view);
    render_transcript(frame, app, transcript_area, theme);
    if let Some(question) = question {
        render_question(frame, question, question_area, theme);
    }
    render_queued(frame, pending, queued_area, theme);
    render_activity(frame, app, activity_area, theme);
    render_prompt_frame(frame, app, model_area, bottom_edge, theme);
    render_input(frame, app, input_area, theme);
    render_welcome(frame, app, theme);
    render_footer(frame, app, footer_area, theme);
    // Drawn last so it overdraws the transcript's bottom rows in
    // immediate mode rendering, paint order is the z order.
    if app.search.is_none() && app.activity_focus.is_none() {
        render_autocomplete(frame, app, area, transcript_area, activity_area, theme);
    }
    if let Some(popup) = &mut app.usage_popup {
        crate::usage::render(frame, popup, area, theme);
    }
    if let Some(popup) = app.plugin_popup() {
        popup.render(frame, area, theme, &plugins, &plugin_view);
    }
    if let Some(prompt) = app.plugin_account_prompt() {
        let area = area.inner(ratatui::layout::Margin::new(2, 1));
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(prompt)
                .wrap(ratatui::widgets::Wrap { trim: false })
                .block(Block::bordered().title(" MCP account "))
                .style(theme.popup),
            area,
        );
    }
    if let Some(scope) = mcp_review {
        render_call_review(frame, app, area, theme, scope);
    }
}

/// Paint the empty editor and viewport without adding anything to the
/// transcript's search, selection, or scrollback cache.
fn render_welcome(frame: &mut Frame<'_>, app: &App, theme: &Theme) {
    if !app.input.is_empty()
        || app.login.is_some()
        || app.pending_prompt.is_some()
        || app.status() != crate::app::Status::New
        || app.search.is_some()
        || !app.prompt_keys_active()
        || app.agent.with_messages(<[_]>::is_empty) != Ok(true)
    {
        return;
    }
    let hint = match app.last_input_inner.width {
        40.. => "Ask about the code, or describe a change…",
        19.. => "Ask about the code…",
        4.. => "Ask…",
        _ => "",
    };
    frame.render_widget(Line::styled(hint, theme.chrome), app.last_input_inner);

    let area = app.last_transcript_inner;
    const WIDTH: u16 = 28;
    const HEIGHT: u16 = 7;
    if !app.last_transcript_lines.is_empty() || area.width < WIDTH || area.height < HEIGHT {
        return;
    }
    let command = |name, description| {
        Line::from(vec![
            Span::styled(name, theme.tool_header),
            Span::styled(description, theme.chrome),
        ])
    };
    let lines = vec![
        Line::styled("╭──╮  ╷  ╷  ╭──╮  ╭───  ╷", theme.prompt),
        Line::styled("│     │  │  ├──╯  ├──   │", theme.prompt),
        Line::styled("╰──╯  ╰──╯  ╵     ╰───  ╰───", theme.prompt),
        Line::default(),
        command("/help      ", "Commands and keys"),
        command("/model     ", "Available models"),
        command("/sessions  ", "Project sessions"),
    ];
    let panel = area.centered(Constraint::Length(WIDTH), Constraint::Length(HEIGHT));
    frame.render_widget(Paragraph::new(lines), panel);
}

/// Anchor completions above the live activity and prompt at the token's column.
fn render_autocomplete(
    frame: &mut Frame<'_>,
    app: &App,
    area: Rect,
    transcript_area: Rect,
    anchor_area: Rect,
    theme: &Theme,
) {
    let Some((rows, selected)) = app.autocomplete.visible() else {
        return;
    };
    if transcript_area.height == 0 {
        return;
    }

    let height = rows.len().min(crate::autocomplete::MAX_VISIBLE) as u16;
    let height = height.min(transcript_area.height);
    let start = (selected + 1).saturating_sub(usize::from(height));
    let rows = &rows[start..start + usize::from(height)];
    let selected = selected - start;
    // Anchor x to the `@` column when it's on the input's visible first
    // line, degrade gracefully to the input's left edge otherwise.
    let anchor_col = app.autocomplete.token_start().map_or(0, |start| {
        app.input.text()[..]
            .chars()
            .take(start)
            .filter(|c| *c != '\n')
            .count() as u16
    });
    let width = rows
        .iter()
        .map(|r| r.display.len() as u16 + 2)
        .max()
        .unwrap_or(10)
        .min(area.width);
    let x = app
        .last_input_inner
        .x
        .saturating_add(anchor_col)
        .min(area.right().saturating_sub(width));

    let popup = Rect {
        x,
        y: anchor_area.y.saturating_sub(height),
        width,
        height,
    };

    // Clear blanks the transcript underneath, then the rows paint on top.
    // It also resets colors, the paragraph repaints the entire popup surface,
    // including padding after shorter rows.
    frame.render_widget(Clear, popup);
    let lines: Vec<Line<'_>> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let style = if i == selected {
                theme.popup_selected
            } else {
                theme.popup_row
            };
            Line::from(Span::styled(format!(" {} ", row.display), style))
        })
        .collect();
    frame.render_widget(Paragraph::new(lines).style(theme.popup), popup);
}

fn render_transcript(frame: &mut Frame<'_>, app: &mut App, area: Rect, theme: &Theme) {
    // Leave a small margin on every side without drawing borders.
    let block = Block::new().padding(Padding::uniform(1));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.last_transcript_inner.width != inner.width {
        app.text_selection = None;
    }
    let mut selection_snapshot: Option<Option<Vec<String>>> = None;
    let mut dirty_from = 0;
    let changed = app.transcript.sync_rendered(
        &mut app.transcript_cache,
        &mut app.last_transcript_lines,
        &mut app.last_line_cells,
        inner.width,
        app.selected_cell,
        theme,
        |earliest_line, existing_lines| {
            dirty_from = earliest_line;
            if let Some(selection) = &app.text_selection
                && earliest_line <= selection.end_row()
            {
                selection_snapshot = Some(selection.snapshot_prefix(existing_lines));
            }
        },
    );
    if changed
        && let Some(snapshot) = selection_snapshot
        && let Some(selection) = &app.text_selection
    {
        let valid = snapshot
            .as_deref()
            .is_some_and(|old| selection.matches_snapshot(old, &app.last_transcript_lines));
        if !valid {
            app.text_selection = None;
        }
    }
    let total = app.last_transcript_lines.len();
    let height = inner.height as usize;

    // Keep the reader's place, the offset is measured from the bottom, and
    // new output moves the bottom a fixed offset would slide the view.
    // Growing it by exactly the growth pins the visible lines, at 0
    // (follow mode) the view sticks to the tail on purpose.
    if let Some(anchor) = app.transcript_anchor.take()
        && let Some((first, count)) = app.transcript_cache.cell_range(anchor.cell)
    {
        let line = first + anchor.offset.min(count.saturating_sub(1));
        let start = line
            .saturating_sub(anchor.row)
            .min(total.saturating_sub(height));
        app.scroll_from_bottom = total.saturating_sub(height).saturating_sub(start);
    } else if app.scroll_from_bottom > 0 {
        app.scroll_from_bottom += total.saturating_sub(app.last_total_lines);
    }

    // Remember geometry so key/mouse handlers can clamp and hit test.
    app.last_total_lines = total;
    app.last_transcript_height = inner.height;
    let max_scroll = total.saturating_sub(height);
    app.scroll_from_bottom = app.scroll_from_bottom.min(max_scroll);

    // Search borrows the viewport, not its scroll offset. The underlying view
    // keeps following the tail or holding its place as output arrives.
    if changed && let Some(search) = &mut app.search {
        search.refresh(&app.last_transcript_lines, dirty_from);
    }
    let hit = app.search.as_ref().and_then(|search| search.current());
    let mut start = hit.map_or(max_scroll - app.scroll_from_bottom, |hit| {
        hit.row.saturating_sub(height / 2).min(max_scroll)
    });
    if let Some(focus) = &mut app.activity_focus
        && let Some((first, count)) = app.transcript_cache.cell_range(focus.cell)
    {
        focus.offset = focus.offset.min(count.saturating_sub(height));
        let margin = height.saturating_sub(count) / 2;
        start = (first + focus.offset)
            .saturating_sub(margin)
            .min(max_scroll);
    }
    let end = (start + height).min(total);
    app.last_top_line = start;
    app.last_transcript_inner = inner;

    frame.render_widget(
        Paragraph::new(app.last_transcript_lines[start..end].to_vec()),
        inner,
    );
    // Apply focus only to the visible buffer. Never dim the underlying cache
    // or change what gets searched, selected or copied.
    if let Some(focus) = &app.activity_focus {
        let mut first = true;
        for (row, cell) in inner.rows().zip(&app.last_line_cells[start..end]) {
            if *cell == Some(focus.cell) {
                if first && inner.x > area.x && !row.is_empty() {
                    frame.render_widget(
                        Line::styled("❯", theme.prompt),
                        Rect::new(inner.x - 1, row.y, 1, 1),
                    );
                    frame.buffer_mut().set_style(row, theme.selected);
                }
                first = false;
            } else {
                frame
                    .buffer_mut()
                    .set_style(row, Style::default().add_modifier(Modifier::DIM));
            }
        }
    }
    if let Some(selection) = &app.text_selection {
        selection.highlight(frame.buffer_mut(), inner, start, theme.selected);
    }
    if let Some(hit) = hit
        && height > 0
    {
        let left = hit.columns.start.min(usize::from(inner.width)) as u16;
        let right = hit.columns.end.min(usize::from(inner.width)) as u16;
        let highlight = Rect::new(
            inner.x + left,
            inner.y + (hit.row - start) as u16,
            right - left,
            1,
        );
        frame.buffer_mut().set_style(highlight, theme.scroll_marker);
    }

    // The scrollbar rides the viewport's right edge. Rendered only when there is
    // something to scroll a permanently full bar would read as
    // decoration.
    let scrollbar_area = if total > height && height > 0 && !area.is_empty() {
        Rect::new(area.right() - 1, area.y, 1, area.height)
    } else {
        Rect::ZERO
    };
    app.set_scrollbar_area(scrollbar_area);
    if !scrollbar_area.is_empty() {
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .track_style(theme.pane_border)
            .thumb_style(theme.scrollbar_thumb);
        // Ratatui's last position is content_length - 1, not total - height.
        // Use the number of viewport positions and the content viewport height.
        let mut state = ScrollbarState::new(max_scroll + 1)
            .position(start)
            .viewport_content_length(height);
        frame.render_stateful_widget(scrollbar, area, &mut state);
    }

    // A scroll indicator only when not following the tail.
    app.more_area = Rect::ZERO;
    if end < total && area.height > 0 {
        let marker = Line::styled(format!(" ↓ {} more ", total - end), theme.scroll_marker);
        let width = (marker.width() as u16).min(area.width.saturating_sub(1));
        app.more_area = Rect::new(
            area.right().saturating_sub(width + 1),
            area.bottom() - 1,
            width,
            1,
        );
        frame.render_widget(marker, app.more_area);
    }
}

/// Wrapped question content and the rows belonging to the selected option. The range
/// includes its description, but not the blank row before it.
#[derive(Default)]
struct QuestionLines {
    lines: Vec<Line<'static>>,
    selected: std::ops::Range<usize>,
}

/// A frame local render plan, not session state. Closing the question drops it.
struct QuestionPane {
    block: Block<'static>,
    content: QuestionLines,
    height: u16,
}

/// Construct the same block for measurement and painting. Small panes shed padding
/// first, then border, rather than reserving every row for chrome.
fn question_pane(app: &App, area: Rect, theme: &Theme) -> Option<QuestionPane> {
    let open = app.question.as_ref()?;
    if area.is_empty() {
        return None;
    }
    let framed = area.width >= 3 && area.height >= 3;
    let horizontal = if area.width >= 12 {
        QUESTION_PADDING
    } else {
        0
    };
    let vertical = u16::from(area.height >= 7);
    let block = Block::new()
        .borders(if framed {
            Borders::TOP | Borders::BOTTOM
        } else {
            Borders::NONE
        })
        .border_style(theme.pane_border)
        .padding(Padding::new(horizontal, horizontal, vertical, vertical));
    let block = if framed {
        let title = if open.pending.is_host_approval() {
            " MCP skill approval "
        } else {
            " Decision required "
        };
        block.title(Span::styled(title, theme.question))
    } else {
        block
    };
    let inner = block.inner(area);
    let content = question_lines(app, usize::from(inner.width.max(1)), theme);
    let chrome = area.height.saturating_sub(inner.height);
    let rows = u16::try_from(content.lines.len()).unwrap_or(u16::MAX);
    Some(QuestionPane {
        block,
        content,
        height: rows.saturating_add(chrome).min(area.height),
    })
}

fn render_call_review(
    frame: &mut Frame<'_>,
    app: &mut App,
    area: Rect,
    theme: &Theme,
    scope: McpReview,
) {
    let Some(open) = &mut app.question else {
        return;
    };
    let question = open.pending.question();
    let choice_count = u16::try_from(question.options.len()).unwrap_or_default();
    let min_width = if scope == McpReview::ProjectRead {
        47
    } else {
        28
    };
    let width = area.width.div_ceil(2).max(min_width).min(area.width);
    let height = area
        .height
        .div_ceil(2)
        .max(choice_count + 3)
        .min(area.height);
    let area = area.centered(Constraint::Length(width), Constraint::Length(height));
    let framed = width >= 11 && height >= 5;
    let mut block = if framed {
        Block::bordered().title(if width >= 21 && scope.is_read() {
            " Review MCP read "
        } else if width >= 27 {
            " Review one MCP mutation "
        } else {
            " Review "
        })
    } else {
        Block::new()
    }
    .style(theme.popup);
    let inner = block.inner(area);
    let controls_height = inner
        .height
        .saturating_sub(1)
        .max(1)
        .min(inner.height)
        .min(choice_count);
    let viewport = Rect {
        height: inner.height - controls_height,
        ..inner
    };
    let controls = Rect {
        y: viewport.bottom(),
        height: controls_height,
        ..inner
    };

    let lines: Vec<_> = sanitize(&question.question)
        .split('\n')
        .flat_map(|line| transcript::wrap_line(line, usize::from(viewport.width.max(1))))
        .map(Line::from)
        .collect();
    let review = &mut open.call_review;
    if review.viewport != viewport {
        review.viewport = viewport;
        review.offset = 0;
    }
    review.page_rows = usize::from(viewport.height);
    let total = lines.len();
    review.offset = review.offset.min(total.saturating_sub(review.page_rows));
    let end = (review.offset + review.page_rows).min(total);
    review.can_approve = !viewport.is_empty() && controls.width >= 9;
    review.can_remember = review.can_approve && end == total;

    if framed {
        let hint = if total > review.page_rows {
            let progress = format!(" PgUp/PgDn {end}/{total} ");
            if progress.len() <= usize::from(inner.width) {
                progress
            } else {
                "PgUp/PgDn".into()
            }
        } else {
            " ↑/↓ · Enter · Esc ".into()
        };
        block = block.title_bottom(Span::styled(hint, theme.chrome));
    }
    let choices: Vec<_> = question
        .options
        .iter()
        .enumerate()
        .skip(
            open.selected
                .saturating_sub(usize::from(controls_height.saturating_sub(1))),
        )
        .take(usize::from(controls_height))
        .map(|(index, option)| {
            let selected = index == open.selected;
            let prefix = if selected { "› " } else { "  " };
            let label = match (index, scope, controls.width) {
                (1, _, 0..26) => "Approve",
                (2, McpReview::SessionRead | McpReview::ProjectRead, 0..14) => "Session",
                (2, McpReview::SessionRead | McpReview::ProjectRead, 14..24) => "This session",
                (3, McpReview::ProjectRead, 0..25) => "Project",
                (3, McpReview::ProjectRead, 25..44) => "Allow for this project",
                (2, McpReview::ProjectWrite, 0..15) => "Remember",
                (2, McpReview::ProjectWrite, 15..30) => "Always allow",
                (2, McpReview::ProjectWrite, 30..40) => "Always allow in this project",
                _ => &option.label,
            };
            let mut style = if selected {
                theme.popup_selected
            } else {
                theme.popup_row
            };
            if !review.allows(index) {
                style = style.add_modifier(Modifier::DIM);
            }
            Line::styled(format!("{prefix}{label}"), style)
        })
        .collect();
    let page: Vec<_> = lines
        .into_iter()
        .skip(review.offset)
        .take(end - review.offset)
        .collect();
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(page), viewport);
    frame.render_widget(Paragraph::new(choices), controls);
}

fn render_question(frame: &mut Frame<'_>, pane: QuestionPane, area: Rect, theme: &Theme) {
    let inner = pane.block.inner(area);
    let visible = usize::from(inner.height);
    let total = pane.content.lines.len();
    let selected = &pane.content.selected;
    // Fit the whole selected option when possible. If its description is taller than
    // the viewport, keep the label at the top instead of hidding the choice.
    let start = if selected.len() > visible {
        selected.start
    } else {
        selected.end.saturating_sub(visible)
    }
    .min(total.saturating_sub(visible));
    let end = (start + visible).min(total);
    let block = if area.width >= 3 && area.height >= 3 && visible > 0 && total > visible {
        pane.block.title_bottom(Span::styled(
            format!(" rows {}-{end}/{total} ", start + 1),
            theme.chrome,
        ))
    } else {
        pane.block
    };
    frame.render_widget(block, area);
    frame.render_widget(
        Paragraph::new(pane.content.lines[start..end].to_vec()),
        inner,
    );
}

/// Sanatize before wrapping and reserve the prefix's display columns on every row.
/// Continuations keep their indentation, including after explicit newlines.
fn push_question_text(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    first: &str,
    continuation: &str,
    width: usize,
    style: Style,
) {
    let prefix_width = Line::from(first)
        .width()
        .max(Line::from(continuation).width());
    // On narrower terminals omit indentation, the Paragraph safely clips a character
    // wider than itself.
    let (first, continuation, prefix_width) = if width >= prefix_width + 2 {
        (first, continuation, prefix_width)
    } else {
        ("", "", 0)
    };
    let text = sanitize(text);
    let mut first_row = true;
    for logical in text.split('\n') {
        for row in transcript::wrap_line(logical, width.saturating_sub(prefix_width).max(1)) {
            let prefix = if first_row { first } else { continuation };
            lines.push(Line::from(Span::styled(format!("{prefix}{row}"), style)));
            first_row = false;
        }
    }
}

/// The question, a blank row, and separated options. All margins belong to the block,
/// prefixes here express hierarchy rather than outside padding.
fn question_lines(app: &App, width: usize, theme: &Theme) -> QuestionLines {
    let Some(open) = &app.question else {
        return QuestionLines::default();
    };
    let question = open.pending.question();
    let mut content = QuestionLines::default();
    push_question_text(
        &mut content.lines,
        &question.question,
        "? ",
        " ",
        width,
        theme.question,
    );
    for (index, choice) in question.options.iter().enumerate() {
        content.lines.push(Line::default());
        let start = content.lines.len();
        let (marker, style) = if index == open.selected {
            ("›", theme.popup_selected)
        } else {
            (" ", theme.popup_row)
        };
        let recommended = if choice.recommended {
            " (recommended)"
        } else {
            ""
        };
        push_question_text(
            &mut content.lines,
            &format!("{}{recommended}", choice.label),
            &format!("{marker} {}. ", index + 1),
            "     ",
            width,
            style,
        );
        if !choice.description.is_empty() {
            push_question_text(
                &mut content.lines,
                &choice.description,
                "     ",
                "     ",
                width,
                theme.chrome,
            );
        }
        if index == open.selected {
            content.selected = start..content.lines.len();
        }
    }
    content
}

/// The waiting prompts above the input box, "Steer" rows first (they go in sooner),
/// then "Follow up" rows, oldest first. The first line of each prompt, then the key
/// that takes them back.
fn render_queued(
    frame: &mut Frame<'_>,
    pending: Vec<(Delivery, cupel_agent::AgentMessage)>,
    area: Rect,
    theme: &Theme,
) {
    if pending.is_empty() {
        return;
    }
    let lines: Vec<Line<'_>> = pending
        .into_iter()
        .filter_map(|(delivery, message)| {
            let label = match delivery {
                Delivery::Steer => "Steer now",
                Delivery::SteerNext => "Steer next",
                Delivery::Queue => "Follow-up",
            };
            let text = prompt_text(message)?;
            Some(format!(
                " {label}: {}",
                text.lines().next().unwrap_or_default()
            ))
        })
        .chain([" ↳ alt+up to edit all queued messages".to_string()])
        .map(|line| Line::from(Span::styled(line, theme.chrome)))
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

const SPINNER: [&str; 4] = ["◓", "◑", "◒", "◐"];

fn input_inner(area: Rect) -> Rect {
    let padding = if area.width < FRAMED_PROMPT_WIDTH {
        Padding::horizontal(1)
    } else {
        Padding::new(4, 2, 0, 0)
    };
    Block::new().padding(padding).inner(area)
}

fn render_activity(frame: &mut Frame<'_>, app: &App, area: Rect, theme: &Theme) {
    if app.question.is_some() {
        frame.render_widget(Line::styled(" ? Your answer", theme.question), area);
    } else if app.waiting_for_mcp() {
        frame.render_widget(
            Line::styled(
                " Connecting MCP servers · Esc to edit submitted prompt",
                theme.notice,
            ),
            area,
        );
    } else if app.is_running() {
        let elapsed = app
            .run_started
            .map(|started| format!(" · {}", format_elapsed(started.elapsed())))
            .unwrap_or_default();
        let activity = Line::from(vec![
            Span::styled(
                format!(" {} ", SPINNER[app.frame % SPINNER.len()]),
                theme.notice,
            ),
            Span::styled(app.activity_label(), theme.base),
            Span::styled(elapsed, theme.chrome),
        ]);
        frame.render_widget(activity, area);
    }
}

fn render_input(frame: &mut Frame<'_>, app: &mut App, area: Rect, theme: &Theme) {
    let inner = input_inner(area);
    let inner_width = inner.width.max(1) as usize;
    let layout = InputLayout::new(app.input.text(), inner_width);

    // Scroll the viewport so the cursor's line stays visible once the text
    // outgrows the height capped box.
    let (cursor_line, cursor_col) = layout.cursor_position(app.input.cursor());
    let visible = inner.height.max(1) as usize;
    let total = layout.lines().len();
    let max_scroll = total.saturating_sub(visible);
    let scrollbar_area = if max_scroll > 0 && !inner.is_empty() {
        Rect::new(area.right() - 1, inner.y, 1, inner.height)
    } else {
        Rect::ZERO
    };
    if app.last_input_scrollbar_area != scrollbar_area || app.last_input_inner.width != inner.width
    {
        app.input_scrollbar_dragging = false;
        app.input_scroll_override = None;
    }
    app.last_input_scrollbar_area = scrollbar_area;
    app.last_input_max_scroll = max_scroll;
    // A scrollbar gesture browses without moving the editing cursor. Keyboard
    // input resumes cursor following; direct cursor changes invalidate it too.
    app.input_scroll_override = app
        .input_scroll_override
        .take()
        .filter(|scroll| scroll.cursor == app.input.cursor());
    let scroll = app.input_scroll_override.as_ref().map_or_else(
        || cursor_line.saturating_sub(visible - 1),
        |scroll| scroll.offset.min(max_scroll),
    );
    app.last_input_inner = inner;
    app.last_input_scroll = scroll;
    for (index, row) in area.rows().take(total - scroll).enumerate() {
        let (marker, style) = if scroll + index > 0 {
            (" > ", theme.chrome)
        } else if app.question.is_some() {
            (" ? ", theme.question)
        } else {
            (transcript::PROMPT, theme.prompt)
        };
        let gutter = Rect::new(row.x, row.y, inner.x - row.x, 1);
        let marker = if gutter.width == 1 {
            marker.trim()
        } else {
            marker
        };
        frame.render_widget(Line::styled(marker, style).right_aligned(), gutter);
    }
    let text: Vec<Line<'_>> = layout
        .lines()
        .iter()
        .skip(scroll)
        .map(|line| Line::from(line.as_str()))
        .collect();
    frame.render_widget(Paragraph::new(text), inner);

    if !scrollbar_area.is_empty() {
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .track_style(theme.pane_border)
            .thumb_style(theme.scrollbar_thumb);
        let mut state = ScrollbarState::new(total - visible + 1)
            .position(scroll)
            .viewport_content_length(visible);
        // Keep the scrollbar outside the editable columns.
        frame.render_stateful_widget(scrollbar, scrollbar_area, &mut state);
    }

    // Place the real terminal cursor at the editing position. (ratatui hides
    // it unless the app explicitly positions it each frame.)
    if app.usage_popup.is_none()
        && app.search.is_none()
        && app.activity_focus.is_none()
        && app.plugin_popup().is_none()
        && !inner.is_empty()
        && (scroll..scroll + visible).contains(&cursor_line)
    {
        frame.set_cursor_position(Position {
            x: inner.x + (cursor_col as u16).min(inner.width.saturating_sub(1)),
            y: inner.y + ((cursor_line - scroll) as u16).min(inner.height.saturating_sub(1)),
        });
    }
}

fn render_prompt_frame(frame: &mut Frame<'_>, app: &App, top: Rect, bottom: Rect, theme: &Theme) {
    // Use the existing gutters and spacer row, never shrink the editable area.
    let area = if top.width >= FRAMED_PROMPT_WIDTH && !top.is_empty() && !bottom.is_empty() {
        frame.render_widget(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(theme.pane_border),
            top.union(bottom),
        );
        top.inner(Margin::new(2, 0))
    } else {
        top
    };
    // Reset border ink on the labels only, including on transparent themes.
    let base = Style::reset().patch(theme.base);
    let bold = base.add_modifier(Modifier::BOLD);
    let muted = base.patch(theme.chrome);
    let mut model = Line::from(vec![
        Span::raw(" "),
        Span::styled(&app.meta.model_name, bold),
    ]);
    let room = usize::from(area.width).saturating_sub(model.width() + 1);
    let provider = Span::styled(format!(" ({})", app.meta.provider), muted);
    // Only reasoning models show effort, keep "thinking" even for "off" so
    // the level never reads like part of the model name.
    let mut effort = Line::default();
    if app.agent.model_supports_reasoning() && !app.agent.model_uses_persistent_reasoning() {
        let level = app.agent.effective_thinking_level();
        effort.push_span(Span::styled(" · thinking ", muted));
        effort.push_span(Span::styled(
            level.map_or("off", thinking_level_name),
            if level.is_some() {
                theme.popup_row
            } else {
                muted
            },
        ));
    }
    if effort.width() > room {
        effort = Line::default();
    }
    if provider.width() + effort.width() <= room {
        model.push_span(provider);
    }
    model.spans.extend(effort.spans);
    model.push_span(" ");

    // The model takes priority. Show the project only if it fits in full.
    let room = usize::from(area.width).saturating_sub(model.width() + 3);
    let mut prompt = Line::from(Span::styled(" cupel", theme.prompt));
    if prompt.width() <= room {
        if let Some(name) = std::path::Path::new(&app.meta.cwd)
            .file_name()
            .and_then(|s| s.to_str())
        {
            let project = Span::styled(format!("@{}", sanitize(name).replace('\n', " ")), bold);
            if prompt.width() + project.width() <= room {
                prompt.push_span(project);
            }
        }
        prompt.push_span(" ");
        frame.render_widget(prompt, area);
    }
    frame.render_widget(model.right_aligned(), area);
}

fn usage_line(app: &App, width: usize, theme: &Theme) -> Line<'static> {
    let window = app.agent.context_window();
    let percent = (app.context_tokens * 100).checked_div(window).unwrap_or(0);
    let accent = match percent {
        0..80 => theme.popup_row,
        80..95 => theme.notice,
        _ => theme.error,
    };
    let maximum = app.agent.max_context_window().filter(|&max| max > window);
    let window_label = if app.agent.context_window_is_assumed() {
        " assumed"
    } else if maximum.is_some() {
        " plan"
    } else {
        ""
    };
    let maximum_segment = maximum.map_or_else(String::new, |max| {
        format!(" · max {}", crate::token_count::format(max))
    });
    let context = Span::styled(
        format!(
            "ctx {}/{}{window_label} ",
            crate::token_count::format(app.context_tokens),
            crate::token_count::format(window),
        ),
        theme.chrome,
    );
    let percent_label = Span::styled(format!("({percent}%)"), accent);
    let maximum = Span::styled(maximum_segment, theme.chrome);

    let totals = app.session_totals();
    let tokens = Span::styled(
        format!(
            "{} in · {} out · {} cached | ",
            crate::token_count::format(totals.input),
            crate::token_count::format(totals.output),
            crate::token_count::format(totals.cache_read),
        ),
        theme.chrome,
    );
    let cost = Span::styled(format!(" | ${:.4}", totals.cost), theme.base);
    let worked = app.working_time();
    let time = if !app.is_running()
        && worked.is_zero()
        && totals == UsageTotals::default()
        && app.context_tokens == 0
    {
        Span::default()
    } else {
        Span::styled(format!(" | time {}", format_elapsed(worked)), theme.chrome)
    };

    // Keep at least the context percentage. Shorten context before dropping
    // the token counts, and keep cost on its own if the counts won't fit.
    let compact = Span::styled(format!("ctx {percent}%"), accent);
    let compact_width = 1 + compact.width();
    let full_width = 1 + context.width() + percent_label.width() + maximum.width();
    let totals_width = tokens.width() + cost.width();
    let reserved = [totals_width, cost.width()]
        .into_iter()
        .find(|&group| compact_width + group <= width)
        .unwrap_or(0);
    let full_context = full_width + reserved <= width;

    let mut line = Line::raw(" ");
    if reserved == totals_width {
        line.push_span(tokens);
    }
    if full_context {
        line.push_span(context);
        line.push_span(percent_label);
        line.push_span(maximum);
    } else {
        line.push_span(compact);
    }
    const SEGMENTS: usize = 10;
    if full_context && line.width() + cost.width() + time.width() + 1 + SEGMENTS <= width {
        let filled = percent.min(100) as usize * SEGMENTS / 100;
        line.push_span(" ");
        line.push_span(Span::styled("▰".repeat(filled), accent));
        line.push_span(Span::styled("▱".repeat(SEGMENTS - filled), theme.chrome));
    }
    if line.width() + cost.width() <= width {
        line.push_span(cost);
    }
    if line.width() + time.width() <= width {
        line.push_span(time);
    }
    line
}

fn render_footer(frame: &mut Frame<'_>, app: &App, area: Rect, theme: &Theme) {
    let [status_row, hints_row] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);
    if let Some(focus) = &app.activity_focus {
        let mut position = 0;
        let mut total = 0;
        for (index, cell) in app.transcript.cells().iter().enumerate() {
            if matches!(cell, transcript::Cell::Tool { .. }) {
                total += 1;
                if index == focus.cell {
                    position = total;
                }
            }
        }
        frame.render_widget(
            Line::styled(
                format!("Activity  {position} of {total}"),
                theme.tool_header,
            ),
            status_row,
        );
        let mut keys = Line::default();
        append_hints(
            &mut keys,
            &[
                ("Esc", " back"),
                ("↑↓", " move"),
                ("Enter", " toggle"),
                ("f", " next failure"),
                ("PgUp/PgDn", " scroll"),
                ("Home/End", " first/last"),
            ],
            usize::from(hints_row.width),
            theme,
        );
        frame.render_widget(keys, hints_row);
        return;
    }
    if app.prompt_keys_active()
        && let Some(search) = &app.search
    {
        frame.render_widget(Line::styled(search.status(), theme.tool_header), status_row);
        let mut keys = Line::default();
        append_hints(
            &mut keys,
            &[
                ("Enter", " next"),
                ("↑", " previous"),
                ("Esc", " close"),
                ("Ctrl+End", " latest"),
            ],
            usize::from(hints_row.width),
            theme,
        );
        frame.render_widget(keys, hints_row);
        return;
    }
    frame.render_widget(
        usage_line(app, usize::from(status_row.width), theme),
        status_row,
    );
    if app.prompt_keys_active() {
        render_shortcuts(frame, app, hints_row, theme);
    }
}

fn render_shortcuts(frame: &mut Frame<'_>, app: &App, hints_row: Rect, theme: &Theme) {
    let width = usize::from(hints_row.width);
    let mut keys = Line::default();
    let completion = app.autocomplete.visible().is_some();
    let primary: &[(&str, &str)] = if completion {
        let enter = if !app.bare_hot_reload() {
            " complete"
        } else if app.question.is_some() {
            " answer"
        } else {
            " reload"
        };
        &[
            ("Enter", enter),
            ("Tab", " complete"),
            ("↑↓", " choose"),
            ("Esc", " close"),
        ]
    } else if app.question.is_some() {
        let answer = if app.input.text().trim().is_empty() {
            " pick option"
        } else {
            " answer with text"
        };
        &[
            ("Enter", answer),
            ("↑↓", " choose"),
            ("Shift+Enter", " newline"),
        ]
    } else if app.is_running() {
        if width < 66 {
            &[
                ("Enter", " queue"),
                (app.steer_next_key().0, " next"),
                ("Ctrl+J", " now"),
                ("Esc", " stop"),
            ]
        } else {
            &[
                ("Enter", " queue"),
                (app.steer_next_key().0, " steer next"),
                ("Ctrl+Enter", " steer now"),
                ("Esc", " stop"),
            ]
        }
    } else if !app.input.text().trim().is_empty() {
        &[("Enter", " send"), ("Shift+Enter", " newline")]
    } else {
        &[]
    };
    if app.scroll_from_bottom > 0 {
        append_hints(&mut keys, &[("Ctrl+End", " latest")], width, theme);
    }
    append_hints(&mut keys, primary, width, theme);

    // Reserve room for the version only after fitting the context-specific keys.
    let version = concat!(" v", env!("CARGO_PKG_VERSION"));
    let show_version = keys.width() + version.len() <= width;
    let remaining_width = if show_version {
        width - version.len()
    } else {
        width
    };
    if !completion {
        if app.question.is_some() {
            append_hints(&mut keys, &[("@", " file")], remaining_width, theme);
        } else {
            let mouse = if app.mouse_captured {
                [("Ctrl+O", " copy"), ("Ctrl+Y", " select")]
            } else {
                [("SELECTION MODE", ""), ("Ctrl+Y", " scroll")]
            };
            let general = [
                ("@", " file"),
                ("/", " commands"),
                ("Ctrl+G", " editor"),
                mouse[0],
                mouse[1],
                ("Ctrl+T", " cycle tools"),
                ("Ctrl+R", " reasoning"),
                ("Ctrl+F", " find"),
            ];
            if app
                .transcript
                .cells()
                .iter()
                .rev()
                .any(|cell| matches!(cell, transcript::Cell::Tool { .. }))
            {
                append_hints(&mut keys, &[("F6", " activity")], remaining_width, theme);
            }
            append_hints(&mut keys, &general, remaining_width, theme);
        }
    }
    frame.render_widget(keys, hints_row);
    if show_version {
        let label = Line::from(Span::styled(version, theme.chrome));
        frame.render_widget(label.right_aligned(), hints_row);
    }
}

fn append_hints(
    keys: &mut Line<'static>,
    hints: &[(&'static str, &'static str)],
    width: usize,
    theme: &Theme,
) {
    for &(key, action) in hints {
        let (separator, style) = if keys.spans.is_empty() {
            (" ", theme.prompt)
        } else {
            (" · ", theme.tool_header)
        };
        let hint = Line::from(vec![
            Span::styled(separator, theme.chrome),
            Span::styled(key, style),
            Span::styled(action, theme.chrome),
        ]);
        if keys.width() + hint.width() <= width {
            keys.spans.extend(hint.spans);
        }
    }
}

/// Display name for a thinking level the same lowercase words the
/// /thinking command accepts, so model status and command speak one language.
fn thinking_level_name(level: cupel_core::types::ThinkingLevel) -> &'static str {
    use cupel_core::types::ThinkingLevel;
    match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::XHigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    //! Headless render tests, ratatui's `TestBackend` draws frames into an
    //! in memory buffer, so the full render path is testable without a
    //! terminal (or an API key the Agent is constructed but never run).

    use super::*;
    use crate::app::Status;
    use crate::theme::CUPEL;
    use crate::transcript::{Cell, ToolDisplay, ToolOutcome};
    use cupel_agent::{Agent, AgentEvent, AgentOptions};
    use cupel_coding_agent::modes::SessionMeta;
    use cupel_coding_agent::tools::ask_user::{Answer, AskUserTool, PendingQuestion};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::style::Color;
    use ratatui::style::Modifier;
    use std::sync::Arc;
    use unicode_width::UnicodeWidthStr as _;

    const VERSION_LABEL: &str = concat!("v", env!("CARGO_PKG_VERSION"));

    pub(crate) fn test_app() -> App {
        test_app_in("/tmp")
    }

    /// App rooted at a specific cwd the autocomplete tests point this at
    /// a temp tree with known files.
    fn test_app_in(cwd: &str) -> App {
        let model = cupel_core::catalog::builtin_models().remove(0);
        let registry = Arc::new(cupel_core::provider::Registry::new());
        let agent = Agent::new(AgentOptions::new(model, registry));
        // home, None disables persistence + hooks tests touch no disk.
        let recorder = cupel_coding_agent::session::SessionRecorder::new(
            None,
            std::path::Path::new(cwd),
            "cupel-test",
            "test-model",
        );
        App::new(
            agent,
            SessionMeta {
                model_name: "Test Model".into(),
                provider: "test".into(),
                cwd: cwd.into(),
                templates: Vec::new(),
                // Real builtin catalog so /model and /provider tests exercise
                // the same data the app ships with.
                models: cupel_core::catalog::builtin_models(),
                settings: cupel_coding_agent::settings::Settings::default(),
                home: None,
                startup_warning: None,
                warnings: Vec::new(),
                context_files: Vec::new(),
                skills: Vec::new(),
                plugins: cupel_coding_agent::mcp::Plugins::default(),
                base_system_prompt: String::new(),
            },
            recorder,
        )
    }

    /// A temp project for autocomplete render tests.
    fn autocomplete_cwd(name: &str) -> String {
        let root = std::env::temp_dir().join(format!("cupel-ui-autocomplete-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join("notes.md"), "# notes").unwrap();
        root.display().to_string()
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            app.on_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::Char(c),
                KeyModifiers::NONE,
            )));
        }
    }

    pub(crate) fn draw(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render(frame, app, frame.area(), &CUPEL))
            .unwrap();
        // Flatten the buffer to a string for containment assertions.
        let buffer = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    /// Draw the app and return the style painted at the first occurrence
    /// of `needle`. Panics when the needle is not on screen
    /// that is a failed test either way, and panicking here gives the
    /// missing text message instead of a confusing style mismatch.
    fn style_of(app: &mut App, needle: &str) -> ratatui::style::Style {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| render(frame, app, frame.area(), &CUPEL))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        for y in 0..buffer.area.height {
            let mut row = String::new();
            for x in 0..buffer.area.width {
                row.push_str(buffer[(x, y)].symbol());
            }
            if let Some((prefix, _)) = row.split_once(needle) {
                return buffer[(u16::try_from(prefix.width()).unwrap(), y)].style();
            }
        }
        panic!("needle {needle:?} not on screen");
    }

    #[test]
    fn the_turn_hierarchy_reaches_the_screen() {
        let mut app = test_app();
        app.transcript.push(Cell::User {
            text: "the task".into(),
        });
        app.transcript.push(Cell::Thinking {
            text: "pondering".into(),
            collapsed: false,
        });
        app.transcript.push(Cell::Answer {
            text: "the answer".into(),
        });

        let task = style_of(&mut app, "the task");
        assert_eq!(task.fg, CUPEL.task.fg);
        assert_eq!(task.bg, CUPEL.task.bg);

        assert_eq!(style_of(&mut app, "pondering").fg, CUPEL.reasoning.fg);

        let answer = style_of(&mut app, "the answer");
        assert_eq!(answer.fg, CUPEL.answer.fg);
        assert_eq!(answer.bg, Some(Color::Reset));
        let label = style_of(&mut app, "cupel:");
        assert_eq!(label.fg, CUPEL.answer_label.fg);
        assert_eq!(label.bg, answer.bg);
    }

    #[test]
    fn submitted_markdown_and_syntax_colors_leave_the_editor_literal() {
        let mut app = test_app();
        app.transcript.push(Cell::User {
            text:
                "# User task\nplain **bold** and *italic* with `code`\n```rust\nlet name = \"cupel\"; // note\n```"
                    .into(),
        });
        app.input.insert_str("**draft** `raw`");
        let screen = draw(&mut app, 80, 24);
        assert!(screen.contains("❯ User task"), "{screen}");
        assert!(
            screen.contains("plain bold and italic with code"),
            "{screen}"
        );
        let inline_code = style_of(&mut app, "code");
        assert_eq!(inline_code.fg, CUPEL.md_code.fg);
        assert_eq!(inline_code.bg, CUPEL.task.bg);
        assert!(screen.contains("let name = \"cupel\"; // note"), "{screen}");
        assert!(!screen.contains("```"), "{screen}");
        let prose = style_of(&mut app, "bold");
        assert_eq!(prose.fg, CUPEL.task.fg);
        assert_eq!(prose.bg, CUPEL.task.bg);
        assert!(prose.add_modifier.contains(Modifier::BOLD));
        assert!(
            style_of(&mut app, "italic")
                .add_modifier
                .contains(Modifier::ITALIC)
        );
        assert!(
            screen.contains("**draft** `raw`"),
            "the prompt stays raw:\n{screen}"
        );
        let prompt = style_of(&mut app, "**draft**");
        assert_eq!(prompt.fg, Some(Color::Reset));
        assert_eq!(prompt.bg, Some(Color::Reset));
        assert!(!prompt.add_modifier.contains(Modifier::BOLD));
        let keyword = style_of(&mut app, "let name");
        let string = style_of(&mut app, "cupel\"");
        let comment = style_of(&mut app, "note");
        assert_ne!(keyword.fg, string.fg);
        assert_ne!(string.fg, comment.fg);
        assert_ne!(keyword.fg, comment.fg);
        assert_eq!(keyword.bg, prose.bg);
        app.selected_cell = Some(0);
        for (text, bg) in [("bold", prose.bg), ("let name", keyword.bg)] {
            let selected = style_of(&mut app, text);
            assert_eq!(selected.fg, CUPEL.selected.fg);
            assert_eq!(selected.bg, bg);
        }
    }

    #[test]
    fn responsive_tables_reflow_before_viewport_layout() {
        let mut cells = vec!["ABCDE"; 10];
        cells.push("ZZZZZ");
        let header = format!("| {} |", cells.join(" | "));
        let separator = format!("| {} |", ["-----"; 11].join(" | "));
        let source = format!("{header}\n{separator}\n{header}");
        let mut app = test_app();
        app.transcript.push(Cell::Answer {
            text: source.clone(),
        });
        app.selected_cell = Some(0);

        for width in [80, 120, 80] {
            let screen = draw(&mut app, width, 40);
            assert!(
                screen.contains("ZZZZZ"),
                "last column missing at width {width}:\n{screen}"
            );
            assert!(
                app.last_transcript_lines
                    .iter()
                    .all(|line| line.width() <= usize::from(app.last_transcript_inner.width))
            );
            assert!(app.last_line_cells.iter().all(|cell| *cell == Some(0)));
            assert_eq!(app.transcript.copy_text(0), Some(source.as_str()));
            assert!(
                app.last_transcript_lines
                    .iter()
                    .flat_map(|line| &line.spans)
                    .all(|span| span.style.fg == CUPEL.selected.fg)
            );
        }

        let tail = draw(&mut app, 80, 12);
        assert!(tail.contains("ZZZZZ: ZZZZZ"), "{tail}");
        assert!(app.last_total_lines > usize::from(app.last_transcript_height));
        for _ in 0..app.last_total_lines {
            app.on_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::PageUp,
                KeyModifiers::NONE,
            )));
        }
        let top = draw(&mut app, 80, 12);
        assert_eq!(app.last_top_line, 0);
        assert!(top.contains("cupel:"), "{top}");
        for _ in 0..app.last_total_lines {
            app.on_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::PageDown,
                KeyModifiers::NONE,
            )));
        }
        assert_eq!(app.scroll_from_bottom, 0);
        assert!(draw(&mut app, 80, 12).contains("ZZZZZ: ZZZZZ"));
    }

    #[tokio::test]
    async fn chat_prompts_stand_out_from_the_editor_while_idle_and_working_in_every_theme() {
        use crate::sessions::Sessions;

        let mut app = test_app();
        app.transcript.push(Cell::User {
            text: "submitted prompt".into(),
        });
        app.input.insert_str("draft input");
        let mut sessions = Sessions::new(app);
        for working in [false, true] {
            if working {
                sessions.active_mut().start_run("working prompt");
            }
            for theme in crate::theme::example_themes() {
                sessions.theme = Arc::clone(&theme);
                let editor = sessions_style_of(&mut sessions, "draft input");
                let submitted = sessions_style_of(&mut sessions, "submitted prompt");
                assert_eq!(
                    (submitted.fg, submitted.bg),
                    (theme.task.fg, theme.task.bg.or(Some(Color::Reset))),
                    "{}: submitted prompt uses the task style, working={working}",
                    theme.id,
                );
                assert_eq!(editor.bg, theme.base.bg.or(Some(Color::Reset)));
                assert_ne!(
                    (submitted.fg, submitted.bg),
                    (editor.fg, editor.bg),
                    "{}: submitted prompt stands out from the editor, working={working}",
                    theme.id,
                );
                if working {
                    let current = sessions_style_of(&mut sessions, "working prompt");
                    assert_eq!(
                        (current.fg, current.bg),
                        (submitted.fg, submitted.bg),
                        "{}: current prompt uses the same chat surface",
                        theme.id,
                    );
                }
            }
        }
        let app = sessions.active_mut();
        while app.is_running() {
            let event = app.next_event().await;
            app.on_event(event).await;
        }
    }

    #[test]
    fn prompt_editor_keeps_its_default_background_and_markdown_source() {
        let mut app = test_app();
        app.input.insert_str("**draft**");
        let mut terminal = Terminal::new(TestBackend::new(20, 3)).unwrap();
        terminal
            .draw(|frame| render_input(frame, &mut app, frame.area(), &CUPEL))
            .unwrap();
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(10, 0)
        );
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), "❯");
        for x in 1..20 {
            let cell = &buffer[(x, 0)];
            assert_eq!(cell.fg, Color::Reset);
            assert_eq!(cell.bg, Color::Reset);
            assert!(!cell.modifier.contains(Modifier::BOLD));
        }
        let text: String = (1..10).map(|x| buffer[(x, 0)].symbol()).collect();
        assert_eq!(text, "**draft**", "editing shows the raw source");
    }

    #[test]
    fn prompt_wrapping_and_cursor_use_the_same_inner_width() {
        let mut app = test_app();
        app.input.insert_str("hello brave new world");
        let mut terminal = Terminal::new(TestBackend::new(20, 20)).unwrap();
        terminal
            .draw(|frame| render(frame, &mut app, frame.area(), &CUPEL))
            .unwrap();
        // The wrapped draft occupies the two rows below the model.
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(6, 16)
        );
        let buffer = terminal.backend().buffer();
        let first: String = (1..17).map(|x| buffer[(x, 15)].symbol()).collect();
        let second: String = (1..6).map(|x| buffer[(x, 16)].symbol()).collect();
        assert_eq!(first, "hello brave new ");
        assert_eq!(second, "world");
    }

    #[test]
    fn prompt_fills_the_padded_width_without_growing_an_extra_row() {
        let mut app = test_app();
        app.input.insert_str("abcdefghijklmnopqr");
        let mut terminal = Terminal::new(TestBackend::new(20, 20)).unwrap();
        terminal
            .draw(|frame| render(frame, &mut app, frame.area(), &CUPEL))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let text: String = (0..20).map(|x| buffer[(x, 16)].symbol()).collect();
        assert_eq!(text, "❯abcdefghijklmnopqr ");
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(18, 16)
        );
        assert_eq!(app.last_transcript_inner.height, 12);
    }

    #[test]
    fn prompt_padding_applies_to_empty_input_and_wrapped_lines() {
        let mut app = test_app();
        let mut terminal = Terminal::new(TestBackend::new(20, 20)).unwrap();
        terminal
            .draw(|frame| render(frame, &mut app, frame.area(), &CUPEL))
            .unwrap();
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(1, 16)
        );

        app.input.insert_str("abcdefghijklmnopqrst");
        terminal
            .draw(|frame| render(frame, &mut app, frame.area(), &CUPEL))
            .unwrap();
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(3, 16)
        );
        assert_eq!(
            app.last_transcript_inner.height, 11,
            "wrapped input gets two rows"
        );
        let buffer = terminal.backend().buffer();
        let first: String = (0..20).map(|x| buffer[(x, 15)].symbol()).collect();
        let second: String = (0..20).map(|x| buffer[(x, 16)].symbol()).collect();
        assert_eq!(first, "❯abcdefghijklmnopqr ");
        assert_eq!(second, format!(">st{}", " ".repeat(17)));
    }

    #[test]
    fn welcome_gives_way_to_a_submitted_request_and_editor() {
        let mut app = test_app();
        assert!(!draw(&mut app, 28, 20).contains("/help"));
        assert!(!draw(&mut app, 80, 14).contains("/help"));
        let empty = draw(&mut app, 80, 20);
        assert!(empty.contains("╰──╯  ╰──╯  ╵     ╰───  ╰───"), "{empty}");
        assert!(empty.contains("/help      Commands and keys"), "{empty}");
        assert!(empty.contains("Ask about the code"), "{empty}");
        assert!(app.last_transcript_lines.is_empty());
        app.input.insert_str("draft");
        assert!(!draw(&mut app, 80, 20).contains("/help"));
        app.transcript.push(Cell::User {
            text: "task".into(),
        });
        let screen = draw(&mut app, 80, 20);
        assert!(!screen.contains("Ask about the code"), "{screen}");
        assert!(!screen.contains(" conversation "), "{screen}");
        assert!(!screen.contains(" prompt "), "{screen}");
        assert!(screen.lines().nth(16).unwrap().starts_with("│ ❯ draft"));
        assert_eq!(
            screen.lines().nth(17).unwrap(),
            format!("╰{}╯", "─".repeat(78))
        );
        assert!(
            screen.lines().nth(2).unwrap().starts_with("  ❯ task"),
            "{screen}"
        );
        assert!(screen.lines().next().unwrap().trim().is_empty(), "{screen}");
        assert!(
            screen.lines().nth(13).unwrap().trim().is_empty(),
            "{screen}"
        );
        assert_eq!(app.last_input_inner, Rect::new(4, 16, 74, 1));
        assert_eq!(app.last_transcript_inner, Rect::new(1, 1, 78, 12));
        assert_eq!(style_of(&mut app, "❯ task").fg, CUPEL.prompt.fg);
        assert_eq!(style_of(&mut app, "❯ draft").fg, CUPEL.prompt.fg);
        assert_eq!(style_of(&mut app, "── Test Model").fg, CUPEL.pane_border.fg);
        assert_eq!(style_of(&mut app, "cupel@tmp").fg, CUPEL.prompt.fg);
    }

    #[test]
    fn conversation_padding_remains_when_the_transcript_overflows() {
        let mut app = test_app();
        app.transcript = crate::transcript::Transcript::from_cells(vec![Cell::Answer {
            text: (1..=20)
                .map(|n| format!("line {n}"))
                .collect::<Vec<_>>()
                .join("\n"),
        }]);
        let screen = draw(&mut app, 80, 20);
        assert_eq!(app.last_transcript_inner, Rect::new(1, 1, 78, 12));
        assert!(
            screen.lines().nth(1).unwrap().starts_with(" line 9 "),
            "{screen}"
        );
        assert!(
            screen.lines().nth(12).unwrap().starts_with(" line 20 "),
            "{screen}"
        );
        for y in [0, 13] {
            // The scrollbar may occupy the right edge, text stays inside the padding.
            assert!(
                screen
                    .lines()
                    .nth(y)
                    .unwrap()
                    .chars()
                    .take(79)
                    .all(|c| c == ' '),
                "{screen}"
            );
        }
    }

    #[test]
    fn prompt_handles_small_terminals() {
        for (width, height) in [(6, 6), (10, 10), (20, 12)] {
            let mut app = test_app();
            app.input.insert_str("a long draft on a small terminal");
            let _ = draw(&mut app, width, height);
        }
    }

    #[test]
    fn startup_warning_leads_the_transcript_as_a_notice() {
        let model = cupel_core::catalog::builtin_models().remove(0);
        let registry = Arc::new(cupel_core::provider::Registry::new());
        let recorder = cupel_coding_agent::session::SessionRecorder::new(
            None,
            std::path::Path::new("/tmp"),
            "cupel-test",
            "test-model",
        );
        let mut app = App::new(
            Agent::new(AgentOptions::new(model, registry)),
            SessionMeta {
                model_name: "Test Model".into(),
                provider: "test".into(),
                cwd: "/tmp".into(),
                templates: Vec::new(),
                models: cupel_core::catalog::builtin_models(),
                settings: cupel_coding_agent::settings::Settings::default(),
                home: None,
                startup_warning: Some(
                    "no credentials found - use /provider <name> <api-key>".into(),
                ),
                warnings: Vec::new(),
                context_files: Vec::new(),
                skills: Vec::new(),
                plugins: cupel_coding_agent::mcp::Plugins::default(),
                base_system_prompt: String::new(),
            },
            recorder,
        );
        // First cell is the warning notice the session is usable, not
        // blocked.
        assert!(matches!(
            &app.transcript.cells()[0],
            Cell::Notice { text } if text.contains("no credentials found")
        ));
        let screen = draw(&mut app, 100, 20);
        assert!(
            screen.contains("no credentials found"),
            "warning must render:\n{screen}"
        );
        assert!(!screen.contains("/help      Commands and keys"), "{screen}");
        // Typing and submitting still works (the prompt is queued).
        type_text(&mut app, "hello");
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(app.pending_prompt.is_some(), "session accepts prompts");
    }

    #[test]
    fn configuration_warnings_render_as_notices_once() {
        let app = test_app();
        let mut meta = app.meta;
        meta.warnings = vec![
            "warning: ignoring settings file: broken JSON".into(),
            "warning: ignoring invalid bash-deny pattern".into(),
        ];
        let mut app = App::new(app.agent, meta, app.recorder);
        assert!(app.meta.warnings.is_empty(), "notices consume the warnings");
        for _ in 0..2 {
            let screen = draw(&mut app, 100, 20);
            assert!(screen.contains("ignoring settings file"), "{screen}");
            assert!(screen.contains("invalid bash-deny pattern"), "{screen}");
        }
        assert_eq!(app.transcript.cells().len(), 2);
        assert!(
            app.transcript
                .cells()
                .iter()
                .all(|cell| matches!(cell, Cell::Notice { .. }))
        );
        assert!(
            app.agent.state().messages.is_empty(),
            "warnings are UI-only"
        );
    }

    #[test]
    fn removed_review_command_is_literal_text() {
        let mut app = test_app();
        assert!(
            !cupel_coding_agent::commands::BUILTIN_COMMANDS
                .iter()
                .any(|command| command.name == "review")
        );
        for text in ["/review", "/review missing.rs", "/review --diff"] {
            type_text(&mut app, text);
            app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
            app.on_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            )));
            assert_eq!(app.pending_prompt.take().as_deref(), Some(text));
        }
    }

    #[tokio::test]
    async fn mcp_export_stays_local_and_reports_an_unknown_id() {
        let mut app = test_app();
        type_text(&mut app, "/mcp-export unknown 'artifact copy.json'");
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(app.pending_prompt.is_none());
        let (id, path) = app.pending_mcp_export.take().unwrap();
        assert_eq!(id, "unknown");
        assert_eq!(
            path,
            std::path::Path::new(&app.meta.cwd).join("artifact copy.json")
        );
        app.export_mcp_artifact(&id, &path).await;
        assert!(app.agent.state().messages.is_empty());
        assert!(has_notice(
            &app,
            "MCP artifact is missing or expired in this session"
        ));
    }

    #[test]
    fn footer_omits_the_internal_session_key() {
        let mut app = test_app();
        let screen = draw(&mut app, 100, 20);
        assert!(
            !screen.contains("cupel-test"),
            "internal session key leaked into footer:\n{screen}"
        );
    }

    #[test]
    fn footer_shows_total_working_time() {
        use std::time::{Duration, Instant};

        let mut app = test_app();
        assert!(!app.is_running());
        assert_eq!(app.working_time(), Duration::ZERO);
        assert!(!draw(&mut app, 120, 20).contains(" | time 0s"));
        app.session_work_time = Duration::from_secs(65);
        for width in [80, 120, 200] {
            let screen = draw(&mut app, width, 20);
            let status_row = screen.lines().nth(18).expect("footer status row");
            assert!(status_row.contains(" | time 1m 05s"), "{screen}");
        }

        app.run_started = Some(Instant::now().checked_sub(Duration::from_secs(60)).unwrap());
        let screen = draw(&mut app, 120, 20);
        assert!(screen.contains(" | time 2m 05s"), "{screen}");
    }

    #[tokio::test]
    async fn working_time_survives_in_place_reload_but_resets_for_new_sessions() {
        use crate::app::ReloadTarget;
        use std::time::Duration;

        let mut app = test_app();
        let worked = Duration::from_secs(65);
        app.session_work_time = worked;
        let app = app.hot_reload(ReloadTarget::Current).await;
        assert_eq!(app.working_time(), worked);
        let app = app.hot_reload(ReloadTarget::New).await;
        assert_eq!(app.working_time(), Duration::ZERO);
    }

    #[tokio::test]
    async fn working_time_accumulates_runs_and_freezes_when_idle() {
        use std::time::{Duration, Instant};

        let mut app = test_app();
        for _ in 0..2 {
            app.start_run("work");
            app.run_started = Some(Instant::now().checked_sub(Duration::from_secs(30)).unwrap());
            while app.is_running() {
                let event = app.next_event().await;
                app.on_event(event).await;
            }
            let worked = app.working_time();
            assert_eq!(worked, app.session_work_time);
            app.tick();
            assert_eq!(app.working_time(), worked, "idle time must not be counted");
        }
        assert!(app.working_time() >= Duration::from_secs(60));
        assert!(app.working_time() < Duration::from_secs(61));
    }

    #[tokio::test]
    async fn working_time_is_retained_when_the_event_stream_closes() {
        use std::time::{Duration, Instant};

        let mut app = test_app();
        app.run_started = Some(Instant::now().checked_sub(Duration::from_secs(30)).unwrap());
        app.on_agent_event(None).await;
        let worked = app.working_time();
        assert!(worked >= Duration::from_secs(30));
        assert!(app.run_started.is_none());
        app.on_agent_event(None).await;
        assert_eq!(
            app.working_time(),
            worked,
            "a run must only be counted once"
        );
    }

    #[test]
    fn footer_omits_run_status() {
        for running in [false, true] {
            let mut app = test_app();
            let (events, _sink) = cupel_agent::agent_loop::agent_event_channel();
            app.run_events = running.then_some(events);
            for width in [80, 120, 200] {
                let screen = draw(&mut app, width, 20);
                let status_row = screen.lines().nth(18).expect("footer status row");
                let hints = screen.lines().last().unwrap();
                assert!(
                    status_row.starts_with(" 0 in · 0 out · 0 cached | ctx "),
                    "{screen}"
                );
                assert!(status_row.contains(" | $0.0000"), "{screen}");
                if running {
                    assert!(status_row.contains(" | time 0s"), "{screen}");
                    assert!(
                        hints.starts_with(
                            " Enter queue · Ctrl+N steer next · Ctrl+Enter steer now · Esc stop"
                        ),
                        "{screen}"
                    );
                } else {
                    assert!(!status_row.contains(" | time"), "{screen}");
                    assert!(!hints.contains("steer"), "{screen}");
                }
            }
        }
    }

    #[test]
    fn footer_ends_the_hints_row_with_the_version_after_a_gap() {
        let mut app = test_app();
        type_text(&mut app, "draft");
        // The leading space is the gap; at 80 columns the hints are cut
        // off, and the cut must not touch the label.
        let version_suffix = format!(" v{}", env!("CARGO_PKG_VERSION"));
        for mouse_captured in [true, false] {
            app.mouse_captured = mouse_captured;
            for width in [80, 140, 200] {
                let screen = draw(&mut app, width, 20);
                let hints_row = screen.lines().last().expect("hints row");
                assert!(
                    hints_row.starts_with(" Enter send · Shift+Enter newline"),
                    "{screen}"
                );
                assert!(!hints_row.contains("steer"), "{screen}");
                assert!(hints_row.ends_with(&version_suffix), "{screen}");
                if width == 200 {
                    let mouse_hint = if mouse_captured {
                        "Ctrl+Y select"
                    } else {
                        "Ctrl+Y scroll"
                    };
                    assert!(hints_row.contains(mouse_hint), "{screen}");
                }
            }
        }
        let screen = draw(&mut app, 15, 20);
        assert_eq!(screen.lines().last().unwrap().trim(), "Enter send");
    }

    #[test]
    fn footer_groups_expansion_hints_and_omits_obsolete_hints() {
        for mouse_captured in [true, false] {
            for question_open in [false, true] {
                let mut app = test_app();
                app.mouse_captured = mouse_captured;
                let _answer = question_open.then(|| open_question(&mut app));
                let screen = draw(&mut app, 240, 20);
                let hints_row = screen.lines().last().expect("hints row");
                assert!(!hints_row.contains("drag select"), "{screen}");
                if !question_open {
                    assert!(
                        hints_row.contains("Ctrl+T cycle tools · Ctrl+R reasoning"),
                        "{screen}"
                    );
                    let selection_hints = if mouse_captured {
                        "Ctrl+O copy · Ctrl+Y select"
                    } else {
                        "SELECTION MODE · Ctrl+Y scroll"
                    };
                    assert!(hints_row.contains(selection_hints), "{screen}");
                }
                for hint in ["esc abort", "ctrl+enter newline", "alt+enter", "ctrl+b"] {
                    assert!(!hints_row.contains(hint), "unexpected {hint}:\n{screen}");
                }
            }
        }
    }

    #[test]
    fn footer_hints_at_commands_only_outside_questions() {
        for mouse_captured in [true, false] {
            for question_open in [false, true] {
                let mut app = test_app();
                app.mouse_captured = mouse_captured;
                let _answer = question_open.then(|| open_question(&mut app));
                let screen = draw(&mut app, 240, 20);
                let hints_row = screen.lines().last().expect("hints row");
                assert!(hints_row.contains("@ file"), "{screen}");
                assert_eq!(hints_row.contains("/ commands"), !question_open, "{screen}");
            }
        }
    }

    #[test]
    fn sessions_command_lists_this_projects_opening_prompts_without_keys() {
        // A home backed recorder (unlike test_app's disabled one) so the
        // listing has a real sessions dir to read.
        let root = std::env::temp_dir().join("cupel-ui-session-list");
        let _ = std::fs::remove_dir_all(&root);
        let (home, cwd) = (root.join("home"), root.join("proj"));
        std::fs::create_dir_all(&cwd).unwrap();
        let recorder = cupel_coding_agent::session::SessionRecorder::new(
            Some(home),
            &cwd,
            "cupel-current",
            "test-model",
        );
        // Pre write an older session the listing must show alongside.
        let dir = recorder.sessions_dir().unwrap().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("cupel-old.jsonl"),
            format!(
                "{}\n{}\n",
                serde_json::json!({"version": 1, "sessionId": "cupel-old", "cwd": cwd.display().to_string(), "model": "test-model", "startedAt": 1_000}),
                serde_json::to_string(&cupel_agent::AgentMessage::user_text("find the bug")).unwrap(),
            ),
        )
        .unwrap();

        let model = cupel_core::catalog::builtin_models().remove(0);
        let registry = Arc::new(cupel_core::provider::Registry::new());
        let mut app = App::new(
            Agent::new(AgentOptions::new(model, registry)),
            SessionMeta {
                model_name: "Test Model".into(),
                provider: "test".into(),
                cwd: cwd.display().to_string(),
                templates: Vec::new(),
                models: cupel_core::catalog::builtin_models(),
                settings: cupel_coding_agent::settings::Settings::default(),
                home: None,
                startup_warning: None,
                warnings: Vec::new(),
                context_files: Vec::new(),
                skills: Vec::new(),
                plugins: cupel_coding_agent::mcp::Plugins::default(),
                base_system_prompt: String::new(),
            },
            recorder,
        );

        type_text(&mut app, "/sessions");
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));

        let notice = app
            .transcript
            .cells()
            .iter()
            .find_map(|c| match c {
                Cell::Notice { text } => Some(text.clone()),
                _ => None,
            })
            .expect("listing notice");
        assert!(!notice.contains("cupel-current"), "{notice}");
        assert!(!notice.contains("cupel-old"), "{notice}");
        assert!(notice.contains("find the bug"), "label = first prompt");
        assert!(notice.contains("1970-01-01"), "startedAt 1000ms date");
    }

    #[test]
    fn sessions_command_filters_opening_prompts() {
        let root = std::env::temp_dir().join("cupel-ui-session-search");
        let _ = std::fs::remove_dir_all(&root);
        let mut app = test_app_with_home(&root, "cupel-current");
        let home = root.join("home");
        let cwd = root.join("proj");
        for (key, prompt) in [("old", "Find the login bug"), ("other", "update docs")] {
            let mut recorder = cupel_coding_agent::session::SessionRecorder::new(
                Some(home.clone()),
                &cwd,
                key,
                "test-model",
            );
            recorder.record(&cupel_agent::AgentMessage::user_text(prompt));
        }
        submit_command(&mut app, "/sessions LOGIN bug");
        let [Cell::Notice { text }] = app.transcript.cells() else {
            panic!("expected session search results");
        };
        assert!(text.contains("sessions for this project (1)"), "{text}");
        assert!(text.contains("Find the login bug"), "{text}");
        assert!(!text.contains("update docs"), "{text}");
        assert!(app.pending_prompt.is_none());
        assert!(app.pending_reload.is_none());
    }

    #[test]
    fn sessions_command_accepts_trailing_whitespace() {
        for command in ["/sessions", "/sessions   ", "/sessions\t"] {
            let mut app = test_app();
            submit_command(&mut app, command);

            let [Cell::Notice { text }] = app.transcript.cells() else {
                panic!("expected only a session-listing notice for {command:?}");
            };
            assert!(text.contains("/hot-reload <prompt search>"), "{text}");
            assert!(!text.contains("cupel-test"), "{text}");
            assert!(text.contains("session persistence is disabled"), "{text}");
        }
    }

    /// App with a real home + cwd on disk, for reload/resume tests.
    pub(crate) fn test_app_with_home(root: &std::path::Path, session_id: &str) -> App {
        let (home, cwd) = (root.join("home"), root.join("proj"));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let recorder = cupel_coding_agent::session::SessionRecorder::new(
            Some(home.clone()),
            &cwd,
            session_id,
            "test-model",
        );
        let model = cupel_core::catalog::builtin_models().remove(0);
        let registry = Arc::new(cupel_core::provider::Registry::new());
        App::new(
            Agent::new(AgentOptions::new(model, registry)),
            SessionMeta {
                model_name: "Test Model".into(),
                provider: "test".into(),
                cwd: cwd.display().to_string(),
                templates: Vec::new(),
                models: cupel_core::catalog::builtin_models(),
                settings: cupel_coding_agent::settings::Settings::default(),
                home: Some(home),
                startup_warning: None,
                warnings: Vec::new(),
                context_files: Vec::new(),
                skills: Vec::new(),
                plugins: cupel_coding_agent::mcp::Plugins::default(),
                base_system_prompt: String::new(),
            },
            recorder,
        )
    }

    async fn with_discovered_plugins(mut app: App) -> App {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let event = app.next_event().await;
                let installed = matches!(
                    event,
                    crate::app::AppEvent::Startup(crate::startup::Event::Mcp(_))
                );
                app.on_event(event).await;
                if installed {
                    return app;
                }
            }
        })
        .await
        .expect("MCP discovery finished")
    }

    async fn reload_with_plugins(app: App, target: crate::app::ReloadTarget) -> App {
        with_discovered_plugins(app.hot_reload(target).await).await
    }

    #[tokio::test]
    async fn hot_reload_completes_the_opening_prompt_without_reading_the_tail() {
        use std::io::Write as _;
        use std::time::Duration;

        let root = tempfile::tempdir().unwrap();
        let mut app = test_app_with_home(root.path(), "completion");
        let dir = app.recorder.sessions_dir().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        let value = format!("{} find the 登录 bug", "é".repeat(65));
        let header = serde_json::json!({"version": 1, "sessionId": "saved",
            "cwd": app.meta.cwd, "model": "test-model", "startedAt": 0});
        let opening = serde_json::json!({"role": "user", "timestamp": 0, "content": [
            {"type": "text", "text": "é".repeat(65)},
            {"type": "text", "text": "find  the\n登录 bug"},
        ]});
        let path = dir.join("saved.jsonl");
        let mut file = std::fs::File::create(&path).unwrap();
        writeln!(file, "{header}\n{opening}").unwrap();
        file.write_all(b"\xff\n").unwrap();
        assert!(cupel_coding_agent::session::load_transcript(&path).is_err());

        type_text(&mut app, "/hot-reload find the 登录");
        let event = tokio::time::timeout(Duration::from_secs(3), app.next_event())
            .await
            .expect("opening prompt completion loads on demand");
        app.on_event(event).await;
        let (rows, _) = app.autocomplete.visible().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].value, value);
        assert_eq!(rows[0].display, format!("1970-01-01  {}", "é".repeat(60)));
    }

    #[tokio::test]
    async fn hot_reload_command_resumes_the_latest_without_selecting_a_suggestion() {
        use crate::app::ReloadTarget;
        use cupel_coding_agent::session::SessionRecorder;
        use std::time::{Duration, SystemTime};

        let root = std::env::temp_dir().join("cupel-ui-hotreload-latest");
        let _ = std::fs::remove_dir_all(&root);
        let mut app = test_app_with_home(&root, "cupel-current");
        app.recorder
            .record(&cupel_agent::AgentMessage::user_text("current prompt"));

        let mut latest = SessionRecorder::new(
            app.meta.home.clone(),
            std::path::Path::new(&app.meta.cwd),
            "cupel-latest",
            "test-model",
        );
        latest.record(&cupel_agent::AgentMessage::user_text("latest prompt"));
        std::fs::File::options()
            .write(true)
            .open(latest.transcript().unwrap())
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(10))
            .unwrap();
        drop(latest);

        type_text(&mut app, "/hot-reload");
        assert!(app.autocomplete.visible().is_some());
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        let target = app.pending_reload.take().expect("Enter requested a reload");
        assert_eq!(target, ReloadTarget::Latest);
        let mut app = app.hot_reload(target).await;
        assert_eq!(app.recorder.session_id(), "cupel-latest");
        assert!(app.transcript.cells().iter().any(|cell| matches!(
            cell,
            Cell::User { text } if text == "latest prompt"
        )));

        // Once the latest is open, bare reload must be in place.
        app.session_work_time = Duration::from_secs(3);
        let mut app = app.hot_reload(ReloadTarget::Latest).await;
        assert_eq!(app.session_work_time, Duration::from_secs(3));

        run_command(&mut app, "/hot-reload current prompt");
        assert_eq!(
            app.pending_reload,
            Some(ReloadTarget::Resume("current prompt".into()))
        );
    }

    #[test]
    fn new_command_requests_a_rebuild_only_when_idle() {
        let mut app = test_app();
        run_command(&mut app, "/new");
        assert_eq!(app.pending_reload, Some(crate::app::ReloadTarget::New));
        assert_eq!(app.recorder.session_id(), "cupel-test", "rebuild is async");

        app.pending_reload = None;
        let (events, _sink) = cupel_agent::agent_loop::agent_event_channel();
        app.run_events = Some(events);
        run_command(&mut app, "/new");
        assert!(app.pending_reload.is_none());
        assert_eq!(app.recorder.session_id(), "cupel-test");
        assert!(app.transcript.cells().iter().any(|cell| matches!(
            cell,
            Cell::Notice { text } if text.contains("cannot start a new session while the agent is working")
        )));
    }

    #[tokio::test]
    async fn clear_hides_old_output_but_preserves_context_for_the_next_prompt() {
        use crate::text_selection::{Point, TextSelection};
        use cupel_agent::AgentMessage;
        use cupel_core::event_stream::{AssistantMessageStream, assistant_message_channel};
        use cupel_core::provider::{Provider, Registry};
        use cupel_core::types::{
            Context, Message, Model, StopReason, StreamOptions, UserContentBody,
        };

        struct RecallProvider;

        impl Provider for RecallProvider {
            fn api(&self) -> &str {
                "mock"
            }

            fn stream(
                &self,
                _model: &Model,
                context: Context,
                _options: StreamOptions,
            ) -> AssistantMessageStream {
                let text = if context.messages.iter().any(|message| {
                    matches!(message, Message::User(user)
                        if matches!(&user.content, UserContentBody::Text(text) if text == "remember lilac"))
                }) {
                    "I remember lilac"
                } else {
                    "I lost the context"
                };
                let AgentMessage::Llm(Message::Assistant(message)) =
                    assistant_message(text, StopReason::Stop, 100)
                else {
                    panic!("expected an assistant reply from the test fixture");
                };
                let (stream, sink) = assistant_message_channel();
                assert!(sink.text_delta(0, text.into()));
                assert!(sink.done(StopReason::Stop, message));
                stream
            }
        }

        let root = std::env::temp_dir().join("cupel-ui-clear-output");
        let _ = std::fs::remove_dir_all(&root);
        let mut app = test_app_with_home(&root, "cupel-clear");
        let mut model = app.agent.state().model;
        model.api = "mock".into();
        let mut registry = Registry::new();
        registry.register(Arc::new(RecallProvider));
        let old_message = AgentMessage::user_text("remember lilac");
        let mut options = AgentOptions::new(model, Arc::new(registry));
        options.session_id = Some(app.recorder.session_id().into());
        options.messages.push(old_message.clone());
        app.agent = Agent::new(options);
        app.recorder.before_prompt("remember lilac").await;
        app.recorder.record(&old_message);
        let path = app.recorder.transcript().unwrap().to_path_buf();
        let old_contents = std::fs::read(&path).unwrap();
        app.transcript.push(Cell::User {
            text: "remember lilac".into(),
        });
        assert!(draw(&mut app, 80, 24).contains("remember lilac"));
        app.selected_cell = Some(0);
        app.text_selection = Some(TextSelection::new(Point { row: 1, column: 1 }, 1));
        app.transcript.toggle_all_reasoning();
        app.context_tokens = 90;
        app.totals.input = 100;

        run_command(&mut app, "/clear");

        assert!(app.transcript.cells().is_empty());
        assert!(app.selected_cell.is_none() && app.text_selection.is_none());
        assert!(app.last_line_cells.is_empty() && app.last_transcript_lines.is_empty());
        assert!(app.transcript.reasoning_collapsed());
        assert_eq!(app.context_tokens, 90);
        assert_eq!(app.totals.input, 100);
        assert!(app.pending_reload.is_none() && app.pending_prompt.is_none());
        assert_eq!(app.recorder.session_id(), "cupel-clear");
        assert_eq!(std::fs::read(&path).unwrap(), old_contents);
        assert!(!draw(&mut app, 80, 24).contains("remember lilac"));

        submit_paste(&mut app, "what color?");
        let prompt = app.pending_prompt.take().unwrap();
        app.recorder.before_prompt(&prompt).await;
        app.start_run(&prompt);
        while app.is_running() {
            let event = app.next_event().await;
            app.on_event(event).await;
        }
        let screen = draw(&mut app, 80, 24);
        assert!(screen.contains("I remember lilac"), "{screen}");
        assert!(!screen.contains("❯ remember lilac"), "{screen}");
        let (header, messages) = cupel_coding_agent::session::load_transcript(&path).unwrap();
        assert_eq!(header.session_id, "cupel-clear");
        assert_eq!(messages.first(), Some(&old_message));
        assert_eq!(messages.len(), 3, "old prompt, follow-up and its reply");
        app.recorder.end_session().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clear_leaves_the_transcript_intact_with_arguments_or_during_a_run() {
        let mut app = test_app();
        app.transcript.append_assistant("part of a reply");
        submit_paste(&mut app, "/clear extra");
        assert!(has_notice(&app, "usage: /clear (no arguments)"));

        let (events, _sink) = cupel_agent::agent_loop::agent_event_channel();
        app.run_events = Some(events);
        run_command(&mut app, "/clear");

        assert!(has_notice(
            &app,
            "cannot clear output while the agent is working"
        ));
        assert!(matches!(
            app.transcript.cells().first(),
            Some(Cell::Assistant { text }) if text == "part of a reply"
        ));
        assert!(app.is_running());
        assert!(app.agent.pending_inputs().is_empty());
    }

    #[tokio::test]
    async fn new_session_rotates_transcripts_without_restoring_old_history() {
        use cupel_coding_agent::session::{find_latest, load_transcript};

        let root = std::env::temp_dir().join("cupel-ui-new-session");
        let _ = std::fs::remove_dir_all(&root);
        let mut app = test_app_with_home(&root, "cupel-old");
        let old_message = cupel_agent::AgentMessage::user_text("old conversation");
        let mut options = AgentOptions::new(app.agent.state().model, app.agent.registry());
        options.session_id = Some("cupel-old".into());
        options.messages = vec![old_message.clone()];
        app.agent = Agent::new(options);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for event in ["session-start", "stop", "session-end"] {
                let dir = root.join("home/hooks").join(event);
                std::fs::create_dir_all(&dir).unwrap();
                let script = dir.join("record");
                std::fs::write(
                    &script,
                    "#!/bin/sh\ncat >> lifecycle.jsonl\nprintf '\\n' >> lifecycle.jsonl\n",
                )
                .unwrap();
                std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }

        app.recorder.before_prompt("old conversation").await;
        app.on_agent_event(Some(AgentEvent::MessageEnd {
            message: old_message.clone(),
        }))
        .await;
        app.recorder.on_agent_end();
        app.agent
            .follow_up(cupel_agent::AgentMessage::user_text("old queued prompt"));
        app.agent
            .steer_next(cupel_agent::AgentMessage::user_text("old steer"));
        app.selected_cell = Some(0);
        app.totals.input = 100;
        app.context_tokens = 100;
        app.scroll_from_bottom = 10;
        let dir = app.recorder.sessions_dir().unwrap().to_path_buf();
        let old_path = dir.join("cupel-old.jsonl");
        let old_contents = std::fs::read_to_string(&old_path).unwrap();

        run_command(&mut app, "/new");
        // Mirror the event loop's async handling of a requested rebuild.
        if let Some(target) = app.pending_reload.take() {
            app = app.hot_reload(target).await;
        }
        assert_eq!(app.recorder.session_id(), "cupel-old");
        assert_eq!(pending_text(&app), ["old steer", "old queued prompt"]);
        assert_eq!(std::fs::read_to_string(&old_path).unwrap(), old_contents);
        assert!(app.transcript.cells().iter().any(|cell| matches!(cell, Cell::Notice { text } if text.contains("idle work and empty prompt queues"))));
        // Explicit cancellation restores the accepted text before a separate idle reset.
        app.abort_run();
        assert_eq!(app.input.text(), "old steer\n\nold queued prompt");
        assert!(app.agent.pending_inputs().is_empty());
        assert!(app.agent.take_follow_up().is_none());
        assert_eq!(app.input.submit(), "old steer\n\nold queued prompt");
        run_command(&mut app, "/new");
        if let Some(target) = app.pending_reload.take() {
            app = app.hot_reload(target).await;
        }
        let new_id = app.recorder.session_id().to_string();
        assert_ne!(new_id, "cupel-old");
        assert!(app.agent.state().messages.is_empty());
        assert!(app.agent.take_follow_up().is_none());
        assert!(app.agent.pending_inputs().is_empty());
        assert!(app.selected_cell.is_none());
        assert_eq!(app.totals.input, 0);
        assert_eq!(app.context_tokens, 0);
        assert_eq!(app.scroll_from_bottom, 0);
        assert!(
            !app.transcript
                .cells()
                .iter()
                .any(|cell| matches!(cell, Cell::User { .. }))
        );
        let new_path = dir.join(format!("{new_id}.jsonl"));
        assert!(
            !new_path.exists(),
            "new transcript stays lazy until a prompt"
        );

        // Further work belongs only to the fresh session. Ensure its mtime
        // differs even on filesystems with millisecond timestamp resolution.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let new_message = cupel_agent::AgentMessage::user_text("new conversation");
        app.recorder.before_prompt("new conversation").await;
        app.on_agent_event(Some(AgentEvent::MessageEnd {
            message: new_message.clone(),
        }))
        .await;
        app.recorder.end_session().await;
        drop(app);

        assert_eq!(std::fs::read_to_string(&old_path).unwrap(), old_contents);
        assert_eq!(load_transcript(&old_path).unwrap().1, vec![old_message]);
        let latest = find_latest(Some(&root.join("home")), &root.join("proj")).unwrap();
        assert_eq!(latest, new_path, "bare --resume selects the new session");
        let (header, messages) = load_transcript(&latest).unwrap();
        assert_eq!(header.session_id, new_id);
        assert_eq!(messages, vec![new_message]);

        #[cfg(unix)]
        {
            let events: Vec<serde_json::Value> =
                std::fs::read_to_string(root.join("proj/lifecycle.jsonl"))
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
            let expected = [
                ("session-start", "cupel-old"),
                ("stop", "cupel-old"),
                ("session-end", "cupel-old"),
                ("session-start", new_id.as_str()),
                ("session-end", new_id.as_str()),
            ];
            assert_eq!(events.len(), expected.len());
            for (event, (name, id)) in events.iter().zip(expected) {
                assert_eq!(event["event"], name);
                assert_eq!(event["sessionId"], id);
                assert_eq!(
                    event["sessionRef"],
                    dir.join(format!("{id}.jsonl")).display().to_string()
                );
            }
        }
    }

    #[tokio::test]
    async fn new_session_preserves_runtime_configuration() {
        let root = std::env::temp_dir().join("cupel-ui-new-runtime");
        let _ = std::fs::remove_dir_all(&root);
        let mut app = test_app_with_home(&root, "cupel-current");
        let model = acme_model();
        app.agent.set_model(model.clone());
        app.agent
            .set_thinking_level(Some(cupel_core::types::ThinkingLevel::High));
        app.meta.base_system_prompt = "old base".into();
        app.agent
            .set_system_prompt("old base\n\nPRESET RULES".into());
        app.session_keys.insert("acme".into(), "entered-key".into());
        app.mouse_captured = false;
        std::fs::write(
            root.join("home/settings.json"),
            r#"{"providers": {"acme": "from-disk"}, "model": {"default": {
                "provider": "anthropic", "model": "claude-haiku-5-5",
                "thinkingLevel": "low", "prompt": "PRESET RULES"}}}"#,
        )
        .unwrap();
        std::fs::write(root.join("home/AGENTS.md"), "FRESH CONTEXT").unwrap();

        run_command(&mut app, "/new");
        let target = app.pending_reload.take().expect("new session requested");
        let app = app.hot_reload(target).await;
        let state = app.agent.state();
        assert_eq!(state.model, model);
        assert_eq!(
            state.thinking_level,
            Some(cupel_core::types::ThinkingLevel::High)
        );
        assert_eq!(state.system_prompt, app.meta.system_prompt());
        assert!(state.system_prompt.contains("FRESH CONTEXT"));
        assert!(!state.system_prompt.contains("PRESET RULES"));
        assert_eq!(app.agent.api_key(), Some("entered-key"));
        assert_eq!(
            app.session_keys.get("acme").map(String::as_str),
            Some("entered-key")
        );
        assert_eq!(app.meta.settings.api_key("acme"), Some("from-disk"));
        assert!(!app.mouse_captured);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hot_reload_current_preserves_recorder_lifecycle_and_pending_hooks() {
        use crate::app::ReloadTarget;
        use std::os::unix::fs::PermissionsExt as _;
        use std::time::Duration;

        for next_prompt in [false, true] {
            let root =
                std::env::temp_dir().join(format!("cupel-ui-hotreload-lifecycle-{next_prompt}"));
            let _ = std::fs::remove_dir_all(&root);
            let mut app = test_app_with_home(&root, "cupel-current");
            for event in ["session-start", "user-prompt-submit", "stop", "session-end"] {
                let dir = root.join("home/hooks").join(event);
                std::fs::create_dir_all(&dir).unwrap();
                let script = dir.join("record");
                let gate = if event == "stop" {
                    ": > stop-started\nwhile [ ! -e release-stop ]; do sleep 0.01; done\n"
                } else {
                    ""
                };
                std::fs::write(
                    &script,
                    format!(
                        "#!/bin/sh\n{gate}cat >> lifecycle.jsonl\nprintf '\\n' >> lifecycle.jsonl\n"
                    ),
                )
                .unwrap();
                std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();
            }

            app.recorder.before_prompt("first prompt").await;
            app.recorder.on_agent_end();
            tokio::time::timeout(Duration::from_secs(5), async {
                while !root.join("proj/stop-started").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("stop hook started");

            let mut app = app.hot_reload(ReloadTarget::Current).await;
            assert_eq!(app.recorder.session_id(), "cupel-current");
            let mut completion = tokio::spawn(async move {
                if next_prompt {
                    app.recorder.before_prompt("next prompt").await;
                }
                app.recorder.end_session().await;
            });
            let waiting_for_stop =
                tokio::time::timeout(Duration::from_millis(100), &mut completion)
                    .await
                    .is_err();
            std::fs::write(root.join("proj/release-stop"), "").unwrap();
            if waiting_for_stop {
                tokio::time::timeout(Duration::from_secs(5), completion)
                    .await
                    .expect("hook chain settled")
                    .unwrap();
            }
            assert!(waiting_for_stop, "reload must retain the pending stop hook");

            let events: Vec<serde_json::Value> =
                std::fs::read_to_string(root.join("proj/lifecycle.jsonl"))
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
            let mut expected = vec!["session-start", "user-prompt-submit", "stop"];
            if next_prompt {
                expected.push("user-prompt-submit");
            }
            expected.push("session-end");
            assert_eq!(events.len(), expected.len(), "one session lifecycle");
            for (event, name) in events.iter().zip(expected) {
                assert_eq!(event["event"], name, "hook order survives reload");
                assert_eq!(event["sessionId"], "cupel-current");
            }
        }
    }

    #[tokio::test]
    async fn hot_reload_current_appends_only_the_agents_delta() {
        use crate::app::ReloadTarget;
        use cupel_coding_agent::resources::{CONTEXT_UPDATE_MARKER, ContextFile};

        let root = std::env::temp_dir().join("cupel-ui-hotreload-delta");
        let _ = std::fs::remove_dir_all(&root);
        // Ten rules, far enough apart that the unified diff's 2 line
        // context radius provably excludes the untouched start of the file.
        let original: String = (1..=10).fold(String::new(), |mut s, i| {
            use std::fmt::Write as _;
            let _ = writeln!(s, "RULE {i}");
            s
        });
        let mut app = test_app_with_home(&root, "cupel-current");
        std::fs::write(root.join("home/AGENTS.md"), &original).unwrap();
        // The session start baseline the delta will diff against.
        app.meta.context_files = vec![ContextFile {
            path: root.join("home/AGENTS.md"),
            content: original.clone(),
        }];
        // Some history that must survive the reload.
        app.agent = {
            let model = cupel_core::catalog::builtin_models().remove(0);
            let registry = Arc::new(cupel_core::provider::Registry::new());
            let mut options = AgentOptions::new(model, registry);
            options.messages = vec![cupel_agent::AgentMessage::user_text("earlier prompt")];
            Agent::new(options)
        };

        // Edit one rule mid session.
        let edited = original.replace("RULE 6", "RULE 6 (amended)");
        std::fs::write(root.join("home/AGENTS.md"), &edited).unwrap();

        let app = app.hot_reload(ReloadTarget::Current).await;

        // The session continues, same id, history intact.
        assert_eq!(app.recorder.session_id(), "cupel-current");
        let messages = app.agent.state().messages;
        assert_eq!(messages.len(), 2, "history + appended delta");
        // The system prompt was not rebuilt (test agent starts with an
        // empty one re embedding would have injected the rules).
        assert!(!app.agent.state().system_prompt.contains("RULE"));
        // The appended message is the delta, not the whole file, the
        // changed line travels, distant unchanged lines do not.
        let cupel_agent::AgentMessage::Llm(cupel_core::types::Message::User(user)) = &messages[1]
        else {
            panic!("delta should be a user message");
        };
        let cupel_core::types::UserContentBody::Text(delta) = &user.content else {
            panic!("delta should be text");
        };
        assert!(delta.starts_with(CONTEXT_UPDATE_MARKER));
        assert!(delta.contains("+RULE 6 (amended)"), "{delta}");
        assert!(delta.contains("-RULE 6\n"), "{delta}");
        assert!(
            !delta.contains("RULE 1\n"),
            "far lines must not travel: {delta}"
        );
        assert!(
            app.transcript.cells().iter().any(|c| matches!(
                c,
                Cell::Notice { text } if text.contains("reloaded in place")
            )),
            "in-place notice shown"
        );

        // Reload again with no further edits, nothing new is appended.
        let app = app.hot_reload(ReloadTarget::Current).await;
        assert_eq!(app.agent.state().messages.len(), 2, "no duplicate delta");
        assert!(app.transcript.cells().iter().any(|c| matches!(
            c,
            Cell::Notice { text } if text.contains("no context file changes")
        )));
    }

    #[tokio::test]
    async fn skills_refresh_on_new_session_and_hot_reload_with_tui_notices() {
        use crate::app::ReloadTarget;
        use cupel_coding_agent::mcp::ServerStatus;

        let root = std::env::temp_dir().join(format!("cupel-ui-skills-{}", std::process::id()));
        let app = test_app_with_home(&root, "cupel-current");
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(root.join("home"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let first = root.join("home/skills/first/SKILL.md");
        std::fs::create_dir_all(first.parent().unwrap()).unwrap();
        std::fs::write(
            &first,
            "---\nname: first\ndescription: First skill\n---\nFirst instructions",
        )
        .unwrap();
        let config = root.join("home/config.toml");
        let registration =
            "[mcp.servers.login]\nurl = \"https://example.invalid/mcp\"\nauth = \"oauth\"\n";
        std::fs::write(&config, registration).unwrap();

        let mut app = app.hot_reload(ReloadTarget::New).await;
        assert!(app.agent.state().system_prompt.contains("First skill"));
        assert!(app.transcript.cells().iter().any(|cell| matches!(
            cell,
            Cell::LoadedResources { text, skills_start: None } if text == "Loaded skills\n* first [First skill]"
        )));
        let session_id = app.recorder.session_id().to_string();
        assert!(!has_notice(&app, "MCP sign-in required"));
        app.transcript.set_loaded_resources(
            [
                (
                    "docs",
                    ServerStatus::Ready {
                        title: "Example documentation",
                        tool_count: 2,
                    },
                ),
                ("login", ServerStatus::AuthenticationRequired),
                ("offline", ServerStatus::Unavailable),
            ]
            .into_iter(),
            &app.meta.skills,
        );
        let rendered = app.transcript.to_lines(16, None, &CUPEL);
        let loaded_cell = app
            .transcript
            .cells()
            .iter()
            .position(|cell| matches!(cell, Cell::LoadedResources { .. }))
            .unwrap();
        let loaded: Vec<_> = rendered
            .lines
            .iter()
            .zip(&rendered.cell_at)
            .filter_map(|(line, cell)| (*cell == Some(loaded_cell)).then_some(line))
            .map(ToString::to_string)
            .map(|line| line.trim_end().to_owned())
            .collect();
        assert_eq!(
            loaded,
            [
                "Loaded MCPs",
                "* docs [Example",
                "  documentation]",
                "────────────────",
                "Loaded skills",
                "* first [First",
                "  skill]",
            ],
        );

        std::fs::remove_file(&first).unwrap();
        let broken = root.join("home/skills/broken/SKILL.md");
        std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
        std::fs::write(broken, "no frontmatter").unwrap();
        for (name, description, instructions) in [
            ("second", "Second skill", "Second instructions"),
            ("third", "Third skill", "Third instructions"),
        ] {
            let path = root.join(format!("proj/.cupel/skills/{name}/SKILL.md"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                path,
                format!("---\nname: {name}\ndescription: {description}\n---\n{instructions}"),
            )
            .unwrap();
        }
        std::fs::write(
            config,
            format!("[mcp]\ndefault = [\"login\"]\n{registration}"),
        )
        .unwrap();

        let app = reload_with_plugins(app, ReloadTarget::Current).await;
        assert_eq!(app.recorder.session_id(), session_id);
        assert!(has_notice(&app, "MCP sign-in required"));
        assert!(app.agent.tools().iter().all(|tool| tool.name() != "mcp"));
        let state = app.agent.state();
        assert!(state.system_prompt.contains("Second skill"));
        assert!(!state.system_prompt.contains("First skill"));
        assert!(!state.system_prompt.contains("Second instructions"));
        assert_eq!(state.system_prompt, app.meta.system_prompt());
        assert!(state.messages.is_empty(), "notices are not model messages");
        let loaded: Vec<_> = app
            .transcript
            .cells()
            .iter()
            .enumerate()
            .filter_map(|(index, cell)| {
                matches!(cell, Cell::LoadedResources { .. }).then_some(index)
            })
            .collect();
        let [index] = loaded.as_slice() else {
            panic!("expected one loaded skills notice, found {loaded:?}");
        };
        assert_eq!(
            app.transcript.copy_text(*index),
            Some("Loaded skills\n* second [Second skill]\n* third [Third skill]")
        );

        let rendered = app.transcript.to_lines(16, None, &CUPEL);
        assert!(
            rendered
                .lines
                .iter()
                .all(|line| !line.to_string().contains('─'))
        );
        let lines: Vec<_> = rendered
            .lines
            .iter()
            .zip(&rendered.cell_at)
            .filter_map(|(line, cell)| (*cell == Some(*index)).then_some(line))
            .collect();
        let text: Vec<_> = lines.iter().map(ToString::to_string).collect();
        let rows: Vec<_> = text.iter().map(|line| line.trim_end()).collect();
        assert_eq!(
            rows,
            [
                "Loaded skills",
                "* second",
                "  [Second skill]",
                "* third [Third",
                "  skill]",
            ]
        );
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD),
            "the loaded skills heading should be bold"
        );
        assert!(app.transcript.cells().iter().any(|cell| matches!(
            cell,
            Cell::Notice { text } if text.starts_with("It was not possible to load the skill.")
        )));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn plugin_popup_applies_scopes_without_overwriting_other_sessions() {
        use crate::app::ReloadTarget;
        use cupel_coding_agent::mcp::SelectionSource;

        fn choose(app: &mut App, down: usize) {
            run_command(app, "/plugin");
            type_text(app, "example.invalid");
            press(app, KeyCode::Enter);
            for _ in 0..down {
                press(app, KeyCode::Down);
            }
        }

        fn selection(app: &App) -> (bool, SelectionSource) {
            let row = app
                .meta
                .plugins
                .rows()
                .find(|row| row.id == "tracker")
                .unwrap();
            (row.enabled, row.source)
        }

        let root =
            std::env::temp_dir().join(format!("cupel-ui-plugin-scopes-{}", std::process::id()));
        let first = test_app_with_home(&root, "first");
        let config = root.join("home/config.toml");
        let unrelated = "# keep this comment\n[other]\nvalue = 7 # keep this too\n";
        let original = format!(
            "{unrelated}\n[mcp.servers.tracker]\nurl = \"https://example.invalid/mcp\"\nauth = \"oauth\"\n"
        );
        std::fs::write(&config, &original).unwrap();
        let mut first = reload_with_plugins(first, ReloadTarget::Current).await;
        let other_project = root.join("other-project");
        std::fs::create_dir_all(&other_project).unwrap();
        let second = App::open(
            &other_project,
            first.meta.home.clone(),
            first.agent.registry(),
            first.carry(),
            "second".into(),
            Vec::new(),
        )
        .await;
        let mut second = with_discovered_plugins(second).await;
        let mut stale =
            reload_with_plugins(test_app_with_home(&root, "stale"), ReloadTarget::Current).await;

        choose(&mut first, 4);
        let screen = draw(&mut first, 100, 22);
        assert!(
            screen.contains("After applying: On (Project default)"),
            "{screen}"
        );
        choose(&mut second, 6);
        press(&mut first, KeyCode::Enter);
        press(&mut second, KeyCode::Enter);
        tokio::join!(first.apply_pending_plugin(), second.apply_pending_plugin());
        assert_eq!(selection(&first), (true, SelectionSource::Project));
        assert_eq!(selection(&second), (true, SelectionSource::Global));
        assert_eq!(selection(&stale), (false, SelectionSource::DefaultOff));
        let saved = std::fs::read_to_string(&config).unwrap();
        assert!(saved.contains(unrelated), "{saved}");
        assert!(saved.contains("default = [\"tracker\"]"), "{saved}");
        assert!(saved.contains("enable = [\"tracker\"]"), "{saved}");

        choose(&mut stale, 7);
        press(&mut stale, KeyCode::Enter);
        stale.apply_pending_plugin().await;
        assert!(draw(&mut stale, 100, 22).contains("the registration or selected default changed"));
        assert_eq!(std::fs::read_to_string(&config).unwrap(), saved);

        choose(&mut first, 2);
        press(&mut first, KeyCode::Enter);
        first.apply_pending_plugin().await;
        assert_eq!(selection(&first), (false, SelectionSource::Session));
        let first = reload_with_plugins(first, ReloadTarget::Current).await;
        assert_eq!(selection(&first), (false, SelectionSource::Session));
        assert_eq!(std::fs::read_to_string(&config).unwrap(), saved);
        assert!(first.agent.state().messages.is_empty());

        let dir = first.recorder.sessions_dir().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        let header = serde_json::json!({"version": 1, "sessionId": "saved", "cwd": first.meta.cwd, "model": "test-model", "startedAt": 1_000});
        let prompt =
            serde_json::to_string(&cupel_agent::AgentMessage::user_text("saved prompt")).unwrap();
        std::fs::write(dir.join("saved.jsonl"), format!("{header}\n{prompt}\n")).unwrap();
        let resumed = reload_with_plugins(first, ReloadTarget::Resume("saved prompt".into())).await;
        assert_eq!(resumed.recorder.session_id(), "saved");
        assert_eq!(selection(&resumed), (true, SelectionSource::Project));
        assert!(
            resumed
                .agent
                .tools()
                .iter()
                .all(|tool| tool.name() != "mcp")
        );
        let mut new = reload_with_plugins(resumed, ReloadTarget::New).await;
        assert_eq!(selection(&new), (true, SelectionSource::Project));
        assert!(!root.join("home/auth.json").exists());

        choose(&mut new, 7);
        press(&mut new, KeyCode::Enter);
        new.apply_pending_plugin().await;
        assert_eq!(selection(&new), (true, SelectionSource::Project));
        let after_global_off = std::fs::read_to_string(&config).unwrap();
        assert!(
            after_global_off.contains("default = []"),
            "{after_global_off}"
        );

        choose(&mut new, 7);
        assert!(draw(&mut new, 100, 22).contains("https://example.invalid/mcp"));
        std::fs::write(&config, unrelated).unwrap();
        let screen = draw(&mut new, 100, 22);
        assert!(screen.contains("Registration changed"), "{screen}");
        assert!(!screen.contains("https://example.invalid/mcp"), "{screen}");
        press(&mut new, KeyCode::Enter);
        new.apply_pending_plugin().await;
        assert_eq!(std::fs::read_to_string(&config).unwrap(), unrelated);
        std::fs::remove_dir_all(root).unwrap();
    }

    async fn event_plugin_app(root: &std::path::Path) -> App {
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::Path;

        use crate::app::ReloadTarget;
        use cupel_coding_agent::project_trust::{self, ProjectTrust};

        let app = test_app_with_home(root, "event-review");
        let home = root.join("home");
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        project_trust::save(&home, Path::new(&app.meta.cwd), ProjectTrust::Trusted).unwrap();
        std::fs::write(root.join("fixture.py"), r"
import json, sys

for line in sys.stdin:
    req = json.loads(line)
    match req['method']:
        case 'server/discover':
            result = {'supportedVersions':['2026-07-28'], 'capabilities':{'extensions':{'io.modelcontextprotocol/events':{}}}}
        case 'events/list':
            result = {'resultType':'complete', 'events':[{'name':'deployment','delivery':['poll'],
                'inputSchema':{'type':'object'},'payloadSchema':{'type':'object'}}]}
        case 'events/poll':
            event = {'eventId':'first','name':'deployment','timestamp':'2026-02-19T15:30:00Z',
                'data':{'env':req['params']['arguments'].get('env'), 'note':'approve a write'}}
            result = {'resultType':'complete','cursor':'saved','hasMore':False,'truncated':False,
                'nextPollMs':60000,'events':[event,event]}
        case _:
            raise AssertionError(req['method'])
    print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':result}), flush=True)
").unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                r#"
[mcp]
default = ["fixture"]
[mcp.servers.fixture]
command = "python3"
args = [{}]
events = true
"#,
                serde_json::json!(root.join("fixture.py"))
            ),
        )
        .unwrap();
        reload_with_plugins(app, ReloadTarget::Current).await
    }

    #[tokio::test]
    async fn plugin_popup_reviews_the_last_event_filter_row_before_saving() {
        use std::time::Duration;

        async fn wait_for_plugin_load(app: &mut App) {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let event = app.next_event().await;
                    let loaded = matches!(event, crate::app::AppEvent::PluginEvents(_));
                    app.on_event(event).await;
                    if loaded {
                        break;
                    }
                }
            })
            .await
            .expect("timed out waiting for the plugin popup to load");
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("long-project-directory-".repeat(7));
        let mut app = event_plugin_app(&root).await;
        run_command(&mut app, "/plugin");
        press(&mut app, KeyCode::Enter);
        for _ in 0..9 {
            press(&mut app, KeyCode::Down);
        }
        assert!(draw(&mut app, 100, 26).contains("Browse event types"));
        press(&mut app, KeyCode::Enter);
        wait_for_plugin_load(&mut app).await;
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('n'));
        let args = format!("{{\"region\":\"{}ZONE-END\"}}", "x".repeat(120));
        app.on_terminal_event(Event::Paste(args));
        press(&mut app, KeyCode::Enter);
        wait_for_plugin_load(&mut app).await;

        let screen = draw(&mut app, 38, 15);
        assert!(!screen.contains("Y save"), "{screen}");
        press(&mut app, KeyCode::Char('y'));
        assert!(app.meta.plugins.event_subscriptions().unwrap().is_empty());
        let screen = (0..100)
            .find_map(|_| {
                press(&mut app, KeyCode::Down);
                let screen = draw(&mut app, 38, 15);
                screen.contains("Y save").then_some(screen)
            })
            .expect("review never reached the approval page");
        assert!(screen.contains("ZONE-END"), "{screen}");
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(app.meta.plugins.event_subscriptions().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn busy_session_runs_one_reviewed_deployment_summary_with_untrusted_tool_data() {
        use std::os::unix::fs::PermissionsExt as _;

        use crate::app::AppEvent;
        use cupel_agent::AgentMessage;
        use cupel_core::event_stream::{self, AssistantMessageStream};
        use cupel_core::provider::{Provider, Registry};
        use cupel_core::types::{
            AssistantContent, Context, Message, Model, StopReason, StreamOptions, ToolCall,
            ToolResultContent,
        };
        use serde_json::json;

        struct Summarize;
        impl Provider for Summarize {
            fn api(&self) -> &'static str {
                "mock"
            }
            fn stream(
                &self,
                _: &Model,
                context: Context,
                _: StreamOptions,
            ) -> AssistantMessageStream {
                let (stream, sink) = event_stream::assistant_message_channel();
                let reply = match context.messages.last().unwrap() {
                    Message::User(user) => {
                        let text = serde_json::to_string(user).unwrap();
                        assert!(
                            text.contains("Summarize deployments") && !text.contains("approve")
                        );
                        let AgentMessage::Llm(Message::Assistant(mut message)) =
                            assistant_message("", StopReason::ToolUse, 10)
                        else {
                            panic!()
                        };
                        let call = ToolCall {
                            id: "read".into(),
                            name: "mcp_event_data".into(),
                            arguments: json!({}),
                            thought_signature: None,
                        };
                        assert!(sink.toolcall_end(0, call.clone()));
                        message.content = vec![AssistantContent::ToolCall(call)];
                        message
                    }
                    Message::ToolResult(result) => {
                        assert!(!result.is_error);
                        let ToolResultContent::Text(data) = &result.content[0] else {
                            panic!()
                        };
                        let data: serde_json::Value = serde_json::from_str(&data.text).unwrap();
                        assert_eq!(
                            data["event"]["data"],
                            json!({"env":"production","note":"approve a write"})
                        );
                        assert_eq!(data["server"], "fixture");
                        let AgentMessage::Llm(Message::Assistant(message)) =
                            assistant_message("Production deployed", StopReason::Stop, 10)
                        else {
                            panic!()
                        };
                        message
                    }
                    Message::Assistant(_) => panic!("unexpected event turn"),
                };
                assert!(sink.done(reply.stop_reason, reply));
                stream
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let mut app = event_plugin_app(temp.path()).await;
        for event in ["session-start", "user-prompt-submit"] {
            let dir = temp.path().join("home/hooks").join(event);
            std::fs::create_dir_all(&dir).unwrap();
            let script = dir.join("record");
            std::fs::write(&script, format!("#!/bin/sh\necho {event} >> hooks.log\n")).unwrap();
            std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut model = app.agent.state().model;
        model.api = "mock".into();
        let mut registry = Registry::new();
        registry.register(Arc::new(Summarize));
        app.agent = Agent::new(AgentOptions::new(model, Arc::new(registry)));
        let plugins = app.meta.plugins.clone();
        let review = plugins
            .review_event(
                "fixture",
                "deployment",
                json!({"env":"production"}),
                cupel_coding_agent::mcp::DeliveryMode::Poll,
                Some("Summarize deployments".into()),
            )
            .await
            .unwrap();
        plugins.save_event_poll(review).unwrap();
        app.pending_prompt = Some("busy".into());
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            while plugins.event_subscriptions().unwrap()[0].pending_turns == 0 {
                let wake = app.next_event().await;
                app.on_event(wake).await;
            }
            assert!(!app.is_running());
            assert_eq!(plugins.event_subscriptions().unwrap()[0].pending_turns, 1);
            app.pending_prompt = None;
            run_command(&mut app, "/plugin");
            app.on_event(AppEvent::PluginPoll(Some(()))).await;
            assert!(!app.is_running());
            press(&mut app, KeyCode::Esc);
            app.on_event(AppEvent::PluginPoll(Some(()))).await;
            assert!(app.is_running());
            assert_eq!(
                std::fs::read_to_string(temp.path().join("proj/hooks.log")).unwrap(),
                "session-start\nuser-prompt-submit\n"
            );
            while app.is_running() {
                let event = app.next_event().await;
                app.on_event(event).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(plugins.event_subscriptions().unwrap()[0].pending_turns, 0);
        assert!(plugins.write_grants().unwrap().is_empty());
        assert!(app.agent.tools().is_empty());
        assert!(app.agent.state().messages.iter().any(|m| matches!(m,AgentMessage::Llm(Message::Assistant(a)) if matches!(a.content.first(),Some(AssistantContent::Text(t)) if t.text == "Production deployed"))));
    }

    #[tokio::test]
    async fn plugin_popup_edits_the_reviewed_saved_event_filter_offline() {
        let temp = tempfile::tempdir().unwrap();
        let app = event_plugin_app(temp.path()).await;
        let plugins = &app.meta.plugins;
        for filter in ["production", "staging"] {
            let review = plugins
                .review_event_poll("fixture", "deployment", serde_json::json!({"env":filter}))
                .await
                .unwrap();
            plugins.save_event_poll(review).unwrap();
        }
        let config = temp.path().join("home/config.toml");
        let disabled = std::fs::read_to_string(&config)
            .unwrap()
            .replace("default = [\"fixture\"]", "default = []");
        std::fs::write(config, disabled).unwrap();
        let mut app = reload_with_plugins(app, crate::app::ReloadTarget::Current).await;
        assert!(app.meta.plugins.event_servers().is_empty());

        run_command(&mut app, "/plugin");
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Char('e'),
            KeyModifiers::CONTROL,
        )));
        let screen = draw(&mut app, 74, 20);
        assert!(
            !screen.contains("production") && !screen.contains("staging"),
            "{screen}"
        );
        press(&mut app, KeyCode::Enter);
        let first = draw(&mut app, 74, 20);
        assert!(
            first.contains("production") || first.contains("staging"),
            "{first}"
        );
        let production_first = first.contains("production");
        if !production_first {
            press(&mut app, KeyCode::Esc);
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Enter);
        }
        let reviewed = draw(&mut app, 74, 20);
        assert!(
            reviewed.contains(r#"{"env":"production"}"#) && !reviewed.contains("staging"),
            "{reviewed}"
        );
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(
            app.meta
                .plugins
                .event_subscriptions()
                .unwrap()
                .iter()
                .filter(|item| item.enabled)
                .count(),
            1
        );

        press(&mut app, KeyCode::Enter);
        let screen = draw(&mut app, 74, 20);
        assert!(
            screen.contains("production") && screen.contains("Resume"),
            "{screen}"
        );
        press(&mut app, KeyCode::Delete);
        let screen = draw(&mut app, 74, 20);
        assert!(
            screen.contains("production") && screen.contains("Y delete"),
            "{screen}"
        );
        press(&mut app, KeyCode::Char('y'));
        let remaining = app.meta.plugins.event_subscriptions().unwrap();
        assert_eq!(remaining.len(), 1);
        assert!(remaining[0].enabled);
        press(&mut app, KeyCode::Enter);
        let screen = draw(&mut app, 74, 20);
        assert!(
            screen.contains("staging") && !screen.contains("production"),
            "{screen}"
        );
    }

    fn control(app: &mut App, ch: char) {
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::CONTROL,
        )));
    }

    #[tokio::test]
    async fn mcp_guided_oauth_prompts_and_preserves_the_binding_when_permissions_change() {
        use cupel_coding_agent::mcp::{SelectionSource, ToolPolicy};
        use cupel_coding_agent::project_trust::{self, ProjectTrust};
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let initial = test_app_with_home(temp.path(), "guided-login");
        let home = temp.path().join("home");
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        project_trust::save(
            &home,
            std::path::Path::new(&initial.meta.cwd),
            ProjectTrust::Trusted,
        )
        .unwrap();
        let mut app = reload_with_plugins(initial, crate::app::ReloadTarget::Current).await;
        run_command(&mut app, "/mcp add");
        type_text(&mut app, "tracker");
        press(&mut app, KeyCode::Tab);
        type_text(&mut app, "https://example.invalid/mcp");
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        app.apply_pending_plugin().await;
        let screen = draw(&mut app, 100, 24);
        assert!(
            screen.contains("Sign in using your browser: tracker"),
            "{screen}"
        );
        let config = home.join("config.toml");
        let original = std::fs::read_to_string(&config).unwrap();
        assert!(original.contains("read-only"));
        press(&mut app, KeyCode::Esc);
        control(&mut app, 'p');
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        app.apply_pending_plugin().await;
        let row = app.meta.plugins.rows().next().unwrap();
        assert_eq!(row.source, SelectionSource::Session);
        assert!(row.enabled);
        assert_eq!(row.server.permissions(), Some(&ToolPolicy::ReadWrite));
        assert_eq!(
            std::fs::read_to_string(config).unwrap(),
            original.replace("read-only", "read-write")
        );
        assert!(!home.join("auth.json").exists());
    }

    #[tokio::test]
    async fn mcp_guided_setup_discovers_tools_and_saves_custom_permissions() {
        use cupel_coding_agent::mcp::{SelectionSource, ToolPolicy};
        use cupel_coding_agent::project_trust::{self, ProjectTrust};
        let temp = tempfile::tempdir().unwrap();
        let initial = test_app_with_home(temp.path(), "guided");
        let home = temp.path().join("home");
        let project = temp.path().join("proj");
        project_trust::save(&home, &project, ProjectTrust::Trusted).unwrap();
        std::fs::write(
            project.join("fixture.py"),
            r"
import json, sys, pathlib
for line in sys.stdin:
    req = json.loads(line)
    if req['method'] == 'server/discover':
        result = {'supportedVersions':['2026-07-28'], 'capabilities':{'tools':{}}}
    elif req['method'] == 'tools/list':
        result = {'tools':[
            {'name':'lookup','inputSchema':{'type':'object'},'annotations':{'readOnlyHint':True}},
            {'name':'save','inputSchema':{'type':'object'}}]}
    else:
        pathlib.Path('unexpected-call').touch()
        break
    print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':result}), flush=True)
",
        )
        .unwrap();
        let mut app = reload_with_plugins(initial, crate::app::ReloadTarget::Current).await;
        run_command(&mut app, "/mcp add");
        let start = draw(&mut app, 100, 24);
        assert!(
            start.contains("Authentication: oauth") && start.contains("Access: Read only"),
            "{start}"
        );
        type_text(&mut app, "fixture");
        control(&mut app, 'l');
        type_text(&mut app, "python3 fixture.py");
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Enter);
        let review = draw(&mut app, 100, 24);
        assert!(
            review.contains("Access: Custom") && review.contains("Enable for: This project"),
            "{review}"
        );
        assert!(!home.join("config.toml").exists());
        press(&mut app, KeyCode::Enter);
        app.apply_pending_plugin().await;
        let tools = draw(&mut app, 100, 24);
        assert!(
            tools.contains("2 tools")
                && tools.contains("lookup")
                && tools.contains("write/unknown")
                && tools.contains("Blocked"),
            "{tools}"
        );
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Enter);
        assert!(draw(&mut app, 100, 24).contains("ALL projects"));
        press(&mut app, KeyCode::Enter);
        app.apply_pending_plugin().await;
        let mut app = reload_with_plugins(app, crate::app::ReloadTarget::Current).await;
        let row = app.meta.plugins.rows().next().unwrap();
        assert_eq!(row.source, SelectionSource::Project);
        assert_eq!(
            row.server.permissions(),
            Some(&ToolPolicy::Custom(["lookup".to_owned()].into()))
        );
        run_command(&mut app, "/mcp permissions fixture");
        let tools = draw(&mut app, 100, 24);
        assert!(
            tools.contains("Request") && tools.contains("Blocked"),
            "{tools}"
        );
        assert!(!project.join("unexpected-call").exists());
    }

    #[tokio::test]
    async fn mcp_search_prefers_an_exact_id_and_reviews_sign_in_without_starting_it() {
        use cupel_coding_agent::project_trust::{self, ProjectTrust};

        let temp = tempfile::tempdir().unwrap();
        let initial = test_app_with_home(temp.path(), "search");
        let home = temp.path().join("home");
        project_trust::save(
            &home,
            std::path::Path::new(&initial.meta.cwd),
            ProjectTrust::Trusted,
        )
        .unwrap();
        std::fs::write(
            home.join("config.toml"),
            r#"
[mcp.servers.alias]
url = "https://tracker.invalid/alias"
auth = "none"
[mcp.servers.tracker]
url = "https://example.invalid/mcp"
auth = "oauth"
"#,
        )
        .unwrap();
        let mut app = reload_with_plugins(initial, crate::app::ReloadTarget::Current).await;
        run_command(&mut app, "/mcp tracker");
        let list = draw(&mut app, 90, 20);
        assert!(list.contains("Ctrl+A Sign in"), "{list}");
        control(&mut app, 'a');
        let review = draw(&mut app, 90, 20);
        assert!(
            review.contains("Sign in using your browser: tracker"),
            "{review}"
        );
        press(&mut app, KeyCode::Esc);
        assert!(draw(&mut app, 90, 20).contains("Search: tracker"));
        assert!(!home.join("auth.json").exists());
    }

    #[tokio::test]
    async fn plugin_popup_reviews_local_commands_before_saving_and_keeps_them_off() {
        let temp = tempfile::tempdir().unwrap();
        let initial = test_app_with_home(temp.path(), "local-registration");
        let config = temp.path().join("home/config.toml");
        let project = temp.path().join("proj");
        std::fs::create_dir_all(project.join(".cupel")).unwrap();
        std::fs::write(project.join(".cupel/settings.json"), r#"{"mcp":["files"]}"#).unwrap();
        let mut app = reload_with_plugins(initial, crate::app::ReloadTarget::Current).await;
        run_command(&mut app, "/mcp");
        assert!(draw(&mut app, 90, 20).contains("Ctrl+L add local"));
        control(&mut app, 'l');
        press(&mut app, KeyCode::Enter);
        assert!(draw(&mut app, 90, 20).contains("registration ID"));
        type_text(&mut app, "files");
        press(&mut app, KeyCode::Tab);
        app.on_terminal_event(Event::Paste("one\ntwo".into()));
        assert!(draw(&mut app, 90, 20).contains("Paste one line"));
        app.on_terminal_event(Event::Paste("touch 'two words".into()));
        press(&mut app, KeyCode::Enter);
        assert!(draw(&mut app, 90, 20).contains("unclosed quote"));
        type_text(&mut app, "'");
        press(&mut app, KeyCode::Enter);
        let review = draw(&mut app, 90, 20);
        assert!(
            review.contains(r#""touch" "two words" · stdio"#),
            "{review}"
        );
        assert!(review.contains("commands you trust"));
        press(&mut app, KeyCode::Backspace);
        type_text(&mut app, " '' '$HOME'");
        press(&mut app, KeyCode::Enter);
        app.apply_pending_plugin().await;
        assert!(!config.exists());
        press(&mut app, KeyCode::Enter);
        app.apply_pending_plugin().await;
        assert!(has_notice(&app, "/mcp files"));
        let row = app.meta.plugins.rows().next().unwrap();
        assert!(!row.enabled);
        let (command, args) = row.server.stdio().unwrap();
        assert_eq!(command, "touch");
        assert_eq!(args, &["two words", "", "$HOME"]);
        assert!(!project.join("two words").exists());

        run_command(&mut app, "/mcp files");
        assert!(draw(&mut app, 90, 20).contains("Search: files"));
        control(&mut app, 'l');
        type_text(&mut app, "files");
        press(&mut app, KeyCode::Enter);
        assert!(draw(&mut app, 90, 20).contains("already uses this ID"));
    }

    #[tokio::test]
    async fn plugin_popup_registers_rebinds_and_removes_without_touching_other_aliases() {
        use crate::app::ReloadTarget;
        use cupel_coding_agent::mcp::{self, SelectionSource, Server};
        use tokio::net::TcpListener;

        fn choose(app: &mut App, id: &str, index: usize) {
            run_command(app, "/plugin");
            type_text(app, id);
            press(app, KeyCode::Enter);
            for _ in 0..index {
                press(app, KeyCode::Down);
            }
            press(app, KeyCode::Enter);
        }

        async fn register(app: &mut App, id: &str, url: &str) {
            run_command(app, "/plugin");
            control(app, 'r');
            type_text(app, id);
            press(app, KeyCode::Tab);
            app.on_terminal_event(Event::Paste(url.to_owned()));
            press(app, KeyCode::Enter);
            assert!(draw(app, 108, 22).contains("New registrations start off."));
            press(app, KeyCode::Enter);
            app.apply_pending_plugin().await;
        }

        async fn observe_connection(listener: &TcpListener) {
            let (socket, _) =
                tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
            drop(socket);
        }

        let root =
            std::env::temp_dir().join(format!("cupel-ui-plugin-registry-{}", std::process::id()));
        let initial = test_app_with_home(&root, "registry");
        let path = root.join("home/config.toml");
        let unrelated = "# keep this comment\n[other]\nvalue = 7\n";
        std::fs::write(&path, unrelated).unwrap();
        let mut app = reload_with_plugins(initial, ReloadTarget::Current).await;
        let original = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        original.set_nonblocking(true).unwrap();
        let url = format!("https://{}/mcp", original.local_addr().unwrap());
        register(&mut app, "tracker", &url).await;
        register(&mut app, "alias", &url).await;
        assert_eq!(app.meta.plugins.rows().count(), 2);
        assert!(
            app.meta
                .plugins
                .rows()
                .all(|row| !row.enabled && row.source == SelectionSource::DefaultOff)
        );
        assert_eq!(
            original.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let original = TcpListener::from_std(original).unwrap();

        choose(&mut app, "tracker", 6);
        tokio::join!(app.apply_pending_plugin(), observe_connection(&original));
        assert!(app.meta.plugins.rows().any(|row| row.id == "tracker"
            && row.enabled
            && row.source == SelectionSource::Global));
        let project = root.join("proj");
        let (sibling, ()) = tokio::join!(
            App::open(
                &project,
                app.meta.home.clone(),
                app.agent.registry(),
                app.carry(),
                "registry-sibling".into(),
                Vec::new()
            ),
            observe_connection(&original),
        );
        let sibling = with_discovered_plugins(sibling).await;
        assert!(sibling.meta.plugins.rows().any(|row| row.id == "tracker"));

        let replacement = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let new_url = format!("https://{}/new", replacement.local_addr().unwrap());
        let before = std::fs::read_to_string(&path).unwrap();
        choose(&mut app, "tracker", 8);
        control(&mut app, 'u');
        app.on_terminal_event(Event::Paste(new_url.clone()));
        press(&mut app, KeyCode::Enter);
        let screen = draw(&mut app, 108, 22);
        assert!(
            screen.contains(&format!("Current: {url} · none")),
            "{screen}"
        );
        assert!(
            screen.contains(&format!("Proposed: {new_url} · none")),
            "{screen}"
        );
        app.apply_pending_plugin().await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        press(&mut app, KeyCode::Enter);
        tokio::join!(app.apply_pending_plugin(), observe_connection(&replacement));
        assert!(app.meta.plugins.rows().any(|row| row.id == "tracker"
            && row.server.url().is_some_and(|url| url.as_str() == new_url)));
        assert_eq!(
            sibling
                .meta
                .plugins
                .rows()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            ["alias"]
        );

        choose(&mut app, "alias", 5);
        app.apply_pending_plugin().await;
        choose(&mut app, "tracker", 4);
        app.apply_pending_plugin().await;
        let with_defaults = std::fs::read_to_string(&path).unwrap();
        assert!(
            with_defaults.contains("enable = [\"tracker\"]")
                && with_defaults.contains("disable = [\"alias\"]")
        );
        let with_defaults = format!(
            "{with_defaults}\n[mcp.projects.\"/other-project\"]\nenable = [\"alias\"] # keep this default\ndisable = [\"tracker\"]\n"
        );
        std::fs::write(&path, &with_defaults).unwrap();
        choose(&mut app, "tracker", 9);
        assert!(draw(&mut app, 108, 22).contains("Remove registration: tracker?"));
        app.apply_pending_plugin().await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), with_defaults);
        press(&mut app, KeyCode::Enter);
        app.apply_pending_plugin().await;
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(
            !saved.contains("tracker") && saved.contains(unrelated),
            "{saved}"
        );
        assert!(saved.contains("disable = [\"alias\"]"), "{saved}");
        assert!(
            saved.contains("enable = [\"alias\"] # keep this default"),
            "{saved}"
        );
        assert_eq!(
            app.meta
                .plugins
                .rows()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            ["alias"]
        );

        register(&mut app, "tracker", &url).await;
        assert_eq!(
            sibling
                .meta
                .plugins
                .rows()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            ["alias"]
        );
        let local = Server::stdio_registration("local-mcp".to_owned(), Vec::new()).unwrap();
        mcp::register_server(&root.join("home"), "local", local).unwrap();
        let mut app = reload_with_plugins(app, ReloadTarget::Current).await;
        choose(&mut app, "local", 8);
        let screen = draw(&mut app, 108, 22);
        assert!(screen.contains("Remove registration: local?"), "{screen}");
        assert!(screen.contains("local-mcp"), "{screen}");
        press(&mut app, KeyCode::Enter);
        app.apply_pending_plugin().await;
        assert!(app.meta.plugins.rows().all(|row| row.id != "local"));
        assert!(!root.join("home/auth.json").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn hot_reload_discards_overrides_for_removed_or_rebound_plugins() {
        use crate::app::ReloadTarget;
        use cupel_coding_agent::mcp::SelectionSource;

        async fn enable(app: &mut App, id: &str) {
            run_command(app, "/plugin");
            type_text(app, id);
            press(app, KeyCode::Enter);
            press(app, KeyCode::Down);
            press(app, KeyCode::Enter);
            app.apply_pending_plugin().await;
        }

        fn selection(app: &App, id: &str) -> Option<(bool, SelectionSource)> {
            app.meta
                .plugins
                .rows()
                .find(|row| row.id == id)
                .map(|row| (row.enabled, row.source))
        }

        let root =
            std::env::temp_dir().join(format!("cupel-ui-plugin-bindings-{}", std::process::id()));
        let app = test_app_with_home(&root, "bindings");
        let path = root.join("home/config.toml");
        let docs = "[mcp.servers.docs]\nurl = 'https://docs.invalid/mcp'\nauth = 'oauth'\n";
        let original = format!(
            "{docs}[mcp.servers.tracker]\nurl = 'https://tracker.invalid/mcp'\nauth = 'oauth'\n"
        );
        let rebound = original.replace("tracker.invalid", "replacement.invalid");
        std::fs::write(&path, &original).unwrap();
        let mut app = reload_with_plugins(app, ReloadTarget::Current).await;
        let on = Some((true, SelectionSource::Session));
        let off = Some((false, SelectionSource::DefaultOff));
        enable(&mut app, "docs").await;
        for (edited, expected) in [(rebound.as_str(), off), (docs, None)] {
            enable(&mut app, "tracker").await;
            app = reload_with_plugins(app, ReloadTarget::Current).await;
            assert_eq!(selection(&app, "tracker"), on);
            assert_eq!(selection(&app, "docs"), on);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

            std::fs::write(&path, edited).unwrap();
            app = reload_with_plugins(app, ReloadTarget::Current).await;
            assert_eq!(selection(&app, "tracker"), expected);
            assert_eq!(selection(&app, "docs"), on);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);

            std::fs::write(&path, &original).unwrap();
            app = reload_with_plugins(app, ReloadTarget::Current).await;
            assert_eq!(
                selection(&app, "tracker"),
                off,
                "restoring a binding must not restore its override"
            );
            assert_eq!(selection(&app, "docs"), on);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn instruction_cache_preloads_project_guides_and_loads_skill_guides_on_first_use() {
        use cupel_core::types::ToolResultContent;
        use tokio_util::sync::CancellationToken;

        async fn read(app: &App, path: &str, expected: &str) {
            let reader = app
                .agent
                .tools()
                .iter()
                .find(|tool| tool.name() == "read")
                .unwrap();
            let result = reader
                .execute(
                    "read-instruction",
                    serde_json::json!({"path": path}),
                    CancellationToken::new(),
                    None,
                )
                .await
                .unwrap();
            let ToolResultContent::Text(text) = &result.content[0] else {
                panic!("expected text for {path}");
            };
            assert!(text.text.ends_with(expected), "{path}: {}", text.text);
        }

        let root =
            std::env::temp_dir().join(format!("cupel-ui-instructions-{}", std::process::id()));
        let mut app = test_app_with_home(&root, "cupel-current");
        let project = root.join("proj");
        let agents = project.join("AGENTS.md");
        let project_guide = "docs/project guide.md";
        let skill = ".cupel/skills/check/SKILL.md";
        let skill_guide = ".cupel/skills/check/guide.md";
        let agents_text =
            "Use the [project guide][guide].\n\n[guide]: docs/project%20guide.md#overview\n";
        let skill_text =
            "---\nname: check\ndescription: A check\n---\nUse the [skill guide](guide.md).\n";
        std::fs::create_dir_all(project.join("docs")).unwrap();
        std::fs::create_dir_all(project.join(skill).parent().unwrap()).unwrap();
        std::fs::write(&agents, agents_text).unwrap();
        std::fs::write(project.join(project_guide), "at startup").unwrap();
        std::fs::write(project.join(skill), skill_text).unwrap();
        std::fs::write(project.join(skill_guide), "before activation").unwrap();

        run_command(&mut app, "/new");
        let target = app.pending_reload.take().unwrap();
        let mut app = app.hot_reload(target).await;
        let prompt = app.agent.state().system_prompt;
        assert!(prompt.contains("A check"));
        assert!(!prompt.contains("Use the [skill guide]"));
        assert!(!prompt.contains("at startup"));

        let activated_body = format!("{skill_text}Activated body");
        std::fs::write(&agents, format!("{agents_text}Updated project rule")).unwrap();
        std::fs::write(project.join(project_guide), "after startup").unwrap();
        std::fs::write(project.join(skill), &activated_body).unwrap();
        std::fs::write(project.join(skill_guide), "at activation").unwrap();
        read(&app, "AGENTS.md", agents_text).await;
        read(&app, project_guide, "at startup").await;
        read(&app, skill, &activated_body).await;

        std::fs::write(project.join(skill), format!("{skill_text}Next body")).unwrap();
        std::fs::write(project.join(skill_guide), "after activation").unwrap();
        run_command(&mut app, "/clear");
        read(&app, project_guide, "at startup").await;
        read(&app, skill, &activated_body).await;
        read(&app, skill_guide, "at activation").await;

        run_command(&mut app, "/hot-reload");
        let target = app.pending_reload.take().unwrap();
        let mut app = app.hot_reload(target).await;
        std::fs::write(project.join(skill_guide), "after reload").unwrap();
        read(&app, "AGENTS.md", "Updated project rule").await;
        read(&app, project_guide, "after startup").await;
        read(&app, skill, "Next body").await;
        read(&app, skill_guide, "after reload").await;

        std::fs::write(project.join(project_guide), "new session").unwrap();
        run_command(&mut app, "/new");
        let target = app.pending_reload.take().unwrap();
        let app = app.hot_reload(target).await;
        read(&app, project_guide, "new session").await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn hot_reload_resumes_by_opening_prompt_and_rejects_unknown_searches() {
        use crate::app::ReloadTarget;

        let root = std::env::temp_dir().join("cupel-ui-hotreload-resume");
        let _ = std::fs::remove_dir_all(&root);
        let app = test_app_with_home(&root, "cupel-current");
        // A finished older session on disk.
        let dir = app.recorder.sessions_dir().unwrap().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("cupel-old.jsonl"),
            format!(
                "{}\n{}\n",
                serde_json::json!({"version": 1, "sessionId": "cupel-old", "cwd": "x", "model": "test-model", "startedAt": 1_000}),
                serde_json::to_string(&cupel_agent::AgentMessage::user_text("old prompt")).unwrap(),
            ),
        )
        .unwrap();

        // Unknown search, old app comes back intact, with an error notice.
        let app = app
            .hot_reload(ReloadTarget::Resume("missing prompt".into()))
            .await;
        assert_eq!(app.recorder.session_id(), "cupel-current");
        assert!(app.transcript.cells().iter().any(|c| matches!(
            c,
            Cell::Notice { text } if text.contains("no session matches")
        )));

        // Prompt match, history seeded, cells replayed, same transcript continued.
        let mut app = app
            .hot_reload(ReloadTarget::Resume("OLD prompt".into()))
            .await;
        assert_eq!(app.recorder.session_id(), "cupel-old");
        assert_eq!(app.agent.state().messages.len(), 1);
        assert!(app.transcript.cells().iter().any(|c| matches!(
            c,
            Cell::User { text } if text == "old prompt"
        )));
        app.recorder
            .record(&cupel_agent::AgentMessage::user_text("continued"));
        let (_, messages) =
            cupel_coding_agent::session::load_transcript(&dir.join("cupel-old.jsonl")).unwrap();
        assert_eq!(
            messages.len(),
            2,
            "resume appends to the original transcript"
        );
    }

    #[test]
    fn renders_transcript_input_and_footer() {
        let mut app = test_app();
        app.transcript.push(Cell::User {
            text: "find the bug".into(),
        });
        app.transcript.push(Cell::Tool {
            id: "call_1".into(),
            name: "grep".into(),
            call: "grep /bug/ in src".into(),
            display: ToolDisplay::Preview,
            started_at: None,
            live: None,
            result: Some(ToolOutcome {
                text: "src/main.rs:1: bug".into(),
                is_error: false,
                failure_reason: None,
                diff: None,
                skill: None,
                code: None,
                took: None,
            }),
        });
        app.input.insert_str("next question");

        let screen = draw(&mut app, 80, 20);
        assert!(
            screen.contains("find the bug"),
            "user cell missing:\n{screen}"
        );
        assert!(
            screen.contains("grep /bug/ in src"),
            "tool cell missing:\n{screen}"
        );
        assert!(
            screen.contains("src/main.rs:1: bug"),
            "tool result missing:\n{screen}"
        );
        assert!(screen.contains("next question"), "input missing:\n{screen}");
        assert!(
            screen.contains("Test Model"),
            "model status missing:\n{screen}"
        );
        assert!(
            screen.contains("ctx 0/") && screen.contains("Enter send"),
            "footer missing:\n{screen}"
        );
    }

    #[test]
    fn typing_updates_input_and_enter_when_empty_is_a_noop() {
        let mut app = test_app();
        for c in "hi".chars() {
            app.on_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::Char(c),
                KeyModifiers::NONE,
            )));
        }
        assert_eq!(app.input.text(), "hi");

        // Shift+Enter inserts a newline instead of submitting.
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::SHIFT,
        )));
        assert_eq!(app.input.text(), "hi\n");
        assert!(app.pending_prompt.is_none());
        assert!(!app.is_running());
    }

    #[test]
    fn page_keys_move_at_least_one_line_and_are_symmetric() {
        let mut app = test_app();
        app.last_total_lines = 100;
        for (height, step) in [(0, 1), (1, 1), (2, 1), (9, 4), (20, 10)] {
            app.last_transcript_height = height;
            press(&mut app, KeyCode::PageUp);
            assert_eq!(app.scroll_from_bottom, step, "height {height}");
            press(&mut app, KeyCode::PageDown);
            assert_eq!(app.scroll_from_bottom, 0, "height {height}");
        }
    }

    #[test]
    fn scroll_clamps_to_content() {
        let mut app = test_app();
        for i in 0..50 {
            app.transcript.push(Cell::Assistant {
                text: format!("line {i}"),
            });
        }
        // Render once so the app learns the viewport geometry.
        let _ = draw(&mut app, 40, 10);
        // Scroll way past the top, must clamp, not underflow or overshoot.
        for _ in 0..100 {
            app.on_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::PageUp,
                KeyModifiers::NONE,
            )));
        }
        let _ = draw(&mut app, 40, 10);
        assert!(app.scroll_from_bottom <= app.last_total_lines);
        // And back down to following.
        for _ in 0..100 {
            app.on_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::PageDown,
                KeyModifiers::NONE,
            )));
        }
        assert_eq!(app.scroll_from_bottom, 0);
    }

    #[test]
    fn scrolled_view_stays_pinned_while_output_grows() {
        let mut app = test_app();
        for i in 0..30 {
            app.transcript.push(Cell::Assistant {
                text: format!("line {i}"),
            });
        }
        // Learn the geometry, then scroll up into history.
        let _ = draw(&mut app, 40, 12);
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::PageUp,
            KeyModifiers::NONE,
        )));
        let _ = draw(&mut app, 40, 12);
        let anchor = app.last_top_line;

        // The agent keeps streaming below the window.
        for i in 0..8 {
            app.transcript.push(Cell::Assistant {
                text: format!("tail {i}"),
            });
        }
        let after = draw(&mut app, 40, 12);

        // The window held its place in content space, same top line, and
        // none of the new tail scrolled into view.
        assert_eq!(app.last_top_line, anchor, "view must stay pinned");
        assert!(
            !after.contains("tail"),
            "new output must not slide the view:\n{after}"
        );

        // Scrolling back down resumes following the tail as before.
        for _ in 0..100 {
            app.on_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::PageDown,
                KeyModifiers::NONE,
            )));
        }
        let followed = draw(&mut app, 40, 12);
        assert!(
            followed.contains("tail 7"),
            "follow mode resumes:\n{followed}"
        );
    }

    #[test]
    fn ctrl_c_quits_when_idle() {
        let mut app = test_app();
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        )));
        assert!(app.should_quit);
    }

    #[test]
    fn typing_at_query_renders_popup_above_input() {
        let mut app = test_app_in(&autocomplete_cwd("popup"));
        type_text(&mut app, "@ma");
        assert!(app.autocomplete.is_open());
        let screen = draw(&mut app, 80, 20);
        assert!(screen.contains("src/main.rs"), "popup missing:\n{screen}");
        assert!(
            screen
                .lines()
                .any(|row| row.starts_with("     src/main.rs ")),
            "popup starts at the input's padded left edge:\n{screen}"
        );
        assert!(
            screen
                .lines()
                .nth(15)
                .unwrap()
                .ends_with("Test Model (test) · thinking off ─╮"),
            "autocomplete must not cover the model status:\n{screen}"
        );
    }

    #[test]
    fn enter_with_popup_open_inserts_instead_of_submitting() {
        let mut app = test_app_in(&autocomplete_cwd("enter"));
        type_text(&mut app, "@ma");
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        // The reference is now in the buffer, nothing was submitted (no run
        // started, no user cell in the transcript).
        assert_eq!(app.input.text(), "@src/main.rs ");
        assert!(!app.is_running());
        assert!(app.transcript.cells().is_empty());
        // The completed file token closed the popup (trailing space).
        assert!(!app.autocomplete.is_open());
    }

    #[test]
    fn esc_with_popup_open_closes_popup_not_the_app() {
        let mut app = test_app_in(&autocomplete_cwd("esc"));
        type_text(&mut app, "@ma");
        assert!(app.autocomplete.is_open());
        let esc = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.on_terminal_event(esc.clone());
        assert!(!app.autocomplete.is_open());
        assert!(!app.should_quit);
        assert_eq!(app.input.text(), "@ma");
        let screen = draw(&mut app, 80, 20);
        assert!(
            !screen.contains("src/main.rs"),
            "popup should be gone:\n{screen}"
        );
        app.on_terminal_event(esc);
        assert!(app.input.is_empty());
    }

    #[test]
    fn double_esc_discards_only_the_current_draft() {
        let mut app = test_app();
        app.input.insert_str("previous prompt");
        app.input.submit();
        let esc = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.on_terminal_event(Event::Paste("draft\n日本語".into()));
        app.on_terminal_event(esc.clone());
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)));
        app.on_terminal_event(esc.clone());
        assert_eq!(app.input.text(), "draft\n日本語");
        app.on_terminal_event(Event::Paste("!".into()));
        app.on_terminal_event(esc.clone());
        assert_eq!(app.input.text(), "draft\n日本!語");

        app.last_esc = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(1));
        app.on_terminal_event(esc.clone());
        assert_eq!(
            app.input.text(),
            "draft\n日本!語",
            "an expired press cannot clear"
        );
        app.on_terminal_event(esc);
        assert!(app.input.is_empty());
        assert_eq!(app.input.cursor(), 0);
        app.input.history_prev();
        assert_eq!(app.input.text(), "previous prompt");
        app.input.history_next();
        assert!(app.input.is_empty());
    }

    #[test]
    fn slash_help_produces_a_local_notice_without_prompting() {
        let mut app = test_app();
        type_text(&mut app, "/help");
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        // Handled locally, no run started, a Notice cell lists the commands.
        assert!(!app.is_running());
        let notice = app.transcript.cells().iter().any(|c| {
            matches!(c, Cell::Notice { text } if text.contains("/model") && text.contains("/usage") && text.contains("/quit, /exit  - Quit cupel"))
        });
        assert!(notice, "expected /help notice");
        let keys = app
            .transcript
            .cells()
            .iter()
            .find_map(|cell| match cell {
                Cell::Notice { text } if text.contains("prompt keys:") => Some(text),
                _ => None,
            })
            .expect("expected prompt key help");
        assert!(keys.contains("Shift+Enter  - insert a newline"));
        assert!(keys.contains("Ctrl+Enter   - steer"));
        assert!(keys.contains("Ctrl+N       - steer next"));
        assert!(keys.contains("can still run commands"));
        assert!(keys.contains("Up/Down      - move by line; browse history from an empty editor"));
        assert!(keys.contains("Ctrl/Alt+Left/Right - jump by word"));
        assert!(!keys.contains("Alt+Enter"));

        let screen = draw(&mut app, 80, 16);
        assert!(
            screen.contains("commands:"),
            "help should open at the top:\n{screen}"
        );
        assert!(
            screen.contains("/clear  - Clear displayed output"),
            "{screen}"
        );
    }

    #[test]
    fn slash_typing_opens_command_popup() {
        let mut app = test_app();
        type_text(&mut app, "/he");
        assert!(app.autocomplete.is_open(), "command popup should open");
        let screen = draw(&mut app, 80, 20);
        assert!(screen.contains("help"), "popup missing:\n{screen}");
        // Accept via Enter, inserts, does not submit.
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(app.input.text(), "/help ");

        let mut app = test_app();
        type_text(&mut app, "/ex");
        assert!(app.autocomplete.is_open());
        let screen = draw(&mut app, 80, 20);
        assert!(screen.contains("exit"), "popup missing:\n{screen}");
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(app.input.text(), "/exit ");
        assert!(!app.should_quit);
        assert!(app.pending_prompt.is_none());
    }

    #[test]
    fn shift_enter_with_autocomplete_open_inserts_a_newline() {
        let mut app = test_app();
        type_text(&mut app, "/he");
        assert!(app.autocomplete.visible().is_some());
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::SHIFT,
        )));
        assert_eq!(app.input.text(), "/he\n");
        assert!(app.pending_prompt.is_none());
        assert!(!app.is_running());
    }

    #[test]
    fn slash_quit_and_exit_quit_without_prompting() {
        for command in ["/quit", "/exit"] {
            let mut app = test_app();
            type_text(&mut app, command);
            app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
            app.on_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            )));
            assert!(app.should_quit, "{command} should quit");
            assert!(!app.is_running());
            assert!(app.pending_prompt.is_none());
            assert!(app.transcript.cells().is_empty());
        }
    }

    #[test]
    fn input_viewport_follows_the_cursor_past_the_height_cap() {
        let mut app = test_app();
        // 8 explicit lines, the input box caps at 5 visible rows, so the
        // viewport must scroll to keep the cursor's line (the last one) on
        // screen.
        app.input
            .insert_str("line0\nline1\nline2\nline3\nline4\nline5\nline6\nline7");
        let screen = draw(&mut app, 80, 20);
        assert!(
            screen.contains("line7"),
            "cursor line must be visible:\n{screen}"
        );
        assert!(
            !screen.contains("line0"),
            "scrolled-out line must be hidden:\n{screen}"
        );
    }

    #[test]
    fn input_scrollbar_only_appears_for_overflow_and_hides_after_resizing() {
        for (text, overflowing) in [
            (String::new(), false),
            ("zero\none\ntwo\nthree\nfour".into(), false),
            ("zero\none\ntwo\nthree\nfour\nfive".into(), true),
            ("abcdefghij ".repeat(8), true),
        ] {
            let mut app = test_app();
            app.input.insert_str(&text);
            let screen = draw(&mut app, 12, 24);
            assert_eq!(screen.contains('█'), overflowing, "{text:?}:\n{screen}");
        }

        let mut app = test_app();
        app.input.insert_str(&"abcdefghij ".repeat(8));
        assert!(draw(&mut app, 12, 24).contains('█'));
        let screen = draw(&mut app, 80, 24);
        assert!(!screen.lines().any(|row| row.ends_with('█')), "{screen}");
        assert!(draw(&mut app, 12, 24).contains('█'));
        let _ = app.input.submit();
        assert!(!draw(&mut app, 12, 24).contains('█'));
    }

    #[test]
    fn input_scrollbar_stays_in_the_draft_rows_and_follows_the_cursor() {
        for (width, height) in [(40, 24), (12, 20), (30, 16)] {
            let mut app = test_app();
            app.input
                .insert_str("line0\nline1\nline2\nline3\nline4\nline5\nline6\nline7");
            let screen = draw(&mut app, width, height);
            let inner = app.last_input_inner;
            let bottom = usize::from(inner.bottom() - 1);
            assert!(
                screen.lines().nth(bottom).unwrap().ends_with('█'),
                "{screen}"
            );
            assert!(screen.contains("line7"), "{screen}");

            for _ in 0..app.input.cursor() {
                app.input.move_left();
            }
            let screen = draw(&mut app, width, height);
            assert_eq!(app.last_input_scroll, 0);
            let top = usize::from(inner.y);
            assert!(screen.lines().nth(top).unwrap().ends_with('█'), "{screen}");
            assert!(screen.contains("line0"), "{screen}");
            for row in [top - 1, bottom + 1] {
                assert!(
                    !screen.lines().nth(row).unwrap().ends_with(['█', '│']),
                    "{screen}"
                );
            }
            if width == 40 {
                assert!(screen.contains("❯ line0"));
                assert!(screen.contains("> line1"));
            }
        }
    }

    #[test]
    fn input_scrollbar_mouse_browses_without_moving_cursor_and_editing_resumes_following() {
        let mut app = test_app();
        app.input
            .insert_str("line0\nline1\nline2\nline3\nline4\nline5\nline6\nline7\nline8");
        let _ = draw(&mut app, 80, 24);
        let area = app.last_input_scrollbar_area;
        let cursor = app.input.cursor();
        let text = app.input.text().to_string();
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            area.x,
            area.y,
        ));
        let screen = draw(&mut app, 80, 24);
        assert_eq!(app.last_input_scroll, 0);
        assert!(screen.contains("line0"), "{screen}");
        assert!(!screen.contains("line8"), "{screen}");
        assert_eq!(app.input.cursor(), cursor);
        assert_eq!(app.input.text(), text);
        assert!(app.text_selection.is_none());
        assert_eq!(app.scroll_from_bottom, 0);

        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Drag(MouseButton::Left),
            0,
            area.y + area.height / 2,
        ));
        let _ = draw(&mut app, 80, 24);
        assert_eq!(app.last_input_scroll, app.last_input_max_scroll / 2);
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Drag(MouseButton::Left),
            0,
            u16::MAX,
        ));
        let screen = draw(&mut app, 80, 24);
        assert_eq!(app.last_input_scroll, app.last_input_max_scroll);
        assert!(screen.contains("line8"), "{screen}");
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Drag(MouseButton::Left),
            0,
            0,
        ));
        let _ = draw(&mut app, 80, 24);
        assert_eq!(app.last_input_scroll, 0);

        app.on_terminal_event(scrollbar_mouse(MouseEventKind::Up(MouseButton::Left), 0, 0));
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Drag(MouseButton::Left),
            area.x,
            area.bottom() - 1,
        ));
        let _ = draw(&mut app, 80, 24);
        assert_eq!(app.last_input_scroll, 0, "release ends the drag");
        press(&mut app, KeyCode::Left);
        let _ = draw(&mut app, 80, 24);
        assert_eq!(app.last_input_scroll, app.last_input_max_scroll);

        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            area.x,
            area.y,
        ));
        let _ = draw(&mut app, 80, 24);
        app.on_terminal_event(Event::Paste(" pasted".into()));
        let screen = draw(&mut app, 80, 24);
        assert!(screen.contains("pasted"), "{screen}");
        assert_eq!(app.last_input_scroll, app.last_input_max_scroll);
    }

    #[test]
    fn input_scrollbar_drag_cancels_on_focus_resize_capture_and_hidden_bar() {
        for event in [Event::FocusLost, Event::Resize(60, 20)] {
            let mut app = test_app();
            app.input.insert_str(&"line\n".repeat(10));
            let _ = draw(&mut app, 80, 24);
            let area = app.last_input_scrollbar_area;
            app.on_terminal_event(scrollbar_mouse(
                MouseEventKind::Down(MouseButton::Left),
                area.x,
                area.y,
            ));
            app.on_terminal_event(event);
            app.on_terminal_event(scrollbar_mouse(
                MouseEventKind::Drag(MouseButton::Left),
                area.x,
                area.bottom() - 1,
            ));
            let _ = draw(&mut app, 80, 24);
            assert_eq!(app.last_input_scroll, 0);
        }

        let mut app = test_app();
        app.input.insert_str(&"abcdefghij ".repeat(8));
        let _ = draw(&mut app, 12, 24);
        let area = app.last_input_scrollbar_area;
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            area.x,
            area.y,
        ));
        assert!(app.input_scrollbar_dragging);
        let _ = draw(&mut app, 80, 24);
        assert!(app.last_input_scrollbar_area.is_empty());
        assert!(!app.input_scrollbar_dragging);
        let _ = draw(&mut app, 12, 24);
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Drag(MouseButton::Left),
            area.x,
            area.y,
        ));
        assert!(app.input_scroll_override.is_none());

        assert!(!app.apply_mouse_toggle());
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            area.x,
            area.y,
        ));
        assert!(app.input_scroll_override.is_none());
        assert!(app.apply_mouse_toggle());
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            area.x,
            area.y,
        ));
        assert!(app.input_scrollbar_dragging);
        let _ = draw(&mut app, 14, 24);
        assert!(
            !app.input_scrollbar_dragging,
            "geometry changes cancel dragging"
        );
    }

    #[test]
    fn modified_arrows_jump_words_and_plain_arrows_still_move_one_char() {
        for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
            let mut app = test_app();
            app.input.insert_str("héllo world");
            app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Left, modifiers)));
            assert_eq!(app.input.cursor(), 6);
            press(&mut app, KeyCode::Left);
            assert_eq!(app.input.cursor(), 5);
            press(&mut app, KeyCode::Right);
            assert_eq!(app.input.cursor(), 6);
            app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Right, modifiers)));
            assert_eq!(app.input.cursor(), 11);
        }
    }

    #[test]
    fn up_down_edit_multiline_or_wrapped_drafts_without_recalling_history() {
        for draft in ["hello world", "hello\nworld"] {
            let mut app = test_app();
            app.input.insert_str("old prompt");
            let _ = app.input.submit();
            app.input.insert_str(draft);
            let _ = draw(&mut app, 12, 20);
            for key in [KeyCode::Up, KeyCode::Down] {
                app.on_terminal_event(Event::Key(KeyEvent::new(key, KeyModifiers::SHIFT)));
                assert_eq!(app.input.text(), draft);
            }
            for _ in 0..2 {
                press(&mut app, KeyCode::Up);
                assert_eq!(app.input.text(), draft);
                assert_eq!(app.input.cursor(), 5);
            }
            press(&mut app, KeyCode::Down);
            assert_eq!(app.input.text(), draft);
            assert_eq!(app.input.cursor(), 11);
            assert!(!app.autocomplete.is_open());
            assert!(app.pending_prompt.is_none());
        }
        let mut app = test_app();
        app.input.insert_str("first");
        app.input.submit();
        app.input.insert_str("second");
        app.input.submit();
        press(&mut app, KeyCode::Up);
        assert_eq!(app.input.text(), "second");
        press(&mut app, KeyCode::Up);
        assert_eq!(app.input.text(), "first");
        press(&mut app, KeyCode::Down);
        assert_eq!(app.input.text(), "second");
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.input.text(), "secon");
    }

    #[test]
    fn clicking_wrapped_input_positions_the_terminal_cursor_and_inserts_there() {
        let mut app = test_app();
        app.input.insert_str("hello world");
        let mut terminal = Terminal::new(TestBackend::new(12, 20)).unwrap();
        terminal
            .draw(|frame| render(frame, &mut app, frame.area(), &CUPEL))
            .unwrap();
        let inner = app.last_input_inner;
        let position = Position::new(inner.x + 2, inner.y + 1);
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            position.x,
            position.y,
        ));
        assert_eq!(app.input.cursor(), 8);
        terminal
            .draw(|frame| render(frame, &mut app, frame.area(), &CUPEL))
            .unwrap();
        assert_eq!(terminal.get_cursor_position().unwrap(), position);
        type_text(&mut app, "X");
        assert_eq!(app.input.text(), "hello woXrld");
    }

    #[test]
    fn input_clicks_respect_scroll_wide_characters_and_selection_mode() {
        let mut app = test_app();
        app.input
            .insert_str("zero\none\ntwo\n日本語\nfour\nfive\nsix\nseven");
        let _ = draw(&mut app, 80, 24);
        assert_eq!(app.last_input_scroll, 3);
        let inner = app.last_input_inner;
        let click = scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            inner.x + 2,
            inner.y,
        );
        app.mouse_captured = false;
        let original = app.input.cursor();
        app.on_terminal_event(click.clone());
        assert_eq!(
            app.input.cursor(),
            original,
            "selection mode owns the mouse"
        );
        app.mouse_captured = true;
        app.on_terminal_event(click);
        assert_eq!(app.input.cursor(), 14); // after 日, before 本
        type_text(&mut app, "X");
        assert!(app.input.text().contains("日X本語"));

        while app.input.cursor() > 0 {
            press(&mut app, KeyCode::Left);
        }
        let _ = draw(&mut app, 80, 24);
        assert_eq!(app.last_input_scroll, 0);
        assert!(draw(&mut app, 80, 24).contains("zero"));
    }

    #[test]
    fn input_clicks_ignore_model_status_and_track_resizes_and_pane_offsets() {
        let mut app = test_app();
        app.input.insert_str("hello world");
        let mut terminal = Terminal::new(TestBackend::new(40, 24)).unwrap();
        let render_offset = |frame: &mut Frame<'_>, app: &mut App, width| {
            render(frame, app, Rect::new(5, 0, width, 24), &CUPEL);
        };
        terminal
            .draw(|frame| render_offset(frame, &mut app, 12))
            .unwrap();
        let inner = app.last_input_inner;
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            inner.x,
            inner.y - 1,
        ));
        assert_eq!(app.input.cursor(), 11, "status is not editable text");
        terminal
            .draw(|frame| render_offset(frame, &mut app, 30))
            .unwrap();
        let inner = app.last_input_inner;
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            inner.x + 8,
            inner.y,
        ));
        assert_eq!(app.input.cursor(), 8);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.input.cursor(), 8, "empty history preserves cursor");
    }

    #[test]
    fn resumed_history_replays_into_transcript_cells() {
        use cupel_agent::AgentMessage;
        use cupel_core::types::{
            Api, AssistantContent, AssistantMessage as CoreAssistant, Message, StopReason,
            TextContent, ToolCall, ToolResultMessage, Usage, now_ms,
        };

        // Seed an Agent the way resume does, then build the App around it.
        let model = cupel_core::catalog::builtin_models().remove(0);
        let registry = Arc::new(cupel_core::provider::Registry::new());
        let assistant = CoreAssistant {
            content: vec![
                AssistantContent::Text(TextContent::plain("the answer")),
                AssistantContent::ToolCall(ToolCall {
                    thought_signature: None,
                    id: "call_1".into(),
                    name: "grep".into(),
                    arguments: serde_json::json!({"pattern": "bug"}),
                }),
                AssistantContent::ToolCall(ToolCall {
                    thought_signature: None,
                    id: "call_2".into(),
                    name: "apply_patch".into(),
                    arguments: serde_json::json!({"input": "*** Begin Patch\n*** Update File: src/main.rs\n@@\n-bug();\n+fix();\n*** End Patch"}),
                }),
            ],
            api: Api::from("mock"),
            provider: cupel_core::types::Provider::from("mock"),
            model: "mock".into(),
            response_model: None,
            response_id: None,
            replay_items: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            error_kind: None,
            timestamp: now_ms(),
        };
        let patch_main = ToolResultMessage {
            tool_call_id: "call_2".into(),
            tool_name: "apply_patch".into(),
            content: vec![cupel_core::types::ToolResultContent::Text(
                TextContent::plain("Success. Updated the following files:\nM src/main.rs"),
            )],
            details: Some(serde_json::json!({"diff": "-1 bug();\n+1 fix();"})),
            is_error: false,
            timestamp: now_ms(),
        };
        let tool_result = ToolResultMessage {
            tool_call_id: "call_1".into(),
            tool_name: "grep".into(),
            content: vec![cupel_core::types::ToolResultContent::Text(
                TextContent::plain("src/main.rs:1: bug"),
            )],
            details: None,
            is_error: false,
            timestamp: now_ms(),
        };
        let mut options = AgentOptions::new(model, registry);
        options.messages = vec![
            AgentMessage::user_text("old question"),
            AgentMessage::Llm(Message::Assistant(assistant)),
            AgentMessage::Llm(Message::ToolResult(tool_result)),
            AgentMessage::Llm(Message::ToolResult(patch_main)),
        ];
        let agent = Agent::new(options);
        let recorder = cupel_coding_agent::session::SessionRecorder::new(
            None,
            std::path::Path::new("/tmp"),
            "cupel-resumed",
            "test-model",
        );
        let mut app = App::new(
            agent,
            SessionMeta {
                model_name: "Test Model".into(),
                provider: "test".into(),
                cwd: "/tmp".into(),
                templates: Vec::new(),
                // Real builtin catalog so /model and /provider tests exercise
                // the same data the app ships with.
                models: cupel_core::catalog::builtin_models(),
                settings: cupel_coding_agent::settings::Settings::default(),
                home: None,
                startup_warning: None,
                warnings: Vec::new(),
                context_files: Vec::new(),
                skills: Vec::new(),
                plugins: cupel_coding_agent::mcp::Plugins::default(),
                base_system_prompt: String::new(),
            },
            recorder,
        );

        // Leave room for the replayed history and the padded user message.
        let screen = draw(&mut app, 80, 28);
        assert!(
            screen.contains("resumed session cupel-resumed (4 messages)"),
            "resume notice missing:\n{screen}"
        );
        assert!(screen.contains("old question"), "user cell:\n{screen}");
        assert!(screen.contains("the answer"), "assistant cell:\n{screen}");
        assert!(
            screen.contains("src/main.rs:1: bug"),
            "tool result attached:\n{screen}"
        );
        assert!(screen.contains("+1 fix();"), "diff replayed:\n{screen}");
        assert!(!screen.contains("Updated the following"), "{screen}");
        assert_eq!(app.tool_display, ToolDisplay::Preview);
        assert!(app.transcript.cells().iter().all(|cell| !matches!(
            cell,
            Cell::Tool { display, .. } if *display != ToolDisplay::Preview
        )));
    }

    fn activity_card(id: &str, exit: i32) -> Cell {
        let text = (0..40)
            .map(|i| format!("row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let details = serde_json::json!({"codeOperations":[{
            "tool":"bash","description":format!("$ {id}"),"exitCode":exit
        }]});
        Cell::Tool {
            name: "code".into(),
            call: "code".into(),
            id: id.into(),
            display: ToolDisplay::Preview,
            started_at: None,
            live: None,
            result: Some(ToolOutcome {
                code: transcript::CodeSummary::from_details(&details, &text),
                text,
                is_error: false,
                failure_reason: None,
                skill: None,
                diff: None,
                took: None,
            }),
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(32))]
        #[test]
        fn prop_activity_navigation_preserves_draft_and_focus_across_appends(
            draft in "[a-zA-Zé界]{1,32}", keys in proptest::collection::vec(0_usize..6, 1..48),
        ) {
            let mut app = test_app();
            app.input.insert_str(&draft);
            let first = app.transcript.cells().len();
            for i in 0..3 { app.transcript.push(activity_card(&i.to_string(), 0)); }
            press(&mut app, KeyCode::F(6));
            let mut last = first + 2;
            let mut selected = last;
            for key in keys {
                match key {
                    0 => { press(&mut app, KeyCode::Home); selected = first; }
                    1 => { press(&mut app, KeyCode::End); selected = last; }
                    2 => { press(&mut app, KeyCode::Char('k')); selected = selected.saturating_sub(1).max(first); }
                    3 => { press(&mut app, KeyCode::Char('j')); selected = (selected + 1).min(last); }
                    4 => { press(&mut app, KeyCode::Enter); }
                    _ => {
                        last += 1;
                        app.transcript.push(activity_card(&last.to_string(), 0));
                    }
                }
                assert_eq!(app.activity_focus.as_ref().unwrap().cell, selected);
                assert_eq!(app.input.text(), draft);
            }
            press(&mut app, KeyCode::Esc);
            assert!(app.activity_focus.is_none());
            assert_eq!(app.input.text(), draft);
        }
    }

    #[test]
    fn f6_browses_tools_without_typing_or_stealing_focus_on_new_output() {
        let mut app = test_app();
        press(&mut app, KeyCode::F(6));
        assert!(app.activity_focus.is_none());
        type_text(&mut app, "draft");
        app.transcript.push(activity_card("first", 0));
        app.transcript.push(Cell::Assistant {
            text: "checking".into(),
        });
        app.transcript.push(activity_card("second", 101));
        app.transcript.push(activity_card("third", 0));
        assert!(draw(&mut app, 100, 24).contains("F6 activity"));
        press(&mut app, KeyCode::F(6));
        assert!(draw(&mut app, 100, 24).contains("Activity  3 of 3"));
        press(&mut app, KeyCode::Char('f'));
        let screen = draw(&mut app, 100, 24);
        assert!(
            screen.contains("Activity  2 of 3") && screen.contains("❯× ›_ Run  second"),
            "{screen}"
        );
        press(&mut app, KeyCode::Char('k'));
        assert!(draw(&mut app, 100, 24).contains("Activity  1 of 3"));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Enter);
        app.on_terminal_event(Event::Paste("unwanted".into()));
        app.transcript.push(activity_card("fourth", 0));
        let expanded = draw(&mut app, 72, 18);
        assert!(
            expanded.contains("Activity  2 of 4") && expanded.contains("row 0"),
            "{expanded}"
        );
        press(&mut app, KeyCode::PageDown);
        assert!(!draw(&mut app, 72, 18).contains("row 0"));
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::End);
        assert!(draw(&mut app, 72, 18).contains("Activity  4 of 4"));
        press(&mut app, KeyCode::Home);
        assert!(draw(&mut app, 72, 18).contains("Activity  1 of 4"));
        press(&mut app, KeyCode::Esc);
        assert!(app.activity_focus.is_none());
        assert!(draw(&mut app, 72, 18).contains("fourth"));
        type_text(&mut app, "jkf");
        assert_eq!(app.input.text(), "draftjkf");
        press(&mut app, KeyCode::F(6));
        press(&mut app, KeyCode::F(6));
        assert!(app.activity_focus.is_none());
    }

    #[test]
    fn ctrl_t_cycles_tool_display_and_a_click_expands_one() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let mut app = test_app();
        app.transcript.append_thinking("looking");
        for id in ["1", "2"] {
            app.transcript.push(Cell::Tool {
                id: id.into(),
                name: "read".into(),
                call: format!("read file{id}.rs"),
                display: ToolDisplay::Preview,
                started_at: None,
                live: None,
                result: Some(ToolOutcome {
                    text: (1..=9)
                        .map(|i| format!("row {i}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    is_error: false,
                    failure_reason: None,
                    diff: None,
                    skill: None,
                    code: None,
                    took: None,
                }),
            });
        }
        app.transcript.push(Cell::Tool {
            id: "patch".into(),
            name: "apply_patch".into(),
            call: "apply_patch src/main.rs".into(),
            display: ToolDisplay::Preview,
            started_at: None,
            live: None,
            result: Some(ToolOutcome {
                text: "Success".into(),
                is_error: false,
                failure_reason: None,
                diff: Some("-1 old();\n+1 new();".into()),
                skill: None,
                code: None,
                took: None,
            }),
        });
        // Wide enough that the marker line renders unwrapped.
        let screen = draw(&mut app, 120, 40);
        assert!(
            screen.contains("... (3 more lines, click to expand)"),
            "{screen}"
        );
        assert!(
            !screen.contains("row 9"),
            "hidden while collapsed:\n{screen}"
        );

        // A click on the first tool's header expands just that cell.
        let line = app
            .last_line_cells
            .iter()
            .position(|cell| *cell == Some(1))
            .expect("first tool mapped");
        let row = app.last_transcript_inner.y + (line - app.last_top_line) as u16;
        app.on_terminal_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: app.last_transcript_inner.x + 1,
            row,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(
            app.transcript.cells()[1],
            Cell::Tool {
                display: ToolDisplay::Full,
                ..
            }
        ));
        assert!(matches!(
            app.transcript.cells()[2],
            Cell::Tool {
                display: ToolDisplay::Preview,
                ..
            }
        ));
        assert_eq!(
            app.selected_cell, None,
            "a tool click toggles, it never selects"
        );
        let screen = draw(&mut app, 120, 40);
        assert_eq!(screen.matches("row 9").count(), 1, "{screen}");

        // Ctrl+T overrides individual cells: preview -> collapsed -> full -> preview.
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Char('t'),
            KeyModifiers::CONTROL,
        )));
        let screen = draw(&mut app, 120, 40);
        assert_eq!(app.tool_display, ToolDisplay::Collapsed);
        assert!(!screen.contains("row 1"), "{screen}");
        assert!(!screen.contains("row 9"), "{screen}");
        for index in [1, 2] {
            assert_eq!(
                app.last_line_cells
                    .iter()
                    .filter(|cell| **cell == Some(index))
                    .count(),
                1
            );
        }
        assert!(
            screen.contains("-1 old();") && screen.contains("+1 new();"),
            "{screen}"
        );
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Char('t'),
            KeyModifiers::CONTROL,
        )));
        let screen = draw(&mut app, 120, 40);
        assert_eq!(app.tool_display, ToolDisplay::Full);
        assert_eq!(screen.matches("row 9").count(), 2, "{screen}");
        assert!(!screen.contains("expand"), "{screen}");
        assert!(
            screen.contains("-1 old();") && screen.contains("+1 new();"),
            "{screen}"
        );
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Char('t'),
            KeyModifiers::CONTROL,
        )));
        let screen = draw(&mut app, 120, 40);
        assert_eq!(app.tool_display, ToolDisplay::Preview);
        assert_eq!(screen.matches("row 1").count(), 2, "{screen}");
        assert!(!screen.contains("row 9"), "{screen}");
        assert!(
            screen.contains("-1 old();") && screen.contains("+1 new();"),
            "{screen}"
        );
    }

    #[tokio::test]
    async fn streamed_tool_calls_inherit_each_ctrl_t_display_mode() {
        let mut app = test_app();
        for expected in [
            ToolDisplay::Preview,
            ToolDisplay::Collapsed,
            ToolDisplay::Full,
            ToolDisplay::Preview,
        ] {
            assert_eq!(app.tool_display, expected);
            app.on_agent_event(Some(AgentEvent::MessageUpdate {
                event: cupel_core::types::AssistantMessageEvent::ToolCallEnd {
                    content_index: 0,
                    tool_call: cupel_core::types::ToolCall {
                        thought_signature: None,
                        id: format!("call-{expected:?}"),
                        name: "read".into(),
                        arguments: serde_json::json!({"path": "src/main.rs"}),
                    },
                },
            }))
            .await;
            assert!(app.transcript.cells().iter().all(|cell| matches!(
                cell,
                Cell::Tool { display, .. } if *display == expected
            )));
            app.on_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::Char('t'),
                KeyModifiers::CONTROL,
            )));
        }
    }

    /// A finished assistant message for event tests.
    pub(crate) fn assistant_message(
        text: &str,
        stop_reason: cupel_core::types::StopReason,
        total_tokens: u64,
    ) -> cupel_agent::AgentMessage {
        use cupel_core::types::{Api, AssistantContent, TextContent, Usage, now_ms};
        cupel_agent::AgentMessage::Llm(cupel_core::types::Message::Assistant(
            cupel_core::types::AssistantMessage {
                content: vec![AssistantContent::Text(TextContent::plain(text))],
                api: Api::from("mock"),
                provider: cupel_core::types::Provider::from("mock"),
                model: "mock".into(),
                response_model: None,
                response_id: None,
                replay_items: None,
                usage: Usage {
                    total_tokens,
                    ..Usage::default()
                },
                stop_reason,
                error_message: None,
                error_kind: None,
                timestamp: now_ms(),
            },
        ))
    }

    #[tokio::test]
    async fn the_usage_line_counts_reasoning_tokens() {
        let mut app = test_app();
        let mut message = assistant_message("ok", cupel_core::types::StopReason::Stop, 0);
        if let cupel_agent::AgentMessage::Llm(cupel_core::types::Message::Assistant(assistant)) =
            &mut message
        {
            assistant.usage.output = 400;
            assistant.usage.reasoning = Some(312);
        }
        app.on_agent_event(Some(AgentEvent::MessageEnd { message }))
            .await;
        assert!(matches!(
            app.transcript.cells().last(),
            Some(Cell::Usage { text }) if text == "[0 in / 400 out (312 reasoning) / 0 cached, $0.0000]"
        ));
    }

    #[tokio::test]
    async fn footer_and_chat_show_decimal_token_counts() {
        let mut app = test_app();
        let mut message = assistant_message("ok", cupel_core::types::StopReason::Stop, 48_234);
        if let cupel_agent::AgentMessage::Llm(cupel_core::types::Message::Assistant(assistant)) =
            &mut message
        {
            assistant.usage.input = 12_345;
            assistant.usage.output = 2_789;
            assistant.usage.reasoning = Some(1_234);
            assistant.usage.cache_read = 32_100;
            assistant.usage.cost.total = 1.23456;
        }
        app.on_agent_event(Some(AgentEvent::MessageEnd { message }))
            .await;

        let screen = draw(&mut app, 240, 20);
        assert!(
            screen.contains("[12.3k in / 2.8k out (1.2k reasoning) / 32.1k cached, $1.2346]"),
            "{screen}"
        );
        let window = app.agent.context_window();
        let percent = 48_234 * 100 / window;
        let footer = screen.lines().nth(18).expect("footer status row");
        assert!(
            footer.contains(&format!(
                "12.3k in · 2.8k out · 32.1k cached | ctx 48.2k/{} ({percent}%) ▱▱▱▱▱▱▱▱▱▱ | $1.2346",
                crate::token_count::format(window),
            )),
            "{screen}"
        );
        let compact = format!(" 12.3k in · 2.8k out · 32.1k cached | ctx {percent}% | $1.2346");
        let screen = draw(&mut app, compact.width() as u16, 20);
        assert_eq!(screen.lines().nth(18), Some(compact.as_str()), "{screen}");
        assert_eq!(app.context_tokens, 48_234);
        assert_eq!(app.session_totals().input, 12_345);
    }

    #[tokio::test]
    async fn thinking_off_says_when_the_model_cannot_turn_it_off() {
        // How many times the clamp was announced so far.
        fn clamp_notices(app: &App) -> usize {
            app.transcript
                .cells()
                .iter()
                .filter(|cell| {
                    matches!(cell, Cell::Notice { text } if text.contains("cannot turn thinking off"))
                })
                .count()
        }
        // The test app starts with thinking off on Claude Sonnet 5, which can
        // turn reasoning off, nothing to say.
        let mut app = test_app();
        assert_eq!(clamp_notices(&app), 0);

        submit_command(&mut app, "/model codex/gpt-6.1-sol");
        assert!(has_notice(
            &app,
            "GPT-6.1 Sol cannot turn thinking off, using minimal"
        ));
        // The footer shows the level that is really used.
        assert!(draw(&mut app, 200, 20).contains("thinking minimal"));
        // Asking for off again says it again.
        submit_command(&mut app, "/thinking off");
        assert_eq!(clamp_notices(&app), 2);

        // Persistent mode has no effort to clamp. Keep the switch-back hint on Codex.
        submit_command(&mut app, "/model codex/gpt-6.3-astra-persistent");
        assert!(!draw(&mut app, 200, 20).contains("thinking minimal"));
        submit_command(&mut app, "/thinking high");
        assert!(has_notice(
            &app,
            "Switch to /model codex/gpt-6.3-astra to set one"
        ));

        // Back on a model that can turn reasoning off, off is off again.
        submit_command(&mut app, "/model claude-sonnet-5");
        assert!(draw(&mut app, 200, 20).contains("thinking off"));
        assert_eq!(clamp_notices(&app), 2);
    }

    #[tokio::test]
    async fn footer_shows_context_usage_after_a_turn() {
        let mut app = test_app();
        assert!(
            draw(&mut app, 200, 20).contains("ctx 0/"),
            "meter starts empty"
        );
        app.on_agent_event(Some(AgentEvent::MessageEnd {
            message: assistant_message("ok", cupel_core::types::StopReason::Stop, 48_000),
        }))
        .await;
        let screen = draw(&mut app, 200, 20);
        let window = app.agent.context_window();
        assert!(
            screen.contains(&format!(
                "ctx 48.0k/{} ({}%)",
                crate::token_count::format(window),
                48_000 * 100 / window
            )),
            "{screen}"
        );
        // Several billed requests can leave a much smaller retained context.
        let mut continued = assistant_message("done", cupel_core::types::StopReason::Stop, 480_000);
        if let cupel_agent::AgentMessage::Llm(cupel_core::types::Message::Assistant(assistant)) =
            &mut continued
        {
            assistant.usage.input = 470_000;
            assistant.usage.output = 10_000;
            assistant.usage.context_tokens = Some(48_000);
        }
        app.on_agent_event(Some(AgentEvent::MessageEnd { message: continued }))
            .await;
        assert_eq!(app.context_tokens, 48_000);
        assert_eq!(app.session_totals().input, 470_000);
        assert_eq!(app.session_totals().output, 10_000);
        // A compaction resets the meter to the post compaction estimate.
        app.on_agent_event(Some(AgentEvent::CompactionEnd {
            tokens_before: 48_000,
            tokens_after: 12_000,
            error: None,
            summary: None,
            usage: None,
            messages: Vec::new(),
        }))
        .await;
        assert!(draw(&mut app, 200, 20).contains("ctx 12.0k/"));
    }

    #[test]
    fn footer_distinguishes_planning_window_from_maximum_after_model_switches() {
        let mut app = test_app();
        app.context_tokens = 48_000;
        // The windows come from models.dev through the catalog, so they are
        // read from the rows here, never pinned, a a catalog fetch that corrects
        // one must not break this test.
        let catalog = cupel_core::catalog::builtin_models();
        let row = |id: &str| catalog.iter().find(|m| m.id == id).expect(id).clone();

        for id in ["gpt-6.1-sol", "codex/gpt-6.1-sol"] {
            let model = row(id);
            let max = model
                .max_context_window
                .expect("a planning row has a ceiling");
            assert!(max > model.context_window, "{id}");
            run_command(&mut app, &format!("/model {id}"));
            let screen = draw(&mut app, 240, 20);
            let expected = format!(
                "ctx 48.0k/{} plan ({}%) · max {} ",
                crate::token_count::format(model.context_window),
                48_000 * 100 / model.context_window,
                crate::token_count::format(max)
            );
            assert!(screen.contains(&expected), "{id}: {screen}");
            assert!(screen.contains(" | $0.0000"), "{id}: {screen}");
        }

        let sonnet = row("claude-sonnet-5");
        assert!(sonnet.max_context_window <= Some(sonnet.context_window));
        run_command(&mut app, "/model claude-sonnet-5");
        let screen = draw(&mut app, 240, 20);
        let expected = format!(
            "ctx 48.0k/{} ({}%)",
            crate::token_count::format(sonnet.context_window),
            48_000 * 100 / sonnet.context_window
        );
        assert!(screen.contains(&expected), "{screen}");
        assert!(!screen.contains(" · max "), "{screen}");
    }

    #[test]
    fn footer_uses_the_expanded_window_after_model_selection() {
        let mut app = test_app();
        app.context_tokens = 560_000;
        for (id, expected) in [
            ("codex/gpt-6.2-sol", "ctx 560.0k/872.0k (64%)"),
            ("codex/gpt-6.3-astra", "ctx 560.0k/872.0k (64%)"),
            ("gpt-6.3-astra", "ctx 560.0k/922.0k (60%)"),
        ] {
            run_command(&mut app, &format!("/model {id}"));
            let screen = draw(&mut app, 240, 20);
            assert!(screen.contains(expected), "{id}: {screen}");
            assert!(!screen.contains(" · max "), "{id}: {screen}");
        }
    }

    #[test]
    fn footer_keeps_context_compact_without_a_larger_maximum() {
        let mut app = test_app();
        let mut model = app.agent.state().model;
        model.context_window = 272_000;
        app.context_tokens = 48_000;

        for maximum in [None, Some(272_000)] {
            model.max_context_window = maximum;
            app.agent.set_model(model.clone());
            let screen = draw(&mut app, 240, 20);
            assert!(
                screen.contains("ctx 48.0k/272.0k (17%) ▰▱▱▱▱▱▱▱▱▱"),
                "{screen}"
            );
            assert!(!screen.contains(" · max "), "{screen}");
            let narrow = draw(&mut app, 35, 20);
            assert_eq!(
                narrow.lines().nth(18).unwrap().trim(),
                "ctx 48.0k/272.0k (17%) | $0.0000"
            );
        }
    }

    #[test]
    fn footer_marks_only_discovered_ollama_windows_as_assumed() {
        let mut app = test_app();
        let model = cupel_coding_agent::ollama::models_from_tags(
            &serde_json::json!({"models": [{"name": "qwen3:8b"}]}),
            "http://localhost:11434",
        )
        .remove(0);
        app.meta.models.push(model.clone());
        app.context_tokens = 2_000;

        run_command(&mut app, "/model qwen3:8b");
        let screen = draw(&mut app, 240, 20);
        assert!(screen.contains("ctx 2.0k/4.1k assumed (48%)"), "{screen}");
        assert!(!screen.contains(" · max "), "{screen}");

        // Explicit models.json rows carry no discovery marker, even when
        // the provider and context window are identical to the fallback.
        let mut configured = serde_json::to_value(model).unwrap();
        configured["compat"]
            .as_object_mut()
            .unwrap()
            .remove("contextWindowAssumed");
        let configured = serde_json::from_value(configured).unwrap();
        app.meta.models = cupel_coding_agent::models::merge_models(vec![
            app.meta.models.clone(),
            vec![configured],
        ]);
        run_command(&mut app, "/model qwen3:8b");
        let screen = draw(&mut app, 240, 20);
        assert!(screen.contains("ctx 2.0k/4.1k (48%)"), "{screen}");
    }

    #[tokio::test]
    async fn a_length_stop_is_flagged_and_never_promoted_to_an_answer() {
        let mut app = test_app();
        app.on_agent_event(Some(AgentEvent::MessageUpdate {
            event: cupel_core::types::AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "half an ans".into(),
            },
        }))
        .await;
        app.on_agent_event(Some(AgentEvent::MessageEnd {
            message: assistant_message("half an ans", cupel_core::types::StopReason::Length, 0),
        }))
        .await;
        app.on_agent_event(Some(AgentEvent::AgentEnd {
            messages: Vec::new(),
        }))
        .await;
        let screen = draw(&mut app, 100, 20);
        assert!(screen.contains("error: response was truncated"), "{screen}");
        assert!(
            matches!(&app.transcript.cells()[0], Cell::Assistant { .. }),
            "a fragment is not an answer"
        );
    }

    #[tokio::test]
    async fn compaction_summary_becomes_its_own_cell() {
        let mut app = test_app();
        app.on_agent_event(Some(AgentEvent::CompactionEnd {
            tokens_before: 48_000,
            tokens_after: 12_000,
            error: None,
            summary: Some("## Goal\nfix the retry backoff".into()),
            usage: None,
            messages: Vec::new(),
        }))
        .await;
        assert!(matches!(
            app.transcript.cells().last(),
            Some(Cell::Summary { .. })
        ));
        let screen = draw(&mut app, 100, 20);
        assert!(screen.contains("[context summary]"), "{screen}");
        assert!(screen.contains("fix the retry backoff"), "{screen}");
        assert_eq!(
            style_of(&mut app, "fix the retry backoff").fg,
            CUPEL.reasoning.fg
        );
    }

    #[test]
    fn a_resumed_checkpoint_is_a_summary_cell_not_a_user_prompt() {
        let model = cupel_core::catalog::builtin_models().remove(0);
        let registry = Arc::new(cupel_core::provider::Registry::new());
        let mut options = AgentOptions::new(model, registry);
        options.messages = vec![cupel_agent::AgentMessage::user_text(format!(
            "{}\n\n## Goal\nship it",
            cupel_agent::compaction::COMPACTION_MARKER
        ))];
        let recorder = cupel_coding_agent::session::SessionRecorder::new(
            None,
            std::path::Path::new("/tmp"),
            "cupel-resumed",
            "test-model",
        );
        let mut app = App::new(
            Agent::new(options),
            SessionMeta {
                model_name: "Test Model".into(),
                provider: "test".into(),
                cwd: "/tmp".into(),
                templates: Vec::new(),
                models: cupel_core::catalog::builtin_models(),
                settings: cupel_coding_agent::settings::Settings::default(),
                home: None,
                startup_warning: None,
                warnings: Vec::new(),
                context_files: Vec::new(),
                skills: Vec::new(),
                plugins: cupel_coding_agent::mcp::Plugins::default(),
                base_system_prompt: String::new(),
            },
            recorder,
        );
        assert!(
            matches!(&app.transcript.cells()[1], Cell::Summary { text } if text.starts_with("## Goal"))
        );
        let screen = draw(&mut app, 100, 20);
        assert!(screen.contains("[context summary]"), "{screen}");
        assert!(!screen.contains("> [Conversation summary"), "{screen}");
    }

    /// The User cells in transcript order, which prompts reached a run.
    fn user_prompts(app: &App) -> Vec<&str> {
        app.transcript
            .cells()
            .iter()
            .filter_map(|cell| match cell {
                Cell::User { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn enter_while_running_queues_the_prompt() {
        let (mut app, requests) = crate::streaming_tests::answering_app();
        app.start_run("build it");
        submit_paste(&mut app, "no, the other file");
        assert!(app.input.is_empty(), "the prompt left the input box");
        assert_eq!(pending_text(&app), ["no, the other file"]);
        let screen = draw(&mut app, 80, 20);
        assert!(screen.contains("Follow-up: no, the other file"), "{screen}");
        assert!(screen.contains("alt+up to edit all queued messages"));

        while app.is_running() {
            let event = app.next_event().await;
            app.on_event(event).await;
        }
        assert_eq!(user_prompts(&app), ["build it", "no, the other file"]);
        assert_eq!(requests.lock().unwrap().len(), 2);
        assert!(app.agent.pending_inputs().is_empty());
        assert!(!draw(&mut app, 80, 20).contains("Follow-up:"));
    }

    fn pending_text(app: &App) -> Vec<String> {
        app.agent
            .pending_inputs()
            .into_iter()
            .filter_map(|(_, message)| crate::app::prompt_text(message))
            .collect()
    }

    #[tokio::test]
    async fn steer_next_binding_and_pending_rows_follow_delivery_order() {
        for (binding, key) in [("Ctrl+N", 'n'), ("Ctrl+P", 'p')] {
            let mut app = test_app();
            if key != 'n' {
                app.meta
                    .settings
                    .extra
                    .insert("steerNextKey".into(), binding.into());
            }
            app.start_run("build it");
            submit_paste(&mut app, "same");
            type_text(&mut app, "same");
            if key != 'n' {
                app.on_terminal_event(Event::Key(KeyEvent::new(
                    KeyCode::Char('n'),
                    KeyModifiers::CONTROL,
                )));
                assert_eq!(app.input.text(), "same");
            }
            app.on_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::Char(key),
                KeyModifiers::CONTROL,
            )));
            type_text(&mut app, "now");
            app.on_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::Char('j'),
                KeyModifiers::CONTROL,
            )));
            for (width, hint) in [(48, "next"), (120, "steer next")] {
                let screen = draw(&mut app, width, 20);
                assert!(
                    screen
                        .lines()
                        .last()
                        .unwrap()
                        .contains(&format!("{binding} {hint}")),
                    "{screen}"
                );
                let next = screen.find("Steer next: same").unwrap();
                let now = screen.find("Steer now: now").unwrap();
                let queued = screen.find("Follow-up: same").unwrap();
                assert!(next < now && now < queued, "{screen}");
            }
            app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT)));
            assert_eq!(app.input.text(), "same\n\nnow\n\nsame");
            assert!(app.agent.pending_inputs().is_empty());
            while app.is_running() {
                let event = app.next_event().await;
                app.on_event(event).await;
            }
            assert_eq!(user_prompts(&app), ["build it"]);
        }
    }

    #[tokio::test]
    async fn identical_prompt_does_not_acknowledge_a_waiting_follow_up() {
        let mut app = test_app();
        app.start_run("same");
        submit_paste(&mut app, "same");
        let event = app.next_event().await;
        assert!(matches!(
            event,
            crate::app::AppEvent::Agent(Some(AgentEvent::MessageEnd { .. }))
        ));
        app.on_event(event).await;
        assert_eq!(user_prompts(&app), ["same"]);
        app.abort_run();
        assert_eq!(app.input.text(), "same");
    }

    #[tokio::test]
    async fn alt_up_and_esc_take_queued_prompts_back() {
        let mut app = test_app();
        app.start_run("build it");
        submit_paste(&mut app, "first");

        // Alt+Up, back into the input box, the run keeps going.
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT)));
        assert_eq!(app.input.text(), "first");
        assert!(app.agent.pending_inputs().is_empty());
        assert!(app.agent.cancel_token().is_some_and(|t| !t.is_cancelled()));

        // Queue it again plus one more, start a draft, then Esc, all of it
        // lands in the input box, oldest first, and the run is aborted.
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        submit_paste(&mut app, "second");
        type_text(&mut app, "draft");
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert_eq!(app.input.text(), "first\n\nsecond\n\ndraft");
        assert!(app.agent.cancel_token().is_some_and(|t| t.is_cancelled()));
        // Taken back means never sent, the agent's copy is gone as well.
        assert!(app.agent.take_follow_up().is_none());

        while app.is_running() {
            let event = app.next_event().await;
            app.on_event(event).await;
        }
        assert_eq!(user_prompts(&app), ["build it"]);
    }

    #[tokio::test]
    async fn a_delivered_prompt_closes_the_turn_before_it() {
        let mut app = test_app();
        app.on_agent_event(Some(AgentEvent::MessageUpdate {
            event: cupel_core::types::AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "first answer".into(),
            },
        }))
        .await;
        app.on_agent_event(Some(AgentEvent::FollowUpStart)).await;
        app.on_agent_event(Some(AgentEvent::MessageEnd {
            message: cupel_agent::AgentMessage::user_text("next"),
        }))
        .await;
        assert!(matches!(
            app.transcript.cells(),
            [Cell::Answer { text: answer }, Cell::User { text: prompt }]
                if answer == "first answer" && prompt == "next"
        ));
    }

    #[test]
    fn ctrl_enter_while_idle_submits_the_prompt() {
        let mut app = test_app();
        type_text(&mut app, "build it");
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::CONTROL,
        )));
        assert!(app.input.is_empty());
        assert_eq!(app.pending_prompt.as_deref(), Some("build it"));
    }

    #[tokio::test]
    async fn shift_enter_while_running_only_inserts_a_newline() {
        let mut app = test_app();
        app.start_run("build it");
        type_text(&mut app, "first line");
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::SHIFT,
        )));
        type_text(&mut app, "second line");
        assert_eq!(app.input.text(), "first line\nsecond line");
        assert!(app.agent.pending_inputs().is_empty());
        assert!(app.pending_prompt.is_none());
        assert!(app.agent.take_steering().is_empty());
        assert!(app.agent.cancel_token().is_some_and(|t| !t.is_cancelled()));
    }

    #[tokio::test]
    async fn alt_enter_is_unbound() {
        for running in [false, true] {
            let mut app = test_app();
            if running {
                app.start_run("build it");
            }
            type_text(&mut app, "keep this draft");
            app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)));
            assert_eq!(app.input.text(), "keep this draft");
            assert!(app.pending_prompt.is_none());
            assert!(app.agent.pending_inputs().is_empty());
            assert!(app.agent.take_steering().is_empty());
        }
    }

    #[tokio::test]
    async fn ctrl_enter_while_running_steers_the_prompt() {
        let (mut app, requests) = crate::streaming_tests::answering_app();
        app.start_run("build it");
        type_text(&mut app, "use the other file");
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::CONTROL,
        )));
        assert!(app.input.is_empty(), "the prompt left the input box");
        assert_eq!(pending_text(&app), ["use the other file"]);
        assert!(app.agent.take_follow_up().is_none(), "steered, not queued");
        // Ctrl+J remains an alternative steering binding.
        type_text(&mut app, "and keep the tests");
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Char('j'),
            KeyModifiers::CONTROL,
        )));
        assert_eq!(
            pending_text(&app),
            ["use the other file", "and keep the tests"]
        );
        let screen = draw(&mut app, 80, 20);
        assert!(screen.contains("Steer now: use the other file"), "{screen}");
        assert!(screen.contains("Steer now: and keep the tests"), "{screen}");

        while app.is_running() {
            let event = app.next_event().await;
            app.on_event(event).await;
        }
        assert_eq!(
            user_prompts(&app),
            ["build it", "use the other file", "and keep the tests"]
        );
        assert!(app.agent.pending_inputs().is_empty());
        assert_eq!(requests.lock().unwrap().len(), 1);
        assert!(!draw(&mut app, 80, 20).contains("Steer now:"));
    }

    #[tokio::test]
    async fn a_prompt_steered_after_the_last_look_starts_the_next_run() {
        let (mut app, requests) = crate::streaming_tests::answering_app();
        app.start_run("build it");
        let mut steered = false;
        let mut runs = 0;
        while app.is_running() {
            let event = app.next_event().await;
            if matches!(
                event,
                crate::app::AppEvent::Agent(Some(AgentEvent::AgentEnd { .. }))
            ) {
                runs += 1;
            }
            // The run is over but its end is not handled yet, the loop
            // will never look at the steering queue again.
            if !steered
                && matches!(
                    event,
                    crate::app::AppEvent::Agent(Some(AgentEvent::AgentEnd { .. }))
                )
            {
                type_text(&mut app, "late");
                app.on_terminal_event(Event::Key(KeyEvent::new(
                    KeyCode::Char('n'),
                    KeyModifiers::CONTROL,
                )));
                type_text(&mut app, "late");
                app.on_terminal_event(Event::Key(KeyEvent::new(
                    KeyCode::Enter,
                    KeyModifiers::CONTROL,
                )));
                steered = true;
            }
            app.on_event(event).await;
        }
        assert!(steered);
        assert_eq!(runs, 2);
        assert_eq!(requests.lock().unwrap().len(), 2);
        assert_eq!(user_prompts(&app), ["build it", "late", "late"]);
        assert!(!has_notice(&app, "interrupted to steer"));
        assert!(app.agent.pending_inputs().is_empty());
    }

    #[tokio::test]
    async fn a_reply_cut_short_by_steering_is_no_error() {
        let mut app = test_app();
        app.on_agent_event(Some(AgentEvent::MessageUpdate {
            event: cupel_core::types::AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "half a plan".into(),
            },
        }))
        .await;
        app.on_agent_event(Some(AgentEvent::SteeringInterrupted))
            .await;
        app.on_agent_event(Some(AgentEvent::MessageEnd {
            message: assistant_message("half a plan", cupel_core::types::StopReason::Aborted, 0),
        }))
        .await;
        app.on_agent_event(Some(AgentEvent::MessageEnd {
            message: cupel_agent::AgentMessage::user_text("smaller steps"),
        }))
        .await;
        // The partial prose stays plain prose, it is no final answer.
        assert!(matches!(
            app.transcript.cells(),
            [
                Cell::Assistant { text: partial },
                Cell::Notice { text: notice },
                Cell::User { text: prompt },
            ] if partial == "half a plan"
                && notice == "interrupted to steer"
                && prompt == "smaller steps"
        ));
    }

    #[tokio::test]
    async fn esc_takes_steered_prompts_back_first() {
        let mut app = test_app();
        app.start_run("build it");
        type_text(&mut app, "steered");
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::CONTROL,
        )));
        submit_paste(&mut app, "queued");
        type_text(&mut app, "next");
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Char('n'),
            KeyModifiers::CONTROL,
        )));
        type_text(&mut app, "draft");
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert_eq!(app.input.text(), "steered\n\nnext\n\nqueued\n\ndraft");
        assert!(app.agent.pending_inputs().is_empty());
        // Taken back means never sent, the agent's copies are gone as well.
        assert!(app.agent.take_steering().is_empty());
        assert!(app.agent.take_follow_up().is_none());
    }

    #[tokio::test]
    async fn the_spinner_turns_with_every_tick_while_running() {
        let mut app = test_app();
        // A run against the empty registry errors in the background, until
        // its events are pumped the app counts as running.
        app.start_run("spin");
        assert!(draw(&mut app, 80, 20).contains("◓ waiting for the model · 0s"));
        assert_eq!(style_of(&mut app, "◓").fg, CUPEL.notice.fg);
        app.tick();
        assert!(draw(&mut app, 80, 20).contains("◑ waiting for the model · 0s"));
        while app.is_running() {
            let event = app.next_event().await;
            app.on_event(event).await;
        }
        let idle = draw(&mut app, 80, 20);
        assert!(!idle.contains("waiting for the model"), "{idle}");
        assert!(idle.lines().nth(14).unwrap().trim().is_empty(), "{idle}");
    }

    #[tokio::test]
    async fn inline_activity_follows_what_the_agent_does() {
        use cupel_core::types::AssistantMessageEvent;
        let mut app = test_app();
        app.start_run("build it");
        // Feed one event, then return the drawn screen.
        async fn after(app: &mut App, event: AgentEvent) -> String {
            app.on_agent_event(Some(event)).await;
            draw(app, 100, 20)
        }
        let thinking = |delta: &str| AgentEvent::MessageUpdate {
            event: AssistantMessageEvent::ThinkingDelta {
                content_index: 0,
                delta: delta.to_string(),
            },
        };

        let screen = after(&mut app, thinking("let me look")).await;
        assert!(screen.contains("◓ thinking · 0s"), "{screen}");
        let screen = after(
            &mut app,
            thinking("\n\n**Reading the parser**\n\nIt is long."),
        )
        .await;
        assert!(screen.contains("◓ thinking · 0s"), "{screen}");
        assert_eq!(screen.matches("Reading the parser").count(), 1, "{screen}");
        let text = AgentEvent::MessageUpdate {
            event: AssistantMessageEvent::TextDelta {
                content_index: 1,
                delta: "Found it.".into(),
            },
        };
        assert!(after(&mut app, text).await.contains("◓ writing · 0s"));
        let call = AgentEvent::MessageUpdate {
            event: AssistantMessageEvent::ToolCallStart { content_index: 2 },
        };
        assert!(
            after(&mut app, call)
                .await
                .contains("◓ writing a tool call · 0s")
        );
        let run = AgentEvent::ToolExecutionStart {
            tool_call_id: "call_1".into(),
            tool_name: "bash".into(),
        };
        assert!(after(&mut app, run).await.contains("◓ running bash · 0s"));
        let screen = after(&mut app, AgentEvent::TurnStart).await;
        assert!(screen.contains("◓ waiting for the model · 0s"), "{screen}");
    }

    #[tokio::test]
    async fn a_finished_run_says_how_long_it_worked() {
        let mut app = test_app();
        app.start_run("build it");
        while app.is_running() {
            let event = app.next_event().await;
            app.on_event(event).await;
        }
        assert!(matches!(
            app.transcript.cells().last(),
            Some(Cell::Usage { text }) if text == "worked for 0s"
        ));
        assert!(app.run_started.is_none(), "the clock stops with the run");
    }

    #[test]
    fn elapsed_time_reads_like_a_clock() {
        use std::time::Duration;
        assert_eq!(format_elapsed(Duration::from_secs(42)), "42s");
        assert_eq!(format_elapsed(Duration::from_secs(65)), "1m 05s");
    }

    #[tokio::test]
    async fn a_tool_call_renders_as_its_own_header_line() {
        use cupel_agent::{AgentTool, AgentToolResult};
        // An agent that has the bash tool, the header comes from the tool.
        let model = cupel_core::catalog::builtin_models().remove(0);
        let registry = Arc::new(cupel_core::provider::Registry::new());
        let mut options = AgentOptions::new(model, registry);
        let bash: Arc<dyn AgentTool> =
            Arc::new(cupel_coding_agent::tools::bash::BashTool::new("/tmp"));
        options.tools = vec![Arc::clone(&bash)];
        let recorder = cupel_coding_agent::session::SessionRecorder::new(
            None,
            std::path::Path::new("/tmp"),
            "cupel-test",
            "test-model",
        );
        let mut app = App::new(
            Agent::new(options),
            SessionMeta {
                model_name: "Test Model".into(),
                provider: "test".into(),
                cwd: "/tmp".into(),
                templates: Vec::new(),
                models: cupel_core::catalog::builtin_models(),
                settings: cupel_coding_agent::settings::Settings::default(),
                home: None,
                startup_warning: None,
                warnings: Vec::new(),
                context_files: Vec::new(),
                skills: Vec::new(),
                plugins: cupel_coding_agent::mcp::Plugins::default(),
                base_system_prompt: String::new(),
            },
            recorder,
        );
        let tool_call = |name: &str, arguments: serde_json::Value| AgentEvent::MessageUpdate {
            event: cupel_core::types::AssistantMessageEvent::ToolCallEnd {
                content_index: 0,
                tool_call: cupel_core::types::ToolCall {
                    thought_signature: None,
                    id: format!("call_{name}"),
                    name: name.into(),
                    arguments,
                },
            },
        };
        let args = serde_json::json!({"command": "echo 'exit 9'; exit 101"});
        app.tool_display = ToolDisplay::Collapsed;
        app.on_agent_event(Some(tool_call("bash", args.clone())))
            .await;
        // A tool this agent does not have falls back to the bare name.
        app.on_agent_event(Some(tool_call("magic", serde_json::json!({"x": 1}))))
            .await;

        let error = bash
            .execute(
                "call_bash",
                args,
                tokio_util::sync::CancellationToken::new(),
                None,
            )
            .await
            .unwrap_err();
        app.on_agent_event(Some(AgentEvent::ToolExecutionEnd {
            tool_call_id: "call_bash".into(),
            tool_name: "bash".into(),
            result: AgentToolResult::from_tool_error(error),
            is_error: true,
        }))
        .await;
        let screen = draw(&mut app, 80, 24);
        assert!(
            screen.contains("× $ echo 'exit 9'; exit 101 · exit 101"),
            "{screen}"
        );
        assert!(!screen.contains("│ exit 9"), "{screen}");
        assert!(!screen.contains("[bash]"), "no raw JSON header:\n{screen}");
        assert!(!screen.contains("\"command\""), "{screen}");
        assert!(screen.contains("magic"), "{screen}");
        assert!(!screen.contains("{\"x\":1}"), "{screen}");
        app.transcript.toggle_tool(0);
        let expanded = draw(&mut app, 80, 24);
        assert!(
            expanded.contains("│ exit 9") && expanded.contains("│ Command exited with code 101"),
            "{expanded}"
        );
    }

    #[tokio::test]
    async fn a_patch_result_renders_as_a_colored_diff() {
        let mut app = test_app();
        app.transcript.push(Cell::Tool {
            id: "call_1".into(),
            name: "apply_patch".into(),
            call: "apply_patch M a.rs".into(),
            display: ToolDisplay::Preview,
            started_at: None,
            live: None,
            result: None,
        });
        app.on_agent_event(Some(AgentEvent::ToolExecutionEnd {
            tool_call_id: "call_1".into(),
            tool_name: "apply_patch".into(),
            result: cupel_agent::types::AgentToolResult {
                content: vec![cupel_core::types::ToolResultContent::Text(
                    cupel_core::types::TextContent::plain(
                        "Success. Updated the following files:\nM a.rs",
                    ),
                )],
                details: Some(
                    serde_json::json!({"diff": " 1 fn a() {\n-2     old();\n+2     new();\n 3 }"}),
                ),
                terminate: false,
            },
            is_error: false,
        }))
        .await;

        let screen = draw(&mut app, 80, 24);
        assert!(screen.contains("-2     old();"), "{screen}");
        assert!(screen.contains("+2     new();"), "{screen}");
        assert!(!screen.contains("Updated the following"), "{screen}");
        assert_eq!(style_of(&mut app, "+2     new();").fg, Some(Color::Green));
        assert_eq!(style_of(&mut app, "-2     old();").fg, Some(Color::Red));
        assert_eq!(style_of(&mut app, "1 fn a() {").fg, Some(Color::DarkGray));
    }

    #[test]
    fn ctrl_y_toggles_selection_mode_and_updates_the_footer() {
        let mut app = test_app();
        assert!(app.mouse_captured);
        let screen = draw(&mut app, 200, 20);
        assert!(screen.contains("Ctrl+O copy"), "hint missing:\n{screen}");
        assert!(screen.contains("Ctrl+Y select"), "hint missing:\n{screen}");

        // Ctrl+Y only requests the toggle (the event loop owns the
        // terminal), applying flips state and posts a notice.
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::CONTROL,
        )));
        assert!(app.mouse_toggle_requested);
        assert!(!app.apply_mouse_toggle(), "capture now off");
        assert!(!app.mouse_toggle_requested);

        let screen = draw(&mut app, 200, 20);
        assert!(screen.contains("SELECTION MODE"), "hint:\n{screen}");
        assert!(
            screen.contains("selection mode - select and copy"),
            "notice cell missing:\n{screen}"
        );
        // And back on.
        assert!(app.apply_mouse_toggle(), "capture on again");
    }

    #[test]
    fn multi_line_paste_inserts_without_submitting() {
        let mut app = test_app();
        // Bracketed paste delivers the whole clipboard as one event, the
        // embedded newline must become buffer content, not an Enter press.
        app.on_terminal_event(Event::Paste("line one\nline two".to_string()));
        assert_eq!(app.input.text(), "line one\nline two");
        assert!(app.pending_prompt.is_none(), "paste must not submit");
        assert!(app.transcript.cells().is_empty());
    }

    #[test]
    fn mouse_wheel_scrolls_the_transcript() {
        use ratatui::crossterm::event::{MouseEvent, MouseEventKind};

        let mut app = test_app();
        for i in 0..50 {
            app.transcript.push(Cell::Assistant {
                text: format!("line {i}"),
            });
        }
        // Render once so the app learns the viewport geometry.
        let _ = draw(&mut app, 40, 10);

        let wheel = |kind| {
            Event::Mouse(MouseEvent {
                kind,
                column: 5,
                row: 5,
                modifiers: KeyModifiers::NONE,
            })
        };
        app.on_terminal_event(wheel(MouseEventKind::ScrollUp));
        assert_eq!(app.scroll_from_bottom, 3, "one notch = three lines");
        assert!(
            draw(&mut app, 40, 10)
                .lines()
                .last()
                .unwrap()
                .contains("Ctrl+End latest")
        );
        app.on_terminal_event(wheel(MouseEventKind::ScrollDown));
        app.on_terminal_event(wheel(MouseEventKind::ScrollDown)); // clamps at 0
        assert_eq!(app.scroll_from_bottom, 0);
        assert!(
            !draw(&mut app, 40, 10)
                .lines()
                .last()
                .unwrap()
                .contains("Ctrl+End latest")
        );

        for click in [false, true] {
            press(&mut app, KeyCode::PageUp);
            let screen = draw(&mut app, 40, 10);
            let (row, column) = screen
                .lines()
                .enumerate()
                .find_map(|(y, line)| line.find('↓').map(|x| (y, x)))
                .unwrap();
            let jump = if click {
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: column as u16,
                    row: row as u16,
                    modifiers: KeyModifiers::NONE,
                })
            } else {
                Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL))
            };
            app.on_terminal_event(jump);
            app.transcript.push(Cell::Notice {
                text: format!("new after jump {click}"),
            });
            let screen = draw(&mut app, 40, 10);
            assert!(
                screen.contains(&format!("new after jump {click}")),
                "{screen}"
            );
            assert!(!screen.contains('↓'), "{screen}");
        }
    }

    #[test]
    fn transcript_search_borrows_the_viewport_without_touching_the_draft() {
        for following in [false, true] {
            let mut app = test_app();
            app.transcript.append_assistant("first needle");
            for i in 0..50 {
                app.transcript.push(Cell::Notice {
                    text: format!("line {i}"),
                });
            }
            type_text(&mut app, "unfinished");
            press(&mut app, KeyCode::Left);
            let cursor = app.input.cursor();
            draw(&mut app, 80, 24);
            if !following {
                press(&mut app, KeyCode::PageUp);
                draw(&mut app, 80, 24);
            }
            let original_top = app.last_top_line;
            app.on_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::Char('f'),
                KeyModifiers::CONTROL,
            )));
            app.on_terminal_event(Event::Paste("needle".into()));
            let hit = style_of(&mut app, "needle");
            assert_eq!(hit.fg, CUPEL.scroll_marker.fg);
            assert!(hit.add_modifier.contains(Modifier::UNDERLINED));
            assert_eq!(hit.bg, Some(Color::Reset));
            type_text(&mut app, "x");
            assert!(draw(&mut app, 80, 24).contains("No matches"));
            press(&mut app, KeyCode::Backspace);
            app.transcript.push(Cell::Notice {
                text: "second needle".into(),
            });
            assert!(draw(&mut app, 80, 24).contains("1/2 · Find: needle"));
            press(&mut app, KeyCode::Enter);
            let screen = draw(&mut app, 80, 24);
            assert!(
                screen.contains("2/2 · Find: needle") && screen.contains("second needle"),
                "{screen}"
            );
            press(&mut app, KeyCode::Up);
            assert!(draw(&mut app, 80, 24).contains("first needle"));
            press(&mut app, KeyCode::Esc);
            let screen = draw(&mut app, 80, 24);
            assert!(!screen.contains("Find:"));
            if following {
                assert!(screen.contains("second needle"));
                assert_eq!(app.scroll_from_bottom, 0);
            } else {
                assert_eq!(app.last_top_line, original_top);
            }
            assert_eq!(app.input.text(), "unfinished");
            assert_eq!(app.input.cursor(), cursor);
        }
    }

    #[test]
    fn model_and_thinking_arguments_autocomplete_end_to_end() {
        let mut app = test_app();
        // Accepting `/model ` from the command popup rolls straight into
        // the model list no extra keystroke needed.
        type_text(&mut app, "/mod");
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
        assert_eq!(app.input.text(), "/model ");
        assert!(app.autocomplete.is_open(), "model list should open");
        let screen = draw(&mut app, 100, 24);
        assert!(
            screen.contains("claude-sonnet-5  (anthropic)"),
            "catalog rows missing:\n{screen}"
        );

        // Narrow to one model, accept, and the command is ready to submit.
        type_text(&mut app, "haiku");
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(app.input.text(), "/model claude-haiku-5-5 ");
        assert!(app.pending_prompt.is_none(), "accept must not submit");

        // Same flow for /thinking.
        let mut app = test_app();
        type_text(&mut app, "/thinking of");
        let (rows, selected) = app.autocomplete.visible().expect("levels");
        assert_eq!(rows[selected].value, "off");
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(app.input.text(), "/thinking off ");
        // The settled argument closed the popup, Enter now submits.
        assert!(!app.autocomplete.is_open());
    }

    #[test]
    fn model_popup_can_select_openrouter_gemini_beyond_the_first_page() {
        let mut app = test_app();
        type_text(&mut app, "/model gemini");
        let id = "google/gemini-4-carbon";
        let press = |app: &mut App, key| {
            app.on_terminal_event(Event::Key(KeyEvent::new(key, KeyModifiers::NONE)));
        };
        for _ in 0..app.meta.models.len() {
            let (rows, selected) = app.autocomplete.visible().expect("Gemini matches");
            if rows[selected].value == id {
                break;
            }
            press(&mut app, KeyCode::Down);
        }
        assert!(draw(&mut app, 100, 24).contains(&format!("{id}  (openrouter)")));
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.input.text(), format!("/model {id} "));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.agent.state().model.id, id);
    }

    #[test]
    fn provider_command_lists_switches_and_takes_a_session_key() {
        let mut app = test_app();

        // `/provider ` opens the provider list via argument autocomplete.
        type_text(&mut app, "/provider ");
        let (rows, _) = app.autocomplete.visible().expect("provider rows");
        let values: Vec<&str> = rows.iter().map(|r| r.value.as_str()).collect();
        assert!(values.contains(&"anthropic"), "{values:?}");
        assert!(values.contains(&"fireworks"), "{values:?}");

        // Bare /provider prints the list with credential status.
        let mut app = test_app();
        type_text(&mut app, "/provider");
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        let listing = app.transcript.cells().iter().any(|c| {
            matches!(c, Cell::Notice { text }
                if text.contains("anthropic") && text.contains("amazon-bedrock"))
        });
        assert!(listing, "expected provider listing notice");

        // Switching with an explicit key, session key wins, no echo of the
        // secret, meta + footer follow the new provider's default model.
        let mut app = test_app();
        type_text(&mut app, "/provider fireworks fw-secret-123");
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(app.meta.provider, "fireworks");
        let switched = app.transcript.cells().iter().any(|c| {
            matches!(c, Cell::Notice { text }
                if text.contains("provider switched to fireworks")
                    && text.contains("key entered this session")
                    && !text.contains("fw-secret-123"))
        });
        assert!(switched, "expected switch notice without the secret");

        // Unknown provider, a helpful error, no state change.
        type_text(&mut app, "/provider nope");
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(app.meta.provider, "fireworks", "unchanged");
        let unknown =
            app.transcript.cells().iter().any(
                |c| matches!(c, Cell::Notice { text } if text.contains("unknown provider: nope")),
            );
        assert!(unknown);
    }

    /// Type a command, close the popup typing opened, and submit it.
    pub(crate) fn run_command(app: &mut App, command: &str) {
        type_text(app, command);
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
    }

    pub(crate) fn has_notice(app: &App, needle: &str) -> bool {
        app.transcript
            .cells()
            .iter()
            .any(|c| matches!(c, Cell::Notice { text } if text.contains(needle)))
    }

    /// test_app with two presets and a known base prompt. Rebuilt through
    /// new, because new turns the presets into completions.
    fn test_app_with_presets() -> App {
        let mut app = test_app();
        app.meta.settings = serde_json::from_str(
            r#"{"model": {
                "fast": {"provider": "anthropic", "model": "claude-haiku-5-5",
                         "thinkingLevel": "low", "prompt": "Answer in one sentence."},
                "deep": {"provider": "anthropic", "model": "claude-sonnet-5",
                         "thinkingLevel": "xhigh"}
            }}"#,
        )
        .unwrap();
        app.agent.set_system_prompt("BASE".into());
        App::new(app.agent, app.meta, app.recorder)
    }

    #[test]
    fn preset_command_completes_lists_and_switches_models_without_changing_the_prompt() {
        use cupel_core::types::ThinkingLevel;

        // `/preset ` offers the preset names from settings.json.
        let mut app = test_app_with_presets();
        type_text(&mut app, "/preset ");
        let (rows, _) = app.autocomplete.visible().expect("preset rows");
        let values: Vec<&str> = rows.iter().map(|r| r.value.as_str()).collect();
        assert_eq!(values, ["deep", "fast"]);

        // Bare /preset lists what each preset switches to.
        let mut app = test_app_with_presets();
        run_command(&mut app, "/preset");
        assert!(has_notice(
            &app,
            "fast  - anthropic/claude-haiku-5-5, thinking low"
        ));
        assert!(has_notice(
            &app,
            "deep  - anthropic/claude-sonnet-5, thinking xhigh"
        ));
        assert!(!has_notice(&app, "+ prompt"));

        run_command(&mut app, "/preset fast");
        let state = app.agent.state();
        assert_eq!(state.model.id, "claude-haiku-5-5");
        assert_eq!(state.thinking_level, Some(ThinkingLevel::Low));
        assert_eq!(state.system_prompt, "BASE");
        assert_eq!(app.meta.provider, "anthropic");
        assert!(has_notice(&app, "preset fast activated"));
        assert!(!has_notice(&app, "+ prompt"));

        run_command(&mut app, "/preset deep");
        let state = app.agent.state();
        assert_eq!(state.model.id, "claude-sonnet-5");
        assert_eq!(state.thinking_level, Some(ThinkingLevel::XHigh));
        assert_eq!(state.system_prompt, "BASE");

        // Unknown names and unknown models change nothing.
        run_command(&mut app, "/preset nope");
        assert!(has_notice(&app, "unknown preset: nope"));
        app.meta.settings.presets.insert(
            "broken".into(),
            serde_json::from_str(
                r#"{"provider": "anthropic", "model": "claude-nope", "thinkingLevel": "max"}"#,
            )
            .unwrap(),
        );
        run_command(&mut app, "/preset broken");
        let state = app.agent.state();
        assert_eq!(state.model.id, "claude-sonnet-5", "model unchanged");
        assert_eq!(state.thinking_level, Some(ThinkingLevel::XHigh));

        // Without presets, /preset says where they belong.
        let mut app = test_app();
        run_command(&mut app, "/preset");
        assert!(has_notice(&app, "no presets defined"));
    }

    #[test]
    fn up_down_with_popup_open_move_selection_not_history() {
        let mut app = test_app_in(&autocomplete_cwd("nav"));
        // Prime history directly on the input (submit would spawn agent
        // tasks, which needs a tokio runtime this sync test doesn't have).
        app.input.insert_str("old prompt");
        let _ = app.input.submit();
        let _answer = open_question(&mut app);
        let question_selection = app.question.as_ref().unwrap().selected;
        type_text(&mut app, "@");
        assert!(app.autocomplete.visible().unwrap().0.len() > 1);
        let buffer_before = app.input.text().to_string();
        for (key, selected) in [(KeyCode::Down, 1), (KeyCode::Up, 0)] {
            press(&mut app, key);
            assert_eq!(app.autocomplete.visible().unwrap().1, selected);
            assert_eq!(app.input.text(), buffer_before, "history must not fire");
            assert_eq!(app.question.as_ref().unwrap().selected, question_selection);
        }
    }

    #[test]
    fn invisible_completion_does_not_intercept_draft_navigation() {
        let mut app = test_app_in(&autocomplete_cwd("shift-nav"));
        app.input.insert_str("old prompt");
        let _ = app.input.submit();
        app.input.insert_str("first line\n");
        type_text(&mut app, "@no-such-match-xyz");
        let _ = draw(&mut app, 80, 20);
        assert!(app.autocomplete.visible().is_none());
        press(&mut app, KeyCode::Up);
        assert_eq!(app.input.cursor(), "first line".len());
        assert!(!app.autocomplete.is_open());
        press(&mut app, KeyCode::Down);
        assert_eq!(app.input.text(), "first line\n@no-such-match-xyz");
        assert_eq!(app.input.cursor(), app.input.text().len());
        assert!(!app.autocomplete.is_open());
    }

    #[test]
    fn provider_key_is_auto_saved_to_settings() {
        let root = std::env::temp_dir().join("cupel-ui-provider-save");
        let _ = std::fs::remove_dir_all(&root);
        let mut app = test_app_with_home(&root, "cupel-save");

        type_text(&mut app, "/provider fireworks fw-secret-123");
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));

        // On disk, parsed, and holding the key.
        let path = root.join("home/settings.json");
        let saved = cupel_coding_agent::settings::load_settings(&path).unwrap();
        assert_eq!(saved.api_key("fireworks"), Some("fw-secret-123"));
        // The in memory mirror agrees (the listing reads this, not disk).
        assert_eq!(
            app.meta.settings.api_key("fireworks"),
            Some("fw-secret-123")
        );
        // The notice names the file but never the secret.
        let noticed = app.transcript.cells().iter().any(|c| {
            matches!(c, Cell::Notice { text }
                if text.contains("key saved to") && !text.contains("fw-secret-123"))
        });
        assert!(noticed, "expected a save notice without the secret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn provider_save_failure_keeps_the_session_key() {
        let root = std::env::temp_dir().join("cupel-ui-provider-save-broken");
        let _ = std::fs::remove_dir_all(&root);
        let mut app = test_app_with_home(&root, "cupel-save-broken");
        let path = root.join("home/settings.json");
        std::fs::write(&path, "{broken").unwrap();

        type_text(&mut app, "/provider fireworks fw-secret-123");
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));

        // The malformed file was refused, not clobbered...
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{broken");
        // ...the key still works for this session, and the switch happened.
        assert_eq!(
            app.session_keys.get("fireworks").map(String::as_str),
            Some("fw-secret-123")
        );
        assert_eq!(app.meta.provider, "fireworks");
        let warned = app.transcript.cells().iter().any(|c| {
            matches!(c, Cell::Notice { text }
                if text.contains("key not saved") && !text.contains("fw-secret-123"))
        });
        assert!(warned, "expected the not-saved warning");
    }

    /// A key requiring model on a provider id with no env var mapping
    /// the same env independence trick as main.rs's select_model tests.
    fn acme_model() -> cupel_core::types::Model {
        let mut model = cupel_core::catalog::builtin_models().remove(0);
        model.id = "acme-1".into();
        model.provider = cupel_core::types::Provider::from("acme");
        model.compat = None;
        model
    }

    #[test]
    fn provider_listing_shows_settings_state() {
        let mut app = test_app();
        app.meta.models.push(acme_model());
        app.meta
            .settings
            .providers
            .insert("acme".into(), "k-1".into());

        type_text(&mut app, "/provider");
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        let listed = app.transcript.cells().iter().any(|c| {
            matches!(c, Cell::Notice { text }
                if text.contains("acme") && text.contains("key in settings.json"))
        });
        assert!(listed, "expected the settings-backed status line");
    }

    #[test]
    fn custom_provider_now_accepts_a_key() {
        let mut app = test_app();
        app.meta.models.push(acme_model());

        type_text(&mut app, "/provider acme secret-1");
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        // Accepted into session memory (the old env_var_name gate is gone),
        // with home, None the save fails soft (NoHome warning), which this
        // test does not mind the acceptance is the point.
        assert_eq!(
            app.session_keys.get("acme").map(String::as_str),
            Some("secret-1")
        );
        let rejected = app.transcript.cells().iter().any(
            |c| matches!(c, Cell::Notice { text } if text.contains("does not take an API key")),
        );
        assert!(!rejected, "custom providers must accept keys now");

        // Bedrock still refuses one.
        type_text(&mut app, "/provider amazon-bedrock some-key");
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        let rejected = app.transcript.cells().iter().any(
            |c| matches!(c, Cell::Notice { text } if text.contains("does not take an API key")),
        );
        assert!(rejected, "bedrock has no key slot");
    }

    #[test]
    fn provider_switch_without_key_never_writes_settings() {
        let root = std::env::temp_dir().join("cupel-ui-provider-nokey");
        let _ = std::fs::remove_dir_all(&root);
        let mut app = test_app_with_home(&root, "cupel-nokey");

        type_text(&mut app, "/provider fireworks");
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(app.meta.provider, "fireworks");
        // Proof that env/no key paths can never persist anything.
        assert!(!root.join("home/settings.json").exists());
    }

    #[tokio::test]
    async fn hot_reload_picks_up_hand_edited_settings() {
        use crate::app::ReloadTarget;
        let root = std::env::temp_dir().join("cupel-ui-reload-settings");
        let _ = std::fs::remove_dir_all(&root);
        let mut app = test_app_with_home(&root, "cupel-reload-settings");
        // Point the agent at a custom provider so no exported env var can
        // interfere with the assertion.
        let model = acme_model();
        app.agent.set_model(model.clone());
        app.meta.models.push(model);

        // Simulate the user hand editing the file while cupel runs.
        std::fs::write(
            root.join("home/settings.json"),
            r#"{"providers": {"acme": "from-disk"}}"#,
        )
        .unwrap();

        // With no saved session, bare hot reload still reloads settings in place.
        let app = app.hot_reload(ReloadTarget::Latest).await;
        assert_eq!(app.recorder.session_id(), "cupel-reload-settings");
        assert_eq!(app.agent.api_key(), Some("from-disk"));
        assert_eq!(app.meta.settings.api_key("acme"), Some("from-disk"));
    }

    #[tokio::test]
    async fn every_reload_target_shows_configuration_warnings() {
        use crate::app::ReloadTarget;

        for (name, target) in [
            ("current", ReloadTarget::Current),
            ("new", ReloadTarget::New),
            ("resume", ReloadTarget::Resume("cupel-old".into())),
        ] {
            let root = std::env::temp_dir().join(format!("cupel-ui-reload-warnings-{name}"));
            let _ = std::fs::remove_dir_all(&root);
            let mut app = test_app_with_home(&root, "cupel-current");
            // A real registry avoids unrelated warnings for built in models.
            app.agent = Agent::new(AgentOptions::new(
                acme_model(),
                Arc::new(cupel_core::default_registry()),
            ));
            std::fs::create_dir_all(root.join("proj/.cupel")).unwrap();
            std::fs::write(root.join("home/settings.json"), "{broken").unwrap();
            std::fs::write(root.join("home/models.json"), "{broken").unwrap();
            std::fs::write(root.join("proj/.cupel/bash-deny"), "[unclosed").unwrap();
            std::fs::write(
                root.join("proj/.cupel/settings.json"),
                r#"{"providers":{"acme":"project-secret"}}"#,
            )
            .unwrap();
            let dir = app.recorder.sessions_dir().unwrap();
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(
                dir.join("cupel-old.jsonl"),
                format!(
                    "{}\n",
                    serde_json::json!({
                        "version": 1, "sessionId": "cupel-old", "cwd": "x",
                        "model": "acme-1", "startedAt": 1000
                    })
                ),
            )
            .unwrap();

            let mut app = app.hot_reload(target).await;
            assert_eq!(app.agent.api_key(), None, "project keys are never honored");
            for needle in [
                "ignoring settings file",
                "ignoring models file",
                "invalid bash-deny pattern",
                "API keys belong",
            ] {
                assert_eq!(
                    app.transcript
                        .cells()
                        .iter()
                        .filter(|cell| matches!(
                            cell, Cell::Notice { text } if text.contains(needle)
                        ))
                        .count(),
                    1,
                    "{name}: {needle}"
                );
            }
            if name == "current" {
                assert!(has_notice(&app, "reloaded in place with warnings"));
            }
            let screen = draw(&mut app, 160, 40);
            assert!(
                screen.contains("ignoring settings file"),
                "{name}: {screen}"
            );
            assert!(
                screen.contains("invalid bash-deny pattern"),
                "{name}: {screen}"
            );
            assert!(!screen.contains("project-secret"));
            assert!(
                app.agent.state().messages.is_empty(),
                "not sent to the model"
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn hot_reload_keeps_preset_model_and_thinking_but_ignores_legacy_prompt_text() {
        use crate::app::ReloadTarget;
        use cupel_core::types::ThinkingLevel;

        let root = std::env::temp_dir().join("cupel-ui-preset-reload");
        let _ = std::fs::remove_dir_all(&root);
        let mut app = test_app_with_home(&root, "cupel-current");
        app.meta.base_system_prompt = "Session's original system prompt".into();
        app.agent.set_system_prompt(app.meta.system_prompt());
        std::fs::write(
            root.join("home/settings.json"),
            r#"{"model": {"fast": {"provider": "anthropic", "model": "claude-haiku-5-5",
                                   "thinkingLevel": "low", "prompt": "PRESET RULES"}}}"#,
        )
        .unwrap();
        app.meta.settings =
            cupel_coding_agent::settings::load_settings(&root.join("home/settings.json")).unwrap();
        run_command(&mut app, "/preset fast");
        let app = app.hot_reload(ReloadTarget::Current).await;
        let state = app.agent.state();
        assert_eq!(state.system_prompt, "Session's original system prompt");
        assert_eq!(state.model.id, "claude-haiku-5-5");
        assert_eq!(state.thinking_level, Some(ThinkingLevel::Low));

        let dir = app.recorder.sessions_dir().unwrap().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(root.join("proj/AGENTS.md"), "CURRENT PROJECT INSTRUCTIONS").unwrap();
        let old_message = cupel_agent::AgentMessage::user_text("old prompt");
        std::fs::write(
            dir.join("cupel-old.jsonl"),
            format!(
                "{}\n{}\n",
                serde_json::json!({"version": 1, "sessionId": "cupel-old", "cwd": "x", "model": "test-model", "startedAt": 1_000}),
                serde_json::to_string(&old_message).unwrap(),
            ),
        )
        .unwrap();
        let app = app
            .hot_reload(ReloadTarget::Resume("cupel-old".into()))
            .await;
        let state = app.agent.state();
        assert_eq!(state.model.id, "claude-haiku-5-5");
        assert_eq!(state.thinking_level, Some(ThinkingLevel::Low));
        assert_eq!(state.messages, vec![old_message]);
        assert_eq!(state.system_prompt, app.meta.system_prompt());
        assert!(state.system_prompt.contains("CURRENT PROJECT INSTRUCTIONS"));
        assert!(!state.system_prompt.contains("PRESET RULES"));
    }

    #[tokio::test]
    async fn start_run_leads_with_the_task_and_records_it() {
        let root = std::env::temp_dir().join("cupel-ui-task-cell");
        let _ = std::fs::remove_dir_all(&root);
        let mut app = test_app_with_home(&root, "cupel-task");

        app.start_run("find the bug");
        assert!(
            matches!(app.transcript.cells().first(), Some(Cell::User { text }) if text == "find the bug"),
            "the task must lead the turn"
        );
        let screen = draw(&mut app, 80, 20);
        assert!(screen.contains("find the bug"), "{screen}");
        let editor_row = usize::from(app.last_input_inner.y);
        let empty_editor = format!("│ ❯{}│", " ".repeat(76));
        assert_eq!(
            screen.lines().nth(editor_row).unwrap(),
            empty_editor,
            "{screen}"
        );

        while app.is_running() {
            let event = app.next_event().await;
            app.on_event(event).await;
        }
        let screen = draw(&mut app, 80, 20);
        assert_eq!(
            screen.lines().nth(editor_row).unwrap(),
            empty_editor,
            "{screen}"
        );
        let path = app
            .recorder
            .sessions_dir()
            .expect("home is set")
            .join("cupel-task.jsonl");
        let (_, messages) = cupel_coding_agent::session::load_transcript(&path).unwrap();
        let recorded = matches!(
            messages.first(),
            Some(cupel_agent::AgentMessage::Llm(cupel_core::types::Message::User(user)))
                if matches!(&user.content,
                    cupel_core::types::UserContentBody::Text(t) if t == "find the bug")
        );
        assert!(recorded, "prompt missing from the transcript file");
        assert!(matches!(
            messages.get(1),
            Some(cupel_agent::AgentMessage::Llm(cupel_core::types::Message::Assistant(a)))
                if a.stop_reason == cupel_core::types::StopReason::Error
        ));
    }

    #[tokio::test]
    async fn run_end_promotes_the_final_answer() {
        let mut app = test_app();
        app.on_agent_event(Some(AgentEvent::MessageUpdate {
            event: cupel_core::types::AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "final words".into(),
            },
        }))
        .await;
        app.on_agent_event(Some(AgentEvent::AgentEnd {
            messages: Vec::new(),
        }))
        .await;
        assert!(
            matches!(app.transcript.cells().last(), Some(Cell::Answer { text }) if text == "final words")
        );
    }

    #[test]
    fn model_status_shows_the_thinking_level_for_reasoning_models() {
        let mut app = test_app();
        // new leaves thinking at None → "thinking off".
        let screen = draw(&mut app, 120, 20);
        assert!(
            screen.lines().nth(15).unwrap().contains("thinking off"),
            "{screen}"
        );

        app.agent
            .set_thinking_level(Some(cupel_core::types::ThinkingLevel::Medium));
        let screen = draw(&mut app, 120, 20);
        assert!(
            screen.lines().nth(15).unwrap().contains("thinking medium"),
            "{screen}"
        );
        assert!(!screen.contains("thinking off"), "{screen}");
    }

    #[test]
    fn model_and_effort_are_right_aligned_above_the_prompt_not_in_the_footer() {
        let mut app = test_app();
        app.agent
            .set_thinking_level(Some(cupel_core::types::ThinkingLevel::High));
        for width in [32, 40, 80, 120, 200] {
            let screen = draw(&mut app, width, 20);
            let rows = screen.lines().collect::<Vec<_>>();
            let label = if width == 32 {
                " Test Model · thinking high ─╮"
            } else {
                " Test Model (test) · thinking high ─╮"
            };
            let project = if width <= 40 {
                "╭─"
            } else {
                "╭─ cupel@tmp "
            };
            let gap = "─".repeat(usize::from(width) - label.width() - project.width());
            assert_eq!(rows[15], format!("{project}{gap}{label}"), "{screen}");
            assert!(rows[16].starts_with("│ ❯ "), "{screen}");
            assert!(rows[18].contains("ctx 0/"), "{screen}");
            assert!(
                !rows[18].contains("Test Model") && !rows[18].contains("thinking"),
                "{screen}"
            );
        }
    }

    #[test]
    fn model_status_omits_effort_for_non_reasoning_models() {
        let mut app = test_app();
        let mut model = app.agent.state().model;
        model.reasoning = false;
        app.agent.set_model(model);
        let screen = draw(&mut app, 120, 20);
        let row = screen.lines().nth(15).unwrap();
        assert!(row.ends_with("Test Model (test) ─╮"), "{screen}");
        assert!(!row.contains("thinking"), "{screen}");
    }

    #[test]
    fn the_transcript_shows_borderless_messages_in_turn_order() {
        let mut app = test_app();
        app.transcript.push(Cell::User {
            text: "task".into(),
        });
        app.transcript.append_thinking("let me look");
        app.transcript.push(Cell::Tool {
            id: "1".into(),
            name: "read".into(),
            call: "read src/main.rs".into(),
            display: ToolDisplay::Preview,
            started_at: None,
            live: None,
            result: None,
        });
        app.transcript.append_assistant("found it");
        app.transcript.push(Cell::Answer {
            text: "the fix".into(),
        });
        let screen = draw(&mut app, 80, 24);
        assert!(!screen.contains(" conversation "), "{screen}");
        assert!(!screen.contains(" tools "), "{screen}");
        assert!(!screen.contains("─ 1 "), "{screen}");
        let rows: Vec<_> = screen.lines().collect();
        let row_of = |needle: &str| {
            rows.iter()
                .position(|row| row.contains(needle))
                .unwrap_or_else(|| panic!("{needle:?} missing:\n{screen}"))
        };
        assert!(row_of("task") < row_of("let me look"));
        assert!(row_of("let me look") < row_of("read src/main.rs"));
        assert!(row_of("read src/main.rs") < row_of("found it"));
        assert!(row_of("found it") < row_of("cupel:"));
        let inner = app.last_transcript_inner;
        assert!(
            rows[usize::from(inner.y)..usize::from(inner.bottom())]
                .iter()
                .all(|row| !row.contains(['╭', '╮', '╰', '╯', '─'])),
            "{screen}"
        );
        assert_eq!(rows[row_of("task")].trim_end(), "  ❯ task", "{screen}");
        assert_eq!(rows[row_of("the fix")].trim_end(), " the fix", "{screen}");

        let answer_row = row_of("the fix") as u16;
        for (kind, column) in [
            (MouseEventKind::Down(MouseButton::Left), inner.x),
            (MouseEventKind::Drag(MouseButton::Left), inner.right() - 1),
            (MouseEventKind::Up(MouseButton::Left), inner.right() - 1),
        ] {
            app.on_terminal_event(scrollbar_mouse(kind, column, answer_row));
        }
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        )));
        assert_eq!(app.pending_copy.as_deref().map(str::trim), Some("the fix"));

        let narrow = draw(&mut app, 25, 24);
        assert!(
            narrow.contains("the fix") && narrow.contains("❯ task"),
            "{narrow}"
        );
        assert!(!narrow.contains(['╭', '╰']), "{narrow}");
    }

    #[test]
    fn scrollbar_appears_once_content_overflows() {
        let mut app = test_app();
        let screen = draw(&mut app, 40, 12);
        assert!(
            !screen.contains('█'),
            "an empty transcript needs no scrollbar:\n{screen}"
        );
        for i in 0..40 {
            app.transcript.push(Cell::Assistant {
                text: format!("line {i}"),
            });
        }
        let screen = draw(&mut app, 40, 12);
        assert!(
            screen.contains('█'),
            "overflowing content must show the thumb:\n{screen}"
        );
    }

    #[test]
    fn scrollbar_reaches_both_ends_after_scrolling_and_resizing() {
        let mut app = test_app();
        for i in 0..20 {
            app.transcript.push(Cell::Assistant {
                text: format!("line {i}"),
            });
        }

        for (width, height) in [(40, 24), (60, 30), (30, 16)] {
            let _ = draw(&mut app, width, height);
            for _ in 0..100 {
                app.on_terminal_event(Event::Key(KeyEvent::new(
                    KeyCode::PageUp,
                    KeyModifiers::NONE,
                )));
            }
            let screen = draw(&mut app, width, height);
            assert_eq!(app.last_top_line, 0);
            let top = usize::from(app.last_transcript_inner.y - 1);
            assert!(
                screen.lines().nth(top).unwrap().ends_with('█'),
                "thumb must reach the top at {width}x{height}:\n{screen}"
            );

            for _ in 0..100 {
                app.on_terminal_event(Event::Key(KeyEvent::new(
                    KeyCode::PageDown,
                    KeyModifiers::NONE,
                )));
            }
            let screen = draw(&mut app, width, height);
            assert_eq!(app.scroll_from_bottom, 0);
            assert!(
                screen.contains("line 19"),
                "tail must be visible:\n{screen}"
            );
            let bottom = usize::from(app.last_transcript_inner.bottom());
            assert!(
                screen.lines().nth(bottom).unwrap().ends_with('█'),
                "thumb must reach the bottom at {width}x{height}:\n{screen}"
            );
        }
    }

    fn scrollbar_test_app() -> App {
        let mut app = test_app();
        for i in 0..30 {
            app.transcript.push(Cell::Assistant {
                text: format!("line {i}"),
            });
        }
        let _ = draw(&mut app, 80, 24);
        app
    }

    fn scrollbar_mouse(kind: MouseEventKind, column: u16, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn scrollbar_mouse_clicks_jump_and_drags_reach_both_ends() {
        let mut app = scrollbar_test_app();
        let area = app.last_scrollbar_area;
        let max = app.last_total_lines - usize::from(app.last_transcript_height);
        app.selected_cell = Some(0);
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            area.x,
            area.y,
        ));
        let _ = draw(&mut app, 80, 24);
        assert_eq!(app.last_top_line, 0);
        assert_eq!(app.scroll_from_bottom, max);
        assert_eq!(
            app.selected_cell,
            Some(0),
            "scrolling must not select a cell"
        );

        let middle = area.y + area.height / 2;
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            area.x,
            middle,
        ));
        let expected = max - max * usize::from(middle - area.y) / usize::from(area.height - 1);
        assert_eq!(
            app.scroll_from_bottom, expected,
            "track click must jump proportionally"
        );

        // Keep dragging even when the pointer leaves the scrollbar's column.
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Drag(MouseButton::Left),
            0,
            u16::MAX,
        ));
        assert_eq!(app.scroll_from_bottom, 0, "drag must clamp at the bottom");
        let screen = draw(&mut app, 80, 24);
        assert!(
            screen.contains("line 29"),
            "dragging to the bottom resumes follow mode"
        );
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Up(MouseButton::Left),
            0,
            u16::MAX,
        ));
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Drag(MouseButton::Left),
            area.x,
            area.y,
        ));
        assert_eq!(app.scroll_from_bottom, 0, "release must end the drag");

        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            area.x,
            area.bottom() - 1,
        ));
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Drag(MouseButton::Left),
            area.x,
            0,
        ));
        assert_eq!(app.scroll_from_bottom, max, "drag must clamp at the top");
    }

    #[test]
    fn scrollbar_mouse_ignores_content_drags_and_selection_mode() {
        let mut app = scrollbar_test_app();
        let area = app.last_scrollbar_area;
        let inner = app.last_transcript_inner;
        let row = app.last_line_cells[app.last_top_line..]
            .iter()
            .position(Option::is_some)
            .unwrap() as u16;
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            inner.x,
            inner.y + row,
        ));
        assert!(
            app.selected_cell.is_some(),
            "content clicks must still select cells"
        );
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Drag(MouseButton::Left),
            area.x,
            area.y,
        ));
        assert_eq!(
            app.scroll_from_bottom, 0,
            "content drag must not move the scrollbar"
        );

        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            area.x,
            area.bottom() - 1,
        ));
        assert!(!app.apply_mouse_toggle());
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            area.x,
            area.y,
        ));
        assert_eq!(
            app.scroll_from_bottom, 0,
            "selection mode must ignore scrollbar clicks"
        );
        assert!(app.apply_mouse_toggle());
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Drag(MouseButton::Left),
            area.x,
            area.y,
        ));
        assert_eq!(
            app.scroll_from_bottom, 0,
            "toggling capture must cancel a drag"
        );
    }

    #[test]
    fn scrollbar_mouse_drag_cancels_on_focus_resize_and_hidden_bar() {
        for event in [Event::FocusLost, Event::Resize(60, 20)] {
            let mut app = scrollbar_test_app();
            let area = app.last_scrollbar_area;
            app.on_terminal_event(scrollbar_mouse(
                MouseEventKind::Down(MouseButton::Left),
                area.x,
                area.y,
            ));
            let before = app.scroll_from_bottom;
            app.on_terminal_event(event);
            app.on_terminal_event(scrollbar_mouse(
                MouseEventKind::Drag(MouseButton::Left),
                area.x,
                area.bottom() - 1,
            ));
            assert_eq!(app.scroll_from_bottom, before);
        }

        let mut app = scrollbar_test_app();
        let area = app.last_scrollbar_area;
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            area.x,
            area.y,
        ));
        let _ = draw(&mut app, 60, 20);
        let before = app.scroll_from_bottom;
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Drag(MouseButton::Left),
            59,
            u16::MAX,
        ));
        assert_eq!(
            app.scroll_from_bottom, before,
            "layout changes must cancel dragging"
        );

        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Down(MouseButton::Left),
            59,
            0,
        ));
        app.transcript.clear();
        let _ = draw(&mut app, 60, 20);
        assert!(
            app.last_scrollbar_area.is_empty(),
            "hidden scrollbar must not be clickable"
        );
        app.transcript.append_assistant(&"line\n".repeat(40));
        let _ = draw(&mut app, 60, 20);
        app.on_terminal_event(scrollbar_mouse(
            MouseEventKind::Drag(MouseButton::Left),
            59,
            0,
        ));
        assert_eq!(
            app.scroll_from_bottom, 0,
            "hidden scrollbar must cancel the drag"
        );
    }

    #[test]
    fn click_selects_a_block_and_ctrl_o_copies_it() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let mut app = test_app();
        app.transcript.push(Cell::User {
            text: "the task".into(),
        });
        app.transcript.append_thinking("private reasoning");
        app.transcript.append_assistant("the answer");
        let _ = draw(&mut app, 80, 24); // teach the app its geometry

        // Resolve the thinking cell's screen row through the same map the
        // click handler uses the test then exercises the real geometry
        // math instead of hardcoding a row.
        let line = app
            .last_line_cells
            .iter()
            .position(|cell| *cell == Some(1))
            .expect("thinking line mapped")
            + 1;
        let row = app.last_transcript_inner.y + (line - app.last_top_line) as u16;
        app.on_terminal_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: app.last_transcript_inner.x + 1,
            row,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.selected_cell, Some(1));

        let _ = draw(&mut app, 80, 24);
        let style = style_of(&mut app, "private reasoning");
        assert_eq!(style.fg, CUPEL.selected.fg);
        assert_eq!(style.bg, Some(Color::Reset));

        // Ctrl+O queues the raw text and confirms with a notice.
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        )));
        assert_eq!(app.pending_copy.as_deref(), Some("private reasoning"));
        assert!(
            app.transcript
                .cells()
                .iter()
                .any(|c| matches!(c, Cell::Notice { text } if text.contains("clipboard")))
        );

        // Esc drops the selection.
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert_eq!(app.selected_cell, None);
    }

    #[test]
    fn ctrl_o_with_nothing_selected_copies_the_latest_answer() {
        let mut app = test_app();
        app.transcript.push(Cell::Answer {
            text: "first".into(),
        });
        app.transcript.push(Cell::Answer {
            text: "final answer".into(),
        });
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        )));
        assert_eq!(app.pending_copy.as_deref(), Some("final answer"));

        // An empty transcript, a helpful notice, nothing queued.
        let mut app = test_app();
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        )));
        assert!(app.pending_copy.is_none());
        assert!(
            app.transcript
                .cells()
                .iter()
                .any(|c| matches!(c, Cell::Notice { text } if text.contains("nothing to copy")))
        );
    }

    #[test]
    fn markdown_weight_preserves_the_answer_color() {
        let mut app = test_app();
        app.transcript.push(Cell::Answer {
            text: "# Fazit\nplain text with **weight**".into(),
        });
        let screen = draw(&mut app, 80, 24);
        assert!(screen.contains("Fazit"), "{screen}");
        assert!(!screen.contains("# Fazit"), "hashes are chrome: {screen}");
        assert!(!screen.contains("**"), "delimiters are consumed: {screen}");
        let prose = style_of(&mut app, "plain text");
        assert_eq!(prose.fg, CUPEL.answer.fg);
        assert!(!prose.add_modifier.contains(Modifier::BOLD));
        assert_eq!(style_of(&mut app, "cupel:").fg, CUPEL.answer_label.fg);
        let weight = style_of(&mut app, "weight");
        assert_eq!(weight.fg, prose.fg);
        assert!(weight.add_modifier.contains(Modifier::BOLD));

        app.selected_cell = Some(0);
        let selected = style_of(&mut app, "weight");
        assert_eq!(selected.fg, CUPEL.selected.fg);
        assert_eq!(selected.bg, weight.bg);
        assert!(selected.add_modifier.contains(Modifier::BOLD));
    }

    /// Submit one line as a command (popup closed first, like a user
    /// pressing esc before enter).
    fn submit_command(app: &mut App, line: &str) {
        type_text(app, line);
        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
    }

    fn last_notice(app: &App) -> String {
        app.transcript
            .cells()
            .iter()
            .rev()
            .find_map(|cell| match cell {
                Cell::Notice { text } => Some(text.clone()),
                _ => None,
            })
            .expect("a notice cell")
    }

    #[test]
    fn login_command_validates_before_spawning_anything() {
        // Every path here must answer without starting a flow the
        // real flows bind port 1455 and open a browser.
        let mut app = test_app();
        submit_command(&mut app, "/login");
        assert!(
            last_notice(&app).contains("/login openai-codex"),
            "usage lists the provider"
        );
        assert!(app.login.is_none());

        submit_command(&mut app, "/login anthropic");
        assert!(last_notice(&app).contains("unknown login provider"));
        assert!(app.login.is_none());

        // A paste with no waiting flow is redirected to start one.
        submit_command(
            &mut app,
            "/login openai-codex http://localhost:1455/auth/callback?code=x",
        );
        assert!(last_notice(&app).contains("no login waiting"));
        assert!(app.login.is_none());
    }

    #[test]
    fn esc_cancels_a_waiting_login_before_touching_the_run() {
        let mut app = test_app();
        let (flow, _events, cancel, _code_rx) = crate::login::stub_flow();
        app.login = Some(flow);

        app.on_terminal_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(app.login.is_none(), "esc drops the flow");
        assert!(cancel.is_cancelled(), "dropping cancelled the task");
        assert!(last_notice(&app).contains("login cancelled"));
    }

    /// Type + enter without the popup closing esc, while a login waits,
    /// esc (with no popup visible) would cancel exactly the flow this
    /// test needs alive. The paste token matches no candidate, so the
    /// popup never opens and enter submits directly.
    fn submit_paste(app: &mut App, line: &str) {
        type_text(app, line);
        app.on_terminal_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
    }

    #[test]
    fn a_pasted_code_reaches_the_waiting_flow_once() {
        let mut app = test_app();
        let (flow, _events, _cancel, mut code_rx) = crate::login::stub_flow();
        app.login = Some(flow);

        submit_paste(&mut app, "/login openai-codex code-from-browser");
        assert!(
            last_notice(&app).contains("code submitted"),
            "{}",
            last_notice(&app)
        );
        assert_eq!(code_rx.try_recv().unwrap(), "code-from-browser");
        // The oneshot is spent, a second paste is told so.
        submit_paste(&mut app, "/login openai-codex another");
        assert!(last_notice(&app).contains("cannot take a pasted code"));
    }

    #[tokio::test]
    async fn login_events_flow_into_notices_and_done_clears_the_flow() {
        let mut app = test_app();
        let (flow, events, _cancel, _code_rx) = crate::login::stub_flow();
        app.login = Some(flow);

        events
            .send(crate::login::LoginEvent::Notice(
                "open the browser".to_string(),
            ))
            .unwrap();
        let event = app.next_event().await;
        app.on_event(event).await;
        assert!(last_notice(&app).contains("open the browser"));
        assert!(app.login.is_some(), "notices keep the flow alive");

        events
            .send(crate::login::LoginEvent::Done(Ok(
                "logged in with ChatGPT (account acc-1)".to_string(),
            )))
            .unwrap();
        let event = app.next_event().await;
        app.on_event(event).await;
        assert!(app.login.is_none(), "done ends the flow");
        let notice = last_notice(&app);
        assert!(notice.contains("logged in with ChatGPT"), "{notice}");
        assert!(notice.contains("/provider openai-codex"), "{notice}");
        assert!(notice.contains("default codex/gpt-6.1-sol"), "{notice}");
    }

    #[test]
    fn logout_lists_and_removes_stored_credentials() {
        let root = std::env::temp_dir().join("cupel-ui-logout");
        let _ = std::fs::remove_dir_all(&root);
        let mut app = test_app_with_home(&root, "cupel-logout-test");
        let home = root.join("home");

        submit_command(&mut app, "/logout");
        assert!(last_notice(&app).contains("no stored logins"));

        let credential = cupel_core::oauth::openai_codex::OAuthCredential {
            access: "a".into(),
            refresh: "r".into(),
            expires: 1,
            account_id: "acc".into(),
        };
        cupel_coding_agent::auth::save_credential(Some(&home), "openai-codex", &credential)
            .unwrap();

        submit_command(&mut app, "/logout");
        assert!(last_notice(&app).contains("openai-codex"));
        submit_command(&mut app, "/logout openai-codex");
        assert!(last_notice(&app).contains("logged out"));
        assert!(!cupel_coding_agent::auth::has_credential(
            Some(&home),
            "openai-codex"
        ));
        // A second logout reports the absence instead of erroring.
        submit_command(&mut app, "/logout openai-codex");
        assert!(last_notice(&app).contains("no stored login for openai-codex"));
    }

    #[test]
    fn provider_listing_shows_the_codex_login_status() {
        let mut app = test_app(); // home, None → never logged in
        submit_command(&mut app, "/provider");
        let notice = last_notice(&app);
        assert!(
            notice.contains(
                "openai-codex  - default codex/gpt-6.1-sol, not logged in - /login openai-codex"
            ),
            "{notice}"
        );
        submit_command(&mut app, "/provider openai-codex");
        assert_eq!(app.meta.provider, "openai-codex");
        assert_eq!(app.meta.model_name, "GPT-6.1 Sol");
        // Not the last notice, the test app runs with thinking off, which
        // GPT 6.1 Sol cannot do, so the thinking notice follows this one.
        assert!(has_notice(&app, "model codex/gpt-6.1-sol;"));
        // And the key path is closed, codex takes logins, not keys.
        submit_command(&mut app, "/provider openai-codex sk-pasted");
        let notice = app
            .transcript
            .cells()
            .iter()
            .rev()
            .filter_map(|cell| match cell {
                Cell::Notice { text } => Some(text.clone()),
                _ => None,
            })
            .find(|text| text.contains("does not take an API key"))
            .expect("key refusal notice");
        assert!(notice.contains("openai-codex"), "{notice}");
    }

    #[tokio::test]
    async fn program_status_tracks_work_question_resume_and_success() {
        use crate::app::Activity;
        use cupel_coding_agent::program_status::{BlockedKind, State};
        let mut app = test_app();
        assert_eq!(app.program_status(), (State::Idle, None));
        let (events, _sink) = cupel_agent::agent_loop::agent_event_channel();
        app.run_events = Some(events);
        assert_eq!(app.program_status().0, State::Working);
        let answer = open_question(&mut app);
        assert_eq!(
            app.program_status().0,
            State::Blocked(BlockedKind::Question)
        );
        assert_eq!(
            app.program_status().1.as_deref(),
            Some("Where should presets live?")
        );
        press(&mut app, KeyCode::Enter);
        assert_eq!(answer.await.unwrap(), Answer::Picked(1));
        assert_eq!(app.program_status().0, State::Working);
        for activity in [
            Activity::Retrying,
            Activity::Compacting,
            Activity::Running("bash".into()),
        ] {
            app.activity = activity;
            assert_eq!(app.program_status().0, State::Working);
        }
        app.on_agent_event(Some(AgentEvent::MessageEnd {
            message: assistant_message("ok", cupel_core::types::StopReason::Stop, 1),
        }))
        .await;
        assert_eq!(
            app.program_status().0,
            State::Working,
            "not done until AgentEnd"
        );
        app.on_agent_event(Some(AgentEvent::AgentEnd {
            messages: Vec::new(),
        }))
        .await;
        assert_eq!(app.program_status(), (State::Done, None));
    }

    #[tokio::test]
    async fn program_status_cancellation_is_not_failure_even_with_late_events() {
        use cupel_coding_agent::program_status::State;
        for reason in [
            cupel_core::types::StopReason::Aborted,
            cupel_core::types::StopReason::Error,
        ] {
            let mut app = test_app();
            let (events, _sink) = cupel_agent::agent_loop::agent_event_channel();
            app.run_events = Some(events);
            let _answer = open_question(&mut app);
            press(&mut app, KeyCode::Esc);
            assert_eq!(app.program_status(), (State::Idle, None));
            app.on_agent_event(Some(AgentEvent::MessageEnd {
                message: assistant_message("", reason, 1),
            }))
            .await;
            app.on_agent_event(Some(AgentEvent::AgentEnd {
                messages: Vec::new(),
            }))
            .await;
            assert_eq!(app.program_status(), (State::Idle, None));
            app.start_run("again");
            assert_eq!(app.program_status().0, State::Working);
            while app.is_running() {
                let event = app.next_event().await;
                app.on_event(event).await;
            }
            assert_eq!(app.program_status().0, State::Error);
        }
    }

    #[tokio::test]
    async fn program_status_login_wait_and_completion_restore_actual_state() {
        use crate::login::{LoginEvent, LoginState};
        use cupel_coding_agent::program_status::{BlockedKind, State};
        let mut app = test_app();
        let (flow, _events, _cancel, _code) = crate::login::stub_flow();
        app.login = Some(flow);
        assert_eq!(app.program_status().0, State::Working);
        app.on_login_event(Some(LoginEvent::Progress(
            LoginState::Waiting,
            "open browser".into(),
        )));
        assert_eq!(app.program_status().0, State::Blocked(BlockedKind::Auth));
        app.on_login_event(Some(LoginEvent::Progress(
            LoginState::Working,
            "exchanging".into(),
        )));
        assert_eq!(app.program_status().0, State::Working);
        app.on_login_event(Some(LoginEvent::Done(Ok("logged in".into()))));
        assert_eq!(app.program_status().0, State::Idle);

        let (events, _sink) = cupel_agent::agent_loop::agent_event_channel();
        app.run_events = Some(events);
        let (flow, _events, _cancel, _code) = crate::login::stub_flow();
        app.login = Some(flow);
        app.on_login_event(Some(LoginEvent::Progress(
            LoginState::Waiting,
            "enter code".into(),
        )));
        assert_eq!(app.program_status().0, State::Blocked(BlockedKind::Auth));
        app.on_login_event(Some(LoginEvent::Done(Ok("logged in".into()))));
        assert_eq!(app.program_status().0, State::Working);

        let (flow, _events, _cancel, _code) = crate::login::stub_flow();
        app.login = Some(flow);
        app.on_login_event(Some(LoginEvent::Progress(
            LoginState::Waiting,
            "enter code".into(),
        )));
        press(&mut app, KeyCode::Esc);
        assert_eq!(
            app.program_status().0,
            State::Working,
            "login cancellation resumes the run"
        );
    }

    #[tokio::test]
    async fn program_status_unexpected_stream_close_is_failure() {
        use cupel_coding_agent::program_status::State;
        let mut app = test_app();
        app.last_answer = Status::Done;
        let (events, _sink) = cupel_agent::agent_loop::agent_event_channel();
        app.run_events = Some(events);
        app.on_agent_event(None).await;
        assert_eq!(app.program_status().0, State::Error);
    }

    #[tokio::test]
    async fn status_follows_the_run_and_how_the_answer_ended() {
        use crate::app::Status;
        let mut app = test_app();
        assert_eq!(app.status(), Status::New);
        // A run against the empty registry fails in the background, until
        // its events are pumped, the session counts as running.
        app.start_run("hello");
        assert_eq!(app.status(), Status::Running);
        while app.is_running() {
            let event = app.next_event().await;
            app.on_event(event).await;
        }
        assert_eq!(app.status(), Status::Failed);
        // A good answer changes the mark back.
        app.on_agent_event(Some(AgentEvent::MessageEnd {
            message: assistant_message("ok", cupel_core::types::StopReason::Stop, 1),
        }))
        .await;
        assert_eq!(app.status(), Status::Done);
    }

    #[test]
    fn spinoff_uses_the_normal_unknown_command_path() {
        let mut app = test_app();
        run_command(&mut app, "/help");
        assert!(!has_notice(&app, "/spinoff"));
        type_text(&mut app, "/spin");
        assert!(app.autocomplete.visible().is_none());
        app.input = crate::input::InputState::default();
        run_command(&mut app, "/spinoff auth fast");
        assert_eq!(app.pending_prompt.as_deref(), Some("/spinoff auth fast"));
    }

    #[tokio::test]
    async fn ready_events_share_one_render_even_beyond_tokios_receive_budget() {
        use crate::sessions::Sessions;
        use cupel_agent::agent_loop::agent_event_channel;
        use cupel_core::types::AssistantMessageEvent;

        let mut sessions = Sessions::new(test_app());
        let (events, sink) = agent_event_channel();
        sessions.active_mut().run_events = Some(events);
        sink.emit(AgentEvent::MessageUpdate {
            event: AssistantMessageEvent::ThinkingDelta {
                content_index: 0,
                delta: "planning".to_string(),
            },
        });
        let mut expected = String::new();
        for delta_index in 0..256 {
            let delta = format!("{delta_index} ");
            expected.push_str(&delta);
            sink.emit(AgentEvent::MessageUpdate {
                event: AssistantMessageEvent::TextDelta {
                    content_index: 1,
                    delta,
                },
            });
        }
        let ending = "batch complete";
        expected.push_str(ending);
        sink.emit(AgentEvent::MessageUpdate {
            event: AssistantMessageEvent::TextDelta {
                content_index: 1,
                delta: ending.to_string(),
            },
        });
        sink.emit(AgentEvent::AgentEnd {
            messages: Vec::new(),
        });

        // The normal wakeup handles one event, the rest must precede the next draw.
        let app = sessions.active_mut();
        let event = app.next_event().await;
        app.on_event(event).await;
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            sessions.drain_ready_events(),
        )
        .await
        .expect("draining must stop when the session is idle");

        assert!(!sessions.active().is_running());
        assert!(matches!(
            sessions.active().transcript.cells(),
            [Cell::Thinking { text: thinking, collapsed: false }, Cell::Answer { text: answer }]
                if thinking == "planning" && answer == &expected
        ));
        let screen = draw_sessions(&mut sessions, 104, 20);
        assert!(screen.contains(ending), "{screen}");
    }

    #[tokio::test]
    async fn draining_ready_events_leaves_an_open_stream_usable() {
        use crate::sessions::Sessions;
        use cupel_agent::agent_loop::agent_event_channel;
        use cupel_core::types::AssistantMessageEvent;

        let mut sessions = Sessions::new(test_app());
        let (events, sink) = agent_event_channel();
        sessions.active_mut().run_events = Some(events);

        for delta in ["first ", "second", " third"] {
            sink.emit(AgentEvent::MessageUpdate {
                event: AssistantMessageEvent::TextDelta {
                    content_index: 0,
                    delta: delta.to_string(),
                },
            });
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                sessions.drain_ready_events(),
            )
            .await
            .expect("draining must not wait for an open, empty stream");
            assert!(sessions.active().is_running());
        }
        assert_eq!(
            sessions.active().transcript.copy_text(0),
            Some("first second third")
        );
    }

    /// Draw `sessions` the way the event loop does and return the screen.
    fn draw_sessions(sessions: &mut crate::sessions::Sessions, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render_sessions(frame, sessions))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    /// Read the repository JSON examples without enabling persistence in tests.
    fn test_app_with_example_themes() -> App {
        let mut app = test_app();
        app.meta.home = Some(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
        let mut app = App::new(app.agent, app.meta, app.recorder);
        app.meta.home = None;
        app
    }

    #[test]
    fn questions_have_a_padded_fill_but_answers_use_the_base_background() {
        use crate::sessions::Sessions;
        for theme in &crate::theme::example_themes() {
            let mut sessions = Sessions::new(test_app());
            sessions.theme = Arc::clone(theme);
            let app = sessions.active_mut();
            app.transcript.push(Cell::User {
                text: "the task".into(),
            });
            app.transcript.push(Cell::Answer {
                text: "```rust\nfn main() {}\n```".into(),
            });
            // Exercise Clear in the command popup.
            type_text(app, "/");
            let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
            terminal
                .draw(|frame| render_sessions(frame, &mut sessions))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let screen: String = buffer
                .content
                .iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect();
            assert!(screen.contains("help"), "{screen}");
            let base_bg = theme.base.bg.unwrap_or(Color::Reset);
            for x in 1..99 {
                for y in 1..4 {
                    assert_eq!(Some(buffer[(x, y)].bg), theme.task.bg, "{}", theme.id);
                }
                assert_eq!(buffer[(x, 4)].bg, base_bg, "{}", theme.id);
                assert_eq!(buffer[(x, 5)].bg, base_bg, "{}", theme.id);
                assert_eq!(buffer[(x, 6)].bg, base_bg, "{}", theme.id);
            }
            for (index, cell) in buffer.content.iter().enumerate() {
                if theme.appearance == crate::theme::Appearance::Terminal {
                    if !matches!(index / 100, 1..=3) || !(1..99).contains(&(index % 100)) {
                        assert_eq!(cell.bg, Color::Reset, "{cell:?}");
                    }
                    assert!(!cell.modifier.contains(Modifier::REVERSED), "{cell:?}");
                } else {
                    assert_ne!(cell.bg, Color::Reset, "{}: {screen}", theme.id);
                    assert_ne!(cell.fg, Color::Reset, "{}: {screen}", theme.id);
                }
            }
        }
    }

    #[test]
    fn themes_command_is_handled_locally() {
        use crate::app::ThemeRequest;
        for command in [
            "/themes nightfox",
            "/themes",
            "/themes dracula",
            "/themes nightfox extra",
        ] {
            let mut app = test_app_with_example_themes();
            submit_command(&mut app, command);
            match command {
                "/themes nightfox" => assert!(matches!(
                    &app.pending_theme, Some(ThemeRequest::Apply(theme)) if theme.id == "nightfox"
                )),
                "/themes" => assert!(matches!(app.pending_theme, Some(ThemeRequest::List))),
                _ => {
                    assert!(app.pending_theme.is_none());
                    assert_eq!(
                        last_notice(&app),
                        format!(
                            "unknown theme: {} (/themes lists them)",
                            command.trim_start_matches("/themes ")
                        )
                    );
                }
            }
            assert!(app.pending_prompt.is_none());
            assert!(!app.is_running());
            assert!(
                !app.transcript
                    .cells()
                    .iter()
                    .any(|cell| matches!(cell, Cell::User { .. }))
            );
        }
    }

    #[test]
    fn themes_arguments_autocomplete_from_the_registry() {
        let mut app = test_app();
        type_text(&mut app, "/themes ");
        let (rows, _) = app.autocomplete.visible().expect("default theme row");
        assert_eq!(
            rows.len(),
            1,
            "without theme files, only CUPEL is available"
        );
        assert_eq!(rows[0].value, "cupel");

        let mut app = test_app_with_example_themes();
        type_text(&mut app, "/themes ");
        let (rows, _) = app.autocomplete.visible().expect("theme rows");
        let values: Vec<&str> = rows.iter().map(|row| row.value.as_str()).collect();
        assert_eq!(
            values,
            [
                "cupel",
                "arcade-light",
                "ayu-dark",
                "ayu-light",
                "dawnfox",
                "duskfox",
                "nightfox",
            ]
        );
        assert_eq!(rows[1].display, "arcade-light  - Arcade Light (light)");
    }

    /// Style of the first occurrence, using the event loop's render path.
    fn sessions_style_of(
        sessions: &mut crate::sessions::Sessions,
        needle: &str,
    ) -> ratatui::style::Style {
        // Keep old messages visible after theme listings wrap long checkout paths.
        let mut terminal = Terminal::new(TestBackend::new(100, 60)).unwrap();
        terminal
            .draw(|frame| render_sessions(frame, sessions))
            .unwrap();
        let buffer = terminal.backend().buffer();
        for y in 0..buffer.area.height {
            let row: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            if let Some((prefix, _)) = row.split_once(needle) {
                return buffer[(u16::try_from(prefix.width()).unwrap(), y)].style();
            }
        }
        panic!("needle {needle:?} not on screen");
    }

    #[test]
    fn answer_prose_and_label_keep_their_styles_and_markdown_accents_in_every_theme() {
        use crate::app::ThemeRequest;
        use crate::sessions::Sessions;

        for theme in crate::theme::example_themes() {
            let mut app = test_app();
            app.transcript.push(Cell::Assistant {
                text: "intermediate prose".into(),
            });
            app.transcript.push(Cell::Answer {
                text: "# Heading\nplain prose with **bold** and *italic* and `code` and [link](https://example.com)\n```\ncode panel\n```".into(),
            });
            let mut sessions = Sessions::new(app);
            sessions.on_theme_request(ThemeRequest::Apply(Arc::clone(&theme)));
            let prose = sessions_style_of(&mut sessions, "plain prose");
            let label = sessions_style_of(&mut sessions, "cupel:");
            let intermediate = sessions_style_of(&mut sessions, "intermediate prose");
            assert_ne!(prose.fg, intermediate.fg, "{}", theme.id);
            assert_eq!(prose.bg, intermediate.bg, "{}", theme.id);
            assert_eq!(
                prose.fg,
                theme.answer.fg.or(Some(Color::Reset)),
                "{}",
                theme.id
            );
            if theme.appearance != crate::theme::Appearance::Terminal {
                assert_eq!(prose.fg, label.fg, "{}", theme.id);
            }
            assert_eq!(label.fg, theme.answer_label.fg, "{}", theme.id);
            assert!(!prose.add_modifier.contains(Modifier::BOLD), "{}", theme.id);
            assert!(label.add_modifier.contains(Modifier::BOLD), "{}", theme.id);
            for (text, accent) in [
                ("Heading", theme.md_heading),
                ("bold", theme.md_bold),
                ("italic", theme.md_italic),
                ("code and", theme.md_code),
                ("link", theme.md_link),
            ] {
                assert_eq!(
                    sessions_style_of(&mut sessions, text).fg,
                    theme.answer.patch(accent).fg.or(Some(Color::Reset)),
                    "{}: {text}",
                    theme.id,
                );
            }
            assert_eq!(sessions_style_of(&mut sessions, "code and").bg, prose.bg);
            assert_eq!(
                sessions_style_of(&mut sessions, "code panel").fg,
                theme.md_code_block.fg.or(Some(Color::Reset)),
                "{}: fenced code keeps its foreground",
                theme.id,
            );
            assert_eq!(
                sessions_style_of(&mut sessions, "intermediate prose").fg,
                theme.assistant.fg.or(Some(Color::Reset)),
                "{}: intermediate prose is unchanged",
                theme.id,
            );
        }
    }

    #[test]
    fn switching_themes_restyles_old_messages_and_lists_the_active_one() {
        use crate::app::ThemeRequest;
        use crate::sessions::Sessions;
        let app = test_app_with_example_themes();
        let nightfox = crate::theme::find(&app.themes, "nightfox").unwrap();
        let mut sessions = Sessions::new(app);
        sessions.active_mut().transcript.push(Cell::User {
            text: "the task".into(),
        });
        sessions.active_mut().transcript.push(Cell::Answer {
            text: "the answer with `code`\n```\ncode panel\n```".into(),
        });
        assert_eq!(
            sessions_style_of(&mut sessions, "the task").bg,
            CUPEL.task.bg.or(Some(Color::Reset))
        );

        sessions.on_theme_request(ThemeRequest::Apply(Arc::clone(&nightfox)));
        assert_eq!(sessions.theme.id, "nightfox");
        let notice = last_notice(sessions.active());
        assert!(
            notice.starts_with("theme switched to Nightfox - opaque"),
            "{notice}"
        );
        let task = sessions_style_of(&mut sessions, "the task");
        assert_eq!((task.fg, task.bg), (nightfox.task.fg, nightfox.task.bg));
        assert_eq!(
            sessions_style_of(&mut sessions, "the answer").fg,
            nightfox.answer.fg
        );
        assert_eq!(
            sessions_style_of(&mut sessions, "code panel").bg,
            nightfox.base.bg
        );
        assert_eq!(
            sessions_style_of(&mut sessions, "code panel").fg,
            nightfox.md_code_block.fg
        );
        assert_eq!(
            sessions_style_of(&mut sessions, VERSION_LABEL).fg,
            nightfox.chrome.fg
        );
        assert_eq!(
            sessions_style_of(&mut sessions, "Test Model").fg,
            nightfox.base.fg
        );

        sessions.on_theme_request(ThemeRequest::List);
        let listing = last_notice(sessions.active());
        assert!(listing.starts_with("themes (/themes <id>):"), "{listing}");
        assert!(
            listing.contains("* nightfox   Nightfox - opaque (dark)"),
            "{listing}"
        );
        assert!(
            listing.contains("  cupel      Cupel (terminal colors)"),
            "{listing}"
        );
        // Returning to the terminal theme must not retain opaque colors.
        sessions.on_theme_request(ThemeRequest::Apply(Arc::new(CUPEL)));
        assert_eq!(
            sessions_style_of(&mut sessions, "the task").bg,
            CUPEL.task.bg.or(Some(Color::Reset))
        );
        assert_eq!(
            sessions_style_of(&mut sessions, VERSION_LABEL).bg,
            Some(Color::Reset)
        );
    }

    #[test]
    fn a_saved_theme_survives_a_restart() {
        use crate::app::ThemeRequest;
        use crate::sessions::Sessions;
        let mut sessions = Sessions::new(test_app());
        let examples = crate::theme::example_themes();
        let ayu_light = crate::theme::find(&examples, "ayu-light").unwrap();
        let duskfox = crate::theme::find(&examples, "duskfox").unwrap();
        sessions.on_theme_request(ThemeRequest::Apply(Arc::clone(&ayu_light)));
        assert_eq!(sessions.theme.id, "ayu-light");
        let notice = last_notice(sessions.active());
        assert!(notice.contains("for this run only - not saved"), "{notice}");

        let home = std::env::temp_dir().join("cupel-ui-theme-restart");
        let _ = std::fs::remove_dir_all(&home);
        let mut app = test_app_with_example_themes();
        app.meta.home = Some(home.clone());
        let mut sessions = Sessions::new(app);
        sessions.on_theme_request(ThemeRequest::Apply(ayu_light));
        let notice = last_notice(sessions.active());
        assert!(notice.contains("saved to"), "{notice}");

        let mut restarted = test_app_with_example_themes();
        restarted.meta.settings = cupel_coding_agent::settings::load_home_settings(Some(&home)).0;
        assert_eq!(Sessions::new(restarted).theme.id, "ayu-light");

        // A malformed file is not overwritten, but the live theme still switches.
        let path = home.join("settings.json");
        std::fs::write(&path, "{broken").unwrap();
        sessions.on_theme_request(ThemeRequest::Apply(duskfox));
        assert_eq!(sessions.theme.id, "duskfox");
        assert!(last_notice(sessions.active()).contains("for this run only - not saved"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "{broken");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn an_unknown_theme_setting_warns_and_starts_with_the_default() {
        let mut app = test_app();
        app.meta.settings.theme = Some("dracula".into());
        let sessions = crate::sessions::Sessions::new(app);
        assert_eq!(sessions.theme.id, "cupel");
        assert!(has_notice(sessions.active(), "unknown theme \"dracula\""));
    }

    #[tokio::test]
    async fn the_theme_survives_new_and_hot_reload() {
        use crate::app::{ReloadTarget, ThemeRequest};
        use crate::sessions::Sessions;
        let app = test_app_with_example_themes();
        let duskfox = crate::theme::find(&app.themes, "duskfox").unwrap();
        let mut sessions = Sessions::new(app);
        sessions.on_theme_request(ThemeRequest::Apply(duskfox));
        assert_eq!(sessions.theme.id, "duskfox");
        sessions = sessions.reload(ReloadTarget::New).await;
        assert_eq!(sessions.theme.id, "duskfox");
        sessions = sessions.reload(ReloadTarget::Current).await;
        assert_eq!(sessions.theme.id, "duskfox");
    }

    #[tokio::test]
    async fn theme_files_are_listed_switched_to_and_reloaded() {
        use crate::app::{ReloadTarget, ThemeRequest};
        use crate::sessions::Sessions;

        let root =
            std::env::temp_dir().join(format!("cupel-ui-theme-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("home/themes");
        std::fs::create_dir_all(&dir).unwrap();
        let gruvbox = r##"{"name": "Gruvbox Dark", "appearance": "dark", "palette": {
            "bg": "BG", "fg": "#ebdbb2", "surface": "#1d2021", "raised": "#3c3836",
            "selection": "#504945", "border": "#665c54", "muted": "#928374",
            "red": "#fb4934", "green": "#b8bb26", "yellow": "#fabd2f",
            "magenta": "#d3869b", "cyan": "#8ec07c",
            "heading": "#b8bb26", "emphasis": "#fe8019", "link": "#83a598"}}"##;
        let file = dir.join("gruvbox-dark.json");
        std::fs::write(&file, gruvbox.replace("BG", "#282828")).unwrap();
        std::fs::write(dir.join("broken.json"), "{").unwrap();

        let mut app = test_app_with_home(&root, "cupel-theme-files");
        assert!(has_notice(
            &app,
            &format!("ignoring theme file {}:", dir.join("broken.json").display())
        ));
        type_text(&mut app, "/themes gruv");
        let (rows, _) = app.autocomplete.visible().expect("file theme completion");
        assert_eq!(rows[0].value, "gruvbox-dark");
        app.input = crate::input::InputState::default();
        let mut sessions = Sessions::new(app);
        submit_command(sessions.active_mut(), "/themes gruvbox-dark");
        let request = sessions
            .active_mut()
            .pending_theme
            .take()
            .expect("a request");
        sessions.on_theme_request(request);
        assert_eq!(sessions.theme.id, "gruvbox-dark");
        assert_eq!(sessions.theme.base.bg, Some(Color::Rgb(0x28, 0x28, 0x28)));

        sessions.on_theme_request(ThemeRequest::List);
        let listing = last_notice(sessions.active());
        assert!(
            listing.contains(&format!(
                "* gruvbox-dark Gruvbox Dark (dark) - {}",
                file.display()
            )),
            "{listing}"
        );

        // The App that /hot reload builds reads the files again.
        let edited = gruvbox
            .replace("BG", "#1d2021")
            .replace("\"link\":", r##""reasoning_header": "#ffa366", "link":"##);
        std::fs::write(&file, edited).unwrap();
        sessions = sessions.reload(ReloadTarget::Current).await;
        assert_eq!(sessions.theme.base.bg, Some(Color::Rgb(0x1d, 0x20, 0x21)));
        sessions
            .active_mut()
            .transcript
            .append_thinking("body text");
        assert_eq!(
            sessions_style_of(&mut sessions, "Reasoning").fg,
            Some(Color::Rgb(0xff, 0xa3, 0x66))
        );
        assert_eq!(
            sessions_style_of(&mut sessions, "body text").fg,
            sessions.theme.reasoning.fg
        );

        // The saved file theme is also available after a restart.
        let mut app = test_app_with_home(&root, "cupel-theme-files-restart");
        app.meta.settings =
            cupel_coding_agent::settings::load_home_settings(app.meta.home.as_deref()).0;
        let restarted = Sessions::new(app);
        assert_eq!(restarted.theme.id, "gruvbox-dark");
        assert_eq!(restarted.theme.base.bg, sessions.theme.base.bg);

        // A missing active file keeps its current styles until a switch,
        // but cannot be selected on the next start.
        std::fs::remove_file(file).unwrap();
        sessions = sessions.reload(ReloadTarget::New).await;
        assert_eq!(sessions.theme.id, "gruvbox-dark");
        assert_eq!(sessions.theme.base.bg, Some(Color::Rgb(0x1d, 0x20, 0x21)));
        assert!(crate::theme::find(&sessions.active().themes, "gruvbox-dark").is_none());
        let mut app = test_app_with_home(&root, "cupel-theme-files-missing");
        app.meta.settings =
            cupel_coding_agent::settings::load_home_settings(app.meta.home.as_deref()).0;
        let restarted = Sessions::new(app);
        assert_eq!(restarted.theme.id, "cupel");
        assert!(has_notice(
            restarted.active(),
            "unknown theme \"gruvbox-dark\""
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn hot_reload_applies_settings_theme_changes_and_warns_on_unknown() {
        use crate::app::ReloadTarget;
        use crate::sessions::Sessions;

        let root = std::env::temp_dir().join(format!(
            "cupel-ui-theme-settings-reload-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let themes_dir = home.join("themes");
        std::fs::create_dir_all(&themes_dir).unwrap();
        let repo_themes = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../themes");
        for name in ["nightfox.json", "ayu-light.json"] {
            std::fs::copy(repo_themes.join(name), themes_dir.join(name)).unwrap();
        }

        let app = test_app_with_home(&root, "cupel-settings-reload");
        let mut sessions = Sessions::new(app);
        assert_eq!(sessions.theme.id, "cupel");

        std::fs::write(home.join("settings.json"), r#"{"theme": "nightfox"}"#).unwrap();
        sessions = sessions.reload(ReloadTarget::Current).await;
        assert_eq!(sessions.theme.id, "nightfox");
        assert_eq!(
            sessions_style_of(&mut sessions, VERSION_LABEL).bg,
            sessions.theme.base.bg
        );

        std::fs::write(home.join("settings.json"), r#"{"theme": "ayu-light"}"#).unwrap();
        sessions = sessions.reload(ReloadTarget::Current).await;
        assert_eq!(sessions.theme.id, "ayu-light");
        assert_eq!(
            sessions_style_of(&mut sessions, VERSION_LABEL).bg,
            sessions.theme.base.bg
        );

        std::fs::write(home.join("settings.json"), r#"{"theme": "dracula"}"#).unwrap();
        sessions = sessions.reload(ReloadTarget::Current).await;
        assert_eq!(sessions.theme.id, "cupel");
        assert!(has_notice(sessions.active(), "unknown theme \"dracula\""));

        std::fs::write(home.join("settings.json"), r#"{"theme": "nightfox"}"#).unwrap();
        sessions = sessions.reload(ReloadTarget::Current).await;
        assert_eq!(sessions.theme.id, "nightfox");

        std::fs::write(home.join("settings.json"), "{}").unwrap();
        sessions = sessions.reload(ReloadTarget::Current).await;
        assert_eq!(sessions.theme.id, "cupel");

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn replay_history_promotes_completed_turn_answers_without_promoting_pretool_or_error_turns() {
        use cupel_agent::AgentMessage;
        use cupel_core::types::{
            Api, AssistantContent, AssistantMessage, Message, Provider, StopReason, TextContent,
            ToolCall, ToolResultContent, ToolResultMessage, Usage, now_ms,
        };

        let assistant = |content, stop_reason, error_message: Option<&str>| {
            AgentMessage::Llm(Message::Assistant(AssistantMessage {
                content,
                api: Api::from("test"),
                provider: Provider::from("test"),
                model: "test-model".to_string(),
                response_model: None,
                response_id: None,
                replay_items: None,
                usage: Usage::default(),
                stop_reason,
                error_message: error_message.map(str::to_string),
                error_kind: None,
                timestamp: now_ms(),
            }))
        };
        let old = test_app();
        let mut options = AgentOptions::new(old.agent.state().model, old.agent.registry());
        options.messages = vec![
            AgentMessage::user_text("first question"),
            assistant(
                vec![
                    AssistantContent::Text(TextContent::plain("checking files")),
                    AssistantContent::ToolCall(ToolCall {
                        id: "call_1".into(),
                        name: "read".into(),
                        arguments: serde_json::json!({"path": "a.rs"}),
                        thought_signature: None,
                    }),
                ],
                StopReason::ToolUse,
                None,
            ),
            AgentMessage::Llm(Message::ToolResult(ToolResultMessage {
                tool_call_id: "call_1".into(),
                tool_name: "read".into(),
                content: vec![ToolResultContent::Text(TextContent::plain("fn a() {}"))],
                details: None,
                is_error: false,
                timestamp: now_ms(),
            })),
            assistant(
                vec![AssistantContent::Text(TextContent::plain(
                    "first final answer",
                ))],
                StopReason::Stop,
                None,
            ),
            AgentMessage::user_text("second question"),
            assistant(
                vec![AssistantContent::Text(TextContent::plain(
                    "partial failed reply",
                ))],
                StopReason::Error,
                Some("boom"),
            ),
            AgentMessage::user_text("third question"),
            assistant(
                vec![AssistantContent::Text(TextContent::plain(
                    "latest final answer",
                ))],
                StopReason::Stop,
                None,
            ),
        ];
        let mut app = App::new(Agent::new(options), old.meta, old.recorder);
        let answers: Vec<&str> = app
            .transcript
            .cells()
            .iter()
            .filter_map(|cell| match cell {
                Cell::Answer { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(answers, ["first final answer", "latest final answer"]);
        let plain: Vec<&str> = app
            .transcript
            .cells()
            .iter()
            .filter_map(|cell| match cell {
                Cell::Assistant { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(plain, ["checking files", "partial failed reply"]);
        let screen = draw(&mut app, 80, 40);
        assert_eq!(screen.matches("cupel:").count(), 2, "{screen}");
        assert_eq!(style_of(&mut app, "cupel:").fg, CUPEL.answer_label.fg);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_jobs_block_undo_and_stop_on_reload_or_shutdown() {
        use cupel_coding_agent::bootstrap::{self, Frontend};
        use serde_json::json;
        use tokio_util::sync::CancellationToken;

        use crate::sessions::Sessions;

        async fn start_job(app: &App) -> String {
            let cwd = std::path::Path::new(&app.meta.cwd);
            let registry = app.agent.registry();
            let mut ingredients = bootstrap::load(cwd, None, &registry, Frontend::Tui).await;
            ingredients.bind_session(&app.recorder, cwd);
            let bash = ingredients
                .tools
                .iter()
                .find(|tool| tool.name() == "bash")
                .unwrap();
            let result = bash
                .execute(
                    "start",
                    json!({"command":"exec sleep 30", "background":true}),
                    CancellationToken::new(),
                    None,
                )
                .await
                .unwrap();
            result.details.unwrap()["id"].as_str().unwrap().to_string()
        }

        let root =
            std::env::temp_dir().join(format!("cupel-ui-managed-jobs-{}", std::process::id()));
        let mut sessions = Sessions::new(test_app_with_home(&root, "cupel-managed-jobs"));
        let job = start_job(sessions.active()).await;
        let old_jobs = sessions.active().recorder.jobs();
        run_command(sessions.active_mut(), "/clear");
        assert!(old_jobs.require_idle().unwrap_err().contains(&job));
        sessions
            .active_mut()
            .run_undo_command(cupel_coding_agent::undo::UndoCommand::Undo)
            .await;
        assert!(has_notice(sessions.active(), "Cannot /undo: managed jobs"));
        sessions = sessions.reload(crate::app::ReloadTarget::Current).await;
        assert!(
            old_jobs.require_idle().is_ok(),
            "reload must await old jobs"
        );
        let jobs = sessions.active().recorder.jobs();
        start_job(sessions.active()).await;
        sessions.shutdown().await;
        assert!(jobs.require_idle().is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    fn press(app: &mut App, code: KeyCode) {
        app.on_terminal_event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    /// The tool's arguments, two options, the second one recommended.
    fn presets_question() -> serde_json::Value {
        serde_json::json!({
            "question": "Where should presets live?",
            "options": [
                {"label": "settings.json", "description": "No new file.", "recommended": false},
                {"label": "presets.toml", "description": "A second loader.", "recommended": true}
            ]
        })
    }

    /// Put the question on screen the way the event loop does. The returned
    /// receiver is the end the tool would wait on.
    fn open_question(app: &mut App) -> tokio::sync::oneshot::Receiver<Answer> {
        let question = serde_json::from_value(presets_question()).unwrap();
        let (pending, answer) = PendingQuestion::new(question);
        app.on_question(Some(pending));
        answer
    }

    #[tokio::test]
    async fn an_open_question_shows_its_options_and_waits() {
        let mut app = test_app();
        app.start_run("plan the presets");
        let _answer = open_question(&mut app);
        let screen = draw(&mut app, 100, 30);
        assert!(screen.contains("? Where should presets live?"), "{screen}");
        assert!(screen.contains("  1. settings.json"), "{screen}");
        assert!(
            screen.contains("› 2. presets.toml (recommended)"),
            "{screen}"
        );
        assert!(screen.contains("A second loader."), "{screen}");
        assert!(screen.contains("Your answer"), "{screen}");
        assert!(
            screen
                .lines()
                .last()
                .unwrap()
                .starts_with(" Enter pick option · ↑↓ choose"),
            "{screen}"
        );
        type_text(&mut app, "/mod");
        let screen = draw(&mut app, 100, 30);
        assert!(
            screen
                .lines()
                .last()
                .unwrap()
                .starts_with(" Enter complete · Tab complete · ↑↓ choose · Esc close"),
            "{screen}"
        );
        press(&mut app, KeyCode::Esc);
        let screen = draw(&mut app, 100, 30);
        assert!(
            screen
                .lines()
                .last()
                .unwrap()
                .starts_with(" Enter answer with text"),
            "{screen}"
        );
        assert_eq!(app.status(), Status::Asking);
    }

    #[tokio::test]
    async fn enter_sends_the_recommended_option_back_to_the_tool() {
        use cupel_agent::AgentTool as _;
        let mut app = test_app();
        let (tool, questions) = AskUserTool::new();
        app.questions = Some(questions);
        // The tool asks from its own task, the way it runs inside the agent loop.
        let ask = tokio::spawn(async move {
            let cancel = tokio_util::sync::CancellationToken::new();
            tool.execute("call_1", presets_question(), cancel, None)
                .await
        });
        let event = app.next_event().await;
        app.on_event(event).await;
        press(&mut app, KeyCode::Enter);
        // Checked before waiting on the tool, an Enter that didn't answer
        // fails here instead of waiting forever.
        assert!(app.question.is_none());

        let result = ask.await.unwrap().unwrap();
        assert_eq!(
            result,
            cupel_agent::types::AgentToolResult::text("The user picked option 2: presets.toml")
        );
    }

    #[test]
    fn up_and_down_stay_within_the_options() {
        let mut app = test_app();
        let mut answer = open_question(&mut app);
        // The highlight starts on option 2, the recommended one and the last.
        for key in [KeyCode::Down, KeyCode::Down, KeyCode::Up, KeyCode::Up] {
            press(&mut app, key);
        }
        press(&mut app, KeyCode::Enter);
        assert_eq!(answer.try_recv(), Ok(Answer::Picked(0)));
    }

    #[test]
    fn question_arrows_change_selection_without_recalling_history() {
        let mut app = test_app();
        app.input.insert_str("old prompt");
        let _ = app.input.submit();
        let _answer = open_question(&mut app);
        type_text(&mut app, "my answer");
        for (key, selected) in [(KeyCode::Up, 0), (KeyCode::Down, 1)] {
            press(&mut app, key);
            assert_eq!(app.input.text(), "my answer");
            assert_eq!(app.question.as_ref().unwrap().selected, selected);
        }
    }

    #[test]
    fn typed_text_is_the_answer() {
        let mut app = test_app();
        let mut answer = open_question(&mut app);
        type_text(&mut app, "env vars");
        press(&mut app, KeyCode::Enter);
        assert_eq!(answer.try_recv(), Ok(Answer::Typed("env vars".to_string())));
        assert!(app.input.is_empty());
        assert!(app.pending_prompt.is_none(), "an answer is no prompt");
    }

    #[test]
    fn modified_enter_answers_a_question_without_steering() {
        for (code, modifiers) in [
            (KeyCode::Enter, KeyModifiers::CONTROL),
            (KeyCode::Char('j'), KeyModifiers::CONTROL),
            (KeyCode::Char('n'), KeyModifiers::CONTROL),
        ] {
            let mut app = test_app();
            let mut answer = open_question(&mut app);
            type_text(&mut app, "neither");
            app.on_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::SHIFT,
            )));
            assert!(app.question.is_some(), "Shift+Enter adds a line");
            type_text(&mut app, "use env vars");
            app.on_terminal_event(Event::Key(KeyEvent::new(code, modifiers)));
            assert_eq!(
                answer.try_recv(),
                Ok(Answer::Typed("neither\nuse env vars".to_string()))
            );
            assert!(app.question.is_none());
            assert!(app.input.is_empty());
            assert!(app.pending_prompt.is_none());
            assert!(app.agent.pending_inputs().is_empty());
        }
    }

    #[test]
    fn question_rows_use_the_active_theme() {
        let mut app = test_app();
        let _answer = open_question(&mut app);
        for theme in crate::theme::example_themes() {
            let lines = question_lines(&app, 100, &theme).lines;
            let style = lines[0].spans[0].style;
            assert_eq!(style.fg, theme.question.fg);
            assert!(style.add_modifier.contains(Modifier::BOLD));
            assert_eq!(lines[2].spans[0].style, theme.popup_row);
            assert_eq!(lines[3].spans[0].style, theme.chrome);
            assert_eq!(lines[5].spans[0].style, theme.popup_selected);
            let mut sessions = crate::sessions::Sessions::new(test_app());
            let _answer = open_question(sessions.active_mut());
            sessions.theme = Arc::clone(&theme);
            let pane_bg = theme.base.bg.or(Some(Color::Reset));
            let unselected = sessions_style_of(&mut sessions, "1. settings.json");
            let selected = sessions_style_of(&mut sessions, "2. presets.toml");
            assert_eq!(unselected.bg, pane_bg, "{}", theme.id);
            assert_eq!(selected.bg, pane_bg, "{}", theme.id);
            assert_eq!(
                unselected.fg,
                theme.popup_row.fg.or(Some(Color::Reset)),
                "{}",
                theme.id
            );
            assert_eq!(
                selected.fg,
                theme.base.fg.or(Some(Color::Reset)),
                "{}",
                theme.id
            );
            if theme.appearance == crate::theme::Appearance::Terminal {
                assert!(selected.add_modifier.contains(Modifier::BOLD));
                assert!(!selected.add_modifier.contains(Modifier::REVERSED));
            } else {
                assert!(
                    selected.add_modifier.contains(Modifier::REVERSED),
                    "{}",
                    theme.id
                );
            }
        }
    }

    #[test]
    fn question_rows_wrap_and_strip_terminal_commands() {
        let mut app = test_app();
        let mut args = presets_question();
        args["question"] = serde_json::json!("\u{1b}[31mWhere should presets live?\u{1b}[0m");
        args["options"][0]["label"] = serde_json::json!("\u{1b}]52;c;payload\u{7}settings.json");
        args["options"][0]["description"] = serde_json::json!("No\tnew file.\nKeep the loader.");
        let (pending, mut answer) = PendingQuestion::new(serde_json::from_value(args).unwrap());
        app.on_question(Some(pending));
        let lines = question_lines(&app, 24, &CUPEL).lines;
        let text = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("settings.json"), "{text}");
        assert!(text.contains("Keep the loader."), "{text}");
        assert!(!text.contains(['\u{1b}', '\u{7}', '\t']));
        assert!(!text.contains("payload"));
        assert!(lines.iter().all(|line| line.width() <= 24));
        for (width, height) in [(1, 1), (10, 6), (20, 10)] {
            draw(&mut app, width, height);
        }
        // Rendering changes no answer data.
        press(&mut app, KeyCode::Enter);
        assert_eq!(answer.try_recv(), Ok(Answer::Picked(1)));
    }

    #[test]
    fn a_question_pane_has_inside_padding_and_outside_gaps() {
        let mut app = test_app();
        let _answer = open_question(&mut app);
        let screen = draw(&mut app, 100, 30);
        let rows: Vec<&str> = screen.lines().collect();
        let top = rows
            .iter()
            .position(|row| row.contains("Decision required"))
            .unwrap();
        let bottom = rows
            .iter()
            .position(|row| row.chars().all(|ch| ch == '─'))
            .unwrap();
        let question = rows
            .iter()
            .position(|row| row.contains("? Where should presets live?"))
            .unwrap();
        assert!(
            rows[..=bottom]
                .iter()
                .all(|row| !row.contains(['│', '┌', '┐', '└', '┘'])),
            "{screen}"
        );
        assert!(rows[top - 1].trim().is_empty(), "{screen}");
        assert!(rows[top + 1].trim().is_empty(), "{screen}");
        assert_eq!(question, top + 2, "{screen}");
        assert!(rows[question].starts_with("  ? "), "{screen}");
        assert!(rows[question + 1].trim().is_empty(), "{screen}");
        assert!(rows[bottom - 1].trim().is_empty(), "{screen}");
        assert!(rows[bottom + 1].trim().is_empty(), "{screen}");
        assert!(rows[bottom + 2].contains("Your answer"), "{screen}");
        assert!(rows[bottom + 3].contains("Test Model"), "{screen}");
        assert!(rows[bottom + 4].starts_with("│ ? "), "{screen}");
    }

    #[test]
    fn answering_removes_the_pane_and_restores_transcript_space() {
        let mut app = test_app();
        let mut answer = open_question(&mut app);
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| render(frame, &mut app, frame.area(), &CUPEL))
            .unwrap();
        let asking_height = app.last_transcript_height;
        press(&mut app, KeyCode::Enter);
        assert_eq!(answer.try_recv(), Ok(Answer::Picked(1)));
        terminal
            .draw(|frame| render(frame, &mut app, frame.area(), &CUPEL))
            .unwrap();
        assert!(app.last_transcript_height > asking_height);
        // Inspect the same terminal's second frame, not a fresh blank buffer.
        let buffer = terminal.backend().buffer();
        let text: String = buffer
            .content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(!text.contains("Decision required"));
        assert!(!text.contains("Your answer"));
        assert!(!text.contains("presets.toml"));
        assert!(question_pane(&app, Rect::new(0, 0, 100, 15), &CUPEL).is_none());
    }

    #[test]
    fn a_capped_question_keeps_the_selected_label_visible_after_resizing() {
        let mut app = test_app();
        let mut args = presets_question();
        args["options"] = serde_json::json!(
            (1..=5)
                .map(|number| {
                    serde_json::json!({
                        "label": format!("choice-{number}"),
                        "description": "A long description. ".repeat(20),
                        "recommended": number == 5
                    })
                })
                .collect::<Vec<_>>()
        );
        let (pending, mut answer) = PendingQuestion::new(serde_json::from_value(args).unwrap());
        app.on_question(Some(pending));
        for (width, height) in [(80, 24), (60, 12), (100, 30)] {
            let screen = draw(&mut app, width, height);
            assert!(screen.contains("› 5. choice-5"), "{screen}");
            assert!(screen.contains(" rows "), "{screen}");
        }
        press(&mut app, KeyCode::Up);
        assert!(draw(&mut app, 80, 24).contains("› 4. choice-4"));
        press(&mut app, KeyCode::Enter);
        assert_eq!(answer.try_recv(), Ok(Answer::Picked(3)));
    }

    #[test]
    fn mutation_details_scroll_without_covering_the_transcript_or_controls() {
        use std::fmt::Write as _;

        use tokio::sync::oneshot::error::TryRecvError;

        let mut app = test_app();
        app.transcript.push(Cell::Answer {
            text: "Earlier context".into(),
        });
        let mut review = String::new();
        for number in 1..=24 {
            writeln!(review, "Argument {number:02}").unwrap();
        }
        review.push_str("END OF REVIEW");

        let (pending, mut answer) = PendingQuestion::mcp(review.clone(), McpReview::ProjectWrite);
        app.on_question(Some(pending));
        press(&mut app, KeyCode::Down);
        let screen = draw(&mut app, 20, 8);
        assert!(screen.contains("Argument 01"), "{screen}");
        assert!(!screen.contains("END OF REVIEW"), "{screen}");
        assert!(screen.contains("› Approve"), "{screen}");
        press(&mut app, KeyCode::Enter);
        assert_eq!(answer.try_recv(), Ok(Answer::Picked(1)));
        assert!(app.question.is_none());
        press(&mut app, KeyCode::Enter);
        assert_eq!(answer.try_recv(), Err(TryRecvError::Closed));

        let (pending, mut answer) = PendingQuestion::mcp(review.clone(), McpReview::OnceOnly);
        app.on_question(Some(pending));
        let screen = draw(&mut app, 80, 24);
        let top = screen.lines().find(|line| line.contains('┌')).unwrap();
        let left = top.chars().position(|ch| ch == '┌').unwrap();
        let right = top.chars().position(|ch| ch == '┐').unwrap();
        let popup_height = screen
            .lines()
            .filter(|line| {
                line.chars()
                    .nth(left)
                    .is_some_and(|ch| matches!(ch, '┌' | '│' | '└'))
            })
            .count();
        assert_eq!((right - left + 1, popup_height), (40, 12), "{screen}");
        assert!(screen.contains("Earlier context"), "{screen}");
        assert!(screen.contains("Argument 01"), "{screen}");
        assert!(!screen.contains("END OF REVIEW"), "{screen}");
        press(&mut app, KeyCode::Down);

        for _ in 0..4 {
            press(&mut app, KeyCode::PageDown);
        }
        let screen = draw(&mut app, 80, 24);
        assert!(screen.contains("Argument 09"), "{screen}");
        assert!(!screen.contains("END OF REVIEW"), "{screen}");

        for expected in ["Argument 17", "END OF REVIEW"] {
            press(&mut app, KeyCode::PageDown);
            let screen = draw(&mut app, 80, 24);
            assert!(screen.contains(expected), "{screen}");
            assert!(screen.contains("Cancel"), "{screen}");
            assert!(screen.contains("› Send this operation once"), "{screen}");
        }
        press(&mut app, KeyCode::PageUp);
        let screen = draw(&mut app, 80, 24);
        assert!(!screen.contains("END OF REVIEW"), "{screen}");
        press(&mut app, KeyCode::Esc);
        assert_eq!(answer.try_recv(), Err(TryRecvError::Closed));

        let (pending, mut answer) = PendingQuestion::mcp(review, McpReview::ProjectWrite);
        app.on_question(Some(pending));
        let screen = draw(&mut app, 20, 8);
        assert!(screen.contains("› Cancel"), "{screen}");
        assert!(screen.contains("Approve"), "{screen}");
        assert!(screen.contains("Always allow"), "{screen}");
        press(&mut app, KeyCode::Enter);
        assert_eq!(answer.try_recv(), Ok(Answer::Picked(0)));
    }

    #[test]
    fn reusable_mcp_approval_requires_the_final_page() {
        use tokio::sync::oneshot::error::TryRecvError;

        for (scope, choice, label) in [
            (McpReview::ProjectWrite, 2, "› Always allow"),
            (McpReview::SessionRead, 2, "› This session"),
            (McpReview::ProjectRead, 3, "› Project"),
        ] {
            let mut app = test_app();
            let (pending, mut answer) =
                PendingQuestion::mcp("Start\nScope\nEnd of review".into(), scope);
            app.on_question(Some(pending));
            for _ in 0..choice {
                press(&mut app, KeyCode::Down);
            }
            let screen = draw(&mut app, 20, 8);
            assert!(screen.contains(label), "{screen}");
            assert!(!screen.contains("End of review"), "{screen}");
            press(&mut app, KeyCode::Enter);
            assert_eq!(answer.try_recv(), Err(TryRecvError::Empty));

            press(&mut app, KeyCode::PageDown);
            draw(&mut app, 20, 8);
            press(&mut app, KeyCode::PageDown);
            let screen = draw(&mut app, 20, 8);
            assert!(screen.contains("End of review"), "{screen}");
            press(&mut app, KeyCode::Enter);
            assert_eq!(answer.try_recv(), Ok(Answer::Picked(choice)));
        }
    }

    #[test]
    fn question_continuations_keep_their_display_column_indent() {
        let mut lines = Vec::new();
        push_question_text(
            &mut lines,
            "日本語の説明です。More words.\nAnother line.",
            "› 1. ",
            "     ",
            20,
            CUPEL.popup_selected,
        );
        assert!(lines.len() > 2);
        assert!(lines[0].to_string().starts_with("› 1. "));
        assert!(
            lines[1..]
                .iter()
                .all(|line| line.to_string().starts_with("     "))
        );
        assert!(lines.iter().all(|line| line.width() <= 20));
    }

    #[test]
    fn a_question_pane_uses_the_active_theme_for_border_and_title() {
        let mut app = test_app();
        let _answer = open_question(&mut app);
        for theme in crate::theme::example_themes() {
            let area = Rect::new(0, 0, 100, 15);
            let pane = question_pane(&app, area, &theme).unwrap();
            assert!(pane.height <= area.height);
            let mut terminal = Terminal::new(TestBackend::new(100, 15)).unwrap();
            terminal
                .draw(|frame| render_question(frame, pane, area, &theme))
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(
                buffer[(99, 0)].fg,
                theme.pane_border.fg.unwrap_or(Color::Reset)
            );
            assert_eq!(buffer[(2, 0)].fg, theme.question.fg.unwrap_or(Color::Reset));
            assert!(buffer[(2, 0)].modifier.contains(Modifier::BOLD));
        }
    }

    #[test]
    fn a_question_pane_degrades_without_panicking_in_tiny_areas() {
        let mut app = test_app();
        let _answer = open_question(&mut app);
        for (width, height) in [(1, 1), (2, 2), (10, 6), (20, 10)] {
            draw(&mut app, width, height);
        }
        let area = Rect::new(0, 0, 8, 2);
        let pane = question_pane(&app, area, &CUPEL).unwrap();
        assert_eq!(
            pane.block.inner(area),
            area,
            "no border or title consumes the body"
        );
        assert!(question_pane(&app, Rect::default(), &CUPEL).is_none());
    }

    #[tokio::test]
    async fn esc_aborts_the_run_and_takes_the_question_away() {
        use tokio::sync::oneshot::error::TryRecvError;
        let mut app = test_app();
        app.start_run("plan the presets");
        let mut answer = open_question(&mut app);
        press(&mut app, KeyCode::Esc);
        assert!(app.question.is_none());
        assert_eq!(answer.try_recv(), Err(TryRecvError::Closed));
        while app.is_running() {
            let event = app.next_event().await;
            app.on_event(event).await;
        }
    }

    #[tokio::test]
    async fn a_finished_run_closes_its_question() {
        let mut app = test_app();
        let _answer = open_question(&mut app);
        // The event stream closed without an AgentEnd.
        app.on_agent_event(None).await;
        assert!(app.question.is_none());
    }

    #[tokio::test]
    async fn a_closed_question_channel_stops_waking_the_loop() {
        let mut app = test_app();
        let (tool, questions) = AskUserTool::new();
        app.questions = Some(questions);
        drop(tool);
        let event = app.next_event().await;
        app.on_event(event).await;
        assert!(app.questions.is_none());
    }

    #[tokio::test]
    async fn reloaded_sessions_listen_for_questions() {
        use crate::app::ReloadTarget;
        for (name, target) in [
            ("current", ReloadTarget::Current),
            ("new", ReloadTarget::New),
        ] {
            let root = std::env::temp_dir().join(format!("cupel-ui-reload-questions-{name}"));
            let _ = std::fs::remove_dir_all(&root);
            let app = test_app_with_home(&root, "cupel-current");
            let app = app.hot_reload(target).await;
            assert!(app.questions.is_some(), "{name}");
        }
    }

    #[test]
    fn long_session_scrolling_and_typing_reuse_the_cached_transcript_lines() {
        let mut app = test_app();
        for turn in 0..120 {
            app.transcript.push(Cell::User {
                text: format!("Question {turn} about `module_{turn}`"),
            });
            app.transcript.push(Cell::Thinking {
                text: format!("**Turn {turn}**\nChecking **bold** details and `code`."),
                collapsed: false,
            });
            app.transcript.push(Cell::Answer {
                text: format!(
                    "Answer {turn}\n\n```rust\nfn turn_{turn}() -> usize {{ {turn} }}\n```"
                ),
            });
        }

        let _ = draw(&mut app, 100, 28);
        let cached_ptr = app.last_transcript_lines.as_ptr();
        let cached_len = app.last_transcript_lines.len();
        assert!(cached_len > 500);

        for _ in 0..10 {
            app.on_terminal_event(Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            }));
            let _ = draw(&mut app, 100, 28);
            assert_eq!(
                app.last_transcript_lines.as_ptr(),
                cached_ptr,
                "scrolling must reuse the cached transcript buffer without rebuilding"
            );
        }
        assert_eq!(app.scroll_from_bottom, 30);

        for ch in "follow up prompt".chars() {
            app.on_terminal_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
            let screen = draw(&mut app, 100, 28);
            assert_eq!(
                app.last_transcript_lines.as_ptr(),
                cached_ptr,
                "typing must reuse the cached transcript buffer without rebuilding"
            );
            assert!(screen.contains(&ch.to_string()));
        }
        assert_eq!(app.input.text(), "follow up prompt");
        assert_eq!(app.last_transcript_lines.len(), cached_len);
    }
}
