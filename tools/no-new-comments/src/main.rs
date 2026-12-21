mod compare;
mod git;
mod suppression;

use std::env;
use std::io;
use std::io::Write as _;
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};

use crate::compare::{Finding, Kind};
use crate::git::Comparison;

const USAGE: &str = "Usage: no-new-comments (--staged | --base <ref> --head <ref>) \
                    [--github-actions] [--deny-comments] [--deny-blanket-allows]";

struct Args {
    comparison: Comparison,
    format: Format,
    deny_comments: bool,
    deny_blanket_allows: bool,
}

#[derive(Clone, Copy)]
enum Format {
    Plain,
    GitHubActions,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("no-new-comments: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args: Result<Vec<_>> = env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .ok()
                .context("arguments must be valid UTF-8")
        })
        .collect();
    let mut args = args?.into_iter().peekable();
    if args
        .peek()
        .is_some_and(|arg| arg == "--help" || arg == "-h")
    {
        println!("{USAGE}");
        return Ok(());
    }

    let Args {
        comparison,
        format,
        deny_comments,
        deny_blanket_allows,
    } = Args::parse(args)?;
    let mut output = io::stdout().lock();
    let mut denied_comments = false;
    let mut denied_blanket_allows = false;
    for change in comparison.changes()? {
        let old = change
            .old_blob
            .as_deref()
            .map(git::read_blob)
            .transpose()
            .with_context(|| format!("read baseline for {:?}", change.path))?;
        let new = git::read_blob(&change.new_blob)
            .with_context(|| format!("read head file {:?}", change.path))?;

        for finding in compare::added_findings(old.as_deref().unwrap_or_default(), &new) {
            let error = match finding.kind {
                Kind::Comment => {
                    denied_comments |= deny_comments;
                    deny_comments
                }
                Kind::BlanketAllow => {
                    denied_blanket_allows |= deny_blanket_allows;
                    deny_blanket_allows
                }
            };
            writeln!(
                output,
                "{}",
                format.diagnostic(&change.path, finding, error)
            )
            .context("write Rust advisory")?;
        }
    }
    output.flush().context("flush Rust advisories")?;
    ensure!(
        !denied_blanket_allows,
        "new blanket Rust lint suppressions are not allowed"
    );
    ensure!(
        !denied_comments,
        "new ordinary Rust comments are not allowed"
    );
    Ok(())
}

impl Args {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self> {
        let mut staged = false;
        let mut base = None;
        let mut head = None;
        let mut format = Format::Plain;
        let mut deny_comments = false;
        let mut deny_blanket_allows = false;
        while let Some(arg) = args.next() {
            let slot = match arg.as_str() {
                "--base" => &mut base,
                "--head" => &mut head,
                "--staged" => {
                    ensure!(!staged, "duplicate --staged\n{USAGE}");
                    staged = true;
                    continue;
                }
                "--github-actions" => {
                    format = Format::GitHubActions;
                    continue;
                }
                "--deny-comments" => {
                    deny_comments = true;
                    continue;
                }
                "--deny-blanket-allows" => {
                    deny_blanket_allows = true;
                    continue;
                }
                _ => anyhow::bail!("unexpected argument {arg:?}\n{USAGE}"),
            };
            anyhow::ensure!(slot.is_none(), "duplicate {arg}\n{USAGE}");
            *slot = Some(
                args.next()
                    .filter(|value| !value.starts_with('-') && !value.is_empty())
                    .with_context(|| format!("missing value for {arg}\n{USAGE}"))?,
            );
        }
        let comparison = match (staged, base, head) {
            (true, None, None) => Comparison::Staged,
            (false, Some(base), Some(head)) => Comparison::Refs { base, head },
            _ => anyhow::bail!("{USAGE}"),
        };
        Ok(Self {
            comparison,
            format,
            deny_comments,
            deny_blanket_allows,
        })
    }
}

impl Format {
    fn diagnostic(self, path: &str, Finding { line, kind }: Finding, error: bool) -> String {
        let level = if error { "error" } else { "warning" };
        let (title, message) = match kind {
            Kind::Comment => ("no-new-comments", "new or rewritten Rust comment"),
            Kind::BlanketAllow => (
                "no-blanket-lint-allows",
                "new blanket Rust lint suppression",
            ),
        };
        match self {
            Self::Plain => format!(
                "{}:{line}: {level}: {title}: {message}",
                path.escape_debug()
            ),
            Self::GitHubActions => {
                let path = path
                    .replace('%', "%25")
                    .replace('\r', "%0D")
                    .replace('\n', "%0A")
                    .replace(':', "%3A")
                    .replace(',', "%2C");
                format!("::{level} file={path},line={line},title={title}::{message}")
            }
        }
    }
}
