use std::borrow::Cow;
use std::path::Path;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::Value;
use unicode_width::UnicodeWidthStr as _;

use super::{
    Cell, ToolDisplay, ToolOutcome, format_seconds, plain_header, push_diff, push_tool_detail,
};
use crate::terminal_text::sanitize;
use crate::theme::Theme;

mod card;
use card::Action;
pub(super) fn render(out: &mut Vec<Line<'static>>, cell: &Cell, width: usize, theme: &Theme) {
    card::render(out, cell, width, theme);
}

pub struct CodeSummary {
    audit: String,
    kind: Action,
    action: String,
    status: String,
    failed: bool,
    truncated: bool,
    has_details: bool,
    preview: Option<String>,
}

impl CodeSummary {
    pub(super) fn failed(&self) -> bool {
        self.failed
    }

    fn expand(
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
    }

    pub(crate) fn from_details(details: &Value, text: &str) -> Option<Box<Self>> {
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
        // A trailing file lookup shouldn't displace a command or edit.
        let primary = failure
            .or_else(|| ops.iter().rev().find(|op| !is_lookup(op)))
            .or_else(|| ops.last());
        let mut kind = Action::for_tool(primary.and_then(|op| op["tool"].as_str()));
        if let Some(op) = primary {
            action = op["description"]
                .as_str()
                .filter(|s| Some(*s) != op["tool"].as_str())
                .unwrap_or_default()
                .to_owned();
            if kind == Action::Run {
                action = action.trim_start_matches("$ ").to_owned();
                if op["job"]["id"].is_string() {
                    kind = Action::Job;
                }
            }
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
        let preview = if details["scriptFailed"] == true {
            None // Keep the script diagnostic, not an earlier operation's output.
        } else if let Some(op) = failure {
            Some(
                cupel_coding_agent::modes::code_operation_diagnostic(op)
                    .unwrap_or_default()
                    .to_owned(),
            )
        } else if let Some((label, target, body)) =
            primary.and_then(|op| activity(op, ops, details, text))
        {
            kind = label;
            action = target;
            Some(body)
        } else {
            result_preview(text, details)
        };
        Some(Box::new(Self {
            kind,
            has_details: ops.len() > 1
                || preview.is_some()
                || primary.is_some_and(|op| op["job"]["id"].is_string()),
            preview,
            audit: cupel_coding_agent::modes::code_audit(Some(details)),
            action,
            status,
            failed,
            truncated: ops.iter().any(|op| op["truncated"] == true)
                || details["reads"]
                    .as_array()
                    .is_some_and(|reads| reads.iter().any(|read| read["truncated"] == true)),
        }))
    }
}

fn is_lookup(op: &Value) -> bool {
    matches!(op["tool"].as_str(), Some("read" | "grep"))
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn activity(
    primary: &Value,
    ops: &[Value],
    details: &Value,
    text: &str,
) -> Option<(Action, String, String)> {
    if primary["status"] != "completed" {
        return None;
    }
    if primary["tool"] == "apply_patch" {
        let files = primary["description"]
            .as_str()?
            .strip_prefix("apply_patch ")?;
        let (kind, target) = match files.split_once(' ') {
            Some((letter, path)) if !path.contains(',') => {
                let verb = match letter {
                    "M" => Action::Edited,
                    "A" => Action::Added,
                    "D" => Action::Deleted,
                    _ => return None,
                };
                (verb, path)
            }
            _ => (Action::Patch, files),
        };
        return Some((kind, target.to_owned(), String::new()));
    }
    if !is_lookup(primary) {
        return None;
    }
    let searches = ops.iter().filter(|op| op["tool"] == "grep").count();
    if searches == ops.len() {
        return search_preview(text);
    }
    let locations = details["reads"]
        .as_array()?
        .iter()
        .map(read_location)
        .collect::<Option<Vec<_>>>()?;
    if locations.len() != ops.len() - searches {
        return None;
    }
    if ops.len() == 1 {
        return Some((Action::Read, locations[0].clone(), String::new()));
    }
    let mut title = count(locations.len(), "read", "reads");
    if searches > 0 {
        title = format!("{} · {title}", count(searches, "search", "searches"));
    }
    Some((
        if searches == 0 {
            Action::Read
        } else {
            Action::Inspect
        },
        title,
        locations.join("\n"),
    ))
}

// Only report locations the script returned, not a total for the workspace.
fn search_preview(text: &str) -> Option<(Action, String, String)> {
    let hits: Vec<Value> = serde_json::from_str(text).ok()?;
    if hits.is_empty() {
        return Some((Action::Search, "no results returned".into(), String::new()));
    }
    let mut locations = Vec::new();
    for hit in hits {
        if !hit["context"].as_bool()? {
            locations.push(format!(
                "{}:{}",
                hit["path"].as_str()?,
                hit["line"].as_u64()?
            ));
        }
    }
    let n = count(locations.len(), "match", "matches");
    Some((
        Action::Search,
        format!("{n} returned"),
        locations.join("\n"),
    ))
}

fn read_location(read: &Value) -> Option<String> {
    let path = Path::new(read["path"].as_str()?);
    let path = match read["checkout"].as_str() {
        Some(root) => cupel_coding_agent::search::source_locator(path, Path::new(root)),
        None => path.display().to_string(),
    };
    let range = &read["range"];
    Some(match (range["start"].as_u64(), range["end"].as_u64()) {
        (Some(start), Some(end)) if start == end => format!("{path}:{start}"),
        (Some(start), Some(end)) => format!("{path}:{start}-{end}"),
        _ => path,
    })
}

// The first line is the script's selection. Subsequent read receipts and the
// original JSON stay available in the expanded view.
fn result_preview(text: &str, details: &Value) -> Option<String> {
    let has_reads = details["reads"]
        .as_array()
        .is_some_and(|reads| !reads.is_empty());
    if !has_reads && !text.starts_with(['[', '{']) {
        return None;
    }
    let result = if has_reads {
        text.lines().next()?
    } else {
        text
    };
    let value = serde_json::from_str::<Value>(result).ok()?;
    match &value {
        Value::Array(items) => Some(format!("Returned {}", count(items.len(), "item", "items"))),
        Value::Object(fields) if fields.contains_key("commandOk") => {
            has_reads.then(|| selection(result).into_owned())
        }
        Value::Object(fields)
            if fields.contains_key("path") && fields.contains_key("totalLines") =>
        {
            Some(format!("Source: {}", value["path"].as_str()?))
        }
        Value::Object(fields) => Some(format!(
            "Returned {}",
            count(fields.len(), "field", "fields")
        )),
        Value::String(output) if has_reads => Some(output.clone()),
        _ if has_reads => Some(format!("Returned {value}")),
        _ => None,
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
        return (Line::from(Span::styled(text.to_owned(), style)), false);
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

fn live_preview(
    out: &mut Vec<Line<'static>>,
    text: &str,
    waiting: &str,
    width: usize,
    theme: &Theme,
) {
    // Progress from the worker carries a host name and a quoted path.
    // The title already identifies the action; don't repeat e.g. `bash "."`.
    let decoded = if let Some((tool, path)) = text.split_once(' ')
        && Action::for_tool(Some(tool)) != Action::Script
        && let Ok(path) = serde_json::from_str::<String>(path)
    {
        Cow::Owned(if path == "." { String::new() } else { path })
    } else {
        selection(text)
    };
    let text = sanitize(&decoded);
    let mut lines = text.lines().rev();
    let last = lines.next();
    for line in lines.next().into_iter().chain(last) {
        row(out, line, width, theme.detail, theme);
    }
    row(out, waiting, width, theme.chrome, theme);
}

fn preview(
    out: &mut Vec<Line<'static>>,
    outcome: &ToolOutcome,
    width: usize,
    mut cut: bool,
    theme: &Theme,
) -> String {
    let summary = outcome.code.as_deref();
    let failed = outcome.failed();
    cut |= summary.is_some_and(|s| s.has_details);
    let decoded = summary
        .and_then(|s| s.preview.as_deref())
        .map_or_else(|| selection(&outcome.text), Cow::Borrowed);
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
        return hint;
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::theme::CUPEL;
    use crate::transcript::{Cell, tool_lines};
    use serde_json::json;

    fn cell(operations: Value, text: String) -> Cell {
        with_details(json!({"codeOperations": operations}), text)
    }

    fn with_details(details: Value, text: String) -> Cell {
        Cell::Tool {
            name: "code".into(),
            call: "code".into(),
            id: "1".into(),
            live: None,
            started_at: None,
            display: ToolDisplay::Preview,
            result: Some(ToolOutcome {
                code: CodeSummary::from_details(&details, &text),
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
    fn reads_show_actual_ranges_and_keep_the_original_selection_on_expansion() {
        let a = json!({"checkout":"/repo","path":"/repo/src/main.rs","range":{"start":10,"end":31},"totalLines":82});
        let b = json!({"path":"src/lib.rs","range":{"start":1,"end":14},"totalLines":14});
        let read = json!({"tool":"read","status":"completed"});
        let grep = json!({"tool":"grep","status":"completed"});
        let source =
            json!({"path":"src/main.rs","totalLines":82,"text":"fn main() {\n    run();\n}"});
        let text = format!(
            "{source}\n\nScript read ranges (selection may be smaller):\n[Observation: R1234 ...]"
        );
        let mut single = with_details(json!({"codeOperations":[read],"reads":[a]}), text.clone());
        assert_eq!(
            rendered(&single, 72),
            ["✓ ▤ Read  src/main.rs:10-31 · 1.5s", "│ click to expand"]
        );
        if let Cell::Tool { display, .. } = &mut single {
            *display = ToolDisplay::Full;
        }
        let full = rendered(&single, 200).join("\n");
        assert!(full.contains(&source.to_string()) && full.contains("Observation: R1234"));

        let mixed = with_details(
            json!({"codeOperations":[grep,read,read],"reads":[a,b]}),
            text,
        );
        assert_eq!(
            rendered(&mixed, 72),
            [
                "✓ ⌕ Inspect  1 search · 2 reads · 1.5s",
                "│ src/main.rs:10-31",
                "│ src/lib.rs:1-14",
                "│ click to expand"
            ]
        );
    }

    #[test]
    fn search_counts_returned_matches_not_context_or_a_workspace_total() {
        let ops = json!([{"tool":"grep","status":"completed"}]);
        let hits = json!([
            {"path":"src/lib.rs","line":7,"context":true,"text":""},
            {"path":"src/lib.rs","line":8,"context":false,"text":"fn run() {","more":true}
        ]);
        let call = cell(ops.clone(), hits.to_string());
        assert_eq!(
            rendered(&call, 72),
            [
                "✓ ⌕ Search  1 match returned · 1.5s",
                "│ src/lib.rs:8",
                "│ click to expand"
            ]
        );
        assert!(rendered(&cell(ops.clone(), "[]".into()), 72)[0].contains("no results returned"));
        let custom = cell(ops, json!(["fn run() {", "fn main() {"]).to_string());
        assert_eq!(rendered(&custom, 72)[1], "│ Returned 2 items");
    }

    #[test]
    fn edits_and_errors_take_priority_over_an_unrelated_return_value() {
        let read = json!({"tool":"read","status":"completed"});
        let patch = json!({"tool":"apply_patch","status":"completed","description":"apply_patch M src/main.rs"});
        let edit = cell(
            json!([read, patch]),
            "true\n\nScript read ranges (selection may be smaller):".into(),
        );
        assert_eq!(
            rendered(&edit, 72),
            ["✓ ✎ Edited  src/main.rs · 1.5s", "│ click to expand"]
        );
        let bash = json!({"tool":"bash","description":"$ cargo test","status":"failed","exitCode":101,"outcome":"error: unresolved import `old`"});
        let failure = cell(
            json!([bash, read]),
            "false\n\nScript read ranges (selection may be smaller):".into(),
        );
        assert_eq!(
            rendered(&failure, 72),
            [
                "× ›_ Run  cargo test · exit 101 · 1.5s",
                "│ error: unresolved import `old`",
                "│ click to expand"
            ]
        );
        let error = with_details(
            json!({"codeOperations":[read],"scriptFailed":true}),
            "Code failed: missing key".into(),
        );
        assert_eq!(rendered(&error, 72)[1], "│ Code failed: missing key");
    }

    proptest::proptest! {
        #[test]
        fn prop_failure_evidence_is_independent_of_selection_and_later_commands(
            code in 1_u16..256, later in 0_usize..8, selection in "(?s).{0,100}",
            legacy in proptest::bool::ANY, width in 32_usize..121,
        ) {
            let diagnostic = format!("error-{code}");
            let mut failure = json!({"tool":"jobs","commandOk":false,"status":"completed",
                "job":{"id":"job-1","state":"exited","exit":{"exitCode":code}}});
            failure[if legacy { "output" } else { "outcome" }] = json!(diagnostic);
            let mut operations = vec![failure];
            let success = json!({"tool":"bash","exitCode":0,"commandOk":true,"status":"completed"});
            operations.extend(std::iter::repeat_n(success, later));
            let mut call = cell(Value::Array(operations), json!({"text":selection,"commandOk":false,"details":{},"ok":false}).to_string());
            let preview = rendered(&call, width);
            assert!(preview[0].starts_with('×') && preview[0].contains(&format!("exit {code}")));
            assert_eq!(preview[1], format!("│ {diagnostic}"));
            assert!(preview.last().unwrap().contains("click to expand"));
            if let Cell::Tool { display, .. } = &mut call { *display = ToolDisplay::Full; }
            assert!(rendered(&call, width).contains(&preview[1]));
        }

        #[test]
        fn prop_preview_width_and_row_budget_survive_unicode_and_control_sequences(
            value in "[ab日é🙂 \\n\\t]{0,150}", width in 1_usize..100, failed in proptest::bool::ANY,
        ) {
            let text = format!("{value}\x1b]52;c;hidden\nmore\x07{value}");
            let call = cell(json!([{"tool":"bash","description":format!("$ {value}"),
                "commandOk":!failed,"outcome":text,"exitCode":i32::from(failed)}]), json!(text).to_string());
            let lines = rendered(&call, width);
            assert!(lines.len() <= if failed { 5 } else { 4 });
            assert!(lines.iter().all(|line| !line.contains("hidden") && !line.chars().any(char::is_control)));
        }

        #[test]
        fn prop_search_counts_only_matching_rows(context in proptest::collection::vec(proptest::bool::ANY, 1..60)) {
            let hits: Vec<_> = context.iter().enumerate().map(|(i, flag)| json!({
                "path":"a.rs", "line":i+1, "context":flag, "more":true
            })).collect();
            let expected = context.iter().filter(|flag| !**flag).count();
            let call = cell(json!([{"tool":"grep","status":"completed"}]), json!(hits).to_string());
            assert!(rendered(&call, 80)[0].contains(&format!("  {expected} match")));
        }
    }

    #[test]
    fn a_recorded_error_tail_takes_precedence_over_legacy_output() {
        let ops = json!([{"tool":"bash","description":"$ cargo test","exitCode":101,
            "commandOk":false,"outcome":"[truncated]\nerror: test failed",
            "output":"compiling..."}]);
        let call = cell(ops, "true".to_owned());
        let lines = rendered(&call, 72);
        assert!(lines.iter().any(|line| line == "│ error: test failed"));
        assert!(lines.iter().all(|line| !line.contains("compiling...")));
    }

    #[test]
    fn legacy_failure_does_not_attribute_a_matching_script_value_to_the_command() {
        let progress = "compiling...\n".repeat(60);
        let prefix = format!("error: recorded failure\n{progress}");
        let call = cell(
            json!([{"tool":"bash","description":"$ cargo test","exitCode":101,
                "commandOk":false,"outcome":format!("{}\n[truncated]", &prefix[..512])}]),
            json!({"commandOk":false,"ok":false,"details":{},
                "text":format!("{prefix}unrelated script diagnostic")})
            .to_string(),
        );
        let lines = rendered(&call, 72);
        assert!(
            lines.iter().any(|line| line == "│ [truncated]"),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .all(|line| !line.contains("unrelated script diagnostic"))
        );
    }

    #[test]
    fn failed_job_preview_uses_recorded_output_instead_of_the_script_selection() {
        let mut call = cell(
            json!([{
                "tool": "jobs", "status": "completed", "commandOk": false,
                "description": "jobs wait job-1",
                "job": {"id": "job-1", "state": "exited", "exit": {"exitCode": 7}},
                "output": "error: fixture failed"
            }]),
            json!("unrelated success").to_string(),
        );
        let lines = rendered(&call, 72);
        assert!(lines[0].contains("exit 7"), "{lines:?}");
        assert_eq!(lines[1], "│ error: fixture failed");
        if let Cell::Tool { display, .. } = &mut call {
            *display = ToolDisplay::Full;
        }
        let expanded = rendered(&call, 72);
        assert!(
            expanded
                .iter()
                .any(|line| line == "│ error: fixture failed"),
            "{expanded:?}"
        );
        assert!(
            expanded
                .iter()
                .any(|line| line.contains("unrelated success")),
            "{expanded:?}"
        );
    }

    #[test]
    fn a_later_truncated_command_is_not_the_failed_command_output() {
        let call = cell(
            json!([
                {"tool":"bash","description":"$ cargo test","status":"failed",
                 "commandOk":false,"exitCode":101,"outcome":"error: fixture failed\n[truncated]"},
                {"tool":"bash","description":"$ git status","status":"completed",
                 "commandOk":true,"exitCode":0,"truncated":true}
            ]),
            json!({"ok":true,"commandOk":true,"details":{"truncated":true},
                   "text":"[truncated]\nunrelated success"})
            .to_string(),
        );
        let lines = rendered(&call, 72);
        assert_eq!(lines[1], "│ error: fixture failed");
        assert!(lines.iter().all(|line| !line.contains("unrelated success")));
    }

    #[test]
    fn a_single_background_job_exposes_its_expandable_job_id() {
        let mut call = cell(
            json!([{
                "tool": "bash", "status": "started", "description": "$ cargo test",
                "job": {"id": "job-1", "state": "running"}
            }]),
            "true".into(),
        );
        let lines = rendered(&call, 72);
        assert!(
            lines.iter().any(|line| line.contains("click to expand")),
            "{lines:?}"
        );
        if let Cell::Tool { display, .. } = &mut call {
            *display = ToolDisplay::Full;
        }
        assert!(
            rendered(&call, 72)
                .iter()
                .any(|line| line.contains("job-1"))
        );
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
        for width in [1, 4, 17, 34, 40, 100] {
            let lines = rendered(&call, width);
            assert_eq!(lines.len(), 4);
            if width >= 34 {
                assert!(lines[0].starts_with("✓ ›_ Run  git status"));
                let suffix = if width == 34 {
                    "… · exit 0"
                } else {
                    "… · exit 0 · 1.5s"
                };
                assert!(lines[0].ends_with(suffix), "{}", lines[0]);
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
    fn action_summaries_follow_the_theme_without_frames_in_all_display_modes() {
        let mut call = cell(json!([{"tool":"grep","status":"completed"}]), "[]".into());
        let mut theme = CUPEL.clone();
        theme.prompt = Style::default().fg(ratatui::style::Color::Indexed(107));
        for mode in [
            ToolDisplay::Preview,
            ToolDisplay::Collapsed,
            ToolDisplay::Full,
        ] {
            if let Cell::Tool { display, .. } = &mut call {
                *display = mode;
            }
            let lines = tool_lines(&call, 60, &theme);
            let header = &lines[0];
            assert_eq!(header.to_string(), "✓ ⌕ Search  no results returned · 1.5s");
            assert!(
                header
                    .spans
                    .iter()
                    .any(|span| span.content == "⌕ Search" && span.style == theme.prompt)
            );
            assert!(lines.iter().all(|line| {
                let text = line.to_string();
                !text.contains(['╭', '╮', '╰', '╯']) && !text.ends_with('│')
            }));
        }
    }

    #[test]
    fn live_progress_uses_the_action_and_path_not_the_host_call() {
        let mut call = cell(json!([]), String::new());
        if let Cell::Tool {
            result,
            live,
            started_at,
            ..
        } = &mut call
        {
            *result = None;
            *live = Some("read \"src/界.rs\"".into());
            *started_at = Some(std::time::Instant::now());
        }
        let lines = rendered(&call, 60);
        assert!(lines[0].contains("▤ Read"));
        assert_eq!(lines[1], "│ src/界.rs");
        assert!(lines[2].contains("running"));
        for width in 1..90 {
            rendered(&call, width);
        }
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
                {"tool":"bash","description":"$ cargo test","exitCode":101,"truncated":true,
                 "outcome":"setup\nprogress\nerror E0425\nmissing name\nfailed"},
                {"tool":"read","status":"completed"}
            ]),
            json!("setup\nprogress\nerror E0425\nmissing name\nfailed").to_string(),
        );
        let lines = rendered(&call, 72);
        assert_eq!(lines[0], "× ›_ Run  cargo test · exit 101 · 1.5s");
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
        assert_eq!(&lines[3..5], ["│ -1 old", "│ +1 new"]);
        assert_eq!(
            tool_lines(&call, 26, &CUPEL)[4].spans[0].style,
            CUPEL.diff_add
        );
    }
}
