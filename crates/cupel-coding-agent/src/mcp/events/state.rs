use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, TryLockError};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::file::{self, Create, Directory};
use crate::mcp::PluginConfig;
use crate::mcp::events::poll::{Batch, Occurrence};
use crate::mcp::events::turn::EventTurn;
use crate::mcp::events::webhook::Lease;
use crate::mcp::events::{DeliveryMode, EventError};
use crate::mcp::grants;

const MAX_SUBSCRIPTIONS: usize = 16;
const MAX_SEEN: usize = 256;
const MAX_QUEUED: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::mcp) enum TurnTarget {
    Interactive,
    Worker,
}

#[derive(Clone)]
pub(in crate::mcp) struct Store {
    home: PathBuf,
    key: String,
}

#[derive(Default, Deserialize, Serialize)]
struct State {
    subscriptions: BTreeMap<String, Subscription>,
    #[serde(default)]
    next_turn: u64,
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
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub turns: usize,
    #[serde(default)]
    pub last_turn_ms: u64,
    #[serde(default)]
    pub lease: Option<Lease>,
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
    pub arguments: Value,
    pub instructions: Option<String>,
    pub pending_turns: usize,
    pub removing: bool,
    pub expires: Option<u64>,
    pub summary: Option<String>,
    pub server: String,
    pub event: String,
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
                arguments: subscription.arguments,
                instructions: subscription.instructions,
                pending_turns: subscription.turns
                    + usize::from(
                        subscription
                            .lease
                            .as_ref()
                            .is_some_and(|l| l.running.is_some()),
                    ),
                removing: subscription.lease.as_ref().is_some_and(|l| l.removing),
                expires: subscription.lease.as_ref().map(|l| l.expires),
                summary: subscription.lease.and_then(|lease| lease.summary),
                server: subscription.server,
                event: subscription.event,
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
        review: crate::mcp::EventPollReview,
    ) -> Result<(), EventError> {
        let id = random_id()?;
        let subscription = review.into_subscription(id.clone())?;
        self.update(|state| {
            if state.subscriptions.len() >= MAX_SUBSCRIPTIONS {
                return Err(EventError::SubscriptionLimit);
            }
            state.subscriptions.insert(id, subscription);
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
            if subscription
                .lease
                .as_ref()
                .is_some_and(|lease| lease.removing)
            {
                return Err(EventError::Changed);
            }
            match edit {
                EventSubscriptionEdit::Delete => {
                    if let Some(lease) = &mut subscription.lease {
                        lease.removing = true;
                        lease.running = None;
                        subscription.enabled = false;
                        subscription.turns = 0;
                        subscription.pending = PendingNotice::default();
                        subscription.queue.clear();
                    } else {
                        state.subscriptions.remove(id);
                    }
                }
                EventSubscriptionEdit::Resume => {
                    if subscription.enabled {
                        return Err(EventError::Changed);
                    }
                    subscription.epoch = random_id()?;
                    if let Some(lease) = &mut subscription.lease {
                        *lease = Lease::new(lease.worker.clone())?;
                    }
                    subscription.enabled = true;
                    subscription.error = None;
                }
                EventSubscriptionEdit::Pause => {
                    subscription.epoch = random_id()?;
                    if let Some(lease) = &mut subscription.lease {
                        lease.running = None;
                    }
                    subscription.enabled = false;
                    subscription.turns = 0;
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
                if let Some(lease) = &mut subscription.lease {
                    lease.running = None;
                }
                subscription.turns = 0;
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
                if let Some(lease) = &mut current.lease {
                    lease.running = None;
                }
                current.turns = 0;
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
            Ok(current.accept(batch))
        })
    }

    pub(in crate::mcp) fn hooks(&self) -> Result<Vec<(String, Subscription)>, EventError> {
        Ok(self
            .read()?
            .subscriptions
            .into_iter()
            .filter(|(_, s)| s.lease.is_some())
            .collect())
    }

    pub(in crate::mcp) fn change_hook<T>(
        &self,
        id: &str,
        epoch: &str,
        edit: impl FnOnce(&mut Subscription) -> Result<T, EventError>,
    ) -> Result<T, EventError> {
        self.update(|state| {
            let sub = state
                .subscriptions
                .get_mut(id)
                .filter(|s| s.enabled && s.epoch == epoch && s.lease.is_some())
                .ok_or(EventError::Changed)?;
            edit(sub)
        })
    }

    pub(in crate::mcp) fn forget_hook(&self, id: &str) -> Result<(), EventError> {
        self.update(|state| {
            if state
                .subscriptions
                .get(id)
                .and_then(|s| s.lease.as_ref())
                .is_some_and(|l| l.removing)
            {
                state.subscriptions.remove(id);
            }
            Ok(())
        })
    }

    // Admission and rate limiting share the same lock as intake and revocation.
    pub(in crate::mcp) fn take_turn(
        &self,
        target: TurnTarget,
        permits: impl Fn(&Subscription) -> bool,
    ) -> Result<Option<EventTurn>, EventError> {
        self.update_if(|state| {
            let now = cupel_core::types::now_ms();
            if now < state.next_turn {
                return Ok((None, false));
            }
            let eligible = state.subscriptions.iter_mut().filter(|(_, sub)| {
                (target == TurnTarget::Worker) == sub.lease.is_some()
                    && (sub.turns > 0 || sub.lease.as_ref().is_some_and(|l| l.running.is_some()))
                    && sub.dispatchable(now)
                    && permits(sub)
            });
            let Some((id, sub)) = eligible.min_by_key(|(_, sub)| sub.last_turn_ms) else {
                return Ok((None, false));
            };
            sub.last_turn_ms = now;
            state.next_turn = now.saturating_add(30_000);
            // Only the exclusive worker can recover an interrupted, tool-free completion.
            if let Some(turn) = sub.lease.as_ref().and_then(|l| l.running.as_ref()) {
                return Ok((Some(turn.clone()), true));
            }
            let entry = sub
                .queue
                .get(sub.queue.len().saturating_sub(sub.turns))
                .ok_or(EventError::Storage)?;
            let turn = EventTurn::new(id, sub, entry, random_id()?)?;
            sub.turns -= 1;
            if let Some(lease) = &mut sub.lease {
                lease.running = Some(turn.clone());
            }
            Ok((Some(turn), true))
        })
    }
}

impl Subscription {
    pub(in crate::mcp) fn dispatchable(&self, now: u64) -> bool {
        self.enabled
            && self.instructions.is_some()
            && self.lease.as_ref().is_none_or(|lease| {
                !lease.removing && lease.remote.is_some() && now < lease.expires
            })
    }

    pub(in crate::mcp) fn queue_full_for(&self, entry: &Occurrence) -> bool {
        self.turns >= MAX_QUEUED
            && !self
                .seen
                .contains(&grants::fingerprint(json!(entry.event_id)))
    }

    pub(in crate::mcp) fn accept(&mut self, batch: Batch) -> bool {
        let current = self;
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
            if current.instructions.is_some() {
                current.turns = (current.turns + 1).min(MAX_QUEUED);
            }
            accepted += 1;
        }
        current.gaps = current.gaps.saturating_add(u64::from(batch.truncated));
        current.pending.count = current.pending.count.saturating_add(accepted);
        current.pending.gap |= batch.truncated;
        current.cursor = batch.cursor;
        current.error = None;
        !current.pending.is_empty()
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

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;
    use crate::mcp::tests::ExportDir;

    proptest::proptest! {
        #[test]
        fn prop_duplicate_pages_do_not_repeat_delivery_or_evict_more_entries(
            ids in proptest::collection::vec(0_u8..64, 1..96), page_size in 1_usize..17,
        ) {
            let mut sub: Subscription = serde_json::from_value(json!({
                "server":"tracker", "event":"deploy", "binding":"test", "enabled":true,
                "mode":"poll", "arguments":{}, "max_age_ms":300_000, "epoch":"test", "seen":[],
                "instructions":"Summarize", "turns":0, "gaps":0, "dropped":0, "queue":[]
            })).unwrap();
            let mut unique = Vec::new();
            for page in ids.chunks(page_size) {
                for id in page {
                    if !unique.contains(id) { unique.push(*id); }
                }
                for _ in 0..2 {
                    let events = page.iter().map(|id| Occurrence {
                        event_id:id.to_string(), name:"deploy".into(),
                        timestamp:"2026-02-19T15:30:00Z".into(), data:json!({}),
                    }).collect();
                    sub.accept(Batch {events, cursor:None, truncated:false, has_more:false, next_poll_ms:1});
                    let dropped = unique.len().saturating_sub(MAX_QUEUED);
                    assert_eq!(sub.pending.count, unique.len());
                    assert_eq!(sub.dropped as usize, dropped);
                    assert_eq!(sub.turns, unique.len() - dropped);
                    assert!(sub.queue.iter().map(|e| e.event_id.clone()).eq(unique[dropped..].iter().map(u8::to_string)));
                }
            }
        }
    }

    #[test]
    fn busy_subscription_yields_the_next_slot_to_another_subscription() {
        let home = ExportDir::new();
        std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Store {
            home: home.path().to_owned(),
            key: "test".into(),
        };
        let sub = json!({
            "server":"tracker", "event":"deploy", "binding":"test", "enabled":true,
            "mode":"poll", "arguments":{}, "max_age_ms":300_000, "epoch":"test", "seen":[],
            "instructions":"Summarize", "turns":2, "gaps":0, "dropped":0,
            "queue":[
                {"eventId":"1","name":"deploy","timestamp":"2026-02-19T15:30:00Z","data":{}},
                {"eventId":"2","name":"deploy","timestamp":"2026-02-19T15:31:00Z","data":{}}
            ]
        });
        store
            .update(|state| {
                for id in ["a", "b"] {
                    state
                        .subscriptions
                        .insert(id.into(), serde_json::from_value(sub.clone()).unwrap());
                }
                Ok(())
            })
            .unwrap();
        let take = || store.take_turn(TurnTarget::Interactive, |_| true).unwrap();
        let first = take().unwrap();
        assert!(take().is_none());
        store
            .update(|state| {
                state.next_turn = 0;
                Ok(())
            })
            .unwrap();
        assert_ne!(take().unwrap().id(), first.id());
    }
}
