//! A single newline-framed JSON-RPC connection to a session-owned process.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::mcp::events::Capability;
use crate::mcp::http::{self, DiscoveryError, MAX_REPLY_BYTES};

type Answer = oneshot::Sender<Result<Value, DiscoveryError>>;
type Streams = BTreeMap<u32, mpsc::Sender<Result<Value, DiscoveryError>>>;

struct OpenStream {
    params: Value,
    frames: mpsc::Sender<Result<Value, DiscoveryError>>,
}

struct Exchange {
    method: String,
    params: Value,
    answer: Answer,
}

struct Pipes {
    requests: mpsc::Sender<Exchange>,
    event_requests: mpsc::Sender<Exchange>,
    streams: mpsc::Sender<OpenStream>,
    _shutdown: DropGuard,
}

pub(super) struct StdioConnection {
    pipes: Mutex<Pipes>,
    modern: bool,
    events_opt_in: bool,
    events: Option<Capability>,
}

impl StdioConnection {
    pub(super) async fn connect(
        command: &str,
        args: &[String],
        cwd: &Path,
        events_opt_in: bool,
    ) -> Result<(Self, String, bool), DiscoveryError> {
        let mut transport = Self::spawn(command, args, cwd)?;
        transport.events_opt_in = events_opt_in;
        let discovery = tokio::time::timeout(
            Duration::from_secs(2),
            transport.request("server/discover", json!({})),
        )
        .await;
        let info = match discovery {
            Ok(Ok(info)) => {
                if !info["supportedVersions"]
                    .as_array()
                    .is_some_and(|versions| {
                        versions
                            .iter()
                            .any(|version| version == http::MODERN_VERSION)
                    })
                {
                    return Err(DiscoveryError::Version);
                }
                info
            }
            Ok(Err(error @ DiscoveryError::Rpc(-32022..=-32020))) => return Err(error),
            Ok(Err(DiscoveryError::Rpc(_))) | Err(_) => {
                transport.modern = false;
                let info = transport.request("initialize", json!({
                    "protocolVersion": http::LEGACY_VERSIONS[0], "capabilities": {}, "clientInfo": http::client_info(),
                })).await?;
                if !info["protocolVersion"].as_str().is_some_and(|version| {
                    http::LEGACY_VERSIONS.contains(&version) || version == "2024-11-05"
                }) {
                    return Err(DiscoveryError::Version);
                }
                transport
                    .request("notifications/initialized", json!({}))
                    .await?;
                info
            }
            Ok(Err(error)) => return Err(error),
        };
        let capabilities = info["capabilities"]
            .as_object()
            .ok_or(DiscoveryError::InvalidReply)?;
        let server_info = if transport.modern {
            &info["_meta"]["io.modelcontextprotocol/serverInfo"]
        } else {
            &info["serverInfo"]
        };
        let title = server_info["title"]
            .as_str()
            .or_else(|| server_info["name"].as_str())
            .and_then(http::sanitize_title)
            .unwrap_or_else(|| "Local MCP server".into());
        if events_opt_in && transport.modern {
            transport.events = Capability::from_discovery(&info);
        }
        Ok((transport, title, capabilities.contains_key("tools")))
    }

    pub(super) fn events(&self) -> Option<Capability> {
        self.events
    }

    // All subscriptions share one replacement after EOF. Never replay a tool request.
    pub(super) async fn reconnect(
        &self,
        command: &str,
        args: &[String],
        cwd: &Path,
        permits: impl Fn() -> bool,
    ) -> Result<(), DiscoveryError> {
        let mut pipes = self.pipes.lock().await;
        if pipes.streams.is_closed() && permits() {
            let (replacement, _, _) = Self::connect(command, args, cwd, true).await?;
            if replacement.events.is_none() {
                return Err(DiscoveryError::Version);
            }
            *pipes = replacement.pipes.into_inner();
        }
        Ok(())
    }

    fn spawn(command: &str, args: &[String], cwd: &Path) -> Result<Self, DiscoveryError> {
        let mut command = Command::new(command);
        command
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn()?;
        let stdin = child.stdin.take().ok_or_else(disconnected)?;
        let stdout = child.stdout.take().ok_or_else(disconnected)?;
        let (requests, receiver) = mpsc::channel(1);
        let (event_requests, event_receiver) = mpsc::channel(1);
        let (streams, stream_receiver) = mpsc::channel(1);
        let process = LocalProcess(child);
        let shutdown = CancellationToken::new();
        let guard = shutdown.clone().drop_guard();
        tokio::spawn(async move {
            let _process = process;
            tokio::select! {
                () = shutdown.cancelled() => (),
                _ = serve(stdin, stdout, receiver, event_receiver, stream_receiver) => (),
            }
            // Give the whole group time to exit on EOF, including children started
            // by a launcher. Keeping the leader unreaped pins the group ID until
            // LocalProcess terminates any remaining members.
            tokio::time::sleep(crate::process::EXIT_STDIO_GRACE).await;
        });
        Ok(Self {
            pipes: Mutex::new(Pipes {
                requests,
                event_requests,
                streams,
                _shutdown: guard,
            }),
            modern: true,
            events_opt_in: false,
            events: None,
        })
    }

    pub(super) async fn stream(
        &self,
        mut params: Value,
    ) -> Result<mpsc::Receiver<Result<Value, DiscoveryError>>, DiscoveryError> {
        if self.events.is_none() {
            return Err(DiscoveryError::Version);
        }
        params["_meta"] = http::request_metadata(true);
        // Keep one slot for terminal revocation, even during a burst of events.
        let (frames, receiver) = mpsc::channel(17);
        let streams = self.pipes.lock().await.streams.clone();
        streams
            .send(OpenStream { params, frames })
            .await
            .map_err(|_closed| disconnected())?;
        Ok(receiver)
    }

    pub(super) async fn request(
        &self,
        method: &str,
        mut params: Value,
    ) -> Result<Value, DiscoveryError> {
        if self.modern {
            params["_meta"] = http::request_metadata(self.events_opt_in);
        }
        let (answer, response) = oneshot::channel();
        let lane = if self.events.is_some() && method.starts_with("events/") {
            self.pipes.lock().await.event_requests.clone()
        } else {
            self.pipes.lock().await.requests.clone()
        };
        lane.send(Exchange {
            method: method.to_owned(),
            params,
            answer,
        })
        .await
        .map_err(|_closed| disconnected())?;
        response.await.map_err(|_closed| disconnected())?
    }
}

struct LocalProcess(Child);

impl Drop for LocalProcess {
    fn drop(&mut self) {
        // Launchers such as npx may start the actual server as a child of their own.
        #[cfg(unix)]
        if let Some(pid) = self
            .0
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        let _ = self.0.start_kill();
    }
}

fn disconnected() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "local MCP process disconnected")
}

async fn write_message(stdin: &mut ChildStdin, message: Value) -> Result<(), DiscoveryError> {
    let mut line = serde_json::to_vec(&message).map_err(|_json| DiscoveryError::InvalidReply)?;
    line.push(b'\n');
    stdin.write_all(&line).await?;
    Ok(())
}

async fn read_message(
    stdout: &mut BufReader<ChildStdout>,
    line: &mut Vec<u8>,
) -> Result<Value, DiscoveryError> {
    // read_until preserves partial bytes in line when another select branch wins.
    let remaining = (MAX_REPLY_BYTES + 1 - line.len()) as u64;
    let read = stdout.take(remaining).read_until(b'\n', line).await?;
    if read == 0 {
        return Err(disconnected().into());
    }
    if line.len() > MAX_REPLY_BYTES {
        return Err(DiscoveryError::ReplyLimit);
    }
    if line.last() != Some(&b'\n') {
        return Err(DiscoveryError::InvalidReply);
    }
    let message = serde_json::from_slice(line).map_err(|_json| DiscoveryError::InvalidReply)?;
    line.clear();
    Ok(message)
}

async fn serve(
    mut stdin: ChildStdin,
    stdout: ChildStdout,
    mut requests: mpsc::Receiver<Exchange>,
    mut event_requests: mpsc::Receiver<Exchange>,
    mut openings: mpsc::Receiver<OpenStream>,
) -> Result<(), DiscoveryError> {
    let mut stdout = BufReader::new(stdout);
    let mut line = Vec::new();
    let mut ordinary = None;
    let mut events = None;
    let mut streams = Streams::new();
    let mut id = 0_u32;
    loop {
        tokio::select! {
            opening = openings.recv(), if streams.len() < 16 => {
                let Some(OpenStream {params, frames}) = opening else { return Ok(()); };
                if frames.is_closed() { continue; }
                id = id.checked_add(1).ok_or(DiscoveryError::InvalidReply)?;
                write_message(&mut stdin, json!({"jsonrpc":"2.0", "id":id,
                    "method":"events/stream", "params":params})).await?;
                streams.insert(id, frames);
            }
            closed = closed_stream(&streams) => {
                streams.remove(&closed);
                send_cancel(&mut stdin, closed).await?;
            }
            exchange = requests.recv(), if ordinary.is_none() => {
                let Some(exchange) = exchange else { return Ok(()); };
                ordinary = dispatch(&mut stdin, &mut id, exchange).await?;
            }
            exchange = event_requests.recv(), if events.is_none() => {
                let Some(exchange) = exchange else { return Ok(()); };
                events = dispatch(&mut stdin, &mut id, exchange).await?;
            }
            request_id = cancelled(&mut ordinary) => {
                ordinary = None;
                send_cancel(&mut stdin, request_id).await?;
            }
            request_id = cancelled(&mut events) => {
                events = None;
                send_cancel(&mut stdin, request_id).await?;
            }
            message = read_message(&mut stdout, &mut line) => {
                match message {
                    Ok(message) => handle_message(&mut stdin, message, id, [&mut ordinary, &mut events], &mut streams).await?,
                    Err(error) => {
                        if let Some((_, answer)) = ordinary.take().or_else(|| events.take()) {
                            let _ = answer.send(Err(error));
                        }
                        return Ok(());
                    }
                }
            }
        }
    }
}

type Pending = Option<(u32, Answer)>;

async fn closed_stream(streams: &Streams) -> u32 {
    if streams.is_empty() {
        return std::future::pending().await;
    }
    let waits = streams.iter().map(|(&id, sender)| {
        Box::pin(async move {
            sender.closed().await;
            id
        })
    });
    futures_util::future::select_all(waits).await.0
}

async fn dispatch(
    stdin: &mut ChildStdin,
    id: &mut u32,
    exchange: Exchange,
) -> Result<Pending, DiscoveryError> {
    let Exchange {
        method,
        params,
        answer,
    } = exchange;
    if answer.is_closed() {
        return Ok(None);
    }
    let mut message = json!({"jsonrpc": "2.0", "method": method, "params": params});
    if method.starts_with("notifications/") {
        write_message(stdin, message).await?;
        let _ = answer.send(Ok(Value::Null));
        return Ok(None);
    }
    *id = id.checked_add(1).ok_or(DiscoveryError::InvalidReply)?;
    message["id"] = json!(*id);
    write_message(stdin, message).await?;
    Ok(Some((*id, answer)))
}

async fn cancelled(pending: &mut Pending) -> u32 {
    match pending {
        Some((id, answer)) => {
            answer.closed().await;
            *id
        }
        None => std::future::pending().await,
    }
}

async fn send_cancel(stdin: &mut ChildStdin, id: u32) -> Result<(), DiscoveryError> {
    write_message(
        stdin,
        json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id},
        }),
    )
    .await
}

async fn handle_message(
    stdin: &mut ChildStdin,
    message: Value,
    id: u32,
    lanes: [&mut Pending; 2],
    streams: &mut Streams,
) -> Result<(), DiscoveryError> {
    if message["jsonrpc"] != "2.0" {
        return Err(DiscoveryError::InvalidReply);
    }
    if let Some(method) = message["method"].as_str() {
        let Some(request_id) = message.get("id") else {
            if method.starts_with("notifications/events/")
                && let Some(sid) =
                    message["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"]
                        .as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                && let Some(frames) = streams.get(&sid)
                && ((frames.capacity() <= 1 && method != "notifications/events/terminated")
                    || frames.try_send(Ok(message)).is_err())
            {
                // Never block ordinary calls on a slow consumer. It resumes at its checkpoint.
                streams.remove(&sid);
                send_cancel(stdin, sid).await?;
            }
            return Ok(());
        };
        // Legacy servers can initiate pings. Cupel advertises no client capabilities.
        let response = if method == "ping" {
            json!({"jsonrpc": "2.0", "id": request_id, "result": {}})
        } else {
            json!({"jsonrpc": "2.0", "id": request_id, "error": {"code": -32601, "message": "Method not found"}})
        };
        return write_message(stdin, response).await;
    }
    let reply_id = message["id"].as_u64().ok_or(DiscoveryError::InvalidReply)?;
    if reply_id > u64::from(id) {
        return Err(DiscoveryError::InvalidReply);
    }
    if let Some(frames) = streams.remove(&(reply_id as u32)) {
        if let Err(error) = http::decode_envelope(message, reply_id as u32, false) {
            let _ = frames.try_send(Err(error));
        }
        return Ok(());
    }
    // A legacy server can finish a cancelled request after our next request started.
    for pending in lanes {
        if pending
            .as_ref()
            .is_some_and(|(id, _)| reply_id == u64::from(*id))
            && let Some((id, answer)) = pending.take()
        {
            let result = http::decode_envelope(message, id, false)
                .and_then(|result| result.ok_or(DiscoveryError::InvalidReply));
            let _ = answer.send(result);
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use std::time::Duration;

    use super::StdioConnection;
    use crate::mcp::tests::ExportDir;

    #[tokio::test]
    async fn cancellation_preserves_the_next_reply_without_replaying_the_call() {
        let root = ExportDir::new();
        let server = r#"
import json, sys
from pathlib import Path

def receive():
    return json.loads(sys.stdin.readline())

first = receive()
assert first["method"] == "tools/call"
Path("received").touch()
cancel = receive()
assert cancel["method"] == "notifications/cancelled" and cancel["params"]["requestId"] == first["id"]
second = receive()
assert second["method"] == "tools/list" and second["id"] != first["id"]
for msg in [first, second]:
    print(json.dumps({"jsonrpc":"2.0", "id":msg["id"], "result":{"received":msg["method"]}}), flush=True)
"#;
        let transport =
            StdioConnection::spawn("python3", &["-c".into(), server.into()], root.path()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let first = transport.request("tools/call", json!({"name":"edit", "arguments":{}}));
            tokio::select! {
                reply = first => panic!("call completed before cancellation: {reply:?}"),
                () = async {
                    while !tokio::fs::try_exists(root.path().join("received")).await.unwrap() {
                        tokio::task::yield_now().await;
                    }
                } => (),
            }
            assert_eq!(
                transport.request("tools/list", json!({})).await.unwrap(),
                json!({"received":"tools/list"})
            );
        })
        .await
        .expect("a new request must finish after cancellation");
    }
}
