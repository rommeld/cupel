use std::collections::BTreeMap;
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
const POLL_FLOOR: Duration = Duration::from_secs(1);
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
    pub subscription: String,
    pub generation: String,
    pub binding: String,
}

pub(in crate::mcp) struct EventPolls<'a>(pub &'a McpSession);

impl EventPolls<'_> {
    pub(in crate::mcp) fn event_store(&self) -> Result<Store, EventError> {
        Store::for_project(self.0.config.as_ref().ok_or(EventError::PrivateHome)?)
    }

    pub(in crate::mcp) fn notice_current(&self, notice: &EventPollNotice) -> bool {
        self.live_event_binding(&notice.server)
            .is_ok_and(|(_, binding)| binding == notice.binding)
            && self
                .event_store()
                .is_ok_and(|store| store.still_active(&notice.subscription, &notice.generation))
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

    pub(in crate::mcp) async fn run_event_polls(
        &self,
        notices: mpsc::Sender<EventPollNotice>,
    ) -> Result<(), EventError> {
        let store = self.event_store()?;
        let mut tick = time::interval(POLL_FLOOR);
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        let _owner = loop {
            tick.tick().await;
            if let Some(owner) = store.try_own()? {
                break owner;
            }
        };
        let mut schedule: BTreeMap<String, Schedule> = BTreeMap::new();
        let mut drain = false;
        loop {
            if !drain {
                tick.tick().await;
            }
            drain = false;
            let active = store.active()?;
            schedule.retain(|id, _| active.iter().any(|(key, _)| key == id));
            let now = Instant::now();
            // This round borrows the session and finishes before the next round starts.
            // Dropping the owner future also drops any in-flight requests.
            let mut due = Vec::new();
            for (id, subscription) in active {
                let slot = schedule
                    .entry(id.clone())
                    .or_insert_with(|| Schedule::new(&subscription.epoch, now));
                if slot.epoch != subscription.epoch {
                    *slot = Schedule::new(&subscription.epoch, now);
                }
                if now >= slot.next {
                    due.push((id, subscription));
                }
            }
            let work = stream::iter(due)
                .map(|(id, subscription)| {
                    let store = &store;
                    let notices = &notices;
                    async move {
                        let result = self
                            .poll_subscription(store, &id, &subscription, notices)
                            .await;
                        (id, result)
                    }
                })
                .buffer_unordered(4);
            let mut work = std::pin::pin!(work);
            while let Some((id, result)) = work.next().await {
                if let Some(slot) = schedule.get_mut(&id) {
                    drain |= slot.record(result);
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
        notices: &mpsc::Sender<EventPollNotice>,
    ) -> Result<(bool, Duration), EventError> {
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
        let has_more = batch.has_more;
        let gap = batch.truncated;
        let delay = Duration::from_millis(batch.next_poll_ms).max(POLL_FLOOR);
        let count = store.intake(id, subscription, batch)?;
        if (count > 0 || gap) && current() {
            let _ = notices.try_send(EventPollNotice {
                server: subscription.server.clone(),
                event: subscription.event.clone(),
                count,
                gap,
                subscription: id.to_owned(),
                generation: subscription.epoch.clone(),
                binding: subscription.binding.clone(),
            });
        }
        Ok((has_more, delay))
    }
}

async fn wait_for_pause(active: impl Fn() -> bool) {
    while active() {
        time::sleep(POLL_FLOOR).await;
    }
}

struct Schedule {
    epoch: String,
    next: Instant,
    failed: u8,
    drained: u8,
}

impl Schedule {
    fn new(epoch: &str, now: Instant) -> Self {
        Self {
            epoch: epoch.to_owned(),
            next: now,
            failed: 0,
            drained: 0,
        }
    }

    fn record(&mut self, result: Result<(bool, Duration), EventError>) -> bool {
        let delay = match result {
            Ok((has_more, delay)) => {
                self.failed = 0;
                if has_more && self.drained < MAX_DRAIN {
                    self.drained += 1;
                    Duration::ZERO
                } else {
                    self.drained = 0;
                    if has_more { POLL_FLOOR } else { delay }
                }
            }
            Err(_) => {
                self.drained = 0;
                self.failed = self.failed.saturating_add(1).min(6);
                let jitter = getrandom::u32().map_or(0, |random| u64::from(random % 1000));
                Duration::from_secs(1 << self.failed) + Duration::from_millis(jitter)
            }
        };
        self.next = Instant::now() + delay.min(Duration::from_hours(24));
        delay.is_zero()
    }
}
