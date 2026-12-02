//! Internal committed state changes. Notifications wake readers; durable scoped rows are authoritative.
use super::{DatabaseError, Store, dispatch::DispatchLease};
use ironloom_core::{
    ActorId, AssignmentId, ConversationId, Counter, DeviceId, HostId, InstallationId, NodeId,
    OperatorId, ProjectId,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{
    Postgres, Row, Transaction,
    postgres::{PgListener, PgPoolOptions},
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{
    sync::{Mutex, broadcast},
    task::JoinHandle,
};

const CHANNEL: &str = "ironloom_state_changes";
const CONVERSATION_CHANNEL: &str = "ironloom_conversation_events";
const LISTENER_NAME: &str = "ironloom-state-events";
const FANOUT_CAPACITY: usize = 64;
/// Maximum durable page size; subscription replay uses the same bound.
pub const CHANGE_PAGE_LIMIT: u32 = 100;

/// Exact internal aggregate identity; never a client subscription or authorization grant.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "id",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ChangeScope {
    /// One original assignment.
    Assignment(AssignmentId),
    /// One enrolled service node.
    Node(NodeId),
    /// One existing project.
    Project(ProjectId),
    /// One operator's identity/configuration changes.
    Operator(OperatorId),
    /// Installation-wide configuration owned by its existing authority.
    Installation(InstallationId),
    /// One canonical physical resource pool, not a node or alias view.
    ResourcePool(DeviceId),
    /// One installation-bound physical host observer, never a node alias.
    ResourceObserver(HostId),
    /// One original download/inventory identity.
    Download(ActorId),
}
impl ChangeScope {
    fn key(&self) -> Result<String, DatabaseError> {
        serde_json::to_string(self).map_err(|_| DatabaseError::Corrupt)
    }
}
/// Existing dispatch identity and database deadline, without the job's private body.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimDeadline {
    /// Original assignment.
    pub assignment_id: AssignmentId,
    /// Original project.
    pub project_id: ProjectId,
    /// Original workspace-owning node.
    pub node_id: NodeId,
    /// Exact original service instance.
    pub instance: ActorId,
    /// Original monotonic dispatch fence.
    pub fence: Counter,
    /// New database-owned deadline; expiry never proves physical quiescence.
    pub expires_at_ms: Counter,
}
impl From<&DispatchLease> for ClaimDeadline {
    fn from(claim: &DispatchLease) -> Self {
        Self {
            assignment_id: claim.assignment_id.clone(),
            project_id: claim.project_id.clone(),
            node_id: claim.node_id.clone(),
            instance: claim.instance.clone(),
            fence: claim.fence,
            expires_at_ms: claim.expires_at_ms,
        }
    }
}
/// Exact lease transition for deadline scheduling, never a generic component status trigger.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseTransition {
    /// Schedule the initial exact database deadline of a newly acquired claim.
    Claimed,
    /// Schedule the exact new deadline from this renewal.
    Renewed,
    /// The original claim was explicitly released.
    Released,
    /// The exact original fence reached its deadline; effects still require reconciliation.
    Expired,
}
/// Nonsecret internal change metadata; owning state remains the source of truth.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    /// State in this exact aggregate changed; read it only at the actual event/action boundary.
    StateChanged {},
    /// One original authorization-outbox operation changed; contains no relationship payload.
    GrantIntentChanged {
        /// Existing immutable original operation, never permission to resend admitted work.
        operation: ActorId,
    },
    /// Exact readonly observer owner deadline; renewals do not invalidate configuration.
    ResourceObserverLease {
        /// Original nonsecret observer binding and current database deadline.
        claim: super::resource_observers::ObserverDeadline,
        /// Existing lease transition semantics.
        transition: LeaseTransition,
    },
    /// Deliver the exact deadline to expiry scheduling without a renewal-driven status query.
    LeaseChanged {
        /// Existing original dispatch identity and deadline.
        claim: ClaimDeadline,
        /// Exact transition recorded by the owning state writer.
        transition: LeaseTransition,
    },
}
/// A change supplied by an owning transaction, appended once near commit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangeInput {
    /// Exact affected scope.
    pub scope: ChangeScope,
    /// Nonsecret change metadata.
    pub change: Change,
}
impl ChangeInput {
    fn validate(&self) -> Result<(), DatabaseError> {
        if matches!(self.change, Change::GrantIntentChanged { .. })
            && !matches!(self.scope, ChangeScope::Installation(_))
        {
            return Err(DatabaseError::Conflict);
        }
        if let Change::LeaseChanged { claim, .. } = &self.change
            && (self.scope != ChangeScope::Assignment(claim.assignment_id.clone())
                || claim.fence.get() == 0
                || claim.expires_at_ms.get() == 0)
        {
            return Err(DatabaseError::Conflict);
        }
        if let Change::ResourceObserverLease { claim, .. } = &self.change {
            claim.validate()?;
            if self.scope != ChangeScope::ResourceObserver(claim.host_id.clone()) {
                return Err(DatabaseError::Conflict);
            }
        }
        Ok(())
    }
}
/// Cursor meaningful only within its exact aggregate; zero starts before the first change.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangeCursor {
    /// Exact aggregate, never interchangeable with another scope's sequence.
    pub scope: ChangeScope,
    /// Last delivered committed sequence.
    pub sequence: u64,
}
/// One replayable committed change, without a conversation payload or job body.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StateChange {
    /// Exact scoped committed cursor.
    pub cursor: ChangeCursor,
    /// Owning transaction's change metadata.
    pub change: Change,
}
/// Explicit replay boundary for a shared-listener reconnect or a lagged local receiver.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChangeDelivery {
    /// An actual committed change.
    Change(StateChange),
    /// The next call resumes durable replay after this last delivered cursor.
    ResyncRequired(ChangeCursor),
}
#[derive(Clone)]
enum Wake {
    Scope(String),
    Conversation(String),
    Resync,
    Unavailable,
}
/// One listener shared by all clones of an existing store.
pub(super) type SharedPump = Arc<Mutex<Option<Arc<Pump>>>>;
/// The listener task, its terminal state, and its dedicated connection pool.
pub(super) struct Pump {
    sender: broadcast::Sender<Wake>,
    task: JoinHandle<()>,
    alive: Arc<AtomicBool>,
    listener_pool: sqlx::PgPool,
}
impl Pump {
    fn receiver(&self) -> Result<broadcast::Receiver<Wake>, DatabaseError> {
        let receiver = self.sender.subscribe();
        // Register first: terminal failure is either observed here or delivered to this receiver.
        if !self.alive.load(Ordering::Acquire) {
            return Err(DatabaseError::Unavailable);
        }
        Ok(receiver)
    }
}

/// Releases the existing listener even when live subscriptions retain its handle.
pub(super) async fn close(shared: &SharedPump) {
    let mut shared = shared.lock().await;
    if let Some(pump) = shared.take() {
        pump.alive.store(false, Ordering::Release);
        let _ = pump.sender.send(Wake::Unavailable);
        // PgListener observes this pool close and returns its owned connection before completion.
        pump.listener_pool.close().await;
    }
}

impl Drop for Pump {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Bounded local subscription backed by the shared listener and durable replay.
/// This is internal storage access; callers must authorize every exposed projection/action.
pub struct ChangeSubscription {
    store: Store,
    _pump: Arc<Pump>,
    receiver: broadcast::Receiver<Wake>,
    cursor: ChangeCursor,
    key: String,
    pending: VecDeque<StateChange>,
    replay: bool,
}
impl ChangeSubscription {
    /// Returns the last delivered cursor. Cancellation never advances it past an undelivered row.
    pub fn cursor(&self) -> &ChangeCursor {
        &self.cursor
    }
    /// After a failed owning snapshot/replay, awaits a real matching scope, reconnect or lag wake
    /// before another finite read. Uses the already-registered receiver, so a wake that arrived
    /// before this call remains queued. Performs no SQL and preserves pending rows and cursor.
    /// A terminal pump/pool failure stays unavailable; this never starts another monitor.
    pub async fn wait_for_wake(&mut self) -> Result<(), DatabaseError> {
        loop {
            if self.store.pool.is_closed() || !self._pump.alive.load(Ordering::Acquire) {
                return Err(DatabaseError::Unavailable);
            }
            match self.receiver.recv().await {
                Ok(Wake::Scope(key)) if key == self.key => {
                    self.replay = true;
                    return Ok(());
                }
                Ok(Wake::Resync) | Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.replay = true;
                    return Ok(());
                }
                Ok(Wake::Scope(_) | Wake::Conversation(_)) => {}
                Ok(Wake::Unavailable) | Err(broadcast::error::RecvError::Closed) => {
                    return Err(DatabaseError::Unavailable);
                }
            }
        }
    }
    /// Replays committed rows, then awaits pushed hints. No timer or periodic status query exists.
    /// Lag/reconnect is explicit; the following call catches up from the last delivered cursor.
    pub async fn next(&mut self) -> Result<ChangeDelivery, DatabaseError> {
        loop {
            if self.store.pool.is_closed() || !self._pump.alive.load(Ordering::Acquire) {
                return Err(DatabaseError::Unavailable);
            }
            if let Some(change) = self.pending.pop_front() {
                self.cursor = change.cursor.clone();
                return Ok(ChangeDelivery::Change(change));
            }
            if self.replay {
                self.pending = self
                    .store
                    .changes(&self.cursor, CHANGE_PAGE_LIMIT)
                    .await?
                    .into();
                if !self.pending.is_empty() {
                    continue;
                }
                self.replay = false;
            }
            match self.receiver.recv().await {
                Ok(Wake::Scope(key)) if key == self.key => self.replay = true,
                Ok(Wake::Scope(_) | Wake::Conversation(_)) => {}
                Ok(Wake::Resync) | Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.replay = true;
                    return Ok(ChangeDelivery::ResyncRequired(self.cursor.clone()));
                }
                Ok(Wake::Unavailable) | Err(broadcast::error::RecvError::Closed) => {
                    return Err(DatabaseError::Unavailable);
                }
            }
        }
    }
}
impl Store {
    /// Reads a bounded durable page after this exact scoped cursor. Current authorization belongs
    /// to the service projection; the internal feed grants no access to aggregate data.
    pub async fn changes(
        &self,
        cursor: &ChangeCursor,
        limit: u32,
    ) -> Result<Vec<StateChange>, DatabaseError> {
        if limit == 0 || limit > CHANGE_PAGE_LIMIT {
            return Err(DatabaseError::Conflict);
        }
        let key = cursor.scope.key()?;
        // One statement watermark validates the cursor and selects its page consistently.
        let rows = sqlx::query("SELECT h.sequence::text AS head,c.sequence::text AS sequence,c.change FROM (SELECT COALESCE((SELECT sequence FROM ironloom.change_heads WHERE scope=$1),0) AS sequence) h LEFT JOIN LATERAL (SELECT sequence,change FROM ironloom.state_changes WHERE scope=$1 AND sequence>$2::text::numeric ORDER BY sequence LIMIT $3) c ON true")
            .bind(&key).bind(cursor.sequence.to_string()).bind(i64::from(limit)).fetch_all(&self.pool).await?;
        let mut changes = Vec::new();
        for row in rows {
            let head: u64 = row
                .get::<String, _>("head")
                .parse()
                .map_err(|_| DatabaseError::Corrupt)?;
            if cursor.sequence > head {
                return Err(DatabaseError::Conflict);
            }
            let Some(sequence) = row.get::<Option<String>, _>("sequence") else {
                continue;
            };
            let sequence = sequence.parse().map_err(|_| DatabaseError::Corrupt)?;
            let change: Change =
                serde_json::from_value(row.get("change")).map_err(|_| DatabaseError::Corrupt)?;
            ChangeInput {
                scope: cursor.scope.clone(),
                change: change.clone(),
            }
            .validate()
            .map_err(|_| DatabaseError::Corrupt)?;
            changes.push(StateChange {
                cursor: ChangeCursor {
                    scope: cursor.scope.clone(),
                    sequence,
                },
                change,
            });
        }
        Ok(changes)
    }
    /// Reads a record and its scope head at one statement snapshot. This coalesces current state
    /// to the returned watermark; it never presents that body as historical event payload.
    /// The service must authorize the resulting typed projection before exposing it.
    pub async fn get_with_change_cursor(
        &self,
        kind: &str,
        id: &ActorId,
        scope: &ChangeScope,
    ) -> Result<(Option<super::Record>, ChangeCursor), DatabaseError> {
        let row = sqlx::query("SELECT h.sequence::text AS head,r.revision::text,r.project_id,r.assignment_id,r.body FROM (SELECT COALESCE((SELECT sequence FROM ironloom.change_heads WHERE scope=$1),0) AS sequence) h LEFT JOIN ironloom.records r ON r.kind=$2 AND r.record_id=$3")
            .bind(scope.key()?).bind(kind).bind(id.as_str()).fetch_one(&self.pool).await?;
        let sequence = row
            .get::<String, _>("head")
            .parse()
            .map_err(|_| DatabaseError::Corrupt)?;
        let record = if row.get::<Option<String>, _>("revision").is_some() {
            Some(super::record(row)?)
        } else {
            None
        };
        Ok((
            record,
            ChangeCursor {
                scope: scope.clone(),
                sequence,
            },
        ))
    }
    /// Reads the complete assignment record list and scope head in one SQL snapshot.
    /// The service bounds its transport and validates payload ownership/current access.
    pub async fn assignment_records_with_change_cursor(
        &self,
        kind: &str,
        assignment: &AssignmentId,
    ) -> Result<(Vec<super::Record>, ChangeCursor), DatabaseError> {
        let scope = ChangeScope::Assignment(assignment.clone());
        let rows = sqlx::query("SELECT h.sequence::text AS head,r.revision::text,r.project_id,r.assignment_id,r.body FROM (SELECT COALESCE((SELECT sequence FROM ironloom.change_heads WHERE scope=$1),0) AS sequence) h LEFT JOIN LATERAL (SELECT revision,project_id,assignment_id,body FROM ironloom.records WHERE kind=$2 AND assignment_id=$3 ORDER BY record_id COLLATE \"C\") r ON TRUE")
            .bind(scope.key()?).bind(kind).bind(assignment.as_str()).fetch_all(&self.pool).await?;
        let sequence = rows
            .first()
            .ok_or(DatabaseError::Corrupt)?
            .get::<String, _>("head")
            .parse()
            .map_err(|_| DatabaseError::Corrupt)?;
        let mut records = Vec::new();
        for row in rows {
            if row.get::<Option<String>, _>("revision").is_some() {
                records.push(super::record(row)?);
            }
        }
        Ok((records, ChangeCursor { scope, sequence }))
    }
    /// Registers local receipt after LISTEN is active and before the caller takes a snapshot/replays.
    /// All clones/subscribers share one dedicated listener derived from the existing database config.
    pub async fn subscribe_changes(
        &self,
        cursor: ChangeCursor,
    ) -> Result<ChangeSubscription, DatabaseError> {
        let pump = self.listener().await?;
        let receiver = pump.receiver()?;
        Ok(ChangeSubscription {
            store: self.clone(),
            _pump: pump,
            receiver,
            key: hint(&cursor.scope.key()?),
            cursor,
            pending: VecDeque::new(),
            replay: true,
        })
    }
    /// Registers before capturing the scoped head for current-state invalidation, not historical
    /// payload replay. The caller takes its authorized state snapshot only AFTER this returns.
    pub async fn subscribe_current_changes(
        &self,
        scope: ChangeScope,
    ) -> Result<ChangeSubscription, DatabaseError> {
        let key = scope.key()?;
        let mut subscription = self
            .subscribe_changes(ChangeCursor { scope, sequence: 0 })
            .await?;
        let sequence: String = sqlx::query_scalar(
            "SELECT COALESCE((SELECT sequence FROM ironloom.change_heads WHERE scope=$1),0)::text",
        )
        .bind(key)
        .fetch_one(&self.pool)
        .await?;
        subscription.cursor.sequence = sequence.parse().map_err(|_| DatabaseError::Corrupt)?;
        Ok(subscription)
    }
    async fn listener(&self) -> Result<Arc<Pump>, DatabaseError> {
        let mut shared = self.change_pump.lock().await;
        if self.pool.is_closed() {
            return Err(DatabaseError::Unavailable);
        }
        if shared
            .as_ref()
            .is_none_or(|pump| !pump.alive.load(Ordering::Acquire))
        {
            let options = self
                .pool
                .connect_options()
                .as_ref()
                .clone()
                .application_name(LISTENER_NAME);
            let dedicated = PgPoolOptions::new()
                .max_connections(1)
                .max_lifetime(None)
                .idle_timeout(None)
                .connect_with(options)
                .await?;
            let mut listener = PgListener::connect_with(&dedicated).await?;
            listener.listen_all([CHANNEL, CONVERSATION_CHANNEL]).await?;
            let (sender, _) = broadcast::channel(FANOUT_CAPACITY);
            let output = sender.clone();
            let alive = Arc::new(AtomicBool::new(true));
            let running = alive.clone();
            let cleanup = dedicated.clone();
            let task = tokio::spawn(async move {
                loop {
                    let wake = match listener.try_recv().await {
                        Ok(Some(notification))
                            if notification.channel() == CONVERSATION_CHANNEL =>
                        {
                            Wake::Conversation(notification.payload().to_owned())
                        }
                        Ok(Some(notification)) => Wake::Scope(notification.payload().to_owned()),
                        Ok(None) => Wake::Resync,
                        Err(_) => {
                            running.store(false, Ordering::Release);
                            let _ = output.send(Wake::Unavailable);
                            break;
                        }
                    };
                    let _ = output.send(wake);
                }
                drop(listener);
                cleanup.close().await;
            });
            *shared = Some(Arc::new(Pump {
                sender,
                task,
                alive,
                listener_pool: dedicated,
            }));
        }
        Ok(shared.as_ref().ok_or(DatabaseError::Unavailable)?.clone())
    }
    /// Registers on the shared listener before a service snapshots/replays the existing event log.
    /// This is an internal wake signal, not a public payload or a second conversation log.
    pub async fn subscribe_conversation(
        &self,
        conversation: &ConversationId,
    ) -> Result<ConversationSubscription, DatabaseError> {
        let pump = self.listener().await?;
        let receiver = pump.receiver()?;
        Ok(ConversationSubscription {
            store: self.clone(),
            pump,
            receiver,
            key: hint(conversation.as_str()),
        })
    }
}
/// Internal notification for replay of the existing conversation log and its existing cursor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConversationSignal {
    /// A committed event may be replayed from the caller's existing cursor.
    Changed,
    /// Reconnect/local lag requires bounded durable catch-up or explicit transport resync.
    ResyncRequired,
}
/// Bounded local wake receiver; all subscriptions share the Store's one listener.
pub struct ConversationSubscription {
    store: Store,
    pump: Arc<Pump>,
    receiver: broadcast::Receiver<Wake>,
    key: String,
}
impl ConversationSubscription {
    /// Awaits a committed-event hint or explicit reconnect/lag without querying status repeatedly.
    pub async fn next(&mut self) -> Result<ConversationSignal, DatabaseError> {
        loop {
            if self.store.pool.is_closed() || !self.pump.alive.load(Ordering::Acquire) {
                return Err(DatabaseError::Unavailable);
            }
            match self.receiver.recv().await {
                Ok(Wake::Conversation(key)) if key == self.key => {
                    return Ok(ConversationSignal::Changed);
                }
                Ok(Wake::Conversation(_) | Wake::Scope(_)) => {}
                Ok(Wake::Resync) | Err(broadcast::error::RecvError::Lagged(_)) => {
                    return Ok(ConversationSignal::ResyncRequired);
                }
                Ok(Wake::Unavailable) | Err(broadcast::error::RecvError::Closed) => {
                    return Err(DatabaseError::Unavailable);
                }
            }
        }
    }
}
pub(super) async fn notify_conversation(
    tx: &mut Transaction<'_, Postgres>,
    conversation: &ConversationId,
) -> Result<(), DatabaseError> {
    sqlx::query("SELECT pg_notify($1,$2)")
        .bind(CONVERSATION_CHANNEL)
        .bind(hint(conversation.as_str()))
        .execute(&mut **tx)
        .await?;
    Ok(())
}
fn hint(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

/// Appends sorted scope changes in the caller's owning transaction immediately before commit.
pub(super) async fn append(
    tx: &mut Transaction<'_, Postgres>,
    changes: &[ChangeInput],
) -> Result<(), DatabaseError> {
    let mut scopes: BTreeMap<String, Vec<&Change>> = BTreeMap::new();
    for input in changes {
        input.validate()?;
        scopes
            .entry(input.scope.key()?)
            .or_default()
            .push(&input.change);
    }
    // Acquire every scope in canonical order before allocating any sequence. No global commit cursor.
    for key in scopes.keys() {
        sqlx::query("INSERT INTO ironloom.change_heads(scope) VALUES($1) ON CONFLICT DO NOTHING")
            .bind(key)
            .execute(&mut **tx)
            .await?;
        sqlx::query("SELECT sequence FROM ironloom.change_heads WHERE scope=$1 FOR UPDATE")
            .bind(key)
            .fetch_one(&mut **tx)
            .await?;
    }
    for (key, values) in scopes {
        for change in values {
            let sequence: String = sqlx::query_scalar("UPDATE ironloom.change_heads SET sequence=sequence+1 WHERE scope=$1 AND sequence<18446744073709551615 RETURNING sequence::text").bind(&key).fetch_optional(&mut **tx).await?.ok_or(DatabaseError::Conflict)?;
            let body = serde_json::to_value(change).map_err(|_| DatabaseError::Corrupt)?;
            sqlx::query("INSERT INTO ironloom.state_changes(scope,sequence,change) VALUES($1,$2::text::numeric,$3)").bind(&key).bind(sequence).bind(body).execute(&mut **tx).await?;
        }
        sqlx::query("SELECT pg_notify($1,$2)")
            .bind(CHANNEL)
            .bind(hint(&key))
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sqlx::ConnectOptions;
    use std::{str::FromStr, time::Duration};

    #[test]
    fn scoped_keys_and_lease_metadata_preserve_identity_without_private_body() {
        let claim = DispatchLease {
            assignment_id: AssignmentId::new("assignment").unwrap(),
            project_id: ProjectId::new("project").unwrap(),
            node_id: NodeId::new("node").unwrap(),
            instance: ActorId::new("instance").unwrap(),
            fence: Counter::new(3),
            expires_at_ms: Counter::new(1234),
            body: json!({"private":"not event metadata"}),
        };
        let change = Change::LeaseChanged {
            claim: ClaimDeadline::from(&claim),
            transition: LeaseTransition::Renewed,
        };
        let encoded = serde_json::to_value(&change).unwrap();
        assert!(encoded["claim"].get("body").is_none());
        assert_eq!(encoded["claim"]["assignment_id"], "assignment");
        let input = ChangeInput {
            scope: ChangeScope::Assignment(claim.assignment_id),
            change,
        };
        input.validate().unwrap();
        assert!(
            ChangeInput {
                scope: ChangeScope::Download(ActorId::new("assignment").unwrap()),
                change: input.change
            }
            .validate()
            .is_err()
        );
        assert_ne!(
            ChangeScope::Operator(OperatorId::new("same").unwrap())
                .key()
                .unwrap(),
            ChangeScope::Download(ActorId::new("same").unwrap())
                .key()
                .unwrap()
        );
        assert!(
            serde_json::from_value::<Change>(json!({"kind":"state_changed","private":"extra"}))
                .is_err()
        );
    }

    #[test]
    fn observer_fact_decode_keeps_exact_host_and_rejects_invalid_owner_metadata() {
        let value = json!({"kind":"resource_observer_lease","claim":{"installation_id":"installation","host_id":"host","binding":{"node_id":"node","instance":"instance","configuration":"selected","target":{"kind":"mapped","pools":["pool-a","pool-b"]}},"fence":"1","expires_at_ms":"1000"},"transition":"renewed"});
        let change: Change = serde_json::from_value(value.clone()).unwrap();
        let scope = ChangeScope::ResourceObserver(HostId::new("host").unwrap());
        ChangeInput {
            scope: scope.clone(),
            change: change.clone(),
        }
        .validate()
        .unwrap();
        assert!(
            ChangeInput {
                scope: ChangeScope::ResourceObserver(HostId::new("alias").unwrap()),
                change
            }
            .validate()
            .is_err()
        );
        for field in [
            "fence",
            "expiry",
            "empty",
            "duplicate",
            "unsorted",
            "unknown",
        ] {
            let mut invalid = value.clone();
            match field {
                "fence" => invalid["claim"]["fence"] = json!("0"),
                "expiry" => invalid["claim"]["expires_at_ms"] = json!("0"),
                "empty" => invalid["claim"]["binding"]["target"]["pools"] = json!([]),
                "duplicate" => {
                    invalid["claim"]["binding"]["target"]["pools"] = json!(["pool-a", "pool-a"])
                }
                "unsorted" => {
                    invalid["claim"]["binding"]["target"]["pools"] = json!(["pool-b", "pool-a"])
                }
                "unknown" => invalid["claim"]["private"] = json!("not accepted"),
                _ => unreachable!(),
            }
            assert!(
                serde_json::from_value::<Change>(invalid).map_or(true, |change| ChangeInput {
                    scope: scope.clone(),
                    change
                }
                .validate()
                .is_err()),
                "{field} must fail the existing decoded fact validation"
            );
        }
    }

    #[tokio::test]
    async fn terminal_failure_is_observed_before_or_after_receiver_registration() {
        let (sender, _) = broadcast::channel(FANOUT_CAPACITY);
        let pump = Pump {
            sender,
            task: tokio::spawn(std::future::pending()),
            alive: Arc::new(AtomicBool::new(true)),
            listener_pool: PgPoolOptions::new()
                .connect_lazy("postgres://localhost/unused-fixture")
                .unwrap(),
        };
        let mut registered = pump.receiver().unwrap();
        pump.alive.store(false, Ordering::Release);
        assert!(pump.sender.send(Wake::Unavailable).is_ok());
        assert!(
            matches!(registered.recv().await.unwrap(), Wake::Unavailable),
            "failure after registration is pushed"
        );
        assert!(
            matches!(pump.receiver(), Err(DatabaseError::Unavailable)),
            "failure before registration is explicitly rejected, not parked on a retained sender"
        );
        pump.listener_pool.close().await;
    }

    #[tokio::test]
    async fn recovery_wait_retains_queued_wake_cursor_and_pending_rows_without_sql() {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused-fixture")
            .unwrap();
        let store = Store::from_pool(pool.clone());
        let (sender, _) = broadcast::channel(FANOUT_CAPACITY);
        let pump = Arc::new(Pump {
            sender,
            task: tokio::spawn(std::future::pending()),
            alive: Arc::new(AtomicBool::new(true)),
            listener_pool: pool.clone(),
        });
        let scope = ChangeScope::Installation(InstallationId::new("installation").unwrap());
        let cursor = ChangeCursor {
            scope: scope.clone(),
            sequence: 1,
        };
        let pending = StateChange {
            cursor: ChangeCursor { scope, sequence: 2 },
            change: Change::StateChanged {},
        };
        let mut subscription = ChangeSubscription {
            store,
            receiver: pump.receiver().unwrap(),
            _pump: pump.clone(),
            key: hint(&cursor.scope.key().unwrap()),
            cursor: cursor.clone(),
            pending: VecDeque::from([pending]),
            replay: true,
        };
        // Explicitly queue the actual receiver signal before beginning the recovery await.
        assert!(
            pump.sender
                .send(Wake::Scope(subscription.key.clone()))
                .is_ok()
        );
        tokio::time::timeout(Duration::from_secs(1), subscription.wait_for_wake())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(subscription.cursor(), &cursor);
        assert_eq!(subscription.pending.len(), 1);
        assert!(
            matches!(subscription.next().await.unwrap(), ChangeDelivery::Change(event) if event.cursor.sequence == 2)
        );
        assert!(pump.sender.send(Wake::Resync).is_ok());
        subscription.wait_for_wake().await.unwrap();
        assert_eq!(subscription.cursor().sequence, 2);
        for _ in 0..=FANOUT_CAPACITY {
            assert!(pump.sender.send(Wake::Scope("unrelated".into())).is_ok());
        }
        subscription.wait_for_wake().await.unwrap();
        assert_eq!(
            subscription.cursor().sequence,
            2,
            "lag requests catchup without discarding a cursor"
        );
        pump.alive.store(false, Ordering::Release);
        assert!(matches!(
            subscription.wait_for_wake().await,
            Err(DatabaseError::Unavailable)
        ));
        pool.close().await;
    }

    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL 18 via IRONLOOM_TEST_DATABASE_URL"]
    async fn uncommitted_scope_allocation_cannot_be_overtaken_by_competing_commit() {
        let url = std::env::var("IRONLOOM_TEST_DATABASE_URL").expect("explicit fixture server");
        let options = sqlx::postgres::PgConnectOptions::from_str(&url)
            .unwrap()
            .disable_statement_logging();
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .unwrap();
        let database = format!("ironloom_changes_order_{}", uuid::Uuid::new_v4().simple());
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {database}")))
            .execute(&admin)
            .await
            .unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options.database(&database))
            .await
            .unwrap();
        let store = Store::from_pool(pool.clone());
        store
            .initialize(&ActorId::new("installation").unwrap(), b"fixture-bootstrap")
            .await
            .unwrap();
        let first = ChangeScope::Operator(OperatorId::new("operator").unwrap());
        let second = ChangeScope::Download(ActorId::new("download").unwrap());
        let a = [
            ChangeInput {
                scope: first.clone(),
                change: Change::StateChanged {},
            },
            ChangeInput {
                scope: second.clone(),
                change: Change::StateChanged {},
            },
        ];
        let b = [a[1].clone(), a[0].clone()];
        let mut earlier = pool.begin().await.unwrap();
        append(&mut earlier, &a).await.unwrap();
        let later_pool = pool.clone();
        let mut later = tokio::spawn(async move {
            let mut tx = later_pool.begin().await.unwrap();
            append(&mut tx, &b).await.unwrap();
            tx.commit().await.unwrap();
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut later)
                .await
                .is_err(),
            "a later scope sequence cannot commit past an uncommitted earlier allocation"
        );
        assert!(
            store
                .changes(
                    &ChangeCursor {
                        scope: first.clone(),
                        sequence: 0
                    },
                    CHANGE_PAGE_LIMIT
                )
                .await
                .unwrap()
                .is_empty()
        );
        earlier.commit().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), later)
            .await
            .unwrap()
            .unwrap();
        for scope in [first, second] {
            let changes = store
                .changes(&ChangeCursor { scope, sequence: 0 }, CHANGE_PAGE_LIMIT)
                .await
                .unwrap();
            assert_eq!(
                changes
                    .iter()
                    .map(|change| change.cursor.sequence)
                    .collect::<Vec<_>>(),
                vec![1, 2]
            );
        }
        drop(store);
        pool.close().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE {database} WITH (FORCE)"
        )))
        .execute(&admin)
        .await
        .unwrap();
        admin.close().await;
    }
    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL 18 via IRONLOOM_TEST_DATABASE_URL"]
    async fn conversation_commit_push_and_session_revocation_share_one_listener() {
        use super::super::Operation;
        use ironloom_core::CommandId;
        let url = std::env::var("IRONLOOM_TEST_DATABASE_URL").unwrap();
        let options = sqlx::postgres::PgConnectOptions::from_str(&url)
            .unwrap()
            .disable_statement_logging();
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .unwrap();
        let database = format!(
            "ironloom_conversation_push_{}",
            uuid::Uuid::new_v4().simple()
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {database}")))
            .execute(&admin)
            .await
            .unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options.database(&database))
            .await
            .unwrap();
        let store = Store::from_pool(pool.clone());
        store
            .initialize(&ActorId::new("installation").unwrap(), b"bootstrap")
            .await
            .unwrap();
        let operator = OperatorId::new("operator").unwrap();
        store
            .register_initial(&operator, "operator", "fixture-hash", b"bootstrap")
            .await
            .unwrap();
        let project = ProjectId::new("project").unwrap();
        let conversation = ConversationId::new("conversation").unwrap();
        let scope = ActorId::new("fixture").unwrap();
        let Operation::Write(mut batch) = store
            .begin(
                &operator,
                &CommandId::new("setup").unwrap(),
                &json!({}),
                &scope,
            )
            .await
            .unwrap()
        else {
            panic!("fresh command")
        };
        batch
            .create_project(&project, "fixture", None)
            .await
            .unwrap();
        batch
            .create_conversation(&conversation, &project)
            .await
            .unwrap();
        batch.commit(&json!({})).await.unwrap();
        let mut events = store.subscribe_conversation(&conversation).await.unwrap();
        let mut sessions = store
            .subscribe_changes(ChangeCursor {
                scope: ChangeScope::Operator(operator.clone()),
                sequence: 0,
            })
            .await
            .unwrap();
        let connections: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND application_name=$1").bind(LISTENER_NAME).fetch_one(&pool).await.unwrap();
        assert_eq!(
            connections, 1,
            "conversation and state changes share one dedicated listener"
        );
        assert!(
            store
                .events(&conversation, 0, 100)
                .await
                .unwrap()
                .is_empty()
        );
        let Operation::Write(mut rollback) = store
            .begin(
                &operator,
                &CommandId::new("rollback").unwrap(),
                &json!({}),
                &scope,
            )
            .await
            .unwrap()
        else {
            panic!("fresh command")
        };
        let sequence = rollback.next_sequence(&conversation).await.unwrap();
        rollback
            .append_event(&conversation, sequence, &json!({"event":"rolled back"}))
            .await
            .unwrap();
        drop(rollback);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), events.next())
                .await
                .is_err(),
            "rollback publishes neither payload nor wake"
        );
        let Operation::Write(mut committed) = store
            .begin(
                &operator,
                &CommandId::new("commit").unwrap(),
                &json!({}),
                &scope,
            )
            .await
            .unwrap()
        else {
            panic!("fresh command")
        };
        let sequence = committed.next_sequence(&conversation).await.unwrap();
        assert_eq!(sequence, 1);
        committed
            .append_event(&conversation, sequence, &json!({"event":"committed"}))
            .await
            .unwrap();
        committed.commit(&json!({})).await.unwrap();
        // Commit precedes the receive future: registration before snapshot closes this race.
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), events.next())
                .await
                .unwrap()
                .unwrap(),
            ConversationSignal::Changed
        );
        assert_eq!(
            store.events(&conversation, 0, 100).await.unwrap(),
            vec![json!({"event":"committed"})]
        );
        let session = ActorId::new("session").unwrap();
        store
            .save_session(&session, &operator, b"opaque-session", b"csrf", "local", 30)
            .await
            .unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), sessions.next())
                .await
                .unwrap()
                .unwrap(),
            ChangeDelivery::Change(_)
        ));
        assert!(
            store
                .session_valid_for(&session, &operator)
                .await
                .unwrap()
                .unwrap()
                <= Duration::from_secs(30)
        );
        let mut current = store
            .subscribe_current_changes(ChangeScope::Operator(operator.clone()))
            .await
            .unwrap();
        assert_eq!(current.cursor().sequence, 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), current.next())
                .await
                .is_err(),
            "current-state subscription skips old invalidations, not the next change"
        );
        store.revoke_session(&session, &operator).await.unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), sessions.next())
                .await
                .unwrap()
                .unwrap(),
            ChangeDelivery::Change(_)
        ));
        assert!(
            matches!(tokio::time::timeout(Duration::from_secs(5), current.next()).await.unwrap().unwrap(), ChangeDelivery::Change(change) if change.cursor.sequence == 2)
        );
        assert!(
            store
                .session_valid_for(&session, &operator)
                .await
                .unwrap()
                .is_none()
        );
        store.revoke_session(&session, &operator).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), sessions.next())
                .await
                .is_err(),
            "duplicate revoke does not invent a new change"
        );
        let disconnected: Vec<bool> = sqlx::query_scalar("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname=current_database() AND application_name=$1")
            .bind(LISTENER_NAME).fetch_all(&pool).await.unwrap();
        assert_eq!(disconnected, vec![true]);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), events.next())
                .await
                .unwrap()
                .unwrap(),
            ConversationSignal::ResyncRequired,
            "reconnect is explicit even without a subsequent event"
        );
        store.close().await;
        drop((events, sessions, current));
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {database}")))
            .execute(&admin)
            .await
            .unwrap();
        admin.close().await;
    }
}
