//! Original process launch intents and observed kernel ownership; expiry never proves termination.
use super::{dispatch::DispatchLease, *};
use ironloom_core::{
    AssignmentId, CommandCleanupReceipt, CommandProcessIdentity, Counter, NodeId, WorkerId,
};
use serde::{Deserialize, Serialize};

/// Durable process facts, separate from assignment intent or a transport connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessState {
    /// Intent committed before creating an operating-system process.
    Prepared,
    /// Exact PID, boot and start identity committed before command release.
    Running,
    /// Stop was requested but is not confirmed.
    CancellationRequested,
    /// Ownership or completion cannot currently be confirmed.
    Uncertain,
    /// Original command cleanup settled under its explicitly recorded platform policy.
    Stopped,
    /// The owning launcher confirmed no process was created.
    NotStarted,
}
impl ProcessState {
    /// Stable current-format storage representation.
    pub fn name(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Running => "running",
            Self::CancellationRequested => "cancellation_requested",
            Self::Uncertain => "uncertain",
            Self::Stopped => "stopped",
            Self::NotStarted => "not_started",
        }
    }
    /// Only actual stop/no-launch facts release process and affected-path ownership.
    pub fn terminal(self) -> bool {
        matches!(self, Self::Stopped | Self::NotStarted)
    }
    fn decode(value: &str) -> Result<Self, DatabaseError> {
        match value {
            "prepared" => Ok(Self::Prepared),
            "running" => Ok(Self::Running),
            "cancellation_requested" => Ok(Self::CancellationRequested),
            "uncertain" => Ok(Self::Uncertain),
            "stopped" => Ok(Self::Stopped),
            "not_started" => Ok(Self::NotStarted),
            _ => Err(DatabaseError::Corrupt),
        }
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    worker: WorkerId,
    instance: ActorId,
    identity: Option<CommandProcessIdentity>,
    stage: Option<CommandProcessIdentity>,
    cleanup: Option<CommandCleanupReceipt>,
    launch: Value,
}
/// Persisted original process identity. Reading this record never authorizes a new launch.
pub struct ProcessRecord {
    /// Stable original process identity.
    pub id: ActorId,
    /// Immutable assignment scope.
    pub assignment: AssignmentId,
    /// Original delegated worker.
    pub worker: WorkerId,
    /// Actual owning node.
    pub node: NodeId,
    /// Exact original service instance.
    pub instance: ActorId,
    /// Original dispatch fence, retained after lease expiry.
    pub fence: Counter,
    /// Kernel boot identity, preventing cross-boot PID reuse.
    pub boot: ActorId,
    /// Actual OS PID, absent before spawn.
    pub pid: Option<u32>,
    /// Exact platform-tagged original process identity, absent before creation.
    pub identity: Option<CommandProcessIdentity>,
    /// Exact staged Linux namespace init or blocked Mac payload, before payload release.
    pub stage: Option<CommandProcessIdentity>,
    /// Original owner's platform-specific cleanup settlement, independent from exit status.
    pub cleanup: Option<CommandCleanupReceipt>,
    /// Latest confirmed process observation.
    pub state: ProcessState,
    /// Exact owning-runtime validated launch request containing no secrets.
    pub launch: Value,
}
fn row(row: sqlx::postgres::PgRow) -> Result<ProcessRecord, DatabaseError> {
    let body: Body = serde_json::from_value(row.get("body")).map_err(|_| DatabaseError::Corrupt)?;
    let pid = row
        .get::<Option<i64>, _>("os_pid")
        .map(u32::try_from)
        .transpose()
        .map_err(|_| DatabaseError::Corrupt)?;
    let boot =
        ActorId::new(row.get::<String, _>("boot_identity")).map_err(|_| DatabaseError::Corrupt)?;
    let state = ProcessState::decode(&row.get::<String, _>("state"))?;
    if pid != body.identity.as_ref().map(CommandProcessIdentity::pid)
        || body
            .identity
            .as_ref()
            .is_some_and(|identity| !identity.is_valid() || identity.boot() != &boot)
        || body.stage.as_ref().is_some_and(|stage| {
            !stage.is_valid()
                || stage.boot() != &boot
                || Some(stage.pid()) == pid
                || !matches!(
                    (&body.identity, stage),
                    (
                        Some(CommandProcessIdentity::Linux { .. }),
                        CommandProcessIdentity::Linux { .. }
                    ) | (
                        Some(CommandProcessIdentity::Mac { .. }),
                        CommandProcessIdentity::Mac { .. }
                    )
                )
        })
        || (state == ProcessState::Stopped) != body.cleanup.is_some()
        || body.cleanup.is_some_and(|receipt| {
            !body
                .identity
                .as_ref()
                .is_some_and(|identity| identity.accepts(receipt))
                || body.stage.is_none()
        })
    {
        return Err(DatabaseError::Corrupt);
    }
    Ok(ProcessRecord {
        id: ActorId::new(row.get::<String, _>("process_id")).map_err(|_| DatabaseError::Corrupt)?,
        assignment: AssignmentId::new(row.get::<String, _>("assignment_id"))
            .map_err(|_| DatabaseError::Corrupt)?,
        node: NodeId::new(row.get::<String, _>("node_id")).map_err(|_| DatabaseError::Corrupt)?,
        worker: body.worker,
        instance: body.instance,
        fence: Counter::new(
            u64::try_from(row.get::<i64, _>("fence")).map_err(|_| DatabaseError::Corrupt)?,
        ),
        boot,
        pid,
        identity: body.identity,
        stage: body.stage,
        cleanup: body.cleanup,
        state,
        launch: body.launch,
    })
}
impl Store {
    /// Returns original process facts for authorized monitoring/reconciliation without dispatch.
    pub async fn process(&self, id: &ActorId) -> Result<Option<ProcessRecord>, DatabaseError> {
        sqlx::query("SELECT * FROM ironloom.processes WHERE process_id=$1")
            .bind(id.as_str())
            .fetch_optional(&self.pool)
            .await?
            .map(row)
            .transpose()
    }
}
impl Batch {
    /// Persists original intent before spawn. Identical replay returns false and MUST NOT spawn again.
    pub async fn prepare_process(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
        worker: &WorkerId,
        boot: &ActorId,
        launch: &Value,
    ) -> Result<bool, DatabaseError> {
        self.require_dispatch(claim).await?;
        if !launch.is_object() {
            return Err(DatabaseError::Conflict);
        }
        let body = serde_json::to_value(Body {
            worker: worker.clone(),
            instance: claim.instance.clone(),
            identity: None,
            stage: None,
            cleanup: None,
            launch: launch.clone(),
        })
        .map_err(|_| DatabaseError::Corrupt)?;
        let inserted=sqlx::query("INSERT INTO ironloom.processes(process_id,assignment_id,node_id,fence,boot_identity,state,body) VALUES($1,$2,$3,$4,$5,'prepared',$6) ON CONFLICT DO NOTHING")
            .bind(id.as_str()).bind(claim.assignment_id.as_str()).bind(claim.node_id.as_str()).bind(i64::try_from(claim.fence.get()).map_err(|_|DatabaseError::Conflict)?).bind(boot.as_str()).bind(body).execute(&mut *self.tx).await?.rows_affected();
        if inserted == 1 {
            return Ok(true);
        }
        let previous = self.process_owned(claim, id).await?;
        if previous.worker != *worker || previous.boot != *boot || previous.launch != *launch {
            return Err(DatabaseError::Conflict);
        }
        Ok(false)
    }
    async fn process_owned(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
    ) -> Result<ProcessRecord, DatabaseError> {
        // Observation follows the same dispatch -> process lock order as admission and cancellation.
        let _: Option<String> = sqlx::query_scalar(
            "SELECT assignment_id FROM ironloom.dispatch WHERE assignment_id=$1 FOR UPDATE",
        )
        .bind(claim.assignment_id.as_str())
        .fetch_optional(&mut *self.tx)
        .await?;
        let previous = row(sqlx::query(
            "SELECT * FROM ironloom.processes WHERE process_id=$1 FOR UPDATE",
        )
        .bind(id.as_str())
        .fetch_optional(&mut *self.tx)
        .await?
        .ok_or(DatabaseError::NotFound)?)?;
        if previous.assignment != claim.assignment_id
            || previous.node != claim.node_id
            || previous.instance != claim.instance
            || previous.fence != claim.fence
        {
            return Err(DatabaseError::Conflict);
        }
        Ok(previous)
    }
    /// Observes exact newly spawned kernel identity, including after lease expiry.
    /// This fact never permits command release: the caller must separately recheck require_dispatch.
    pub async fn process_started(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
        identity: &CommandProcessIdentity,
    ) -> Result<(), DatabaseError> {
        let previous = self.process_owned(claim, id).await?;
        if !identity.is_valid()
            || identity.boot() != &previous.boot
            || previous.state != ProcessState::Prepared
            || previous.pid.is_some()
        {
            return Err(DatabaseError::Conflict);
        }
        let body = serde_json::to_value(Body {
            worker: previous.worker,
            instance: previous.instance,
            identity: Some(identity.clone()),
            stage: None,
            cleanup: None,
            launch: previous.launch,
        })
        .map_err(|_| DatabaseError::Corrupt)?;
        sqlx::query(
            "UPDATE ironloom.processes SET os_pid=$2,state='running',body=$3 WHERE process_id=$1",
        )
        .bind(id.as_str())
        .bind(i64::from(identity.pid()))
        .bind(body)
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }
    /// Records the exact original Linux namespace init or Mac payload while release is blocked.
    /// Observation retains the original process fence; it never authorizes payload release.
    pub async fn process_stage(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
        stage: &CommandProcessIdentity,
    ) -> Result<(), DatabaseError> {
        let previous = self.process_owned(claim, id).await?;
        let same_platform = matches!(
            (&previous.identity, stage),
            (
                Some(CommandProcessIdentity::Linux { .. }),
                CommandProcessIdentity::Linux { .. }
            ) | (
                Some(CommandProcessIdentity::Mac { .. }),
                CommandProcessIdentity::Mac { .. }
            )
        );
        if !stage.is_valid()
            || stage.boot() != &previous.boot
            || previous.pid == Some(stage.pid())
            || previous.state != ProcessState::Running
            || !same_platform
            || previous.stage.as_ref().is_some_and(|old| old != stage)
        {
            return Err(DatabaseError::Conflict);
        }
        let body = serde_json::to_value(Body {
            worker: previous.worker,
            instance: previous.instance,
            identity: previous.identity,
            stage: Some(stage.clone()),
            cleanup: None,
            launch: previous.launch,
        })
        .map_err(|_| DatabaseError::Corrupt)?;
        sqlx::query("UPDATE ironloom.processes SET body=$2 WHERE process_id=$1")
            .bind(id.as_str())
            .bind(body)
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }
    /// Settles original command cleanup atomically with its platform-tagged receipt, including
    /// after expiry for Linux namespace disappearance. Mac settlement requires the live original
    /// dispatch under these same transaction locks and never becomes Linux proof. A repeated
    /// exact receipt is silent; conflicting platform, terminal outcome or original owner fails.
    pub async fn process_cleanup(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
        receipt: CommandCleanupReceipt,
    ) -> Result<bool, DatabaseError> {
        let previous = self.process_owned(claim, id).await?;
        if !previous
            .identity
            .as_ref()
            .is_some_and(|identity| identity.accepts(receipt))
            || previous.stage.is_none()
            || previous.state.terminal()
                && (previous.state != ProcessState::Stopped || previous.cleanup != Some(receipt))
        {
            return Err(DatabaseError::Conflict);
        }
        if previous.cleanup == Some(receipt) {
            return Ok(false);
        }
        // Mac observation is valid only for the still-live original execution owner.
        // Linux namespace disappearance remains a historical physical fact after expiry.
        if receipt == CommandCleanupReceipt::MacBestEffortObserved {
            self.require_claim(claim).await?;
        }
        let body = serde_json::to_value(Body {
            worker: previous.worker,
            instance: previous.instance,
            identity: previous.identity,
            stage: previous.stage,
            cleanup: Some(receipt),
            launch: previous.launch,
        })
        .map_err(|_| DatabaseError::Corrupt)?;
        sqlx::query("UPDATE ironloom.processes SET state='stopped',body=$2 WHERE process_id=$1")
            .bind(id.as_str())
            .bind(body)
            .execute(&mut *self.tx)
            .await?;
        Ok(true)
    }
    /// Records only original-owner facts, including after expiry; never authorizes another process.
    /// Stopped is written only by process_cleanup with an explicit platform receipt.
    /// Returns whether the locked original observation actually changed.
    pub async fn observe_process(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
        next: ProcessState,
    ) -> Result<bool, DatabaseError> {
        let previous = self.process_owned(claim, id).await?;
        let allowed = if previous.state.terminal() {
            previous.state == next
        } else {
            match next {
                ProcessState::Prepared | ProcessState::Running => false,
                ProcessState::NotStarted => {
                    previous.state == ProcessState::Prepared && previous.pid.is_none()
                }
                ProcessState::Stopped => false,
                ProcessState::CancellationRequested | ProcessState::Uncertain => true,
            }
        };
        if !allowed {
            return Err(DatabaseError::Conflict);
        }
        if previous.state == next {
            return Ok(false);
        }
        sqlx::query("UPDATE ironloom.processes SET state=$2 WHERE process_id=$1")
            .bind(id.as_str())
            .bind(next.name())
            .execute(&mut *self.tx)
            .await?;
        Ok(true)
    }
}
