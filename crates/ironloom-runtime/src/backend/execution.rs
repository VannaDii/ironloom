//! Owned provider-response execution; supervisor validation precedes durable observations and tools.
use super::*;
use assignments::{AssignmentRun, stored_run};
use ironloom_models::{factory::InferenceRequest, providers::Provider};
use ironloom_queue::factory::ExecutionState;
use ironloom_storage::postgres::{dispatch::DispatchLease, requests::InferenceState};
use ironloom_supervisor::response::{CompletedResponse, ResponseAccumulator};
use ironloom_workers::factory::{StreamKind, WorkerEvent};
use std::time::Duration;

const RESPONSE_CONTROL_INTERVAL: Duration = Duration::from_secs(10);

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
        tokio::spawn(async move {
            let owner = self.owner_leases.acquire(&self.store, &claim).await?;
            let result = async {
                owner.require_active()?;
                let provider = providers
                    .get(&request.selection.provider)
                    .ok_or(ServiceError::Unavailable)?;
                // Only the task that newly prepared this request owns its cleanup. A duplicate
                // admission failure must never cancel or fence the original active response.
                self.authorize_response_worker(&claim, &role, &request)
                    .await?;
                let run = self.prepare_response(&claim, &role, &request).await?;
                let (finished, completion) = tokio::sync::oneshot::channel::<()>();
                let cutoff = self.response_owner_stop(
                    &claim,
                    &run,
                    &request,
                    provider,
                    owner.watch(),
                    completion,
                );
                let result = self
                    .drive_response(&claim, &run, &request, provider, &owner.watch())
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
            result
        })
    }
    async fn drive_response(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        request: &InferenceRequest,
        provider: &Arc<dyn Provider>,
        owner: &owner_lease::LeaseWatch,
    ) -> Result<CompletedResponse, ServiceError> {
        let mut stop = None;
        let result=async {
        owner.require_active()?;
        let mut response = ResponseAccumulator::new(request);
        let mut heartbeat = tokio::time::interval(RESPONSE_CONTROL_INTERVAL);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.tick().await;
        let deadline = tokio::time::sleep(Duration::from_millis(
            request.controls.max_duration_ms.get(),
        ));
        tokio::pin!(deadline);
        // Poll opening and maintenance concurrently, including while renewal waits for an
        // opening credential guard. Drop both scoped futures before recording cancellation:
        // that releases the opening guard's conversation/dispatch locks first.
        let opened = {
            let opening = provider.stream(request.clone());
            let maintenance = async {
                loop {
                    heartbeat.tick().await;
                    if self.response_cancel_requested(run).await? {
                        return Ok::<(), ServiceError>(());
                    }
                }
            };
            tokio::pin!(opening, maintenance);
            tokio::select! {
                _=owner.lost()=>Ok(None),
                result = &mut opening => result.map(Some).map_err(|_|ServiceError::Unavailable),
                result = &mut maintenance => result.map(|()|None),
                _ = &mut deadline => Ok(None),
            }
        };
        let mut stream = match opened {
            Ok(Some(stream)) => stream,
            Ok(None) => {
                stop=Some(self.begin_response_cancel(claim,run,request,provider));
                self.response_observation(
                    claim,
                    run,
                    request,
                    ResponseObservation {
                        index: 0,
                        state: InferenceState::Uncertain,
                        event: None,
                        message: None,
                        usage: None,
                    },
                )
                .await?;
                return Err(ServiceError::Unavailable);
            }
            Err(error) => {
                self.response_observation(
                    claim,
                    run,
                    request,
                    ResponseObservation {
                        index: 0,
                        state: InferenceState::Uncertain,
                        event: None,
                        message: None,
                        usage: None,
                    },
                )
                .await?;
                return Err(error);
            }
        };
        let mut index = 0u64;
        loop {
            let event = tokio::select! {
                event = stream.recv() => event,
                _=owner.lost(), if stop.is_none()=>{
                    stop=Some(self.begin_response_cancel(claim,run,request,provider));
                    continue;
                },
                _ = heartbeat.tick(), if stop.is_none() => {
                    if self.response_cancel_requested(run).await? {
                        stop=Some(self.begin_response_cancel(claim,run,request,provider));
                    }
                    continue;
                },
                _ = &mut deadline => {
                    if stop.is_none() {stop=Some(self.begin_response_cancel(claim,run,request,provider));}
                    self.response_observation(claim, run, request, ResponseObservation { index, state:InferenceState::Uncertain, event:None, message:response.message().map_err(ServiceError::Validation)?, usage:response.usage().cloned() }).await?;
                    return Err(ServiceError::Unavailable);
                }
            };
            let Some(event) = event else {
                self.response_observation(
                    claim,
                    run,
                    request,
                    ResponseObservation {
                        index,
                        state: InferenceState::Uncertain,
                        event: None,
                        message: response.message().map_err(ServiceError::Validation)?,
                        usage: response.usage().cloned(),
                    },
                )
                .await?;
                return Err(ServiceError::Unavailable);
            };
            let terminal = match response.observe(&event) {
                Ok(terminal) => terminal,
                Err(error) => {
                    if stop.is_none() {stop=Some(self.begin_response_cancel(claim,run,request,provider));}
                    self.response_observation(
                        claim,
                        run,
                        request,
                        ResponseObservation {
                            index,
                            state: InferenceState::Uncertain,
                            event: None,
                            message: None,
                            usage: response.usage().cloned(),
                        },
                    )
                    .await?;
                    return Err(ServiceError::Validation(error));
                }
            };
            let state = match event.kind {
                StreamKind::Completed => InferenceState::Completed,
                StreamKind::TerminationConfirmed => InferenceState::TerminationConfirmed,
                StreamKind::Failed => InferenceState::Uncertain,
                _ => InferenceState::Running,
            };
            self.response_observation(
                claim,
                run,
                request,
                ResponseObservation {
                    index,
                    state,
                    event: Some(event),
                    message: response.message().map_err(ServiceError::Validation)?,
                    usage: response.usage().cloned(),
                },
            )
            .await?;
            index = index.checked_add(1).ok_or(ServiceError::Conflict)?;
            if terminal {
                return response.finish().map_err(ServiceError::Validation);
            }
        }
        }.await;
        if let Some(stop) = stop {
            let _ = stop.await;
        }
        result
    }
    fn response_owner_stop(
        &self,
        claim: &DispatchLease,
        run: &AssignmentRun,
        request: &InferenceRequest,
        provider: &Arc<dyn Provider>,
        owner: owner_lease::LeaseWatch,
        completion: tokio::sync::oneshot::Receiver<()>,
    ) -> tokio::task::JoinHandle<()> {
        let service = self.clone();
        let claim = claim.clone();
        let run = run.clone();
        let request = request.clone();
        let provider = provider.clone();
        tokio::spawn(async move {
            // Remains runnable while stream-result persistence or its authority guard waits.
            // Only explicit completion suppresses stop; a lost task is not caller-handle loss.
            tokio::select! {
                biased;
                _=owner.lost()=>{},
                result=completion=>if result.is_ok() {return;},
            }
            let _ = tokio::join!(
                service.record_response_cancel(&claim, &run, &request),
                provider.cancel(request.inference_id.clone())
            );
        })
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
        tokio::spawn(async move {
            // Database persistence cannot delay the real provider stop request. Neither result
            // alone proves termination; original stream terminal/uncertainty rules still apply.
            let _ = tokio::join!(
                service.record_response_cancel(&claim, &run, &request),
                provider.cancel(request.inference_id.clone())
            );
        })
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
    async fn response_cancel_requested(
        &self,
        original: &AssignmentRun,
    ) -> Result<bool, ServiceError> {
        let current = stored_run(
            self.store
                .get("assignment", &actor(original.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or(ServiceError::Unavailable)?,
            &original.assignment_id,
        )?;
        Ok(current.state == ExecutionState::CancellationRequested)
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
        batch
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
        Ok(())
    }
}
