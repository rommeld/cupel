//! Reversible request history. Positions are local to a projection; IDs are
//! derived from existing transcript records and are independent of positions.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::ops::Range;

use cupel_core::types::{
    AssistantContent, Message, StopReason, TextContent, ToolResultContent, ToolResultMessage,
};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::compaction;
use crate::types::AgentMessage;

pub(crate) const CHUNK_TURNS: usize = 8;
const RECENT_TURNS: usize = 2;
const NOTE_KIND: &str = "refold-note";
const CHECKPOINT_KIND: &str = "refold-checkpoint";
const CHECKPOINT_RECORD: &str = "cupel.refold-checkpoint";
const HINT: &str = "[[refold ";

pub const RESTORE_TOOL: &str = "restore_history";
pub const SEARCH_IDENTITY: &str = "refoldSearch";

pub(crate) const INSTRUCTIONS: &str = "Cupel may show archived turns (T IDs) and exact preview references (O IDs). Use restore_history to retrieve recorded content, never to refresh an edit revision. Optionally suggest folding completed turns by placing `[[refold T<id> T<id> | one-line progress note]]` on its own line of assistant text. Use only displayed T IDs. Cupel decides what can be folded.";
pub(crate) const WITHOUT_RESTORE: &str = "Cupel may show archived turns (T IDs) and exact preview references (O IDs). This tool set cannot retrieve archived content. Optionally suggest folding completed turns by placing `[[refold T<id> T<id> | one-line progress note]]` on its own line of assistant text. Use only displayed T IDs. Cupel decides what can be folded.";

fn record_id(prefix: char, record: &impl serde::Serialize) -> Option<String> {
    let bytes = serde_json::to_vec(record).ok()?;
    let mut id = String::with_capacity(65);
    id.push(prefix);
    for byte in Sha256::digest(bytes) {
        let _ = write!(id, "{byte:02x}");
    }
    Some(id)
}

fn observation_id(result: &ToolResultMessage) -> Option<String> {
    (matches!(result.tool_name.as_str(), "read" | "grep" | "explore") || read_only_code(result))
        .then(|| record_id('O', result))?
}

fn read_only_code(result: &ToolResultMessage) -> bool {
    result.tool_name == "code"
        && result.details.as_ref().is_some_and(|details| {
            details
                .get("codeOperations")
                .and_then(Value::as_array)
                .is_some_and(|ops| {
                    ops.iter().all(|op| {
                        matches!(op["tool"].as_str(), Some("read" | "grep"))
                            && op["status"] == "completed"
                    })
                })
        })
}

fn note(kind: &str, text: String) -> AgentMessage {
    AgentMessage::Custom {
        kind: kind.into(),
        payload: Value::String(text),
        timestamp: 0,
    }
}

pub(crate) fn archive_note(id: &str, progress: &str) -> AgentMessage {
    note(NOTE_KIND, format!("[Archived turn {id}] {progress}"))
}

pub(crate) fn checkpoint_record(checkout: &str, summary: &str, batches: &[Batch]) -> AgentMessage {
    let covered: Vec<_> = batches.iter().map(|batch| &batch.id).collect();
    AgentMessage::metadata(
        CHECKPOINT_RECORD,
        serde_json::json!({"checkout": checkout, "summary": summary, "covered": covered}),
        cupel_core::types::now_ms(),
    )
}

pub(crate) fn checkpoint_text(message: &AgentMessage) -> Option<&str> {
    match message {
        AgentMessage::Custom { kind, payload, .. } if kind == CHECKPOINT_KIND => payload.as_str(),
        _ => None,
    }
}

pub(crate) fn render_note(message: &AgentMessage) -> Option<AgentMessage> {
    let text = match message {
        AgentMessage::Custom { kind, payload, .. } if kind == NOTE_KIND => {
            payload.as_str()?.to_owned()
        }
        AgentMessage::Custom { kind, payload, .. } if kind == CHECKPOINT_KIND => {
            format!("{}\n\n{}", compaction::COMPACTION_MARKER, payload.as_str()?)
        }
        _ => return None,
    };
    Some(AgentMessage::Llm(Message::User(
        cupel_core::types::UserMessage {
            content: cupel_core::types::UserContentBody::Text(text),
            timestamp: 0,
        },
    )))
}

struct Preview<'a> {
    identity: &'a Value,
    header: &'a str,
    body: &'a str,
}

fn preview<'a>(result: &'a ToolResultMessage, checkout: &str) -> Option<Preview<'a>> {
    if result.is_error {
        return None;
    }
    let [ToolResultContent::Text(text)] = result.content.as_slice() else {
        return None;
    };
    let details = result.details.as_ref()?;
    let (identity, header, body) = match result.tool_name.as_str() {
        "read" if details.get("checkout")?.as_str()? == checkout => {
            let _ = details.get("path")?.as_str()?;
            let _ = details.get("revision")?.as_str()?;
            let _ = details.get("observation")?.as_str()?;
            let (header, body) = text.text.split_once("\n\n")?;
            (details, header, body)
        }
        "grep" => {
            let identity = details.get(SEARCH_IDENTITY)?;
            if identity.get("checkout")?.as_str()? != checkout {
                return None;
            }
            (identity, "", text.text.as_str())
        }
        "explore" | "code"
            if details.get("checkout")?.as_str()? == checkout
                && (result.tool_name == "explore" || read_only_code(result)) =>
        {
            details.get("searches")?.as_array()?;
            for read in details.get("reads")?.as_array()? {
                if read.get("checkout")?.as_str()? != checkout {
                    return None;
                }
                read.get("path")?.as_str()?;
                read.get("revision")?.as_str()?;
                read.get("observation")?.as_str()?;
            }
            (details, "", text.text.as_str())
        }
        _ => return None,
    };
    Some(Preview {
        identity,
        header,
        body,
    })
}

fn same_preview(left: &Preview<'_>, right: &Preview<'_>) -> bool {
    left.body == right.body
        && if left.header.is_empty() || right.header.is_empty() {
            left.identity == right.identity
        } else {
            // A fresh live observation can have a new ID after eviction or resume.
            // The new result retains its own header and all of its metadata.
            let (Some(left), Some(right)) = (left.identity.as_object(), right.identity.as_object())
            else {
                return false;
            };
            left.len() == right.len()
                && left
                    .iter()
                    .all(|(key, value)| key == "observation" || right.get(key) == Some(value))
        }
}

/// Rewrite only records in the closed prefix, after hooks have rendered the
/// request. Originals are selected from this request, not from an old index.
fn deduplicate(messages: &mut [Message], checkout: &str) {
    let mut originals: HashMap<_, Vec<(usize, &ToolResultMessage, Preview<'_>)>> = HashMap::new();
    let mut replacements = Vec::new();
    let mut labels = BTreeMap::new();
    let results = batch_ranges(messages, |message| Some(message))
        .filter(|range| complete_batch(messages[range.clone()].iter()).is_some())
        .flat_map(|range| range.skip(1));
    for index in results {
        let Message::ToolResult(result) = &messages[index] else {
            continue;
        };
        let Some(view) = preview(result, checkout) else {
            continue;
        };
        if view.body.len() < 256 {
            continue;
        }
        let entries = originals
            .entry((result.tool_name.as_str(), view.body))
            .or_default();
        if let Some((original_index, original, _)) = entries
            .iter()
            .find(|(_, _, earlier)| same_preview(&view, earlier))
        {
            let Some(id) = labels
                .get(original_index)
                .cloned()
                .or_else(|| observation_id(original))
            else {
                continue;
            };
            let header = if view.header.is_empty() {
                String::new()
            } else {
                format!("{}\n\n", view.header)
            };
            replacements.push((index, format!("{header}[Exact preview repeated from {id}]")));
            labels.insert(*original_index, id);
        } else {
            entries.push((index, result, view));
        }
    }
    for (index, id) in labels {
        if let Message::ToolResult(result) = &mut messages[index]
            && let [ToolResultContent::Text(text)] = result.content.as_mut_slice()
        {
            text.text.push_str(&format!("\n\n[Recorded preview {id}]"));
        }
    }
    for (index, text) in replacements {
        if let Message::ToolResult(result) = &mut messages[index] {
            result.content = vec![ToolResultContent::Text(TextContent::plain(text))];
        }
    }
}

/// A batch has exactly its own result for every call, in any execution order.
fn complete_batch<'a>(
    messages: impl IntoIterator<Item = &'a Message>,
) -> Option<(
    &'a cupel_core::types::AssistantMessage,
    Vec<&'a ToolResultMessage>,
)> {
    let mut messages = messages.into_iter();
    let Message::Assistant(assistant) = messages.next()? else {
        return None;
    };
    if assistant.stop_reason != StopReason::ToolUse {
        return None;
    }
    let mut calls = HashSet::new();
    for block in &assistant.content {
        if let AssistantContent::ToolCall(call) = block
            && !calls.insert((call.id.as_str(), call.name.as_str()))
        {
            return None;
        }
    }
    if calls.is_empty() {
        return None;
    }
    let mut results = Vec::new();
    for message in messages {
        let Message::ToolResult(result) = message else {
            return None;
        };
        if !calls.remove(&(result.tool_call_id.as_str(), result.tool_name.as_str())) {
            return None;
        }
        results.push(result);
    }
    calls.is_empty().then_some((assistant, results))
}

fn batch_id<'a>(messages: impl IntoIterator<Item = &'a Message>) -> Option<String> {
    let (assistant, results) = complete_batch(messages)?;
    let ids = results
        .into_iter()
        .map(|result| (!result.is_error).then(|| observation_id(result))?)
        .collect::<Option<Vec<_>>>()?;
    // Result IDs bind the exact recorded payloads. Assistant text and call
    // arguments are stable even if a provider requests stripping thinking or
    // the agent resets its usage anchors on resume.
    let content: Vec<_> = assistant
        .content
        .iter()
        .filter(|block| !matches!(block, AssistantContent::Thinking(_)))
        .collect();
    record_id(
        'T',
        &(assistant.timestamp, &assistant.response_id, content, ids),
    )
}

fn read_paths<'a>(
    result: &'a ToolResultMessage,
    checkout: &'a str,
) -> impl Iterator<Item = &'a str> {
    let reads = match (&result.details, result.tool_name.as_str()) {
        (Some(details), "read") => std::slice::from_ref(details),
        (Some(details), "explore") => details["reads"].as_array().map_or(&[][..], Vec::as_slice),
        (Some(details), "code") if read_only_code(result) => {
            details["reads"].as_array().map_or(&[][..], Vec::as_slice)
        }
        _ => &[],
    };
    reads.iter().filter_map(move |read| {
        (!result.is_error && read["checkout"] == checkout).then(|| read["path"].as_str())?
    })
}

pub(crate) struct Batch {
    pub range: Range<usize>,
    pub id: String,
}

pub(crate) fn project_checkpoint<'a>(
    messages: &[AgentMessage],
    summary: &str,
    batches: impl IntoIterator<Item = &'a Batch>,
) -> Vec<AgentMessage> {
    let mut projected = vec![note(CHECKPOINT_KIND, summary.to_owned())];
    let mut next = 0;
    for batch in batches {
        let kept = messages[next..batch.range.start]
            .iter()
            .filter(|m| checkpoint_text(m).is_none());
        projected.extend(kept.cloned());
        projected.push(archive_note(&batch.id, "Covered by the checkpoint."));
        next = batch.range.end;
    }
    let kept = messages[next..]
        .iter()
        .filter(|m| checkpoint_text(m).is_none());
    projected.extend(kept.cloned());
    projected
}

/// Rebuild the checkpoint projection from the append-only transcript. Resolve
/// only eligible, unambiguous IDs recorded before their checkpoint.
pub(crate) fn replay_checkpoints(messages: &mut Vec<AgentMessage>, checkout: &str) {
    if messages
        .iter()
        .any(|message| checkpoint_text(message).is_some())
    {
        return;
    }
    let records = messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| match message {
            AgentMessage::Metadata { kind, payload, .. }
                if kind == CHECKPOINT_RECORD && payload["checkout"].as_str() == Some(checkout) =>
            {
                Some((
                    index,
                    payload["summary"].as_str()?,
                    payload["covered"].as_array()?,
                ))
            }
            _ => None,
        });
    let mut records = records.peekable();
    if records.peek().is_none() {
        return;
    }
    let batches = eligible(messages, closed_prefix(messages), checkout);
    let mut by_id = HashMap::new();
    for batch in &batches {
        by_id
            .entry(batch.id.as_str())
            .and_modify(|slot| *slot = None)
            .or_insert(Some(batch));
    }
    let mut summary = None;
    let mut covered = HashSet::new();
    for (index, text, ids) in records {
        let resolved = ids.iter().map(|id| {
            let batch = by_id.get(id.as_str()?)?.as_ref()?;
            (batch.range.end <= index).then_some(batch.id.as_str())
        });
        let Some(ids): Option<Vec<_>> = resolved.collect() else {
            break;
        };
        if ids.is_empty() || text.trim().is_empty() {
            break;
        }
        covered.extend(ids);
        summary = Some(text);
    }
    if let Some(summary) = summary {
        let archived = batches
            .iter()
            .filter(|batch| covered.contains(batch.id.as_str()));
        *messages = project_checkpoint(messages, summary, archived);
    }
}

/// Iterate assistant/results without crossing a user or local record. Adjacent
/// tool results that don't belong to the batch make the whole group ineligible.
fn batch_ranges<'a, T>(
    messages: &'a [T],
    as_llm: impl Fn(&T) -> Option<&Message> + 'a,
) -> impl Iterator<Item = Range<usize>> + 'a {
    let mut next = 0;
    std::iter::from_fn(move || {
        while let Some(message) = messages.get(next) {
            let start = next;
            next += 1;
            if matches!(as_llm(message), Some(Message::Assistant(_))) {
                while matches!(
                    messages.get(next).and_then(&as_llm),
                    Some(Message::ToolResult(_))
                ) {
                    next += 1;
                }
                return Some(start..next);
            }
        }
        None
    })
}

fn as_llm(message: &AgentMessage) -> Option<&Message> {
    match message {
        AgentMessage::Llm(message) => Some(message),
        AgentMessage::Metadata { .. } | AgentMessage::Custom { .. } => None,
    }
}

/// The latest user input and the latest two turns are not rewritten. If the
/// latest user message starts a new assignment, earlier batches can still be
/// archived provided they're outside the recent tail.
pub(crate) fn closed_prefix(messages: &[AgentMessage]) -> usize {
    batch_ranges(messages, as_llm)
        .filter(|range| matches!(as_llm(&messages[range.start]), Some(Message::Assistant(a)) if !matches!(a.stop_reason, StopReason::Error | StopReason::Aborted)))
        .fold([0; RECENT_TURNS], |[_, last], range| [last, range.start])[0]
}

/// Sparse edits for a closed prefix. Normal appends do not rehash history.
pub(crate) struct Prefix {
    pub end: usize,
    pub edits: HashMap<usize, Vec<ToolResultContent>>,
    pub turn_labels: HashMap<usize, String>,
}

impl Prefix {
    pub(crate) fn new(messages: &[AgentMessage], checkout: &str) -> Self {
        let end = closed_prefix(messages);
        let mut projected: Vec<_> = messages[..end]
            .iter()
            .map(|message| {
                // Treat local records as boundaries, just as transcript restore does.
                as_llm(message).cloned().unwrap_or_else(|| {
                    Message::User(cupel_core::types::UserMessage {
                        content: cupel_core::types::UserContentBody::Text(String::new()),
                        timestamp: 0,
                    })
                })
            })
            .collect();
        deduplicate(&mut projected, checkout);
        let edits = projected
            .into_iter()
            .zip(&messages[..end])
            .enumerate()
            .filter_map(|(index, (rendered, original))| {
                let (Message::ToolResult(rendered), Some(Message::ToolResult(original))) =
                    (rendered, as_llm(original))
                else {
                    return None;
                };
                (rendered.content != original.content).then_some((index, rendered.content))
            })
            .collect();
        let turn_labels = eligible(messages, end, checkout)
            .into_iter()
            .map(|batch| {
                (
                    batch.range.end - 1,
                    format!("\n\n[Recorded turn {}]", batch.id),
                )
            })
            .collect();
        Self {
            end,
            edits,
            turn_labels,
        }
    }
}

pub(crate) fn eligible(messages: &[AgentMessage], end: usize, checkout: &str) -> Vec<Batch> {
    let mut latest = HashMap::new();
    for (index, message) in messages.iter().enumerate() {
        if let Some(Message::ToolResult(result)) = as_llm(message) {
            for path in read_paths(result, checkout) {
                latest.insert(path, index);
            }
        }
    }
    let mut batches = Vec::new();
    for range in batch_ranges(messages, as_llm) {
        if range.end > end {
            break;
        }
        if range.clone().skip(1).any(|index| {
            let Some(Message::ToolResult(result)) = as_llm(&messages[index]) else {
                return true;
            };
            preview(result, checkout).is_none()
                || read_paths(result, checkout).any(|path| latest.get(path) == Some(&index))
        }) {
            continue;
        }
        if let Some(id) = batch_id(messages[range.clone()].iter().filter_map(as_llm)) {
            batches.push(Batch { range, id });
        }
    }
    batches
}

fn valid_id(id: &str, prefix: char) -> bool {
    id.strip_prefix(prefix)
        .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn parse_hint(line: &str) -> Option<(Vec<&str>, &str)> {
    let (ids, progress) = line
        .strip_prefix(HINT)?
        .strip_suffix("]]")?
        .split_once(" | ")?;
    let progress = progress.trim();
    if progress.is_empty() || progress.len() > 240 || progress.chars().any(char::is_control) {
        return None;
    }
    let ids: Vec<_> = ids.split_ascii_whitespace().take(9).collect();
    (!ids.is_empty() && ids.len() <= 8 && ids.iter().all(|id| valid_id(id, 'T')))
        .then_some((ids, progress))
}

pub(crate) fn fold(
    messages: &[AgentMessage],
    end: usize,
    checkout: &str,
) -> Option<Vec<AgentMessage>> {
    let eligible = eligible(messages, end, checkout);
    let mut by_id = HashMap::new();
    for batch in &eligible {
        by_id
            .entry(batch.id.as_str())
            .and_modify(|slot| *slot = None)
            .or_insert(Some(batch));
    }
    let mut selected = BTreeMap::new();
    for (index, message) in messages.iter().enumerate() {
        let Some(Message::Assistant(assistant)) = as_llm(message) else {
            continue;
        };
        if !matches!(
            assistant.stop_reason,
            StopReason::Stop | StopReason::ToolUse
        ) {
            continue;
        }
        for block in &assistant.content {
            let AssistantContent::Text(text) = block else {
                continue;
            };
            for (ids, progress) in text.text.lines().filter_map(parse_hint) {
                let Some(batches) = ids
                    .iter()
                    .map(|id| by_id.get(id).copied().flatten())
                    .collect::<Option<Vec<_>>>()
                else {
                    continue;
                };
                let mut unique = HashSet::new();
                if batches.iter().any(|batch| {
                    batch.range.end > index
                        || selected.contains_key(&batch.range.start)
                        || !unique.insert(batch.range.start)
                }) {
                    continue;
                }
                for batch in batches {
                    let replacement = archive_note(&batch.id, progress);
                    let size: u64 = messages[batch.range.clone()]
                        .iter()
                        .map(compaction::estimate_message_tokens)
                        .sum();
                    if size > compaction::estimate_message_tokens(&replacement) {
                        selected.insert(batch.range.start, (batch.range.end, replacement));
                    }
                }
            }
        }
    }
    if selected.is_empty() {
        return None;
    }
    let mut folded = Vec::new();
    let mut next = 0;
    for (start, (end, replacement)) in selected {
        folded.extend_from_slice(&messages[next..start]);
        folded.push(replacement);
        next = end;
    }
    folded.extend_from_slice(&messages[next..]);
    Some(folded)
}

/// Recover only recorded model-visible content, not usage, signatures, or
/// local details. The caller must pass the durable transcript of this session.
/// Ambiguous IDs deliberately fail closed.
#[must_use]
pub fn restore(messages: &[AgentMessage], id: &str) -> Option<Vec<ToolResultContent>> {
    if valid_id(id, 'O') {
        let mut matches = messages.iter().filter_map(|message| match as_llm(message) {
            Some(Message::ToolResult(result)) if observation_id(result).as_deref() == Some(id) => {
                Some(result)
            }
            _ => None,
        });
        let result = matches.next()?;
        return matches.next().is_none().then(|| result.content.clone());
    }
    if !valid_id(id, 'T') {
        return None;
    }
    let mut matches = batch_ranges(messages, as_llm).filter(|range| {
        batch_id(messages[range.clone()].iter().filter_map(as_llm)).as_deref() == Some(id)
    });
    let range = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let mut restored = Vec::new();
    for message in messages[range].iter().filter_map(as_llm) {
        match message {
            Message::Assistant(assistant) => {
                for block in &assistant.content {
                    match block {
                        AssistantContent::Text(text) => {
                            restored.push(ToolResultContent::Text(TextContent::plain(&text.text)));
                        }
                        AssistantContent::ToolCall(call) => {
                            restored.push(ToolResultContent::Text(TextContent::plain(format!(
                                "[Recorded {} call: {}]",
                                call.name, call.arguments
                            ))));
                        }
                        AssistantContent::Thinking(_) => {}
                    }
                }
            }
            Message::ToolResult(result) => restored.extend_from_slice(&result.content),
            Message::User(_) => return None,
        }
    }
    Some(restored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cupel_core::types::{AssistantMessage, ToolCall, Usage};
    use serde_json::json;

    proptest::proptest! {
        #[test]
        fn prop_failed_or_mixed_code_never_becomes_a_reusable_read_preview(
            before in 0_usize..12, after in 0_usize..12, path in "[a-z]{1,15}",
        ) {
            let read = json!({"tool":"read", "status":"completed"});
            let mut operations = vec![read; before + after + 1];
            let mut result = ToolResultMessage {
                tool_call_id: "c".into(), tool_name: "code".into(), timestamp: 0, is_error: false,
                content: vec![ToolResultContent::Text(TextContent::plain("evidence"))],
                details: Some(json!({"checkout":"root", "searches":[], "codeOperations": operations,
                    "reads":[{"checkout":"root", "path":path, "revision":"r", "observation":"R1"}]})),
            };
            assert!(preview(&result, "root").is_some());
            assert!(preview(&result, "different").is_none());
            for (tool, status) in [("bash","completed"), ("apply_patch","completed"),
                ("read","failed"), ("grep","unconfirmed")] {
                operations[before] = json!({"tool":tool,"status":status});
                result.details.as_mut().unwrap()["codeOperations"] = json!(operations);
                assert!(preview(&result, "root").is_none());
            }
        }
    }

    #[test]
    fn repeated_code_reads_fold_but_mixed_operations_do_not() {
        const ROOT: &str = "/checkout";
        let assistant = |content, stop_reason| {
            AgentMessage::Llm(Message::Assistant(AssistantMessage {
                content,
                api: "fixture".into(),
                provider: "fixture".into(),
                model: "fixture".into(),
                response_model: None,
                response_id: None,
                replay_items: None,
                usage: Usage::default(),
                stop_reason,
                error_message: None,
                error_kind: None,
                timestamp: 0,
            }))
        };
        let mut history = Vec::new();
        for id in ["first", "mixed", "last"] {
            history.push(assistant(
                vec![AssistantContent::ToolCall(ToolCall {
                    id: id.into(),
                    name: "code".into(),
                    arguments: json!({"code":"read"}),
                    thought_signature: None,
                })],
                StopReason::ToolUse,
            ));
            let mut operations = vec![json!({"tool":"read","status":"completed"})];
            if id == "mixed" {
                operations.push(json!({"tool":"apply_patch","status":"completed"}));
            }
            history.push(AgentMessage::Llm(Message::ToolResult(ToolResultMessage {
                tool_call_id: id.into(), tool_name: "code".into(), timestamp: 0, is_error: false,
                content: vec![ToolResultContent::Text(TextContent::plain("evidence ".repeat(90)))],
                details: Some(json!({"checkout":ROOT,"searches":[],"reads":[{"checkout":ROOT,"path":"x","revision":"same","observation":"R1"}],"codeOperations":operations})),
            })));
        }
        let mut projected = history
            .iter()
            .filter_map(as_llm)
            .cloned()
            .collect::<Vec<_>>();
        deduplicate(&mut projected, ROOT);
        assert!(
            serde_json::to_string(&projected[5])
                .unwrap()
                .contains("Exact preview repeated")
        );
        assert_eq!(Some(&projected[3]), as_llm(&history[3]));
        let batches = eligible(&history, history.len(), ROOT);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].range, 0..2);
        history.push(assistant(
            vec![AssistantContent::Text(TextContent::plain(format!(
                "[[refold {} | inspected x]]",
                batches[0].id
            )))],
            StopReason::Stop,
        ));
        let folded = fold(&history, 6, ROOT).unwrap();
        assert_eq!(&folded[1..], &history[2..]);
    }
}
