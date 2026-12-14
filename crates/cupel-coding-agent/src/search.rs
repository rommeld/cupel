//! Code search abstraction + the grep based default backend.

use std::io;
use std::path::{Path, PathBuf};

use grep_searcher::sinks::UTF8;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::WalkBuilder;
use ignore::overrides::OverrideBuilder;
use tokio_util::sync::CancellationToken;

use crate::tools::grep_rank::{BestFiles, FileSummary, Ranker};

pub(crate) const MAX_CONTEXT_LINES: usize = 256;

#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub pattern: String,
    pub path: Option<String>,
    pub glob: Option<String>,
    pub ignore_case: bool,
    pub literal: bool,
    pub context: usize,
    pub limit: SearchLimit,
}

/// How much of the search to run before stopping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchLimit {
    Matches(usize),
    Files { max_files: usize, per_file: usize },
}

/// One matching line.
#[derive(Debug, Clone)]
pub struct SearchMatch {
    pub path: PathBuf,
    pub line_number: u64,
    pub line: String,
}

/// Result of a search.
#[derive(Debug, Clone, Default)]
pub struct SearchOutcome {
    pub matches: Vec<SearchMatch>,
    pub context: Vec<SearchMatch>,
    pub ranked_files: Vec<FileSummary>,
    pub matched_files: usize,
    pub limit_reached: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    #[error("Path not found: {0}")]
    PathNotFound(String),
    #[error("Invalid pattern: {0}")]
    InvalidPattern(String),
    #[error("Invalid glob: {0}")]
    InvalidGlob(String),
    #[error("Operation aborted")]
    Aborted,
    #[error("Search failed: {0}")]
    Io(#[from] std::io::Error),
}

/// The backend interface the grep tool is written against.
///
/// Iteration two adds an index backed implementation in the future indexing crate,
/// see the module docs for why this indirection exists.
#[async_trait::async_trait]
pub trait CodeSearch: Send + Sync {
    async fn search(
        &self,
        query: SearchQuery,
        cancel: CancellationToken,
    ) -> Result<SearchOutcome, SearchError>;
}

/// Resolve a query path against the search root, absolute paths pass
/// through, `~` expands, everything else is joined onto the root.
#[must_use]
pub fn resolve_to_root(path: &str, root: &Path) -> PathBuf {
    // Prompts reference files as `@path`, and models
    // sometimes echo that convention verbatim into tool calls
    // (read("@src/main.rs")). Tolerate exactly one leading `@`.
    let path = path.strip_prefix('@').unwrap_or(path);
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::home_dir()
    {
        return home.join(rest);
    }
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    }
}

/// A locator that `read` can resolve from the same working directory, independent
/// of the search scope. External files keep their absolute paths.
#[must_use]
pub fn source_locator(path: &Path, cwd: &Path) -> String {
    let relative = path
        .strip_prefix(cwd)
        .ok()
        .filter(|p| !p.as_os_str().is_empty());
    let locator = relative.unwrap_or(path).display().to_string();
    // Relative Windows paths can use slashes, but external verbatim paths
    // (\\?\...) must retain their native spelling to round-trip faithfully.
    let locator = if cfg!(windows) && relative.is_some() {
        locator.replace('\\', "/")
    } else {
        locator
    };
    // Do not let resolve_to_root interpret a literal leading @ or ~/ as syntax.
    if relative.is_some() && (locator.starts_with('@') || locator.starts_with("~/")) {
        format!("./{locator}")
    } else {
        locator
    }
}

/// File scan search backend using ripgrep's engine. Respects `.gitignore`,
/// includes hidden files (but never the `.git` directory itself).
pub struct GrepSearch {
    root: PathBuf,
}

impl GrepSearch {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

#[async_trait::async_trait]
impl CodeSearch for GrepSearch {
    async fn search(
        &self,
        query: SearchQuery,
        cancel: CancellationToken,
    ) -> Result<SearchOutcome, SearchError> {
        let root = self.root.clone();
        // The grep/ignore crates are synchronous and CPU/IO heavy. Running
        // them on `spawn_blocking` keeps the async runtime's worker threads
        // free.
        tokio::task::spawn_blocking(move || search_blocking(&root, &query, &cancel))
            .await
            .map_err(|e| SearchError::Io(std::io::Error::other(e)))?
    }
}

/// Escape regex metacharacters so the pattern matches literally
/// (rg's literal string matching).
pub(crate) fn escape_regex(pattern: &str) -> String {
    let mut escaped = String::with_capacity(pattern.len() * 2);
    for c in pattern.chars() {
        if matches!(
            c,
            '\\' | '.'
                | '+'
                | '*'
                | '?'
                | '('
                | ')'
                | '|'
                | '['
                | ']'
                | '{'
                | '}'
                | '^'
                | '$'
                | '#'
                | '&'
                | '-'
                | '~'
        ) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

fn search_blocking(
    root: &Path,
    query: &SearchQuery,
    cancel: &CancellationToken,
) -> Result<SearchOutcome, SearchError> {
    let search_path = resolve_to_root(query.path.as_deref().unwrap_or("."), root);
    if !search_path.exists() {
        return Err(SearchError::PathNotFound(search_path.display().to_string()));
    }

    let pattern = if query.literal {
        escape_regex(&query.pattern)
    } else {
        query.pattern.clone()
    };
    let matcher = grep_regex::RegexMatcherBuilder::new()
        .case_insensitive(query.ignore_case)
        .build(&pattern)
        .map_err(|e| SearchError::InvalidPattern(e.to_string()))?;

    let mut walker = WalkBuilder::new(&search_path);
    walker
        .hidden(false)
        .git_ignore(true)
        .git_exclude(true)
        .sort_by_file_path(Path::cmp);

    let mut filter = OverrideBuilder::new(&search_path);
    if let Some(glob) = &query.glob {
        filter
            .add(glob)
            .map_err(|e| SearchError::InvalidGlob(e.to_string()))?;
    }
    let filter = filter
        .build()
        .map_err(|e| SearchError::InvalidGlob(e.to_string()))?;
    walker.filter_entry(move |entry| {
        let directory = entry.file_type().is_some_and(|kind| kind.is_dir());
        entry.file_name() != ".git" && !filter.matched(entry.path(), directory).is_ignore()
    });

    let context = match query.limit {
        SearchLimit::Matches(_) => query.context.min(MAX_CONTEXT_LINES),
        SearchLimit::Files { .. } => 0,
    };
    let mut searcher = SearcherBuilder::new()
        .line_number(true)
        .binary_detection(BinaryDetection::quit(b'\x00'))
        .before_context(context)
        .after_context(context)
        .build();

    let max_matches = match query.limit {
        SearchLimit::Matches(n) => n.max(1),
        SearchLimit::Files {
            max_files,
            per_file,
        } => {
            return search_ranked(
                walker.build(),
                &mut searcher,
                &matcher,
                query,
                &search_path,
                cancel,
                (max_files.max(1), per_file.max(1)),
            );
        }
    };

    let mut outcome = SearchOutcome::default();

    // Stored, single threaded walk => deterministic result order.
    for entry in walker.build() {
        if cancel.is_cancelled() {
            return Err(SearchError::Aborted);
        }
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }

        let path = entry.path();
        let cap = max_matches.saturating_sub(outcome.matches.len());
        let mut sink = SearchRows {
            path,
            cancel,
            cap,
            context: context as u64,
            matches: Vec::new(),
            around: Vec::new(),
            overflow: false,
        };
        let result = searcher.search_path(&matcher, path, &mut sink);
        if cancel.is_cancelled() {
            return Err(SearchError::Aborted);
        }
        // Unreadable files are skipped silently, matching rg's behavior of
        // printing a warning and moving on.
        if result.is_err() {
            continue;
        }
        outcome.limit_reached = sink.overflow;
        if !sink.matches.is_empty() {
            outcome.matches.extend(sink.matches);
            outcome.context.extend(sink.around);
        }
        if outcome.limit_reached {
            break;
        }
    }

    Ok(outcome)
}

fn search_ranked(
    walker: ignore::Walk,
    searcher: &mut Searcher,
    matcher: &grep_regex::RegexMatcher,
    query: &SearchQuery,
    root: &Path,
    cancel: &CancellationToken,
    (max_files, per_file): (usize, usize),
) -> Result<SearchOutcome, SearchError> {
    let ranker = Ranker::new(query);
    let mut best = BestFiles::default();
    let mut matched_files = 0;
    for entry in walker {
        if cancel.is_cancelled() {
            return Err(SearchError::Aborted);
        }
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let mut file = Ranker::file(entry.path(), root);
        let result = searcher.search_path(
            matcher,
            entry.path(),
            UTF8(|line_number, line: &str| {
                if cancel.is_cancelled() {
                    return Ok(false);
                }
                ranker.add_match(
                    &mut file,
                    line_number,
                    line.trim_end_matches(['\r', '\n']),
                    per_file,
                );
                Ok(true)
            }),
        );
        if cancel.is_cancelled() {
            return Err(SearchError::Aborted);
        }
        if result.is_ok() && file.matches != 0 {
            matched_files += 1;
            best.retain(file, max_files);
        }
    }
    Ok(SearchOutcome {
        ranked_files: best.into_ranked(),
        matched_files,
        limit_reached: matched_files > max_files,
        ..SearchOutcome::default()
    })
}

struct SearchRows<'a> {
    path: &'a Path,
    cancel: &'a CancellationToken,
    cap: usize,
    context: u64,
    matches: Vec<SearchMatch>,
    around: Vec<SearchMatch>,
    overflow: bool,
}

impl SearchRows<'_> {
    fn row(&self, bytes: &[u8], line_number: Option<u64>) -> io::Result<SearchMatch> {
        let line = std::str::from_utf8(bytes).map_err(io::Error::other)?;
        Ok(SearchMatch {
            path: self.path.to_path_buf(),
            line_number: line_number
                .ok_or_else(|| io::Error::other("missing search line number"))?,
            line: line.trim_end_matches(['\r', '\n']).to_string(),
        })
    }

    fn trailing_end(&self) -> Option<u64> {
        self.matches
            .last()
            .map(|row| row.line_number.saturating_add(self.context))
    }
}

impl Sink for SearchRows<'_> {
    type Error = io::Error;

    fn matched(&mut self, _searcher: &Searcher, found: &SinkMatch<'_>) -> io::Result<bool> {
        if self.cancel.is_cancelled() {
            return Ok(false);
        }
        if self.matches.len() < self.cap {
            self.matches
                .push(self.row(found.bytes(), found.line_number())?);
            return Ok(true);
        }
        self.overflow = true;
        let (Some(line), Some(end)) = (found.line_number(), self.trailing_end()) else {
            return Ok(false);
        };
        if line <= end {
            self.around.push(self.row(found.bytes(), Some(line))?);
        }
        Ok(line < end)
    }

    fn context(&mut self, _searcher: &Searcher, found: &SinkContext<'_>) -> io::Result<bool> {
        if self.cancel.is_cancelled() {
            return Ok(false);
        }
        let row = self.row(found.bytes(), found.line_number())?;
        let end = self.trailing_end().unwrap_or(0);
        if self.matches.len() < self.cap || row.line_number <= end {
            self.around.push(row);
        }
        Ok(!self.overflow || found.line_number().is_some_and(|line| line < end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_to_root_strips_one_at_prefix() {
        let root = Path::new("/project");
        // `@path` references from prompts resolve like plain paths.
        assert_eq!(
            resolve_to_root("@src/main.rs", root),
            PathBuf::from("/project/src/main.rs")
        );
        assert_eq!(resolve_to_root("@/abs/x", root), PathBuf::from("/abs/x"));
        // Plain paths are untouched, only one @ is stripped (a literal
        // `@@weird` file stays reachable as `@@weird` → `@weird`... rare
        // enough to accept the trade).
        assert_eq!(
            resolve_to_root("src/main.rs", root),
            PathBuf::from("/project/src/main.rs")
        );
        assert_eq!(
            resolve_to_root("@@weird", root),
            PathBuf::from("/project/@weird")
        );
    }

    #[test]
    fn source_locators_escape_resolution_syntax_and_keep_scope() {
        let root = Path::new("/project");
        for path in ["nested/file.rs", "@literal.rs", "~/literal.rs"] {
            let source = root.join(path);
            let locator = source_locator(&source, root);
            assert_eq!(resolve_to_root(&locator, root), source, "{locator}");
        }
        let external = Path::new("/external/nested/file.rs");
        assert_eq!(
            resolve_to_root(&source_locator(external, root), root),
            external
        );
    }

    #[cfg(windows)]
    #[test]
    fn external_verbatim_locators_keep_their_native_spelling() {
        let root = Path::new(r"C:\project");
        let external = Path::new(r"\\?\C:\external\file.rs");
        let locator = source_locator(external, root);
        assert_eq!(locator, r"\\?\C:\external\file.rs");
        assert_eq!(resolve_to_root(&locator, root), external);
        let special = root.join(r"~\literal.rs");
        let locator = source_locator(&special, root);
        assert_eq!(locator, "./~/literal.rs");
        assert_eq!(resolve_to_root(&locator, root), special);
    }

    fn write_tree(dir: &Path, files: &[(&str, &str)]) {
        for (name, content) in files {
            let path = dir.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, content).unwrap();
        }
    }

    fn temp_root(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("cupel-grep-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run(root: &Path, query: SearchQuery) -> SearchOutcome {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(GrepSearch::new(root).search(query, CancellationToken::new()))
            .unwrap()
    }

    fn base_query(pattern: &str) -> SearchQuery {
        SearchQuery {
            pattern: pattern.to_string(),
            path: None,
            glob: None,
            ignore_case: false,
            literal: false,
            context: 0,
            limit: SearchLimit::Matches(100),
        }
    }

    #[test]
    fn finds_matches_with_line_numbers() {
        let root = temp_root("basic");
        write_tree(&root, &[("a.txt", "hello\nworld\nhello again\n")]);
        let outcome = run(&root, base_query("hello"));
        assert_eq!(outcome.matches.len(), 2);
        assert_eq!(outcome.matches[0].line_number, 1);
        assert_eq!(outcome.matches[1].line_number, 3);
        assert_eq!(outcome.matches[1].line, "hello again");
    }

    #[test]
    fn respects_gitignore() {
        let root = temp_root("gitignore");
        write_tree(
            &root,
            &[
                (".gitignore", "ignored.txt\n"),
                ("ignored.txt", "secret\n"),
                ("kept.txt", "secret\n"),
            ],
        );
        // .gitignore applies to repositories, init a fake .git dir.
        std::fs::create_dir_all(root.join(".git")).unwrap();
        for glob in [None, Some("*.txt".to_owned())] {
            let outcome = run(
                &root,
                SearchQuery {
                    glob,
                    ..base_query("secret")
                },
            );
            assert_eq!(outcome.matches.len(), 1);
            assert!(outcome.matches[0].path.ends_with("kept.txt"));
        }
    }

    #[test]
    fn literal_mode_escapes_regex() {
        let root = temp_root("literal");
        write_tree(&root, &[("a.txt", "price is $5.00\nnot a match\n")]);
        let mut query = base_query("$5.00");
        query.literal = true;
        let outcome = run(&root, query);
        assert_eq!(outcome.matches.len(), 1);
    }

    #[test]
    fn glob_filters_files() {
        let root = temp_root("glob");
        write_tree(&root, &[("a.rs", "target\n"), ("a.txt", "target\n")]);
        let mut query = base_query("target");
        query.glob = Some("*.rs".to_string());
        let outcome = run(&root, query);
        assert_eq!(outcome.matches.len(), 1);
        assert!(outcome.matches[0].path.ends_with("a.rs"));
    }

    #[test]
    fn limit_stops_search() {
        let root = temp_root("limit");
        write_tree(&root, &[("a.txt", "x\nx\nx\nx\nx\n")]);
        let mut query = base_query("x");
        query.limit = SearchLimit::Matches(2);
        let outcome = run(&root, query);
        assert_eq!(outcome.matches.len(), 2);
        assert!(outcome.limit_reached);
    }

    /// Paths relative to `root`, forward slashes, in result order.
    fn relative_paths(root: &Path, outcome: &SearchOutcome) -> Vec<String> {
        outcome
            .matches
            .iter()
            .map(|m| {
                m.path
                    .strip_prefix(root)
                    .unwrap()
                    .display()
                    .to_string()
                    .replace('\\', "/")
            })
            .collect()
    }

    #[test]
    fn walk_order_is_sorted_by_path() {
        let root = temp_root("sorted");
        // Written in reverse order on purpose, the walk must not depend on
        // creation or readdir order.
        write_tree(
            &root,
            &[
                ("zeta.txt", "hit\n"),
                ("beta/inner.txt", "hit\n"),
                ("alpha.txt", "hit\n"),
            ],
        );
        let outcome = run(&root, base_query("hit"));
        assert_eq!(
            relative_paths(&root, &outcome),
            ["alpha.txt", "beta/inner.txt", "zeta.txt"]
        );
    }

    #[test]
    fn files_limit_retains_only_requested_summaries() {
        let root = temp_root("fileslimit");
        write_tree(
            &root,
            &[
                ("a.txt", "x\nx\nx\nx\n"),
                ("b.txt", "x\n"),
                ("c.txt", "x\n"),
            ],
        );
        let mut query = base_query("x");
        query.limit = SearchLimit::Files {
            max_files: 2,
            per_file: 2,
        };
        let outcome = run(&root, query);
        assert!(outcome.matches.is_empty());
        assert_eq!(outcome.matched_files, 3);
        let files: Vec<_> = outcome
            .ranked_files
            .iter()
            .map(|file| {
                (
                    source_locator(&file.path, &root),
                    file.matches,
                    file.more_matches,
                )
            })
            .collect();
        assert_eq!(
            files,
            [
                ("a.txt".to_string(), 2, true),
                ("b.txt".to_string(), 1, false)
            ]
        );
        assert!(outcome.limit_reached);
    }
}
