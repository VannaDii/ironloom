//! Metadata-only committed grant changes in the selected OpenFGA database, not the application log.
//! This internal feed grants no authority; consumers check current grants before exposing content.
use sqlx::{
    PgPool, Row,
    postgres::{PgListener, PgPoolOptions},
};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{
    sync::{Mutex, broadcast},
    task::JoinHandle,
};

const CHANNEL: &str = "ironloom_grant_changes";
const LISTENER_NAME: &str = "ironloom-grant-events";
const CAPACITY: usize = 64;
const PAGE_LIMIT: i64 = 100;
const INSTALL: &str = include_str!("grant_changes/install.sql");
/// Redacted grant database failure; connection strings and relationship data are never returned.
#[derive(Debug, thiserror::Error)]
#[error("grant change database unavailable or incompatible")]
pub struct GrantChangeError;
impl From<sqlx::Error> for GrantChangeError {
    fn from(_: sqlx::Error) -> Self {
        Self
    }
}
/// Exact opaque OpenFGA store identity, independent of application assignment/operator identities.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantStoreId(String);
impl GrantStoreId {
    /// Validates the pinned API's ULID store identity without accepting arbitrary notification data.
    pub fn new(value: String) -> Result<Self, GrantChangeError> {
        if value.len() != 26
            || !value
                .bytes()
                .all(|c| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&c))
        {
            return Err(GrantChangeError);
        }
        Ok(Self(value))
    }
    /// Returns the exact API store identity.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
/// Last committed metadata sequence within one exact store; zero begins before its first change.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrantCursor {
    /// Exact existing installation-bound OpenFGA store.
    pub store: GrantStoreId,
    /// Last delivered sequence; never interpreted globally or as an authorization result.
    pub sequence: u64,
}
/// Explicit metadata delivery or reconnect/overflow catch-up boundary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GrantDelivery {
    /// One actual committed grant-change metadata row; contains no tuple payload.
    Changed(GrantCursor),
    /// The following call replays after this last delivered cursor.
    ResyncRequired(GrantCursor),
}
#[derive(Clone)]
enum Wake {
    Store(String),
    Resync,
    Closed,
}
struct Pump {
    pool: PgPool,
    sender: broadcast::Sender<Wake>,
    alive: Arc<AtomicBool>,
    task: JoinHandle<()>,
}
impl Drop for Pump {
    fn drop(&mut self) {
        self.task.abort();
    }
}
/// One grant reader and one listener shared across clones/subscriptions, with bounded local fanout.
#[derive(Clone)]
pub struct GrantChangeReader {
    pool: PgPool,
    pump: Arc<Mutex<Option<Arc<Pump>>>>,
}
impl GrantChangeReader {
    /// Opens an explicitly selected grant database using a metadata-only reader role.
    /// This does not initialize or repair the hook and never falls back to API-only notifications.
    pub async fn connect(url: &str) -> Result<Self, GrantChangeError> {
        let pool = PgPoolOptions::new().connect(url).await?;
        if verify(&pool).await.is_err() {
            pool.close().await;
            return Err(GrantChangeError);
        }
        Ok(Self {
            pool,
            pump: Arc::new(Mutex::new(None)),
        })
    }
    /// Requires the exact saved API store in this selected database using IDs only, not tuples.
    /// Endpoint selection is operator-trusted; this does not prove an unrelated network endpoint.
    pub async fn require_store(&self, store: &GrantStoreId) -> Result<(), GrantChangeError> {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ironloom_grants.stores WHERE id=$1)")
                .bind(store.as_str())
                .fetch_one(&self.pool)
                .await?;
        if exists {
            Ok(())
        } else {
            Err(GrantChangeError)
        }
    }
    /// Closes both query and listener pools even when subscriptions/clones remain alive.
    pub async fn close(&self) {
        let mut shared = self.pump.lock().await;
        if let Some(pump) = shared.take() {
            pump.alive.store(false, Ordering::Release);
            let _ = pump.sender.send(Wake::Closed);
            pump.pool.close().await;
        }
        self.pool.close().await;
    }
    /// Registers after LISTEN and before replay/snapshot. Current authorization remains runtime-owned.
    pub async fn subscribe(
        &self,
        cursor: GrantCursor,
    ) -> Result<GrantSubscription, GrantChangeError> {
        let mut shared = self.pump.lock().await;
        if self.pool.is_closed() {
            return Err(GrantChangeError);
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
            let pool = PgPoolOptions::new()
                .max_connections(1)
                .max_lifetime(None)
                .idle_timeout(None)
                .connect_with(options)
                .await?;
            let mut listener = PgListener::connect_with(&pool).await?;
            listener.listen(CHANNEL).await?;
            let (sender, _) = broadcast::channel(CAPACITY);
            let output = sender.clone();
            let alive = Arc::new(AtomicBool::new(true));
            let running = alive.clone();
            let cleanup = pool.clone();
            let task = tokio::spawn(async move {
                loop {
                    let wake = match listener.try_recv().await {
                        Ok(Some(value)) => Wake::Store(value.payload().to_owned()),
                        Ok(None) => Wake::Resync,
                        Err(_) => {
                            running.store(false, Ordering::Release);
                            let _ = output.send(Wake::Closed);
                            break;
                        }
                    };
                    let _ = output.send(wake);
                }
                drop(listener);
                cleanup.close().await;
            });
            *shared = Some(Arc::new(Pump {
                pool,
                sender,
                alive,
                task,
            }));
        }
        let pump = shared.as_ref().ok_or(GrantChangeError)?.clone();
        let receiver = pump.sender.subscribe();
        // Terminal failure before registration cannot leave an un-wakeable subscription.
        if !pump.alive.load(Ordering::Acquire) {
            return Err(GrantChangeError);
        }
        Ok(GrantSubscription {
            reader: self.clone(),
            pump,
            receiver,
            cursor,
            pending: VecDeque::new(),
            replay: true,
        })
    }
    /// Registers before capturing the committed head for a current-state invalidation consumer.
    /// The caller must authorize/snapshot AFTER this returns. Historical payload replay is not
    /// implied; changes racing the head read remain queued for the existing durable catch-up.
    pub async fn subscribe_current(
        &self,
        store: GrantStoreId,
    ) -> Result<GrantSubscription, GrantChangeError> {
        let mut subscription = self
            .subscribe(GrantCursor {
                store: store.clone(),
                sequence: 0,
            })
            .await?;
        let sequence: i64 = sqlx::query_scalar(
            "SELECT COALESCE((SELECT sequence FROM ironloom_grants.heads WHERE store=$1),0)",
        )
        .bind(store.as_str())
        .fetch_one(&self.pool)
        .await?;
        subscription.cursor.sequence = u64::try_from(sequence).map_err(|_| GrantChangeError)?;
        Ok(subscription)
    }
    /// Reads a bounded metadata page and validates the store cursor at the same statement snapshot.
    pub async fn replay(&self, cursor: &GrantCursor) -> Result<Vec<GrantCursor>, GrantChangeError> {
        let after = i64::try_from(cursor.sequence).map_err(|_| GrantChangeError)?;
        let rows = sqlx::query("SELECT h.sequence AS head,c.sequence FROM (SELECT COALESCE((SELECT sequence FROM ironloom_grants.heads WHERE store=$1),0) AS sequence) h LEFT JOIN LATERAL (SELECT sequence FROM ironloom_grants.changes WHERE store=$1 AND sequence>$2 ORDER BY sequence LIMIT $3) c ON true")
            .bind(cursor.store.as_str()).bind(after).bind(PAGE_LIMIT).fetch_all(&self.pool).await?;
        let mut result = Vec::new();
        for row in rows {
            if after > row.get::<i64, _>("head") {
                return Err(GrantChangeError);
            }
            if let Some(sequence) = row.get::<Option<i64>, _>("sequence") {
                result.push(GrantCursor {
                    store: cursor.store.clone(),
                    sequence: u64::try_from(sequence).map_err(|_| GrantChangeError)?,
                });
            }
        }
        Ok(result)
    }
}
/// A local bounded subscriber backed by durable per-store metadata replay.
pub struct GrantSubscription {
    reader: GrantChangeReader,
    pump: Arc<Pump>,
    receiver: broadcast::Receiver<Wake>,
    cursor: GrantCursor,
    pending: VecDeque<GrantCursor>,
    replay: bool,
}
impl GrantSubscription {
    /// Last delivered cursor; canceled receives do not skip durable metadata rows.
    pub fn cursor(&self) -> &GrantCursor {
        &self.cursor
    }
    /// Awaits actual notifications or explicit catch-up; there is no timer/status-query fallback.
    pub async fn next(&mut self) -> Result<GrantDelivery, GrantChangeError> {
        loop {
            if self.reader.pool.is_closed() || !self.pump.alive.load(Ordering::Acquire) {
                return Err(GrantChangeError);
            }
            if let Some(cursor) = self.pending.pop_front() {
                self.cursor = cursor.clone();
                return Ok(GrantDelivery::Changed(cursor));
            }
            if self.replay {
                self.pending = self.reader.replay(&self.cursor).await?.into();
                if !self.pending.is_empty() {
                    continue;
                }
                self.replay = false;
            }
            match self.receiver.recv().await {
                Ok(Wake::Store(store)) if store == self.cursor.store.as_str() => self.replay = true,
                Ok(Wake::Store(_)) => {}
                Ok(Wake::Resync) | Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.replay = true;
                    return Ok(GrantDelivery::ResyncRequired(self.cursor.clone()));
                }
                Ok(Wake::Closed) | Err(broadcast::error::RecvError::Closed) => {
                    return Err(GrantChangeError);
                }
            }
        }
    }
}
/// Installs only into a pristine pinned OpenFGA grant schema after upstream fresh initialization.
/// No existing hook/data is replaced; external operators must perform this before accepting writes.
pub async fn install_grant_hook(url: &str) -> Result<(), GrantChangeError> {
    let pool = PgPoolOptions::new().max_connections(1).connect(url).await?;
    let result = async {
        let mut tx = pool.begin().await?;
        sqlx::query("LOCK TABLE tuple, changelog IN ACCESS EXCLUSIVE MODE").execute(&mut *tx).await?;
        let valid: bool = sqlx::query_scalar("SELECT current_schema() IS NOT NULL AND (SELECT version_id=6 AND is_applied FROM goose_db_version ORDER BY id DESC LIMIT 1) AND NOT EXISTS(SELECT 1 FROM tuple) AND NOT EXISTS(SELECT 1 FROM changelog) AND to_regnamespace('ironloom_grants') IS NULL")
            .fetch_one(&mut *tx).await?;
        if !valid { return Err(GrantChangeError); }
        sqlx::raw_sql(INSTALL).execute(&mut *tx).await?;
        tx.commit().await?;
        verify(&pool).await
    }.await;
    pool.close().await;
    result
}
/// Verifies the pinned selected schema and enabled hook without modifying an existing installation.
pub async fn require_grant_hook(url: &str) -> Result<(), GrantChangeError> {
    let pool = PgPoolOptions::new().max_connections(1).connect(url).await?;
    let result = async {
        let selected: bool = sqlx::query_scalar("SELECT source_schema=current_schema() FROM ironloom_grants.configuration WHERE singleton AND format=1").fetch_one(&pool).await?;
        if !selected { return Err(GrantChangeError); }
        verify(&pool).await
    }.await;
    pool.close().await;
    result
}
async fn verify(pool: &PgPool) -> Result<(), GrantChangeError> {
    // Resolve/check the actual reader surface at startup, even when there are no metadata rows.
    sqlx::query("SELECT h.store,h.sequence,c.sequence,s.id FROM ironloom_grants.heads h CROSS JOIN ironloom_grants.changes c CROSS JOIN ironloom_grants.stores s LIMIT 0").fetch_all(pool).await?;

    let valid: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ironloom_grants.version WHERE version_id=6 AND is_applied) AND EXISTS(SELECT 1 FROM ironloom_grants.configuration c JOIN pg_namespace n ON n.nspname=c.source_schema JOIN pg_class r ON r.relnamespace=n.oid AND r.relname='changelog' JOIN pg_trigger t ON t.tgrelid=r.oid AND t.tgname='ironloom_grant_changes' JOIN pg_proc p ON p.oid=t.tgfoid JOIN pg_namespace f ON f.oid=p.pronamespace WHERE c.singleton AND c.format=1 AND t.tgenabled='O' AND NOT t.tgisinternal AND f.nspname='ironloom_grants' AND p.proname='append_changes' AND p.prosecdef)")
        .fetch_one(pool).await?;
    if valid { Ok(()) } else { Err(GrantChangeError) }
}

/// Grants the explicitly selected reader connection’s existing role metadata-only access.
/// Role provisioning and credentials remain with the selected database operator, never the API.
pub async fn grant_reader_access(url: &str, reader_url: &str) -> Result<(), GrantChangeError> {
    let reader: sqlx::postgres::PgConnectOptions = reader_url.parse()?;
    let role = reader.get_username();
    let pool = PgPoolOptions::new().max_connections(1).connect(url).await?;
    let result = async {
        verify(&pool).await?;
        let statement: String = sqlx::query_scalar("SELECT format('GRANT CONNECT ON DATABASE %I TO %I; GRANT USAGE ON SCHEMA ironloom_grants TO %I; GRANT SELECT ON ironloom_grants.configuration,ironloom_grants.heads,ironloom_grants.changes,ironloom_grants.stores,ironloom_grants.version TO %I',current_database(),$1::text,$1::text,$1::text)")
            .bind(role).fetch_one(&pool).await?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(statement)).execute(&pool).await?;
        Ok(())
    }.await;
    pool.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn store_ids_are_exact_pinned_api_identities() {
        assert!(GrantStoreId::new("01ARZ3NDEKTSV4RRFFQ69G5FAV".into()).is_ok());
        for value in [
            "",
            "store",
            "01arz3ndektsv4rrffq69g5fav",
            "01ARZ3NDEKTSV4RRFFQ69G5FAI",
        ] {
            assert!(GrantStoreId::new(value.into()).is_err());
        }
    }
}
