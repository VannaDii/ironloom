//! Linux node queue composition over existing durable claims and owned assignment tasks.
use super::*;
use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
use ironloom_storage::postgres::{
    changes::{ChangeDelivery, ChangeSubscription},
    dispatch::DispatchLease,
};
use tokio::{sync::watch, task::JoinHandle};

type ClaimKey = (AssignmentId, ProjectId, NodeId, ActorId, Counter);

fn claim_key(claim: &DispatchLease) -> ClaimKey {
    (
        claim.assignment_id.clone(),
        claim.project_id.clone(),
        claim.node_id.clone(),
        claim.instance.clone(),
        claim.fence,
    )
}

type AssignmentTask = JoinHandle<Result<AssignmentProgress, ServiceError>>;

/// Runtime-owned admission and drain handle. Drop signals stop; only `finish` awaits cleanup.
pub struct NodeDispatch {
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<Result<(), ServiceError>>>,
}
impl NodeDispatch {
    /// Requests stop without detaching or claiming completion of owned cleanup.
    pub fn request_stop(&self) {
        self.stop.send_replace(true);
    }

    /// Shares the existing service shutdown signal without transferring task ownership.
    pub(crate) fn stop_signal(&self) -> watch::Sender<bool> {
        self.stop.clone()
    }

    /// Stops admission and joins all original assignment and fencing work without a timeout proof.
    pub async fn finish(mut self) -> Result<(), ServiceError> {
        self.request_stop();
        self.task
            .take()
            .ok_or(ServiceError::Unavailable)?
            .await
            .map_err(|_| ServiceError::Unavailable)?
    }
}

impl Drop for NodeDispatch {
    fn drop(&mut self) {
        self.request_stop();
    }
}

impl FactoryBackend {
    /// Registers this node before inspecting its queue, then owns Linux finalization tasks.
    /// Typed handoffs retain their existing durable state and never imply completion or delivery.
    pub async fn start_node_dispatch(self: &Arc<Self>) -> Result<NodeDispatch, ServiceError> {
        let changes = self
            .store
            .subscribe_current_changes(ChangeScope::Node(self.infrastructure.node_id.clone()))
            .await
            .map_err(database)?;
        let (stop, stopping) = watch::channel(false);
        let service = self.clone();
        let task = tokio::spawn(async move {
            let launcher = service.clone();
            run(
                service.store.clone(),
                service.infrastructure.node_id.clone(),
                actor(&uuid::Uuid::new_v4().to_string())?,
                changes,
                stopping,
                move |claim| {
                    launcher
                        .clone()
                        .start_configured_assignment_finalization(claim)
                },
            )
            .await
        });
        Ok(NodeDispatch {
            stop,
            task: Some(task),
        })
    }
}

enum Work {
    Claimed(Result<Option<DispatchLease>, DatabaseError>),
    Finished(
        DispatchLease,
        Result<Result<AssignmentProgress, ServiceError>, tokio::task::JoinError>,
    ),
    Fenced(Result<(), DatabaseError>),
}

fn fence(
    work: &mut FuturesUnordered<BoxFuture<'static, Work>>,
    store: &Store,
    claim: DispatchLease,
) {
    let store = store.clone();
    work.push(async move { Work::Fenced(store.uncertain_claim(&claim).await) }.boxed());
}

async fn run(
    store: Store,
    node: NodeId,
    instance: ActorId,
    mut changes: ChangeSubscription,
    mut stop: watch::Receiver<bool>,
    launch: impl Fn(DispatchLease) -> AssignmentTask,
) -> Result<(), ServiceError> {
    let mut work = FuturesUnordered::new();
    let mut active = BTreeMap::<ClaimKey, DispatchLease>::new();
    let mut scanning = true;
    let mut claiming = false;
    let mut changed_while_claiming = false;
    let mut stopping = false;
    let mut failure = None;
    loop {
        if !stopping && (*stop.borrow() || stop.has_changed().is_err()) {
            stopping = true;
            for claim in active.values() {
                fence(&mut work, &store, claim.clone());
            }
        }
        if stopping && work.is_empty() {
            return failure.map_or(Ok(()), Err);
        }
        if !stopping && scanning && !claiming {
            let store = store.clone();
            let node = node.clone();
            let instance = instance.clone();
            work.push(
                async move {
                    Work::Claimed(
                        store
                            .claim_next(&node, &instance, owner_lease::OWNER_TTL)
                            .await,
                    )
                }
                .boxed(),
            );
            claiming = true;
            changed_while_claiming = false;
        }
        tokio::select! {
            _ = stop.changed(), if !stopping => {},
            event = changes.next(), if !stopping => {
                match event {
                    Ok(ChangeDelivery::Change(_)) | Ok(ChangeDelivery::ResyncRequired(_)) => {
                        scanning = true;
                        changed_while_claiming = claiming;
                    }
                    Err(_) => {
                        failure = Some(ServiceError::Unavailable);
                        stopping = true;
                        for claim in active.values() {
                            fence(&mut work, &store, claim.clone());
                        }
                    }
                }
            },
            Some(event) = work.next(), if !work.is_empty() => match event {
                Work::Claimed(result) => {
                    claiming = false;
                    // An already committed claim remains owned if stop raced its receipt.
                    if !stopping && (*stop.borrow() || stop.has_changed().is_err()) {
                        stopping = true;
                        for claim in active.values() {
                            fence(&mut work, &store, claim.clone());
                        }
                    }
                    match result {
                        Ok(Some(claim)) if stopping => fence(&mut work, &store, claim),
                        Ok(Some(claim)) => {
                            active.insert(claim_key(&claim), claim.clone());
                            let task = launch(claim.clone());
                            work.push(async move { Work::Finished(claim, task.await) }.boxed());
                        }
                        Ok(None) => scanning = changed_while_claiming,
                        Err(_) => {
                            failure = Some(ServiceError::Unavailable);
                            stopping = true;
                            for claim in active.values() {
                                fence(&mut work, &store, claim.clone());
                            }
                        }
                    }
                }
                Work::Finished(claim, result) => {
                    active.remove(&claim_key(&claim));
                    let boundary = matches!(result, Ok(Ok(
                        AssignmentProgress::WaitingForHuman
                        | AssignmentProgress::WaitingForResources
                        | AssignmentProgress::Controlled
                        | AssignmentProgress::Finalization(_)
                        | AssignmentProgress::Delivered(_)
                    )));
                    // Stop already scheduled exactly one fence for every active original claim.
                    if !stopping && !boundary {
                        fence(&mut work, &store, claim);
                    }
                }
                Work::Fenced(Ok(()) | Err(DatabaseError::Conflict)) => {},
                Work::Fenced(Err(_)) => {
                    failure = Some(ServiceError::Unavailable);
                    if !stopping {
                        stopping = true;
                        for claim in active.values() {
                            fence(&mut work, &store, claim.clone());
                        }
                    }
                }
            },
        }
    }
}

#[cfg(test)]
#[path = "node_dispatch_tests.rs"]
mod tests;
