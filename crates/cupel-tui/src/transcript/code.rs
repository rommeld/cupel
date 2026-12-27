use std::borrow::Cow;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::Value;
use unicode_width::UnicodeWidthStr as _;

use super::{ToolDisplay, ToolOutcome, format_seconds, plain_header, push_diff, push_tool_detail};
use crate::terminal_text::sanitize;
use crate::theme::Theme;

pub struct CodeSummary {
    audit: String,
    action: String,
    status: String,
    failed: bool,
    truncated: bool,
    multiple: bool,
}

impl CodeSummary {
    pub(super) fn failed(&self) -> bool {
        self.failed
    }

    pub(super) fn expand(
        &self,
        out: &mut Vec<Line<'static>>,
        outcome: &ToolOutcome,
        width: usize,
        theme: &Theme,
    ) {
        for line in sanitize(&self.audit).lines() {
            push_tool_detail(out, line, width, theme.tool_header);
        }
        for line in sanitize(&outcome.text).lines() {
            push_tool_detail(
                out,
                line,
                width,
                if outcome.is_error || self.failed {
                    theme.error
                } else {
                    theme.detail
                },
            );
        }
        if let Some(diff) = &outcome.diff {
            push_diff(out, diff, width, theme);
        }
    }

    pub(crate) fn from_details(details: &Value) -> Option<Box<Self>> {
        let ops = details.get("codeOperations")?.as_array()?;
        let failure = ops.iter().find(|op| {
            op["status"] == "failed"
                || op["commandOk"] == false
                || op["timedOut"] == true
                || op["exitCode"].as_i64().is_some_and(|exit| exit != 0)
                || op["job"]["exit"]["exitCode"]
                    .as_i64()
                    .is_some_and(|exit| exit != 0)
                || op["job"]["exit"]["signal"].is_number()
                || op["job"]["state"] == "timedOut"
        });
        let failed = failure.is_some() || details["scriptFailed"] == true;
        let mut action = String::new();
        let mut status = String::new();
        if let Some(op) = failure.or_else(|| ops.last()) {
            action = op["description"]
                .as_str()
                .or_else(|| op["tool"].as_str())
                .unwrap_or_default()
                .to_owned();
            let job = &op["job"];
            if op["timedOut"] == true || job["state"] == "timedOut" {
                status = "timed out".into();
            } else if let Some(exit) = op["exitCode"]
                .as_i64()
                .or_else(|| job["exit"]["exitCode"].as_i64())
            {
                status = format!("exit {exit}");
            } else if let Some(signal) = job["exit"]["signal"].as_i64() {
                status = format!("signal {signal}");
            } else if let Some(state) = job["state"].as_str() {
                status = state.to_owned();
            } else if op["status"] != "completed" {
                status = op["status"].as_str().unwrap_or("unconfirmed").to_owned();
            }
        }
        if details["scriptFailed"] == true && failure.is_none() {
            status = "script failed".into();
        }
        if ops.len() > 1 {
            action = format!("{} ops · {action}", ops.len());
        }
        Some(Box::new(Self {
            audit: cupel_coding_agent::modes::code_audit(Some(details)),
            action,
            status,
            failed,
            multiple: ops.len() > 1,
            truncated: ops.iter().any(|op| op["truncated"] == true),
        }))
    }
}

fn selection(text: &str) -> Cow<'_, str> {
    let (json, suffix) = text.split_at(text.find('\n').unwrap_or(text.len()));
    let mut decoded = match serde_json::from_str::<Value>(json) {
        Ok(Value::String(value)) => value,
        Ok(Value::Object(mut object))
            if (object.contains_key("commandOk")
                && object.contains_key("ok")
                && object.contains_key("details"))
                || (object.contains_key("path") && object.contains_key("totalLines")) =>
        {
            let Some(Value::String(value)) = object.remove("text") else {
                return Cow::Borrowed(text);
            };
            value
        }
        _ => return Cow::Borrowed(text),
    };
    decoded.push_str(suffix);
    Cow::Owned(decoded)
}

fn clipped(text: &str, width: usize, style: Style) -> (Line<'static>, bool) {
    if text.width() <= width && !text.contains('\n') {
        return (Line::styled(text.to_owned(), style), false);
    }
    let mut line = plain_header(text, width.saturating_sub(1), style);
    if width > 0 {
        line.spans.push(Span::styled("…", style));
    }
    (line, true)
}

fn row(
    out: &mut Vec<Line<'static>>,
    text: &str,
    width: usize,
    style: Style,
    theme: &Theme,
) -> bool {
    let rail = if width >= 4 { "│ " } else { "" };
    let (mut line, cut) = clipped(text, width - rail.width(), style);
    line.spans.insert(0, Span::styled(rail, theme.chrome));
    out.push(line);
    cut
}

pub(super) fn live_preview(
    out: &mut Vec<Line<'static>>,
    text: &str,
    waiting: &str,
    width: usize,
    theme: &Theme,
) {
    let decoded = selection(text);
    let text = sanitize(&decoded);
    let mut lines = text.lines().rev();
    let last = lines.next();
    for line in lines.next().into_iter().chain(last) {
        row(out, line, width, theme.detail, theme);
    }
    row(out, waiting, width, theme.chrome, theme);
}

pub(super) fn preview(
    out: &mut Vec<Line<'static>>,
    outcome: &ToolOutcome,
    width: usize,
    display: ToolDisplay,
    theme: &Theme,
) {
    let summary = outcome.code.as_deref();
    let failed = outcome.is_error || summary.is_some_and(|s| s.failed);
    let (mark, accent) = if failed {
        ("× ", theme.error)
    } else {
        ("✓ ", theme.diff_add)
    };
    let mut header = plain_header("code", width.saturating_sub(2), theme.tool_header);
    if width >= 2 {
        header.spans.insert(0, Span::styled(mark, accent));
    }
    let mut remaining = width.saturating_sub(header.width());
    let status = outcome
        .failure_reason
        .as_deref()
        .or_else(|| summary.map(|s| s.status.as_str()))
        .unwrap_or_default();
    let mut suffix = Vec::new();
    for (field, style) in [
        (sanitize(status).into_owned(), accent),
        (
            outcome.took.map(format_seconds).unwrap_or_default(),
            theme.chrome,
        ),
    ] {
        if !field.is_empty() && !field.contains('\n') && field.width() + 3 <= remaining {
            remaining -= field.width() + 3;
            suffix.push(Span::styled(" · ", theme.chrome));
            suffix.push(Span::styled(field, style));
        }
    }
    let mut cut = summary.is_some_and(|s| s.multiple);
    if let Some(summary) = summary
        && !summary.action.is_empty()
    {
        let (action, clipped) = clipped(
            &sanitize(&summary.action),
            remaining.saturating_sub(2),
            theme.detail,
        );
        cut |= clipped;
        if remaining > 2 {
            header.spans.push(Span::raw("  "));
            header.spans.extend(action.spans);
        }
    }
    header.spans.extend(suffix);
    out.push(header);
    if display == ToolDisplay::Collapsed && outcome.diff.is_none() {
        return;
    }

    let decoded = selection(&outcome.text);
    let text = sanitize(&decoded);
    let lines: Vec<_> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let limit = if failed { 3 } else { 2 };
    let hidden = lines.len().saturating_sub(limit);
    let start = if failed { hidden } else { 0 };
    for line in lines.iter().skip(start).take(limit) {
        cut |= row(
            out,
            line,
            width,
            if failed { theme.error } else { theme.detail },
            theme,
        );
    }
    let truncated = summary.is_some_and(|s| s.truncated);
    if hidden > 0 || cut || truncated {
        let mut hint = if truncated {
            "output truncated · ".to_owned()
        } else {
            String::new()
        };
        if hidden > 0 {
            let direction = if failed { "earlier" } else { "more" };
            let unit = if hidden == 1 { "line" } else { "lines" };
            hint.push_str(&format!("{hidden} {direction} {unit} · "));
        }
        hint.push_str("click to expand");
        row(out, &hint, width, theme.chrome, theme);
    }
    if let Some(diff) = &outcome.diff {
        push_diff(out, diff, width, theme);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::theme::CUPEL;
    use crate::transcript::{Cell, tool_lines};
    use serde_json::json;

    fn cell(operations: Value, text: String) -> Cell {
        Cell::Tool {
            name: "code".into(),
            call: "code".into(),
            id: "1".into(),
            live: None,
            started_at: None,
            display: ToolDisplay::Preview,
            result: Some(ToolOutcome {
                code: CodeSummary::from_details(&json!({"codeOperations": operations})),
                is_error: false,
                failure_reason: None,
                skill: None,
                diff: None,
                took: Some(Duration::from_millis(1500)),
                text,
            }),
        }
    }

    fn rendered(cell: &Cell, width: usize) -> Vec<String> {
        let lines = tool_lines(cell, width, &CUPEL);
        assert!(
            lines.iter().all(|l| l.width() <= width),
            "{width}: {lines:?}"
        );
        lines.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn command_envelope_has_a_fixed_row_budget_and_expands_losslessly() {
        let command = format!("$ git status; {}", "git diff; ".repeat(18));
        let body = format!(" M a.rs\n M b.rs\n{}\nlast", "long diff line".repeat(200));
        let raw = json!({"ok":true,"commandOk":true,"details":{"truncated":false},"text":body})
            .to_string();
        let mut call = cell(
            json!([{"tool":"bash","description":command,"exitCode":0}]),
            raw.clone(),
        );
        for width in [1, 4, 17, 40, 100] {
            let lines = rendered(&call, width);
            assert_eq!(lines.len(), 4);
            if width >= 40 {
                assert!(lines[0].starts_with("✓ code  $ git status"));
                assert!(lines[0].ends_with("… · exit 0 · 1.5s"));
                assert_eq!(
                    &lines[1..],
                    ["│  M a.rs", "│  M b.rs", "│ 2 more lines · click to expand"]
                );
            }
        }
        if let Cell::Tool { display, .. } = &mut call {
            *display = ToolDisplay::Collapsed;
        }
        assert_eq!(rendered(&call, 60).len(), 1);
        if let Cell::Tool { display, .. } = &mut call {
            *display = ToolDisplay::Full;
        }
        let lines = rendered(&call, 4096);
        assert_eq!(lines[1], format!("│ {command}: exit 0"));
        assert_eq!(lines[2], format!("│ {raw}"));
    }

    #[test]
    fn live_and_unstructured_output_cannot_fill_the_screen() {
        let mut call = cell(json!([]), "x".repeat(64 * 1024));
        let preview = rendered(&call, 30);
        assert_eq!(preview.len(), 3);
        assert!(preview[1].ends_with('…'));
        assert!(preview[2].contains("click to expand"));
        if let Cell::Tool {
            result,
            live,
            started_at,
            ..
        } = &mut call
        {
            *result = None;
            *started_at = Some(std::time::Instant::now());
            *live = Some(format!("first\nsecond\n{}", "界".repeat(500)));
        }
        let narrow = rendered(&call, 10);
        assert_eq!(narrow.len(), 4);
        assert_eq!(narrow[1], "│ second");
        assert!(narrow[2].ends_with('…'));
        assert!(rendered(&call, 60)[3].contains("running"));
    }

    #[test]
    fn failed_operation_beats_a_later_success_and_shows_the_tail() {
        let call = cell(
            json!([
                {"tool":"bash","description":"$ cargo test","exitCode":101,"truncated":true},
                {"tool":"read","status":"completed"}
            ]),
            json!("setup\nprogress\nerror E0425\nmissing name\nfailed").to_string(),
        );
        let lines = rendered(&call, 72);
        assert_eq!(lines[0], "× code  2 ops · $ cargo test · exit 101 · 1.5s");
        assert_eq!(
            &lines[1..4],
            ["│ error E0425", "│ missing name", "│ failed"]
        );
        assert!(lines[4].contains("output truncated · 2 earlier lines"));
    }

    #[test]
    fn decoded_text_is_sanitized_before_clipping_and_diff_remains_visible() {
        let body = format!(
            "hello\x1b]52;c;secret\npayload\x07\n{}",
            "日本語".repeat(300)
        );
        let mut call = cell(json!([]), json!(body).to_string());
        if let Cell::Tool {
            result: Some(outcome),
            ..
        } = &mut call
        {
            outcome.diff = Some("-1 old\n+1 new".into());
        }
        let lines = rendered(&call, 26);
        assert_eq!(lines[1], "│ hello");
        assert!(lines[2].ends_with('…'));
        assert_eq!(&lines[4..], ["│ -1 old", "│ +1 new"]);
        assert_eq!(
            tool_lines(&call, 26, &CUPEL)[5].spans[0].style,
            CUPEL.diff_add
        );
    }
}
