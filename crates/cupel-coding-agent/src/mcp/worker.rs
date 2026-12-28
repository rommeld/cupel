use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use monty_pool::{Pool, PoolConfig, PoolError, ReplConfig, ResumeValue, TurnEvent, on_print_sync};
use monty_types::unstable::{self, MontyNode};
use monty_types::{ExcType, MontyObject, NamedValues, ObjectRef, ResourceLimits};
use serde_json::{Map, Number, Value};
use thiserror::Error;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;
use tokio::time;
use tokio_util::sync::CancellationToken;

use crate::mcp::outcomes::MAX_CALLS;

pub(super) const MAX_CODE_BYTES: usize = 16 * 1024;
const MCP_BUDGET: Budget = Budget {
    calls: MAX_CALLS,
    result_bytes: 16 * 1024,
};
const MAX_ARGUMENT_BYTES: usize = 16 * 1024;
const MAX_JSON_DEPTH: usize = 48;
const RUN_BUDGET: Duration = Duration::from_secs(10);
const TURN_BUDGET: Duration = Duration::from_secs(2);
const SCRIPT_NAME: &str = "script.py";

#[derive(Clone, Copy)]
pub(crate) struct Budget {
    pub calls: usize,
    pub result_bytes: usize,
}

#[derive(Debug, Error)]
pub(crate) enum RunError {
    #[error("{0}")]
    Workspace(&'static str),
    #[error("MCP code execution requires a compatible Monty worker")]
    WorkerUnavailable,
    #[error("MCP code exceeds the byte limit")]
    CodeLimit,
    #[error("MCP run cancelled")]
    Cancelled,
    #[error("MCP run timed out")]
    Timeout,
    #[error("MCP read timed out; no result was confirmed")]
    ReadTimeout,
    #[error("MCP Python script failed; check the declarations and execution limits")]
    Script,
    #[error("MCP {0}")]
    ScriptFailure(ScriptFailure),
    #[error("MCP script exceeded the host call limit")]
    CallLimit,
    #[error("MCP script requested a host operation that is not permitted")]
    Denied,
    #[error("MCP tool call is unavailable in this session; check its access with describe")]
    CallUnavailable,
    #[error("unknown MCP tool; use the exact server and tool name from describe")]
    UnknownTool,
    #[error("MCP result withheld because the registration or read grant changed")]
    ResultWithheld,
    #[error("MCP function requires one positional JSON object argument")]
    Arguments,
    #[error("MCP value does not fit the JSON value budget")]
    JsonValue,
    #[error("{0}")]
    UnsupportedJson(&'static str),
    #[error("MCP integer is outside the supported JSON range")]
    IntegerRange,
    #[error("MCP final result exceeds the byte limit")]
    ResultLimit,
    #[error("MCP catalog changed; describe the tools again")]
    StaleCatalog,
    #[error("could not verify the MCP catalog; retry when the server is available")]
    CatalogUnverified,
    #[error("MCP schema cannot be validated offline")]
    Schema,
    #[error("MCP arguments do not match the input schema")]
    InputSchema,
    #[error("MCP successful result does not match the output schema")]
    OutputSchema,
    #[error("MCP server reported a tool error; {0}")]
    RemoteTool(&'static str),
    #[error("MCP server rejected the call (JSON-RPC code {0})")]
    RemoteRejected(i64),
    #[error("MCP tool request could not be prepared and was not sent")]
    RequestNotSent,
    #[error("MCP write approval changed; no request was sent. Request approval again.")]
    WriteApprovalChanged,
    #[error("could not save MCP write approval; no request was sent: {0}")]
    SaveWriteApproval(#[source] crate::mcp::GrantError),
    #[error("could not save MCP read approval; no request was sent: {0}")]
    SaveReadApproval(#[source] crate::mcp::GrantError),
    #[error("MCP tool reply was not confirmed")]
    RemoteReply,
    #[error("MCP server returned a malformed tool result")]
    MalformedResult,
    #[error("could not retain the selected MCP artifact")]
    ArtifactUnavailable,
}

#[derive(Debug)]
pub(crate) struct ScriptFailure {
    kind: &'static str,
    line: Option<usize>,
    guidance: &'static str,
}

impl fmt::Display for ScriptFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Python {}", self.kind)?;
        if let Some(line) = self.line {
            write!(f, " at line {line}")?;
        }
        write!(f, "; {}", self.guidance)
    }
}

impl RunError {
    pub(crate) fn category(&self) -> &'static str {
        match self {
            Self::ScriptFailure(failure) => match failure.kind {
                "syntax error" => "syntax",
                "type check failed" => "type_check",
                "execution limit reached" => "limit",
                _ => "runtime",
            },
            Self::Script | Self::UnsupportedJson(_) => "runtime",
            Self::Cancelled => "cancelled",
            Self::Timeout | Self::ReadTimeout => "timeout",
            Self::WorkerUnavailable => "worker_unavailable",
            Self::CodeLimit
            | Self::CallLimit
            | Self::ResultLimit
            | Self::JsonValue
            | Self::IntegerRange => "limit",
            Self::Arguments => "arguments",
            _ => "host_operation",
        }
    }
}

pub(crate) fn installed_path() -> Option<PathBuf> {
    let version = monty_types::MONTY_VERSION;
    let path = std::env::current_exe().ok()?.with_file_name(format!(
        "cupel-monty-{version}{}",
        std::env::consts::EXE_SUFFIX
    ));
    path.is_file().then_some(path)
}

pub(crate) async fn verified_path() -> Option<PathBuf> {
    let worker = VerifiedWorker::probe(installed_path()?).await.ok()?;
    Some(worker.0)
}

#[derive(Clone)]
pub(super) struct VerifiedWorker(PathBuf);

impl VerifiedWorker {
    pub(super) async fn probe(path: PathBuf) -> Result<Self, RunError> {
        let probe = execute(
            &path,
            MCP_BUDGET,
            "None".to_owned(),
            &[],
            String::new(),
            |_, _| async { Err(RunError::Denied) },
        );
        if !matches!(time::timeout(TURN_BUDGET, probe).await, Ok(Ok(Value::Null))) {
            return Err(RunError::WorkerUnavailable);
        }
        Ok(Self(path))
    }
}

async fn check_version(path: &Path) -> Result<(), RunError> {
    let mut child = Command::new(path)
        .arg("--version")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_error| RunError::WorkerUnavailable)?;
    let stdout = child.stdout.take().ok_or(RunError::WorkerUnavailable)?;
    let mut version = String::new();
    stdout
        .take(128)
        .read_to_string(&mut version)
        .await
        .map_err(|_error| RunError::WorkerUnavailable)?;
    if version.len() == 128
        || version.trim() != format!("monty-runtime {}", monty_types::MONTY_VERSION)
    {
        return Err(RunError::WorkerUnavailable);
    }
    if !child.wait().await.is_ok_and(|status| status.success()) {
        return Err(RunError::WorkerUnavailable);
    }
    Ok(())
}

pub(super) async fn run<F>(
    worker: &VerifiedWorker,
    code: String,
    functions: &[&str],
    stubs: String,
    cancel: &CancellationToken,
    dispatch: impl FnMut(String, Value) -> F + Send,
) -> Result<Value, RunError>
where
    F: Future<Output = Result<Value, RunError>> + Send,
{
    run_script(
        &worker.0, MCP_BUDGET, code, functions, stubs, cancel, dispatch,
    )
    .await
}

pub(crate) async fn run_script<F>(
    path: &Path,
    budget: Budget,
    code: String,
    functions: &[&str],
    stubs: String,
    cancel: &CancellationToken,
    dispatch: impl FnMut(String, Value) -> F + Send,
) -> Result<Value, RunError>
where
    F: Future<Output = Result<Value, RunError>> + Send,
{
    run_with_deadline(
        path, budget, code, functions, stubs, cancel, RUN_BUDGET, dispatch,
    )
    .await
}

pub(crate) async fn run_with_deadline<F>(
    path: &Path,
    budget: Budget,
    code: String,
    functions: &[&str],
    stubs: String,
    cancel: &CancellationToken,
    deadline: Duration,
    dispatch: impl FnMut(String, Value) -> F + Send,
) -> Result<Value, RunError>
where
    F: Future<Output = Result<Value, RunError>> + Send,
{
    if code.len() > MAX_CODE_BYTES {
        return Err(RunError::CodeLimit);
    }
    let execution = execute(path, budget, code, functions, stubs, dispatch);
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(RunError::Cancelled),
        result = time::timeout(deadline, execution) => result.unwrap_or(Err(RunError::Timeout)),
    }
}

pub(crate) async fn run_draining_host<F>(
    path: &Path,
    budget: Budget,
    code: String,
    functions: &[&str],
    stubs: String,
    cancel: CancellationToken,
    deadline: Duration,
    dispatch: impl FnMut(String, Value) -> F + Send,
) -> Result<Value, RunError>
where
    F: Future<Output = Result<Value, RunError>> + Send,
{
    if code.len() > MAX_CODE_BYTES {
        return Err(RunError::CodeLimit);
    }
    let mut execution = std::pin::pin!(execute(path, budget, code, functions, stubs, dispatch));
    let interrupted = tokio::select! {
        biased;
        result = &mut execution => return result,
        () = cancel.cancelled() => RunError::Cancelled,
        () = time::sleep(deadline) => RunError::Timeout,
    };
    cancel.cancel();
    let _ = execution.await;
    Err(interrupted)
}

async fn execute<F>(
    path: &Path,
    budget: Budget,
    code: String,
    functions: &[&str],
    stubs: String,
    mut dispatch: impl FnMut(String, Value) -> F + Send,
) -> Result<Value, RunError>
where
    F: Future<Output = Result<Value, RunError>> + Send,
{
    time::timeout(TURN_BUDGET, check_version(path))
        .await
        .map_err(|_elapsed| RunError::WorkerUnavailable)??;
    let mut config = PoolConfig::subprocess(path);
    config.min_processes = 0;
    config.max_processes = 1;
    config.max_checkouts_per_worker = Some(1);
    config.checkout_timeout = Some(TURN_BUDGET);
    config.request_timeout = Some(TURN_BUDGET);
    config.max_decode_bytes = 1024 * 1024;
    let Ok(pool) = Pool::new(config).await else {
        return Err(RunError::WorkerUnavailable);
    };
    let repl = ReplConfig {
        script_name: SCRIPT_NAME.to_owned(),
        limits: Some(
            ResourceLimits::default()
                .max_feed_duration(TURN_BUDGET)
                .max_turn_duration(TURN_BUDGET)
                .max_memory(32 * 1024 * 1024)
                .max_recursion_depth(96)
                .max_suspensions(budget.calls + 1),
        ),
        type_check: true,
        type_check_stubs: Some(stubs),
        ..ReplConfig::default()
    };
    let Ok(mut checkout) = pool.checkout(&repl).await else {
        return Err(RunError::WorkerUnavailable);
    };
    let mut inputs = NamedValues::new();
    for &name in functions {
        inputs.push(name, MontyObject::function(name, None));
    }
    let mut quiet = on_print_sync(|_, _| {});
    let source_lines = code.lines().count();
    let event = checkout
        .feed(code, inputs, Vec::new(), false, &mut quiet)
        .await;
    let mut remaining_calls = budget.calls;
    let mut event = script_event(event, source_lines, functions)?;
    loop {
        match event {
            TurnEvent::Complete(value) => {
                let mut remaining = budget.result_bytes;
                let selected = json_value(value.as_ref(), JsonContext::Result, 0, &mut remaining)?;
                if selected.to_string().len() > budget.result_bytes {
                    return Err(RunError::ResultLimit);
                }
                return Ok(selected);
            }
            TurnEvent::FunctionCall {
                function_name,
                args,
                object_id: None,
                ..
            } => {
                if remaining_calls == 0 {
                    return Err(RunError::CallLimit);
                }
                remaining_calls -= 1;
                if !functions.contains(&function_name.as_str()) {
                    return Err(RunError::Denied);
                }
                if args.args().len() != 1 || args.kwargs().len() != 0 {
                    return Err(RunError::Arguments);
                }
                let arg = args.arg(0).ok_or(RunError::Arguments)?;
                let mut budget = MAX_ARGUMENT_BYTES;
                let params = json_value(arg, JsonContext::Argument, 0, &mut budget)?;
                if !params.is_object() {
                    return Err(RunError::Arguments);
                }
                let response = dispatch(function_name, params).await?;
                let value = monty_value(response)?;
                event = script_event(
                    checkout
                        .resume(ResumeValue::Return(value), &mut quiet)
                        .await,
                    source_lines,
                    functions,
                )?;
            }
            _ => return Err(RunError::Denied),
        }
    }
}

fn script_event(
    event: Result<TurnEvent, PoolError>,
    source_lines: usize,
    functions: &[&str],
) -> Result<TurnEvent, RunError> {
    let (kind, guidance, line) = match event {
        Ok(event) => return Ok(event),
        Err(PoolError::Typing(diagnostics)) => {
            let (header, location) = diagnostic(&diagnostics, "error[invalid-syntax]: ")
                .or_else(|| diagnostic(&diagnostics, "error["))
                .unwrap_or_default();
            let line = location
                .and_then(|location| location.trim_start().strip_prefix("--> "))
                .and_then(|location| location.split_once(':'))
                .filter(|(file, _)| *file == SCRIPT_NAME)
                .and_then(|(_, location)| location.split_once(':'))
                .and_then(|(line, _)| line.parse().ok())
                .filter(|line| (1..=source_lines).contains(line));
            if header.starts_with("error[invalid-syntax]: ") {
                ("syntax error", "check the Python syntax", line)
            } else {
                ("type check failed", type_guidance(header, functions), line)
            }
        }
        Err(PoolError::Timeout { .. } | PoolError::CpuLimit { .. }) => (
            "execution limit reached",
            "reduce the amount of work in the script",
            None,
        ),
        Err(PoolError::Runtime(error)) => {
            let line = error
                .traceback()
                .iter()
                .rev()
                .filter(|frame| frame.filename == SCRIPT_NAME)
                .find_map(|frame| {
                    usize::try_from(frame.start.line)
                        .ok()
                        .filter(|line| (1..=source_lines).contains(line))
                });
            let (kind, guidance) = match error.exc_type() {
                ExcType::SyntaxError => ("syntax error", "check the Python syntax"),
                ExcType::MemoryError | ExcType::RecursionError | ExcType::TimeoutError => (
                    "execution limit reached",
                    "use smaller values or reduce the amount of work",
                ),
                _ => (
                    "runtime error",
                    "check the operations on returned values and handle missing data",
                ),
            };
            (kind, guidance, line)
        }
        Err(_) => return Err(RunError::Script),
    };
    Err(RunError::ScriptFailure(ScriptFailure {
        kind,
        line,
        guidance,
    }))
}

fn diagnostic<'a>(diagnostics: &'a str, prefix: &str) -> Option<(&'a str, Option<&'a str>)> {
    let mut lines = diagnostics.lines();
    let header = lines.find(|line| line.starts_with(prefix))?;
    Some((header, lines.next()))
}

// Diagnostic text can contain script literals, remote names and source excerpts.
// Only return fixed messages, even for an unknown rule or a malformed header.
fn type_guidance(header: &str, functions: &[&str]) -> &'static str {
    let Some((rule, message)) = header
        .strip_prefix("error[")
        .and_then(|s| s.split_once("]: "))
    else {
        return "match the function declarations and narrow JSON values before use";
    };
    let host_call = message
        .rsplit_once(" function `")
        .and_then(|(_, callee)| callee.split_once('`'))
        .is_some_and(|(name, _)| functions.contains(&name));
    match (rule, host_call) {
        ("unresolved-reference", _) => {
            if matches!(message.split('`').nth(1), Some("true" | "false" | "null")) {
                "unresolved-reference: use Python True, False and None instead of JSON true, false and null"
            } else if functions.contains(&"mcp_read") {
                "unresolved-reference: check names in MCP scope; pass the tool name as a string to mcp_read, not as a function"
            } else {
                "unresolved-reference: define the name first or check the functions available in this scope"
            }
        }
        ("invalid-argument-type", true) => {
            "invalid-argument-type: check argument types; host functions take one positional dict, not a string"
        }
        ("unknown-argument", true) => {
            "unknown-argument: put host arguments in one positional dict, not keyword arguments"
        }
        ("missing-argument", true) => {
            "missing-argument: pass one positional dict to the host function, not keyword arguments"
        }
        ("too-many-positional-arguments", true) => {
            "too-many-positional-arguments: combine host arguments into one positional dict"
        }
        ("invalid-argument-type", false) => "invalid-argument-type: check the argument types",
        ("unknown-argument", false) => "unknown-argument: check the keyword argument names",
        ("missing-argument", false) => "missing-argument: supply all required arguments",
        ("too-many-positional-arguments", false) => {
            "too-many-positional-arguments: check the number of positional arguments"
        }
        _ => "match the function declarations and narrow JSON values before use",
    }
}

#[derive(Clone, Copy)]
enum JsonContext {
    Argument,
    Result,
}

fn json_value(
    value: ObjectRef<'_>,
    context: JsonContext,
    depth: usize,
    remaining: &mut usize,
) -> Result<Value, RunError> {
    if depth >= MAX_JSON_DEPTH || *remaining == 0 {
        return Err(RunError::JsonValue);
    }
    *remaining -= 1;
    match value.type_name() {
        "NoneType" => Ok(Value::Null),
        "bool" => value.as_bool().map(Value::Bool).ok_or(RunError::JsonValue),
        "int" => json_integer(value).map(Value::Number),
        "float" => value
            .as_float()
            .and_then(Number::from_f64)
            .map(Value::Number)
            .ok_or(RunError::UnsupportedJson("JSON numbers must be finite")),
        "str" => Ok(Value::String(json_string(value, remaining)?)),
        "tuple" if matches!(context, JsonContext::Argument) => Err(RunError::UnsupportedJson(
            "unsupported JSON type: tuple in host arguments; use a list instead",
        )),
        "list" | "tuple" => {
            let items = value.items().ok_or(RunError::JsonValue)?;
            let converted = items
                .into_iter()
                .map(|item| json_value(item, context, depth + 1, remaining));
            Ok(Value::Array(converted.collect::<Result<Vec<_>, _>>()?))
        }
        "dict" => {
            let pairs = value.pairs().ok_or(RunError::JsonValue)?;
            let mut object = Map::new();
            for (key, item) in pairs {
                let key = json_string(key, remaining)?;
                object.insert(key, json_value(item, context, depth + 1, remaining)?);
            }
            Ok(Value::Object(object))
        }
        "set" => Err(RunError::UnsupportedJson(
            "unsupported JSON type: set; use a list instead",
        )),
        _ => Err(RunError::UnsupportedJson(
            "unsupported JSON type; use None, booleans, numbers, strings, lists or string-keyed dictionaries",
        )),
    }
}

fn json_integer(value: ObjectRef<'_>) -> Result<Number, RunError> {
    if let Some(integer) = value.as_int() {
        return Ok(integer.into());
    }
    let MontyNode::BigInt(integer) = unstable::node(value) else {
        return Err(RunError::JsonValue);
    };
    u64::try_from(integer)
        .map(Number::from)
        .map_err(|_error| RunError::IntegerRange)
}

fn json_string(value: ObjectRef<'_>, remaining: &mut usize) -> Result<String, RunError> {
    let text = value.as_str().ok_or(RunError::UnsupportedJson(
        "JSON object keys must be strings",
    ))?;
    *remaining = remaining
        .checked_sub(text.len())
        .ok_or(RunError::JsonValue)?;
    Ok(text.to_owned())
}

fn monty_value(value: Value) -> Result<MontyObject, RunError> {
    let converted = match value {
        Value::Null => MontyObject::none(),
        Value::Bool(value) => MontyObject::bool(value),
        Value::Number(value) => {
            if let Some(integer) = value.as_i64() {
                MontyObject::int(integer)
            } else if let Some(integer) = value.as_u64() {
                MontyObject::bigint(integer.into())
            } else if value.is_f64() {
                MontyObject::float(value.as_f64().ok_or(RunError::JsonValue)?)
            } else {
                return Err(RunError::JsonValue);
            }
        }
        Value::String(value) => MontyObject::string(value),
        Value::Array(values) => {
            let items = values.into_iter().map(monty_value);
            MontyObject::list(items.collect::<Result<Vec<_>, _>>()?)
        }
        Value::Object(values) => {
            let pairs = values
                .into_iter()
                .map(|(key, value)| Ok((MontyObject::string(key), monty_value(value)?)));
            MontyObject::dict(pairs.collect::<Result<Vec<_>, RunError>>()?)
        }
    };
    Ok(converted)
}

#[cfg(test)]
mod tests {
    use super::*;

    proptest::proptest! {
        #[test]
        fn prop_nested_tuples_are_results_only(items in proptest::collection::vec(".{0,8}", 0..6), depth in 1_usize..8) {
            let mut value = MontyObject::tuple(items.iter().cloned().map(MontyObject::string).collect::<Vec<_>>());
            let mut expected = serde_json::json!(items);
            let mut cost = 1 + items.iter().map(|s| s.len() + 1).sum::<usize>();
            for i in 0..depth {
                value = if i % 2 == 0 { MontyObject::list([value]) } else { MontyObject::tuple([value]) };
                expected = Value::Array(vec![expected]);
                cost += 1;
            }
            let mut budget = cost;
            assert_eq!(json_value(value.as_ref(), JsonContext::Result, 0, &mut budget).unwrap(), expected);
            assert_eq!(budget, 0);
            let mut short = cost - 1;
            assert!(matches!(json_value(value.as_ref(), JsonContext::Result, 0, &mut short), Err(RunError::JsonValue)));
            assert!(matches!(json_value(value.as_ref(), JsonContext::Argument, 0, &mut cost), Err(RunError::UnsupportedJson(_))));
        }

        #[test]
        fn prop_json_round_trip_preserves_integer_ranges_and_keys(n in proptest::num::u64::ANY, i in proptest::num::i64::ANY, key in ".{0,32}") {
            let original = serde_json::json!({(key): [n, i, null, true]});
            let object = monty_value(original.clone()).unwrap();
            for context in [JsonContext::Result, JsonContext::Argument] {
                let mut budget = 1024;
                assert_eq!(json_value(object.as_ref(), context, 0, &mut budget).unwrap(), original);
            }
        }
    }

    #[test]
    fn tuples_are_only_converted_in_script_results() {
        let pair = MontyObject::tuple([MontyObject::string("ok"), MontyObject::int(1)]);
        let value = MontyObject::dict([(MontyObject::string("pair"), pair)]);
        let mut budget = 32;
        assert_eq!(
            json_value(value.as_ref(), JsonContext::Result, 0, &mut budget).unwrap(),
            serde_json::json!({"pair": ["ok", 1]})
        );
        assert!(matches!(
            json_value(value.as_ref(), JsonContext::Argument, 0, &mut budget),
            Err(RunError::UnsupportedJson(_))
        ));
    }
}
