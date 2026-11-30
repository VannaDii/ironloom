//! One durable readonly pressure publisher per enrolled physical host. Expiry is not stop proof.
use super::{
    changes::{Change, ChangeCursor, ChangeInput, ChangeScope, LeaseTransition},
    resources::ResourceTransaction,
    *,
};
use ironloom_core::{Counter, DeviceId, HostId, InstallationId, NodeId};
use serde::{Deserialize, Serialize};

const OBSERVER_KIND: &str = "resource_observer";

/// Immutable selected observer and canonical physical pools, never an election key.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObserverBinding {
    /// Enrolled node executing the selected adapter.
    pub node_id: NodeId,
    /// Exact service process instance; not a substitute for the physical host.
    pub instance: ActorId,
    /// Immutable selected adapter/configuration fingerprint.
    pub configuration: ActorId,
    /// Sorted, unique, nonempty canonical pools published by this adapter.
    pub pools: Vec<DeviceId>,
}
impl ObserverBinding {
    fn validate(&self) -> Result<(), DatabaseError> {
        if self.pools.is_empty() || self.pools.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(DatabaseError::Conflict);
        }
        Ok(())
    }
}
/// Exact nonsecret original observer identity and database deadline.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObserverDeadline {
    /// Existing database installation, never supplied as an alternate host key.
    pub installation_id: InstallationId,
    /// Enrolled physical host shared across aliases and nodes.
    pub host_id: HostId,
    /// Immutable original adapter selection and pool mapping.
    pub binding: ObserverBinding,
    /// Monotonic host fence retained even after explicit release.
    pub fence: Counter,
    /// Database expiry; readonly overlap after expiry grants no publication authority.
    pub expires_at_ms: Counter,
}
impl ObserverDeadline {
    pub(super) fn validate(&self) -> Result<(), DatabaseError> {
        self.binding.validate()?;
        if self.fence.get() == 0 || self.expires_at_ms.get() == 0 {
            return Err(DatabaseError::Conflict);
        }
        Ok(())
    }
    /// Tests exact original owner identity without confusing renewal with a new owner.
    pub fn same_owner(&self, other: &Self) -> bool {
        self.installation_id == other.installation_id
            && self.host_id == other.host_id
            && self.binding == other.binding
            && self.fence == other.fence
    }
}
/// Current owner observation paired with the actual scoped watermark and database clock.
#[derive(Clone, Debug)]
pub struct ObserverObservation {
    /// Original owner and current confirmed deadline.
    pub claim: ObserverDeadline,
    /// Current database clock from this transaction, not a client timestamp.
    pub database_now_ms: Counter,
    /// Exact host watermark at this observation.
    pub cursor: ChangeCursor,
}
/// Minimal provenance: a previous fence's pressure remains historical after owner turnover.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Publication {
    fence: Counter,
    configuration: ActorId,
    catalog_revision: Counter,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ObserverRecord {
    claim: ObserverDeadline,
    released: bool,
    publication: Option<Publication>,
}
impl Store {
    /// Claims only the enrolled physical host. Node/configuration aliases cannot elect another owner.
    /// An expired readonly owner may overlap physically, but its results can no longer publish.
    pub async fn claim_resource_observer(
        &self,
        host: &HostId,
        binding: &ObserverBinding,
        ttl: Duration,
    ) -> Result<ObserverObservation, DatabaseError> {
        binding.validate()?;
        let mut tx = self.resource_observation().await?;
        tx.observer_enrollment(host, binding).await?;
        let now = tx.database_time_ms().await?;
        let previous = tx.observer_record(host).await?;
        if previous
            .as_ref()
            .is_some_and(|record| !record.released && record.claim.expires_at_ms.get() > now)
        {
            return Err(DatabaseError::Conflict);
        }
        let fence = previous
            .as_ref()
            .map_or(0, |record| record.claim.fence.get())
            .checked_add(1)
            .ok_or(DatabaseError::Conflict)?;
        let claim = ObserverDeadline {
            installation_id: InstallationId::new(tx.installation().as_str())
                .map_err(|_| DatabaseError::Corrupt)?,
            host_id: host.clone(),
            binding: binding.clone(),
            fence: Counter::new(fence),
            expires_at_ms: deadline(now, ttl)?,
        };
        let record = ObserverRecord {
            claim: claim.clone(),
            released: false,
            publication: previous.and_then(|record| record.publication),
        };
        tx.save_observer(&record).await?;
        tx.observer_change(&claim, LeaseTransition::Claimed).await?;
        let result = tx.observer_observation(&claim).await?;
        tx.commit().await?;
        Ok(result)
    }
    /// Renews only a still-live exact original fence; expiry and release are irreversible for it.
    pub async fn renew_resource_observer(
        &self,
        claim: &ObserverDeadline,
        ttl: Duration,
    ) -> Result<ObserverObservation, DatabaseError> {
        let mut tx = self.resource_observation().await?;
        let mut record = tx.require_resource_observer(claim).await?;
        let original_deadline = record.claim.expires_at_ms;
        record.claim.expires_at_ms = deadline(tx.database_time_ms().await?, ttl)?;
        tx.save_observer(&record).await?;
        tx.observer_change(&record.claim, LeaseTransition::Renewed)
            .await?;
        if tx.database_time_ms().await? >= original_deadline.get() {
            return Err(DatabaseError::Conflict);
        }
        let result = tx.observer_observation(&record.claim).await?;
        tx.commit().await?;
        Ok(result)
    }
    /// Observes the current exact owner; historical/released records never become live by reading.
    pub async fn observe_resource_observer(
        &self,
        claim: &ObserverDeadline,
    ) -> Result<ObserverObservation, DatabaseError> {
        let mut tx = self.resource_observation().await?;
        let record = tx.require_resource_observer(claim).await?;
        let result = tx.observer_observation(&record.claim).await?;
        tx.commit().await?;
        Ok(result)
    }
    /// Releases only the exact current fence, retaining it and all original physical facts.
    pub async fn release_resource_observer(
        &self,
        claim: &ObserverDeadline,
    ) -> Result<(), DatabaseError> {
        let mut tx = self.resource_observation().await?;
        let Some(mut record) = tx.observer_record(&claim.host_id).await? else {
            return Err(DatabaseError::NotFound);
        };
        if !record.claim.same_owner(claim) {
            return Err(DatabaseError::Conflict);
        }
        if record.released {
            return Ok(());
        }
        record.released = true;
        tx.save_observer(&record).await?;
        tx.observer_change(&record.claim, LeaseTransition::Released)
            .await?;
        tx.commit().await
    }
}
impl ResourceTransaction {
    async fn observer_enrollment(
        &mut self,
        host: &HostId,
        binding: &ObserverBinding,
    ) -> Result<(), DatabaseError> {
        let body: Option<Value> =
            sqlx::query_scalar("SELECT enrollment FROM ironloom.nodes WHERE node_id=$1 FOR SHARE")
                .bind(binding.node_id.as_str())
                .fetch_optional(&mut *self.tx)
                .await?;
        let enrollment =
            super::decode_enrollment(body, &binding.node_id)?.ok_or(DatabaseError::NotFound)?;
        if enrollment.host_id != *host
            || enrollment.installation_id.as_str() != self.installation().as_str()
        {
            return Err(DatabaseError::Conflict);
        }
        Ok(())
    }
    async fn observer_record(
        &mut self,
        host: &HostId,
    ) -> Result<Option<ObserverRecord>, DatabaseError> {
        let body: Option<Value> =
            sqlx::query_scalar("SELECT body FROM ironloom.records WHERE kind=$1 AND record_id=$2")
                .bind(OBSERVER_KIND)
                .bind(host.as_str())
                .fetch_optional(&mut *self.tx)
                .await?;
        let Some(body) = body else { return Ok(None) };
        let record: ObserverRecord =
            serde_json::from_value(body).map_err(|_| DatabaseError::Corrupt)?;
        record
            .claim
            .validate()
            .map_err(|_| DatabaseError::Corrupt)?;
        if record.publication.as_ref().is_some_and(|publication| {
            publication.fence.get() == 0
                || publication.catalog_revision.get() == 0
                || publication.fence > record.claim.fence
                || (publication.fence == record.claim.fence
                    && publication.configuration != record.claim.binding.configuration)
        }) {
            return Err(DatabaseError::Corrupt);
        }
        if record.claim.host_id != *host
            || record.claim.installation_id.as_str() != self.installation().as_str()
        {
            return Err(DatabaseError::Corrupt);
        }
        Ok(Some(record))
    }
    async fn save_observer(&mut self, record: &ObserverRecord) -> Result<(), DatabaseError> {
        let body = serde_json::to_value(record).map_err(|_| DatabaseError::Corrupt)?;
        sqlx::query("INSERT INTO ironloom.records(kind,record_id,revision,body) VALUES($1,$2,1,$3) ON CONFLICT(kind,record_id) DO UPDATE SET body=EXCLUDED.body,revision=ironloom.records.revision+1,updated_at=clock_timestamp()")
            .bind(OBSERVER_KIND).bind(record.claim.host_id.as_str()).bind(body).execute(&mut *self.tx).await?;
        Ok(())
    }
    async fn require_resource_observer(
        &mut self,
        claim: &ObserverDeadline,
    ) -> Result<ObserverRecord, DatabaseError> {
        claim.validate()?;
        let record = self
            .observer_record(&claim.host_id)
            .await?
            .ok_or(DatabaseError::NotFound)?;
        if !record.claim.same_owner(claim)
            || record.released
            || record.claim.expires_at_ms.get() <= self.database_time_ms().await?
        {
            return Err(DatabaseError::Conflict);
        }
        self.observer_enrollment(&claim.host_id, &claim.binding)
            .await?;
        Ok(record)
    }
    async fn observer_change(
        &mut self,
        claim: &ObserverDeadline,
        transition: LeaseTransition,
    ) -> Result<(), DatabaseError> {
        self.append_changes(&[ChangeInput {
            scope: ChangeScope::ResourceObserver(claim.host_id.clone()),
            change: Change::ResourceObserverLease {
                claim: claim.clone(),
                transition,
            },
        }])
        .await?;
        // A scoped-head wait must never revive a deadline that expired during the wait.
        if transition != LeaseTransition::Released {
            self.require_resource_observer(claim).await?;
        }
        Ok(())
    }
    async fn observer_observation(
        &mut self,
        claim: &ObserverDeadline,
    ) -> Result<ObserverObservation, DatabaseError> {
        let scope = ChangeScope::ResourceObserver(claim.host_id.clone());
        let key = serde_json::to_string(&scope).map_err(|_| DatabaseError::Corrupt)?;
        let sequence: Option<String> =
            sqlx::query_scalar("SELECT sequence::text FROM ironloom.change_heads WHERE scope=$1")
                .bind(key)
                .fetch_optional(&mut *self.tx)
                .await?;
        Ok(ObserverObservation {
            claim: claim.clone(),
            database_now_ms: Counter::new(self.database_time_ms().await?),
            cursor: ChangeCursor {
                scope,
                sequence: sequence
                    .map_or(Ok(0), |value| value.parse())
                    .map_err(|_| DatabaseError::Corrupt)?,
            },
        })
    }
    /// Checks the original capture owner, or permits only explicitly unregistered operation.
    /// Existing registration never falls back to an unowned adapter after loss or database failure.
    pub async fn require_resource_capture(
        &mut self,
        host: &HostId,
        claim: Option<&ObserverDeadline>,
    ) -> Result<(), DatabaseError> {
        match claim {
            Some(claim) if claim.host_id == *host => {
                self.require_resource_observer(claim).await?;
                Ok(())
            }
            Some(_) => Err(DatabaseError::Conflict),
            None if self.observer_record(host).await?.is_none() => Ok(()),
            None => Err(DatabaseError::Conflict),
        }
    }
    /// Invalidates only pressure provenance when its canonical mapping or policy changes.
    /// The owning catalog transaction already appends the affected pool scopes; allocations remain intact.
    pub async fn invalidate_resource_observer(
        &mut self,
        host: &HostId,
    ) -> Result<(), DatabaseError> {
        if let Some(mut record) = self.observer_record(host).await?
            && record.publication.take().is_some()
        {
            self.save_observer(&record).await?;
        }
        Ok(())
    }
    /// Binds pressure publication to the live original owner and exact already-saved catalog revision.
    /// Call again after all scoped appends and immediately before commit; no physical work is done here.
    pub async fn publish_resource_observer(
        &mut self,
        claim: &ObserverDeadline,
        catalog_revision: u64,
    ) -> Result<(), DatabaseError> {
        let mut record = self.require_resource_observer(claim).await?;
        let catalog = self.state().await?.ok_or(DatabaseError::NotFound)?;
        if catalog.revision != catalog_revision {
            return Err(DatabaseError::Conflict);
        }
        record.publication = Some(Publication {
            fence: claim.fence,
            configuration: claim.binding.configuration.clone(),
            catalog_revision: Counter::new(catalog_revision),
        });
        self.save_observer(&record).await
    }
    /// Requires current-fence pressure for a registered host's NEW fit. Missing registration is explicit.
    /// Historical pressure, Ready residents and reservations are never rewritten or released here.
    pub async fn resource_observer_current(
        &mut self,
        host: &HostId,
        pool: &DeviceId,
    ) -> Result<bool, DatabaseError> {
        let Some(record) = self.observer_record(host).await? else {
            return Ok(false);
        };
        self.require_resource_observer(&record.claim).await?;
        if !record.claim.binding.pools.contains(pool)
            || !record.publication.is_some_and(|publication| {
                publication.fence == record.claim.fence
                    && publication.configuration == record.claim.binding.configuration
            })
        {
            return Err(DatabaseError::Conflict);
        }
        Ok(true)
    }
}
fn deadline(now: u64, ttl: Duration) -> Result<Counter, DatabaseError> {
    let ttl = u64::try_from(ttl.as_millis()).map_err(|_| DatabaseError::Conflict)?;
    if ttl == 0 {
        return Err(DatabaseError::Conflict);
    }
    Ok(Counter::new(
        now.checked_add(ttl).ok_or(DatabaseError::Conflict)?,
    ))
}
