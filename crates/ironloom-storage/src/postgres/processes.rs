//! Original process launch intents and observed kernel ownership; expiry never proves termination.
use super::{dispatch::DispatchLease, *};
use ironloom_core::{AssignmentId, Counter, NodeId, WorkerId};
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
    /// Original owned process and its descendants are confirmed stopped.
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
    start: Option<Counter>,
    namespace_pid: Option<u32>,
    namespace_start: Option<Counter>,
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
    /// Kernel process start ticks, distinguishing PID reuse within one boot.
    pub start: Option<Counter>,
    /// Original blocked containment namespace init, captured before payload release.
    pub namespace_pid: Option<u32>,
    /// Exact namespace-init start ticks on the same recorded boot.
    pub namespace_start: Option<Counter>,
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
    if pid.is_some() != body.start.is_some()
        || pid == Some(0)
        || body.namespace_pid.is_some() != body.namespace_start.is_some()
        || body.namespace_pid.is_some_and(|namespace| {
            namespace == 0 || namespace > i32::MAX as u32 || Some(namespace) == pid
        })
        || body.namespace_start.is_some_and(|start| start.get() == 0)
        || body.namespace_pid.is_some() && pid.is_none()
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
        boot: ActorId::new(row.get::<String, _>("boot_identity"))
            .map_err(|_| DatabaseError::Corrupt)?,
        pid,
        start: body.start,
        namespace_pid: body.namespace_pid,
        namespace_start: body.namespace_start,
        state: ProcessState::decode(&row.get::<String, _>("state"))?,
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
            start: None,
            namespace_pid: None,
            namespace_start: None,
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
        pid: u32,
        start: Counter,
    ) -> Result<(), DatabaseError> {
        let previous = self.process_owned(claim, id).await?;
        if pid == 0
            || start.get() == 0
            || previous.state != ProcessState::Prepared
            || previous.pid.is_some()
        {
            return Err(DatabaseError::Conflict);
        }
        let body = serde_json::to_value(Body {
            worker: previous.worker,
            instance: previous.instance,
            start: Some(start),
            namespace_pid: None,
            namespace_start: None,
            launch: previous.launch,
        })
        .map_err(|_| DatabaseError::Corrupt)?;
        sqlx::query(
            "UPDATE ironloom.processes SET os_pid=$2,state='running',body=$3 WHERE process_id=$1",
        )
        .bind(id.as_str())
        .bind(i64::from(pid))
        .bind(body)
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }
    /// Records original namespace-init identity while the payload remains blocked.
    /// Observation retains the original process fence; it never authorizes payload release.
    pub async fn process_namespace(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
        pid: u32,
        start: Counter,
    ) -> Result<(), DatabaseError> {
        let previous = self.process_owned(claim, id).await?;
        if pid == 0
            || pid > i32::MAX as u32
            || start.get() == 0
            || previous.pid == Some(pid)
            || previous.state != ProcessState::Running
            || previous.pid.is_none()
            || previous.namespace_pid.is_some_and(|old| old != pid)
            || previous.namespace_start.is_some_and(|old| old != start)
        {
            return Err(DatabaseError::Conflict);
        }
        let body = serde_json::to_value(Body {
            worker: previous.worker,
            instance: previous.instance,
            start: previous.start,
            namespace_pid: Some(pid),
            namespace_start: Some(start),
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
    /// Records only original-owner facts, including after expiry; never authorizes another process.
    /// Stopped requires owning runtime confirmation for the entire contained process tree.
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
                ProcessState::Stopped => previous.pid.is_some(),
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
