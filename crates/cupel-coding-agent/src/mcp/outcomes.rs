use std::fmt;
use std::future::Future;
use std::sync::Mutex;

use serde_json::Value;

use crate::mcp::worker::RunError;

pub(super) const MAX_CALLS: usize = 8;

#[derive(Debug)]
enum CallOutcome {
    Completed,
    NotSent,
    Rejected,
    Failed,
    Unknown,
}

impl CallOutcome {
    fn label(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::NotSent => "not sent",
            Self::Rejected => "rejected",
            Self::Failed => "failed (server tool error)",
            Self::Unknown => "unknown (dispatched without a confirmed reply)",
        }
    }
}

#[derive(Default)]
pub(super) struct CallOutcomes(Mutex<Vec<CallOutcome>>);

impl CallOutcomes {
    pub(super) async fn dispatch(
        &self,
        exchange: impl Future<Output = Result<Value, RunError>>,
    ) -> Result<Value, RunError> {
        let index = {
            let Ok(mut outcomes) = self.0.lock() else {
                return Err(RunError::Denied);
            };
            if outcomes.len() >= MAX_CALLS {
                return Err(RunError::CallLimit);
            }
            let index = outcomes.len();
            outcomes.push(CallOutcome::Unknown);
            index
        };

        let reply = exchange
            .await
            .and_then(|result| match result.get("isError") {
                Some(Value::Bool(true)) => Err(RunError::RemoteTool),
                Some(Value::Bool(false)) | None => Ok(result),
                Some(_) => Err(RunError::RemoteReply),
            });
        let outcome = match &reply {
            Ok(_) => CallOutcome::Completed,
            Err(RunError::RequestNotSent) => CallOutcome::NotSent,
            Err(RunError::RemoteRejected(_)) => CallOutcome::Rejected,
            Err(RunError::RemoteTool) => CallOutcome::Failed,
            Err(_) => CallOutcome::Unknown,
        };
        let Ok(mut outcomes) = self.0.lock() else {
            return Err(RunError::RemoteReply);
        };
        *outcomes.get_mut(index).ok_or(RunError::RemoteReply)? = outcome;
        reply
    }

    pub(super) fn failure(self, reason: RunError) -> RunFailure {
        RunFailure {
            reason,
            outcomes: self.0.into_inner().unwrap_or_default(),
        }
    }
}

#[derive(Debug)]
pub(super) struct RunFailure {
    reason: RunError,
    outcomes: Vec<CallOutcome>,
}

impl fmt::Display for RunFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.reason)?;
        if self.outcomes.is_empty() {
            return Ok(());
        }
        f.write_str("; MCP calls: ")?;
        for (index, outcome) in self.outcomes.iter().enumerate() {
            if index != 0 {
                f.write_str(", ")?;
            }
            write!(f, "#{} {}", index + 1, outcome.label())?;
        }
        f.write_str("; no calls were replayed")
    }
}

impl std::error::Error for RunFailure {}
