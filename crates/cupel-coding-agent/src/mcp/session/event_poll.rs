use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fs::File;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::stream;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::{self, Instant};

use crate::mcp::events::poll;
use crate::mcp::events::state::{Store, Subscription};
use crate::mcp::grants::{self, GrantAccount};
use crate::mcp::session::{McpSession, ReadyServer, ServerState};
use crate::mcp::{DeliveryMode, EventCatalog, EventError, Transport};

const MAX_AGE_MS: u64 = 300_000;
const CHECK_INTERVAL: Duration = Duration::from_secs(1);
const MAX_DRAIN: u8 = 8;

pub struct EventPollReview {
    server: String,
    event: String,
    arguments: Value,
    project: String,
    binding: String,
}

impl EventPollReview {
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
    ) -> Result<EventPollReview, EventError> {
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
        event.validate_arguments(DeliveryMode::Poll, &arguments)?;
        Ok(EventPollReview {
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
        self.event_store()?.add(
            review.server,
            review.event,
            review.binding,
            review.arguments,
            MAX_AGE_MS,
        )
    }

    fn live_event_binding(&self, id: &str) -> Result<(&ReadyServer, String), EventError> {
        let config = self.0.config.as_ref().ok_or(EventError::Unavailable)?;
        if self.0.workspace.is_protected()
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

    fn permits(&self, subscription: &Subscription) -> bool {
        self.live_event_binding(&subscription.server)
            .is_ok_and(|(_, binding)| binding == subscription.binding)
    }

    pub(in crate::mcp) async fn run_event_polls(
        &self,
        notices: mpsc::Sender<()>,
    ) -> Result<(), EventError> {
        let store = self.event_store()?;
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
                .any(|(_, subscription)| !subscription.pending.is_empty())
            {
                let _ = notices.try_send(());
            }
            schedule.retain(|id, _| active.iter().any(|(key, _)| key == id));
            let now = Instant::now();
            // This round borrows the session and finishes before the next round starts.
            // Dropping the owner future also drops any in-flight requests.
            let mut due = Vec::new();
            for (id, mut subscription) in active {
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
                .map(|(id, subscription)| {
                    let store = &store;
                    async move {
                        let result = self.poll_subscription(store, &id, &subscription).await;
                        (id, result)
                    }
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
        let current = || {
            self.live_event_binding(&subscription.server)
                .is_ok_and(|(_, binding)| binding == subscription.binding)
                && store.still_active(id, &subscription.epoch)
        };
        let request = async {
            let (server, binding) = self.live_event_binding(&subscription.server)?;
            if binding != subscription.binding {
                return Err(EventError::Changed);
            }
            if subscription.mode != DeliveryMode::Poll {
                return Err(EventError::DeliveryMode);
            }
            let catalog = EventCatalog::list(&server.connection, &current).await?;
            let event = catalog
                .events
                .iter()
                .find(|event| event.name() == subscription.event)
                .ok_or(EventError::Changed)?;
            poll::receive(&server.connection, event, subscription, &current).await
        };
        let batch = tokio::select! {
            result = request => result,
            () = wait_for_pause(&current) => return Err(EventError::Changed),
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
