//! Owned provider-response execution; supervisor validation precedes durable observations and tools.
use super::*;
use assignments::{AssignmentRun, stored_run};
use ironloom_models::{factory::InferenceRequest, providers::Provider};
use ironloom_queue::factory::ExecutionState;
use ironloom_storage::postgres::{dispatch::DispatchLease, requests::InferenceState};
use ironloom_supervisor::response::{CompletedResponse, ResponseAccumulator};
use ironloom_workers::factory::{StreamKind, WorkerEvent};
use std::time::Duration;
use tracing::{Instrument, instrument::WithSubscriber};

const RESPONSE_OBSERVATION_BUFFER: usize = 64;
const REPETITION_STOP_REASON: &str = "repetition_window_exceeded";

#[derive(Clone)]
struct ResponseExecution {
    claim: DispatchLease,
    run: AssignmentRun,
    role: ActorId,
    request: InferenceRequest,
    owner: owner_lease::LeaseWatch,
}

struct ResponseObservation {
    index: u64,
    state: InferenceState,
    event: Option<WorkerEvent>,
    message: Option<ironloom_models::factory::InferenceMessage>,
    usage: Option<ironloom_observability::factory::Usage>,
}

impl FactoryBackend {
    /// Starts an owned response task independent from HTTP/SSE readers and awaiting caller lifetime.
    /// Configured provider identity is exact; completion authorizes no tool or assignment transition.
    pub fn start_response(
        self: Arc<Self>,
        claim: DispatchLease,
        role: ActorId,
        request: InferenceRequest,
        providers: BTreeMap<ActorId, Arc<dyn Provider>>,
    ) -> tokio::task::JoinHandle<Result<CompletedResponse, ServiceError>> {
        let span = telemetry::response(&claim, &role, &request);
        tokio::spawn(
            async move {
                let measurement =
                    ironloom_observability::telemetry::Operation::start(telemetry::INFERENCE);
                if let Some(run) = self.record_claim_context(&claim).await {
                    telemetry::record_worker(&run, &role, &request.worker_id);
                }
                let owner = match self.owner_leases.acquire(&self.store, &claim).await {
                    Ok(owner) => owner,
                    Err(error) => {
                        telemetry::finish::<()>(measurement, &Err(error.clone()));
                        return Err(error);
                    }
                };
                let result = async {
                    owner.require_active()?;
                    let provider = providers
                        .get(&request.selection.provider)
                        .ok_or(ServiceError::Unavailable)?;
                    // Only the task that newly prepared this request owns its cleanup. A duplicate
                    // admission failure must never cancel or fence the original active response.
                    let original = stored_run(
                        self.store
                            .get("assignment", &actor(claim.assignment_id.as_str())?)
                            .await
                            .map_err(database)?
                            .ok_or(ServiceError::Unavailable)?,
                        &claim.assignment_id,
                    )?;
                    let control =
                        owner_control::OwnedControl::register(&self, &claim, &original).await?;
                    self.authorize_response_worker(&claim, &role, &request)
                        .await?;
                    let run = self.prepare_response(&claim, &role, &request).await?;
                    self.record_project_name(&run).await;
                    telemetry::record_worker(&run, &role, &request.worker_id);
                    telemetry::record_selection(&request.selection);
                    self.record_worker_task(&run, &request.worker_id).await;
                    let (finished, completion) = tokio::sync::oneshot::channel::<()>();
                    let (stop, stopped) = tokio::sync::watch::channel(false);
                    let cutoff = self.clone().maintain_response(
                        ResponseExecution {
                            claim: claim.clone(),
                            run: run.clone(),
                            role: role.clone(),
                            request: request.clone(),
                            owner: owner.watch(),
                        },
                        provider.clone(),
                        control,
                        stop,
                        completion,
                    );
                    let result = self
                        .drive_response(&claim, &run, &request, provider, &owner, stopped)
                        .await;
                    if result.is_err() {
                        // An admission rejection before preparation creates no uncertain external work.
                        // Once prepared, failure/EOF never supplies stop proof or permission to retry.
                        let uncertain = self
                            .store
                            .inference_record(&request.inference_id)
                            .await
                            .map(|record| {
                                record.is_some_and(|record| {
                                    !record.state.terminal()
                                        && record.instance == claim.instance
                                        && record.fence == claim.fence
                                })
                            })
                            .unwrap_or(true);
                        if uncertain {
                            let _ = tokio::join!(
                                self.record_response_cancel(&claim, &run, &request),
                                provider.cancel(request.inference_id.clone())
                            );
                            let _ = self.store.uncertain_claim(&claim).await;
                        }
                    }
                    let _ = finished.send(());
                    let _ = cutoff.await;
                    result
                }
                .await;
                owner.finish().await;
                telemetry::finish(measurement, &result);
                result
            }
            .instrument(span)
            .with_current_subscriber(),
        )
    }
    async fn drive_response(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        request: &InferenceRequest,
        provider: &Arc<dyn Provider>,
        owner: &owner_lease::OwnerLease,
        mut stopped: tokio::sync::watch::Receiver<bool>,
    ) -> Result<CompletedResponse, ServiceError> {
        let mut stop = None;
        // This is a bounded local I/O buffer, not a new durable work queue. Original observation
        // indices and receipt ordering are unchanged; saturation retains backpressure.
        let (observations, mut incoming) =
            tokio::sync::mpsc::channel::<ResponseObservation>(RESPONSE_OBSERVATION_BUFFER);
        let service = self.clone();
        let original = claim.clone();
        let assignment = run.clone();
        let inference = request.clone();
        let mut writer = tokio::spawn(
            async move {
                while let Some(observation) = incoming.recv().await {
                    service
                        .response_observation(&original, &assignment, &inference, observation)
                        .await?;
                }
                Ok::<(), ServiceError>(())
            }
            .in_current_span()
            .with_current_subscriber(),
        );
        let mut writer_result = None;
        let result=async {
        let mut response = ResponseAccumulator::new(request);
        let mut repetition = false;
        let deadline = tokio::time::sleep(Duration::from_millis(
            request.controls.max_duration_ms.get(),
        ));
        tokio::pin!(deadline);
        // The independent registered monitor can stop opening even while its credential guard
        // or an older pure permission observation waits. Dropping opening releases that guard.
        // Preparation may outlive the shared owner while retaining its dispatch lock.
        // A newly spawned monitor is not an admission guard; use the existing no-opening
        // cancellation/uncertainty path if the original owner has already latched loss.
        let opened = if owner.require_active().is_err() {
            Ok(None)
        } else {
            let opening = provider.stream(request.clone());
            tokio::pin!(opening);
            tokio::select! {
                biased;
                _=async {if !*stopped.borrow() {let _=stopped.changed().await;}}=>Ok(None),
                result=&mut writer=>{writer_result=Some(result);Err(ServiceError::Unavailable)},
                result = &mut opening => result.map(Some).map_err(|_|ServiceError::Unavailable),
                _ = &mut deadline => Ok(None),
            }
        };
        let mut stream = match opened {
            Ok(Some(stream)) => stream,
            Ok(None) => {
                stop=Some(self.begin_response_cancel(claim,run,request,provider));
                observations.send(ResponseObservation {
                        index: 0,
                        state: InferenceState::Uncertain,
                        event: None,
                        message: None,
                        usage: None,
                    },
                ).await.map_err(|_|ServiceError::Unavailable)?;
                return Err(ServiceError::Unavailable);
            }
            Err(error) => {
                observations.send(ResponseObservation {
                        index: 0,
                        state: InferenceState::Uncertain,
                        event: None,
                        message: None,
                        usage: None,
                    },
                ).await.map_err(|_|ServiceError::Unavailable)?;
                return Err(error);
            }
        };
        let mut index = 0u64;
        loop {
            let event = tokio::select! {
                event = stream.recv() => event,
                result=&mut writer=>{writer_result=Some(result);return Err(ServiceError::Unavailable);},
                _=stopped.changed(), if stop.is_none()=>{
                    stop=Some(self.begin_response_cancel(claim,run,request,provider));
                    continue;
                },
                _ = &mut deadline => {
                    if stop.is_none() {stop=Some(self.begin_response_cancel(claim,run,request,provider));}
                    observations.send(ResponseObservation { index, state:InferenceState::Uncertain, event:None, message:response.message().map_err(ServiceError::Validation)?, usage:response.usage().cloned() }).await.map_err(|_|ServiceError::Unavailable)?;
                    return Err(ServiceError::Unavailable);
                }
            };
            let Some(event) = event else {
                observations.send(ResponseObservation {
                        index,
                        state: InferenceState::Uncertain,
                        event: None,
                        message: response.message().map_err(ServiceError::Validation)?,
                        usage: response.usage().cloned(),
                    },
                ).await.map_err(|_|ServiceError::Unavailable)?;
                return Err(ServiceError::Unavailable);
            };
            let terminal = match response.observe(&event) {
                Ok(terminal) => terminal,
                Err(error) => {
                    if stop.is_none() {stop=Some(self.begin_response_cancel(claim,run,request,provider));}
                    observations.send(ResponseObservation {
                            index,
                            state: InferenceState::Uncertain,
                            event: None,
                            message: None,
                            usage: response.usage().cloned(),
                        },
                    ).await.map_err(|_|ServiceError::Unavailable)?;
                    return Err(ServiceError::Validation(error));
                }
            };
            let detected = !terminal && !repetition && response.repetition_detected();
            if detected {
                repetition = true;
                if stop.is_none() {stop=Some(self.begin_response_cancel(claim,run,request,provider));}
            }
            let state = match event.kind {
                StreamKind::Completed => InferenceState::Completed,
                StreamKind::TerminationConfirmed => InferenceState::TerminationConfirmed,
                StreamKind::Failed => InferenceState::Uncertain,
                _ => InferenceState::Running,
            };
            observations.send(ResponseObservation {
                    index,
                    state,
                    event: Some(event),
                    message: response.message().map_err(ServiceError::Validation)?,
                    usage: response.usage().cloned(),
                },
            ).await.map_err(|_|ServiceError::Unavailable)?;
            index = index.checked_add(1).ok_or(ServiceError::Conflict)?;
            if detected {
                let event = WorkerEvent::new(ironloom_workers::factory::WorkerEventData {
                    worker_id: request.worker_id.clone(), turn_id: request.turn_id.clone(),
                    item_id: request.item_id.clone(), assignment_id: request.assignment_id.clone(),
                    inference_id: Some(request.inference_id.clone()), tool_call_id: None,
                    kind: StreamKind::Progress, text: REPETITION_STOP_REASON.into(),
                    usage: None, state: None,
                }).map_err(ServiceError::Validation)?;
                observations.send(ResponseObservation {
                    index, state: InferenceState::Running, event: Some(event),
                    message: response.message().map_err(ServiceError::Validation)?,
                    usage: response.usage().cloned(),
                }).await.map_err(|_|ServiceError::Unavailable)?;
                index = index.checked_add(1).ok_or(ServiceError::Conflict)?;
            }
            if terminal {
                if repetition {
                    return Err(ServiceError::Validation(validation::ValidationErrors::field("repetition_window", REPETITION_STOP_REASON)));
                }
                return response.finish().map_err(ServiceError::Validation);
            }
        }
        }.await;
        drop(observations);
        // Actual terminal reception alone does not finish the owner: preserve ordered durable
        // observations first, including while a receipt is held or the HTTP caller has gone.
        let persisted = match writer_result {
            Some(result) => result,
            None => writer.await,
        }
        .map_err(|_| ServiceError::Unavailable)
        .and_then(|result| result);
        if persisted.is_err() && stop.is_none() {
            stop = Some(self.begin_response_cancel(claim, run, request, provider));
        }
        if let Some(stop) = stop {
            let _ = stop.await;
        }
        persisted?;
        result
    }
    fn maintain_response(
        self: Arc<Self>,
        execution: ResponseExecution,
        provider: Arc<dyn Provider>,
        mut control: owner_control::OwnedControl,
        stop: tokio::sync::watch::Sender<bool>,
        mut completion: tokio::sync::oneshot::Receiver<()>,
    ) -> tokio::task::JoinHandle<()> {
        use futures_util::FutureExt;
        tokio::spawn(async move {
            let deadline = tokio::time::Instant::now()
                + Duration::from_millis(execution.request.controls.max_duration_ms.get());
            let mut guard: Option<BoxFuture<'static, Result<(), ServiceError>>> = None;
            let mut dirty = true;
            let mut cancellation = None;
            let mut task_lost = false;
            loop {
                if dirty && cancellation.is_none() {
                    dirty = false;
                    drop(guard.take());
                    let service = self.clone();
                    let current = execution.clone();
                    guard = Some(
                        async move { service.observe_response_control(&current).await }.boxed(),
                    );
                }
                let stopping = tokio::select! {
                    result=&mut completion=>{
                        if result.is_ok() {break;}
                        task_lost=true;
                        true
                    },
                    _=execution.owner.lost(), if cancellation.is_none()=>true,
                    _=tokio::time::sleep_until(deadline), if cancellation.is_none()=>true,
                    wake=control.next(), if cancellation.is_none()=>match wake {
                        owner_control::OwnerWake::Recheck=>{dirty=true;false},
                        owner_control::OwnerWake::Stop=>true,
                        owner_control::OwnerWake::Expired(_)=>true,
                    },
                    result=async {match &mut guard {Some(guard)=>guard.await,None=>std::future::pending().await}}=>{guard=None;result.is_err()},
                };
                if stopping && cancellation.is_none() {
                    drop(guard.take());
                    stop.send_replace(true);
                    cancellation = Some(self.begin_response_cancel(
                        &execution.claim,
                        &execution.run,
                        &execution.request,
                        &provider,
                    ));
                }
                if task_lost {
                    break;
                }
            }
            drop(guard);
            if let Some(cancellation) = cancellation {
                let _ = cancellation.await;
            }
        }.in_current_span().with_current_subscriber())
    }
    // These are one-shot observations after an actual invalidation, never admission. Read current
    // session/control metadata before external authority, without retaining admission locks.
    async fn observe_response_control(
        &self,
        execution: &ResponseExecution,
    ) -> Result<(), ServiceError> {
        let ResponseExecution {
            claim,
            run: original,
            role,
            request,
            ..
        } = execution;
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
        if run.project_id != original.project_id
            || run.owner_node != claim.node_id
            || run.origin_session != original.origin_session
            || run.conversation_id != original.conversation_id
            || run.turn_id != request.turn_id
            || run.pause_requested
            || run.state != ExecutionState::Running
            || !run.next_roles.contains(role)
        {
            return Err(ServiceError::Conflict);
        }
        let snapshot = conversations::stored_snapshot(
            self.store
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.conversation_id,
        )?;
        if snapshot.active_assignment_id.as_ref() != Some(&run.assignment_id)
            || snapshot.session.active_turn_id.as_ref() != Some(&run.turn_id)
            || !snapshot.pending_questions.is_empty()
        {
            return Err(ServiceError::Conflict);
        }
        if let Some(saved) = self
            .store
            .get("role_dialog", &actor(request.worker_id.as_str())?)
            .await
            .map_err(database)?
        {
            let dialog: roles::RoleDialog = read(saved.body)?;
            if let Some(context) = dialog
                .request_context
                .as_ref()
                .filter(|context| context.inference == request.inference_id)
                && (context.plan != snapshot.plan || context.approval != snapshot.approval)
            {
                return Err(ServiceError::Conflict);
            }
        }
        let (global, local) = self.configuration_records(Some(&run.project_id)).await?;
        let worker = self
            .store
            .get("role_worker", &actor(request.worker_id.as_str())?)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        if worker.project.as_ref() != Some(&run.project_id)
            || worker.assignment.as_ref() != Some(&run.assignment_id)
            || worker.body
                != serde_json::json!({"worker_id":request.worker_id,"assignment_id":run.assignment_id,"role_id":role,"profile_id":request.selection.profile_id})
        {
            return Err(ServiceError::Conflict);
        }
        let (configured, profile) =
            ironloom_supervisor::workflow::configured_role(&run.roles, &run.models, role)
                .map_err(ServiceError::Validation)?;
        let copy = self
            .store
            .get(
                "instruction_copy",
                &actor(&format!(
                    "{}:{}",
                    run.assignment_id.as_str(),
                    configured.instructions_id.as_str()
                ))?,
            )
            .await
            .map_err(database)?
            .ok_or(ServiceError::Conflict)?;
        let copy: ironloom_process_graph::factory::InstructionCopy = read(copy.body)?;
        let developer = request
            .messages
            .iter()
            .filter(|message| message.role == ironloom_models::factory::MessageRole::Developer)
            .collect::<Vec<_>>();
        if copy.assignment_id != run.assignment_id
            || copy.instruction_id != configured.instructions_id
            || developer.len() != 1
            || developer[0].text.as_ref() != Some(&copy.content)
        {
            return Err(ServiceError::Conflict);
        }
        self.role_authority(claim, &run).await?;
        self.require_worker(
            &run.operator_id,
            &request.worker_id,
            &run.assignment_id,
            &run.project_id,
        )
        .await?;
        let current = self
            .effective_configuration(
                &run.operator_id,
                Some(&run.project_id),
                global.as_ref(),
                local.as_ref(),
                None,
            )
            .await?;
        let (live_role, live_profile) =
            ironloom_supervisor::workflow::configured_role(&current.roles, &current.models, role)
                .map_err(ServiceError::Validation)?;
        if profile != live_profile
            || configured.reasoning_effort != live_role.reasoning_effort
            || request.selection.profile_id != profile.profile_id
            || request.controls != profile.generation_controls
        {
            return Err(ServiceError::Conflict);
        }
        if let Some(credential) = &request.selection.credential_id {
            self.require(
                &run.operator_id,
                Resource::new(ResourceData {
                    kind: ResourceKind::Credential,
                    id: actor(credential.as_str())?,
                    project_id: None,
                })
                .map_err(ServiceError::Validation)?,
                Permission::UseCredential,
            )
            .await?;
        }
        self.store.observe_claim(claim).await.map_err(database)?;
        Ok(())
    }
    fn begin_response_cancel(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        request: &InferenceRequest,
        provider: &Arc<dyn Provider>,
    ) -> tokio::task::JoinHandle<()> {
        let service = self.clone();
        let claim = claim.clone();
        let run = run.clone();
        let request = request.clone();
        let provider = provider.clone();
        tokio::spawn(
            async move {
                // Database persistence cannot delay the real provider stop request. Neither result
                // alone proves termination; original stream terminal/uncertainty rules still apply.
                let timing = ironloom_observability::telemetry::Operation::start(
                    telemetry::INFERENCE_CANCEL,
                );
                let (receipt, stop) = tokio::join!(
                    service.record_response_cancel(&claim, &run, &request),
                    provider.cancel(request.inference_id.clone())
                );
                if receipt.is_ok() && stop.is_ok() {
                    timing.cancelled();
                } else {
                    timing.failed("cancellation_unconfirmed");
                }
            }
            .in_current_span()
            .with_current_subscriber(),
        )
    }
    async fn record_response_cancel(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        request: &InferenceRequest,
    ) -> Result<(), ServiceError> {
        let command = CommandId::new(format!(
            "inference-{}-cancel",
            request.inference_id.as_str()
        ))
        .map_err(|_| ServiceError::Unavailable)?;
        let outcome = serde_json::json!({"inference_id":request.inference_id,"instance":claim.instance,"fence":claim.fence,"cancellation_requested":true});
        let operation = self
            .store
            .begin(
                &run.operator_id,
                &command,
                &outcome,
                &actor(&format!("conversation:{}", run.conversation_id.as_str()))?,
            )
            .await
            .map_err(database)?;
        let Operation::Write(mut batch) = operation else {
            return Ok(());
        };
        batch
            .observe_inference(
                claim,
                &request.inference_id,
                InferenceState::CancellationRequested,
                Some(&outcome),
            )
            .await
            .map_err(database)?;
        (*batch).commit(&outcome).await.map_err(database)?;
        Ok(())
    }
    async fn prepare_response(
        &self,
        claim: &DispatchLease,
        role: &ActorId,
        request: &InferenceRequest,
    ) -> Result<AssignmentRun, ServiceError> {
        let original = stored_run(
            self.store
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        if original.owner_node != self.infrastructure.node_id
            || original.owner_node != claim.node_id
            || original.project_id != claim.project_id
            || request.assignment_id != claim.assignment_id
            || request.turn_id != original.turn_id
        {
            return Err(forbidden());
        }
        // Resolve local provenance under its existing short authority transaction before opening
        // the command transaction. Opening later rechecks the captured current binding again.
        let local_selection = if request.selection.engine.is_some() {
            let binding = Box::pin(self.bind_engine_request(
                original.origin_session.clone(),
                claim.clone(),
                request.worker_id.clone(),
                role.clone(),
            ))
            .await?;
            Some(binding.load)
        } else {
            None
        };
        let command = CommandId::new(format!(
            "inference-{}-prepare",
            request.inference_id.as_str()
        ))
        .map_err(|_| ServiceError::Unavailable)?;
        let operation = self
            .store
            .begin(
                &original.operator_id,
                &command,
                &value(request)?,
                &actor(&format!(
                    "conversation:{}",
                    original.conversation_id.as_str()
                ))?,
            )
            .await
            .map_err(database)?;
        let Operation::Write(mut batch) = operation else {
            return Err(ServiceError::Conflict);
        };
        batch.lock_configuration().await.map_err(database)?;
        batch.require_dispatch(claim).await.map_err(database)?;
        let (copied_role, _) =
            ironloom_supervisor::workflow::configured_role(&original.roles, &original.models, role)
                .map_err(ServiceError::Validation)?;
        let copy_key = actor(&format!(
            "{}:{}",
            original.assignment_id.as_str(),
            copied_role.instructions_id.as_str()
        ))?;
        let copy_record = batch
            .get("instruction_copy", &copy_key)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        let copy: ironloom_process_graph::factory::InstructionCopy = read(copy_record.body)?;
        let developer = request
            .messages
            .iter()
            .filter(|message| message.role == ironloom_models::factory::MessageRole::Developer)
            .collect::<Vec<_>>();
        if copy.assignment_id != original.assignment_id
            || copy.instruction_id != copied_role.instructions_id
            || copy_record.project.as_ref() != Some(&original.project_id)
            || copy_record.assignment.as_ref() != Some(&original.assignment_id)
            || developer.len() != 1
            || developer[0].text.as_ref() != Some(&copy.content)
        {
            return Err(ServiceError::Conflict);
        }
        let acknowledged = copy.acknowledged_revision != copy.revision;
        if acknowledged {
            // Scope-head acquisition can wait. Append before all current grant/configuration
            // checks and inference admission, retaining the original transaction and copy.
            batch
                .append_changes(&[ironloom_storage::postgres::changes::ChangeInput {
                    scope: ironloom_storage::postgres::changes::ChangeScope::Assignment(
                        original.assignment_id.clone(),
                    ),
                    change: ironloom_storage::postgres::changes::Change::StateChanged {},
                }])
                .await
                .map_err(database)?;
        }
        self.require(
            &original.operator_id,
            Resource::new(ResourceData {
                kind: ResourceKind::Assignment,
                id: actor(original.assignment_id.as_str())?,
                project_id: Some(original.project_id.clone()),
            })
            .map_err(ServiceError::Validation)?,
            Permission::Operate,
        )
        .await?;
        let mut run = stored_run(
            batch
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &claim.assignment_id,
        )?;
        let snapshot = conversations::stored_snapshot(
            batch
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.conversation_id,
        )?;
        if snapshot.active_assignment_id.as_ref() != Some(&run.assignment_id)
            || snapshot.session.active_turn_id.as_ref() != Some(&run.turn_id)
            || !matches!(run.state, ExecutionState::Queued | ExecutionState::Running)
            || !snapshot.pending_questions.is_empty()
            || !run.next_roles.contains(role)
        {
            return Err(ServiceError::Conflict);
        }
        // Without a bounded monetary estimate, finite monetary limits cannot admit unknown exposure.
        // Disabled limits still permit normal dispatch and durable usage observations.
        if snapshot
            .budget
            .as_ref()
            .is_some_and(|budget| budget.limit_micros.is_some())
        {
            return Err(ServiceError::ApprovalRequired);
        }
        let (global, local) = self.configuration_records(Some(&run.project_id)).await?;
        let current = self
            .effective_configuration(
                &run.operator_id,
                Some(&run.project_id),
                global.as_ref(),
                local.as_ref(),
                Some(&mut batch),
            )
            .await?;
        let (configured, profile) =
            ironloom_supervisor::workflow::configured_role(&run.roles, &run.models, role)
                .map_err(ServiceError::Validation)?;
        let (live_role, live_profile) =
            ironloom_supervisor::workflow::configured_role(&current.roles, &current.models, role)
                .map_err(ServiceError::Validation)?;
        if profile != live_profile
            || configured.reasoning_effort != live_role.reasoning_effort
            || request.selection.profile_id != profile.profile_id
            || request.selection.provider != profile.provider
            || request.selection.model_id != profile.model_id
            || request.selection.billing != profile.billing
            || request.selection.credential_id != profile.credential_id
            || request.selection.engine != profile.engine
            || request.selection.reasoning_effort != configured.reasoning_effort
            || request.controls != profile.generation_controls
            || if profile.engine.is_some() {
                !self.infrastructure.providers.contains(&profile.provider)
            } else {
                !self.remote_profile_available(profile, &current.endpoints)
            }
            || match &local_selection {
                Some(local) => {
                    request.selection != local.selection
                        || request.engine_options.as_ref() != Some(&local.options)
                }
                None => {
                    request.selection.revision.is_some()
                        || request.selection.quantization.is_some()
                        || request.selection.checkpoint_hash.is_some()
                        || !request.selection.devices.is_empty()
                        || request.engine_options.is_some()
                }
            }
        {
            return Err(ServiceError::Conflict);
        }
        if let Some(credential) = &profile.credential_id {
            self.require(
                &run.operator_id,
                Resource::new(ResourceData {
                    kind: ResourceKind::Credential,
                    id: actor(credential.as_str())?,
                    project_id: None,
                })
                .map_err(ServiceError::Validation)?,
                Permission::UseCredential,
            )
            .await?;
        }
        if let Some(saved) = batch
            .get("role_dialog", &actor(request.worker_id.as_str())?)
            .await
            .map_err(database)?
        {
            let dialog: roles::RoleDialog =
                serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)?;
            if let Some(original) = dialog
                .request_context
                .as_ref()
                .filter(|context| context.inference == request.inference_id)
            {
                self.require_plan_source_snapshot(
                    &run,
                    &request.worker_id,
                    &original.integration_sources,
                )
                .await?;
            }
        }
        #[cfg(target_os = "linux")]
        if self
            .assignment_commit_round(claim, &request.worker_id)
            .await?
            .is_some()
        {
            let saved = batch
                .get("role_dialog", &actor(request.worker_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Conflict)?;
            let dialog: roles::RoleDialog =
                serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)?;
            let original = dialog
                .request_context
                .as_ref()
                .filter(|context| context.inference == request.inference_id)
                .and_then(|context| context.commit_round.as_deref())
                .ok_or(ServiceError::Conflict)?;
            self.require_commit_round_record(&mut batch, claim, original)
                .await?;
            if !original.is_integration_repair() {
                self.require_validation_record(
                    &mut batch,
                    claim,
                    &original.review().target().content(),
                )
                .await?;
            }
        }
        if acknowledged {
            let mut applied = (*copy).clone();
            applied.acknowledged_revision = applied.revision;
            let applied = ironloom_process_graph::factory::InstructionCopy::new(applied)
                .map_err(ServiceError::Validation)?;
            batch
                .put(
                    "instruction_copy",
                    &copy_key,
                    Some(&run.project_id),
                    Some(&actor(run.assignment_id.as_str())?),
                    Some(copy_record.revision),
                    &value(&applied)?,
                )
                .await
                .map_err(database)?;
        }
        let worker = serde_json::json!({"worker_id":request.worker_id,"assignment_id":run.assignment_id,"role_id":role,"profile_id":profile.profile_id});
        let key = actor(request.worker_id.as_str())?;
        if let Some(existing) = batch.get("role_worker", &key).await.map_err(database)? {
            if existing.body != worker
                || existing.project.as_ref() != Some(&run.project_id)
                || existing.assignment.as_ref() != Some(&run.assignment_id)
            {
                return Err(ServiceError::Conflict);
            }
        } else {
            batch
                .put(
                    "role_worker",
                    &key,
                    Some(&run.project_id),
                    Some(&actor(run.assignment_id.as_str())?),
                    None,
                    &worker,
                )
                .await
                .map_err(database)?;
        }
        if !batch
            .prepare_inference(
                claim,
                &request.worker_id,
                &request.inference_id,
                &value(request)?,
            )
            .await
            .map_err(database)?
        {
            return Err(ServiceError::Conflict);
        }
        batch
            .observe_inference(claim, &request.inference_id, InferenceState::Running, None)
            .await
            .map_err(database)?;
        let previous = run.revision;
        run.revision = Counter::new(
            previous
                .get()
                .checked_add(1)
                .ok_or(ServiceError::Conflict)?,
        );
        run.state = ExecutionState::Running;
        batch
            .put(
                "assignment",
                &actor(run.assignment_id.as_str())?,
                Some(&run.project_id),
                Some(&actor(run.assignment_id.as_str())?),
                Some(previous.get()),
                &value(&run)?,
            )
            .await
            .map_err(database)?;
        self.persist_turn_state(&mut batch, &run).await?;
        let mut next = (*snapshot).clone();
        next.execution_state = Some(run.state.clone());
        if let Some(budget) = &next.budget {
            let mut reserved = (**budget).clone();
            reserved.revision = Counter::new(
                reserved
                    .revision
                    .get()
                    .checked_add(1)
                    .ok_or(ServiceError::Conflict)?,
            );
            reserved.uncertain_usage = true;
            next.budget = Some(
                ironloom_observability::factory::Budget::new(reserved)
                    .map_err(ServiceError::Validation)?,
            );
        }
        self.commit_conversation_change(
            batch,
            commands::ConversationChange {
                dispatch: acknowledged.then(|| commands::DispatchCommit {
                    changes: vec![],
                    session: Some(original.origin_session.clone()),
                    claim: Some(claim.clone()),
                    released: None,
                }),
                command_id: command,
                project_id: run.project_id.clone(),
                human_interaction: false,
                worker_event: None,
            },
            &snapshot,
            next,
            None,
        )
        .await?;
        Ok(run)
    }
    async fn response_observation(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        request: &InferenceRequest,
        observation: ResponseObservation,
    ) -> Result<(), ServiceError> {
        let ResponseObservation {
            index,
            state,
            event,
            message,
            usage,
        } = observation;
        let command = CommandId::new(format!(
            "inference-{}-{index}",
            request.inference_id.as_str()
        ))
        .map_err(|_| ServiceError::Unavailable)?;
        let mut outcome = serde_json::json!({"state":state.name(),"usage":usage,"event":event});
        let operation = self
            .store
            .begin(
                &run.operator_id,
                &command,
                &outcome,
                &actor(&format!("conversation:{}", run.conversation_id.as_str()))?,
            )
            .await
            .map_err(database)?;
        let mut batch = match operation {
            Operation::Replay(_) => return Ok(()),
            Operation::Write(batch) => batch,
        };
        let state = if state == InferenceState::Running
            && self
                .store
                .inference_record(&request.inference_id)
                .await
                .map_err(database)?
                .is_some_and(|record| record.state == InferenceState::CancellationRequested)
        {
            InferenceState::CancellationRequested
        } else {
            state
        };
        outcome["state"] = Value::String(state.name().into());
        let changed = batch
            .observe_inference(claim, &request.inference_id, state, Some(&outcome))
            .await
            .map_err(database)?;
        let snapshot = conversations::stored_snapshot(
            batch
                .get("conversation", &actor(run.conversation_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &run.conversation_id,
        )?;
        let history = message
            .map(|message| {
                HistoryItem::new(HistoryItemData {
                    conversation_id: run.conversation_id.clone(),
                    turn_id: run.turn_id.clone(),
                    item_id: request.item_id.clone(),
                    message,
                })
            })
            .transpose()
            .map_err(ServiceError::Validation)?;
        if changed && (state.terminal() || state == InferenceState::Uncertain) {
            let changes = batch
                .dispatch_changes(&claim.assignment_id)
                .await
                .map_err(database)?;
            batch.append_changes(&changes).await.map_err(database)?;
        }
        self.commit_conversation_change(
            batch,
            commands::ConversationChange {
                dispatch: None,
                command_id: command,
                project_id: run.project_id.clone(),
                human_interaction: false,
                worker_event: event,
            },
            &snapshot,
            (*snapshot).clone(),
            history,
        )
        .await?;
        if changed
            && state.terminal()
            && let Some(usage) = usage.as_ref()
        {
            ironloom_observability::telemetry::record_usage(usage);
        }
        Ok(())
    }
}
