use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::stream;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::{self, Instant};

use crate::mcp::events::state::{PendingNotice, Store, Subscription};
use crate::mcp::events::webhook::Lease;
use crate::mcp::events::{WorkerConfig, poll, push};
use crate::mcp::grants::{self, GrantAccount};
use crate::mcp::http::Connection;
use crate::mcp::session::{McpSession, ReadyServer, ServerState};
use crate::mcp::{DeliveryMode, EventCatalog, EventError, EventTurn, EventType, Transport};

const MAX_AGE_MS: u64 = 300_000;
const CHECK_INTERVAL: Duration = Duration::from_secs(1);
const MAX_DRAIN: u8 = 8;

pub struct EventPollReview {
    server: String,
    event: String,
    arguments: Value,
    project: String,
    binding: String,
    mode: DeliveryMode,
    instructions: Option<String>,
    worker: Option<WorkerConfig>,
}

impl EventPollReview {
    pub(in crate::mcp) fn into_subscription(
        self,
        epoch: String,
    ) -> Result<Subscription, EventError> {
        Ok(Subscription {
            server: self.server,
            event: self.event,
            binding: self.binding,
            arguments: self.arguments,
            instructions: self.instructions,
            turns: 0,
            last_turn_ms: 0,
            lease: self.worker.map(Lease::new).transpose()?,
            max_age_ms: MAX_AGE_MS,
            epoch,
            enabled: true,
            mode: self.mode,
            cursor: None,
            seen: VecDeque::new(),
            pending: PendingNotice::default(),
            queue: VecDeque::new(),
            gaps: 0,
            dropped: 0,
            last_delivery: None,
            error: None,
        })
    }

    #[must_use]
    pub fn mode(&self) -> DeliveryMode {
        self.mode
    }

    #[must_use]
    pub fn instructions(&self) -> Option<&str> {
        self.instructions.as_deref()
    }

    #[must_use]
    pub fn worker(&self) -> Option<(&str, &str)> {
        self.worker
            .as_ref()
            .map(|w| (w.origin.as_str(), w.model.as_str()))
    }

    #[must_use]
    pub fn project(&self) -> &str {
        &self.project
    }

    #[must_use]
    pub fn arguments(&self) -> &Value {
        &self.arguments
    }
}

pub struct EventPollNotice {
    pub server: String,
    pub event: String,
    pub count: usize,
    pub gap: bool,
}

pub(in crate::mcp) struct EventPolls<'a>(pub &'a McpSession);

impl EventPolls<'_> {
    pub(in crate::mcp) fn event_store(&self) -> Result<Store, EventError> {
        Store::for_project(self.0.config.as_ref().ok_or(EventError::PrivateHome)?)
    }

    pub(in crate::mcp) fn dispatch_notices(
        &self,
        mut display: impl FnMut(EventPollNotice),
    ) -> Result<(), EventError> {
        self.event_store()?.dispatch_pending(|subscription| {
            if !self.permits(subscription) {
                return false;
            }
            display(EventPollNotice {
                server: subscription.server.clone(),
                event: subscription.event.clone(),
                count: subscription.pending.count,
                gap: subscription.pending.gap,
            });
            true
        })
    }

    pub(in crate::mcp) async fn review_event_poll(
        &self,
        id: &str,
        name: &str,
        arguments: Value,
        mode: DeliveryMode,
        instructions: Option<String>,
    ) -> Result<EventPollReview, EventError> {
        if instructions.as_ref().is_some_and(|s| {
            s.trim().is_empty() || s.len() > 2048 || s.chars().any(char::is_control)
        }) {
            return Err(EventError::Arguments);
        }
        let worker = if mode == DeliveryMode::Webhook {
            Some(self.worker_for(id).ok_or(EventError::Worker)?)
        } else {
            None
        };
        self.event_store()?;
        let project = self
            .0
            .config
            .as_ref()
            .and_then(|config| config.project.to_str())
            .ok_or(EventError::PrivateHome)?;
        let (server, binding) = self.live_event_binding(id)?;
        let catalog = EventCatalog::list(&server.connection, || {
            self.live_event_binding(id)
                .is_ok_and(|(_, key)| key == binding)
        })
        .await?;
        let event = catalog
            .events
            .iter()
            .find(|event| event.name() == name)
            .ok_or(EventError::Changed)?;
        event.validate_arguments(mode, &arguments)?;
        Ok(EventPollReview {
            mode,
            instructions,
            worker,
            server: id.to_owned(),
            event: name.to_owned(),
            arguments,
            binding,
            project: project.to_owned(),
        })
    }

    pub(in crate::mcp) fn save_event_poll(
        &self,
        review: EventPollReview,
    ) -> Result<(), EventError> {
        let project = self
            .0
            .config
            .as_ref()
            .and_then(|config| config.project.to_str())
            .ok_or(EventError::PrivateHome)?;
        let (_, binding) = self.live_event_binding(&review.server)?;
        if project != review.project || binding != review.binding {
            return Err(EventError::Changed);
        }
        if review.worker.is_some() && self.worker_for(&review.server) != review.worker {
            return Err(EventError::Changed);
        }
        self.event_store()?.add(review)
    }

    pub(in crate::mcp) fn worker_for(&self, id: &str) -> Option<WorkerConfig> {
        let config = self.0.config()?;
        let server = config.registry.servers.get(id)?;
        let worker = config.registry.event_worker.as_ref()?;
        if !server.has_managed_account() || !worker.valid(&config.project) {
            return None;
        }
        let crate::mcp::session::LiveRegistry::Current(live) = self.0.live_registry() else {
            return None;
        };
        (live.event_worker.as_ref() == Some(worker)
            && live
                .selection(id, &config.project, &BTreeMap::new(), None)
                .0)
            .then(|| worker.clone())
    }

    pub(super) fn live_event_binding(
        &self,
        id: &str,
    ) -> Result<(&ReadyServer, String), EventError> {
        let config = self.0.config.as_ref().ok_or(EventError::Unavailable)?;
        if self.0.workspace.is_protected()
            || config.project.canonicalize().as_ref().ok() != Some(&config.project)
            || !crate::project_trust::is_trusted(config.home.as_deref(), &config.project)
        {
            return Err(EventError::Unavailable);
        }
        let Some(ServerState::Ready(server)) = self.0.servers.get(id).map(Arc::as_ref) else {
            return Err(EventError::Unavailable);
        };
        if server.connection.events().is_none() || !self.0.permits_events(id, server) {
            return Err(EventError::Unavailable);
        }
        let registration = &server.registration;
        let (target, account) = match &registration.transport {
            Transport::Https(endpoint) => (
                json!(endpoint.as_str()),
                server
                    .connection
                    .grant_account()
                    .ok_or(EventError::Unavailable)?,
            ),
            Transport::Stdio { command, args } => (json!([command, args]), GrantAccount::Anonymous),
        };
        let oauth = registration.oauth.as_ref().map(|settings| {
            json!([
                settings.issuer,
                settings.client_id,
                settings.client_secret.as_ref().map(|secret| &secret.0),
                settings.scopes,
            ])
        });
        let binding = grants::fingerprint(json!([
            id,
            config.project,
            target,
            registration.auth().as_str(),
            registration.binding_revision,
            registration.tls_ca_pem,
            oauth,
            account,
        ]));
        Ok((server, binding))
    }

    pub(in crate::mcp) fn permits(&self, subscription: &Subscription) -> bool {
        self.live_event_binding(&subscription.server)
            .is_ok_and(|(_, binding)| binding == subscription.binding)
            && subscription.lease.as_ref().is_none_or(|lease| {
                self.worker_for(&subscription.server).as_ref() == Some(&lease.worker)
            })
    }

    pub(in crate::mcp) fn turn_current(&self, store: &Store, turn: &EventTurn) -> bool {
        store.subscription(turn.id()).is_ok_and(|saved| {
            saved.is_some_and(|sub| {
                sub.epoch == turn.epoch()
                    && sub.dispatchable(cupel_core::types::now_ms())
                    && self.permits(&sub)
            })
        })
    }

    pub(in crate::mcp) async fn run_event_polls(
        &self,
        notices: mpsc::Sender<()>,
    ) -> Result<(), EventError> {
        let store = self.event_store()?;
        tokio::select! {
            result = self.run_push(&store, &notices) => result,
            result = self.run_polls(&store, &notices) => result,
        }
    }

    async fn run_push(&self, store: &Store, notices: &mpsc::Sender<()>) -> Result<(), EventError> {
        let mut streams = stream::FuturesUnordered::new();
        let mut tick = time::interval(CHECK_INTERVAL);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    for (id, sub) in store.active()? {
                        if sub.mode == DeliveryMode::Push && self.permits(&sub)
                            && let Some(owner) = store.try_own(&id)? {
                            streams.push(self.drive_stream(store, id, owner, notices));
                        }
                    }
                }
                Some(result) = streams.next(), if !streams.is_empty() => result?,
            }
        }
    }

    async fn delivery_event(
        &self,
        sub: &Subscription,
        current: impl Fn() -> bool,
    ) -> Result<(&Connection, EventType), EventError> {
        let (server, binding) = self.live_event_binding(&sub.server)?;
        if binding != sub.binding {
            return Err(EventError::Changed);
        }
        let connection = &server.connection;
        if let Connection::Stdio { transport, .. } = connection {
            let (cmd, args) = server.registration.stdio().ok_or(EventError::Changed)?;
            let project = &self.0.config().ok_or(EventError::Changed)?.project;
            time::timeout(
                Duration::from_secs(8),
                transport.reconnect(cmd, args, project, &current),
            )
            .await
            .map_err(|_elapsed| EventError::Timeout)??;
        }
        let catalog = EventCatalog::list(connection, current).await?;
        let event = catalog
            .events
            .into_iter()
            .find(|event| event.name() == sub.event)
            .ok_or(EventError::Changed)?;
        Ok((connection, event))
    }

    async fn drive_stream(
        &self,
        store: &Store,
        id: String,
        _owner: File,
        notices: &mpsc::Sender<()>,
    ) -> Result<(), EventError> {
        let mut failures = 0_u32;
        while let Some(sub) = store.subscription(&id)? {
            let current = || self.permits(&sub) && store.still_active(&id, &sub.epoch);
            if !current() {
                break;
            }
            let run = async {
                let (connection, event) = self.delivery_event(&sub, current).await?;
                push::receive(connection, &event, &sub, current, |frame| {
                    let expected = store
                        .subscription(&id)?
                        .filter(|s| s.epoch == sub.epoch)
                        .ok_or(EventError::Changed)?;
                    match frame {
                        Ok(batch) => {
                            if store.intake(&id, &expected, batch)? {
                                let _ = notices.try_send(());
                            }
                            // Opening and immediately dropping must not defeat the backoff.
                            if expected.cursor != sub.cursor {
                                failures = 0;
                            }
                            Ok(())
                        }
                        Err(error) => store.mark_error(&id, &expected, &error, false),
                    }
                })
                .await
            };
            let error = tokio::select! {
                result = run => result.err().unwrap_or(EventError::Transport),
                () = wait_for_pause(current) => break,
            };
            if !current() {
                break;
            }
            let Some(latest) = store.subscription(&id)?.filter(|s| s.epoch == sub.epoch) else {
                break;
            };
            let terminal = !poll::transient(&error);
            match store.mark_error(&id, &latest, &error, terminal) {
                Err(EventError::Changed) => break,
                result => result?,
            }
            if terminal {
                break;
            }
            failures = (failures + 1).min(6);
            let jitter = getrandom::u32().map_or(0, |n| u64::from(n % 1000));
            tokio::select! {
                () = time::sleep(Duration::from_millis((1000 << failures) + jitter)) => (),
                () = wait_for_pause(current) => break,
            }
        }
        Ok(())
    }

    async fn run_polls(&self, store: &Store, notices: &mpsc::Sender<()>) -> Result<(), EventError> {
        let floor = self
            .0
            .config()
            .and_then(|config| config.registry.event_poll_floor_ms)
            .map_or(CHECK_INTERVAL, Duration::from_millis);
        let mut tick = time::interval(floor.min(CHECK_INTERVAL));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        let mut schedule: BTreeMap<String, Schedule> = BTreeMap::new();
        let mut drain = false;
        loop {
            if !drain {
                tick.tick().await;
            }
            drain = false;
            let active: Vec<_> = store
                .active()?
                .into_iter()
                .filter(|(_, subscription)| self.permits(subscription))
                .collect();
            if active
                .iter()
                .any(|(_, s)| !s.pending.is_empty() || s.turns > 0 && s.lease.is_none())
            {
                let _ = notices.try_send(());
            }
            schedule.retain(|id, _| active.iter().any(|(key, _)| key == id));
            let now = Instant::now();
            // This round borrows the session and finishes before the next round starts.
            // Dropping the owner future also drops any in-flight requests.
            let mut due = Vec::new();
            for (id, mut subscription) in active {
                if subscription.mode != DeliveryMode::Poll {
                    continue;
                }
                let slot = match schedule.entry(id.clone()) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        let Some(owner) = store.try_own(&id)? else {
                            continue;
                        };
                        // The previous owner may have checkpointed after the scan.
                        let Some(current) = store.subscription(&id)? else {
                            continue;
                        };
                        if !current.enabled || !self.permits(&current) {
                            continue;
                        }
                        subscription = current;
                        entry.insert(Schedule::new(owner, &subscription.epoch, now))
                    }
                };
                if slot.epoch != subscription.epoch {
                    slot.epoch.clone_from(&subscription.epoch);
                    slot.next = now;
                    slot.failed = 0;
                    slot.drained = 0;
                }
                if now >= slot.next {
                    due.push((id, subscription));
                }
            }
            let work = stream::iter(due)
                .map(|(id, subscription)| async move {
                    let result = self.poll_subscription(store, &id, &subscription).await;
                    (id, result)
                })
                .buffer_unordered(4);
            let mut work = std::pin::pin!(work);
            while let Some((id, result)) = work.next().await {
                if result.as_ref().is_ok_and(|outcome| outcome.pending) {
                    let _ = notices.try_send(());
                }
                if let Some(slot) = schedule.get_mut(&id) {
                    drain |= slot.record(result, floor);
                }
            }
            if notices.is_closed() {
                return Ok(());
            }
        }
    }

    async fn poll_subscription(
        &self,
        store: &Store,
        id: &str,
        subscription: &Subscription,
    ) -> Result<PollOutcome, EventError> {
        let current = || self.permits(subscription) && store.still_active(id, &subscription.epoch);
        let request = async {
            if subscription.mode != DeliveryMode::Poll {
                return Err(EventError::DeliveryMode);
            }
            let (connection, event) = self.delivery_event(subscription, current).await?;
            poll::receive(connection, &event, subscription, current).await
        };
        let batch = tokio::select! {
            result = request => result,
            () = wait_for_pause(current) => return Err(EventError::Changed),
        };
        let batch = match batch {
            Ok(batch) if current() => batch,
            Ok(_) => return Err(EventError::Changed),
            Err(error) => {
                // An unavailable connection can recover on the next reload. A changed
                // binding or terminal server response needs a new user decision.
                let terminal =
                    !poll::transient(&error) && !matches!(error, EventError::Unavailable);
                store.mark_error(id, subscription, &error, terminal)?;
                return Err(error);
            }
        };
        Ok(PollOutcome {
            has_more: batch.has_more,
            delay: Duration::from_millis(batch.next_poll_ms),
            pending: store.intake(id, subscription, batch)?,
        })
    }
}

async fn wait_for_pause(active: impl Fn() -> bool) {
    while active() {
        time::sleep(CHECK_INTERVAL).await;
    }
}

struct Schedule {
    _owner: File,
    epoch: String,
    next: Instant,
    failed: u8,
    drained: u8,
}

struct PollOutcome {
    has_more: bool,
    delay: Duration,
    pending: bool,
}

impl Schedule {
    fn new(owner: File, epoch: &str, now: Instant) -> Self {
        Self {
            _owner: owner,
            epoch: epoch.to_owned(),
            next: now,
            failed: 0,
            drained: 0,
        }
    }

    fn record(&mut self, result: Result<PollOutcome, EventError>, floor: Duration) -> bool {
        let delay = match result {
            Ok(PollOutcome {
                has_more, delay, ..
            }) => {
                self.failed = 0;
                if has_more && self.drained < MAX_DRAIN {
                    self.drained += 1;
                    Duration::ZERO
                } else {
                    self.drained = 0;
                    if has_more { floor } else { delay.max(floor) }
                }
            }
            Err(_) => {
                self.drained = 0;
                self.failed = self.failed.saturating_add(1).min(6);
                let jitter = getrandom::u32().map_or(0, |random| u64::from(random % 1000));
                (Duration::from_secs(1 << self.failed) + Duration::from_millis(jitter)).max(floor)
            }
        };
        self.next = Instant::now() + delay.min(Duration::from_hours(24));
        delay.is_zero()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    proptest::proptest! {
        #[test]
        fn prop_poll_errors_back_off_and_catch_up_yields_periodically(
            failures in 1_usize..24, pages in 10_usize..64, floor_ms in 1_u64..1000,
        ) {
            let floor = Duration::from_millis(floor_ms);
            let mut schedule = Schedule::new(tempfile::tempfile().unwrap(), "epoch", Instant::now());
            for attempt in 1..=failures {
                let before = Instant::now();
                assert!(!schedule.record(Err(EventError::Timeout), floor));
                let wait = Duration::from_secs(1 << attempt.min(6));
                assert!(schedule.next >= before + wait);
                assert!(schedule.next <= Instant::now() + wait + Duration::from_secs(1));
            }
            for page in 1..=pages {
                let outcome = PollOutcome { has_more:true, pending:false, delay: Duration::ZERO };
                assert_eq!(schedule.record(Ok(outcome), floor), page % (usize::from(MAX_DRAIN) + 1) != 0);
                assert_eq!(schedule.failed, 0);
            }
        }
    }
}
