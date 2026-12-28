//! Ordinary transcript lines keep search, selection and hit testing in sync.
use super::{
    Cell, Line, Span, Style, Theme, ToolDisplay, ToolOutcome, clipped, format_seconds,
    live_preview, preview, push_diff, push_tool_detail, sanitize,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Read,
    Search,
    Inspect,
    Edited,
    Added,
    Deleted,
    Patch,
    Run,
    Job,
    External,
    Skills,
    Script,
}

impl Action {
    pub(super) fn for_tool(tool: Option<&str>) -> Self {
        match tool {
            Some("read" | "read_skill") => Self::Read,
            Some("grep") => Self::Search,
            Some("apply_patch") => Self::Patch,
            Some("bash") => Self::Run,
            Some("jobs") => Self::Job,
            Some("skills") => Self::Skills,
            Some("mcp_read" | "mcp_describe" | "mcp") => Self::External,
            _ => Self::Script,
        }
    }

    // Resolve accents on render so changing theme restyles old cards too.
    fn label(self, theme: &Theme) -> (&'static str, Style) {
        match self {
            Self::Read => ("▤ Read", theme.tool_header),
            Self::Search => ("⌕ Search", theme.prompt),
            Self::Inspect => ("⌕ Inspect", theme.prompt),
            Self::Edited => ("✎ Edited", theme.diff_add),
            Self::Added => ("+ Added", theme.diff_add),
            Self::Deleted => ("− Deleted", theme.diff_del),
            Self::Patch => ("✎ Patch", theme.tool_header),
            Self::Run => ("›_ Run", theme.md_code),
            Self::Job => ("◷ Job", theme.md_code),
            Self::External => ("◇ External tool", theme.reasoning_header),
            Self::Skills => ("⌕ Find skills", theme.prompt),
            Self::Script => ("›_ Run script", theme.md_code),
        }
    }
}

fn header(
    result: Option<&ToolOutcome>,
    progress: &str,
    elapsed: Option<std::time::Duration>,
    width: usize,
    theme: &Theme,
) -> (Line<'static>, bool) {
    let summary = result.and_then(|r| r.code.as_deref());
    let kind = summary.map_or_else(
        || Action::for_tool(progress.split_whitespace().next()),
        |s| s.kind,
    );
    let (label, style) = kind.label(theme);
    let (mark, accent) = if result.is_some_and(ToolOutcome::failed) {
        ("× ", theme.error)
    } else if result.is_some() {
        ("✓ ", theme.diff_add)
    } else if let Some(elapsed) = elapsed {
        let frame = (elapsed.subsec_millis() / 250) as usize;
        (["◴ ", "◷ ", "◶ ", "◵ "][frame], theme.notice)
    } else {
        ("· ", theme.chrome)
    };
    let status = result
        .and_then(|r| r.failure_reason.as_deref())
        .or_else(|| summary.map(|s| s.status.as_str()))
        .unwrap_or_default();
    let target = summary.map_or("", |s| s.action.as_str());
    let (mut title, _) = clipped(label, width.saturating_sub(2), style);
    if width >= 2 {
        title.spans.insert(0, Span::styled(mark, accent));
    }
    let mut budget = width.saturating_sub(title.width());
    let mut suffix = Vec::new();
    // Keep room for the target before spending columns on timing or exit 0.
    let reserve = if target.is_empty() { 0 } else { 14 };
    for (field, color, minimum) in [
        (
            sanitize(status).into_owned(),
            accent,
            if status == "exit 0" { reserve } else { 0 },
        ),
        (
            result
                .and_then(|r| r.took)
                .map(format_seconds)
                .unwrap_or_default(),
            theme.chrome,
            reserve,
        ),
    ] {
        let span = Span::styled(field, color);
        if !span.content.is_empty()
            && !span.content.contains('\n')
            && span.width() + 3 + minimum <= budget
        {
            budget -= span.width() + 3;
            suffix.push(Span::styled(" · ", theme.chrome));
            suffix.push(span);
        }
    }
    let (target, cut) = clipped(&sanitize(target), budget.saturating_sub(2), theme.detail);
    if target.width() > 0 {
        title.spans.push(Span::raw("  "));
        title.spans.extend(target.spans);
    }
    title.spans.extend(suffix);
    (title, cut)
}

fn edge(line: &mut Line<'static>, width: usize, top: bool, theme: &Theme) {
    let (left, right) = if top {
        ("╭─ ", "─╮")
    } else {
        ("╰─ ", "─╯")
    };
    let fill = width.saturating_sub(line.width() + 6);
    line.spans.insert(0, Span::styled(left, theme.pane_border));
    line.spans.push(Span::styled(
        format!(" {}{right}", "─".repeat(fill)),
        theme.pane_border,
    ));
}

pub(super) fn render(out: &mut Vec<Line<'static>>, cell: &Cell, width: usize, theme: &Theme) {
    let Cell::Tool {
        display,
        result,
        live,
        started_at,
        ..
    } = cell
    else {
        return;
    };
    let result = result.as_ref();
    let progress = live.as_deref().unwrap_or_default();
    let framed = width >= 18 && *display != ToolDisplay::Collapsed;
    let (mut title, cut) = header(
        result,
        progress,
        started_at.map(|t| t.elapsed()),
        if framed { width - 6 } else { width },
        theme,
    );
    if framed {
        edge(&mut title, width, true, theme);
    }
    out.push(title);
    let first = out.len();
    let inner = if framed { width - 2 } else { width };
    let mut hint = String::new();
    if let Some(outcome) = result {
        match display {
            ToolDisplay::Full => {
                if let Some(summary) = &outcome.code {
                    summary.expand(out, outcome, inner, theme);
                } else {
                    push_tool_detail(
                        out,
                        &outcome.text,
                        inner,
                        if outcome.failed() {
                            theme.error
                        } else {
                            theme.detail
                        },
                    );
                }
            }
            ToolDisplay::Preview => hint = preview(out, outcome, inner, cut, theme),
            ToolDisplay::Collapsed => {}
        }
        if let Some(diff) = &outcome.diff {
            push_diff(out, diff, inner, theme);
        }
    } else if *display != ToolDisplay::Collapsed {
        let waiting = started_at.map_or_else(
            || "queued".to_owned(),
            |t| format!("running {}", format_seconds(t.elapsed())),
        );
        if *display == ToolDisplay::Full {
            if !progress.is_empty() {
                push_tool_detail(out, progress, inner, theme.detail);
            }
            push_tool_detail(out, &waiting, inner, theme.chrome);
        } else {
            live_preview(out, progress, &waiting, inner, theme);
        }
    }
    if framed {
        for line in &mut out[first..] {
            let padding = width.saturating_sub(line.width() + 1);
            line.spans.push(Span::styled(
                format!("{}│", " ".repeat(padding)),
                theme.pane_border,
            ));
        }
        if hint.is_empty() {
            out.push(Line::styled(
                format!("╰{}╯", "─".repeat(width - 2)),
                theme.pane_border,
            ));
        } else {
            let (mut footer, _) = clipped(&hint, width - 6, theme.chrome);
            edge(&mut footer, width, false, theme);
            out.push(footer);
        }
    } else if !hint.is_empty() {
        super::row(out, &hint, width, theme.chrome, theme);
    }
}
