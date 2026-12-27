use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::net::Ipv4Addr;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONTENT_TYPE, ORIGIN};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore};
use tokio::time;

use crate::mcp::account::Account;
use crate::mcp::dispatch::{WireValidators, validator};
use crate::mcp::http::{
    self, BROKER_EXTENSION, Connection, MAX_REPLY_BYTES, MODERN_VERSION, WireTool,
};
use crate::mcp::outcomes::CallOutcomes;
use crate::mcp::worker::RunError;
use crate::mcp::{AuthMethod, LoadError, Registry};

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(super) use tests::OAuthUpstream;

const UPSTREAM_BUDGET: Duration = Duration::from_secs(15);
const BODY_BUDGET: Duration = Duration::from_secs(5);
const MAX_BODY_BYTES: usize = 32 * 1024;
const MAX_POLICY_BYTES: u64 = 64 * 1024;

#[derive(Debug, Error)]
pub enum BrokerError {
    #[error("cannot read broker policy at {}", .path.display())]
    PolicyRead {
        path: std::path::PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid broker policy: {0}")]
    PolicyFormat(#[source] serde_json::Error),
    #[error(
        "broker policy for tool {0:?} must have a valid object schema with additionalProperties set to false"
    )]
    PolicyTool(String),
    #[error("no upstream MCP registration named {0:?}")]
    Registration(String),
    #[error("a broker cannot use a broker registration as its upstream")]
    NestedBroker,
    #[error(
        "a registration requiring interactive permission checks cannot be an unattended broker upstream"
    )]
    InteractiveUpstream,
    #[error("a broker upstream requires an HTTPS registration")]
    LocalUpstream,
    #[error(transparent)]
    Registry(#[from] LoadError),
    #[error("cannot connect to the upstream MCP endpoint: {0}")]
    Upstream(String),
    #[error("broker tool {0:?} does not fit within the MCP reply limit")]
    ToolReplyLimit(String),
    #[error("cannot serialize the broker tool catalog")]
    CatalogSerialization(#[source] serde_json::Error),
    #[error("broker I/O failed: {0}")]
    Io(#[from] io::Error),
}

pub async fn serve_broker(
    home: &Path,
    id: &str,
    port: u16,
    policy_path: &Path,
) -> Result<(), BrokerError> {
    let policy_source = read_policy(policy_path).map_err(|source| BrokerError::PolicyRead {
        path: policy_path.to_owned(),
        source,
    })?;
    let policy = WritePolicy::parse(&policy_source)?;
    let registry = Registry::load(Some(home))?;
    let upstream = registry
        .servers
        .get(id)
        .ok_or_else(|| BrokerError::Registration(id.to_owned()))?;
    if upstream.auth() == AuthMethod::Broker {
        return Err(BrokerError::NestedBroker);
    }
    if upstream.permissions().is_some() {
        return Err(BrokerError::InteractiveUpstream);
    }
    let url = upstream.url().ok_or(BrokerError::LocalUpstream)?;
    let upstream_error = |error: &dyn std::fmt::Display| BrokerError::Upstream(error.to_string());
    let (connection, catalog) = time::timeout(UPSTREAM_BUDGET, async {
        let client =
            http::client(upstream.tls_ca_pem.as_deref()).map_err(|error| upstream_error(&error))?;
        let account = if upstream.auth().uses_credentials() {
            Some(
                Account::connect(home, id, upstream)
                    .await
                    .map_err(|error| upstream_error(&error))?,
            )
        } else {
            None
        };
        Connection::discover(client, url.clone(), account)
            .await
            .map_err(|error| upstream_error(&error))
    })
    .await
    .map_err(|error| upstream_error(&error))??;
    let catalog = Catalog::new(policy.filter(catalog.tools, &upstream.allow_read))?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    let home = home.to_owned();
    let registration = id.to_owned();
    let binding = upstream.clone();
    let policy_path = policy_path.to_owned();
    let broker = Arc::new(Broker {
        connection,
        catalog,
        binding_current: Box::new(move || {
            read_policy(&policy_path).is_ok_and(|contents| contents == policy_source)
                && Registry::load(Some(&home)).is_ok_and(|registry| {
                    registry
                        .servers
                        .get(&registration)
                        .is_some_and(|server| server == &binding)
                })
        }),
        policy,
        mutation: Mutex::new(()),
    });
    writeln!(
        io::stderr(),
        "MCP broker for {} listening on {}/mcp",
        json!(id),
        listener.local_addr()?
    )?;
    serve(listener, broker).await.map_err(BrokerError::Io)
}

fn read_policy(path: &Path) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("broker policy is not a regular file"));
    }
    let mut data = Vec::new();
    file.take(MAX_POLICY_BYTES + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_POLICY_BYTES {
        return Err(io::Error::other("broker policy exceeds the byte limit"));
    }
    Ok(data)
}

struct WritePolicy(BTreeMap<String, jsonschema::Validator>);

impl WritePolicy {
    fn parse(source: &[u8]) -> Result<Self, BrokerError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Config {
            allow_write: BTreeMap<String, Value>,
        }
        let config: Config = serde_json::from_slice(source).map_err(BrokerError::PolicyFormat)?;
        let mut tools = BTreeMap::new();
        for (name, schema) in config.allow_write {
            if schema["type"] != "object" || schema["additionalProperties"] != false {
                return Err(BrokerError::PolicyTool(name));
            }
            let compiled =
                validator(&schema).map_err(|_schema| BrokerError::PolicyTool(name.clone()))?;
            tools.insert(name, compiled);
        }
        Ok(Self(tools))
    }

    fn filter(&self, tools: Vec<WireTool>, reads: &BTreeSet<String>) -> Vec<WireTool> {
        tools
            .into_iter()
            .filter(|tool| {
                if tool.read_only() {
                    reads.contains(&tool.name)
                } else {
                    self.0.contains_key(&tool.name)
                }
            })
            .collect()
    }

    fn allows(&self, name: &str, args: &Value) -> bool {
        self.0.get(name).is_some_and(|schema| schema.is_valid(args))
    }
}

struct Catalog {
    tools: Vec<WireTool>,
    pages: Vec<Range<usize>>,
}

impl Catalog {
    fn new(tools: Vec<WireTool>) -> Result<Self, BrokerError> {
        // Budget for the longest request ID and the cursor this page will emit.
        let capacity = |next| {
            let envelope = rpc_result(u64::MAX, list_result(&[], next));
            MAX_REPLY_BYTES - envelope.to_string().len()
        };
        let final_capacity = capacity(None);
        let mut page_capacity = capacity(Some(1));
        let mut pages = Vec::new();
        let mut start = 0;
        let mut used = 0;
        for (index, tool) in tools.iter().enumerate() {
            let size = serde_json::to_vec(tool)
                .map_err(BrokerError::CatalogSerialization)?
                .len();
            let last_tool = index + 1 == tools.len();
            if last_tool {
                page_capacity = final_capacity;
            }
            if index > start && used + 1 + size > page_capacity {
                pages.push(start..index);
                start = index;
                used = 0;
                if !last_tool {
                    page_capacity = capacity(Some(pages.len() + 1));
                }
            }
            if size > page_capacity {
                return Err(BrokerError::ToolReplyLimit(tool.name.clone()));
            }
            used += usize::from(index > start) + size;
        }
        pages.push(start..tools.len());
        Ok(Self { tools, pages })
    }

    fn list(&self, params: &Value) -> Result<Value, CallError> {
        let invalid = CallError::Rejected(-32602, "invalid catalog cursor");
        let page = match params.get("cursor") {
            None => 0,
            Some(cursor) => {
                let cursor = cursor.as_str().ok_or(invalid)?;
                let page: usize = cursor.parse().map_err(|_parse| invalid)?;
                if page == 0 || page.to_string() != cursor {
                    return Err(invalid);
                }
                page
            }
        };
        let range = self.pages.get(page).ok_or(invalid)?;
        let next = (page + 1 < self.pages.len()).then_some(page + 1);
        Ok(list_result(&self.tools[range.clone()], next))
    }
}

fn list_result(tools: &[WireTool], next: Option<usize>) -> Value {
    let mut result = json!({"tools": tools});
    if let Some(next) = next {
        result["nextCursor"] = json!(next.to_string());
    }
    result
}

struct Broker {
    connection: Connection,
    catalog: Catalog,
    binding_current: Box<dyn Fn() -> bool + Send + Sync>,
    policy: WritePolicy,
    mutation: Mutex<()>,
}

impl Broker {
    fn current(&self) -> bool {
        (self.binding_current)() && self.connection.account_current()
    }

    async fn dispatch(&self, method: &str, params: &Value) -> Result<Value, CallError> {
        if !self.current() {
            return Err(CallError::Rejected(
                -32001,
                "broker policy, registration, or account changed",
            ));
        }
        match method {
            "server/discover" => Ok(json!({
                "supportedVersions": [MODERN_VERSION],
                "capabilities": {"tools": {}, "extensions": {BROKER_EXTENSION: {"version": 1}}},
                "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "cupel-broker", "version": env!("CARGO_PKG_VERSION")}},
            })),
            "tools/list" => self.catalog.list(params),
            "tools/call" => self.call(params).await,
            _ => Err(CallError::Rejected(-32601, "method not found")),
        }
    }

    async fn call(&self, params: &Value) -> Result<Value, CallError> {
        let denied =
            CallError::Rejected(-32001, "arguments are not authorized by the broker policy");
        let invalid = CallError::Rejected(-32602, "invalid tool or arguments");
        let name = params["name"].as_str().ok_or(invalid)?;
        let tool = self
            .catalog
            .tools
            .iter()
            .find(|tool| tool.name == name)
            .ok_or(invalid)?;
        let args = &params["arguments"];
        let validators = WireValidators::new(tool).map_err(|_schema| invalid)?;
        validators.arguments(args).map_err(|_args| invalid)?;
        let _mutation = if tool.read_only() {
            None
        } else {
            if !self.policy.allows(name, args) {
                return Err(denied);
            }
            Some(self.mutation.try_lock().map_err(|_busy| {
                CallError::Rejected(-32001, "broker is already sending a write")
            })?)
        };
        let changed = CallError::Rejected(
            -32001,
            "upstream tool could not be verified; restart the broker if the catalog changed",
        );
        let catalog = time::timeout(UPSTREAM_BUDGET, self.connection.list_tools())
            .await
            .map_err(|_expired| changed)?
            .map_err(|_upstream| changed)?;
        if !self.current() || !catalog.tools.contains(tool) {
            return Err(changed);
        }
        let outcomes = CallOutcomes::default();
        // The account checks its generation at admission; recheck the broker snapshot there too.
        let result = time::timeout(
            UPSTREAM_BUDGET,
            self.connection.call_at_revision(
                name,
                args.clone(),
                catalog.remote_revision.as_deref(),
                &outcomes,
                &self.binding_current,
            ),
        )
        .await
        .map_err(|_expired| CallError::Unknown)?;
        let reply = match result {
            Ok(reply) => reply,
            Err(RunError::RequestNotSent) => {
                return Err(CallError::Rejected(-32001, "upstream request was not sent"));
            }
            Err(RunError::RemoteRejected(code)) => {
                return Err(CallError::Rejected(code, "upstream rejected the request"));
            }
            Err(RunError::RemoteTool(_)) => return Ok(json!({"content": [], "isError": true})),
            Err(_) => return Err(CallError::Unknown),
        };
        if !self.current() || validators.output(&reply).is_err() || !reply["content"].is_array() {
            return Err(CallError::Unknown);
        }
        let mut result = json!({"content": reply["content"]});
        if let Some(data) = reply.get("structuredContent") {
            result["structuredContent"] = data.clone();
        }
        Ok(result)
    }
}

#[derive(Clone, Copy)]
enum CallError {
    Rejected(i64, &'static str),
    Unknown,
}

async fn serve(listener: TcpListener, broker: Arc<Broker>) -> io::Result<()> {
    let slots = Arc::new(Semaphore::new(32));
    loop {
        let (socket, _) = listener.accept().await?;
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            continue;
        };
        let broker = Arc::clone(&broker);
        tokio::spawn(async move {
            let _slot = slot;
            let _ =
                http1::Builder::new()
                    .keep_alive(false)
                    .timer(TokioTimer::new())
                    .header_read_timeout(BODY_BUDGET)
                    .serve_connection(
                        TokioIo::new(socket),
                        service_fn(move |request| {
                            let broker = Arc::clone(&broker);
                            async move {
                                Ok::<_, std::convert::Infallible>(handle(&broker, request).await)
                            }
                        }),
                    )
                    .await;
        });
    }
}

async fn handle(broker: &Broker, request: Request<Incoming>) -> Response<Full<Bytes>> {
    if request.method() != Method::POST
        || request.uri().path() != "/mcp"
        || request.uri().query().is_some()
    {
        return respond(StatusCode::NOT_FOUND, Value::Null);
    }
    if request.headers().contains_key(ORIGIN)
        || request
            .headers()
            .get(CONTENT_TYPE)
            .is_none_or(|value| value != "application/json")
    {
        return respond(StatusCode::FORBIDDEN, Value::Null);
    }
    let Ok(Ok(body)) = time::timeout(
        BODY_BUDGET,
        Limited::new(request.into_body(), MAX_BODY_BYTES).collect(),
    )
    .await
    else {
        return respond(StatusCode::BAD_REQUEST, Value::Null);
    };
    let Ok(message) = serde_json::from_slice::<Value>(&body.to_bytes()) else {
        return respond(StatusCode::BAD_REQUEST, Value::Null);
    };
    let (Some(method), Some(id)) = (message["method"].as_str(), message["id"].as_u64()) else {
        return respond(StatusCode::BAD_REQUEST, Value::Null);
    };
    if message["jsonrpc"] != "2.0" {
        return respond(StatusCode::BAD_REQUEST, Value::Null);
    }
    let reply = match broker.dispatch(method, &message["params"]).await {
        Ok(result) => rpc_result(id, result),
        Err(CallError::Rejected(code, message)) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        }
        Err(CallError::Unknown) => return respond(StatusCode::BAD_GATEWAY, Value::Null),
    };
    respond(StatusCode::OK, reply)
}

fn rpc_result(id: u64, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn respond(status: StatusCode, body: Value) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(body.to_string())));
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/json"),
    );
    response
}
