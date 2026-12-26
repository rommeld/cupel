//! The `read` tool.
//!
//! Text files stream back with head truncation (2000 lines / 50 KB) and
//! *actionable* continuation notices. "use offset=N to continue" teaches
//! the model how to page through big files instead of giving up. Images are
//! detected by extension, checked for matching signatures and a 4 MiB size
//! limit, and returned as base64 attachments, the core
//! transform layer already downgrades them to a text placeholder for models
//! without vision, so the tool doesn't need to know the active model.

use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine as _;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt as _;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use cupel_agent::types::{AgentTool, AgentToolResult, ToolError, ToolUpdateFn};
use cupel_core::types::{ImageContent, TextContent, ToolResultContent};

use crate::instruction_cache::InstructionCache;
use crate::search::{resolve_to_root, source_locator};
use crate::source_observations::SourceObservations;
use crate::tools::read_text;
use crate::truncate::{DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, TruncatedBy, format_size};

// Leave headroom below providers' per image limits (Anthropic, 5 MiB).
const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReadArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Clone, Copy)]
struct SourceRange {
    start: usize,
    end: usize,
}

fn observation_header(
    id: &str,
    path: &str,
    range: Option<SourceRange>,
    total_lines: usize,
) -> String {
    let Some(SourceRange { start, end }) = range else {
        return format!("[Observation: {id} {path:?} none; no source returned]");
    };
    let coverage = if start == 1 && end == total_lines {
        "complete file"
    } else {
        "partial file"
    };
    format!("[Observation: {id} {path:?} {start}-{end}/{total_lines}; {coverage}]")
}

/// Map a file extension to a provider supported image MIME type.
fn image_mime_type(path: &std::path::Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// Recognize the full magic signature, not just a filename or partial prefix.
pub(crate) fn image_mime_type_from_bytes(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("image/gif"),
        bytes if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") => {
            Some("image/webp")
        }
        _ => None,
    }
}

fn image_size_error(path: &str, size: u64) -> Option<String> {
    (size > MAX_IMAGE_BYTES as u64).then(|| {
        format!(
            "Image file {path} is too large ({size} bytes; limit: {}). \
             Resize or compress the image before reading it.",
            format_size(MAX_IMAGE_BYTES)
        )
    })
}

pub struct ReadTool {
    cwd: PathBuf,
    description: String,
    observations: Arc<SourceObservations>,
    instructions: Option<Arc<Mutex<InstructionCache>>>,
}

impl ReadTool {
    #[must_use]
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            observations: Arc::new(SourceObservations::new()),
            instructions: None,
            description: format!(
                "Read the contents of a file. Supports text files and images (jpg, png, gif, \
                 webp). Images up to 4 MiB with matching file signatures are sent as \
                 attachments; resize or compress larger images first. For text files, output \
                 is truncated to \
                 {DEFAULT_MAX_LINES} lines or {}KB (whichever is hit first). Use offset/limit \
                 for large files. When you need the full file, continue with offset until \
                 complete. Text results show a source observation ID, path, returned range, and \
                 coverage. Supply the ID in apply_patch's expectedObservations for a whole-file \
                 stale-source check. IDs are session-local. Re-read if an ID expires.",
                DEFAULT_MAX_BYTES / 1024
            ),
        }
    }

    #[must_use]
    pub fn with_observations(mut self, observations: Arc<SourceObservations>) -> Self {
        self.observations = observations;
        self
    }

    #[must_use]
    pub(crate) fn with_instructions(mut self, instructions: Arc<Mutex<InstructionCache>>) -> Self {
        self.instructions = Some(instructions);
        self
    }
}

#[async_trait::async_trait]
impl AgentTool for ReadTool {
    fn name(&self) -> &str {
        "read"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to read (relative or absolute)"
                },
                "offset": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Line number to start reading from (1-indexed)"
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Maximum number of lines to read"
                }
            },
            "required": ["path"]
        })
    }

    /// `read <path>` plus the requested line range.
    fn describe_call(&self, args: &Value) -> String {
        let Some(path) = args.get("path").and_then(Value::as_str) else {
            return self.name().to_string();
        };
        let offset = args.get("offset").and_then(Value::as_u64);
        let limit = args.get("limit").and_then(Value::as_u64);
        if offset.is_none() && limit.is_none() {
            return format!("read {path}");
        }
        let start = offset.unwrap_or(1);

        match limit {
            Some(limit) => format!(
                "read {path}:{start}-{}",
                start.saturating_add(limit).saturating_sub(1)
            ),
            None => format!("read {path}:{start}"),
        }
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        args: Value,
        cancel: CancellationToken,
        _on_update: Option<ToolUpdateFn>,
    ) -> Result<AgentToolResult, ToolError> {
        let (content, details) = match ReadOutput::fetch(self, args, cancel, None).await? {
            ReadOutput::Image(image) => (
                vec![
                    ToolResultContent::Text(TextContent::plain(format!(
                        "Read image file [{}]",
                        image.mime_type
                    ))),
                    ToolResultContent::Image(image),
                ],
                None,
            ),
            ReadOutput::Text {
                header,
                text,
                suffix,
                snapshot,
                details,
                ..
            } => {
                let mut content = vec![ToolResultContent::Text(TextContent::plain(format!(
                    "{header}\n\n{text}{suffix}"
                )))];
                if let Some(notice) = snapshot {
                    content.push(ToolResultContent::Text(TextContent::plain(notice)));
                }
                (content, Some(details))
            }
        };
        Ok(AgentToolResult {
            content,
            details,
            terminate: false,
        })
    }
}

pub(super) enum ReadOutput {
    Image(ImageContent),
    Text {
        path: String,
        header: String,
        text: String,
        suffix: String,
        snapshot: Option<String>,
        details: Value,
    },
}

impl ReadOutput {
    pub(super) async fn fetch(
        reader: &ReadTool,
        args: Value,
        cancel: CancellationToken,
        workspace: Option<&std::path::Path>,
    ) -> Result<Self, ToolError> {
        Self::fetch_scoped(reader, args, cancel, workspace, false).await
    }

    pub(super) async fn fetch_scoped(
        reader: &ReadTool,
        args: Value,
        cancel: CancellationToken,
        workspace: Option<&std::path::Path>,
        registered_skills: bool,
    ) -> Result<Self, ToolError> {
        let args: ReadArgs = serde_json::from_value(args)?;
        let start_line_display = args.offset.unwrap_or(1);
        let Some(start_line) = start_line_display.checked_sub(1) else {
            return Err("offset must be at least 1".into());
        };
        if args.limit == Some(0) {
            return Err("limit must be at least 1".into());
        }
        let absolute_path = resolve_to_root(&args.path, &reader.cwd);

        if cancel.is_cancelled() {
            return Err("Operation aborted".into());
        }

        if let Some(mime_type) = image_mime_type(&absolute_path) {
            let absolute_path = if let Some(root) = workspace {
                let path = tokio::fs::canonicalize(absolute_path).await?;
                if !path.starts_with(root) || !tokio::fs::metadata(&path).await?.is_file() {
                    return Err("expected a workspace image file".into());
                }
                path
            } else {
                absolute_path
            };
            let file = tokio::fs::File::open(&absolute_path)
                .await
                .map_err(|e| format!("Could not read image file: {} ({e})", args.path))?;
            let metadata = file
                .metadata()
                .await
                .map_err(|e| format!("Could not inspect image file: {} ({e})", args.path))?;
            if let Some(error) = image_size_error(&args.path, metadata.len()) {
                return Err(error.into());
            }

            // Bound the read as well, in case the file grows after the metadata check.
            let mut bytes = Vec::new();
            file.take(MAX_IMAGE_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|e| format!("Could not read image file: {} ({e})", args.path))?;
            if let Some(error) = image_size_error(&args.path, bytes.len() as u64) {
                return Err(error.into());
            }
            if cancel.is_cancelled() {
                return Err("Operation aborted".into());
            }
            if image_mime_type_from_bytes(&bytes) != Some(mime_type) {
                return Err(format!(
                    "Could not read image file: {} (file signature does not match {mime_type}). \
                     Use a valid PNG, JPEG, GIF or WEBP image with the matching extension.",
                    args.path
                )
                .into());
            }
            let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
            return Ok(ReadOutput::Image(ImageContent {
                data,
                mime_type: mime_type.to_string(),
            }));
        }

        // Resolve identities before reading, then hash exactly these read bytes.
        // In particular, do not canonicalize a potentially retargeted symlink
        // after reading and attach that identity to an earlier observation.
        let checkout = tokio::fs::canonicalize(&reader.cwd)
            .await
            .map_err(|error| {
                format!(
                    "Could not identify checkout {}: {error}",
                    reader.cwd.display()
                )
            })?;
        let read_error = |error| format!("Could not read file: {} ({error})", args.path);
        let cached_path = match &reader.instructions {
            Some(cache) => cache.lock().await.source_path(&absolute_path),
            None => None,
        };
        let source_path = match cached_path {
            Some(path) => path,
            None => tokio::fs::canonicalize(resolve_to_root(&args.path, &checkout))
                .await
                .map_err(read_error)?,
        };
        let outside =
            workspace.is_some_and(|root| root != checkout || !source_path.starts_with(root));
        let instruction = if outside {
            let Some(cache) = reader.instructions.as_ref().filter(|_| registered_skills) else {
                return Err("expected a workspace file".into());
            };
            Some(
                cache
                    .lock()
                    .await
                    .read_registered_skill(&absolute_path, &source_path)
                    .await
                    .map_err(read_error)?,
            )
        } else {
            match &reader.instructions {
                Some(cache) => cache
                    .lock()
                    .await
                    .read(&source_path)
                    .await
                    .map_err(read_error)?,
                None => None,
            }
        };
        let cached = instruction.as_ref().map(|entry| Arc::clone(&entry.content));
        let scan_path = source_path.clone();
        let scan_cancel = cancel.clone();
        let limit = args.limit;
        let view = tokio::task::spawn_blocking(move || match cached {
            Some(content) => {
                read_text::scan(content.as_bytes(), start_line, limit, false, &scan_cancel)
            }
            None => read_text::scan(
                read_text::live_file(&scan_path)?,
                start_line,
                limit,
                true,
                &scan_cancel,
            ),
        })
        .await?
        .map_err(read_error)?;
        if cancel.is_cancelled() {
            return Err("Operation aborted".into());
        }

        let total_file_lines = view.total_lines;

        if start_line >= total_file_lines {
            return Err(format!(
                "Offset {start_line_display} is beyond end of file ({total_file_lines} lines total)"
            )
            .into());
        }

        let end_line = start_line + view.returned_lines;
        let range = (view.returned_lines > 0).then_some(SourceRange {
            start: start_line_display,
            end: end_line,
        });
        let observation = reader
            .observations
            .record_revision(&checkout, &source_path, view.revision)
            .await?;
        let suffix = if let Some(first_line_size) = view.oversized_first_line {
            let first_line_size = format_size(first_line_size);
            format!(
                "[Line {start_line_display} is {first_line_size}, exceeds the {} read limit.]",
                format_size(DEFAULT_MAX_BYTES),
            )
        } else if let Some(truncated_by) = view.truncated_by {
            let end_line_display = end_line;
            let next_offset = end_line_display + 1;
            let reason = if truncated_by == TruncatedBy::Lines {
                format!(
                    "Showing lines {start_line_display}-{end_line_display} of {total_file_lines}."
                )
            } else {
                format!(
                    "Showing lines {start_line_display}-{end_line_display} of \
                     {total_file_lines} ({} limit).",
                    format_size(DEFAULT_MAX_BYTES)
                )
            };
            if end_line_display < total_file_lines {
                format!("\n\n[{reason} Use offset={next_offset} to continue.]")
            } else {
                String::new()
            }
        } else if end_line < total_file_lines {
            // The user's limit stopped early but the file continues.
            let remaining = total_file_lines - end_line;
            let next_offset = end_line + 1;
            format!("\n\n[{remaining} more lines in file. Use offset={next_offset} to continue.]")
        } else {
            String::new()
        };

        let mut details = json!({
            "observation": observation.id,
            "checkout": observation.checkout,
            "path": observation.path,
            "revision": observation.revision,
            "range": range.map(|range| json!({"start": range.start, "end": range.end})),
            "totalLines": total_file_lines,
            "truncated": view.truncated_by.is_some(),
        });
        let path = source_locator(&source_path, &checkout);
        let header = observation_header(&observation.id, &path, range, total_file_lines);
        let snapshot = instruction.map(|instruction| {
            if range.is_some()
                && let Some(name) = instruction.skill_name
            {
                details["skill"] = json!(name);
            }
            let mut notice =
                "[Session instruction snapshot. Use /hot-reload to refresh it from disk.]"
                    .to_string();
            for warning in instruction.warnings {
                notice.push('\n');
                notice.push_str(&warning);
            }
            notice
        });
        Ok(ReadOutput::Text {
            path,
            header,
            text: view.content,
            suffix,
            snapshot,
            details,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run_read(dir: &std::path::Path, args: Value) -> Result<String, String> {
        let tool = ReadTool::new(dir);
        let result = tool
            .execute("call_1", args, CancellationToken::new(), None)
            .await
            .map_err(|e| e.to_string())?;
        let ToolResultContent::Text(text) = &result.content[0] else {
            return Err("expected text".to_string());
        };
        Ok(text.text.clone())
    }

    #[test]
    fn describe_call_shows_the_line_range() {
        let tool = ReadTool::new("/tmp");
        assert_eq!(
            tool.describe_call(&json!({"path": "src/lib.rs"})),
            "read src/lib.rs"
        );
        assert_eq!(
            tool.describe_call(&json!({"path": "src/lib.rs", "offset": 12, "limit": 69})),
            "read src/lib.rs:12-80"
        );
        assert_eq!(
            tool.describe_call(&json!({"path": "src/lib.rs", "limit": 20})),
            "read src/lib.rs:1-20"
        );
        assert_eq!(
            tool.describe_call(&json!({"path": "src/lib.rs", "offset": 200})),
            "read src/lib.rs:200"
        );
        assert_eq!(tool.describe_call(&json!({})), "read");
    }

    #[tokio::test]
    async fn reads_whole_file() {
        let dir = std::env::temp_dir().join("cupel-read-test-1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), "one\ntwo\nthree").unwrap();
        let out = run_read(&dir, json!({"path": "f.txt"})).await.unwrap();
        let (header, body) = out.split_once("\n\n").unwrap();
        assert!(header.starts_with("[Observation: R"), "{header}");
        assert!(
            header.ends_with("\"f.txt\" 1-3/3; complete file]"),
            "{header}"
        );
        assert!(!header.contains('\n') && header.len() < 100, "{header}");
        assert_eq!(body, "one\ntwo\nthree");
    }

    #[tokio::test]
    async fn offset_and_limit_add_continuation_notice() {
        let dir = std::env::temp_dir().join("cupel-read-test-2");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), "1\n2\n3\n4\n5").unwrap();
        let out = run_read(&dir, json!({"path": "f.txt", "offset": 2, "limit": 2}))
            .await
            .unwrap();
        assert!(out.contains("2-3/5; partial file"), "got: {out}");
        assert!(out.contains("\n\n2\n3"), "got: {out}");
        assert!(out.contains("Use offset=4 to continue"), "got: {out}");
    }

    #[tokio::test]
    async fn observation_uses_the_same_raw_bytes_as_the_view() {
        let dir = std::env::temp_dir().join(format!("cupel-read-raw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let long = "a".repeat(64 * 1024 + 2 - '\u{feff}'.len_utf8());
        let raw = format!("\u{feff}{long}\u{1f4d6}\r\ntwo\r\nthree\r\n");
        std::fs::write(dir.join("f.txt"), &raw).unwrap();
        let store = Arc::new(SourceObservations::new());
        let tool = ReadTool::new(&dir).with_observations(Arc::clone(&store));
        let result = tool
            .execute(
                "read",
                json!({"path": "./f.txt", "offset": 2, "limit": 1}),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        let details = result.details.unwrap();
        let observation = store
            .get(details["observation"].as_str().unwrap())
            .await
            .unwrap();
        assert_eq!(observation.checkout, dir.canonicalize().unwrap());
        assert_eq!(observation.path, dir.join("f.txt").canonicalize().unwrap());
        assert_eq!(details["checkout"], json!(observation.checkout));
        assert_eq!(details["path"], json!(observation.path));
        assert_eq!(details["revision"], observation.revision);
        assert_eq!(details["range"], json!({"start": 2, "end": 2}));
        assert_eq!(
            details["totalLines"], 3,
            "terminal newline is not another source line"
        );
        observation
            .check(&observation.path, raw.as_bytes())
            .unwrap();
        assert!(
            observation
                .check(&observation.path, raw.replace("\r\n", "\n").as_bytes())
                .is_err()
        );
        let ToolResultContent::Text(text) = &result.content[0] else {
            panic!("expected text");
        };
        assert!(!text.text.contains(&observation.revision));
        assert!(text.text.contains("\n\ntwo\r\n\n\n["), "{}", text.text);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn observations_report_actual_ranges_after_both_hard_caps() {
        let dir = std::env::temp_dir().join(format!("cupel-read-ranges-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tool = ReadTool::new(&dir);
        for (text, expected_end) in [
            ("x\n".repeat(2100), 2000),
            (format!("{}\n", "x".repeat(1000)).repeat(200), 51),
            ("\n".repeat(2001), 2000),
        ] {
            std::fs::write(dir.join("f.txt"), text).unwrap();
            let result = tool
                .execute(
                    "read",
                    json!({"path": "f.txt"}),
                    CancellationToken::new(),
                    None,
                )
                .await
                .unwrap();
            let details = result.details.unwrap();
            assert_eq!(details["range"], json!({"start": 1, "end": expected_end}));
            assert_eq!(details["truncated"], true);
            let ToolResultContent::Text(text) = &result.content[0] else {
                panic!("expected text");
            };
            assert!(text.text.contains("; partial file]"));
            assert!(
                text.text
                    .contains(&format!("Use offset={} to continue", expected_end + 1))
            );
        }
        let unusual_path = "long path; with spaces.txt";
        std::fs::write(dir.join(unusual_path), "x".repeat(1024 * 1024)).unwrap();
        let result = tool
            .execute(
                "read",
                json!({"path": unusual_path}),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(result.details.unwrap()["range"], Value::Null);
        let ToolResultContent::Text(text) = &result.content[0] else {
            panic!("expected text");
        };
        assert!(text.text.contains("none; no source returned]"));
        assert!(text.text.contains("[Line 1 is 1.0MB"));
        assert!(!text.text.contains("Use bash:"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn offset_beyond_eof_is_an_error() {
        let dir = std::env::temp_dir().join("cupel-read-test-3");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), "only line").unwrap();
        let err = run_read(&dir, json!({"path": "f.txt", "offset": 10}))
            .await
            .unwrap_err();
        assert!(err.contains("beyond end of file"), "got: {err}");
    }

    #[tokio::test]
    async fn supported_images_are_returned_as_attachments() {
        let dir = std::env::temp_dir().join(format!("cupel-read-images-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tool = ReadTool::new(&dir);
        let cases: [(&str, &[u8], &str); 6] = [
            ("p.PNG", b"\x89PNG\r\n\x1a\n", "image/png"),
            ("p.jpg", b"\xff\xd8\xff", "image/jpeg"),
            ("p.jpeg", b"\xff\xd8\xff", "image/jpeg"),
            ("old.gif", b"GIF87a", "image/gif"),
            ("new.gif", b"GIF89a", "image/gif"),
            ("p.webp", b"RIFF\x04\x00\x00\x00WEBP", "image/webp"),
        ];
        for (path, bytes, mime_type) in cases {
            std::fs::write(dir.join(path), bytes).unwrap();
            let result = tool
                .execute("c", json!({"path": path}), CancellationToken::new(), None)
                .await
                .unwrap();
            assert_eq!(result.content.len(), 2);
            let ToolResultContent::Image(image) = &result.content[1] else {
                panic!("expected an image attachment for {path}");
            };
            assert_eq!(image.mime_type, mime_type);
            assert_eq!(
                base64::engine::general_purpose::STANDARD
                    .decode(&image.data)
                    .unwrap(),
                bytes
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn invalid_or_mismatched_image_signatures_are_errors() {
        let dir =
            std::env::temp_dir().join(format!("cupel-read-invalid-images-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cases: [(&str, &[u8]); 10] = [
            ("empty.png", b""),
            ("text.png", b"not an image"),
            ("partial.png", b"\x89PNG"),
            ("wrong.png", b"\xff\xd8\xff"),
            ("partial.jpg", b"\xff\xd8"),
            ("wrong.jpeg", b"\x89PNG\r\n\x1a\n"),
            ("wrong.gif", b"GIF88a"),
            ("partial.webp", b"RIFF"),
            ("audio.webp", b"RIFF\x04\x00\x00\x00WAVE"),
            ("wrong.webp", b"NOPE\x04\x00\x00\x00WEBP"),
        ];
        for (path, bytes) in cases {
            std::fs::write(dir.join(path), bytes).unwrap();
            let err = run_read(&dir, json!({"path": path})).await.unwrap_err();
            assert!(err.contains(path), "got: {err}");
            assert!(err.contains("file signature does not match"), "got: {err}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn image_size_limit_accepts_boundary_and_rejects_larger_files() {
        let dir =
            std::env::temp_dir().join(format!("cupel-read-image-limit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("large.png");
        std::fs::write(&path, b"\x89PNG\r\n\x1a\n").unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(MAX_IMAGE_BYTES as u64).unwrap();

        let tool = ReadTool::new(&dir);
        let result = tool
            .execute(
                "c",
                json!({"path": "large.png"}),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        let ToolResultContent::Image(image) = &result.content[1] else {
            panic!("expected an image attachment at the size limit");
        };
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&image.data)
                .unwrap()
                .len(),
            MAX_IMAGE_BYTES
        );

        for size in [MAX_IMAGE_BYTES as u64 + 1, 8 * 1024 * 1024] {
            file.set_len(size).unwrap();
            let err = run_read(&dir, json!({"path": "large.png"}))
                .await
                .unwrap_err();
            assert!(err.contains("large.png"), "got: {err}");
            assert!(err.contains("too large"), "got: {err}");
            assert!(err.contains("Resize or compress"), "got: {err}");
        }
        drop(file);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
