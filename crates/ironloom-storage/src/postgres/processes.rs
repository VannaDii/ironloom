//! Original command operations, independent observations and exact execution-scope settlement.
use super::{dispatch::DispatchLease, *};
use ironloom_core::{
    AssignmentId, CommandCleanupReceipt, CommandExecutionFacts, CommandProcessIdentity,
    CommandStopCause, CommandStreamState, Counter, NodeId, WorkerId,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Physical operation progress; missing closure always remains owned nonterminal work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessState {
    /// Intent committed before creating an operating-system scope.
    Prepared,
    /// Original physical scope exists; the separately recorded release may still be blocked.
    Running,
    /// Owned stopping remains in progress; no timeout/error can manufacture closure.
    CancellationRequested,
    /// Exact original execution scope has authoritatively closed.
    Stopped,
    /// The launcher confirmed no physical scope was ever created.
    NotStarted,
}
impl ProcessState {
    /// Stable current fresh-schema representation.
    pub fn name(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Running => "running",
            Self::CancellationRequested => "cancellation_requested",
            Self::Stopped => "stopped",
            Self::NotStarted => "not_started",
        }
    }
    /// Physical closure or actual no-scope creation permits releasing this operation's paths.
    /// This does not assert usable output, a successful payload or assignment completion.
    pub fn terminal(self) -> bool {
        matches!(self, Self::Stopped | Self::NotStarted)
    }
    fn decode(value: &str) -> Result<Self, DatabaseError> {
        match value {
            "prepared" => Ok(Self::Prepared),
            "running" => Ok(Self::Running),
            "cancellation_requested" => Ok(Self::CancellationRequested),
            "stopped" => Ok(Self::Stopped),
            "not_started" => Ok(Self::NotStarted),
            _ => Err(DatabaseError::Corrupt),
        }
    }
}
/// Durable one-shot payload release progress, distinct from resource release after scope closure.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProcessRelease {
    /// No payload release intent has been admitted.
    NotRequested,
    /// One original release was admitted; a lost response never permits resending it.
    Requested,
    /// The retained original owner observed the release acknowledgement.
    Acknowledged,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    worker: WorkerId,
    instance: ActorId,
    identity: Option<CommandProcessIdentity>,
    stage: Option<CommandProcessIdentity>,
    facts: CommandExecutionFacts,
    release: ProcessRelease,
    accepted_stops: Vec<CommandStopCause>,
    launch: Value,
}
/// Exact original operation facts; reading this record never authorizes a new launch.
pub struct ProcessRecord {
    /// Stable original operation identity.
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
    /// Captured kernel boot identity.
    pub boot: ActorId,
    /// Actual root PID, absent before physical creation.
    pub pid: Option<u32>,
    /// Original platform-tagged root identity.
    pub identity: Option<CommandProcessIdentity>,
    /// Exact staged scope/payload identity before any payload release.
    pub stage: Option<CommandProcessIdentity>,
    /// Independent cumulative payload, output, physical-stop and scope facts.
    pub facts: CommandExecutionFacts,
    /// Original one-shot payload release progress.
    pub release: ProcessRelease,
    /// Distinct durable stop acceptances in transaction order, not physical cause order.
    pub accepted_stops: Vec<CommandStopCause>,
    /// Actual physical operation progress.
    pub state: ProcessState,
    /// Immutable validated original launch request.
    pub launch: Value,
}
impl ProcessRecord {
    /// Reports final operation collection independently from payload success and scope closure.
    pub fn settled(&self) -> bool {
        self.state == ProcessState::NotStarted
            || self.facts.closure.is_some()
                && self.facts.stdout.state != CommandStreamState::Pending
                && self.facts.stderr.state != CommandStreamState::Pending
    }
    fn body(&self) -> Body {
        Body {
            worker: self.worker.clone(),
            instance: self.instance.clone(),
            identity: self.identity.clone(),
            stage: self.stage.clone(),
            facts: self.facts.clone(),
            release: self.release,
            accepted_stops: self.accepted_stops.clone(),
            launch: self.launch.clone(),
        }
    }
}
fn valid_body(body: &Body, pid: Option<u32>, boot: &ActorId, state: ProcessState) -> bool {
    let identities = pid == body.identity.as_ref().map(CommandProcessIdentity::pid)
        && body
            .identity
            .as_ref()
            .is_none_or(|identity| identity.is_valid() && identity.boot() == boot)
        && body.stage.as_ref().is_none_or(|stage| {
            stage.is_valid()
                && stage.boot() == boot
                && Some(stage.pid()) != pid
                && matches!(
                    (&body.identity, stage),
                    (
                        Some(CommandProcessIdentity::Linux { .. }),
                        CommandProcessIdentity::Linux { .. }
                    ) | (
                        Some(CommandProcessIdentity::Mac { .. }),
                        CommandProcessIdentity::Mac { .. }
                    )
                )
        });
    let closure = body
        .facts
        .closure
        .as_ref()
        .is_none_or(|receipt| match receipt {
            CommandCleanupReceipt::LinuxNamespaceGone { namespace } => {
                body.identity
                    .as_ref()
                    .is_some_and(|identity| identity.accepts(receipt))
                    && body.stage.as_ref() == Some(namespace)
            }
            CommandCleanupReceipt::ScopeNotCreated { helper } => {
                body.identity.as_ref() == helper.as_ref()
                    && body.stage.is_none()
                    && body.release == ProcessRelease::NotRequested
                    && body.facts.payload.is_none()
            }
        });
    identities
        && closure
        && body.facts.is_valid()
        && (state == ProcessState::Stopped) == body.facts.closure.is_some()
        && (body.release == ProcessRelease::NotRequested || body.stage.is_some())
        && (body.facts.payload.is_none() || body.release != ProcessRelease::NotRequested)
        && body
            .accepted_stops
            .iter()
            .enumerate()
            .all(|(index, cause)| !body.accepted_stops[..index].contains(cause))
        && (state != ProcessState::NotStarted
            || pid.is_none()
                && body.stage.is_none()
                && body.release == ProcessRelease::NotRequested)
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
    if !valid_body(&body, pid, &boot, state) {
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
        facts: body.facts,
        release: body.release,
        accepted_stops: body.accepted_stops,
        state,
        launch: body.launch,
    })
}
impl Store {
    /// Reads original facts without granting dispatch or replacement authority.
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
    /// Records intent before scope creation. Identical replay is false and must never spawn again.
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
            facts: CommandExecutionFacts::empty(),
            release: ProcessRelease::NotRequested,
            accepted_stops: Vec::new(),
            launch: launch.clone(),
        })
        .map_err(|_| DatabaseError::Corrupt)?;
        let inserted = sqlx::query("INSERT INTO ironloom.processes(process_id,assignment_id,node_id,fence,boot_identity,state,body) VALUES($1,$2,$3,$4,$5,'prepared',$6) ON CONFLICT DO NOTHING")
            .bind(id.as_str()).bind(claim.assignment_id.as_str()).bind(claim.node_id.as_str()).bind(i64::try_from(claim.fence.get()).map_err(|_| DatabaseError::Conflict)?).bind(boot.as_str()).bind(body).execute(&mut *self.tx).await?.rows_affected();
        if inserted == 1 {
            self.process_changes(claim).await?;
            self.require_dispatch(claim).await?;
            return Ok(true);
        }
        let previous = self.process_owned(claim, id).await?;
        if previous.worker != *worker || previous.boot != *boot || previous.launch != *launch {
            return Err(DatabaseError::Conflict);
        }
        Ok(false)
    }
    pub(super) async fn process_owned(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
    ) -> Result<ProcessRecord, DatabaseError> {
        // Keep dispatch -> process lock order without confusing a historical fact with live admission.
        let project: Option<String> = sqlx::query_scalar(
            "SELECT project_id FROM ironloom.dispatch WHERE assignment_id=$1 FOR UPDATE",
        )
        .bind(claim.assignment_id.as_str())
        .fetch_optional(&mut *self.tx)
        .await?;
        if project.as_deref() != Some(claim.project_id.as_str()) {
            return Err(DatabaseError::Conflict);
        }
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
    async fn process_changes(&mut self, claim: &DispatchLease) -> Result<(), DatabaseError> {
        let changes = self.dispatch_changes(&claim.assignment_id).await?;
        self.append_changes(&changes).await?;
        Ok(())
    }
    async fn save_process(
        &mut self,
        claim: &DispatchLease,
        record: &ProcessRecord,
    ) -> Result<(), DatabaseError> {
        let body = record.body();
        if !valid_body(&body, record.pid, &record.boot, record.state) {
            return Err(DatabaseError::Conflict);
        }
        sqlx::query("UPDATE ironloom.processes SET os_pid=$2,state=$3,body=$4 WHERE process_id=$1")
            .bind(record.id.as_str())
            .bind(record.pid.map(i64::from))
            .bind(record.state.name())
            .bind(serde_json::to_value(body).map_err(|_| DatabaseError::Corrupt)?)
            .execute(&mut *self.tx)
            .await?;
        self.process_changes(claim).await
    }
    /// Records the exact newly created root, including after expiry, without authorizing release.
    pub async fn process_started(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
        identity: &CommandProcessIdentity,
    ) -> Result<(), DatabaseError> {
        let mut previous = self.process_owned(claim, id).await?;
        if previous.identity.as_ref() == Some(identity) {
            return Ok(());
        }
        if !identity.is_valid()
            || identity.boot() != &previous.boot
            || !matches!(
                previous.state,
                ProcessState::Prepared | ProcessState::CancellationRequested
            )
            || previous.pid.is_some()
        {
            return Err(DatabaseError::Conflict);
        }
        previous.pid = Some(identity.pid());
        previous.identity = Some(identity.clone());
        if previous.state == ProcessState::Prepared {
            previous.state = ProcessState::Running;
        }
        self.save_process(claim, &previous).await
    }
    /// Records original blocked scope facts without live authority or permission to release payload.
    pub async fn process_stage(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
        stage: &CommandProcessIdentity,
    ) -> Result<(), DatabaseError> {
        let mut previous = self.process_owned(claim, id).await?;
        if previous.stage.as_ref() == Some(stage) {
            return Ok(());
        }
        if previous.stage.is_some() || previous.state.terminal() {
            return Err(DatabaseError::Conflict);
        }
        previous.stage = Some(stage.clone());
        self.save_process(claim, &previous).await
    }
    /// Admits one original payload-release intent. False never permits another physical release.
    /// The retained owner must still serialize actual release against its stop latch after commit.
    pub async fn request_process_release(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
    ) -> Result<bool, DatabaseError> {
        let mut previous = self.process_owned(claim, id).await?;
        if previous.release != ProcessRelease::NotRequested {
            return Ok(false);
        }
        self.require_dispatch(claim).await?;
        if previous.stage.is_none()
            || previous.state != ProcessState::Running
            || !previous.accepted_stops.is_empty()
            || previous.facts.physical_stop.is_some()
        {
            return Err(DatabaseError::Conflict);
        }
        previous.release = ProcessRelease::Requested;
        self.save_process(claim, &previous).await?;
        self.require_dispatch(claim).await?;
        Ok(true)
    }
    /// Records acknowledgement only from the same original release; expiry cannot erase this fact.
    pub async fn acknowledge_process_release(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
    ) -> Result<bool, DatabaseError> {
        let mut previous = self.process_owned(claim, id).await?;
        match previous.release {
            ProcessRelease::NotRequested => return Err(DatabaseError::Conflict),
            ProcessRelease::Acknowledged => return Ok(false),
            ProcessRelease::Requested => {}
        }
        previous.release = ProcessRelease::Acknowledged;
        self.save_process(claim, &previous).await?;
        Ok(true)
    }
    /// Serializes durable stop acceptance with settlement; physical stop must never wait for this IO.
    /// This acceptance order is separate from the original owner's physical stop trigger/order.
    pub async fn request_process_stop(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
        cause: CommandStopCause,
    ) -> Result<bool, DatabaseError> {
        let mut previous = self.process_owned(claim, id).await?;
        if previous.settled() || previous.accepted_stops.contains(&cause) {
            return Ok(false);
        }
        previous.accepted_stops.push(cause);
        if !previous.state.terminal() {
            previous.state = ProcessState::CancellationRequested;
        }
        self.save_process(claim, &previous).await?;
        Ok(true)
    }
    /// Persists cumulative original facts after expiry without admitting effects or workflow advance.
    /// Closure is matched to the exact stored scope; agreeing replay is a silent no-op.
    pub async fn process_facts(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
        facts: &CommandExecutionFacts,
    ) -> Result<bool, DatabaseError> {
        let mut previous = self.process_owned(claim, id).await?;
        if !facts.extends(&previous.facts) {
            return Err(DatabaseError::Conflict);
        }
        if *facts == previous.facts {
            return Ok(false);
        }
        previous.facts = facts.clone();
        if facts.closure.is_some() {
            previous.state = ProcessState::Stopped;
        } else if !previous.state.terminal()
            && (facts.physical_stop.is_some() || !facts.scope_errors.is_empty())
        {
            previous.state = ProcessState::CancellationRequested;
        }
        self.save_process(claim, &previous).await?;
        Ok(true)
    }
    /// Records actual no-created-scope, or an owned stop request; neither implies payload failure.
    /// Authoritative physical closure is recorded only through exact cumulative process_facts.
    pub async fn observe_process(
        &mut self,
        claim: &DispatchLease,
        id: &ActorId,
        next: ProcessState,
    ) -> Result<bool, DatabaseError> {
        let mut previous = self.process_owned(claim, id).await?;
        if previous.state == next {
            return Ok(false);
        }
        if previous.state.terminal()
            || !matches!(
                next,
                ProcessState::NotStarted | ProcessState::CancellationRequested
            )
            || next == ProcessState::NotStarted
                && (!matches!(
                    previous.state,
                    ProcessState::Prepared | ProcessState::CancellationRequested
                ) || previous.identity.is_some())
        {
            return Err(DatabaseError::Conflict);
        }
        previous.state = next;
        if next == ProcessState::NotStarted {
            previous.facts.stdout.state = CommandStreamState::Complete;
            previous.facts.stderr.state = CommandStreamState::Complete;
        }
        self.save_process(claim, &previous).await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn body() -> Body {
        Body {
            worker: WorkerId::new("worker").unwrap(),
            instance: ActorId::new("instance").unwrap(),
            identity: Some(CommandProcessIdentity::Linux {
                boot: ActorId::new("boot").unwrap(),
                pid: 10,
                start: Counter::new(1),
            }),
            stage: Some(CommandProcessIdentity::Linux {
                boot: ActorId::new("boot").unwrap(),
                pid: 11,
                start: Counter::new(2),
            }),
            facts: CommandExecutionFacts::empty(),
            release: ProcessRelease::NotRequested,
            accepted_stops: Vec::new(),
            launch: serde_json::json!({}),
        }
    }
    #[test]
    fn no_scope_receipt_requires_exact_helper_and_no_stage_release_or_payload() {
        let mut body = body();
        body.stage = None;
        body.facts.closure = Some(CommandCleanupReceipt::ScopeNotCreated {
            helper: body.identity.clone(),
        });
        let boot = ActorId::new("boot").unwrap();
        assert!(valid_body(&body, Some(10), &boot, ProcessState::Stopped));
        body.facts.stdout.state = CommandStreamState::Failed {
            error: ironloom_core::CommandStreamError::Read,
        };
        assert!(valid_body(&body, Some(10), &boot, ProcessState::Stopped));
        body.stage = self::body().stage;
        assert!(!valid_body(&body, Some(10), &boot, ProcessState::Stopped));
        body.stage = None;
        body.release = ProcessRelease::Requested;
        assert!(!valid_body(&body, Some(10), &boot, ProcessState::Stopped));
        body.release = ProcessRelease::NotRequested;
        body.facts.payload = Some(ironloom_core::CommandPayloadExit::Code { code: 0 });
        assert!(!valid_body(&body, Some(10), &boot, ProcessState::Stopped));
        body.facts.payload = None;
        body.facts.closure = Some(CommandCleanupReceipt::ScopeNotCreated {
            helper: Some(CommandProcessIdentity::Linux {
                boot: boot.clone(),
                pid: 10,
                start: Counter::new(99),
            }),
        });
        assert!(!valid_body(&body, Some(10), &boot, ProcessState::Stopped));
    }
    #[test]
    fn identityless_reap_requires_no_saved_root_stage_release_or_payload() {
        let mut body = body();
        let boot = ActorId::new("boot").unwrap();
        body.stage = None;
        body.identity = None;
        body.facts.closure = Some(CommandCleanupReceipt::ScopeNotCreated { helper: None });
        assert!(valid_body(&body, None, &boot, ProcessState::Stopped));
        body.facts.stdout.state = CommandStreamState::Failed {
            error: ironloom_core::CommandStreamError::Read,
        };
        assert!(valid_body(&body, None, &boot, ProcessState::Stopped));
        body.identity = self::body().identity;
        assert!(!valid_body(&body, Some(10), &boot, ProcessState::Stopped));
        body.identity = None;
        body.stage = self::body().stage;
        assert!(!valid_body(&body, None, &boot, ProcessState::Stopped));
        body.stage = None;
        body.release = ProcessRelease::Requested;
        assert!(!valid_body(&body, None, &boot, ProcessState::Stopped));
        body.release = ProcessRelease::NotRequested;
        body.facts.payload = Some(ironloom_core::CommandPayloadExit::Code { code: 0 });
        assert!(!valid_body(&body, None, &boot, ProcessState::Stopped));
    }
    #[test]
    fn closure_requires_exact_original_scope_but_not_payload_or_complete_output() {
        let mut body = body();
        body.facts.closure = Some(CommandCleanupReceipt::LinuxNamespaceGone {
            namespace: body.stage.clone().unwrap(),
        });
        assert!(valid_body(
            &body,
            Some(10),
            &ActorId::new("boot").unwrap(),
            ProcessState::Stopped
        ));
        body.facts.closure = Some(CommandCleanupReceipt::LinuxNamespaceGone {
            namespace: body.identity.clone().unwrap(),
        });
        assert!(!valid_body(
            &body,
            Some(10),
            &ActorId::new("boot").unwrap(),
            ProcessState::Stopped
        ));
    }
    #[test]
    fn release_cannot_exist_without_staged_scope_and_stop_acceptances_are_distinct() {
        let mut body = body();
        body.release = ProcessRelease::Requested;
        body.stage = None;
        assert!(!valid_body(
            &body,
            Some(10),
            &ActorId::new("boot").unwrap(),
            ProcessState::Running
        ));
        body = self::body();
        body.accepted_stops = vec![
            CommandStopCause::Cancellation,
            CommandStopCause::Cancellation,
        ];
        assert!(!valid_body(
            &body,
            Some(10),
            &ActorId::new("boot").unwrap(),
            ProcessState::Running
        ));
    }
}
