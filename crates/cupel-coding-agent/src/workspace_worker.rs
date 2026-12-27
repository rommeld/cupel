use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cupel_agent::types::{AgentTool, AgentToolResult, ToolError, ToolExecutionMode, ToolUpdateFn};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::hooks::HookRunner;
use crate::jobs::Jobs;
use crate::source_observations::SourceObservations;
use crate::undo::UndoJournal;

pub(crate) const SOCKET: &str = "/run/cupel-workspace.sock";
const MAX_FRAME: usize = 12 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
pub(crate) enum Request {
    Tool {
        name: String,
        id: String,
        args: Value,
    },
    ForegroundBash {
        id: String,
        args: Value,
    },
    Code {
        id: String,
        args: Value,
        deny: Vec<String>,
        read_only: bool,
    },
    Hook {
        name: String,
        payload: String,
    },
    BeginTurn,
    ResetJobs,
    Changes,
    Undo,
}

async fn send(writer: &mut (impl AsyncWrite + Unpin), message: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(message)?;
    if bytes.len() > MAX_FRAME {
        return Err(io::Error::other("workspace message too large"));
    }
    writer
        .write_u32(u32::try_from(bytes.len()).map_err(io::Error::other)?)
        .await?;
    writer.write_all(&bytes).await?;
    writer.flush().await
}

async fn receive<T>(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<T>
where
    T: DeserializeOwned,
{
    let len = reader.read_u32().await? as usize;
    if len > MAX_FRAME {
        return Err(io::Error::other("workspace message too large"));
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[derive(Default)]
pub(crate) struct Client(Mutex<Option<UnixStream>>);

pub(crate) fn connection() -> io::Result<std::os::unix::net::UnixStream> {
    use std::io::Read as _;
    let mut socket = std::os::unix::net::UnixStream::connect(SOCKET)?;
    socket.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
    let mut hello = [0; 8];
    socket.read_exact(&mut hello)?;
    #[expect(
        clippy::big_endian_bytes,
        reason = "the worker writes its uid with AsyncWriteExt::write_u32"
    )]
    let uid = u32::from_be_bytes([hello[4], hello[5], hello[6], hello[7]]);
    if &hello[..4] != b"CPW1" || uid == 0 || uid == rustix::process::geteuid().as_raw() {
        return Err(io::Error::other(
            "workspace worker did not confirm a separate identity",
        ));
    }
    Ok(socket)
}

impl Client {
    pub(crate) fn connect() -> Self {
        let stream = connection().and_then(|stream| {
            stream.set_nonblocking(true)?;
            UnixStream::from_std(stream)
        });
        Self(Mutex::new(stream.ok()))
    }

    pub(crate) async fn request<T>(&self, request: Request) -> Result<T, String>
    where
        T: DeserializeOwned,
    {
        let mut connection = self.0.lock().await;
        let mut stream = connection
            .take()
            .ok_or("workspace worker disconnected; start a new session")?;
        send(&mut stream, &request)
            .await
            .map_err(|e| e.to_string())?;
        let reply: Result<T, String> = receive(&mut stream).await.map_err(|e| e.to_string())?;
        *connection = Some(stream);
        reply
    }

    pub(crate) async fn notify(&self, request: Request) {
        if let Err(error) = self.request::<()>(request).await {
            tracing::warn!("workspace worker: {error}");
        }
    }

    async fn request_code(
        &self,
        request: Request,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult, ToolError> {
        let mut connection = self.0.lock().await;
        if cancel.is_cancelled() {
            return Err("workspace request cancelled before dispatch".into());
        }
        let mut stream = connection
            .take()
            .ok_or("workspace worker disconnected; start a new session")?;
        send(&mut stream, &request).await?;
        let result = {
            let (mut reader, mut writer) = stream.split();
            let mut reply = std::pin::pin!(receive::<Result<AgentToolResult, String>>(&mut reader));
            tokio::select! {
                biased;
                result = &mut reply => {
                    writer.write_u8(0).await?;
                    result
                }
                () = cancel.cancelled() => {
                    writer.write_u8(1).await?;
                    reply.await
                }
            }?
        };
        *connection = Some(stream);
        Ok(result?)
    }

    pub(crate) fn tool(self: &Arc<Self>, schema: Arc<dyn AgentTool>) -> Arc<dyn AgentTool> {
        Arc::new(RemoteTool {
            client: Arc::clone(self),
            schema,
            foreground_bash: false,
            code_policy: None,
        })
    }

    pub(crate) fn code_tool(
        self: &Arc<Self>,
        schema: Arc<dyn AgentTool>,
        deny: Vec<String>,
        skill: Arc<crate::mcp::SkillPolicy>,
    ) -> Arc<dyn AgentTool> {
        Arc::new(RemoteTool {
            client: Arc::clone(self),
            schema,
            foreground_bash: false,
            code_policy: Some((deny, skill)),
        })
    }

    pub(crate) fn foreground_bash(self: &Arc<Self>, cwd: &std::path::Path) -> Arc<dyn AgentTool> {
        Arc::new(RemoteTool {
            client: Arc::clone(self),
            schema: Arc::new(crate::tools::bash::BashTool::foreground_only(cwd)),
            foreground_bash: true,
            code_policy: None,
        })
    }
}

struct RemoteTool {
    client: Arc<Client>,
    schema: Arc<dyn AgentTool>,
    foreground_bash: bool,
    code_policy: Option<(Vec<String>, Arc<crate::mcp::SkillPolicy>)>,
}

#[async_trait::async_trait]
impl AgentTool for RemoteTool {
    fn name(&self) -> &str {
        self.schema.name()
    }
    fn description(&self) -> &str {
        self.schema.description()
    }
    fn parameters(&self) -> Value {
        self.schema.parameters()
    }
    fn describe_call(&self, args: &Value) -> String {
        self.schema.describe_call(args)
    }
    fn execution_mode(&self) -> Option<ToolExecutionMode> {
        self.schema.execution_mode()
    }
    async fn execute(
        &self,
        tool_call_id: &str,
        args: Value,
        cancel: CancellationToken,
        on_update: Option<ToolUpdateFn>,
    ) -> Result<AgentToolResult, ToolError> {
        if let Some((deny, skill)) = &self.code_policy {
            if crate::tools::explore::remote_scope(&args).unwrap_or(false) {
                return self
                    .schema
                    .execute(tool_call_id, args, cancel, on_update)
                    .await;
            }
            return self
                .client
                .request_code(
                    Request::Code {
                        id: tool_call_id.into(),
                        args,
                        deny: deny.clone(),
                        read_only: skill.active(),
                    },
                    &cancel,
                )
                .await;
        }
        let id = tool_call_id.into();
        let call = if self.foreground_bash {
            Request::ForegroundBash { id, args }
        } else {
            Request::Tool {
                name: self.name().into(),
                id,
                args,
            }
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err("workspace request cancelled".into()),
            result = self.client.request(call) => Ok(result?),
        }
    }
}

struct Worker {
    cwd: PathBuf,
    jobs: Arc<Jobs>,
    observations: Arc<SourceObservations>,
    undo: Arc<UndoJournal>,
    hooks: HookRunner,
    code_instructions: tokio::sync::OnceCell<(
        Arc<Mutex<crate::instruction_cache::InstructionCache>>,
        Vec<crate::skills::Skill>,
    )>,
}

impl Worker {
    async fn handle(
        &mut self,
        request: Request,
        cancel: CancellationToken,
    ) -> Result<Value, ToolError> {
        match request {
            Request::ForegroundBash { id, args } => {
                let result = crate::tools::bash::BashTool::foreground_only(&self.cwd)
                    .with_jobs(Arc::clone(&self.jobs))
                    .execute(&id, args, CancellationToken::new(), None)
                    .await?;
                Ok(serde_json::to_value(result)?)
            }
            Request::Code {
                id,
                args,
                deny,
                read_only,
            } => {
                let (guard, _) = crate::guard::BashGuard::new(&deny);
                let mut actions = crate::bootstrap::code_actions(
                    &self.cwd,
                    &self.observations,
                    &self.jobs,
                    &self.undo,
                    Arc::new(guard),
                );
                let (instructions, skills) = self
                    .code_instructions
                    .get_or_init(|| async {
                        let (skills, _) = crate::skills::discover(None, &self.cwd);
                        let roots = crate::resources::roots_for(None, &self.cwd);
                        let (cache, _, _) =
                            crate::instruction_cache::InstructionCache::load(&roots, &skills).await;
                        (Arc::new(Mutex::new(cache)), skills)
                    })
                    .await;
                let reader = crate::tools::read::ReadTool::new(&self.cwd)
                    .with_instructions(Arc::clone(instructions));
                if read_only {
                    actions.tools.clear();
                }
                actions.skills.clone_from(skills);
                let tool = crate::bootstrap::workspace_code(
                    &self.cwd,
                    reader,
                    &self.observations,
                    actions,
                    crate::mcp::worker::installed_path(),
                )?;
                let result = tool.execute(&id, args, cancel, None).await?;
                Ok(serde_json::to_value(result)?)
            }
            Request::Tool { name, id, args } => {
                let tools = crate::bootstrap::workspace_tools(
                    &self.cwd,
                    crate::tools::read::ReadTool::new(&self.cwd),
                    Some(&self.undo),
                    &self.observations,
                    &self.jobs,
                );
                let tool = tools
                    .iter()
                    .find(|t| t.name() == name)
                    .ok_or("unknown workspace tool")?;
                let result = tool
                    .execute(&id, args, CancellationToken::new(), None)
                    .await?;
                Ok(serde_json::to_value(result)?)
            }
            Request::Hook { name, payload } => {
                self.hooks.dispatch_payload(&name, &payload).await;
                Ok(Value::Null)
            }
            Request::BeginTurn => {
                self.undo.begin_turn().await;
                Ok(Value::Null)
            }
            Request::ResetJobs => {
                self.jobs.shutdown().await;
                self.jobs = Arc::default();
                Ok(Value::Null)
            }
            Request::Changes => Ok(Value::String(self.undo.changes().await?)),
            Request::Undo => {
                self.jobs.require_idle()?;
                Ok(serde_json::to_value(self.undo.undo().await?)?)
            }
        }
    }
}

pub async fn serve() -> io::Result<()> {
    let uid = rustix::process::geteuid();
    if uid.is_root()
        || uid != rustix::process::getuid()
        || std::fs::read_dir("/var/lib/cupel-control").is_ok()
    {
        return Err(io::Error::other(
            "refusing to execute workspace tools with host privileges",
        ));
    }
    let cwd = std::env::current_dir()?;
    let id = format!(
        "worker-{:016x}",
        getrandom::u64().map_err(io::Error::other)?
    );
    let session = Path::new("/tmp").join(&id).join("session.jsonl");
    let mut worker = Worker {
        jobs: Arc::default(),
        observations: Arc::default(),
        undo: crate::undo::shared(Some(&session), &cwd),
        hooks: HookRunner::new(vec![cwd.join(".cupel")], &id, &session, &cwd),
        code_instructions: tokio::sync::OnceCell::new(),
        cwd,
    };
    let (input, mut output) = (tokio::io::stdin(), tokio::io::stdout());
    output.write_all(b"CPW1").await?;
    output.write_u32(uid.as_raw()).await?;
    output.flush().await?;
    run_session(&mut worker, input, output).await?;
    worker.jobs.shutdown().await;
    worker.undo.cleanup().await.map_err(io::Error::other)
}

async fn run_session(
    worker: &mut Worker,
    mut input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
) -> io::Result<()> {
    loop {
        let request = match receive(&mut input).await {
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            other => other?,
        };
        let cancel = CancellationToken::new();
        if matches!(request, Request::Code { .. }) {
            let mut work = std::pin::pin!(worker.handle(request, cancel.clone()));
            tokio::select! {
                result = &mut work => {
                    send(&mut output, &result.map_err(|error| error.to_string())).await?;
                    if input.read_u8().await.is_err() { break; }
                }
                signal = input.read_u8() => {
                    cancel.cancel();
                    let result = work.await.map_err(|error| error.to_string());
                    if signal.is_err() { break; }
                    send(&mut output, &result).await?;
                }
            }
            continue;
        }
        let reply = tokio::select! {
            result = worker.handle(request, cancel) => result.map_err(|e| e.to_string()),
            _ = input.read_u8() => break,
        };
        send(&mut output, &reply).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires the pinned Monty worker beside the test executable"]
    async fn cancellation_returns_the_completed_patch_and_keeps_undo() {
        use serde_json::json;

        let project = tempfile::tempdir().unwrap();
        let cwd = project.path();
        let target = cwd.join("source.txt");
        std::fs::write(&target, "before\n").unwrap();
        let journal = cwd.join("session.jsonl");
        let mut worker = Worker {
            cwd: cwd.to_owned(),
            jobs: Arc::default(),
            observations: Arc::default(),
            undo: crate::undo::shared(Some(&journal), cwd),
            hooks: HookRunner::new(Vec::new(), "fixture", &journal, cwd),
            code_instructions: tokio::sync::OnceCell::new(),
        };
        assert!(crate::mcp::worker::installed_path().is_some());
        let (control, guest) = UnixStream::pair().unwrap();
        let client = Client(Mutex::new(Some(control)));
        let (read, write) = guest.into_split();
        let server = tokio::spawn(async move { run_session(&mut worker, read, write).await });
        client.request::<()>(Request::BeginTurn).await.unwrap();
        let cancel = CancellationToken::new();
        let script = "r = read({'path':'source.txt'})\napply_patch({'input':'*** Begin Patch\\n*** Update File: source.txt\\n@@\\n-before\\n+after\\n*** End Patch','expectedObservations':[r['observation']]})\nbash({'command':'touch entered; sleep 30','timeout':35})";
        let stop = async {
            tokio::time::timeout(std::time::Duration::from_secs(8), async {
                while !cwd.join("entered").exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            cancel.cancel();
        };
        let (result, ()) = tokio::join!(
            client.request_code(
                Request::Code {
                    id: "write".into(),
                    args: json!({"code":script}),
                    deny: vec![],
                    read_only: false,
                },
                &cancel
            ),
            stop
        );
        let details = result.unwrap().details.unwrap();
        assert_eq!(details["scriptFailureKind"], "cancelled");
        assert_eq!(details["codeOperations"][1]["status"], "completed");
        assert!(details["diff"].as_str().unwrap().contains("after"));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "after\n");
        client.request::<Value>(Request::Undo).await.unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "before\n");
        drop(client);
        server.await.unwrap().unwrap();
    }
}
