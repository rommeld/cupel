//! The `apply_patch` tool, create, delete, rename and patch files with one `*** Begin
//! Patch` / `*** End Patch` envelope.
//!
//! A whole file overwrite is the bluntest possible edit, the model re emits every
//! line, and any slip is silently written out. A patch names its intent per file
//! (add, delete, update, move) and per hunk (context, removed, added), so the
//! tool can check each intent against the file before anything is written.
//!
//! The pieces, `patch_parser` turns the text into hunks,
//! `patch_update` applies update hunks to text, and this module is
//! the I/O shell around them. Unlike Codex's standalone `apply_patch` binary, which
//! writes hunk by hunk and leaves earlier hunks applied when a later one fails, this
//! tool follows Codex's tool handler, verify every hunk first (all reads, no writes),
//! then apply. A patch that does not match the files changes nothing.
//!
//! Every file the patch touches is locked for the whole verify and apply cycle.

use std::collections::HashMap;
use std::fs::Metadata;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use cupel_agent::types::{AgentTool, AgentToolResult, ToolError, ToolUpdateFn};
use cupel_core::types::{TextContent, ToolResultContent};

use crate::search::{resolve_to_root, source_locator};
use crate::source_observations::{SourceObservation, SourceObservations};
use crate::tools::file_queue::{lock_mutation_key, queue_key};
use crate::tools::patch_parser::{Hunk, parse_patch};
use crate::tools::patch_update::apply_chunks;
use crate::tools::text_diff::{
    detect_line_ending, generate_diff_string, normalize_to_lf, restore_line_endings, strip_bom,
};
use crate::undo::{self, RecordedEdit};

const DIFF_CONTEXT_LINES: usize = 4;
const NEW_FILE_PREVIEW_LINES: usize = 20;

/// What the model reads about the format. cupel cannot constrain decoding
/// with a grammar the way the OpenAI API does for Codex, so the description
/// has to teach the envelope itself (adapted from Codex's original
/// apply_patch instructions).
const DESCRIPTION: &str = "Create, delete, rename, or update files with one patch. The input is \
a text envelope (not JSON):\n\
\n\
*** Begin Patch\n\
*** Add File: docs/new.md\n\
+first line of the new file\n\
+second line\n\
*** Update File: src/app.py\n\
*** Move to: src/main.py\n\
@@ def greet():\n\
 unchanged context line (prefixed with a space)\n\
-old line\n\
+new line\n\
*** Delete File: obsolete.txt\n\
*** End Patch\n\
\n\
Every file section starts with '*** Add File: <path>' (every following line is a + line with \
the initial contents), '*** Delete File: <path>' (nothing follows), or '*** Update File: \
<path>'. '*** Move to: <new path>' may directly follow an Update header to rename the file. \
An update holds one or more hunks; each starts with '@@' (optionally followed by the \
enclosing function or class line to locate it) and every line inside starts with a space \
(context), '-' (removed), or '+' (added). Show 3 lines of context above and below each \
change. Use distinctive named '@@ <function>' anchors for nontrivial edits and repeated \
blocks; ambiguity at the best matching tier is rejected, never resolved by taking the first \
occurrence. Put '*** End of File' after a hunk that ends at the end of the file. A hunk with \
only '+' lines and no context is appended to the end of the file. Paths are relative to \
the working directory. Matching tiers are exact, trailing-whitespace-insensitive, \
surrounding-whitespace-insensitive, then normalized punctuation; ambiguity is checked at \
the strongest tier with matches. If any hunk does not match, the whole patch is rejected \
and no file is written. Optionally supply \
expectedObservations alongside input: an array of IDs returned by read or apply_patch, one \
per protected file (including move destinations or existing files overwritten by Add File). Each is a \
whole-file raw-byte revision precondition: stale, unavailable, wrong-checkout or unrelated \
observations reject the entire patch before writes. Unrelated edits also invalidate it. \
Use the written revision IDs for follow-up patches; they do not show file contents. Re-read \
after other mutations rather than weakening context. Hashes and patch locks do not isolate \
shell or editor writes. An I/O failure can leave earlier writes in place.";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApplyPatchArgs {
    input: String,
    #[serde(default)]
    expected_observations: Vec<String>,
}

pub struct ApplyPatchTool {
    cwd: PathBuf,
    undo: Option<Arc<crate::undo::UndoJournal>>,
    observations: Option<Arc<SourceObservations>>,
    observed_updates_only: bool,
}

impl ApplyPatchTool {
    #[must_use]
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            undo: None,
            observations: None,
            observed_updates_only: false,
        }
    }

    pub(crate) fn observed_updates_only(mut self) -> Self {
        self.observed_updates_only = true;
        self
    }

    #[must_use]
    pub fn with_undo(mut self, undo: Arc<crate::undo::UndoJournal>) -> Self {
        self.undo = undo.enabled().then_some(undo);
        self
    }

    #[must_use]
    pub fn with_observations(mut self, observations: Arc<SourceObservations>) -> Self {
        self.observations = Some(observations);
        self
    }

    /// Bind ids to the paths explicitly touched by this patch, before any
    /// writes. Do not silently ignore an expired id or a precondition for a
    /// different checkout/file. Aliased spellings still name the same file.
    async fn preconditions(
        &self,
        hunks: &[Hunk],
        ids: &[String],
    ) -> Result<HashMap<PathBuf, SourceObservation>, ToolError> {
        let mut expected = HashMap::new();
        if ids.is_empty() {
            return Ok(expected);
        }
        let store = self.observations.as_ref().ok_or(
            "Source observations are unavailable for this tool. Read with session-bound tools before retrying.",
        )?;
        let checkout = tokio::fs::canonicalize(&self.cwd).await.map_err(|error| {
            format!(
                "Could not identify patch checkout {}: {error}",
                self.cwd.display()
            )
        })?;
        let mut targets = Vec::new();
        for hunk in hunks {
            let path = match hunk {
                Hunk::AddFile { path, .. }
                | Hunk::DeleteFile { path }
                | Hunk::UpdateFile { path, .. } => path,
            };
            targets.push(resolve_to_root(path, &self.cwd));
            if let Hunk::UpdateFile {
                move_path: Some(destination),
                ..
            } = hunk
            {
                targets.push(resolve_to_root(destination, &self.cwd));
            }
        }
        targets.sort();
        targets.dedup();
        let mut keyed_targets = Vec::with_capacity(targets.len());
        for target in targets {
            let key = queue_key(&target).await;
            keyed_targets.push((target, key));
        }
        for id in ids {
            let observation = store.get(id).await?;
            if observation.checkout != checkout {
                return Err(format!("Source observation {id} belongs to a different checkout. Read the file in this checkout before retrying.").into());
            }
            let mut matched = false;
            for (target, key) in &keyed_targets {
                if *key == observation.path {
                    if expected
                        .insert(target.clone(), observation.clone())
                        .is_some()
                    {
                        return Err(format!("Multiple source observations supplied for {}. Supply one current observation per file.", target.display()).into());
                    }
                    matched = true;
                }
            }
            if !matched {
                return Err(format!("Source observation {id} does not identify a current patch target (it may have moved or disappeared). Read the intended file before retrying.").into());
            }
        }
        Ok(expected)
    }

    async fn target_lock_key(&self, path: &str) -> Result<PathBuf, ToolError> {
        let key = queue_key(&resolve_to_root(path, &self.cwd)).await;
        if key
            .components()
            .any(|component| component == Component::ParentDir)
        {
            return Err(format!("unresolved parent traversal in {path}: use a path without '..' through missing directories").into());
        }
        Ok(key)
    }

    /// Every absolute path the patch writes or removes, deduplicated with
    /// the file queue's identity key and sorted. Two hunks on one file are refused up front, as
    /// in Codex, applying them in sequence would make the second one
    /// operate on the first one's result, which the patch did not say.
    async fn lock_keys(&self, hunks: &[Hunk]) -> Result<Vec<PathBuf>, ToolError> {
        let mut targets: Vec<PathBuf> = Vec::new();
        for hunk in hunks {
            let source = match hunk {
                Hunk::AddFile { path, .. }
                | Hunk::DeleteFile { path }
                | Hunk::UpdateFile { path, .. } => path,
            };
            let target = self.target_lock_key(source).await?;
            if targets.contains(&target) {
                return Err(format!("multiple operations target {source}").into());
            }
            targets.push(target.clone());
            if let Hunk::UpdateFile {
                move_path: Some(destination),
                ..
            } = hunk
            {
                let destination_key = self.target_lock_key(destination).await?;
                if destination_key != target {
                    if targets.contains(&destination_key) {
                        return Err(format!("multiple operations target {destination}").into());
                    }
                    targets.push(destination_key);
                }
            }
        }
        targets.sort();
        Ok(targets)
    }

    /// Read and match, never write. Errors here mean the patch does not fit
    /// the files as they are.
    async fn verify(
        &self,
        hunk: &Hunk,
        expected: &HashMap<PathBuf, SourceObservation>,
    ) -> Result<Change, ToolError> {
        match hunk {
            Hunk::AddFile { path, contents } => {
                let absolute = resolve_to_root(path, &self.cwd);
                check_expected(&absolute, None, expected).await?;
                Ok(Change::Add {
                    path: absolute,
                    display: path.clone(),
                    content: contents.clone(),
                })
            }
            Hunk::DeleteFile { path } => {
                let absolute = resolve_to_root(path, &self.cwd);
                check_expected(&absolute, None, expected).await?;
                let metadata = tokio::fs::metadata(&absolute)
                    .await
                    .map_err(|e| format!("Failed to delete file {path}: {e}"))?;
                if metadata.is_dir() {
                    return Err(format!("Failed to delete file {path}: path is a directory").into());
                }
                Ok(Change::Delete {
                    path: absolute,
                    display: path.clone(),
                })
            }
            Hunk::UpdateFile {
                path,
                move_path,
                chunks,
            } => {
                let absolute = resolve_to_root(path, &self.cwd);
                let (bytes, metadata) = read_regular_file(&absolute)
                    .await
                    .map_err(|error| expected.get(&absolute).map_or_else(
                        || format!("Failed to read file to update {path}: {error}"),
                        |observation| format!("Observed source {} for {path} is unavailable: {error}. Read the current file before retrying.", observation.id),
                    ))?;
                check_expected(&absolute, Some(&bytes), expected).await?;
                let raw = String::from_utf8(bytes)
                    .map_err(|error| format!("Failed to read file to update {path}: {error}"))?;
                if let Some(destination) = move_path {
                    check_expected(&resolve_to_root(destination, &self.cwd), None, expected)
                        .await?;
                }
                // Match in BOM free, LF normalized space, restore both on
                // write.
                let (bom, text) = strip_bom(&raw);
                let ending = detect_line_ending(text);
                let old_text = normalize_to_lf(text);
                let new_text = apply_chunks(&old_text, chunks, path)?;
                let content = format!("{bom}{}", restore_line_endings(&new_text, ending));
                Ok(Change::Update {
                    path: absolute,
                    display: path.clone(),
                    move_to: move_path.as_ref().map(|destination| {
                        (resolve_to_root(destination, &self.cwd), destination.clone())
                    }),
                    old_text,
                    new_text,
                    content,
                    mode: undo::file_mode(&metadata),
                })
            }
        }
    }

    async fn record_written_revisions(
        &self,
        store: &SourceObservations,
        changes: &[Change],
    ) -> Result<Vec<SourceObservation>, ToolError> {
        let checkout = tokio::fs::canonicalize(&self.cwd).await.map_err(|error| {
            format!(
                "could not identify checkout {}: {error}",
                self.cwd.display()
            )
        })?;
        let mut observations = Vec::new();
        for change in changes {
            let (path, content) = match change {
                Change::Add { path, content, .. } => (path, content),
                Change::Update {
                    path,
                    move_to,
                    content,
                    ..
                } => (
                    move_to
                        .as_ref()
                        .map_or(path, |(destination, _)| destination),
                    content,
                ),
                Change::Delete { .. } => continue,
            };
            let identity = tokio::fs::canonicalize(path).await.map_err(|error| {
                format!(
                    "could not identify written file {}: {error}",
                    path.display()
                )
            })?;
            observations.push(
                store
                    .record(&checkout, &identity, content.as_bytes())
                    .await?,
            );
        }
        Ok(observations)
    }
}

/// One verified file operation, all reading and matching is done, only
/// the write is left. `display` is the path as the patch spelled it, the
/// model and the transcript see that spelling, never the absolute path.
enum Change {
    Add {
        path: PathBuf,
        display: String,
        content: String,
    },
    Delete {
        path: PathBuf,
        display: String,
    },
    Update {
        path: PathBuf,
        display: String,
        move_to: Option<(PathBuf, String)>,
        old_text: String,
        new_text: String,
        content: String,
        mode: u32,
    },
}

#[async_trait::async_trait]
impl AgentTool for ApplyPatchTool {
    fn name(&self) -> &str {
        "apply_patch"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "input": {
                    "type": "string",
                    "description": "The full patch text, from '*** Begin Patch' to '*** End Patch'"
                },
                "expectedObservations": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Optional revision IDs from read or apply_patch, one per protected file. Whole-file revision checks reject stale or unavailable source before any writes. Omit for ordinary path-based patches."
                }
            },
            "required": ["input"]
        })
    }

    /// `apply_patch A new.txt, M src/main.rs, D old.txt` the diff below the
    /// header shows what changed, so the header lists where, git style.
    fn describe_call(&self, args: &Value) -> String {
        let Some(hunks) = args
            .get("input")
            .and_then(Value::as_str)
            .and_then(|input| parse_patch(input).ok())
            .filter(|hunks| !hunks.is_empty())
        else {
            return self.name().to_string();
        };
        const SHOWN: usize = 3;
        let mut listed: Vec<String> = hunks
            .iter()
            .take(SHOWN)
            .map(|hunk| format!("{} {}", status_letter(hunk), hunk.path()))
            .collect();
        if hunks.len() > SHOWN {
            listed.push(format!("(+{} more)", hunks.len() - SHOWN));
        }
        format!("apply_patch {}", listed.join(", "))
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        args: Value,
        cancel: CancellationToken,
        _on_update: Option<ToolUpdateFn>,
    ) -> Result<AgentToolResult, ToolError> {
        let args: ApplyPatchArgs = serde_json::from_value(args)?;
        let hunks = parse_patch(&args.input).map_err(|e| e.to_string())?;
        if hunks.is_empty() {
            return Err("No files were modified.".into());
        }
        if self.observed_updates_only
            && (self.undo.is_none()
                || hunks.iter().any(|hunk| {
                    !matches!(
                        hunk,
                        Hunk::UpdateFile {
                            move_path: None,
                            ..
                        }
                    )
                }))
        {
            return Err(
                "Scripted patches require an undo journal and may only update existing files"
                    .into(),
            );
        }

        // Lock every file the patch touches, in one global order, before
        // reading anything, the verify step must see the same bytes the
        // apply step overwrites, and two patches on overlapping files must
        // not deadlock (sorted acquisition means no cycles).
        let mut recording = match &self.undo {
            Some(undo) => Some(undo.lock().await),
            None => None,
        };
        let guards = Arc::new(lock_all(self.lock_keys(&hunks).await?).await);
        if cancel.is_cancelled() {
            return Err("Operation aborted".into());
        }

        let expected = self
            .preconditions(&hunks, &args.expected_observations)
            .await?;
        if self.observed_updates_only {
            let checkout = tokio::fs::canonicalize(&self.cwd).await?;
            for hunk in &hunks {
                let path = resolve_to_root(hunk.path(), &self.cwd);
                if !expected.contains_key(&path)
                    || !tokio::fs::canonicalize(&path).await?.starts_with(&checkout)
                {
                    return Err("Scripted patches require a current observation for every file inside the checkout".into());
                }
            }
        }
        let mut changes: Vec<Change> = Vec::with_capacity(hunks.len());
        for hunk in &hunks {
            changes.push(self.verify(hunk, &expected).await?);
            if cancel.is_cancelled() {
                return Err("Operation aborted".into());
            }
        }
        let mut warning = None;
        if let Some(recording) = &mut recording {
            let mut edits = Vec::new();
            for change in &changes {
                match change {
                    Change::Add { path, content, .. } => {
                        edits.push(RecordedEdit::new(path, Some(content.as_bytes())));
                    }
                    Change::Delete { path, .. } => edits.push(RecordedEdit::new(path, None)),
                    Change::Update {
                        path,
                        move_to,
                        content,
                        mode,
                        ..
                    } => {
                        let mut target = path;
                        if let Some((destination, _)) = move_to {
                            if path != destination
                                && queue_key(path).await == queue_key(destination).await
                            {
                                return Err("tracked patches do not support aliased renames".into());
                            }
                            if path != destination {
                                edits.push(RecordedEdit::new(path, None));
                                target = destination;
                            }
                        }
                        edits.push(
                            RecordedEdit::new(target, Some(content.as_bytes())).with_mode(*mode),
                        );
                    }
                }
            }
            warning = recording.prepare(&edits)?;
        }

        for change in &changes {
            if let Err(error) = apply(change, &guards).await {
                let error: ToolError = format!(
                    "Patch application I/O failure: {error}\nEarlier writes may already have occurred; inspect the workspace before retrying."
                ).into();
                if let Some(recording) = &mut recording {
                    match recording.finish() {
                        Ok(notice) => warning = warning.or(notice),
                        Err(journal_error) => {
                            return Err(format!("{error}; undo journal: {journal_error}").into());
                        }
                    }
                }
                return Err(match warning {
                    Some(warning) => format!("{error}\nWarning: {warning}").into(),
                    None => error,
                });
            }
        }
        if let Some(recording) = &mut recording {
            warning = warning.or(recording.finish().map_err(|error| {
                format!("Patch writes completed, but undo bookkeeping failed: {error}. Inspect the workspace before retrying.")
            })?);
        }

        let (changes, mut diff, mut summary) = tokio::task::spawn_blocking(move || {
            let mut diff = String::new();
            let (mut added, mut modified, mut deleted) = (Vec::new(), Vec::new(), Vec::new());
            for change in &changes {
                match change {
                    Change::Add {
                        display, content, ..
                    } => {
                        diff.push_str(&added_file_diff(display, content));
                        added.push(display.clone());
                    }
                    Change::Delete { display, .. } => {
                        diff.push_str(&format!("D {display}\n"));
                        deleted.push(display.clone());
                    }
                    Change::Update {
                        display,
                        move_to,
                        old_text,
                        new_text,
                        ..
                    } => {
                        let target = move_to
                            .as_ref()
                            .map_or(display.clone(), |(_, destination)| destination.clone());
                        diff.push_str(&match move_to {
                            Some((_, destination)) => format!("M {display} -> {destination}\n"),
                            None => format!("M {display}\n"),
                        });
                        diff.push_str(
                            &generate_diff_string(old_text, new_text, DIFF_CONTEXT_LINES).diff,
                        );
                        diff.push('\n');
                        modified.push(target);
                    }
                }
            }
            // Codex's summary, verbatim, the models know it.
            let mut summary = String::from("Success. Updated the following files:");
            for (letter, paths) in [('A', &added), ('M', &modified), ('D', &deleted)] {
                for path in paths {
                    summary.push_str(&format!("\n{letter} {path}"));
                }
            }
            (changes, diff, summary)
        })
        .await?;
        if let Some(warning) = warning {
            summary.push_str(&format!("\nWarning: {warning}"));
            // Frontends display the diff instead of the summary. Put the same
            // one-time notice first so it remains visible in a short preview.
            diff.insert_str(0, &format!("Warning: {warning}\n"));
        }
        let mut details = json!({ "diff": diff.trim_end() });
        if let Some(store) = &self.observations {
            let written = self.record_written_revisions(store, &changes).await.map_err(|error| {
                format!("Patch writes completed, but recording source observations failed: {error}. Inspect the workspace before retrying.")
            })?;
            let mut observations = Vec::with_capacity(written.len());
            for observation in written {
                let path = source_locator(&observation.path, &observation.checkout);
                summary.push_str(&format!("\nWritten revision {} {path:?}", observation.id));
                observations.push(json!({ "path": path, "observation": observation.id }));
            }
            details["observations"] = json!(observations);
        }
        Ok(AgentToolResult {
            content: vec![ToolResultContent::Text(TextContent::plain(summary))],
            details: Some(details),
            terminate: false,
        })
    }
}

async fn check_expected(
    path: &Path,
    raw: Option<&[u8]>,
    expected: &HashMap<PathBuf, SourceObservation>,
) -> Result<(), ToolError> {
    let Some(observation) = expected.get(path) else {
        return Ok(());
    };
    let unavailable = |error| {
        format!(
            "Observed source {} for {} is unavailable: {error}. Read the current file before retrying.",
            observation.id,
            path.display()
        )
    };
    let identity = tokio::fs::canonicalize(path).await.map_err(unavailable)?;
    let bytes;
    let raw = match raw {
        Some(raw) => raw,
        None => {
            (bytes, _) = read_regular_file(path).await.map_err(unavailable)?;
            &bytes
        }
    };
    observation.check(&identity, raw)?;
    Ok(())
}

async fn read_regular_file(path: &Path) -> io::Result<(Vec<u8>, Metadata)> {
    let metadata = tokio::fs::metadata(path).await?;
    if !metadata.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok((tokio::fs::read(path).await?, metadata))
}

type FileLocks = Vec<tokio::sync::OwnedMutexGuard<()>>;

async fn lock_all(keys: Vec<PathBuf>) -> FileLocks {
    let mut guards = Vec::with_capacity(keys.len());
    for key in keys {
        guards.push(lock_mutation_key(key).await);
    }
    guards
}

async fn replace_file(
    path: &Path,
    display: &str,
    content: &str,
    mode: Option<u32>,
    guards: &Arc<FileLocks>,
) -> Result<(), ToolError> {
    let path = path.to_path_buf();
    let bytes = content.as_bytes().to_vec();
    let guards = Arc::clone(guards);
    tokio::task::spawn_blocking(move || {
        let result = undo::patch_write(&path, &bytes, mode);
        drop(guards);
        result
    })
    .await?
    .map_err(|error| format!("failed to write {display}: {error}"))?;
    Ok(())
}

/// The write step. Like Codex, an I/O failure here leaves the changes
/// before it in place, the error names the file, and the model can read
/// it back.
async fn apply(change: &Change, guards: &Arc<FileLocks>) -> Result<(), ToolError> {
    match change {
        Change::Add {
            path,
            display,
            content,
        } => replace_file(path, display, content, None, guards).await,
        Change::Delete { path, display } => tokio::fs::remove_file(path)
            .await
            .map_err(|e| format!("Failed to delete file {display}: {e}").into()),
        Change::Update {
            path,
            display,
            move_to: None,
            content,
            mode,
            ..
        } => replace_file(path, display, content, Some(*mode), guards).await,
        Change::Update {
            path,
            display,
            move_to: Some((destination, destination_display)),
            content,
            mode,
            ..
        } => {
            if queue_key(path).await == queue_key(destination).await {
                replace_file(path, display, content, Some(*mode), guards).await?;
                return tokio::fs::rename(path, destination).await.map_err(|e| {
                    format!("Failed to rename {display} to {destination_display}: {e}").into()
                });
            }
            replace_file(
                destination,
                destination_display,
                content,
                Some(*mode),
                guards,
            )
            .await?;
            tokio::fs::remove_file(path)
                .await
                .map_err(|e| format!("Failed to remove original {display}: {e}"))?;
            Ok(())
        }
    }
}

fn status_letter(hunk: &Hunk) -> char {
    match hunk {
        Hunk::AddFile { .. } => 'A',
        Hunk::DeleteFile { .. } => 'D',
        Hunk::UpdateFile { .. } => 'M',
    }
}

/// `A path` plus the first lines of the new file as `+` rows.
fn added_file_diff(display: &str, content: &str) -> String {
    let full = generate_diff_string("", content, DIFF_CONTEXT_LINES).diff;
    let mut lines = full.lines();
    let mut out = format!("A {display}\n");
    for line in lines.by_ref().take(NEW_FILE_PREVIEW_LINES) {
        out.push_str(line);
        out.push('\n');
    }
    let hidden = lines.count();
    if hidden > 0 {
        out.push_str(&format!("  ... ({hidden} more lines)\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory per test so file assertions cannot see each
    /// other's leftovers.
    fn temp_root(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("cupel-apply-patch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(root: &Path, relative: &str, content: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn read(root: &Path, relative: &str) -> String {
        std::fs::read_to_string(root.join(relative)).unwrap()
    }

    async fn run(root: &Path, patch: &str) -> Result<AgentToolResult, ToolError> {
        ApplyPatchTool::new(root)
            .execute(
                "call_1",
                json!({"input": patch}),
                CancellationToken::new(),
                None,
            )
            .await
    }

    fn text_of(result: &AgentToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|c| match c {
                ToolResultContent::Text(t) => Some(t.text.clone()),
                ToolResultContent::Image(_) => None,
            })
            .collect()
    }

    fn diff_of(result: &AgentToolResult) -> String {
        result.details.as_ref().unwrap()["diff"]
            .as_str()
            .unwrap()
            .to_string()
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(24))]
        #[test]
        fn prop_aliases_agree_before_and_after_creation_and_cannot_double_write(
            name in "file-[a-z]{1,8}[.]txt", depth in 1_usize..6,
        ) {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let alias = format!("{}{name}", "./".repeat(depth));
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                let key = queue_key(&root.join(&name)).await;
                assert_eq!(queue_key(&root.join(&alias)).await, key);
                let conflict = format!("*** Begin Patch\n*** Add File: other\n+unrelated\n*** Add File: {name}\n+one\n*** Add File: {alias}\n+two\n*** End Patch");
                assert!(run(root, &conflict).await.is_err());
                assert!(!root.join("other").exists() && !root.join(&name).exists());
                write(root, &name, "old\n");
                assert_eq!(queue_key(&root.join(&alias)).await, key);
                let rename = format!("*** Begin Patch\n*** Update File: {name}\n*** Move to: {alias}\n@@\n-old\n+new\n*** End Patch");
                run(root, &rename).await.unwrap();
                assert_eq!(read(root, &name), "new\n");
            });
        }
    }

    #[test]
    fn describe_call_lists_the_files_git_style() {
        let tool = ApplyPatchTool::new("/tmp");
        let patch = "*** Begin Patch\n*** Add File: nested/new.txt\n+created\n*** Delete File: delete.txt\n*** Update File: modify.txt\n*** Move to: moved.txt\n@@\n-line2\n+changed\n*** End Patch";
        assert_eq!(
            tool.describe_call(&json!({"input": patch})),
            "apply_patch A nested/new.txt, D delete.txt, M moved.txt"
        );
        let four = "*** Begin Patch\n*** Delete File: a\n*** Delete File: b\n*** Delete File: c\n*** Delete File: d\n*** End Patch";
        assert_eq!(
            tool.describe_call(&json!({"input": four})),
            "apply_patch D a, D b, D c, (+1 more)"
        );
        assert_eq!(
            tool.describe_call(&json!({"input": "garbage"})),
            "apply_patch"
        );
        assert_eq!(tool.describe_call(&json!({})), "apply_patch");
    }

    #[tokio::test]
    async fn multiple_operations_in_one_patch() {
        // Codex fixture 002.
        let root = temp_root("multiple");
        write(&root, "delete.txt", "obsolete\n");
        write(&root, "modify.txt", "line1\nline2\n");
        let result = run(
            &root,
            "*** Begin Patch\n*** Add File: nested/new.txt\n+created\n*** Delete File: delete.txt\n*** Update File: modify.txt\n@@\n-line2\n+changed\n*** End Patch",
        )
        .await
        .unwrap();
        assert_eq!(read(&root, "nested/new.txt"), "created\n");
        assert!(!root.join("delete.txt").exists());
        assert_eq!(read(&root, "modify.txt"), "line1\nchanged\n");
        assert_eq!(
            text_of(&result),
            "Success. Updated the following files:\nA nested/new.txt\nM modify.txt\nD delete.txt"
        );
        let diff = diff_of(&result);
        assert_eq!(
            diff,
            "A nested/new.txt\n+1 created\nD delete.txt\nM modify.txt\n 1 line1\n-2 line2\n+2 changed",
            "got:\n{diff}"
        );
    }

    #[tokio::test]
    async fn move_creates_directories_and_overwrites_the_destination() {
        // Codex fixtures 004 and 010.
        let root = temp_root("move");
        write(&root, "old/name.txt", "from\n");
        write(&root, "old/other.txt", "unrelated file\n");
        write(&root, "renamed/dir/name.txt", "existing\n");
        let result = run(
            &root,
            "*** Begin Patch\n*** Update File: old/name.txt\n*** Move to: renamed/dir/name.txt\n@@\n-from\n+new\n*** End Patch",
        )
        .await
        .unwrap();
        assert!(!root.join("old/name.txt").exists());
        assert_eq!(read(&root, "old/other.txt"), "unrelated file\n");
        assert_eq!(read(&root, "renamed/dir/name.txt"), "new\n");
        assert_eq!(
            text_of(&result),
            "Success. Updated the following files:\nM renamed/dir/name.txt"
        );
        assert!(diff_of(&result).starts_with("M old/name.txt -> renamed/dir/name.txt\n"));
    }

    #[tokio::test]
    async fn move_to_the_same_file_preserves_the_updated_content() {
        for (name, destination) in [("same-path", "name.txt"), ("same-key", "./name.txt")] {
            let root = temp_root(name);
            write(&root, "name.txt", "old\n");
            assert_eq!(
                queue_key(&root.join("name.txt")).await,
                queue_key(&root.join(destination)).await
            );
            let result = run(
                &root,
                &format!("*** Begin Patch\n*** Update File: name.txt\n*** Move to: {destination}\n@@\n-old\n+new\n*** End Patch"),
            )
            .await
            .unwrap();
            assert_eq!(read(&root, "name.txt"), "new\n");
            assert_eq!(read(&root, destination), "new\n");
            assert_eq!(
                text_of(&result),
                format!("Success. Updated the following files:\nM {destination}")
            );
        }
    }

    #[tokio::test]
    async fn move_can_change_only_the_filename_case() {
        let root = temp_root("case-only");
        write(&root, "Name.txt", "old\n");
        run(
            &root,
            "*** Begin Patch\n*** Update File: Name.txt\n*** Move to: name.txt\n@@\n-old\n+new\n*** End Patch",
        )
        .await
        .unwrap();
        assert_eq!(read(&root, "name.txt"), "new\n");
        // exists() cannot distinguish the two spellings on case insensitive
        // filesystems, inspect the directory entry to verify the rename.
        let names: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("name.txt")]);
    }

    #[tokio::test]
    async fn move_destinations_refuse_other_operations_before_any_write() {
        let move_section =
            "*** Update File: source.txt\n*** Move to: destination.txt\n@@\n-source\n+moved\n";
        let other_sections = [
            "*** Add File: destination.txt\n+replacement\n",
            "*** Delete File: destination.txt\n",
            "*** Update File: destination.txt\n@@\n-existing\n+replacement\n",
            "*** Update File: other.txt\n*** Move to: destination.txt\n@@\n-other\n+replacement\n",
        ];
        for (name, existing) in [
            ("move-conflicts-new", false),
            ("move-conflicts-existing", true),
        ] {
            let root = temp_root(name);
            write(&root, "source.txt", "source\n");
            write(&root, "other.txt", "other\n");
            if existing {
                write(&root, "destination.txt", "existing\n");
            }
            for other in other_sections {
                for sections in [
                    format!("{move_section}{other}"),
                    format!("{other}{move_section}"),
                ] {
                    let err = run(
                        &root,
                        &format!("*** Begin Patch\n*** Add File: created.txt\n+created\n{sections}*** End Patch"),
                    )
                    .await
                    .unwrap_err();
                    assert_eq!(
                        err.to_string(),
                        "multiple operations target destination.txt"
                    );
                    assert_eq!(read(&root, "source.txt"), "source\n");
                    assert_eq!(read(&root, "other.txt"), "other\n");
                    if existing {
                        assert_eq!(read(&root, "destination.txt"), "existing\n");
                    } else {
                        assert!(!root.join("destination.txt").exists());
                    }
                    assert!(!root.join("created.txt").exists());
                }
            }
        }
    }

    #[tokio::test]
    async fn add_overwrites_an_existing_file() {
        // Codex fixture 011.
        let root = temp_root("overwrite");
        write(&root, "duplicate.txt", "old content\n");
        run(
            &root,
            "*** Begin Patch\n*** Add File: duplicate.txt\n+new content\n*** End Patch",
        )
        .await
        .unwrap();
        assert_eq!(read(&root, "duplicate.txt"), "new content\n");
    }

    #[tokio::test]
    async fn missing_files_and_directories_are_rejected_before_any_write() {
        // Codex fixtures 007, 009, 012 and (with a twist) 015, Codex's
        // binary leaves created.txt behind, this tool verifies first.
        let root = temp_root("reject");
        write(&root, "foo.txt", "stable\n");
        write(&root, "dir/foo.txt", "stable\n");
        let err = run(
            &root,
            "*** Begin Patch\n*** Delete File: missing.txt\n*** End Patch",
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Failed to delete file missing.txt: "),
            "{err}"
        );
        let err = run(
            &root,
            "*** Begin Patch\n*** Update File: missing.txt\n@@\n-old\n+new\n*** End Patch",
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Failed to read file to update missing.txt: "),
            "{err}"
        );
        let err = run(
            &root,
            "*** Begin Patch\n*** Delete File: dir\n*** End Patch",
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Failed to delete file dir: path is a directory"
        );
        let err = run(
            &root,
            "*** Begin Patch\n*** Add File: created.txt\n+hello\n*** Update File: missing.txt\n@@\n-old\n+new\n*** End Patch",
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("missing.txt"), "{err}");
        assert!(
            !root.join("created.txt").exists(),
            "verify-then-apply: nothing written"
        );
        assert_eq!(read(&root, "foo.txt"), "stable\n");
    }

    #[tokio::test]
    async fn context_mismatch_and_empty_patch_are_errors() {
        // Codex fixtures 005 and 006.
        let root = temp_root("mismatch");
        write(&root, "modify.txt", "line1\nline2\n");
        let err = run(
            &root,
            "*** Begin Patch\n*** Update File: modify.txt\n@@\n-missing\n+changed\n*** End Patch",
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string().lines().next().unwrap(),
            "Failed to find expected lines in modify.txt:"
        );
        assert!(
            err.to_string()
                .contains("Nearby actual source:\n1: line1\n2: line2")
        );
        assert_eq!(read(&root, "modify.txt"), "line1\nline2\n");
        let err = run(&root, "*** Begin Patch\n*** End Patch")
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "No files were modified.");
        let err = run(&root, "not a patch").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid patch: The first line of the patch must be '*** Begin Patch'"
        );
    }

    #[tokio::test]
    async fn two_hunks_on_one_file_are_refused() {
        let root = temp_root("duplicate");
        write(&root, "a.txt", "one\n");
        let err = run(
            &root,
            "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+two\n*** Update File: ./a.txt\n@@\n-two\n+three\n*** End Patch",
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "multiple operations target ./a.txt");
        assert_eq!(read(&root, "a.txt"), "one\n");
    }

    #[tokio::test]
    async fn ambiguous_target_rejects_the_entire_patch_before_writing() {
        let root = temp_root("ambiguous");
        write(
            &root,
            "f.py",
            "def first():\n    old()\n\ndef second():\n    old()\n",
        );
        let patch = "*** Begin Patch\n*** Add File: created.txt\n+created\n*** Update File: f.py\n@@\n-    old()\n+    new()\n*** End Patch";
        let error = run(&root, patch).await.unwrap_err().to_string();
        assert!(error.contains("Ambiguous target in f.py"), "{error}");
        assert!(!root.join("created.txt").exists());
        assert_eq!(
            read(&root, "f.py"),
            "def first():\n    old()\n\ndef second():\n    old()\n"
        );
        run(&root, &patch.replace("@@\n", "@@ def second():\n"))
            .await
            .unwrap();
        assert_eq!(
            read(&root, "f.py"),
            "def first():\n    old()\n\ndef second():\n    new()\n"
        );
    }

    #[tokio::test]
    async fn application_io_failure_explicitly_warns_about_partial_writes() {
        let root = temp_root("partial-io");
        write(&root, "blocked", "not a directory\n");
        let error = run(&root, "*** Begin Patch\n*** Add File: created.txt\n+created\n*** Add File: blocked/child.txt\n+child\n*** End Patch").await.unwrap_err().to_string();
        assert!(error.contains("Patch application I/O failure"), "{error}");
        assert!(
            error.contains("Earlier writes may already have occurred"),
            "{error}"
        );
        assert_eq!(read(&root, "created.txt"), "created\n");
    }

    #[tokio::test]
    async fn crlf_and_bom_survive_an_update() {
        // Codex fixture 023, plus the BOM round trip edit already does.
        let root = temp_root("crlf");
        write(&root, "lines.txt", "\u{FEFF}one\r\ntwo\r\nthree\r\n");
        run(
            &root,
            "*** Begin Patch\n*** Update File: lines.txt\n@@\n-one\n+ONE\n two\n+between\n three\n*** End Patch",
        )
        .await
        .unwrap();
        assert_eq!(
            read(&root, "lines.txt"),
            "\u{FEFF}ONE\r\ntwo\r\nbetween\r\nthree\r\n"
        );
    }

    #[tokio::test]
    async fn long_new_files_are_previewed_in_the_diff() {
        let root = temp_root("preview");
        let body = (1..=25)
            .map(|i| format!("+line {i}\n"))
            .collect::<Vec<_>>()
            .concat();
        let result = run(
            &root,
            &format!("*** Begin Patch\n*** Add File: big.txt\n{body}*** End Patch"),
        )
        .await
        .unwrap();
        let diff = diff_of(&result);
        assert!(diff.starts_with("A big.txt\n+ 1 line 1\n"), "got:\n{diff}");
        assert!(
            diff.ends_with("+20 line 20\n  ... (5 more lines)"),
            "got:\n{diff}"
        );
        assert_eq!(read(&root, "big.txt").lines().count(), 25);
    }
}
