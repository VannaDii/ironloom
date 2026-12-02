//! One owned active frontier over existing dialogs and delegation records, never another queue.
use super::*;
use assignments::{AssignmentRun, stored_run};
use futures_util::{StreamExt, stream::FuturesUnordered};
use ironloom_models::factory::ToolResultStatus;
use ironloom_queue::factory::ExecutionState;
use ironloom_storage::postgres::dispatch::DispatchLease;
use ironloom_supervisor::tools::WorkflowActionData;
use owner_control::{OwnedControl, OwnerWake};
use roles::{RoleDialog, RoleProviders};

#[derive(Default)]
struct Node {
    delegated: BTreeMap<ToolCallId, WorkerId>,
    completed: Option<String>,
}
struct Work {
    worker: WorkerId,
    call: Option<ToolCallId>,
    selected: bool,
    failed: bool,
    wait_intent: bool,
}
enum Admission {
    Ready {
        call: Option<ToolCallId>,
        wait: bool,
        selected: bool,
    },
    Blocked,
}
enum Stop {
    WaitIntent { worker: WorkerId, call: ToolCallId },
    Human,
    Resources,
    Control,
    Drain,
    Error(ServiceError),
}
enum Observation {
    Work(Work, bool),
    Stopped(Stop),
    Blocked,
}
enum Event {
    Observed(Result<Observation, ServiceError>),
    Step(Work, OwnedTaskResult<RoleStep>),
    Owner,
    Wake(OwnerWake),
    Expired,
}
/// A root report remains a handoff; only a persisted boundary may release the original claim.
pub(super) enum FrontierResult {
    Completed(String),
    Boundary(AssignmentProgress),
}
type Running = FuturesUnordered<BoxFuture<'static, Event>>;

impl FactoryBackend {
    /// Drives admitted siblings through stop/drain boundaries under their shared original owner.
    pub(super) async fn run_role_frontier(
        self: &Arc<Self>,
        claim: &DispatchLease,
        root: &WorkerId,
        providers: &RoleProviders,
        owner: &owner_lease::OwnerLease,
        original: &AssignmentRun,
    ) -> OwnedTaskResult<FrontierResult> {
        let mut reports = Vec::new();
        let result = self
            .run_role_frontier_observations(claim, root, providers, owner, original, &mut reports)
            .await;
        match result {
            Ok(progress) if reports.is_empty() => Ok(progress),
            Ok(_) => Err(OwnedTaskFailure::from_parts(
                ServiceError::Unavailable,
                reports,
            )),
            Err(error) => Err(OwnedTaskFailure::from_parts(error, reports)),
        }
    }

    async fn run_role_frontier_observations(
        self: &Arc<Self>,
        claim: &DispatchLease,
        root: &WorkerId,
        providers: &RoleProviders,
        owner: &owner_lease::OwnerLease,
        original: &AssignmentRun,
        reports: &mut Vec<PendingCommandReport>,
    ) -> Result<FrontierResult, ServiceError> {
        let mut control = OwnedControl::register(self, claim, original).await?;
        let mut nodes = BTreeMap::from([(root.clone(), Node::default())]);
        let mut running = BTreeSet::new();
        let mut jobs = Running::new();
        let mut stop = None;
        let mut watching_owner = true;
        let mut observing = true;
        loop {
            if jobs.is_empty() && (stop.is_some() || !observing) {
                match stop.take() {
                    Some(Stop::Drain) => {
                        observing = true;
                        continue;
                    }
                    Some(Stop::WaitIntent { worker, call }) => {
                        owner.require_active()?;
                        // The first attempted wait may have rolled back because another actual
                        // request/process was still running. Retry only that SAME saved intent,
                        // after every owned sibling reaches its actual observation.
                        self.push_frontier_work(
                            &mut jobs,
                            &mut running,
                            claim,
                            providers,
                            Work {
                                worker: worker.clone(),
                                call: Some(call.clone()),
                                selected: false,
                                failed: false,
                                wait_intent: false,
                            },
                        );
                        stop = Some(Stop::WaitIntent { worker, call });
                    }
                    Some(Stop::Human) => {
                        return Ok(FrontierResult::Boundary(
                            AssignmentProgress::WaitingForHuman,
                        ));
                    }
                    Some(Stop::Resources) => {
                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                        if self.assignment_waited_for_resources(claim).await? {
                            return Ok(FrontierResult::Boundary(
                                AssignmentProgress::WaitingForResources,
                            ));
                        }
                        return Err(ServiceError::Conflict);
                    }
                    Some(Stop::Control) => {
                        if self.reconcile_control_boundary(claim).await?.is_some() {
                            return Ok(FrontierResult::Boundary(AssignmentProgress::Controlled));
                        }
                        return Err(ServiceError::Conflict);
                    }
                    Some(Stop::Error(error)) => {
                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                        if self.assignment_waited_for_resources(claim).await? {
                            return Ok(FrontierResult::Boundary(
                                AssignmentProgress::WaitingForResources,
                            ));
                        }
                        if self.reconcile_control_boundary(claim).await?.is_some() {
                            return Ok(FrontierResult::Boundary(AssignmentProgress::Controlled));
                        }
                        return Err(error);
                    }
                    None => {
                        if let Some(summary) =
                            nodes.get(root).and_then(|node| node.completed.clone())
                        {
                            if nodes.values().any(|node| node.completed.is_none()) {
                                return Err(ServiceError::Conflict);
                            }
                            return Ok(FrontierResult::Completed(summary));
                        }
                        return Err(ServiceError::Conflict);
                    }
                }
            }
            // Read-only scheduling observations advance alongside the existing owned work.
            // A blocked catalog/pool read must not prevent a sibling from completing its
            // actual request or releasing the very transaction the observation needs.
            let event = {
                let observation = self.frontier_observation(claim, original, &nodes, &running);
                tokio::pin!(observation);
                tokio::select! {
                    biased;
                    next=jobs.next(), if !jobs.is_empty()=>{
                        next.ok_or(ServiceError::Unavailable)?
                    },
                    _=owner.lost(), if watching_owner=>Event::Owner,
                    wake=control.next()=>Event::Wake(wake),
                    observed=&mut observation, if stop.is_none() && observing=>Event::Observed(observed),
                }
            };
            let (work, result) = match event {
                Event::Observed(Ok(Observation::Work(work, wait))) => {
                    if let Err(error) = owner.require_active() {
                        stop = Some(Stop::Error(error));
                        continue;
                    }
                    if wait {
                        let Some(call) = work.call.clone() else {
                            stop = Some(Stop::Error(ServiceError::Conflict));
                            continue;
                        };
                        stop = Some(Stop::WaitIntent {
                            worker: work.worker.clone(),
                            call,
                        });
                    }
                    self.push_frontier_work(&mut jobs, &mut running, claim, providers, work);
                    continue;
                }
                Event::Observed(Ok(Observation::Stopped(boundary))) => {
                    stop = Some(boundary);
                    continue;
                }
                Event::Observed(Ok(Observation::Blocked)) => {
                    observing = false;
                    continue;
                }
                Event::Observed(Err(error)) => {
                    stop = Some(Stop::Error(error));
                    continue;
                }
                Event::Owner => {
                    watching_owner = false;
                    if !matches!(stop, Some(Stop::Human | Stop::Resources | Stop::Control)) {
                        stop = Some(Stop::Error(ServiceError::Conflict));
                    }
                    continue;
                }
                Event::Wake(OwnerWake::Recheck) => {
                    observing = true;
                    continue;
                }
                Event::Wake(OwnerWake::Stop) => {
                    if !matches!(stop, Some(Stop::Human | Stop::Resources | Stop::Control)) {
                        stop = Some(Stop::Error(ServiceError::Conflict));
                    }
                    continue;
                }
                Event::Wake(OwnerWake::Expired(expired)) => {
                    if !matches!(stop, Some(Stop::Human | Stop::Resources | Stop::Control)) {
                        stop = Some(Stop::Error(ServiceError::Conflict));
                    }
                    let store = self.store.clone();
                    jobs.push(Box::pin(async move {
                        let _ = store.expire_claim(&expired).await;
                        Event::Expired
                    }));
                    continue;
                }
                Event::Expired => continue,
                Event::Step(work, result) => (work, result),
            };
            observing = true;
            running.remove(&work.worker);
            match result {
                Ok(RoleStep::Response(response)) => {
                    if response.calls.is_empty() {
                        stop = Some(Stop::Error(ServiceError::Validation(
                            validation::ValidationErrors::field(
                                "workflow",
                                "explicit_workflow_action_required",
                            ),
                        )))
                    }
                }
                Ok(RoleStep::Progress) => {
                    if matches!(stop,Some(Stop::WaitIntent{ref worker,..}) if worker==&work.worker)
                    {
                        stop = Some(Stop::Drain)
                    }
                    if work.failed && stop.is_none() {
                        stop = Some(Stop::Drain);
                    }
                }
                Ok(RoleStep::Delegated(child)) => {
                    let Some(call) = work.call else {
                        stop = Some(Stop::Error(ServiceError::Conflict));
                        continue;
                    };
                    if child == work.worker || reaches(&nodes, &child, &work.worker) {
                        stop = Some(Stop::Error(ServiceError::Conflict));
                        continue;
                    }
                    let Some(parent) = nodes.get_mut(&work.worker) else {
                        stop = Some(Stop::Error(ServiceError::Conflict));
                        continue;
                    };
                    parent.delegated.insert(call, child.clone());
                    nodes.entry(child).or_default();
                }
                Ok(RoleStep::Completed(summary)) => {
                    if let Some(node) = nodes.get_mut(&work.worker) {
                        node.completed = Some(summary)
                    } else {
                        stop = Some(Stop::Error(ServiceError::Conflict))
                    }
                }
                Ok(RoleStep::Waiting) => stop = Some(Stop::Human),
                Err(error) => {
                    let (error, pending) = error.into_parts();
                    reports.extend(pending);
                    let waiting = if let Some(Stop::WaitIntent { worker, .. }) = &stop {
                        if worker == &work.worker && matches!(error, ServiceError::Conflict) {
                            work.wait_intent
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if waiting {
                        if jobs.is_empty() {
                            return Err(error);
                        }
                    } else if !matches!(stop, Some(Stop::Human | Stop::Resources | Stop::Control)) {
                        stop = Some(Stop::Error(error));
                    }
                }
            }
        }
    }
    fn push_frontier_work(
        self: &Arc<Self>,
        jobs: &mut Running,
        running: &mut BTreeSet<WorkerId>,
        claim: &DispatchLease,
        providers: &RoleProviders,
        mut work: Work,
    ) {
        running.insert(work.worker.clone());
        let backend = self.clone();
        let claim = claim.clone();
        let providers = RoleProviders {
            adapters: providers.adapters.clone(),
            configured: providers.configured,
        };
        jobs.push(Box::pin(async move {
            let mut result = backend
                .clone()
                .advance_selected_role_call(
                    claim.clone(),
                    work.worker.clone(),
                    providers,
                    if work.selected {
                        work.call.clone()
                    } else {
                        None
                    },
                )
                .await;
            if let Some(call) = &work.call {
                let observed = match &result {
                    Ok(RoleStep::Progress) => backend
                        .frontier_call_failed(&claim, &work.worker, call)
                        .await
                        .map(|failed| {
                            work.failed = failed;
                        }),
                    Err(error) if matches!(error.source_error(), ServiceError::Conflict) => backend
                        .role_has_wait_intent(&claim, &work.worker, call)
                        .await
                        .map(|waiting| {
                            work.wait_intent = waiting;
                        }),
                    _ => Ok(()),
                };
                if let Err(error) = observed {
                    // A later observation failure cannot erase a command's pending report.
                    let pending = match result {
                        Err(original) => original.into_parts().1,
                        Ok(_) => Vec::new(),
                    };
                    result = Err(OwnedTaskFailure::from_parts(error, pending));
                }
            }
            Event::Step(work, result)
        }));
    }
    async fn frontier_observation(
        &self,
        claim: &DispatchLease,
        original: &AssignmentRun,
        nodes: &BTreeMap<WorkerId, Node>,
        running: &BTreeSet<WorkerId>,
    ) -> Result<Observation, ServiceError> {
        if let Some(boundary) = self.frontier_boundary(claim, original).await? {
            return Ok(Observation::Stopped(boundary));
        }
        let mut first = None;
        for (worker, node) in nodes {
            if running.contains(worker) || node.completed.is_some() {
                continue;
            }
            if let Admission::Ready {
                call,
                wait,
                selected,
            } = self.frontier_admission(claim, worker, nodes).await?
            {
                let work = Work {
                    worker: worker.clone(),
                    call,
                    selected,
                    failed: false,
                    wait_intent: false,
                };
                // A newly observed genuine question takes priority over further delegation.
                if wait {
                    return Ok(Observation::Work(work, true));
                }
                if first.is_none() {
                    first = Some(work)
                }
            }
        }
        // Observation can span another controller's transaction; check again at admission.
        if let Some(boundary) = self.frontier_boundary(claim, original).await? {
            return Ok(Observation::Stopped(boundary));
        }
        Ok(first.map_or(Observation::Blocked, |work| Observation::Work(work, false)))
    }
    async fn frontier_dialog(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
    ) -> Result<RoleDialog, ServiceError> {
        let saved = self
            .store
            .get("role_dialog", &actor(worker.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        let dialog: RoleDialog =
            serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)?;
        if saved.project.as_ref() != Some(&claim.project_id)
            || saved.assignment.as_ref() != Some(&claim.assignment_id)
            || dialog.assignment_id != claim.assignment_id
            || dialog.worker_id != *worker
        {
            return Err(ServiceError::Conflict);
        }
        Ok(dialog)
    }
    async fn frontier_admission(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        nodes: &BTreeMap<WorkerId, Node>,
    ) -> Result<Admission, ServiceError> {
        let dialog = self.frontier_dialog(claim, worker).await?;
        let pending = roles::pending_role_calls(&dialog);
        let Some(first) = pending.first() else {
            return Ok(Admission::Ready {
                call: None,
                wait: false,
                selected: false,
            });
        };
        if !role_tools::delegation_call(first) {
            let wait = ironloom_supervisor::tools::action(first).is_ok_and(|action| {
                matches!(
                    &*action,
                    WorkflowActionData::Ask { .. } | WorkflowActionData::Plan { .. }
                )
            });
            return Ok(Admission::Ready {
                call: Some(first.tool_call_id.clone()),
                wait,
                selected: false,
            });
        }
        let node = nodes.get(worker).ok_or(ServiceError::Conflict)?;
        for call in pending
            .iter()
            .take_while(|call| role_tools::delegation_call(call))
        {
            match node.delegated.get(&call.tool_call_id) {
                None => {
                    return Ok(Admission::Ready {
                        call: Some(call.tool_call_id.clone()),
                        wait: false,
                        selected: true,
                    });
                }
                Some(child)
                    if nodes
                        .get(child)
                        .is_some_and(|node| node.completed.is_some()) =>
                {
                    return Ok(Admission::Ready {
                        call: Some(call.tool_call_id.clone()),
                        wait: false,
                        selected: true,
                    });
                }
                Some(_) => {}
            }
        }
        Ok(Admission::Blocked)
    }
    async fn frontier_boundary(
        &self,
        claim: &DispatchLease,
        original: &AssignmentRun,
    ) -> Result<Option<Stop>, ServiceError> {
        // An actual invalidation can supersede this pure observation even if an older grant
        // read is held. Session metadata must not wait for a conversation or external read.
        if self
            .store
            .session_valid_for(&original.origin_session.session_id, &original.operator_id)
            .await
            .map_err(database)?
            .is_none()
        {
            return Err(forbidden());
        }
        let run = stored_run(
            self.store
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        if run.owner_node != claim.node_id
            || run.project_id != claim.project_id
            || run.origin_session != original.origin_session
        {
            return Err(ServiceError::Conflict);
        }
        if run.pause_requested
            || matches!(
                run.state,
                ExecutionState::CancellationRequested
                    | ExecutionState::Paused
                    | ExecutionState::Terminated
            )
        {
            return Ok(Some(Stop::Control));
        }
        self.role_authority(claim, &run).await?;
        match run.state {
            ExecutionState::WaitingForHuman => Ok(Some(Stop::Human)),
            ExecutionState::WaitingForResources => Ok(Some(Stop::Resources)),
            ExecutionState::Queued | ExecutionState::Running => Ok(None),
            _ => Err(ServiceError::Conflict),
        }
    }
    async fn frontier_call_failed(
        &self,
        claim: &DispatchLease,
        worker: &WorkerId,
        call: &ToolCallId,
    ) -> Result<bool, ServiceError> {
        let dialog = self.frontier_dialog(claim, worker).await?;
        Ok(dialog.messages.iter().any(|message| {
            message.tool_result.as_ref().is_some_and(|result| {
                &result.tool_call_id == call && result.status == ToolResultStatus::Failed
            })
        }))
    }
}

fn reaches(nodes: &BTreeMap<WorkerId, Node>, from: &WorkerId, target: &WorkerId) -> bool {
    let mut pending = vec![from];
    let mut seen = BTreeSet::new();
    while let Some(worker) = pending.pop() {
        if worker == target {
            return true;
        }
        if seen.insert(worker)
            && let Some(node) = nodes.get(worker)
        {
            pending.extend(node.delegated.values());
        }
    }
    false
}

#[cfg(test)]
#[path = "role_frontier/tests.rs"]
mod tests;
