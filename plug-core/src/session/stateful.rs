use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use rmcp::model::ClientCapabilities;

use super::{
    DownstreamSessionSnapshot, OpenSession, SessionCaller, SessionError, SseEvent, SseMessage,
    SseReplayKey,
};

/// The in-memory store of downstream HTTP sessions.
pub struct SessionStore {
    sessions: DashMap<String, SessionState>,
    admission_lock: std::sync::Mutex<()>,
    max_sessions: usize,
    timeout: Duration,
    /// Where sessions that lapse inside the store are reported, so what the
    /// daemon holds for them is released. See [`SessionEnd::Lapsed`].
    lapsed_tx: OnceLock<mpsc::UnboundedSender<String>>,
    /// Sessions that left, newest last.
    departed: std::sync::Mutex<VecDeque<Departed>>,
}

/// How many departed sessions of each [`Departed::kind`] are remembered.
const DEPARTED_KEPT: usize = 512;

/// A session that left the store, for a client that goes on using it.
#[derive(Clone)]
struct Departed {
    session_id: String,
    /// Its own client closed it, so it stays closed.
    closed: bool,
    /// The grant that opened it. Only that grant may open it again.
    grant: Option<String>,
    server: Option<String>,
    client_type: crate::types::ClientType,
    capabilities: ClientCapabilities,
}

impl Departed {
    /// Each kind is forgotten on its own, so many of one never push out what
    /// keeps another shut.
    fn kind(&self) -> (bool, bool) {
        (self.closed, self.grant.is_some())
    }
}

/// Why a session left the store. What each one implies is decided in
/// [`SessionStore::forget`] and nowhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionEnd {
    /// Its client sent `DELETE`. The id is never opened again.
    ClosedByClient,
    /// The grant that opened it was revoked.
    Revoked,
    /// It timed out, was dropped to make room, or the sign-in behind it
    /// ended. Found inside the store with no caller to release it, so it is
    /// reported to the listener instead.
    Lapsed,
}

struct SessionState {
    last_activity: Instant,
    created_at: Instant,
    sse_sender: Option<mpsc::Sender<SseEvent>>,
    pending_notifications: VecDeque<SseEvent>,
    replay_events: VecDeque<SseEvent>,
    next_event_id: u64,
    server: Option<String>,
    client_type: crate::types::ClientType,
    capabilities: ClientCapabilities,
    grant: Option<String>,
    still_allowed: Option<crate::session::AccessCheck>,
    broadcast_audience: crate::session::BroadcastAudience,
    /// Opened again under an id Plug had lost: the event ids the client
    /// remembers were issued by the session that is gone.
    reopened: bool,
}

/// Whether a session may still be used, and if not, why it has to go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Liveness {
    Live,
    /// Idle past the store's timeout.
    Expired,
    /// The sign-in it was opened under no longer holds.
    AccessEnded,
}

impl SessionState {
    fn liveness(&self, timeout: Duration) -> Liveness {
        if self.last_activity.elapsed() > timeout {
            Liveness::Expired
        } else if self.still_allowed.as_ref().is_some_and(|check| !check()) {
            Liveness::AccessEnded
        } else {
            Liveness::Live
        }
    }
}

impl SessionStore {
    /// The live sessions, by session id.
    pub fn snapshots(&self) -> Vec<DownstreamSessionSnapshot> {
        let mut snapshots: Vec<DownstreamSessionSnapshot> = self
            .sessions
            .iter()
            .filter_map(|entry| {
                let state = entry.value();
                if state.liveness(self.timeout) != Liveness::Live {
                    return None;
                }

                Some(DownstreamSessionSnapshot {
                    session_id: entry.key().clone(),
                    client_type: state.client_type,
                    grant: state.grant.clone(),
                    connected_seconds: state.created_at.elapsed().as_secs(),
                    idle_seconds: state.last_activity.elapsed().as_secs(),
                    timeout_seconds: self.timeout.as_secs(),
                })
            })
            .collect();

        snapshots.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        snapshots
    }

    pub fn new(timeout_secs: u64, max_sessions: usize) -> Self {
        Self {
            sessions: DashMap::new(),
            admission_lock: std::sync::Mutex::new(()),
            max_sessions,
            timeout: Duration::from_secs(timeout_secs),
            lapsed_tx: OnceLock::new(),
            departed: std::sync::Mutex::default(),
        }
    }

    fn insert(&self, session_id: String, session: OpenSession, reopened: bool) {
        let now = Instant::now();
        let (grant, still_allowed) = session
            .caller
            .grant
            .map(|grant| (grant.client_id, grant.still_allowed))
            .unzip();
        self.sessions.insert(
            session_id,
            SessionState {
                last_activity: now,
                created_at: now,
                sse_sender: None,
                pending_notifications: VecDeque::new(),
                replay_events: VecDeque::new(),
                next_event_id: 1,
                server: session.server,
                client_type: session.client_type,
                capabilities: session.capabilities,
                grant,
                still_allowed,
                broadcast_audience: session.caller.broadcast_audience,
                reopened,
            },
        );
    }

    fn departed(&self) -> std::sync::MutexGuard<'_, VecDeque<Departed>> {
        self.departed.lock().expect("departed mutex poisoned")
    }

    /// Report every session that lapses from now on to `tx`. A store has
    /// one listener; a second is refused.
    pub(crate) fn report_lapses_to(
        &self,
        tx: mpsc::UnboundedSender<String>,
    ) -> Result<(), mpsc::UnboundedSender<String>> {
        self.lapsed_tx.set(tx)
    }

    /// End `session_id` for `why`. A caller that ends a session releases
    /// what the daemon holds for it itself; only a lapse is reported.
    pub(crate) fn end(&self, session_id: &str, why: SessionEnd) -> bool {
        let removed = self.sessions.remove(session_id);
        let ended = removed.is_some();
        if let Some((_, state)) = removed {
            self.forget(session_id, why, state);
        }
        ended
    }

    /// What a session's leaving implies, once it has left.
    fn forget(&self, session_id: &str, why: SessionEnd, state: SessionState) {
        tracing::debug!(session_id = %session_id, ?why, "session ended");
        let gone = Departed {
            session_id: session_id.to_owned(),
            closed: why == SessionEnd::ClosedByClient,
            grant: state.grant,
            server: state.server,
            client_type: state.client_type,
            capabilities: state.capabilities,
        };
        let mut departed = self.departed();
        let mut alike = departed
            .iter()
            .enumerate()
            .filter(|(_, other)| other.kind() == gone.kind())
            .map(|(index, _)| index);
        if let Some(oldest) = alike.next()
            && alike.count() + 1 >= DEPARTED_KEPT
        {
            departed.remove(oldest);
        }
        departed.push_back(gone);
        drop(departed);
        if why == SessionEnd::Lapsed
            && let Some(tx) = self.lapsed_tx.get()
        {
            let _ = tx.send(session_id.to_owned());
        }
    }

    /// Remove a session found not live for `why`. Returns whether it went.
    fn retire(&self, session_id: &str, why: Liveness) -> bool {
        match why {
            Liveness::Live => false,
            Liveness::Expired => self.remove_if_expired(session_id),
            Liveness::AccessEnded => self.end(session_id, SessionEnd::Lapsed),
        }
    }

    /// Remove `session_id` only if it is still expired under the map's shard
    /// lock. Checking expiry and removing in two steps let a request that
    /// touched the session in between lose its session anyway: the listener
    /// tore down its bridge, subscriptions, and tasks while the client was
    /// still using it.
    fn remove_if_expired(&self, session_id: &str) -> bool {
        let timeout = self.timeout;
        let removed = self.sessions.remove_if(session_id, |_, state| {
            state.last_activity.elapsed() > timeout
        });
        let ended = removed.is_some();
        if let Some((_, state)) = removed {
            self.forget(session_id, SessionEnd::Lapsed, state);
        }
        ended
    }

    /// Remove every session that is no longer live, rechecking expiry at
    /// removal time. Returns how many were removed.
    fn prune_expired_sessions(&self) -> usize {
        let candidates: Vec<(String, Liveness)> = self
            .sessions
            .iter()
            .map(|entry| (entry.key().clone(), entry.liveness(self.timeout)))
            .filter(|(_, liveness)| *liveness != Liveness::Live)
            .collect();
        candidates
            .into_iter()
            .filter(|(session_id, why)| self.retire(session_id, *why))
            .count()
    }

    /// Whether there is room for one more session, after dropping expired ones
    /// and, when still full, the one that has been quiet the longest. A
    /// session with an open stream, or one used in the last minute, is never
    /// dropped. A client whose session went this way is taken back under the
    /// same id the next time it calls.
    fn make_room(&self) -> bool {
        const QUIET_FOR: Duration = Duration::from_secs(60);
        self.prune_expired_sessions();
        if self.sessions.len() < self.max_sessions {
            return true;
        }
        let quietest = self
            .sessions
            .iter()
            .filter(|entry| {
                entry
                    .sse_sender
                    .as_ref()
                    .is_none_or(|sender| sender.is_closed())
                    && entry.last_activity.elapsed() >= QUIET_FOR
            })
            .min_by_key(|entry| entry.last_activity)
            .map(|entry| (entry.key().clone(), entry.last_activity));
        let Some((session_id, seen)) = quietest else {
            return false;
        };
        if let Some((_, state)) = self
            .sessions
            .remove_if(&session_id, |_, state| state.last_activity == seen)
        {
            tracing::info!(session = %session_id, "dropped the quietest session to make room");
            self.forget(&session_id, SessionEnd::Lapsed, state);
        }
        self.sessions.len() < self.max_sessions
    }

    fn enqueue_pending(entry: &mut SessionState, event: SseEvent) {
        const PENDING_LIMIT: usize = 32;
        if entry.pending_notifications.len() >= PENDING_LIMIT {
            entry.pending_notifications.pop_front();
        }
        entry.pending_notifications.push_back(event);
    }

    /// Put previously-drained events back at the FRONT of the pending queue,
    /// in order, ahead of anything already sitting in `pending_notifications`.
    /// Pairs with `send_replay_events`'s no-`Last-Event-Id` drain: a send
    /// failure partway through drained-but-unsent events must not silently
    /// discard the untried tail.
    ///
    /// Every caller of this function holds the session's `DashMap` `RefMut`
    /// for the entire drain-and-send loop (no `.await` in between), so
    /// nothing else can enqueue into `pending_notifications` concurrently --
    /// the events passed in are always a subset of what was already bounded
    /// by `PENDING_LIMIT`, so this never needs to evict.
    fn requeue_front(entry: &mut SessionState, events: impl IntoIterator<Item = SseEvent>) {
        let mut requeued: VecDeque<SseEvent> = events.into_iter().collect();
        requeued.append(&mut entry.pending_notifications);
        entry.pending_notifications = requeued;
    }

    fn enqueue_replay(entry: &mut SessionState, event: SseEvent) {
        const REPLAY_LIMIT: usize = 128;
        if entry.replay_events.len() >= REPLAY_LIMIT {
            entry.replay_events.pop_front();
        }
        entry.replay_events.push_back(event);
    }

    fn next_event(entry: &mut SessionState, message: SseMessage) -> SseEvent {
        let event = SseEvent {
            id: entry.next_event_id,
            message,
        };
        entry.next_event_id = entry.next_event_id.saturating_add(1);
        Self::enqueue_replay(entry, event.clone());
        event
    }

    fn with_live_session_mut<T>(
        &self,
        session_id: &str,
        mut f: impl FnMut(&mut SessionState) -> T,
    ) -> Result<T, SessionError> {
        let mut entry = self
            .sessions
            .get_mut(session_id)
            .ok_or(SessionError::NotFound)?;

        let liveness = entry.liveness(self.timeout);
        if liveness != Liveness::Live {
            drop(entry);
            self.retire(session_id, liveness);
            return Err(SessionError::NotFound);
        }

        Ok(f(&mut entry))
    }

    /// Deliver `message` to the session's stream, or queue it for the next
    /// stream. Returns whether the session was there to take it.
    pub fn send_to_live_session(&self, session_id: &str, message: SseMessage) -> bool {
        let mut failed_sender: Option<mpsc::Sender<SseEvent>> = None;
        let event;
        {
            let Some(mut entry) = self.sessions.get_mut(session_id) else {
                return false;
            };
            let liveness = entry.liveness(self.timeout);
            if liveness != Liveness::Live {
                drop(entry);
                self.retire(session_id, liveness);
                return false;
            }
            let next = Self::next_event(&mut entry, message);
            if let Some(sender) = entry.sse_sender.clone() {
                match sender.try_send(next.clone()) {
                    Ok(()) => {
                        entry.last_activity = Instant::now();
                        return true;
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                        tracing::warn!(
                            session_id = %session_id,
                            "dropping slow SSE client from targeted notification delivery"
                        );
                    }
                }
                failed_sender = Some(sender);
            }
            event = next;
        }
        if failed_sender.is_some() {
            self.clear_sender_if_matching(session_id, failed_sender.as_ref(), Some(event));
        } else {
            self.enqueue_or_deliver_racy(session_id, event);
        }
        true
    }

    /// Second phase of `send_to_live_session`'s no-live-sender-at-first-check
    /// path. A reconnecting client may install a fresh sender in the window
    /// between the initial `None` check (phase 1, where no sender was found)
    /// and re-acquiring this entry's guard here (phase 2); blindly enqueuing
    /// would strand the event in `pending_notifications` until the next
    /// reconnect even though a live sender now exists. Mirrors
    /// `clear_sender_if_matching`'s raced-new-sender handling: try live
    /// delivery on the current sender before falling back to the queue.
    ///
    /// Returns `true` if the event was delivered live, `false` if it was
    /// queued (or the session vanished in the interim).
    fn enqueue_or_deliver_racy(&self, session_id: &str, event: SseEvent) -> bool {
        let Some(mut entry) = self.sessions.get_mut(session_id) else {
            return false;
        };
        match entry.sse_sender.clone() {
            Some(sender) => match sender.try_send(event.clone()) {
                Ok(()) => {
                    entry.last_activity = Instant::now();
                    true
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(event))
                | Err(tokio::sync::mpsc::error::TrySendError::Full(event)) => {
                    Self::enqueue_pending(&mut entry, event);
                    false
                }
            },
            None => {
                Self::enqueue_pending(&mut entry, event);
                false
            }
        }
    }

    /// Second phase of `send_to_live_session`'s clear path. Only nulls the entry's
    /// `sse_sender` if it is still the same channel that failed delivery; a
    /// reconnecting client may have installed a fresh, live sender in the window
    /// between `send_to_live_session` releasing and re-acquiring this entry's guard,
    /// and wiping that out would silently break the new connection.
    fn clear_sender_if_matching(
        &self,
        session_id: &str,
        failed_sender: Option<&mpsc::Sender<SseEvent>>,
        queue_event: Option<SseEvent>,
    ) {
        if let Some(mut entry) = self.sessions.get_mut(session_id) {
            let same = match (&entry.sse_sender, failed_sender) {
                (Some(current), Some(failed)) => current.same_channel(failed),
                _ => false,
            };
            if same {
                entry.sse_sender = None;
                if let Some(event) = queue_event {
                    Self::enqueue_pending(&mut entry, event);
                }
            } else if let Some(event) = queue_event {
                // A new sender raced in while the old one failed; the event was
                // never delivered to it, so try delivering it live before falling
                // back to the pending queue (which is only flushed on the next
                // reconnect without a Last-Event-Id).
                match entry.sse_sender.clone() {
                    Some(new_sender) => match new_sender.try_send(event.clone()) {
                        Ok(()) => {
                            entry.last_activity = Instant::now();
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(event))
                        | Err(tokio::sync::mpsc::error::TrySendError::Full(event)) => {
                            Self::enqueue_pending(&mut entry, event);
                        }
                    },
                    None => Self::enqueue_pending(&mut entry, event),
                }
            }
        }
    }

    fn send_replay_events(
        entry: &mut SessionState,
        sender: &mpsc::Sender<SseEvent>,
        last_event_id: Option<u64>,
    ) {
        let events: Vec<SseEvent> = match last_event_id {
            Some(last_id) => entry
                .replay_events
                .iter()
                .filter(|event| event.id > last_id)
                .cloned()
                .collect(),
            None => entry.pending_notifications.drain(..).collect(),
        };

        let mut sent_through = last_event_id;
        let mut iter = events.into_iter();
        while let Some(event) = iter.next() {
            match sender.try_send(event.clone()) {
                Ok(()) => {
                    sent_through = Some(event.id);
                    entry.last_activity = Instant::now();
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(event))
                | Err(tokio::sync::mpsc::error::TrySendError::Full(event)) => {
                    if last_event_id.is_none() {
                        // The source was `pending_notifications`, drained up
                        // front: the failed event plus everything not yet
                        // attempted (already drained, not yet sent) must go
                        // back at the front of the queue, in order, or the
                        // untried tail is silently lost. No concurrent
                        // enqueue race is possible here -- the caller holds
                        // the session's `DashMap` `RefMut` for this entire
                        // synchronous call.
                        Self::requeue_front(entry, std::iter::once(event).chain(iter));
                    } else {
                        // The source was `replay_events`, which is filtered
                        // (not drained): untried events remain there for the
                        // next `Last-Event-Id` reconnect. Only the failed
                        // event needs a pending-queue fallback so an id-less
                        // reconnect can still see it.
                        Self::enqueue_pending(entry, event);
                    }
                    entry.sse_sender = None;
                    break;
                }
            }
        }

        if let Some(sent_id) = sent_through {
            entry
                .pending_notifications
                .retain(|event| event.id > sent_id);
        }
    }
}

impl SessionStore {
    /// Open a session and return the id its client is to use.
    pub fn open(&self, session: OpenSession) -> Result<String, SessionError> {
        let _guard = self
            .admission_lock
            .lock()
            .expect("session admission mutex poisoned");
        if !self.make_room() {
            return Err(SessionError::TooMany);
        }

        let session_id = uuid::Uuid::new_v4().to_string();
        self.insert(session_id.clone(), session, false);

        tracing::debug!(session_id = %session_id, "session created");
        Ok(session_id)
    }

    /// Open a session again under the id its client still holds, after Plug
    /// restarted or the session timed out. `Ok(true)` when this call opened
    /// it, `Ok(false)` when it was open already. A session its client closed
    /// is not reopened, and one Plug remembers is reopened only on the server
    /// and for the grant it was opened with. What its client said at
    /// `initialize` is known again unless Plug restarted.
    pub fn reopen(
        &self,
        session_id: &str,
        server: Option<&str>,
        caller: SessionCaller,
    ) -> Result<bool, SessionError> {
        // Plug only ever hands out UUIDs, so nothing else can be one it lost.
        if uuid::Uuid::parse_str(session_id).is_err() {
            return Err(SessionError::NotFound);
        }
        let _guard = self
            .admission_lock
            .lock()
            .expect("session admission mutex poisoned");
        self.prune_expired_sessions();
        if self.sessions.contains_key(session_id) {
            return Ok(false);
        }
        let departed = self
            .departed()
            .iter()
            .rfind(|gone| gone.session_id == session_id)
            .cloned();
        if let Some(gone) = &departed {
            let grant = caller.grant.as_ref().map(|grant| grant.client_id.as_str());
            if gone.closed
                || gone.server.as_deref() != server
                || (gone.grant.is_some() && gone.grant.as_deref() != grant)
            {
                return Err(SessionError::NotFound);
            }
        }
        if !self.make_room() {
            return Err(SessionError::TooMany);
        }
        self.departed().retain(|gone| gone.session_id != session_id);
        let (client_type, capabilities) = departed
            .map(|gone| (gone.client_type, gone.capabilities))
            .unwrap_or_default();
        let session = OpenSession {
            server: server.map(str::to_owned),
            client_type,
            capabilities,
            caller,
        };
        self.insert(session_id.to_owned(), session, true);
        Ok(true)
    }

    /// Make `session_id` look idle for two minutes past its timeout.
    #[cfg(test)]
    pub(crate) fn backdate_for_tests(&self, session_id: &str) {
        self.sessions
            .get_mut(session_id)
            .expect("session")
            .last_activity = Instant::now()
            .checked_sub(self.timeout + Duration::from_secs(120))
            .expect("backdate instant");
    }

    /// Whether the store holds `session_id`, expired or not.
    pub(crate) fn is_open(&self, session_id: &str) -> bool {
        self.sessions.contains_key(session_id)
    }

    pub fn validate(&self, session_id: &str) -> Result<(), SessionError> {
        self.with_live_session_mut(session_id, |entry| {
            entry.last_activity = Instant::now();
        })
    }

    pub fn has_live_sse_sender(&self, session_id: &str) -> Result<bool, SessionError> {
        self.with_live_session_mut(session_id, |entry| entry.sse_sender.is_some())
    }

    /// Give `session_id` the stream `sender` feeds, and send it what the
    /// client has not seen. Returns the id of the last event the client is
    /// taken to have, which the stream opens with: a client that comes back
    /// with it is sent only what followed.
    pub fn set_sse_sender(
        &self,
        session_id: &str,
        sender: mpsc::Sender<SseEvent>,
        last_event_id: Option<u64>,
    ) -> Result<u64, SessionError> {
        let mut entry = self
            .sessions
            .get_mut(session_id)
            .ok_or(SessionError::NotFound)?;
        entry.last_activity = Instant::now();
        entry.sse_sender = Some(sender);
        // Clone before mut borrow: send_replay_events may clear sse_sender on fail.
        let active_sender = entry.sse_sender.clone().expect("sse sender just installed");
        // An id this session never issued says nothing about what the client
        // has seen. Honouring it would hold back everything queued for it.
        let last_event_id = if std::mem::take(&mut entry.reopened) {
            None
        } else {
            last_event_id.filter(|id| *id < entry.next_event_id)
        };
        // Without an id the client is sent what was queued for it; it has
        // everything before that.
        let seen_through = last_event_id.unwrap_or_else(|| {
            entry
                .pending_notifications
                .front()
                .map_or(entry.next_event_id, |event| event.id)
                - 1
        });
        Self::send_replay_events(&mut entry, &active_sender, last_event_id);
        Ok(seen_through)
    }

    /// Whether `id` may be used at the address of `server`. An id Plug knows
    /// nothing of may be: reopening it decides.
    pub(crate) fn matches_server(&self, id: &str, server: Option<&str>) -> bool {
        if let Some(session) = self.sessions.get(id) {
            return session.server.as_deref() == server;
        }
        self.departed()
            .iter()
            .rfind(|gone| gone.session_id == id)
            .is_none_or(|gone| gone.server.as_deref() == server)
    }

    /// What the session's client declared at `initialize`.
    pub fn capabilities(&self, session_id: &str) -> Option<ClientCapabilities> {
        Some(self.sessions.get(session_id)?.capabilities.clone())
    }

    pub fn get_client_type(
        &self,
        session_id: &str,
    ) -> Result<crate::types::ClientType, SessionError> {
        let entry = self
            .sessions
            .get(session_id)
            .ok_or(SessionError::NotFound)?;
        Ok(entry.client_type)
    }

    pub fn broadcast(&self, message: SseMessage, kind: crate::session::BroadcastKind) {
        self.broadcast_where(message, kind, &|_| true);
    }

    /// [`SessionStore::broadcast`] to the sessions `allowed` passes, asked
    /// with the OAuth client that opened each one. Asked at delivery, so a
    /// rule changed a moment ago already applies.
    pub fn broadcast_where(
        &self,
        message: SseMessage,
        kind: crate::session::BroadcastKind,
        allowed: &dyn Fn(Option<&str>) -> bool,
    ) {
        // Snapshot keys first so shard write locks are not held across every
        // try_send (DashMap `iter_mut` would pin the shard for the whole loop).
        let session_ids: Vec<String> = self
            .sessions
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        let mut retired = Vec::new();
        for session_id in session_ids {
            let Some(mut entry) = self.sessions.get_mut(&session_id) else {
                continue;
            };
            let liveness = entry.liveness(self.timeout);
            if liveness != Liveness::Live {
                retired.push((session_id, liveness));
                continue;
            }
            // Skipped before `next_event`, so a session that is not admitted
            // never burns an event id and its replay sequence stays dense.
            if !entry.broadcast_audience.admits(kind) || !allowed(entry.grant.as_deref()) {
                continue;
            }
            let event = Self::next_event(&mut entry, message.clone());
            if let Some(sender) = entry.sse_sender.clone() {
                match sender.try_send(event) {
                    Ok(()) => entry.last_activity = Instant::now(),
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(event))
                    | Err(tokio::sync::mpsc::error::TrySendError::Full(event)) => {
                        entry.sse_sender = None;
                        Self::enqueue_pending(&mut entry, event);
                    }
                }
            } else {
                Self::enqueue_pending(&mut entry, event);
            }
        }
        for (session_id, why) in retired {
            self.retire(&session_id, why);
        }
    }

    pub fn remove_replay_events_by_key(&self, session_id: &str, key: &SseReplayKey) {
        if let Some(mut entry) = self.sessions.get_mut(session_id) {
            entry
                .replay_events
                .retain(|event| event.message.replay_key() != Some(key));
            entry
                .pending_notifications
                .retain(|event| event.message.replay_key() != Some(key));
        }
    }

    /// Drop sessions that are no longer live every 30 seconds until `cancel` fires or the
    /// store is gone.
    pub(crate) fn spawn_cleanup_task(self: &Arc<Self>, cancel: CancellationToken) {
        let store = Arc::downgrade(self);

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        tracing::debug!("session cleanup task shutting down");
                        break;
                    }
                    _ = interval.tick() => {
                        let Some(store) = store.upgrade() else {
                            break;
                        };
                        let expired = store.prune_expired_sessions();
                        if expired > 0 {
                            tracing::info!(expired, remaining = store.sessions.len(), "cleaned up expired sessions");
                        }
                    }
                }
            }
        });
    }

    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// The OAuth client whose token opened `session_id`, when one did.
    pub fn grant_of(&self, session_id: &str) -> Option<String> {
        self.sessions.get(session_id)?.grant.clone()
    }

    /// The sessions `client_id`'s grant opened.
    pub(crate) fn sessions_of(&self, client_id: &str) -> Vec<String> {
        self.sessions
            .iter()
            .filter(|entry| entry.grant.as_deref() == Some(client_id))
            .map(|entry| entry.key().clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{AccessCheck, BroadcastAudience, GrantBinding};

    /// A session with the full audience, under `grant` when one is given.
    fn session(grant: Option<(&str, AccessCheck)>) -> OpenSession {
        OpenSession {
            caller: caller(grant),
            ..Default::default()
        }
    }

    fn caller(grant: Option<(&str, AccessCheck)>) -> SessionCaller {
        SessionCaller {
            grant: grant.map(|(client_id, still_allowed)| GrantBinding {
                client_id: client_id.to_string(),
                still_allowed,
            }),
            broadcast_audience: BroadcastAudience::unrestricted(),
        }
    }

    /// Reopen `id` on the combined address, for `grant` when one is given.
    fn reopen(store: &SessionStore, id: &str, grant: Option<&str>) -> Result<bool, SessionError> {
        store.reopen(id, None, caller(grant.map(|grant| (grant, always()))))
    }

    fn always() -> AccessCheck {
        Arc::new(|| true)
    }

    fn store_reporting_to(
        timeout_secs: u64,
        max_sessions: usize,
        tx: mpsc::UnboundedSender<String>,
    ) -> SessionStore {
        let store = SessionStore::new(timeout_secs, max_sessions);
        store.report_lapses_to(tx).expect("first listener");
        store
    }

    #[test]
    fn expiry_rechecks_at_removal_so_a_refreshed_session_survives() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let store = store_reporting_to(60, 100, tx);
        let id = store.open(OpenSession::default()).unwrap();
        store.backdate_for_tests(&id);

        // The sweep saw it expired, then a request refreshed it before the
        // removal ran.
        store.sessions.get_mut(&id).unwrap().last_activity = Instant::now();
        assert!(!store.remove_if_expired(&id));

        assert!(store.validate(&id).is_ok(), "a live session must survive");
        assert!(
            rx.try_recv().is_err(),
            "a live session must not be reported expired"
        );
    }

    #[test]
    fn prune_removes_and_reports_each_expired_session_once() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let store = store_reporting_to(60, 100, tx);
        let expired = store.open(OpenSession::default()).unwrap();
        let live = store.open(OpenSession::default()).unwrap();
        store.backdate_for_tests(&expired);

        assert_eq!(store.prune_expired_sessions(), 1);
        assert_eq!(store.prune_expired_sessions(), 0);
        assert_eq!(rx.try_recv().unwrap(), expired);
        assert!(rx.try_recv().is_err());
        assert!(store.validate(&live).is_ok());
        assert!(store.validate(&expired).is_err());
    }

    #[test]
    fn a_session_plug_lost_reopens_under_the_same_id() {
        let store = SessionStore::new(1800, 10);
        let lost = uuid::Uuid::new_v4().to_string();

        assert!(reopen(&store, &lost, None).unwrap());
        assert!(store.validate(&lost).is_ok());
        // Already open: nothing to do, and nothing is replaced.
        assert!(!reopen(&store, &lost, None).unwrap());
        assert_eq!(store.session_count(), 1);
    }

    #[test]
    fn a_reopened_session_ignores_event_ids_it_never_issued() {
        let store = SessionStore::new(1800, 10);
        let lost = uuid::Uuid::new_v4().to_string();
        assert!(reopen(&store, &lost, None).unwrap());
        let message = || SseMessage::from_json_value(serde_json::json!({"n": 1})).unwrap();
        store.send_to_live_session(&lost, message());
        store.send_to_live_session(&lost, message());

        // The client remembers an id from the session Plug lost.
        let (tx, mut rx) = mpsc::channel(8);
        store.set_sse_sender(&lost, tx, Some(1)).unwrap();
        assert_eq!(rx.try_recv().unwrap().id, 1);
        assert_eq!(rx.try_recv().unwrap().id, 2);

        // After that the ids are this session's own, and are honoured.
        let (tx, mut rx) = mpsc::channel(8);
        store.set_sse_sender(&lost, tx, Some(1)).unwrap();
        assert_eq!(rx.try_recv().unwrap().id, 2);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn an_event_id_from_the_future_is_treated_as_none() {
        let store = SessionStore::new(1800, 10);
        let id = store.open(OpenSession::default()).unwrap();
        store.send_to_live_session(
            &id,
            SseMessage::from_json_value(serde_json::json!({"n": 1})).unwrap(),
        );

        let (tx, mut rx) = mpsc::channel(8);
        store.set_sse_sender(&id, tx, Some(500)).unwrap();
        assert_eq!(rx.try_recv().unwrap().id, 1);
    }

    /// A stream opens with the id of the last event its client has, so a
    /// client whose stream drops before anything new comes back for nothing
    /// it already had.
    #[test]
    fn a_stream_opens_with_the_last_event_its_client_has() {
        let store = SessionStore::new(1800, 10);
        let id = store.open(OpenSession::default()).unwrap();
        let message = || SseMessage::from_json_value(serde_json::json!({"n": 1})).unwrap();
        let (tx, _rx) = mpsc::channel(8);
        assert_eq!(store.set_sse_sender(&id, tx, None).unwrap(), 0);
        store.send_to_live_session(&id, message());
        store.send_to_live_session(&id, message());

        // It had both on the stream that dropped.
        let (tx, mut rx) = mpsc::channel(8);
        assert_eq!(store.set_sse_sender(&id, tx, None).unwrap(), 2);
        assert!(rx.try_recv().is_err());
        // It says it had the first: the second is sent again.
        let (tx, mut rx) = mpsc::channel(8);
        assert_eq!(store.set_sse_sender(&id, tx, Some(1)).unwrap(), 1);
        assert_eq!(rx.try_recv().unwrap().id, 2);

        // Queued while no stream was open: it has what came before.
        drop(rx);
        store.send_to_live_session(&id, message());
        let (tx, mut rx) = mpsc::channel(8);
        assert_eq!(store.set_sse_sender(&id, tx, None).unwrap(), 2);
        assert_eq!(rx.try_recv().unwrap().id, 3);
    }

    #[test]
    fn a_session_that_timed_out_reopens() {
        let store = SessionStore::new(60, 10);
        let id = store.open(OpenSession::default()).unwrap();
        store.backdate_for_tests(&id);

        assert!(reopen(&store, &id, None).unwrap());
        assert!(store.validate(&id).is_ok());
    }

    #[test]
    fn a_session_that_left_reopens_only_for_its_own_grant() {
        let store = SessionStore::new(60, 10);
        let id = store.open(session(Some(("client-abc", always())))).unwrap();
        // Expired but still in the store: the reopen is what finds it.
        store.backdate_for_tests(&id);

        for stranger in [None, Some("client-xyz")] {
            assert!(matches!(
                reopen(&store, &id, stranger),
                Err(SessionError::NotFound)
            ));
        }
        assert!(reopen(&store, &id, Some("client-abc")).unwrap());
    }

    #[test]
    fn a_session_that_left_reopens_only_on_its_own_server_with_what_it_was_given() {
        let store = SessionStore::new(60, 10);
        let id = store
            .open(OpenSession {
                server: Some("mail".to_string()),
                client_type: crate::types::ClientType::Cursor,
                capabilities: serde_json::from_value(serde_json::json!({"roots": {}})).unwrap(),
                ..session(None)
            })
            .unwrap();
        store.backdate_for_tests(&id);
        assert!(store.validate(&id).is_err());

        for other in [None, Some("docs")] {
            assert!(!store.matches_server(&id, other));
            assert!(store.reopen(&id, other, caller(None)).is_err());
        }
        assert!(store.matches_server(&id, Some("mail")));
        assert!(store.reopen(&id, Some("mail"), caller(None)).unwrap());
        assert!(store.matches_server(&id, Some("mail")));
        assert!(!store.matches_server(&id, None));
        assert_eq!(
            store.get_client_type(&id),
            Ok(crate::types::ClientType::Cursor)
        );
        assert!(store.capabilities(&id).unwrap().roots.is_some());
    }

    #[test]
    fn many_lapses_do_not_let_a_closed_or_granted_session_be_forgotten() {
        let store = SessionStore::new(1800, 10);
        let closed = store.open(session(None)).unwrap();
        store.end(&closed, SessionEnd::ClosedByClient);
        let granted = store.open(session(Some(("client-abc", always())))).unwrap();
        store.end(&granted, SessionEnd::Lapsed);
        for _ in 0..DEPARTED_KEPT + 1 {
            let id = store.open(session(None)).unwrap();
            store.end(&id, SessionEnd::Lapsed);
        }

        assert_eq!(store.departed().len(), DEPARTED_KEPT + 2);
        assert!(reopen(&store, &closed, None).is_err());
        assert!(reopen(&store, &granted, None).is_err());
    }

    #[test]
    fn a_reopen_refused_for_room_keeps_the_session_tied_to_its_grant() {
        let store = SessionStore::new(60, 1);
        let id = store.open(session(Some(("client-abc", always())))).unwrap();
        store.backdate_for_tests(&id);
        let other = store.open(OpenSession::default()).unwrap();

        assert!(matches!(
            reopen(&store, &id, Some("client-abc")),
            Err(SessionError::TooMany)
        ));
        assert!(store.end(&other, SessionEnd::ClosedByClient));
        assert!(matches!(
            reopen(&store, &id, None),
            Err(SessionError::NotFound)
        ));
        assert!(reopen(&store, &id, Some("client-abc")).unwrap());
    }

    #[test]
    fn a_session_its_client_closed_stays_closed() {
        let store = SessionStore::new(1800, 10);
        let id = store.open(OpenSession::default()).unwrap();
        assert!(store.end(&id, SessionEnd::ClosedByClient));

        assert!(matches!(
            reopen(&store, &id, None),
            Err(SessionError::NotFound)
        ));
    }

    #[test]
    fn only_an_id_plug_could_have_issued_reopens() {
        let store = SessionStore::new(1800, 10);
        assert!(matches!(
            reopen(&store, "not-a-session", None),
            Err(SessionError::NotFound)
        ));
    }

    #[test]
    fn reopening_respects_the_session_cap() {
        let store = SessionStore::new(1800, 1);
        store.open(OpenSession::default()).unwrap();
        assert!(matches!(
            reopen(&store, &uuid::Uuid::new_v4().to_string(), None),
            Err(SessionError::TooMany)
        ));
    }

    #[test]
    fn a_full_store_drops_its_quietest_session_and_takes_it_back_later() {
        let store = SessionStore::new(1800, 2);
        let quiet_since = |id: &str, secs: u64| {
            store.sessions.get_mut(id).unwrap().last_activity =
                Instant::now() - Duration::from_secs(secs);
        };
        let quiet = store.open(OpenSession::default()).unwrap();
        let streaming = store.open(OpenSession::default()).unwrap();
        let (tx, _rx) = mpsc::channel(1);
        store.set_sse_sender(&streaming, tx, None).unwrap();
        quiet_since(&quiet, 90);
        quiet_since(&streaming, 600);

        // Full. The quiet one goes; the one with a stream open stays.
        let newcomer = store.open(OpenSession::default()).unwrap();
        assert!(store.validate(&quiet).is_err());
        assert!(store.validate(&streaming).is_ok());

        // Nothing quiet enough is left, so the store is honestly full.
        assert!(matches!(
            store.open(OpenSession::default()),
            Err(SessionError::TooMany)
        ));

        // The dropped client calls again and gets its session back.
        quiet_since(&newcomer, 90);
        assert!(reopen(&store, &quiet, None).unwrap());
        assert!(store.validate(&newcomer).is_err());
    }

    #[test]
    fn open_returns_uuid() {
        let store = SessionStore::new(1800, 100);
        let id = store.open(OpenSession::default()).unwrap();
        assert!(!id.is_empty());
        assert!(uuid::Uuid::parse_str(&id).is_ok());
    }

    #[test]
    fn validate_existing_session() {
        let store = SessionStore::new(1800, 100);
        let id = store.open(OpenSession::default()).unwrap();
        assert!(store.validate(&id).is_ok());
    }

    #[test]
    fn live_sse_sender_reports_presence() {
        let store = SessionStore::new(1800, 100);
        let id = store.open(OpenSession::default()).unwrap();
        assert!(!store.has_live_sse_sender(&id).unwrap());
        let (tx, _rx) = mpsc::channel(1);
        store.set_sse_sender(&id, tx, None).unwrap();
        assert!(store.has_live_sse_sender(&id).unwrap());
    }

    #[test]
    fn validate_nonexistent_session() {
        let store = SessionStore::new(1800, 100);
        assert!(store.validate("nonexistent").is_err());
    }

    #[test]
    fn remove_session() {
        let store = SessionStore::new(1800, 100);
        let id = store.open(OpenSession::default()).unwrap();
        assert!(store.end(&id, SessionEnd::ClosedByClient));
        assert!(store.validate(&id).is_err());
    }

    #[test]
    fn max_sessions_cap() {
        let store = SessionStore::new(1800, 2);
        store.open(OpenSession::default()).unwrap();
        store.open(OpenSession::default()).unwrap();
        assert!(store.open(OpenSession::default()).is_err());
    }

    #[test]
    fn open_prunes_expired_sessions_before_enforcing_cap() {
        let store = SessionStore::new(60, 1);
        let id = store.open(OpenSession::default()).unwrap();
        store.backdate_for_tests(&id);
        assert!(store.open(OpenSession::default()).is_ok());
    }

    #[test]
    fn session_count() {
        let store = SessionStore::new(1800, 100);
        assert_eq!(store.session_count(), 0);
        let id = store.open(OpenSession::default()).unwrap();
        assert_eq!(store.session_count(), 1);
        store.end(&id, SessionEnd::ClosedByClient);
        assert_eq!(store.session_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn cleanup_task_keeps_running_across_multiple_expiry_cycles() {
        // The cleanup task must survive its first tick: a panic there is
        // never seen, because nothing awaits its JoinHandle, and idle-session
        // reclamation would stop for good, so a second expiry cycle checks
        // it is still running.
        //
        // `last_activity` is a `std::time::Instant`, which is NOT affected by
        // tokio's paused virtual clock (only `tokio::time::interval` ticks
        // are). Using a 0s timeout means any real wall-clock elapsed time —
        // even the nanoseconds consumed by task scheduling — already counts
        // as expired, so we don't need a real 30s sleep to observe the
        // cleanup task's fixed 30s tick doing its job; `time::advance` alone
        // drives the interval.
        let store = Arc::new(SessionStore::new(0, 100));
        let cancel = CancellationToken::new();
        store.spawn_cleanup_task(cancel.clone());

        store.open(OpenSession::default()).unwrap();
        assert_eq!(store.session_count(), 1);

        // First tick: the interval fires immediately on its first poll, and
        // the session is already expired (0s timeout) by the time it's
        // checked.
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            store.session_count(),
            0,
            "cleanup task should have purged the expired session on its first tick"
        );

        store.open(OpenSession::default()).unwrap();
        assert_eq!(store.session_count(), 1);

        // Second expiry cycle — proves the task is still alive and ticking
        // rather than having silently died on the first pass.
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            store.session_count(),
            0,
            "cleanup task must still be running for a second expiry cycle"
        );

        cancel.cancel();
    }

    #[test]
    fn snapshots_report_client_type() {
        let store = SessionStore::new(1800, 100);
        let id = store
            .open(OpenSession {
                client_type: crate::types::ClientType::Cursor,
                ..Default::default()
            })
            .unwrap();

        let snapshots = store.snapshots();
        assert_eq!(snapshots.len(), 1);

        let snapshot = &snapshots[0];
        assert_eq!(snapshot.session_id, id);
        assert_eq!(snapshot.client_type, crate::types::ClientType::Cursor);
        assert_eq!(snapshot.grant, None);
        assert_eq!(snapshot.timeout_seconds, 1800);
        assert!(snapshot.connected_seconds <= 1);
        assert!(snapshot.idle_seconds <= 1);
    }

    #[test]
    fn a_session_ends_once_its_client_no_longer_has_access() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (tx, mut rx) = mpsc::unbounded_channel();
        let store = store_reporting_to(60, 100, tx);
        let allowed = Arc::new(AtomicBool::new(true));
        let theirs = || {
            let allowed = Arc::clone(&allowed);
            session(Some((
                "client",
                Arc::new(move || allowed.load(Ordering::SeqCst)),
            )))
        };
        let used = store.open(theirs()).unwrap();
        let idle = store.open(theirs()).unwrap();
        let sent_to = store.open(theirs()).unwrap();
        let (stream, mut events) = mpsc::channel(4);
        store.set_sse_sender(&sent_to, stream, None).unwrap();
        let other = store.open(session(None)).unwrap();
        assert!(store.validate(&used).is_ok());

        // Nobody ended these sessions by name. Access went away underneath.
        allowed.store(false, Ordering::SeqCst);
        assert!(store.validate(&used).is_err(), "ended when next used");
        // A message meant for one session alone is held back as well.
        let message = crate::session::SseMessage::from_json_value(serde_json::json!({})).unwrap();
        assert!(!store.send_to_live_session(&sent_to, message));
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));

        store.broadcast(
            crate::session::SseMessage::from_json_value(serde_json::json!({})).unwrap(),
            crate::session::BroadcastKind::ToolList,
        );
        assert_eq!(
            store.session_count(),
            1,
            "the idle one ended at the next send"
        );
        assert!(store.validate(&other).is_ok());
        let mut cleaned: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        cleaned.sort();
        let mut expected = vec![used, idle, sent_to];
        expected.sort();
        assert_eq!(cleaned, expected);
    }

    #[test]
    fn a_message_goes_only_to_the_sessions_allowed_when_it_is_sent() {
        let store = SessionStore::new(60, 100);
        let theirs = store.open(session(Some(("client-abc", always())))).unwrap();
        let shared = store.open(session(None)).unwrap();
        let mut streams = Vec::new();
        for id in [&theirs, &shared] {
            let (stream, events) = mpsc::channel(4);
            store.set_sse_sender(id, stream, None).unwrap();
            streams.push(events);
        }
        let send = |blocked: Option<&str>| {
            store.broadcast_where(
                crate::session::SseMessage::from_json_value(serde_json::json!({})).unwrap(),
                crate::session::BroadcastKind::Logging,
                &|grant| grant != blocked || blocked.is_none(),
            )
        };
        send(None);
        assert!(streams[0].try_recv().is_ok());
        assert!(streams[1].try_recv().is_ok());
        // The rule changed while both streams were open.
        send(Some("client-abc"));
        assert!(streams[0].try_recv().is_err());
        assert!(streams[1].try_recv().is_ok());
    }

    #[test]
    fn a_revoked_session_ends_unreported_and_may_reopen() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let store = store_reporting_to(60, 100, tx);
        let theirs = store.open(session(Some(("client-abc", always())))).unwrap();
        let other = store.open(session(Some(("client-xyz", always())))).unwrap();
        let unowned = store.open(session(None)).unwrap();
        let (stream, mut events) = mpsc::channel(4);
        store.set_sse_sender(&theirs, stream, None).unwrap();
        assert_eq!(store.grant_of(&theirs).as_deref(), Some("client-abc"));
        assert_eq!(store.grant_of(&unowned), None);

        assert_eq!(store.sessions_of("client-abc"), vec![theirs.clone()]);
        assert!(store.end(&theirs, SessionEnd::Revoked));
        assert!(store.validate(&theirs).is_err());
        assert!(store.validate(&other).is_ok());
        assert!(store.validate(&unowned).is_ok());
        assert!(
            events
                .try_recv()
                .is_err_and(|error| matches!(error, mpsc::error::TryRecvError::Disconnected))
        );
        // The caller that revoked it releases it, so the listener hears
        // nothing, and the id is not remembered as closed by its client.
        assert!(rx.try_recv().is_err());
        assert!(reopen(&store, &theirs, Some("client-abc")).unwrap());
    }

    #[test]
    fn a_session_opened_with_a_grant_reports_that_grant() {
        let store = SessionStore::new(1800, 100);
        store.open(session(Some(("client-abc", always())))).unwrap();

        assert_eq!(store.snapshots()[0].grant.as_deref(), Some("client-abc"));
    }

    #[test]
    fn snapshots_filter_expired_sessions() {
        let store = SessionStore::new(60, 100);
        let id = store.open(OpenSession::default()).unwrap();
        store.backdate_for_tests(&id);

        assert!(
            store
                .snapshots()
                .iter()
                .all(|snapshot| snapshot.session_id != id)
        );
        assert_eq!(store.session_count(), 1);
    }

    #[test]
    fn a_session_whose_sign_in_ended_is_not_listed_and_is_swept() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (tx, mut rx) = mpsc::unbounded_channel();
        let store = store_reporting_to(60, 100, tx);
        let allowed = Arc::new(AtomicBool::new(true));
        let check = Arc::clone(&allowed);
        let ended = store
            .open(session(Some((
                "client",
                Arc::new(move || check.load(Ordering::SeqCst)),
            ))))
            .unwrap();
        let kept = store.open(session(None)).unwrap();
        allowed.store(false, Ordering::SeqCst);

        let listed: Vec<String> = store
            .snapshots()
            .into_iter()
            .map(|snapshot| snapshot.session_id)
            .collect();
        assert_eq!(listed, vec![kept.clone()]);

        assert_eq!(store.prune_expired_sessions(), 1);
        assert_eq!(rx.try_recv().ok(), Some(ended));
        assert!(store.validate(&kept).is_ok());
    }

    #[test]
    fn expired_session_fails_validation() {
        let store = SessionStore::new(60, 100);
        let id = store.open(OpenSession::default()).unwrap();
        store.backdate_for_tests(&id);
        assert!(store.validate(&id).is_err());
    }

    #[tokio::test]
    async fn broadcast_prunes_expired_sessions_before_delivery() {
        let store = SessionStore::new(60, 100);
        // Admit the kind, so expiry is the only thing that can stop delivery.
        let id = store.open(session(None)).unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        store.set_sse_sender(&id, tx, None).unwrap();
        store.backdate_for_tests(&id);
        store.broadcast(
            crate::session::SseMessage::from_json_value(serde_json::json!({"type": "test"}))
                .unwrap(),
            crate::session::BroadcastKind::Logging,
        );

        assert!(store.validate(&id).is_err());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn broadcast_skips_full_senders_without_blocking_other_sessions() {
        let store = SessionStore::new(1800, 100);
        // Admit the kind on both, so a full sender is the only obstacle.
        let slow_id = store.open(session(None)).unwrap();
        let fast_id = store.open(session(None)).unwrap();

        let (slow_tx, _slow_rx) = mpsc::channel(1);
        let (fast_tx, mut fast_rx) = mpsc::channel(1);
        store
            .set_sse_sender(&slow_id, slow_tx.clone(), None)
            .unwrap();
        store.set_sse_sender(&fast_id, fast_tx, None).unwrap();
        slow_tx
            .try_send(crate::session::SseEvent {
                id: 999,
                message: crate::session::SseMessage::from_json_value(
                    serde_json::json!({"type": "already-buffered"}),
                )
                .unwrap(),
            })
            .unwrap();

        store.broadcast(
            crate::session::SseMessage::from_json_value(serde_json::json!({"type": "broadcast"}))
                .unwrap(),
            crate::session::BroadcastKind::Logging,
        );

        let received = tokio::time::timeout(Duration::from_secs(1), fast_rx.recv())
            .await
            .expect("fast receiver should not be blocked")
            .expect("fast receiver message present");
        assert_eq!(received.message.to_json_value()["type"], "broadcast");
    }

    #[tokio::test]
    async fn broadcast_skips_sessions_whose_audience_denies_the_kind() {
        let store = SessionStore::new(1800, 100);
        let mut narrow = session(None);
        narrow.caller.broadcast_audience = BroadcastAudience {
            tools: true,
            resources: false,
            prompts: false,
            logging: false,
        };
        let narrow_id = store.open(narrow).unwrap();
        let wide_id = store.open(session(None)).unwrap();
        // Never given an audience.
        let unresolved_id = store.open(OpenSession::default()).unwrap();

        let (narrow_tx, mut narrow_rx) = mpsc::channel(4);
        let (wide_tx, mut wide_rx) = mpsc::channel(4);
        let (unresolved_tx, mut unresolved_rx) = mpsc::channel(4);
        store.set_sse_sender(&narrow_id, narrow_tx, None).unwrap();
        store.set_sse_sender(&wide_id, wide_tx, None).unwrap();
        store
            .set_sse_sender(&unresolved_id, unresolved_tx, None)
            .unwrap();

        store.broadcast(
            crate::session::SseMessage::from_json_value(serde_json::json!({"type": "resources"}))
                .unwrap(),
            crate::session::BroadcastKind::ResourceList,
        );
        store.broadcast(
            crate::session::SseMessage::from_json_value(serde_json::json!({"type": "tools"}))
                .unwrap(),
            crate::session::BroadcastKind::ToolList,
        );
        store.broadcast(
            crate::session::SseMessage::from_json_value(serde_json::json!({"type": "logging"}))
                .unwrap(),
            crate::session::BroadcastKind::Logging,
        );

        // The narrow session never sees the resource notification, and the one
        // it does skip costs it no event id -- its first event is still id 1.
        // Logging is denied it too: a `tools:read` grant says nothing about
        // reading another server's log output.
        let first = narrow_rx.try_recv().expect("tools notification delivered");
        assert_eq!(first.message.to_json_value()["type"], "tools");
        assert_eq!(first.id, 1);
        assert!(narrow_rx.try_recv().is_err());

        // An explicitly unrestricted session receives every kind.
        for expected in ["resources", "tools", "logging"] {
            let event = wide_rx
                .try_recv()
                .expect("unrestricted audience delivers all");
            assert_eq!(event.message.to_json_value()["type"], expected);
        }

        // A session whose audience has not been resolved yet receives nothing
        // at all -- logging included, now that no kind bypasses the audience.
        // Nothing is queued for later replay either.
        assert!(
            unresolved_rx.try_recv().is_err(),
            "an unresolved audience must not receive any broadcast"
        );
    }

    #[tokio::test]
    async fn targeted_message_is_requeued_when_sender_is_full() {
        let store = SessionStore::new(1800, 100);
        let id = store.open(OpenSession::default()).unwrap();

        let (tx, _rx) = mpsc::channel(1);
        store.set_sse_sender(&id, tx.clone(), None).unwrap();
        tx.try_send(crate::session::SseEvent {
            id: 999,
            message: crate::session::SseMessage::from_json_value(
                serde_json::json!({"type": "already-buffered"}),
            )
            .unwrap(),
        })
        .unwrap();

        store.send_to_live_session(
            &id,
            crate::session::SseMessage::from_json_value(serde_json::json!({"type": "requeued"}))
                .unwrap(),
        );

        let (new_tx, mut new_rx) = mpsc::channel(1);
        store.set_sse_sender(&id, new_tx, None).unwrap();

        let received = tokio::time::timeout(Duration::from_secs(1), new_rx.recv())
            .await
            .expect("requeued message should be delivered")
            .expect("requeued message present");
        assert_eq!(received.message.to_json_value()["type"], "requeued");
    }

    #[tokio::test]
    async fn closed_sender_is_cleared_when_no_reconnect_races_in() {
        // Baseline: preserves the pre-fix behavior when nothing installs a new
        // sender in the window between clear detection and clearing.
        let store = SessionStore::new(1800, 100);
        let id = store.open(OpenSession::default()).unwrap();

        let (tx_a, rx_a) = mpsc::channel(1);
        store.set_sse_sender(&id, tx_a.clone(), None).unwrap();
        drop(rx_a);

        store.send_to_live_session(
            &id,
            crate::session::SseMessage::from_json_value(serde_json::json!({"type": "closed"}))
                .unwrap(),
        );

        assert!(!store.has_live_sse_sender(&id).unwrap());
    }

    #[tokio::test]
    async fn racing_reconnect_sender_is_not_clobbered_by_stale_clear() {
        // Reproduces the fix directly: `clear_sender_if_matching` is the exact
        // second-phase decision `send_to_live_session` makes after releasing and
        // re-acquiring the session guard. Here we drive it with a failed sender
        // (A) while the entry's live sender has already moved on to a
        // reconnected sender (B) -- simulating a client reconnect racing into
        // the window between phase 1 (detecting A failed) and phase 2 (clearing
        // it). B must survive and receive the event that failed to reach A.
        let store = SessionStore::new(1800, 100);
        let id = store.open(OpenSession::default()).unwrap();

        // Install A and make it fail (closed receiver), as phase 1 of
        // try_send_to_session would observe.
        let (tx_a, rx_a) = mpsc::channel(1);
        store.set_sse_sender(&id, tx_a.clone(), None).unwrap();
        drop(rx_a);

        // A reconnecting client installs a fresh, live sender B before phase 2 runs.
        let (tx_b, mut rx_b) = mpsc::channel(4);
        store.set_sse_sender(&id, tx_b, None).unwrap();
        assert!(store.has_live_sse_sender(&id).unwrap());

        // Now run phase 2 directly with the stale failed sender A.
        let event = crate::session::SseEvent {
            id: 1,
            message: crate::session::SseMessage::from_json_value(
                serde_json::json!({"type": "raced"}),
            )
            .unwrap(),
        };
        store.clear_sender_if_matching(&id, Some(&tx_a), Some(event));

        // B must still be installed -- it was never the sender that failed.
        assert!(store.has_live_sse_sender(&id).unwrap());

        // And it should have received the event live rather than only queuing it.
        let received = tokio::time::timeout(Duration::from_secs(1), rx_b.recv())
            .await
            .expect("live sender should receive the raced event")
            .expect("event present");
        assert_eq!(received.message.to_json_value()["type"], "raced");
    }

    #[tokio::test]
    async fn reconnect_replays_events_after_last_event_id() {
        let store = SessionStore::new(1800, 100);
        let id = store.open(OpenSession::default()).unwrap();

        let (first_tx, mut first_rx) = mpsc::channel(8);
        store.set_sse_sender(&id, first_tx, None).unwrap();
        store.send_to_live_session(
            &id,
            crate::session::SseMessage::from_json_value(serde_json::json!({"seq": 1})).unwrap(),
        );
        store.send_to_live_session(
            &id,
            crate::session::SseMessage::from_json_value(serde_json::json!({"seq": 2})).unwrap(),
        );

        let first = first_rx.recv().await.expect("first event");
        let second = first_rx.recv().await.expect("second event");
        assert_eq!(first.id, 1);
        assert_eq!(second.id, 2);

        let (reconnect_tx, mut reconnect_rx) = mpsc::channel(8);
        store
            .set_sse_sender(&id, reconnect_tx, Some(first.id))
            .unwrap();

        let replayed = reconnect_rx.recv().await.expect("replayed event");
        assert_eq!(replayed.id, second.id);
        assert_eq!(replayed.message.to_json_value()["seq"], 2);
        assert!(reconnect_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn reconnect_without_last_event_id_drains_pending_only() {
        let store = SessionStore::new(1800, 100);
        let id = store.open(OpenSession::default()).unwrap();

        store.send_to_live_session(
            &id,
            crate::session::SseMessage::from_json_value(serde_json::json!({"seq": 1})).unwrap(),
        );

        let (tx, mut rx) = mpsc::channel(8);
        store.set_sse_sender(&id, tx, None).unwrap();

        let pending = rx.recv().await.expect("pending event");
        assert_eq!(pending.id, 1);
        assert_eq!(pending.message.to_json_value()["seq"], 1);
    }

    #[tokio::test]
    async fn reverse_request_replay_events_are_removed_by_key() {
        let store = SessionStore::new(1800, 100);
        let id = store.open(OpenSession::default()).unwrap();

        store.send_to_live_session(
            &id,
            crate::session::SseMessage::from_json_value_with_replay_key(
                serde_json::json!({"jsonrpc": "2.0", "id": 7, "method": "roots/list"}),
                crate::session::SseReplayKey::ReverseRequest(7),
            )
            .unwrap(),
        );
        store.remove_replay_events_by_key(&id, &crate::session::SseReplayKey::ReverseRequest(7));

        let (tx, mut rx) = mpsc::channel(8);
        store.set_sse_sender(&id, tx, Some(0)).unwrap();

        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn replay_send_failure_preserves_tail() {
        // A `try_send` failure partway through the drain keeps every event
        // not yet sent, not only the one that failed.
        let store = SessionStore::new(1800, 100);
        let id = store.open(OpenSession::default()).unwrap();

        for seq in 1..=5u64 {
            store.send_to_live_session(
                &id,
                crate::session::SseMessage::from_json_value(serde_json::json!({"seq": seq}))
                    .unwrap(),
            );
        }

        // Capacity 2, receiver never polled: the first two `try_send` calls
        // fill the buffer and succeed; the third fails with `Full`,
        // deterministically exercising the mid-drain failure path.
        let (tx, _rx) = mpsc::channel(2);
        store.set_sse_sender(&id, tx, None).unwrap();

        let remaining: Vec<u64> = store
            .sessions
            .get(&id)
            .unwrap()
            .pending_notifications
            .iter()
            .map(|event| event.id)
            .collect();
        assert_eq!(
            remaining,
            vec![3, 4, 5],
            "the untried tail must survive a mid-drain send failure, in order"
        );
        assert!(
            !store.has_live_sse_sender(&id).unwrap(),
            "the failed sender must still be cleared"
        );
    }

    // There is no test of an enqueue during replay: `send_replay_events` is
    // always invoked
    // while the caller (`set_sse_sender`) holds the session's `DashMap`
    // `RefMut` for the entire synchronous call (no `.await` inside), and
    // `DashMap::get_mut` takes an exclusive lock on the shard for the guard's
    // lifetime. No other call can reach `pending_notifications` for this
    // session while the drain-and-send loop runs, so "concurrent enqueue
    // during drain" is not reachable to simulate. Plain re-append (via
    // `requeue_front`) is therefore order-preserving by construction.

    #[tokio::test]
    async fn enqueue_recheck_flushes_to_new_sender() {
        // Reproduces the fix directly: `enqueue_or_deliver_racy` is the exact
        // second-phase decision `send_to_live_session` makes after releasing
        // and re-acquiring the session guard when phase 1 found no sender.
        // Here a live sender is installed AFTER the point where phase 1 would
        // have observed `None`, simulating a client reconnect racing into the
        // window between phase 1 and phase 2. The racing event must reach
        // the new sender live rather than being stranded in the pending
        // queue until the next reconnect.
        let store = SessionStore::new(1800, 100);
        let id = store.open(OpenSession::default()).unwrap();

        // No sender yet -- this is what phase 1 of `send_to_live_session`
        // would have seen.
        assert!(!store.has_live_sse_sender(&id).unwrap());

        // A reconnecting client installs a live sender before phase 2 runs.
        let (tx, mut rx) = mpsc::channel(4);
        store.set_sse_sender(&id, tx, None).unwrap();
        assert!(store.has_live_sse_sender(&id).unwrap());

        // Now run phase 2 directly with the event phase 1 would have queued.
        let event = crate::session::SseEvent {
            id: 1,
            message: crate::session::SseMessage::from_json_value(
                serde_json::json!({"type": "raced"}),
            )
            .unwrap(),
        };
        let delivered = store.enqueue_or_deliver_racy(&id, event);

        assert!(
            delivered,
            "the racing event should be delivered live, not queued"
        );
        let received = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("live sender should receive the raced event")
            .expect("event present");
        assert_eq!(received.message.to_json_value()["type"], "raced");

        // It must not also be stranded in the pending queue.
        assert!(
            store
                .sessions
                .get(&id)
                .unwrap()
                .pending_notifications
                .is_empty()
        );
    }

    #[tokio::test]
    async fn replay_empty_queue_is_noop() {
        let store = SessionStore::new(1800, 100);
        let id = store.open(OpenSession::default()).unwrap();

        let (tx, mut rx) = mpsc::channel(4);
        store.set_sse_sender(&id, tx, None).unwrap();

        assert!(rx.try_recv().is_err(), "no events should have been sent");
        assert!(
            store.has_live_sse_sender(&id).unwrap(),
            "an empty replay must not clear the sender"
        );
    }
}
