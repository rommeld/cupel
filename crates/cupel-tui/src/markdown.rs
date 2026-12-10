//! Markdown rendering for conversation text, a hand rolled subset on
//! ratatui's primitives (Span → Line), no parser crate.
//!
//! ratatui ships no markdown widget its docs model text as Span/
//! Line/Style and leave the translation to the app. Ecosystem
//! renderers exist, but LLM output uses small, regular slice of
//! markdown.
//!
//! Styling model, every accent is a patch onto the cell's base style
//! (patch set fields win, unset fields inherit), so plain text
//! renders byte identical to the pre markdown path. Under CUPEL an Answer
//! cell keeps its magenta identity under bold/italic, palette themes give
//! headings, bold, and italic their own colors, like Zed's editor.
//! Streaming, to_lines re renders every frame, so a not yet closed `**`
//! or ``` simply styles the rest of the line/cell until the closing
//! delimiter arrives the next delta self corrects it.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

use crate::terminal_text::sanitize;
use crate::theme::Theme;
use crate::transcript;

enum RenderMode {
    Markdown,
    UserPrompt,
}

/// Render markdown into wrapped, styled lines for one transcript cell. `base` is the
/// cell's identity style (`task`, `assistant`, `answer`), and `theme` supplies the
/// markdown accents.
#[must_use]
pub fn render(text: &str, width: usize, base: Style, theme: &Theme) -> Vec<Line<'static>> {
    render_with_mode(text, width, base, theme, RenderMode::Markdown)
}

pub(crate) fn render_user_request(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    render_with_mode(text, width, theme.task, theme, RenderMode::UserPrompt)
}

fn render_with_mode(
    text: &str,
    width: usize,
    base: Style,
    theme: &Theme,
    mode: RenderMode,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let text = sanitize(text);
    let lines: Vec<&str> = text.split('\n').collect();
    let mut code_fence = None;
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim_start();
        if let Some((opening_index, opening_length)) = code_fence {
            // A closing fence has no info string and must be at least as
            // long as its opener. Other backtick lines remain literal code.
            if backtick_fence(trimmed)
                .is_some_and(|(length, rest)| length >= opening_length && rest.trim().is_empty())
            {
                for line in &lines[opening_index + 1..i] {
                    push_code_line(&mut out, line, width, theme);
                }
                code_fence = None;
            }
            i += 1;
            continue;
        }
        if let Some((length, info)) = backtick_fence(trimmed)
            && !info.contains('`')
        {
            // The optional language tag is accepted but not highlighted.
            code_fence = Some((i, length));
            i += 1;
            continue;
        }
        if matches!(mode, RenderMode::UserPrompt) {
            push_prompt_line(&mut out, lines[i], width, theme);
            i += 1;
            continue;
        }
        // Tables need lookahead (a pipe row is only a table when the next
        // line is a separator row), so they are handled here where the
        // slice is available everything else is per line.
        if trimmed.starts_with('|')
            && is_table_separator(lines.get(i + 1).copied().unwrap_or("default"))
        {
            i += render_table(&mut out, &lines[i..], width, base, theme);
            continue;
        }
        render_block_line(&mut out, lines[i], width, base, theme);
        i += 1;
    }
    if let Some((opening_index, _)) = code_fence {
        match mode {
            RenderMode::Markdown => {
                for line in &lines[opening_index + 1..] {
                    push_code_line(&mut out, line, width, theme);
                }
            }
            RenderMode::UserPrompt => {
                for line in &lines[opening_index..] {
                    push_plain_line(&mut out, line, width, base);
                }
            }
        }
    }
    if out.is_empty() {
        out.push(Line::default());
    }
    out
}

fn push_plain_line(out: &mut Vec<Line<'static>>, line: &str, width: usize, style: Style) {
    let chunks = transcript::wrap_line(line, width);
    out.extend(chunks.into_iter().map(|chunk| Line::styled(chunk, style)));
}

/// Submitted prose stays literal except for complete single-backtick code spans.
fn push_prompt_line(out: &mut Vec<Line<'static>>, line: &str, width: usize, theme: &Theme) {
    let mut segments = Vec::new();
    let mut plain_start = 0;
    let mut opener = None;
    for (tick, _) in line.match_indices('`') {
        let before = &line[..tick];
        if before.ends_with('`') || line[tick + 1..].starts_with('`') {
            continue;
        }
        if let Some(start) = opener.take() {
            segments.push((line[plain_start..start].to_owned(), theme.task));
            segments.push((
                line[start + 1..tick].to_owned(),
                theme.task.patch(theme.md_code),
            ));
            plain_start = tick + 1;
        } else if before
            .bytes()
            .rev()
            .take_while(|&b| b == b'\\')
            .count()
            .is_multiple_of(2)
        {
            opener = Some(tick);
        }
    }
    if segments.is_empty() {
        push_plain_line(out, line, width, theme.task);
    } else {
        segments.push((line[plain_start..].to_owned(), theme.task));
        push_wrapped_spans(out, segments, width, None, 0);
    }
}

/// Split a backtick fence into its length and optional trailing text.
fn backtick_fence(line: &str) -> Option<(usize, &str)> {
    let length = line.bytes().take_while(|byte| *byte == b'`').count();
    (length >= 3).then(|| (length, &line[length..]))
}

/// The effective style for the current flag state computed at flush
/// time, so nested emphasis composes via path stacking.
fn inline_style(base: Style, bold: bool, italic: bool, strike: bool, theme: &Theme) -> Style {
    let mut style = base;
    if bold {
        style = style.patch(theme.md_bold);
    }
    if italic {
        style = style.patch(theme.md_italic);
    }
    if strike {
        style = style.patch(theme.md_strike);
    }
    style
}

/// Close the pending run of plain characters into a segment.
fn flush(segements: &mut Vec<(String, Style)>, current: &mut String, style: Style) {
    if !current.is_empty() {
        segements.push((core::mem::take(current), style));
    }
}

/// Split one line of markdown into styled segments. Delimiters toggle
/// flags, the text between two flushes shares one style. Unclosed
/// delimiters style the rest of the line correct for streaming, where
/// the closing half may simply not have arrived yet.
fn inline_spans(text: &str, base: Style, theme: &Theme) -> Vec<(String, Style)> {
    let chars: Vec<char> = text.chars().collect();
    let mut segments: Vec<(String, Style)> = Vec::new();
    let mut current = String::new();
    let (mut bold, mut italic, mut strike, mut code) = (false, false, false, false);
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        // Inside inline code nothing is special except the closing tick.
        if code {
            if c == '`' {
                flush(&mut segments, &mut current, base.patch(theme.md_code));
                code = false;
            } else {
                current.push(c);
            }
            i += 1;
            continue;
        }
        let style = inline_style(base, bold, italic, strike, theme);
        match c {
            // Backslash escapes the next punctuation char.
            '\\' if chars.get(i + 1).is_some_and(char::is_ascii_punctuation) => {
                current.push(chars[i + 1]);
                i += 2;
            }
            '`' => {
                flush(&mut segments, &mut current, style);
                code = true;
                i += 1;
            }
            '~' if chars.get(i + 1) == Some(&'~') => {
                flush(&mut segments, &mut current, style);
                strike = !strike;
                i += 2;
            }
            '*' | '_' => {
                if chars.get(i + 1) == Some(&c) {
                    flush(&mut segments, &mut current, style);
                    bold = !bold;
                    i += 2;
                } else {
                    // Underscores never toggle inside a word (CommonMark's
                    // intraword rule) snake_style stays literal
                    let intraword = c == '_'
                        && i > 0
                        && chars[i - 1].is_alphanumeric()
                        && chars.get(i + 1).is_some_and(|n| n.is_alphanumeric());
                    if intraword {
                        current.push(c);
                        i += 1;
                        continue;
                    }
                    // Simplified flanking rule, a single marker opens only
                    // before a non space and closes only after one so
                    // "a*b" and snake_case stay literal.
                    let can_open = chars.get(i + 1).is_some_and(|n| !n.is_whitespace());
                    let can_close = i > 0 && !chars[i - 1].is_whitespace();
                    if (!italic && can_open) || (italic && can_close) {
                        flush(&mut segments, &mut current, style);
                        italic = !italic;
                    } else {
                        current.push(c);
                    }
                    i += 1;
                }
            }
            '[' => match parse_link(&chars[i..]) {
                Some((label, url, consumed)) => {
                    flush(&mut segments, &mut current, style);
                    segments.push((label.clone(), base.patch(theme.md_link)));
                    if !url.is_empty() && url != label {
                        segments.push((format!(" ({url})"), base.patch(theme.md_link_url)));
                    }
                    i += consumed;
                }
                None => {
                    current.push(c);
                    i += 1;
                }
            },
            _ => {
                current.push(c);
                i += 1;
            }
        }
    }
    // An unclosed code span keeps the code style see the module doc.
    let final_style = if code {
        base.patch(theme.md_code)
    } else {
        inline_style(base, bold, italic, strike, theme)
    };
    flush(&mut segments, &mut current, final_style);
    if segments.is_empty() {
        segments.push((String::new(), base));
    }
    segments
}

/// `[label(url)]`starting at `chars[0] == '['`. Returns (label, url,
/// consumed chars). Subset rules, no nesting, no escaped brackets, the
/// label renders literally (no emphasis inside linke).
fn parse_link(chars: &[char]) -> Option<(String, String, usize)> {
    let close = chars.iter().position(|c| *c == ']')?;
    if chars.get(close + 1) != Some(&'(') {
        return None;
    }
    let end = chars[close + 2..].iter().position(|c| *c == ')')? + close + 2;
    let label: String = chars[1..close].iter().collect();
    let url: String = chars[close + 2..end].iter().collect();
    Some((label, url, end + 1))
}

/// Word wrap styled segments to `width`columns and append the lines.
/// `first_prefix`(a bullet, a quote bar) leas the first line, wrapped
/// continuation lines get `cont_indent`spaces of hanging indent. Same
/// algorithm as warp_line, lifted onto styled characters.
fn push_wrapped_spans(
    out: &mut Vec<Line<'static>>,
    segements: Vec<(String, Style)>,
    width: usize,
    first_prefix: Option<(String, Style)>,
    cont_indent: usize,
) {
    // 1) Flatten to (char, style), the unit that survives both style
    // boundaries and word boundaries.
    let flat: Vec<(char, Style)> = segements
        .iter()
        .flat_map(|(text, style)| text.chars().map(move |c| (c, *style)))
        .collect();

    // 2) Word own their trailing spaces (split_keeping_spaces' rule),
    // a word ends where a space run meets the next non space.
    let mut words: Vec<&[(char, Style)]> = Vec::new();
    let mut start = 0;
    let mut in_space = false;
    for (idx, (c, _)) in flat.iter().enumerate() {
        if *c == ' ' {
            in_space = true;
        } else if in_space {
            words.push(&flat[start..idx]);
            start = idx;
            in_space = false;
        }
    }
    words.push(&flat[start..]);

    // 3) Greedy fill, exactly like wrap_line the only new twist is the
    // prefix on line one and the hanging indent afterwards.
    let prefix_width = first_prefix
        .as_ref()
        .map(|(text, _)| display_width(text))
        .unwrap_or(0);
    let mut line: Vec<(char, Style)> = Vec::new();
    let mut line_width = prefix_width;
    let mut first = true;
    let emit = |line: &mut Vec<(char, Style)>, first: &mut bool, out: &mut Vec<Line<'static>>| {
        let mut spans: Vec<Span<'static>> = Vec::new();
        if *first {
            if let Some((text, style)) = &first_prefix {
                spans.push(Span::styled(text.clone(), *style));
            }
            *first = false;
        } else if cont_indent > 0 {
            spans.push(Span::raw(" ".repeat(cont_indent)));
        }
        spans.extend(group_runs(line));
        line.clear();
        out.push(Line::from(spans));
    };

    for word in words {
        let word_width: usize = word.iter().map(|(c, _)| c.width().unwrap_or(0)).sum();
        if line_width + word_width <= width {
            line.extend_from_slice(word);
            line_width += word_width;
            continue;
        }
        if !line.is_empty() || (first && prefix_width > 0) {
            emit(&mut line, &mut first, out);
            line_width = cont_indent;
        }
        if word_width > width.saturating_sub(cont_indent) {
            // Hard split on over long word (URLs, long identifiers).
            for (c, style) in word {
                let w = c.width().unwrap_or(0);
                if line_width + w > width && !line.is_empty() {
                    emit(&mut line, &mut first, out);
                    line_width = cont_indent;
                }
                line.push((*c, *style));
                line_width += w;
            }
        } else {
            line.extend_from_slice(word);
            line_width += word_width;
        }
    }
    emit(&mut line, &mut first, out);
}

/// Group consecutive same style chars back into spans the inverse of
/// the flatten in step 1, done last so wrapping never has to think about
/// span boundaries.
fn group_runs(chars: &[(char, Style)]) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut run_style: Option<Style> = None;
    for (c, style) in chars {
        if run_style != Some(*style) {
            if let Some(style) = run_style
                && !run.is_empty()
            {
                spans.push(Span::styled(core::mem::take(&mut run), style));
            }
            run_style = Some(*style);
        }
        run.push(*c);
    }
    if let Some(style) = run_style
        && !run.is_empty()
    {
        spans.push(Span::styled(run, style));
    }
    spans
}

/// Display columns of a string (CJK aware) the same math wrap_line uses.
fn display_width(text: &str) -> usize {
    text.chars().map(|c| c.width().unwrap_or(0)).sum()
}

fn render_block_line(
    out: &mut Vec<Line<'static>>,
    line: &str,
    width: usize,
    base: Style,
    theme: &Theme,
) {
    let trimmed = line.trim_start();
    let indent = line.len() - trimmed.len();

    if line.trim().is_empty() {
        out.push(Line::default());
        return;
    }

    // ATX headings, 1 6 hashes plus a space (CommonMark requires the
    // space, which keeps "#hashtag" literal). The hashes are chrome and
    // are dropped, depth maps to empasis (underline fades at H3+).
    let hashes = trimmed.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
        // H3 H6 keep the heading style but drop the underline.
        let heading = if hashes <= 2 {
            base.patch(theme.md_heading)
        } else {
            base.patch(theme.md_heading)
                .remove_modifier(Modifier::UNDERLINED)
        };
        push_wrapped_spans(
            out,
            inline_spans(trimmed[hashes + 1..].trim_start(), heading, theme),
            width,
            None,
            0,
        );
        return;
    }

    // Horizontal rule, three or more of the same marker char, alone.
    let rule_char = trimmed.chars().next().unwrap_or(' ');
    if matches!(rule_char, '-' | '*' | '_')
        && trimmed.len() >= 3
        && trimmed.chars().all(|c| c == rule_char)
    {
        out.push(Line::from(Span::styled(
            "─".repeat(width),
            base.patch(theme.md_rule),
        )));
        return;
    }

    // Blockqoute, one level (nested '>' collapse into it) a receded
    // bar prefixed run, inline markup still active inside.
    if let Some(rest) = trimmed.strip_prefix('>') {
        let quote = base.patch(theme.md_quote);
        let content = rest.trim_start_matches('>').trim_start();
        push_wrapped_spans(
            out,
            inline_spans(content, quote, theme),
            width,
            Some(("▌ ".to_string(), quote)),
            2,
        );
        return;
    }

    // List items, bullet or "N." marker, nesting via 2 space indent.
    if let Some((marker, rest)) = split_list_marker(trimmed) {
        let level = (indent / 2).min(4);
        let prefix = format!("{}{marker} ", "  ".repeat(level));
        let hang = display_width(&prefix);
        push_wrapped_spans(
            out,
            inline_spans(rest, base, theme),
            width,
            Some((prefix, base.patch(theme.md_bullet))),
            hang,
        );
        return;
    }

    push_wrapped_spans(out, inline_spans(line, base, theme), width, None, 0);
}

/// " "/"* "/"+ " → a bullet, "12. " → the number. None = not a list.
fn split_list_marker(text: &str) -> Option<(String, &str)> {
    for bullet in ["- ", "* ", "+ "] {
        if let Some(rest) = text.strip_prefix(bullet) {
            return Some(("•".to_string(), rest));
        }
    }
    let digits = text.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && digits <= 3 && text[digits..].starts_with(". ") {
        return Some((text[..=digits].to_string(), &text[digits + 2..]));
    }
    None
}

/// One line inside a fenced block, monospace is inherent in a terminal,
/// so the "code look" is a full width panel every wrapped chunk is
/// padded to the terminal width so the background forms one surface
/// (a bg colors only the cells under its own characters).
fn push_code_line(out: &mut Vec<Line<'static>>, line: &str, width: usize, theme: &Theme) {
    // Deliberately not the cell's base style, code is code, in every
    // cell. Terminal default fg on the indexed panel tint.
    let style = theme.md_code_block;
    if width == 0 {
        out.push(Line::from(Span::styled(String::new(), style)));
        return;
    }
    // Drop padding in tiny panes so a double-width character can still fit.
    let padding = usize::from(width >= 4);
    let budget = width - 2 * padding;
    let emit = |out: &mut Vec<Line<'static>>, chunk: String, columns: usize| {
        out.push(Line::from(Span::styled(
            format!(
                "{}{chunk}{}",
                " ".repeat(padding),
                " ".repeat(width - padding - columns)
            ),
            style,
        )));
    };
    // Wrap by display columns, not words: every source space belongs to
    // the code, including indentation and whitespace at wrap boundaries.
    let mut chunk = String::new();
    let mut columns = 0;
    for c in line.chars() {
        let char_width = c.width().unwrap_or(0);
        // A two-column glyph cannot be displayed in a one-column pane.
        let (c, char_width) = if char_width > budget {
            ('�', 1)
        } else {
            (c, char_width)
        };
        if columns + char_width > budget {
            emit(out, core::mem::take(&mut chunk), columns);
            columns = 0;
        }
        chunk.push(c);
        columns += char_width;
    }
    emit(out, chunk, columns);
}

/// A separator row, pipes, dashes, colons, spaces and at least one dash.
fn is_table_separator(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('|') && t.contains('-') && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

/// Cells of one pipe row, outer pipes are chrome, inner pipes split.
/// (Escaped \| is outside the subset noted in the module doc.)
fn split_cless(row: &str) -> Vec<String> {
    let t = row.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    t.split('|').map(|cell| cell.trim().to_string()).collect()
}

/// Render the table starting at lines[0] (header row, lines[1] is the
/// separator). Returns how many source lines were consumed, so the
/// caller's cursor can jump past the whole block.
fn render_table(
    out: &mut Vec<Line<'static>>,
    lines: &[&str],
    width: usize,
    base: Style,
    theme: &Theme,
) -> usize {
    let mut rows: Vec<Vec<Vec<(String, Style)>>> = Vec::new();
    let mut consumed = 0;
    for (idx, line) in lines.iter().enumerate() {
        if !line.trim().starts_with('|') {
            break;
        }
        consumed = idx + 1;
        if idx == 1 {
            continue;
        }
        let cell_base = if idx == 0 {
            base.patch(theme.md_table_header)
        } else {
            base
        };
        rows.push(
            split_cless(line)
                .iter()
                .map(|cell| inline_spans(cell, cell_base, theme))
                .collect(),
        );
    }
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    if columns == 0 {
        return consumed.max(1);
    }
    let mut widths = vec![1_usize; columns];
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(segments_width(cell));
        }
    }

    if width == 0 {
        out.push(Line::default());
        return consumed.max(1);
    }

    // Keep up to five columns of text per cell before switching to labeled
    // records. Short cells need only their natural width. The fallback also
    // handles panes too narrow for the separators alone.
    let joints = 3 * (columns - 1);
    let minimum: usize = widths.iter().map(|width| (*width).min(5)).sum();
    if minimum + joints > width {
        push_stacked_table(out, &rows, columns, width, base, theme);
        return consumed.max(1);
    }
    // Bound the work for very long cells, then balance the widest columns.
    for col_width in &mut widths {
        *col_width = (*col_width).min(width - joints);
    }
    let mut total: usize = widths.iter().sum::<usize>() + joints;
    while total > width {
        let widest = (0..columns).max_by_key(|i| widths[*i]).unwrap_or(0);
        widths[widest] -= 1;
        total -= 1;
    }

    let rule = Line::from(Span::styled(
        widths
            .iter()
            .map(|w| "─".repeat(*w))
            .collect::<Vec<_>>()
            .join("─┼─"),
        base.patch(theme.md_rule),
    ));
    let mut previous_height = 1;
    for (idx, row) in rows.iter().enumerate() {
        let lines = table_row_lines(row, &widths, base.patch(theme.md_rule));
        let height = lines.len();
        // Separate multiline body rows so continuations cannot be mistaken
        // for new records. Compact single-line rows stay compact.
        if idx > 1 && (previous_height > 1 || height > 1) {
            out.push(rule.clone());
        }
        out.extend(lines);
        if idx == 0 {
            // Place the underline after every wrapped header line.
            out.push(rule.clone());
        }
        previous_height = height;
    }
    consumed.max(1)
}

fn segments_width(segments: &[(String, Style)]) -> usize {
    segments.iter().map(|(text, _)| display_width(text)).sum()
}

/// Wrap without discarding cell content or inline styles. As in code panels,
/// replace a glyph that cannot fit even on its own in a one-column pane.
fn wrap_table_cell(segments: &[(String, Style)], width: usize) -> Vec<Line<'static>> {
    if width == 0 {
        return vec![Line::default()];
    }
    let segments = segments
        .iter()
        .map(|(text, style)| {
            let text = text
                .chars()
                .map(|c| {
                    if c.width().unwrap_or(0) > width {
                        '�'
                    } else {
                        c
                    }
                })
                .collect();
            (text, *style)
        })
        .collect();
    let mut lines = Vec::new();
    push_wrapped_spans(&mut lines, segments, width, None, 0);
    lines
}

/// A logical row occupies as many physical rows as its tallest wrapped cell.
/// Pad every physical row so separators stay aligned, including ragged rows.
fn table_row_lines(
    row: &[Vec<(String, Style)>],
    widths: &[usize],
    rule: Style,
) -> Vec<Line<'static>> {
    let cells: Vec<_> = widths
        .iter()
        .enumerate()
        .map(|(i, width)| wrap_table_cell(row.get(i).map_or(&[], Vec::as_slice), *width))
        .collect();
    let height = cells.iter().map(Vec::len).max().unwrap_or(1);
    let mut lines = Vec::new();
    for y in 0..height {
        let mut spans = Vec::new();
        for (i, width) in widths.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled(" │ ", rule));
            }
            let line = cells[i].get(y);
            if let Some(line) = line {
                spans.extend(line.spans.iter().cloned());
            }
            let used = line.map_or(0, Line::width);
            spans.push(Span::raw(" ".repeat(width.saturating_sub(used))));
        }
        lines.push(Line::from(spans));
    }
    lines
}

/// Narrow tables become labeled records; blank lines separate source rows.
fn push_stacked_table(
    out: &mut Vec<Line<'static>>,
    rows: &[Vec<Vec<(String, Style)>>],
    columns: usize,
    width: usize,
    base: Style,
    theme: &Theme,
) {
    let Some((header, records)) = rows.split_first() else {
        return;
    };
    // A streaming table may have its header but no data rows yet.
    if records.is_empty() {
        for cell in header {
            out.extend(wrap_table_cell(cell, width));
        }
        return;
    }
    for (index, row) in records.iter().enumerate() {
        if index > 0 {
            out.push(Line::default());
        }
        for i in 0..columns {
            let mut segments = header
                .get(i)
                .filter(|cell| segments_width(cell) > 0)
                .cloned()
                .unwrap_or_else(|| {
                    vec![(
                        format!("Column {}", i + 1),
                        base.patch(theme.md_table_header),
                    )]
                });
            segments.push((": ".to_string(), base));
            if let Some(cell) = row.get(i) {
                segments.extend(cell.iter().cloned());
            }
            out.extend(wrap_table_cell(&segments, width));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::CUPEL;
    use ratatui::style::{Color, Modifier};

    fn flat_text(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    /// The style of the span containing `needle` panics when absent.
    fn style_of(lines: &[Line<'_>], needle: &str) -> Style {
        lines
            .iter()
            .flat_map(|l| &l.spans)
            .find(|s| s.content.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} not rendered"))
            .style
    }

    #[test]
    fn plain_text_renders_exactly_like_before() {
        // The invariant, no markdown syntax = one span, base style,
        // identical wrapping the renderer is a strict superset.
        let base = Style::new().fg(Color::Magenta);
        let lines = render("hello brave new world", 11, base, &CUPEL);
        assert_eq!(flat_text(&lines), ["hello ", "brave new ", "world"]);
        for line in &lines {
            assert_eq!(line.spans.len(), 1);
            assert_eq!(line.spans[0].style, base);
        }
    }

    #[test]
    fn a_long_first_word_wraps_without_an_empty_leading_line() {
        let lines = render("**日本語日本語**", 8, Style::new(), &CUPEL);
        assert_eq!(flat_text(&lines), ["日本語日", "本語"]);
        assert!(lines.iter().all(|line| line.width() <= 8));
        for line in &lines {
            assert!(line.spans[0].style.add_modifier.contains(Modifier::BOLD));
        }
    }

    #[test]
    fn inline_emphasis_patches_the_base_style() {
        let base = Style::new().fg(Color::Magenta);
        let lines = render(
            "a **bold** and *italic* and `code` and ~~gone~~",
            80,
            base,
            &CUPEL,
        );
        let bold = style_of(&lines, "bold");
        assert!(bold.add_modifier.contains(Modifier::BOLD));
        assert_eq!(bold.fg, Some(Color::Magenta), "patch keeps the cell color");
        assert!(
            style_of(&lines, "italic")
                .add_modifier
                .contains(Modifier::ITALIC)
        );
        assert_eq!(style_of(&lines, "code").fg, Some(Color::Cyan));
        assert!(
            style_of(&lines, "gone")
                .add_modifier
                .contains(Modifier::CROSSED_OUT)
        );
        // The delimiters themselves are consumed.
        assert!(!flat_text(&lines).concat().contains("**"));
    }

    #[test]
    fn literals_survive_the_simplified_rules() {
        let text = flat_text(&render(
            r"2 * 3 = 6, snake_case_name, \*literal\*",
            80,
            Style::new(),
            &CUPEL,
        ))
        .concat();
        assert!(text.contains("2 * 3 = 6"), "{text}");
        assert!(text.contains("snake_case_name"), "{text}");
        assert!(text.contains("*literal*"), "{text}");
    }

    #[test]
    fn brackets_remain_literal_when_link_parsing_fails() {
        for input in [
            "a[0] - [ ] todo",
            "a[0] - [\u{a0}]\u{a0}todo",
            "[unfinished",
            "[label](unfinished",
        ] {
            let text = flat_text(&render(input, 80, Style::new(), &CUPEL)).concat();
            assert_eq!(text, input);
        }
        let lines = render("- [ ] todo\n- [x] done", 80, Style::new(), &CUPEL);
        assert_eq!(flat_text(&lines), ["• [ ] todo", "• [x] done"]);
    }

    #[test]
    fn links_show_label_and_divergent_url() {
        let lines = render(
            "[docs](https://ratatui.rs) and [src/main.rs](src/main.rs)",
            80,
            Style::new(),
            &CUPEL,
        );
        let text = flat_text(&lines).concat();
        assert!(text.contains("docs (https://ratatui.rs)"), "{text}");
        assert!(
            style_of(&lines, "docs")
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        // Same label and target, no noisy duplicate.
        assert!(!text.contains("src/main.rs (src/main.rs)"), "{text}");
    }

    #[test]
    fn a_word_crossing_a_style_boundary_never_splits() {
        // "**bo**ld" is one word of two styled halves, at width 6 it must
        // wrap as a unit, not break between "bo" and "ld".
        let lines = render("xxxx **bo**ld", 6, Style::new(), &CUPEL);
        let text = flat_text(&lines);
        assert_eq!(text, ["xxxx ", "bold"], "{text:?}");
    }

    #[test]
    fn unclosed_streaming_delimiters_style_the_tail() {
        // Mid stream a closing ** may not have arrived yet the tail
        // renders bold and self corrects on the next delta.
        let lines = render("a **stream", 80, Style::new(), &CUPEL);
        assert!(
            style_of(&lines, "stream")
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn palette_themes_color_headings_emphasis_and_links() {
        let nightfox = crate::theme::find(&crate::theme::example_themes(), "nightfox").unwrap();
        let lines = render(
            "# Top\n### Sub\n**bold** *italic* [docs](https://ratatui.rs)",
            80,
            nightfox.answer,
            &nightfox,
        );
        let top = style_of(&lines, "Top");
        assert_eq!(top.fg, nightfox.md_heading.fg);
        assert!(top.add_modifier.contains(Modifier::UNDERLINED));
        // H3, the heading color and bold, without the underline.
        let sub = style_of(&lines, "Sub");
        assert_eq!(sub.fg, nightfox.md_heading.fg);
        assert!(sub.add_modifier.contains(Modifier::BOLD));
        assert!(!sub.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(style_of(&lines, "bold").fg, nightfox.md_bold.fg);
        assert_eq!(style_of(&lines, "italic").fg, nightfox.md_italic.fg);
        assert_eq!(style_of(&lines, "docs").fg, nightfox.md_link.fg);
    }

    #[test]
    fn headings_drop_hashes_and_fade_by_depth() {
        let lines = render("# Top\n### Sub\n#nohashtag", 80, Style::new(), &CUPEL);
        let text = flat_text(&lines);
        assert_eq!(text[0], "Top");
        assert!(
            style_of(&lines, "Top")
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        assert!(
            style_of(&lines, "Sub")
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert!(
            !style_of(&lines, "Sub")
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        assert!(text.concat().contains("#nohashtag"), "no space = literal");
    }

    #[test]
    fn lists_hang_their_wrapped_lines() {
        let lines = render(
            "- a rather long list item that wraps",
            20,
            Style::new(),
            &CUPEL,
        );
        let text = flat_text(&lines);
        assert!(text[0].starts_with("• a rather"), "{text:?}");
        assert!(text[1].starts_with("  "), "continuation hangs: {text:?}");
        // Nested + ordered markers survive.
        let text = flat_text(&render("  - nested\n2. second", 80, Style::new(), &CUPEL));
        assert_eq!(text, ["  • nested", "2. second"]);
    }

    #[test]
    fn quotes_and_rules_render_as_chrome() {
        let lines = render("> wise words\n---", 10, Style::new(), &CUPEL);
        let text = flat_text(&lines);
        assert!(text[0].starts_with("▌ wise"), "{text:?}");
        assert!(
            style_of(&lines, "wise")
                .add_modifier
                .contains(Modifier::DIM)
        );
        assert_eq!(text.last().unwrap(), &"─".repeat(10));
    }

    #[test]
    fn code_panels_cover_the_full_width() {
        let lines = render(
            "```rust\nfn main() {}\nlet x = 1;\n```",
            24,
            Style::new(),
            &CUPEL,
        );
        let text = flat_text(&lines);
        assert_eq!(
            text,
            [" fn main() {}           ", " let x = 1;             "]
        );
        for line in &lines {
            assert_eq!(line.spans[0].style.bg, Some(Color::Indexed(235)));
            assert_eq!(display_width(&flat_text(std::slice::from_ref(line))[0]), 24);
        }
    }

    #[test]
    fn an_unclosed_fence_streams_as_code() {
        // The closing ``` has not arrived yet, everything after the fence
        // renders as code until it does.
        let lines = render("text\n```\nstill code", 20, Style::new(), &CUPEL);
        assert_eq!(style_of(&lines, "still code").bg, Some(Color::Indexed(235)));
    }

    #[test]
    fn closing_fences_require_a_matching_length_and_no_info_string() {
        let source = "````rust\n```\n```rust\n`````not a closer\n  ```` \n**prose**";
        let lines = render(source, 24, Style::new(), &CUPEL);
        assert_eq!(
            flat_text(&lines)
                .iter()
                .map(|line| line.trim())
                .collect::<Vec<_>>(),
            ["```", "```rust", "`````not a closer", "prose"]
        );
        for line in &lines[..3] {
            assert_eq!(line.spans[0].style, CUPEL.md_code_block);
        }
        assert!(
            style_of(&lines, "prose")
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn multiple_code_blocks_leave_intervening_prose_as_markdown() {
        let lines = render(
            "before\n```rust\nfirst\n```\n**between**\n  ```text\nsecond\n````\nafter",
            24,
            Style::new(),
            &CUPEL,
        );
        assert_eq!(
            flat_text(&lines)
                .iter()
                .map(|line| line.trim())
                .collect::<Vec<_>>(),
            ["before", "first", "between", "second", "after"]
        );
        for word in ["first", "second"] {
            assert_eq!(style_of(&lines, word), CUPEL.md_code_block);
        }
        assert!(
            style_of(&lines, "between")
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(style_of(&lines, "after"), Style::new());
    }

    #[test]
    fn code_keeps_blank_lines_indentation_and_literal_markdown() {
        let lines = render(
            "```text\n    **literal**\n\n# heading\n- item\n| a | b |\n|---|---|\n`inline` [link](url)\n```",
            32,
            Style::new(),
            &CUPEL,
        );
        let text = flat_text(&lines);
        assert_eq!(text[0], format!("     **literal**{}", " ".repeat(16)));
        assert_eq!(text[1], " ".repeat(32));
        assert_eq!(text[2].trim(), "# heading");
        assert_eq!(text[3].trim(), "- item");
        assert_eq!(text[4].trim(), "| a | b |");
        assert_eq!(text[5].trim(), "|---|---|");
        assert_eq!(text[6].trim(), "`inline` [link](url)");
        for line in &lines {
            assert_eq!(line.width(), 32);
            assert_eq!(line.spans[0].style, CUPEL.md_code_block);
        }
    }

    #[test]
    fn code_wraps_by_columns_without_consuming_source_spaces() {
        let lines = render("```\n    alpha  beta  \n```", 10, Style::new(), &CUPEL);
        assert_eq!(
            flat_text(&lines),
            ["     alph ", " a  beta  ", "          "]
        );

        let lines = render("```\n  日本語e\u{301} \n```", 8, Style::new(), &CUPEL);
        assert_eq!(flat_text(&lines), ["   日本 ", " 語e\u{301}    "]);
        assert!(lines.iter().all(|line| line.width() == 8));
    }

    #[test]
    fn code_panels_fit_even_zero_and_one_column_panes() {
        for width in 0..=8 {
            let lines = render("```\n日本語 abc\n\n```", width, Style::new(), &CUPEL);
            for line in &lines {
                assert_eq!(line.width(), width, "width {width}: {line:?}");
                assert_eq!(line.spans[0].style, CUPEL.md_code_block);
            }
        }
    }

    #[test]
    fn streamed_fences_restore_prose_when_the_closer_arrives() {
        let source = "```rust\n**literal**\n```\n**prose**";
        for end in 7..=source.len() {
            let lines = render(&source[..end], 24, Style::new(), &CUPEL);
            let text = flat_text(&lines).concat();
            if end >= "```rust\n**literal**".len() {
                assert!(text.contains("**literal**"));
                assert_eq!(style_of(&lines, "**literal**"), CUPEL.md_code_block);
            }
        }
        let lines = render(source, 24, Style::new(), &CUPEL);
        assert!(
            style_of(&lines, "prose")
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_ne!(style_of(&lines, "prose").bg, CUPEL.md_code_block.bg);
    }

    #[test]
    fn tables_align_and_style_the_header() {
        let md = "| Name | Wert |\n|---|---|\n| a | **1** |\n| lang_und_breit | 2 |";
        let lines = render(md, 80, Style::new(), &CUPEL);
        let text = flat_text(&lines);
        assert!(
            text[0].contains("Name") && text[0].contains("│"),
            "{text:?}"
        );
        assert!(text[1].contains("┼"), "header underline: {text:?}");
        assert!(
            style_of(&lines, "Name")
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert!(
            style_of(&lines, "1").add_modifier.contains(Modifier::BOLD),
            "inline markup inside cells"
        );
        // Every row is equally wide alignment is the whole point.
        let w0 = display_width(&text[0]);
        assert!(
            text.iter().take(4).all(|t| display_width(t) == w0),
            "{text:?}"
        );
    }

    #[test]
    fn wide_tables_wrap_cells_without_losing_text_or_styles() {
        let md = "| col | eine sehr sehr sehr lange zelle |\n|---|---|\n| a | **abcdefghijabcdefghijabcdefghij** |\n| short | 日本語日本語日本語 |\n| empty |";
        let lines = render(md, 24, Style::new(), &CUPEL);
        let text = flat_text(&lines);
        for line in &lines {
            assert_eq!(line.width(), 24, "{line:?}");
        }
        let underline = text.iter().position(|line| line.contains('┼')).unwrap();
        assert!(
            underline > 1,
            "the entire header wraps before its underline"
        );
        let column_text: String = text
            .iter()
            .filter_map(|line| line.split_once('│').map(|(_, cell)| cell.trim()))
            .collect();
        let column_text = column_text.replace(' ', "");
        assert!(
            column_text.contains("einesehrsehrsehrlangezelle"),
            "{text:?}"
        );
        assert!(
            column_text.contains("abcdefghijabcdefghijabcdefghij"),
            "{text:?}"
        );
        assert!(column_text.contains("日本語日本語日本語"), "{text:?}");
        assert!(
            style_of(&lines, "abc")
                .add_modifier
                .contains(Modifier::BOLD),
            "wrapped spans retain inline emphasis"
        );
        assert!(!text.concat().contains('…'));
    }

    #[test]
    fn table_cells_wrap_words_and_separate_multiline_records() {
        let md = "| Name | Description |\n|---|---|\n| a | **this is just a test** |\n| b | done |";
        let lines = render(md, 16, Style::new(), &CUPEL);
        assert_eq!(
            flat_text(&lines),
            [
                "Name │ Descripti",
                "     │ on       ",
                "─────┼──────────",
                "a    │ this is  ",
                "     │ just a   ",
                "     │ test     ",
                "─────┼──────────",
                "b    │ done     ",
            ]
        );
        for word in ["Descripti", "on", "this is", "just a", "test"] {
            assert!(style_of(&lines, word).add_modifier.contains(Modifier::BOLD));
        }
        assert!(
            !style_of(&lines, "done")
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn tables_switch_to_records_at_the_minimum_column_budget() {
        let md = "| First | Other |\n|---|---|\n| **alpha** | beta |\n| gamma | delta |";
        let grid = render(md, 13, Style::new(), &CUPEL);
        assert!(flat_text(&grid).concat().contains('│'));
        let records = render(md, 12, Style::new(), &CUPEL);
        assert_eq!(
            flat_text(&records),
            [
                "First: alpha",
                "Other: beta",
                "",
                "First: gamma",
                "Other: delta"
            ]
        );
        assert!(records.iter().all(|line| line.width() <= 12));
        for needle in ["First", "alpha"] {
            assert!(
                style_of(&records, needle)
                    .add_modifier
                    .contains(Modifier::BOLD)
            );
        }
    }

    #[test]
    fn stacked_tables_handle_missing_headers_ragged_rows_and_streaming() {
        let source = "| Name | |\n|---|---|\n| a | b | extra |\n| c |\nafter";
        let lines = render(source, 12, Style::new(), &CUPEL);
        assert!(
            flat_text(&lines).concat().contains("Column 3: extra"),
            "extra cells have a generated label rather than disappearing"
        );
        assert!(flat_text(&lines).concat().contains("Column 2: b"));
        assert_eq!(flat_text(&lines).last().unwrap(), "after");
        let header = "| First | Other |\n|---|---|";
        assert_eq!(
            flat_text(&render(header, 12, Style::new(), &CUPEL)),
            ["First", "Other"]
        );
        let streaming = format!("{header}\n| alpha | beta |");
        for end in header.len()..=streaming.len() {
            let lines = render(&streaming[..end], 12, Style::new(), &CUPEL);
            assert!(
                lines.iter().all(|line| line.width() <= 12),
                "{end}: {lines:?}"
            );
        }
    }

    #[test]
    fn table_rows_fit_tiny_widths_and_preserve_unicode_when_it_fits() {
        let source = "| Name | Value |\n|---|---|\n| a | **日本語e\u{301}abcdefghij** |";
        for width in 0..=40 {
            let lines = render(source, width, Style::new(), &CUPEL);
            assert!(
                lines.iter().all(|line| line.width() <= width),
                "width {width}: {lines:?}"
            );
            let text = flat_text(&lines).concat();
            if width >= 2 {
                let content: String = text
                    .chars()
                    .filter(|c| !c.is_whitespace() && !matches!(c, '│' | '┼' | '─'))
                    .collect();
                assert!(
                    content.contains("日本語e\u{301}abcdefghij"),
                    "width {width}: {text}"
                );
            } else if width == 1 {
                assert!(text.contains("���"));
            }
        }
    }

    #[test]
    fn tables_wrap_long_tokens_and_unicode_without_losing_styles_or_link_targets() {
        for (cell, expected) in [
            ("**日本語e\u{301}abcdefghijk**", "日本語e\u{301}abcdefghijk"),
            (
                "[docs](https://example.test/long/path)",
                "docs(https://example.test/long/path)",
            ),
        ] {
            let lines = render(
                &format!("| Value |\n|---|\n| {cell} |"),
                5,
                Style::new(),
                &CUPEL,
            );
            assert!(lines.iter().all(|line| line.width() == 5));
            let body = &lines[2..];
            let text: String = flat_text(body)
                .concat()
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            assert_eq!(text, expected);
            for span in body.iter().flat_map(|line| &line.spans) {
                if !span.content.trim().is_empty() {
                    if cell.starts_with("**") {
                        assert!(span.style.add_modifier.contains(Modifier::BOLD));
                    } else if span.content == "docs" {
                        assert_eq!(span.style, CUPEL.md_link);
                    } else {
                        assert_eq!(span.style, CUPEL.md_link_url);
                    }
                }
            }
        }
    }

    #[test]
    fn narrow_tables_preserve_headers_and_missing_cells_in_records() {
        let md = "| A | B | C |\n|---|---|---|\n| alpha | bravo | charlie |\n| delta | echo |\n| | foxtrot | golf |";
        let lines = render(md, 16, Style::new(), &CUPEL);
        assert_eq!(
            flat_text(&lines),
            [
                "A: alpha",
                "B: bravo",
                "C: charlie",
                "",
                "A: delta",
                "B: echo",
                "C: ",
                "",
                "A: ",
                "B: foxtrot",
                "C: golf",
            ]
        );
        assert!(style_of(&lines, "C").add_modifier.contains(Modifier::BOLD));

        // At tiny widths even the joints cannot fit. No column may disappear.
        for width in 0..=16 {
            let lines = render(md, width, Style::new(), &CUPEL);
            assert!(
                lines.iter().all(|line| line.width() <= width),
                "width {width}: {lines:?}"
            );
            if width > 0 {
                let text: String = flat_text(&lines)
                    .concat()
                    .chars()
                    .filter(char::is_ascii_alphabetic)
                    .collect();
                assert!(text.contains("alpha"), "width {width}: {text}");
                assert!(text.contains("foxtrot"), "width {width}: {text}");
                assert!(text.contains("charlie"), "width {width}: {text}");
                assert!(text.contains("golf"), "width {width}: {text}");
            }
        }
    }

    #[test]
    fn a_lone_pipe_line_is_not_a_table() {
        // Without a separator row it is just a paragraph containing pipes.
        let text = flat_text(&render("| not | a table", 80, Style::new(), &CUPEL)).concat();
        assert!(text.contains("| not | a table"), "{text}");
    }

    #[test]
    fn terminal_controls_are_removed_from_prose_code_links_and_tables() {
        for input in [
            "\x1b[31mvisible\x1b[0m\x1b]52;c;payload\x07",
            "```make\n\tgo build ./...\x1b]52;c;payload\x1b\\\n```",
            "[\u{009b}31mvisible](https://example.test/\u{009d}52;c;payload\u{009c})",
            "| col | value |\n|---|---|\n| \tvisible | \x1b]52;c;payload\x07text |",
        ] {
            let lines = render(input, 80, Style::new(), &CUPEL);
            for span in lines.iter().flat_map(|line| &line.spans) {
                assert!(span.content.chars().all(|c| !c.is_control()));
            }
            assert!(!flat_text(&lines).concat().contains("payload"));
        }
        let code = flat_text(&render(
            "```\n\tgo build ./...\n```",
            24,
            Style::new(),
            &CUPEL,
        ));
        assert_eq!(code[0], "     go build ./...     ");
    }
}
