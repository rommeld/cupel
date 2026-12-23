use std::path::PathBuf;
use std::sync::Arc;

use cupel_coding_agent::bootstrap::{DiscoveredMcp, McpDiscovery};
use cupel_coding_agent::models::OllamaDiscovery;
use cupel_core::provider::Registry;
use cupel_core::types::Model;
use tokio::task::{JoinError, JoinHandle};

type Models = (Vec<Model>, Vec<String>);

#[derive(Default)]
pub struct Startup {
    mcp: Option<JoinHandle<DiscoveredMcp>>,
    ollama: Option<JoinHandle<Models>>,
}

pub enum Event {
    Mcp(Result<DiscoveredMcp, JoinError>),
    Ollama(Result<Models, JoinError>),
}

impl Startup {
    #[must_use]
    pub fn spawn(
        home: Option<PathBuf>,
        cwd: PathBuf,
        mcp: McpDiscovery,
        ollama: Option<OllamaDiscovery>,
        registry: Arc<Registry>,
    ) -> Self {
        Self {
            mcp: Some(tokio::spawn(async move {
                mcp.load(home.as_deref(), &cwd).await
            })),
            ollama: ollama.map(|probe| tokio::spawn(async move { probe.load(&registry).await })),
        }
    }

    pub(crate) fn connecting_mcp(&self) -> bool {
        self.mcp.is_some()
    }

    pub(crate) async fn next_event(&mut self) -> Event {
        async fn complete<T>(task: &mut Option<JoinHandle<T>>) -> Result<T, JoinError> {
            let result = match task {
                Some(task) => task.await,
                None => std::future::pending().await,
            };
            *task = None;
            result
        }
        tokio::select! {
            result = complete(&mut self.mcp) => Event::Mcp(result),
            result = complete(&mut self.ollama) => Event::Ollama(result),
        }
    }
}

impl Drop for Startup {
    fn drop(&mut self) {
        if let Some(task) = &self.mcp {
            task.abort();
        }
        if let Some(task) = &self.ollama {
            task.abort();
        }
    }
}
