use super::*;

use super::completion::resolve_resource_route;
use dashmap::Entry as DashEntry;
use tokio::sync::watch;
use tokio_util::task::TaskTracker;

/// Which clients watch which resource, and the one upstream subscription
/// behind each watched resource. Every `resources/subscribe` and
/// `resources/unsubscribe` Plug sends goes through here.
///
/// The rule it keeps: a resource's subscription is held by the server the
/// published catalog routes that resource to, on that server's current
/// connection. [`Self::reconcile`] restores it. The registry runs that after
/// every subscribe it lands; whoever publishes routes must call
/// [`Self::reconcile_all`].
///
/// - A map guard is never held across an `.await`. State changes under the
///   guard; the upstream call follows, serialized by the URI's transition lock.
/// - A transition changes or removes an entry only while the entry is still on
///   the transition's generation.
/// - Transitions run detached on `tracker`, so a caller that goes away cannot
///   abandon one half way.
pub(super) struct SubscriptionRegistry {
    entries: DashMap<String, Entry>,
    /// Pruned once idle.
    transition_locks: DashMap<String, Arc<Mutex<()>>>,
    next_generation: AtomicU64,
    /// Where transitions are spawned, so shutdown waits for them.
    tracker: TaskTracker,
    owners: Box<dyn ResourceOwners>,
}

/// Where resources live now.
pub(super) trait ResourceOwners: Send + Sync {
    /// The server the published catalog routes `uri` to.
    fn route(&self, uri: &str) -> Option<String>;

    fn connection(&self, server_id: &str) -> Option<Arc<dyn UpstreamResourceOps>>;
}

pub(super) struct PublishedOwners {
    pub(super) server_manager: Arc<ServerManager>,
    pub(super) cache: Arc<ArcSwap<RouterSnapshot>>,
}

impl ResourceOwners for PublishedOwners {
    fn route(&self, uri: &str) -> Option<String> {
        resolve_resource_route(&self.cache.load().resource_routes, uri)
    }

    fn connection(&self, server_id: &str) -> Option<Arc<dyn UpstreamResourceOps>> {
        let upstream = self.server_manager.get_upstream(server_id)?;
        Some(upstream)
    }
}

/// `None` while a transition is in flight, then its outcome.
type TransitionSignal = Option<Result<(), McpError>>;

struct Entry {
    generation: u64,
    members: HashSet<NotificationTarget>,
    state: EntryState,
    /// Who confirmed the upstream subscription. `None` until one has.
    owner: Option<Owner>,
}

struct Owner {
    server_id: String,
    /// A subscription lives on a connection. A server that redials keeps its
    /// id and its routes and has lost the subscription.
    connection: u64,
}

enum EntryState {
    /// A subscribe is in flight.
    Pending(watch::Receiver<TransitionSignal>),
    Active,
    /// An unsubscribe is in flight. Members may remain when the resource's
    /// route went away. A new subscriber replaces the entry.
    Draining,
}

impl Entry {
    /// Take `target` out. Returns the generation to drain when that left the
    /// entry empty. A pending entry is drained too: its drain queues behind
    /// the subscribe in flight and undoes it.
    fn leave(&mut self, target: &NotificationTarget) -> Option<u64> {
        self.members.remove(target);
        if !self.members.is_empty() || matches!(self.state, EntryState::Draining) {
            return None;
        }
        self.state = EntryState::Draining;
        Some(self.generation)
    }
}

pub(super) trait UpstreamResourceOps: Send + Sync {
    /// Changes when the connection behind this handle is replaced.
    fn connection_generation(&self) -> u64;

    fn subscribe_resource<'a>(
        &'a self,
        uri: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), McpError>> + Send + 'a>>;

    fn unsubscribe_resource<'a>(
        &'a self,
        uri: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), McpError>> + Send + 'a>>;
}

impl UpstreamResourceOps for crate::server::UpstreamServer {
    fn connection_generation(&self) -> u64 {
        self.generation()
    }

    fn subscribe_resource<'a>(
        &'a self,
        uri: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), McpError>> + Send + 'a>> {
        Box::pin(async move {
            if !offers_subscriptions(&self.capabilities) {
                return Err(McpError::invalid_request(
                    format!(
                        "server {} does not support resource subscriptions",
                        self.name
                    ),
                    None,
                ));
            }
            answer_within(
                upstream_call_timeout(self),
                self.client.peer().subscribe(SubscribeRequestParams::new(
                    skills::inward(&self.name, uri).into_owned(),
                )),
            )
            .await
        })
    }

    fn unsubscribe_resource<'a>(
        &'a self,
        uri: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), McpError>> + Send + 'a>> {
        Box::pin(answer_within(
            upstream_call_timeout(self),
            self.client
                .peer()
                .unsubscribe(UnsubscribeRequestParams::new(
                    skills::inward(&self.name, uri).into_owned(),
                )),
        ))
    }
}

/// Whether a server with these capabilities takes `resources/subscribe`.
pub(super) fn offers_subscriptions(capabilities: &ServerCapabilities) -> bool {
    capabilities
        .resources
        .as_ref()
        .and_then(|resources| resources.subscribe)
        .unwrap_or(false)
}

fn subscription_lost(uri: &str) -> McpError {
    McpError::internal_error(
        format!(
            "resource subscription lost during route reconciliation for {uri}; retry subscribe"
        ),
        None,
    )
}

async fn await_transition(mut rx: watch::Receiver<TransitionSignal>) -> Result<(), McpError> {
    match rx.wait_for(Option::is_some).await {
        Ok(outcome) => outcome.clone().unwrap_or(Ok(())),
        Err(_) => Err(McpError::internal_error(
            "subscription transition task ended without a result",
            None,
        )),
    }
}

struct TransitionLockGuard<'a> {
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    registry: &'a SubscriptionRegistry,
    uri: &'a str,
}

impl Drop for TransitionLockGuard<'_> {
    fn drop(&mut self) {
        self.guard.take();
        self.registry
            .transition_locks
            .remove_if(self.uri, |_, lock| Arc::strong_count(lock) == 1);
    }
}

impl SubscriptionRegistry {
    pub(super) fn new(tracker: TaskTracker, owners: Box<dyn ResourceOwners>) -> Arc<Self> {
        Arc::new(Self {
            entries: DashMap::new(),
            transition_locks: DashMap::new(),
            next_generation: AtomicU64::new(0),
            tracker,
            owners,
        })
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    /// The clients watching `uri` and the server that may say it changed.
    fn watchers(&self, uri: &str) -> Option<(HashSet<NotificationTarget>, Option<String>)> {
        let entry = self.entries.get(uri)?;
        let holder = match &entry.owner {
            Some(owner) => Some(owner.server_id.clone()),
            None => self.owners.route(uri),
        };
        Some((entry.members.clone(), holder))
    }

    fn transition_lock(&self, uri: &str) -> Arc<Mutex<()>> {
        self.transition_locks
            .entry(uri.to_string())
            .or_default()
            .clone()
    }

    async fn lock_transition<'a>(&'a self, uri: &'a str) -> TransitionLockGuard<'a> {
        TransitionLockGuard {
            guard: Some(self.transition_lock(uri).lock_owned().await),
            registry: self,
            uri,
        }
    }

    fn next_generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::Relaxed)
    }

    fn is_current(&self, uri: &str, generation: u64) -> bool {
        self.entries
            .get(uri)
            .is_some_and(|entry| entry.generation == generation)
    }

    /// Whether `owner`'s server has reconnected since it confirmed. A server
    /// that is gone has not.
    fn lost_connection(&self, owner: &Owner) -> bool {
        self.owners
            .connection(&owner.server_id)
            .is_some_and(|current| current.connection_generation() != owner.connection)
    }

    /// Subscribe `target` to `uri`, which `server_id` holds. Returns whether
    /// it is subscribed now: false when it left again meanwhile.
    pub(super) async fn subscribe(
        self: &Arc<Self>,
        uri: &str,
        target: NotificationTarget,
        server_id: &str,
    ) -> Result<bool, McpError> {
        if let Some(transition) = self.join(uri, &target, server_id) {
            await_transition(transition).await?;
        }
        self.reconcile(uri).await?;

        // A transition's outcome can be that of one since replaced, so the
        // answer is what the entry says now.
        let route = self.owners.route(uri);
        match self.entries.get(uri) {
            Some(entry) if !entry.members.contains(&target) => Ok(false),
            Some(entry)
                if matches!(entry.state, EntryState::Active)
                    && route.is_none_or(|route| {
                        entry
                            .owner
                            .as_ref()
                            .is_some_and(|owner| owner.server_id == route)
                    }) =>
            {
                Ok(true)
            }
            _ => Err(subscription_lost(uri)),
        }
    }

    /// Make `target` a member of `uri`'s entry. Returns the subscribe to wait
    /// for, or `None` when the entry is already active.
    fn join(
        self: &Arc<Self>,
        uri: &str,
        target: &NotificationTarget,
        server_id: &str,
    ) -> Option<watch::Receiver<TransitionSignal>> {
        let mut slot = self.entries.entry(uri.to_string());
        let mut members = HashSet::from([target.clone()]);
        let mut displaced = None;
        if let DashEntry::Occupied(occupied) = &mut slot {
            let entry = occupied.get_mut();
            match &entry.state {
                EntryState::Pending(rx) => {
                    let rx = rx.clone();
                    entry.members.insert(target.clone());
                    return Some(rx);
                }
                EntryState::Active => {
                    entry.members.insert(target.clone());
                    if !entry.owner.as_ref().is_some_and(|owner| {
                        owner.server_id == server_id && self.lost_connection(owner)
                    }) {
                        return None;
                    }
                    members = entry.members.clone();
                }
                // The drain will find its generation replaced and release
                // nothing, so its server is this subscribe's to release.
                EntryState::Draining => {
                    displaced = entry.owner.take().map(|owner| owner.server_id);
                }
            }
        }

        let generation = self.next_generation();
        let (tx, rx) = watch::channel(None);
        slot.insert(Entry {
            generation,
            members,
            state: EntryState::Pending(rx.clone()),
            owner: None,
        });
        self.tracker.spawn(Arc::clone(self).run_subscribe(
            uri.to_string(),
            generation,
            server_id.to_string(),
            displaced,
            tx,
        ));
        Some(rx)
    }

    async fn run_subscribe(
        self: Arc<Self>,
        uri: String,
        generation: u64,
        server_id: String,
        displaced: Option<String>,
        tx: watch::Sender<TransitionSignal>,
    ) {
        let lock = self.lock_transition(&uri).await;
        // Even when this subscribe has itself been replaced: nothing else
        // knows of the displaced server. The same server keeps its
        // subscription, as dropping it first would risk a failed resubscribe.
        if let Some(displaced) = displaced.filter(|displaced| *displaced != server_id) {
            let _ = self.unsubscribe_upstream(&uri, &displaced).await;
        }
        let outcome = if self.is_current(&uri, generation) {
            self.subscribe_upstream(&uri, generation, &server_id).await
        } else {
            Err(McpError::internal_error(
                "subscription superseded before upstream call",
                None,
            ))
        };
        drop(lock);
        self.settle(&uri, outcome, tx).await;
    }

    /// Subscribe on `server_id` and record it as the owner. A failure removes
    /// the entry.
    async fn subscribe_upstream(
        &self,
        uri: &str,
        generation: u64,
        server_id: &str,
    ) -> Result<(), McpError> {
        let outcome = match self.owners.connection(server_id) {
            Some(upstream) => upstream
                .subscribe_resource(uri)
                .await
                .map(|()| upstream.connection_generation()),
            None => Err(server_unavailable(server_id)),
        };
        let connection = outcome.inspect_err(|_| {
            self.entries
                .remove_if(uri, |_, entry| entry.generation == generation);
        })?;
        let recorded = match self.entries.get_mut(uri) {
            Some(mut entry) if entry.generation == generation => {
                entry.owner = Some(Owner {
                    server_id: server_id.to_string(),
                    connection,
                });
                // A draining entry stays so: its queued drain undoes this.
                if matches!(entry.state, EntryState::Pending(_)) {
                    entry.state = EntryState::Active;
                }
                true
            }
            _ => false,
        };
        if !recorded {
            let _ = self.unsubscribe_upstream(uri, server_id).await;
        }
        Ok(())
    }

    /// Release `uri` on `server_id`. A server that is gone holds nothing.
    async fn unsubscribe_upstream(&self, uri: &str, server_id: &str) -> Result<(), McpError> {
        let Some(upstream) = self.owners.connection(server_id) else {
            return Ok(());
        };
        upstream
            .unsubscribe_resource(uri)
            .await
            .inspect_err(|error| {
                tracing::warn!(uri, server_id, %error, "failed to release a resource subscription");
            })
    }

    /// Report a transition's `outcome` once the entry it left is on the
    /// server the resource is routed to now. Call without the transition lock.
    async fn settle(
        self: &Arc<Self>,
        uri: &str,
        outcome: Result<(), McpError>,
        tx: watch::Sender<TransitionSignal>,
    ) {
        let outcome = match outcome {
            Ok(()) => self.reconcile(uri).await,
            Err(error) => Err(error),
        };
        let _ = tx.send(Some(outcome));
    }

    /// Move every subscription to the server its resource is routed to now.
    /// The moves run on if the caller goes away.
    pub(super) async fn reconcile_all(self: &Arc<Self>) {
        let moves: Vec<_> = self
            .uris()
            .iter()
            .filter_map(|uri| self.begin_reconcile(uri))
            .map(await_transition)
            .collect();
        futures::future::join_all(moves).await;
    }

    async fn reconcile(self: &Arc<Self>, uri: &str) -> Result<(), McpError> {
        match self.begin_reconcile(uri) {
            Some(transition) => await_transition(transition).await,
            None => Ok(()),
        }
    }

    /// Start moving `uri`'s subscription to where it belongs, if it is
    /// elsewhere. An entry whose route is gone is left to its members and to
    /// [`Self::prune_unrouted`]. A subscribe or a drain in flight is left
    /// alone, as each settles the entry itself.
    fn begin_reconcile(self: &Arc<Self>, uri: &str) -> Option<watch::Receiver<TransitionSignal>> {
        let route = self.owners.route(uri)?;
        let mut entry = self.entries.get_mut(uri)?;
        let owner = entry.owner.as_ref()?;
        let release = match &entry.state {
            EntryState::Pending(rx) => return Some(rx.clone()),
            EntryState::Draining => return None,
            EntryState::Active if owner.server_id != route => Some(owner.server_id.clone()),
            // The new connection never had the subscription, so there is
            // nothing to release on it.
            EntryState::Active if self.lost_connection(owner) => None,
            EntryState::Active => return None,
        };
        tracing::debug!(uri, from = ?release, to = %route, "moving resource subscription");
        let (tx, rx) = watch::channel(None);
        entry.generation = self.next_generation();
        entry.state = EntryState::Pending(rx.clone());
        self.tracker.spawn(Arc::clone(self).run_move(
            uri.to_string(),
            entry.generation,
            release,
            route,
            tx,
        ));
        Some(rx)
    }

    async fn run_move(
        self: Arc<Self>,
        uri: String,
        generation: u64,
        release: Option<String>,
        server_id: String,
        tx: watch::Sender<TransitionSignal>,
    ) {
        let lock = self.lock_transition(&uri).await;
        // Replaced: the newer transition decides, and `subscribe` checks the
        // entry itself.
        if !self.is_current(&uri, generation) {
            let _ = tx.send(Some(Ok(())));
            return;
        }
        let released = match &release {
            Some(previous) => self.unsubscribe_upstream(&uri, previous).await,
            None => Ok(()),
        };
        let outcome = match released {
            Ok(()) => self.subscribe_upstream(&uri, generation, &server_id).await,
            // Subscribing now could leave two servers holding the resource.
            Err(error) => {
                self.entries
                    .remove_if(&uri, |_, entry| entry.generation == generation);
                Err(error)
            }
        };
        drop(lock);
        let outcome = outcome.map_err(|error| {
            tracing::warn!(
                uri,
                server_id,
                %error,
                "failed to move a resource subscription; dropped its subscribers"
            );
            subscription_lost(&uri)
        });
        self.settle(&uri, outcome, tx).await;
    }

    /// Remove `target` from `uri` without waiting for the upstream. Returns
    /// whether anyone was subscribed to `uri`.
    pub(super) fn unsubscribe(self: &Arc<Self>, uri: &str, target: &NotificationTarget) -> bool {
        let Some(emptied) = self
            .entries
            .get_mut(uri)
            .map(|mut entry| entry.leave(target))
        else {
            return false;
        };
        if let Some(generation) = emptied {
            self.spawn_drain(uri.to_string(), generation);
        }
        true
    }

    /// Remove `target` from every URI it's subscribed to.
    pub(super) fn cleanup_target(self: &Arc<Self>, target: &NotificationTarget) {
        let emptied: Vec<_> = self
            .entries
            .iter_mut()
            .filter_map(|mut entry| Some((entry.key().clone(), entry.leave(target)?)))
            .collect();
        for (uri, generation) in emptied {
            self.spawn_drain(uri, generation);
        }
    }

    /// Drop every subscription `routes` has no server for, and wait until
    /// its upstream has been told.
    pub(super) async fn prune_unrouted(self: &Arc<Self>, routes: &HashMap<String, String>) {
        let drains: Vec<_> = self
            .uris()
            .into_iter()
            .filter(|uri| resolve_resource_route(routes, uri).is_none())
            .filter_map(|uri| {
                let generation = {
                    let mut entry = self.entries.get_mut(&uri)?;
                    entry.state = EntryState::Draining;
                    entry.generation
                };
                tracing::debug!(uri, "pruning resource subscription with no route");
                Some(self.spawn_drain(uri, generation))
            })
            .collect();
        futures::future::join_all(drains).await;
    }

    fn uris(&self) -> Vec<String> {
        self.entries
            .iter()
            .map(|entry| entry.key().clone())
            .collect()
    }

    fn spawn_drain(self: &Arc<Self>, uri: String, generation: u64) -> tokio::task::JoinHandle<()> {
        let registry = Arc::clone(self);
        self.tracker.spawn(async move {
            let _lock = registry.lock_transition(&uri).await;
            // Read under the lock, after any subscribe this drain queued
            // behind has recorded who holds the subscription.
            let owner = match registry.entries.get(&uri) {
                Some(entry) if entry.generation == generation => {
                    entry.owner.as_ref().map(|owner| owner.server_id.clone())
                }
                _ => return,
            };
            if let Some(owner) = owner {
                let _ = registry.unsubscribe_upstream(&uri, &owner).await;
            }
            registry
                .entries
                .remove_if(&uri, |_, entry| entry.generation == generation);
        })
    }

    #[cfg(test)]
    pub(super) fn members_snapshot(&self, uri: &str) -> Option<HashSet<NotificationTarget>> {
        self.entries.get(uri).map(|entry| entry.members.clone())
    }

    /// `None` with no entry, `Some(None)` before an upstream has confirmed.
    #[cfg(test)]
    pub(super) fn owner_snapshot(&self, uri: &str) -> Option<Option<String>> {
        let entry = self.entries.get(uri)?;
        Some(entry.owner.as_ref().map(|owner| owner.server_id.clone()))
    }

    /// Seeds an active entry without an upstream call.
    #[cfg(test)]
    pub(super) fn insert_active_for_test(
        &self,
        uri: &str,
        owner: Option<&str>,
        target: NotificationTarget,
    ) {
        self.entries
            .entry(uri.to_string())
            .or_insert_with(|| Entry {
                generation: self.next_generation(),
                members: HashSet::new(),
                state: EntryState::Active,
                owner: owner.map(|server_id| Owner {
                    server_id: server_id.to_string(),
                    connection: 0,
                }),
            })
            .members
            .insert(target);
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl super::ToolRouter {
    /// Subscribe `target` to every one of `uris`, a few at a time, and return
    /// what went wrong with each that failed.
    pub async fn restore_subscriptions(
        &self,
        uris: &[String],
        target: &NotificationTarget,
        client_key: Option<&str>,
    ) -> Vec<String> {
        use futures::StreamExt as _;
        const IN_FLIGHT: usize = 8;

        let restore = async |uri: &String| {
            self.subscribe_resource(uri, target.clone(), client_key)
                .await
                .map_err(|error| format!("{uri}: {error}"))
        };
        let mut waiting = uris.iter();
        let mut running = futures::stream::FuturesUnordered::new();
        let mut failures = Vec::new();
        loop {
            while running.len() < IN_FLIGHT
                && let Some(uri) = waiting.next()
            {
                running.push(restore(uri));
            }
            match running.next().await {
                Some(result) => failures.extend(result.err()),
                None => return failures,
            }
        }
    }

    /// Subscribe a downstream client to resource updates for a given URI.
    ///
    /// On the first subscriber for a URI, forwards the subscribe request to the
    /// upstream server. Returns an error if the upstream does not support subscriptions
    /// or the resource URI is unknown.
    pub async fn subscribe_resource(
        &self,
        uri: &str,
        target: NotificationTarget,
        client_key: Option<&str>,
    ) -> Result<(), McpError> {
        let (server_id, _) = self.resource_upstream(uri, client_key)?;
        let subscribed = self
            .resource_subscriptions
            .subscribe(uri, target.clone(), &server_id)
            .await?;
        if subscribed && let Some(client_key) = client_key {
            self.subscriber_client_keys
                .insert(target, client_key.to_string());
        }
        Ok(())
    }

    /// Unsubscribe a downstream client from resource updates. A subscription
    /// can outlive its route, so only a URI with neither is unknown.
    pub fn unsubscribe_resource(
        &self,
        uri: &str,
        target: &NotificationTarget,
    ) -> Result<(), McpError> {
        if !self.resource_subscriptions.unsubscribe(uri, target)
            && resolve_resource_route(&self.cache.load().resource_routes, uri).is_none()
        {
            return Err(McpError::from(ProtocolError::InvalidRequest {
                detail: format!("resource not found: {uri}"),
            }));
        }
        Ok(())
    }

    pub(crate) fn cleanup_subscriptions_for_target(&self, target: &NotificationTarget) {
        self.resource_subscriptions.cleanup_target(target);
        self.subscriber_client_keys.remove(target);
    }

    /// Write `uri`, as `server` sent it, the way clients know it.
    pub(crate) fn name_skill_server(&self, server: &str, uri: &mut String) {
        if let std::borrow::Cow::Owned(named) = skills::outward(server, uri) {
            *uri = named;
        }
    }

    /// Route `server`'s resource-updated notification to the clients
    /// subscribed to that resource. Only the server that holds the resource
    /// may say it changed; a notice about anyone else's is dropped.
    pub(crate) fn route_upstream_resource_updated(
        &self,
        server: &str,
        params: ResourceUpdatedNotificationParam,
    ) {
        let Some((subscribers, owner)) = self.resource_subscriptions.watchers(&params.uri) else {
            return;
        };
        if owner.as_deref() != Some(server) {
            tracing::debug!(
                server,
                uri = %params.uri,
                owner = ?owner,
                "dropped resources/updated for a resource another server holds"
            );
            return;
        }

        // A client kept from this server after it subscribed hears nothing
        // more from it. The subscription itself stays, so lifting the block
        // brings the updates back without the client subscribing again.
        for target in subscribers {
            if let Some(client_key) = self.subscriber_client_keys.get(&target)
                && !self.client_may_use_all_of_server(Some(client_key.as_str()), server)
            {
                continue;
            }
            self.publish_protocol_notification(ProtocolNotification::ResourceUpdated {
                target,
                params: params.clone(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::proxy::tests::TestGate;
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    use tokio::sync::Notify;

    use super::*;

    struct MockUpstream {
        subscribe_gate: TestGate,
        unsubscribe_gate: TestGate,
        subscribe_entered: Notify,
        unsubscribe_entered: Notify,
        subscribe_result: std::sync::Mutex<Result<(), McpError>>,
        unsubscribe_result: std::sync::Mutex<Result<(), McpError>>,
        subscribe_calls: AtomicUsize,
        unsubscribe_calls: AtomicUsize,
        /// Connection identity, bumped by `simulate_reconnect`.
        connection_generation: AtomicU64,
        log: std::sync::Mutex<Vec<&'static str>>,
    }

    impl MockUpstream {
        /// Both upstream calls complete immediately (gates start open).
        fn new() -> Arc<Self> {
            Self::with_gates(true, true)
        }

        /// The upstream `subscribe` call parks until the test opens the
        /// gate; `unsubscribe` still completes immediately.
        fn with_closed_subscribe_gate() -> Arc<Self> {
            Self::with_gates(false, true)
        }

        /// The upstream `unsubscribe` call parks until the test opens the
        /// gate; `subscribe` still completes immediately.
        fn with_closed_unsubscribe_gate() -> Arc<Self> {
            Self::with_gates(true, false)
        }

        fn with_gates(subscribe_open: bool, unsubscribe_open: bool) -> Arc<Self> {
            Arc::new(Self {
                subscribe_gate: TestGate::new(subscribe_open),
                unsubscribe_gate: TestGate::new(unsubscribe_open),
                subscribe_entered: Notify::new(),
                unsubscribe_entered: Notify::new(),
                subscribe_result: std::sync::Mutex::new(Ok(())),
                unsubscribe_result: std::sync::Mutex::new(Ok(())),
                subscribe_calls: AtomicUsize::new(0),
                unsubscribe_calls: AtomicUsize::new(0),
                connection_generation: AtomicU64::new(1),
                log: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn subscribe_call_count(&self) -> usize {
            self.subscribe_calls.load(Ordering::SeqCst)
        }

        fn unsubscribe_call_count(&self) -> usize {
            self.unsubscribe_calls.load(Ordering::SeqCst)
        }

        /// Stand in for the same upstream having dropped and redialed: same
        /// server id, new connection identity.
        fn simulate_reconnect(&self) {
            self.connection_generation.fetch_add(1, Ordering::SeqCst);
        }

        fn set_subscribe_result(&self, result: Result<(), McpError>) {
            *self.subscribe_result.lock().unwrap() = result;
        }

        fn log(&self) -> Vec<&'static str> {
            self.log.lock().unwrap().clone()
        }

        /// Discards call history accumulated during test setup so later
        /// assertions only see the sequence under test.
        fn clear_log(&self) {
            self.log.lock().unwrap().clear();
        }
    }

    impl UpstreamResourceOps for MockUpstream {
        fn connection_generation(&self) -> u64 {
            self.connection_generation.load(Ordering::SeqCst)
        }

        fn subscribe_resource<'a>(
            &'a self,
            _uri: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<(), McpError>> + Send + 'a>> {
            Box::pin(async move {
                self.subscribe_calls.fetch_add(1, Ordering::SeqCst);
                self.subscribe_entered.notify_waiters();
                self.subscribe_gate.wait().await;
                let result = self.subscribe_result.lock().unwrap().clone();
                self.log.lock().unwrap().push("subscribe");
                result
            })
        }

        fn unsubscribe_resource<'a>(
            &'a self,
            _uri: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<(), McpError>> + Send + 'a>> {
            Box::pin(async move {
                self.unsubscribe_calls.fetch_add(1, Ordering::SeqCst);
                self.unsubscribe_entered.notify_waiters();
                self.unsubscribe_gate.wait().await;
                let result = self.unsubscribe_result.lock().unwrap().clone();
                self.log.lock().unwrap().push("unsubscribe");
                result
            })
        }
    }

    #[derive(Default)]
    struct TestOwners {
        routes: std::sync::Mutex<HashMap<String, String>>,
        servers: std::sync::Mutex<HashMap<String, Arc<MockUpstream>>>,
    }

    impl TestOwners {
        fn serve(&self, server_id: &str, mock: &Arc<MockUpstream>) {
            self.servers
                .lock()
                .unwrap()
                .insert(server_id.to_string(), Arc::clone(mock));
        }

        /// Publish a catalog that routes `file:///x` to `server_id`.
        fn publish_route(&self, server_id: &str) {
            *self.routes.lock().unwrap() =
                HashMap::from([("file:///x".to_string(), server_id.to_string())]);
        }
    }

    impl ResourceOwners for Arc<TestOwners> {
        fn route(&self, uri: &str) -> Option<String> {
            self.routes.lock().unwrap().get(uri).cloned()
        }

        fn connection(&self, server_id: &str) -> Option<Arc<dyn UpstreamResourceOps>> {
            let mock = self.servers.lock().unwrap().get(server_id).cloned()?;
            Some(mock)
        }
    }

    fn registry() -> (Arc<SubscriptionRegistry>, Arc<TestOwners>) {
        let owners = Arc::new(TestOwners::default());
        let registry = SubscriptionRegistry::new(TaskTracker::new(), Box::new(Arc::clone(&owners)));
        (registry, owners)
    }

    fn client(id: &str) -> NotificationTarget {
        NotificationTarget::Ipc {
            client_id: Arc::from(id),
        }
    }

    fn some_error() -> McpError {
        McpError::internal_error("mock upstream failure".to_string(), None)
    }

    #[tokio::test]
    async fn piggy_backer_during_failed_first_subscribe_gets_error() {
        let (registry, owners) = registry();
        let mock = MockUpstream::with_closed_subscribe_gate();
        owners.serve("srv", &mock);
        mock.set_subscribe_result(Err(some_error()));

        let entered = mock.subscribe_entered.notified();
        let reg_a = Arc::clone(&registry);
        let a = tokio::spawn(async move { reg_a.subscribe("file:///x", client("a"), "srv").await });
        entered.await;

        // B piggybacks on A's in-flight (still pending) transition.
        let reg_b = Arc::clone(&registry);
        let b = tokio::spawn(async move { reg_b.subscribe("file:///x", client("b"), "srv").await });
        // Give B a chance to reach the piggyback branch before we release.
        tokio::task::yield_now().await;

        mock.subscribe_gate.open();

        let a_result = a.await.unwrap();
        let b_result = b.await.unwrap();

        assert!(a_result.is_err());
        assert!(b_result.is_err());
        assert_eq!(mock.subscribe_call_count(), 1);
        assert!(registry.is_empty());
    }

    #[tokio::test]
    async fn piggy_backer_during_successful_first_subscribe_gets_ok() {
        let (registry, owners) = registry();
        let mock = MockUpstream::with_closed_subscribe_gate();
        owners.serve("srv", &mock);

        let entered = mock.subscribe_entered.notified();
        let reg_a = Arc::clone(&registry);
        let a = tokio::spawn(async move { reg_a.subscribe("file:///x", client("a"), "srv").await });
        entered.await;

        let reg_b = Arc::clone(&registry);
        let b = tokio::spawn(async move { reg_b.subscribe("file:///x", client("b"), "srv").await });
        tokio::task::yield_now().await;

        mock.subscribe_gate.open();

        assert!(a.await.unwrap().is_ok());
        assert!(b.await.unwrap().is_ok());
        assert_eq!(mock.subscribe_call_count(), 1);
        assert_eq!(registry.len(), 1);
        let members = registry.members_snapshot("file:///x").unwrap();
        assert_eq!(members.len(), 2);
    }

    #[tokio::test]
    async fn subscribe_during_drain_waits_for_unsubscribe() {
        let (registry, owners) = registry();
        let mock = MockUpstream::with_closed_unsubscribe_gate();
        owners.serve("srv", &mock);

        // A subscribes successfully first (subscribe gate is open, completes
        // immediately; only the unsubscribe gate starts closed).
        registry
            .subscribe("file:///x", client("a"), "srv")
            .await
            .unwrap();
        assert_eq!(mock.subscribe_call_count(), 1);
        mock.clear_log();

        // Now the unsubscribe upstream call is parked mid-flight.
        let entered_unsub = mock.unsubscribe_entered.notified();
        let reg_a = Arc::clone(&registry);
        reg_a.unsubscribe("file:///x", &client("a"));
        entered_unsub.await;

        // B subscribes while the drain is still in flight upstream.
        let reg_b = Arc::clone(&registry);
        let b = tokio::spawn(async move { reg_b.subscribe("file:///x", client("b"), "srv").await });

        // B must not be able to complete while the drain's unsubscribe call
        // is still parked — give it every opportunity to (incorrectly) race
        // ahead before we assert it hasn't.
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(
            !b.is_finished(),
            "subscribe must wait for the in-flight drain"
        );
        assert_eq!(
            mock.subscribe_call_count(),
            1,
            "no fresh subscribe issued yet"
        );

        mock.unsubscribe_gate.open();

        assert!(b.await.unwrap().is_ok());
        assert_eq!(mock.unsubscribe_call_count(), 1);
        assert_eq!(mock.subscribe_call_count(), 2);
        assert_eq!(mock.log(), vec!["unsubscribe", "subscribe"]);
    }

    #[tokio::test]
    async fn unsubscribe_last_client_calls_upstream_once() {
        let (registry, owners) = registry();
        let mock = MockUpstream::new();
        owners.serve("srv", &mock);

        registry
            .subscribe("file:///x", client("a"), "srv")
            .await
            .unwrap();

        let entered = mock.unsubscribe_entered.notified();
        registry.unsubscribe("file:///x", &client("a"));
        entered.await;

        // Poll for the fire-and-forget drain to finish removing the entry.
        for _ in 0..50 {
            if registry.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }

        assert!(registry.is_empty());
        assert_eq!(mock.unsubscribe_call_count(), 1);
    }

    #[tokio::test]
    async fn cleanup_during_subscribe_uses_drain_generation() {
        let (registry, owners) = registry();
        let mock = MockUpstream::with_closed_unsubscribe_gate();
        owners.serve("srv", &mock);

        registry
            .subscribe("file:///x", client("a"), "srv")
            .await
            .unwrap();
        mock.clear_log();

        // A disconnects; cleanup starts a drain whose upstream unsubscribe
        // is parked on the closed gate.
        let entered_unsub = mock.unsubscribe_entered.notified();
        let target = client("a");
        registry.cleanup_target(&target);
        entered_unsub.await;

        // B subscribes the same URI while the cleanup drain is mid-flight:
        // it must start a fresh generation serialized behind the drain, not
        // race it.
        let reg_b = Arc::clone(&registry);
        let b = tokio::spawn(async move { reg_b.subscribe("file:///x", client("b"), "srv").await });
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(
            !b.is_finished(),
            "subscribe must wait for the in-flight cleanup drain"
        );
        assert_eq!(
            mock.subscribe_call_count(),
            1,
            "no fresh subscribe issued yet"
        );

        mock.unsubscribe_gate.open();

        assert!(b.await.unwrap().is_ok());
        assert_eq!(mock.log(), vec!["unsubscribe", "subscribe"]);
        assert_eq!(mock.subscribe_call_count(), 2);
        let members = registry.members_snapshot("file:///x").unwrap();
        assert_eq!(members, HashSet::from([client("b")]));

        // Probe that B's fresh-generation entry landed Active: a repeat
        // subscribe returns immediately without another upstream call.
        registry
            .subscribe("file:///x", client("b"), "srv")
            .await
            .unwrap();
        assert_eq!(mock.subscribe_call_count(), 2);
    }

    #[tokio::test]
    async fn last_member_leaving_during_pending_subscribe_drains_after_subscribe() {
        let (registry, owners) = registry();
        let mock = MockUpstream::with_closed_subscribe_gate();
        owners.serve("srv", &mock);

        let entered = mock.subscribe_entered.notified();
        let reg_a = Arc::clone(&registry);
        let a = tokio::spawn(async move { reg_a.subscribe("file:///x", client("a"), "srv").await });
        entered.await;

        // A disconnects while its subscribe transition is still parked
        // upstream: cleanup removes the last member from the Pending entry
        // and must queue a drain rather than skipping it.
        let target = client("a");
        registry.cleanup_target(&target);

        // Release the in-flight subscribe; the queued drain must then
        // unsubscribe upstream and remove the member-less entry instead of
        // leaving an Active zombie leaked upstream forever.
        mock.subscribe_gate.open();
        let _ = a.await.unwrap();

        for _ in 0..50 {
            if registry.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }

        assert!(
            registry.is_empty(),
            "an emptied Pending entry must be drained once its subscribe lands"
        );
        assert_eq!(mock.log(), vec!["subscribe", "unsubscribe"]);
        assert_eq!(mock.unsubscribe_call_count(), 1);
    }

    #[tokio::test]
    async fn prune_during_pending_subscribe_prevents_transient_active_piggyback() {
        let (registry, owners) = registry();
        let mock = MockUpstream::with_gates(false, false);
        owners.serve("srv", &mock);

        let entered_sub = mock.subscribe_entered.notified();
        let reg_a = Arc::clone(&registry);
        let a = tokio::spawn(async move { reg_a.subscribe("file:///x", client("a"), "srv").await });
        entered_sub.await;

        // A route refresh prunes the URI while A's subscribe transition is
        // parked upstream: the entry (same generation) is marked Draining
        // and the prune's drain queues on the transition lock.
        let reg_prune = Arc::clone(&registry);
        let prune = tokio::spawn(async move {
            reg_prune.prune_unrouted(&HashMap::new()).await;
        });
        tokio::task::yield_now().await;

        // Let A's transition complete while the prune drain is parked on
        // the closed unsubscribe gate INSIDE the transition lock.
        let entered_unsub = mock.unsubscribe_entered.notified();
        mock.subscribe_gate.open();
        let _ = a.await.unwrap();
        entered_unsub.await;

        // B subscribes now. The completed subscribe transition must NOT
        // have flipped the Draining marker back to Active — B has to start
        // a fresh generation serialized behind the drain, not piggyback on
        // a transient Active slot the drain is about to remove.
        let reg_b = Arc::clone(&registry);
        let b = tokio::spawn(async move { reg_b.subscribe("file:///x", client("b"), "srv").await });
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(
            !b.is_finished(),
            "B must serialize behind the in-flight prune drain, not complete via a transient Active"
        );

        mock.unsubscribe_gate.open();
        prune.await.unwrap();
        assert!(b.await.unwrap().is_ok());

        assert_eq!(mock.log(), vec!["subscribe", "unsubscribe", "subscribe"]);
        let members = registry.members_snapshot("file:///x").unwrap();
        assert_eq!(members, HashSet::from([client("b")]));

        // Probe that B's entry landed Active: a repeat subscribe returns
        // immediately without another upstream call.
        registry
            .subscribe("file:///x", client("b"), "srv")
            .await
            .unwrap();
        assert_eq!(mock.subscribe_call_count(), 2);
    }

    #[tokio::test]
    async fn first_subscriber_cancelled_transition_still_completes() {
        let (registry, owners) = registry();
        let mock = MockUpstream::with_closed_subscribe_gate();
        owners.serve("srv", &mock);

        let entered = mock.subscribe_entered.notified();
        let reg_a = Arc::clone(&registry);
        let a = tokio::spawn(async move { reg_a.subscribe("file:///x", client("a"), "srv").await });
        entered.await;

        // Drop A's own call (simulating a cancelled/disconnected caller).
        a.abort();
        let _ = a.await;

        // B piggy-backs on the SAME still-in-flight transition — proving the
        // detached transition task survived A's cancellation.
        let reg_b = Arc::clone(&registry);
        let b = tokio::spawn(async move { reg_b.subscribe("file:///x", client("b"), "srv").await });
        tokio::task::yield_now().await;

        mock.subscribe_gate.open();

        assert!(b.await.unwrap().is_ok());
        assert_eq!(mock.subscribe_call_count(), 1);
        assert_eq!(registry.len(), 1);
    }

    #[tokio::test]
    async fn last_unsubscriber_cancelled_mid_flight_then_new_subscriber() {
        let (registry, owners) = registry();
        let mock = MockUpstream::with_closed_unsubscribe_gate();
        owners.serve("srv", &mock);

        registry
            .subscribe("file:///x", client("a"), "srv")
            .await
            .unwrap();
        mock.clear_log();

        let entered = mock.unsubscribe_entered.notified();
        // unsubscribe() is fire-and-forget already — spawning it and then
        // aborting the spawn simulates a caller whose own request future got
        // dropped; the drain lives in its own detached task regardless.
        let reg_drain = Arc::clone(&registry);
        let outer = tokio::spawn(async move {
            reg_drain.unsubscribe("file:///x", &client("a"));
        });
        outer.await.unwrap();
        entered.await;

        let reg_b = Arc::clone(&registry);
        let b = tokio::spawn(async move { reg_b.subscribe("file:///x", client("b"), "srv").await });
        tokio::task::yield_now().await;
        assert!(!b.is_finished());

        mock.unsubscribe_gate.open();

        assert!(b.await.unwrap().is_ok());
        assert_eq!(mock.log(), vec!["unsubscribe", "subscribe"]);
    }

    #[tokio::test]
    async fn rebind_serializes_against_downstream_transitions() {
        let (registry, owners) = registry();
        let old_mock = MockUpstream::new();
        let new_mock = MockUpstream::with_closed_subscribe_gate();
        owners.serve("old-server", &old_mock);
        owners.serve("new-server", &new_mock);

        registry
            .subscribe("file:///x", client("a"), "old-server")
            .await
            .unwrap();

        owners.publish_route("new-server");
        let reg_rebind = Arc::clone(&registry);
        let rebind_task = tokio::spawn(async move {
            reg_rebind.reconcile("file:///x").await.unwrap();
        });

        // Wait until the rebind has at least started (old unsubscribe issued).
        for _ in 0..50 {
            if old_mock.unsubscribe_call_count() >= 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(old_mock.unsubscribe_call_count(), 1);

        // A concurrent subscribe attempt for the same URI while the rebind
        // holds the transition lock must not race ahead of it.
        let reg_c = Arc::clone(&registry);
        let c = tokio::spawn(async move {
            reg_c
                .subscribe("file:///x", client("c"), "new-server")
                .await
        });
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(
            !c.is_finished(),
            "subscribe must serialize behind the rebind"
        );

        new_mock.subscribe_gate.open();

        rebind_task.await.unwrap();
        assert!(c.await.unwrap().is_ok());
        assert_eq!(registry.len(), 1);
    }

    /// Equivalent rebinds queued behind the URI transition lock must share
    /// one authoritative outcome. Generation-bumping the second used to
    /// supersede the first, whose waiter returned `Ok` before the winning
    /// migration failed and removed the entry.
    #[tokio::test]
    async fn equivalent_concurrent_rebinds_share_authoritative_failure() {
        let (registry, owners) = registry();
        let old_mock = MockUpstream::new();
        let new_mock = MockUpstream::new();
        owners.serve("old-server", &old_mock);
        owners.serve("new-server", &new_mock);
        new_mock.set_subscribe_result(Err(some_error()));

        registry
            .subscribe("file:///x", client("a"), "old-server")
            .await
            .unwrap();

        // Park all transition tasks, then poll each rebind future once. Each
        // poll completes the synchronous classification before waiting on
        // its transition result. Equivalent migrations must share that
        // authoritative result rather than generation-bumping each other.
        owners.publish_route("new-server");
        let transition_lock = registry.transition_lock("file:///x");
        let guard = transition_lock.lock().await;
        let first = registry.reconcile("file:///x");
        tokio::pin!(first);
        tokio::select! {
            biased;
            result = &mut first => panic!("parked first rebind resolved early: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
        let second = registry.reconcile("file:///x");
        tokio::pin!(second);
        tokio::select! {
            biased;
            result = &mut second => panic!("parked second rebind resolved early: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }

        drop(guard);

        let first_result = first.await;
        let second_result = second.await;
        assert!(
            first_result.is_err(),
            "the superseded waiter must receive the winning migration's failure"
        );
        assert!(second_result.is_err());
        assert_eq!(new_mock.subscribe_call_count(), 1);
        assert!(registry.is_empty());
    }

    #[tokio::test]
    async fn rebind_of_emptied_entry_drains_old_owner_instead_of_reviving() {
        let (registry, owners) = registry();
        let old_mock = MockUpstream::new();
        let new_mock = MockUpstream::new();
        owners.serve("old-server", &old_mock);
        owners.serve("new-server", &new_mock);

        registry
            .subscribe("file:///x", client("a"), "old-server")
            .await
            .unwrap();
        assert_eq!(old_mock.subscribe_call_count(), 1);

        // The last member leaves: the entry is now zero-member Draining with
        // a queued drain that has not been polled yet (current-thread
        // runtime; neither `unsubscribe` nor the code below yields before
        // `rebind` runs its synchronous mutation).
        registry.unsubscribe("file:///x", &client("a"));

        // A route refresh rebinds the URI old -> new while the entry is
        // empty. The guard must drain against the old owner instead of
        // reviving the entry onto the new owner.
        owners.publish_route("new-server");
        registry.reconcile("file:///x").await.unwrap();

        // The superseded original drain is a total no-op; give it a chance
        // to (incorrectly) do anything before asserting.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }

        assert!(
            registry.is_empty(),
            "no zero-member entry may survive the rebind"
        );
        assert_eq!(
            old_mock.unsubscribe_call_count(),
            1,
            "old owner must be unsubscribed exactly once"
        );
        assert_eq!(
            new_mock.subscribe_call_count(),
            0,
            "new owner must never be subscribed for an empty entry"
        );
        assert_eq!(new_mock.unsubscribe_call_count(), 0);
    }

    /// Manifestation: a downstream unsubscribe landing after `refresh_tools`
    /// published its new snapshot resolves the NEW owner from the route
    /// cache and hands that (wrong) handle to the drain. The drain must
    /// instead unsubscribe the recorded owner — the server actually holding
    /// the upstream subscription — and the subsequent rebind must find the
    /// entry gone and never touch the new owner.
    #[tokio::test]
    async fn drain_prefers_recorded_owner_over_route_resolved_fallback() {
        let old_mock = MockUpstream::new();
        let new_mock = MockUpstream::new();

        let (registry, owners) = registry();
        owners.serve("old-server", &old_mock);
        owners.serve("new-server", &new_mock);

        registry
            .subscribe("file:///x", client("a"), "old-server")
            .await
            .unwrap();
        assert_eq!(old_mock.subscribe_call_count(), 1);

        owners.publish_route("new-server");
        // The last member unsubscribes with a handle resolved from the
        // already-published new snapshot (the wrong upstream). Recorded
        // owner must win.
        registry.unsubscribe("file:///x", &client("a"));

        for _ in 0..50 {
            if registry.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(registry.is_empty());
        assert_eq!(
            old_mock.unsubscribe_call_count(),
            1,
            "drain must hit the recorded owner"
        );
        assert_eq!(
            new_mock.unsubscribe_call_count(),
            0,
            "drain must not hit the route-resolved fallback"
        );

        // The refresh's rebind then finds no entry and must not resubscribe
        // anywhere (the invisible-orphan half of the manifestation).
        registry.reconcile("file:///x").await.unwrap();
        assert_eq!(new_mock.subscribe_call_count(), 0);
        assert_eq!(old_mock.unsubscribe_call_count(), 1);
    }

    /// Manifestation: a downstream subscribe racing a route-refresh prune
    /// (prunes run BEFORE the new snapshot is published) resolves the OLD
    /// route and re-creates the entry on the old owner; the published
    /// snapshot then has no route for the URI. The recorded owner must let
    /// a later routeless drain (fallback handle `None`) still unsubscribe
    /// the old owner instead of silently leaking the upstream subscription.
    #[tokio::test]
    async fn racing_subscribe_during_prune_records_owner_for_routeless_drain() {
        let mock = MockUpstream::with_closed_unsubscribe_gate();

        let (registry, owners) = registry();
        owners.serve("old-server", &mock);

        registry
            .subscribe("file:///x", client("a"), "old-server")
            .await
            .unwrap();

        // Route refresh prunes the URI; its drain parks inside the upstream
        // unsubscribe call.
        let entered_unsub = mock.unsubscribe_entered.notified();
        let reg_prune = Arc::clone(&registry);
        let prune = tokio::spawn(async move {
            reg_prune.prune_unrouted(&HashMap::new()).await;
        });
        entered_unsub.await;

        // B subscribes in the window, resolving the old (pre-publish)
        // route: fresh generation on the old owner, queued behind the
        // drain.
        let reg_b = Arc::clone(&registry);
        let b = tokio::spawn(async move {
            reg_b
                .subscribe("file:///x", client("b"), "old-server")
                .await
        });
        tokio::task::yield_now().await;

        mock.unsubscribe_gate.open();
        prune.await.unwrap();
        assert!(b.await.unwrap().is_ok());
        assert_eq!(mock.subscribe_call_count(), 2);
        assert_eq!(mock.unsubscribe_call_count(), 1);
        assert_eq!(
            registry.members_snapshot("file:///x").unwrap(),
            HashSet::from([client("b")])
        );

        // The published snapshot has no route for the URI, so B's eventual
        // unsubscribe arrives with no fallback handle at all. The recorded
        // owner must still drain the old owner.
        registry.unsubscribe("file:///x", &client("b"));
        for _ in 0..50 {
            if registry.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(registry.is_empty());
        assert_eq!(
            mock.unsubscribe_call_count(),
            2,
            "routeless drain must unsubscribe via the recorded owner"
        );
    }

    /// Two upstreams, one URI. A drain is marked for `s1` and a new subscriber
    /// lands before the drain task is ever polled, so the drain finds its
    /// generation replaced and makes no upstream call. If the new subscriber
    /// resolves to `s2`, nothing else records `s1` anywhere — the superseding
    /// subscribe has to release it or `s1` keeps a `resources/subscribe`
    /// forever.
    ///
    /// The race is deterministic here rather than timing-dependent: the
    /// Draining classification and entry replacement inside `subscribe` are
    /// synchronous, so they complete before the detached drain task gets its
    /// first poll.
    #[tokio::test]
    async fn different_owner_supersede_releases_the_displaced_upstream() {
        let s1 = MockUpstream::new();
        let s2 = MockUpstream::new();

        let (registry, owners) = registry();
        owners.serve("s1", &s1);
        owners.serve("s2", &s2);

        registry
            .subscribe("file:///x", client("a"), "s1")
            .await
            .unwrap();
        assert_eq!(s1.subscribe_call_count(), 1);

        // Marks the entry Draining and spawns the drain, which has not run yet.
        registry.unsubscribe("file:///x", &client("a"));

        registry
            .subscribe("file:///x", client("b"), "s2")
            .await
            .unwrap();

        assert_eq!(
            s1.unsubscribe_call_count(),
            1,
            "the displaced owner's subscription must be released exactly once"
        );
        assert_eq!(s2.subscribe_call_count(), 1);
        assert_eq!(s2.unsubscribe_call_count(), 0);
        assert_eq!(
            registry.members_snapshot("file:///x").unwrap(),
            HashSet::from([client("b")])
        );

        // Let the superseded drain finish; it must not double-release.
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert_eq!(s1.unsubscribe_call_count(), 1);
    }

    /// The same-owner variant deliberately does not release: the drain and the
    /// new subscribe target the same upstream, so dropping the subscription
    /// only to immediately re-add it would risk a failed resubscribe for no
    /// gain. One redundant `subscribe` is the accepted cost.
    #[tokio::test]
    async fn same_owner_supersede_does_not_release_the_upstream() {
        let mock = MockUpstream::new();

        let (registry, owners) = registry();
        owners.serve("s1", &mock);

        registry
            .subscribe("file:///x", client("a"), "s1")
            .await
            .unwrap();
        registry.unsubscribe("file:///x", &client("a"));
        registry
            .subscribe("file:///x", client("b"), "s1")
            .await
            .unwrap();

        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert_eq!(mock.unsubscribe_call_count(), 0);
        assert_eq!(mock.subscribe_call_count(), 2);
    }

    #[tokio::test]
    async fn concurrent_subscribe_unsubscribe_smoke() {
        let (registry, owners) = registry();
        let mock = MockUpstream::new();
        owners.serve("srv", &mock);
        let uri = "file:///smoke";

        let mut tasks = Vec::new();
        for i in 0..20 {
            let reg = Arc::clone(&registry);
            let target = client(&format!("client-{i}"));
            tasks.push(tokio::spawn(async move {
                let _ = reg.subscribe(uri, target.clone(), "srv").await;
                reg.unsubscribe(uri, &target);
            }));
        }

        for t in tasks {
            t.await.unwrap();
        }

        // Drain the fire-and-forget unsubscribes.
        for _ in 0..200 {
            if registry.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }

        assert!(registry.is_empty());
    }

    /// One confirmed subscription on `server-a`, with `server-b` beside it.
    async fn subscribed_on_a() -> (
        Arc<SubscriptionRegistry>,
        Arc<TestOwners>,
        Arc<MockUpstream>,
        Arc<MockUpstream>,
    ) {
        let (registry, owners) = registry();
        let (a, b) = (MockUpstream::new(), MockUpstream::new());
        owners.serve("server-a", &a);
        owners.serve("server-b", &b);
        registry
            .subscribe("file:///x", client("a"), "server-a")
            .await
            .unwrap();
        a.clear_log();
        (registry, owners, a, b)
    }

    /// An upstream that drops and redials under the same server id leaves
    /// every route unchanged, and its new connection has no subscription.
    /// Resubscribing must not unsubscribe first: only the replacement
    /// connection answers to that id, it never had the subscription, and a
    /// failed release drops the local subscribers.
    #[tokio::test]
    async fn a_same_id_reconnect_resubscribes_once_without_unsubscribing() {
        let (registry, owners, mock, _) = subscribed_on_a().await;
        owners.publish_route("server-a");

        registry.reconcile_all().await;
        assert!(mock.log().is_empty(), "a live connection is left alone");

        mock.simulate_reconnect();
        registry.reconcile_all().await;
        assert_eq!(mock.log(), vec!["subscribe"]);
        assert_eq!(mock.unsubscribe_call_count(), 0);
        assert_eq!(
            registry.members_snapshot("file:///x"),
            Some(HashSet::from([client("a")])),
            "the downstream subscriber must survive the reconnect"
        );

        registry.reconcile_all().await;
        assert_eq!(
            mock.log(),
            vec!["subscribe"],
            "the new connection must be recorded, or every later refresh resubscribes again"
        );
    }

    /// A second downstream subscriber arriving after a same-id reconnect
    /// must not be answered from the entry's stale `Active` state: doing so
    /// returns success for a subscription that no upstream is holding.
    #[tokio::test]
    async fn subscribe_after_reconnect_does_not_short_circuit_on_active() {
        let (registry, owners) = registry();
        let mock = MockUpstream::new();
        owners.serve("server-a", &mock);
        registry
            .subscribe("file:///x", client("a"), "server-a")
            .await
            .unwrap();
        mock.clear_log();
        mock.simulate_reconnect();

        registry
            .subscribe("file:///x", client("b"), "server-a")
            .await
            .unwrap();

        assert_eq!(mock.log(), vec!["subscribe"]);
        assert_eq!(
            registry.members_snapshot("file:///x"),
            Some(HashSet::from([client("a"), client("b")])),
            "the first subscriber must be carried through the new transition"
        );
    }

    /// The same second subscriber on a connection that has NOT been replaced
    /// still short-circuits -- the reconnect check must not turn every
    /// piggybacking subscribe into a redundant upstream round trip.
    #[tokio::test]
    async fn subscribe_on_a_live_connection_still_short_circuits() {
        let (registry, owners) = registry();
        let mock = MockUpstream::new();
        owners.serve("server-a", &mock);
        registry
            .subscribe("file:///x", client("a"), "server-a")
            .await
            .unwrap();
        mock.clear_log();

        registry
            .subscribe("file:///x", client("b"), "server-a")
            .await
            .unwrap();

        assert!(
            mock.log().is_empty(),
            "no upstream call for an active entry"
        );
    }

    /// The skew a subscribe landing while a refresh runs leaves behind, and
    /// also what a resource without a route gaining one elsewhere looks like.
    #[tokio::test]
    async fn an_owner_the_route_left_is_released_and_the_new_one_subscribed() {
        let (registry, owners, a, b) = subscribed_on_a().await;
        owners.publish_route("server-b");

        registry.reconcile_all().await;

        assert_eq!(a.log(), vec!["unsubscribe"]);
        assert_eq!(b.log(), vec!["subscribe"]);
        assert_eq!(
            registry.owner_snapshot("file:///x"),
            Some(Some("server-b".to_string()))
        );

        registry.reconcile_all().await;
        assert_eq!(b.log(), vec!["subscribe"], "the move is complete");
    }

    #[tokio::test]
    async fn an_unconfirmed_owner_is_not_moved() {
        let (registry, owners) = registry();
        let mock = MockUpstream::new();
        owners.serve("server-b", &mock);
        registry.insert_active_for_test("file:///x", None, client("a"));
        owners.publish_route("server-b");

        registry.reconcile_all().await;

        assert!(mock.log().is_empty());
    }

    #[tokio::test]
    async fn a_vanished_route_is_pruned_and_a_kept_one_is_not() {
        let (registry, _owners, a, _) = subscribed_on_a().await;
        let routes = HashMap::from([("file:///x".to_string(), "server-a".to_string())]);

        registry.prune_unrouted(&routes).await;
        assert!(a.log().is_empty());
        assert_eq!(registry.len(), 1);

        registry.prune_unrouted(&HashMap::new()).await;
        assert_eq!(a.log(), vec!["unsubscribe"]);
        assert!(registry.is_empty());
    }

    /// The first member leaves while its subscribe is in flight, and another
    /// client subscribes on a different server before it lands. Nothing
    /// records the first server, so the late subscribe undoes itself.
    #[tokio::test]
    async fn a_subscribe_landing_after_its_entry_was_replaced_is_released() {
        let (registry, owners) = registry();
        let (s1, s2) = (
            MockUpstream::with_closed_subscribe_gate(),
            MockUpstream::new(),
        );
        owners.serve("s1", &s1);
        owners.serve("s2", &s2);

        let entered = s1.subscribe_entered.notified();
        let first = tokio::spawn({
            let registry = Arc::clone(&registry);
            async move { registry.subscribe("file:///x", client("a"), "s1").await }
        });
        entered.await;
        registry.unsubscribe("file:///x", &client("a"));
        let second = tokio::spawn({
            let registry = Arc::clone(&registry);
            async move { registry.subscribe("file:///x", client("b"), "s2").await }
        });
        tokio::task::yield_now().await;

        s1.subscribe_gate.open();
        let _ = first.await.unwrap();
        assert!(second.await.unwrap().unwrap());

        assert_eq!(s1.log(), vec!["subscribe", "unsubscribe"]);
        assert_eq!(s2.log(), vec!["subscribe"]);
    }
}
