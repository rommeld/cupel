use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, TryLockError};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::file::{self, Create, Directory};
use crate::mcp::PluginConfig;
use crate::mcp::events::poll::{Batch, Occurrence};
use crate::mcp::events::{DeliveryMode, EventError};
use crate::mcp::grants;

const MAX_SUBSCRIPTIONS: usize = 16;
const MAX_SEEN: usize = 256;
const MAX_QUEUED: usize = 16;

#[derive(Clone)]
pub(in crate::mcp) struct Store {
    home: PathBuf,
    key: String,
}

#[derive(Default, Deserialize, Serialize)]
struct State {
    subscriptions: BTreeMap<String, Subscription>,
}

#[derive(Deserialize, Serialize)]
pub(in crate::mcp) struct Subscription {
    pub server: String,
    pub event: String,
    pub binding: String,
    pub enabled: bool,
    pub mode: DeliveryMode,
    pub arguments: Value,
    pub max_age_ms: u64,
    pub cursor: Option<String>,
    pub epoch: String,
    pub seen: VecDeque<String>,
    #[serde(default)]
    pub pending: PendingNotice,
    pub queue: VecDeque<Occurrence>,
    pub gaps: u64,
    pub dropped: u64,
    pub last_delivery: Option<String>,
    pub error: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
pub(in crate::mcp) struct PendingNotice {
    pub count: usize,
    pub gap: bool,
}

impl PendingNotice {
    pub(in crate::mcp) fn is_empty(&self) -> bool {
        self.count == 0 && !self.gap
    }
}

pub struct EventSubscription {
    pub id: String,
    pub server: String,
    pub event: String,
    pub arguments: Value,
    pub enabled: bool,
    pub mode: DeliveryMode,
    pub queued: usize,
    pub gaps: u64,
    pub dropped: u64,
    pub last_delivery: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Copy)]
pub enum EventSubscriptionEdit {
    Pause,
    Resume,
    Delete,
}

impl Store {
    pub(in crate::mcp) fn for_project(config: &PluginConfig) -> Result<Self, EventError> {
        let home = config.home.as_deref().ok_or(EventError::PrivateHome)?;
        let outside = home
            .canonicalize()
            .map_err(|_unresolved| EventError::PrivateHome)?;
        let project = &config.project;
        if project.canonicalize().ok().as_ref() != Some(project) || outside.starts_with(project) {
            return Err(EventError::PrivateHome);
        }
        let project = project.to_str().ok_or(EventError::PrivateHome)?;
        let this = Self {
            home: home.to_owned(),
            key: grants::fingerprint(json!(project)),
        };
        this.open()?;
        Ok(this)
    }

    fn open(&self) -> Result<Directory<'_>, EventError> {
        let directory = Directory::open(&self.home, Create::Never)
            .map_err(|_open| EventError::PrivateHome)?
            .ok_or(EventError::PrivateHome)?;
        directory
            .require_private_home()
            .map_err(|_mode| EventError::PrivateHome)?;
        Ok(directory)
    }

    fn filename(&self) -> String {
        format!("mcp-events-v1-{}.json", self.key)
    }

    fn read(&self) -> Result<State, EventError> {
        self.open()?
            .read_private_json(&self.filename())
            .map_err(|_read| EventError::Storage)
    }

    fn update<T>(
        &self,
        edit: impl FnOnce(&mut State) -> Result<T, EventError>,
    ) -> Result<T, EventError> {
        self.update_if(|state| Ok((edit(state)?, true)))
    }

    fn update_if<T>(
        &self,
        edit: impl FnOnce(&mut State) -> Result<(T, bool), EventError>,
    ) -> Result<T, EventError> {
        let dir = self.open()?;
        let lock = dir
            .lock_file(&format!("mcp-events-edit-{}.lock", self.key))
            .map_err(|_open| EventError::Storage)?;
        lock.lock().map_err(|_lock| EventError::Storage)?;
        let file = self.filename();
        let mut state = dir
            .read_private_json(&file)
            .map_err(|_read| EventError::Storage)?;
        let (result, changed) = edit(&mut state)?;
        if changed {
            dir.replace_compact_json(&file, &state)
                .map_err(|_write| EventError::Storage)?;
        }
        Ok(result)
    }

    pub(in crate::mcp) fn try_own(&self, id: &str) -> Result<Option<File>, EventError> {
        let key = grants::fingerprint(json!([self.key, id]));
        let owner = self
            .open()?
            .lock_file(&format!("mcp-events-worker-{key}.lock"))
            .map_err(|_open| EventError::Storage)?;
        match owner.try_lock() {
            Ok(()) => Ok(Some(owner)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(_)) => Err(EventError::Storage),
        }
    }

    pub(in crate::mcp) fn subscription(
        &self,
        id: &str,
    ) -> Result<Option<Subscription>, EventError> {
        Ok(self.read()?.subscriptions.remove(id))
    }

    pub(in crate::mcp) fn active(&self) -> Result<Vec<(String, Subscription)>, EventError> {
        Ok(self
            .read()?
            .subscriptions
            .into_iter()
            .filter(|(_, subscription)| subscription.enabled)
            .collect())
    }

    pub(in crate::mcp) fn list(&self) -> Result<Vec<EventSubscription>, EventError> {
        Ok(self
            .read()?
            .subscriptions
            .into_iter()
            .map(|(id, subscription)| EventSubscription {
                id,
                server: subscription.server,
                event: subscription.event,
                arguments: subscription.arguments,
                enabled: subscription.enabled,
                mode: subscription.mode,
                queued: subscription.queue.len(),
                gaps: subscription.gaps,
                dropped: subscription.dropped,
                last_delivery: subscription.last_delivery,
                error: subscription.error,
            })
            .collect())
    }

    pub(in crate::mcp) fn add(
        &self,
        server: String,
        event: String,
        binding: String,
        arguments: Value,
        max_age_ms: u64,
    ) -> Result<(), EventError> {
        let id = random_id()?;
        self.update(|state| {
            if state.subscriptions.len() >= MAX_SUBSCRIPTIONS {
                return Err(EventError::SubscriptionLimit);
            }
            state.subscriptions.insert(
                id.clone(),
                Subscription {
                    server,
                    event,
                    binding,
                    arguments,
                    max_age_ms,
                    epoch: id,
                    enabled: true,
                    mode: DeliveryMode::Poll,
                    cursor: None,
                    seen: VecDeque::new(),
                    pending: PendingNotice::default(),
                    queue: VecDeque::new(),
                    gaps: 0,
                    dropped: 0,
                    last_delivery: None,
                    error: None,
                },
            );
            Ok(())
        })
    }

    pub(in crate::mcp) fn edit(
        &self,
        id: &str,
        edit: EventSubscriptionEdit,
    ) -> Result<(), EventError> {
        self.update(|state| {
            let subscription = state.subscriptions.get_mut(id).ok_or(EventError::Changed)?;
            match edit {
                EventSubscriptionEdit::Delete => {
                    state.subscriptions.remove(id);
                }
                EventSubscriptionEdit::Resume => {
                    subscription.epoch = random_id()?;
                    subscription.enabled = true;
                    subscription.error = None;
                }
                EventSubscriptionEdit::Pause => {
                    subscription.epoch = random_id()?;
                    subscription.enabled = false;
                    subscription.pending = PendingNotice::default();
                }
            }
            Ok(())
        })
    }

    pub(in crate::mcp) fn still_active(&self, id: &str, epoch: &str) -> bool {
        self.subscription(id)
            .ok()
            .flatten()
            .is_some_and(|current| current.enabled && current.epoch == epoch)
    }

    pub(in crate::mcp) fn invalidate_server(&self, id: &str) -> Result<(), EventError> {
        self.update_if(|state| {
            let mut changed = false;
            for subscription in state
                .subscriptions
                .values_mut()
                .filter(|item| item.server == id && item.enabled)
            {
                subscription.epoch = random_id()?;
                subscription.pending = PendingNotice::default();
                changed = true;
            }
            Ok(((), changed))
        })
    }

    pub(in crate::mcp) fn dispatch_pending(
        &self,
        mut dispatch: impl FnMut(&Subscription) -> bool,
    ) -> Result<(), EventError> {
        self.update_if(|state| {
            let mut changed = false;
            for subscription in state.subscriptions.values_mut() {
                if subscription.enabled
                    && !subscription.pending.is_empty()
                    && dispatch(subscription)
                {
                    subscription.pending = PendingNotice::default();
                    changed = true;
                }
            }
            Ok(((), changed))
        })
    }

    pub(in crate::mcp) fn mark_error(
        &self,
        id: &str,
        expected: &Subscription,
        error: &EventError,
        terminal: bool,
    ) -> Result<(), EventError> {
        self.update(|state| {
            let current = active(state, id, expected)?;
            current.error = Some(error.to_string());
            if terminal {
                current.enabled = false;
                current.pending = PendingNotice::default();
            }
            Ok(())
        })
    }

    pub(in crate::mcp) fn intake(
        &self,
        id: &str,
        expected: &Subscription,
        batch: Batch,
    ) -> Result<bool, EventError> {
        self.update(|state| {
            let current = active(state, id, expected)?;
            let mut accepted = 0;
            for entry in batch.events {
                let event_key = grants::fingerprint(json!(entry.event_id));
                if current.seen.contains(&event_key) {
                    continue;
                }
                if current.seen.len() == MAX_SEEN {
                    current.seen.pop_front();
                }
                current.seen.push_back(event_key);
                current.last_delivery = Some(entry.timestamp.clone());
                if current.queue.len() == MAX_QUEUED {
                    current.queue.pop_front();
                    current.dropped = current.dropped.saturating_add(1);
                }
                current.queue.push_back(entry);
                accepted += 1;
            }
            current.gaps = current.gaps.saturating_add(u64::from(batch.truncated));
            current.pending.count = current.pending.count.saturating_add(accepted);
            current.pending.gap |= batch.truncated;
            current.cursor = batch.cursor;
            current.error = None;
            Ok(!current.pending.is_empty())
        })
    }
}

fn active<'a>(
    state: &'a mut State,
    id: &str,
    expected: &Subscription,
) -> Result<&'a mut Subscription, EventError> {
    state
        .subscriptions
        .get_mut(id)
        .filter(|current| {
            current.enabled && current.epoch == expected.epoch && current.cursor == expected.cursor
        })
        .ok_or(EventError::Changed)
}

fn random_id() -> Result<String, EventError> {
    file::nonce().map_err(|_random| EventError::Storage)
}
