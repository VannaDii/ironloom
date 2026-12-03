//! Allowlisted execution metadata; never serialize a request, credential or raw error into telemetry.
use super::*;
use assignments::AssignmentRun;
use ironloom_models::factory::InferenceRequest;
use ironloom_storage::postgres::dispatch::DispatchLease;

/// Stable code-owned operation name; never derived from a request.
pub(crate) const ASSIGNMENT: &str = "assignment";
/// Stable code-owned operation name; never derived from a request.
pub(crate) const INFERENCE: &str = "inference";
/// Stable code-owned operation name; never derived from a request.
pub(crate) const FILE: &str = "tool.file";
#[cfg(any(target_os = "linux", target_os = "macos"))]
/// Stable code-owned operation name; never derived from a request.
pub(crate) const COMMAND: &str = "tool.command";
/// Stable code-owned operation name; never derived from a request.
pub(crate) const WORKFLOW: &str = "tool.workflow";
/// Stable code-owned operation name; never derived from a request.
pub(crate) const TOOL_PREPARATION: &str = "tool.prepare";
/// Stable code-owned operation name; never derived from a request.
pub(crate) const RESOURCE_WAIT: &str = "resource.wait";
/// Stable code-owned operation name; never derived from a request.
pub(crate) const ENGINE_PREPARATION: &str = "engine.prepare";
/// Stable code-owned operation name; never derived from a request.
pub(crate) const ENGINE_REUSE: &str = "engine.reuse";
/// Stable code-owned operation name; never derived from a request.
pub(crate) const ENGINE_LOAD: &str = "engine.load";
/// Stable code-owned operation name; never derived from a request.
pub(crate) const ENGINE_EVICTION: &str = "engine.evict";
/// Stable code-owned operation name; never derived from a request.
pub(crate) const ENGINE_STOP: &str = "engine.stop";
/// Stable code-owned operation name; never derived from a request.
pub(crate) const ENGINE_CLEANUP: &str = "engine.cleanup";
#[cfg(any(target_os = "linux", target_os = "macos"))]
/// Stable code-owned operation name; never derived from a request.
pub(crate) const GATE: &str = "gate";
#[cfg(any(target_os = "linux", target_os = "macos"))]
/// Stable code-owned operation name; never derived from a request.
pub(crate) const REVIEW: &str = "review";
/// Stable code-owned operation name; never derived from a request.
pub(crate) const HTTP_REQUEST: &str = "http.request";
/// Stable code-owned operation name; never derived from a request.
pub(crate) const INFERENCE_CANCEL: &str = "inference.cancel";

/// Captures the actual assignment and original owner without logging business arguments.
pub(super) fn assignment(claim: &DispatchLease) -> tracing::Span {
    tracing::info_span!(target: ironloom_observability::telemetry::TARGET, ASSIGNMENT,
        "ironloom.project.id" = claim.project_id.as_str(),
        "ironloom.assignment.id" = claim.assignment_id.as_str(),
        "ironloom.run.id" = tracing::field::Empty,
        "ironloom.task.id" = tracing::field::Empty,
        "ironloom.node.id" = claim.node_id.as_str(),
        "ironloom.worker.id" = tracing::field::Empty,
        "ironloom.worker.role" = tracing::field::Empty,
        "ironloom.worker.name" = tracing::field::Empty,
        "ironloom.attempt.instance" = claim.instance.as_str(),
        "ironloom.attempt.fence" = claim.fence.get(),
        "ironloom.project.name" = tracing::field::Empty)
}
/// Captures the exact admitted request selection, excluding messages and credentials.
pub(super) fn response(
    claim: &DispatchLease,
    role: &ActorId,
    request: &InferenceRequest,
) -> tracing::Span {
    let selected = &request.selection;
    let engine = selected.engine.as_ref();
    tracing::info_span!(target: ironloom_observability::telemetry::TARGET, INFERENCE,
        "ironloom.project.id" = claim.project_id.as_str(),
        "ironloom.assignment.id" = claim.assignment_id.as_str(),
        "ironloom.run.id" = tracing::field::Empty,
        "ironloom.task.id" = tracing::field::Empty,
        "ironloom.attempt.instance" = claim.instance.as_str(),
        "ironloom.attempt.fence" = claim.fence.get(),
        "ironloom.worker.id" = request.worker_id.as_str(),
        "ironloom.worker.role" = role.as_str(),
        "ironloom.inference.id" = request.inference_id.as_str(),
        "ironloom.turn.id" = request.turn_id.as_str(),
        "ironloom.item.id" = request.item_id.as_str(),
        "ironloom.model.mode" = if engine.is_some() { "local" } else { "remote" },
        "ironloom.model.id" = selected.model_id.as_str(),
        "ironloom.model.profile" = selected.profile_id.as_str(),
        "ironloom.model.provider" = selected.provider.as_str(),
        "ironloom.model.revision" = selected.revision.as_ref().map(|v| v.as_str()),
        "ironloom.model.quantization" = selected.quantization.as_ref().map(|v| v.as_str()),
        "ironloom.model.checkpoint_hash" = selected.checkpoint_hash.as_ref().map(|v| v.as_str()),
        "ironloom.model.reasoning" = selected.reasoning_effort.as_ref().map(|v| v.as_str()),
        "ironloom.model.devices" = tracing::field::Empty,
        "ironloom.engine.name" = engine.map(|v| v.name.as_str()),
        "ironloom.engine.version" = engine.map(|v| v.version.as_str()),
        "ironloom.engine.backend" = engine.map(|v| v.backend.as_str()),
        "ironloom.engine.configuration" = engine.map(|v| v.configuration_hash.as_str()),
        "ironloom.project.name" = tracing::field::Empty,
        "ironloom.worker.name" = tracing::field::Empty)
}
/// Copies the configured role-worker name from this original assignment.
pub(super) fn record_worker(run: &AssignmentRun, role: &ActorId, worker: &WorkerId) {
    let span = tracing::Span::current();
    span.record("ironloom.run.id", run.run_id.as_str());
    span.record("ironloom.worker.id", worker.as_str());
    span.record("ironloom.worker.role", role.as_str());
    if let Some(configured) = run
        .roles
        .iter()
        .find(|configured| configured.role_id == *role)
    {
        span.record("ironloom.worker.name", configured.name.as_str());
    }
}
impl FactoryBackend {
    /// Adds current display metadata without using it as execution authority.
    pub(super) async fn record_project_name(&self, run: &AssignmentRun) {
        tracing::Span::current().record("ironloom.run.id", run.run_id.as_str());
        // A single indexed metadata lookup is optional telemetry, never an authority substitute.
        if let Ok(Some(project)) = self.store.project_metadata(&run.project_id).await {
            tracing::Span::current().record("ironloom.project.name", project.name.as_str());
        }
    }
}

// Per-operation dimensions are copied explicitly; child linkage alone is not metadata inheritance.
/// Starts an explicitly dimensioned operation without inferred model identity.
pub(crate) fn worker_span(
    name: &'static str,
    claim: &DispatchLease,
    worker: &WorkerId,
    role: &ActorId,
) -> tracing::Span {
    tracing::info_span!(target: ironloom_observability::telemetry::TARGET, "operation",
        operation = name,
        "ironloom.project.id" = claim.project_id.as_str(),
        "ironloom.project.name" = tracing::field::Empty,
        "ironloom.assignment.id" = claim.assignment_id.as_str(),
        "ironloom.run.id" = tracing::field::Empty,
        "ironloom.node.id" = claim.node_id.as_str(),
        "ironloom.attempt.instance" = claim.instance.as_str(),
        "ironloom.attempt.fence" = claim.fence.get(),
        "ironloom.worker.id" = worker.as_str(),
        "ironloom.worker.role" = role.as_str(),
        "ironloom.worker.name" = tracing::field::Empty,
        "ironloom.inference.id" = tracing::field::Empty,
        "ironloom.turn.id" = tracing::field::Empty,
        "ironloom.item.id" = tracing::field::Empty,
        "ironloom.task.id" = tracing::field::Empty,
        "ironloom.tool.id" = tracing::field::Empty,
        "ironloom.model.mode" = tracing::field::Empty,
        "ironloom.model.id" = tracing::field::Empty,
        "ironloom.model.profile" = tracing::field::Empty,
        "ironloom.model.provider" = tracing::field::Empty,
        "ironloom.model.revision" = tracing::field::Empty,
        "ironloom.model.quantization" = tracing::field::Empty,
        "ironloom.model.checkpoint_hash" = tracing::field::Empty,
        "ironloom.model.reasoning" = tracing::field::Empty,
        "ironloom.model.devices" = tracing::field::Empty,
        "ironloom.engine.name" = tracing::field::Empty,
        "ironloom.engine.version" = tracing::field::Empty,
        "ironloom.engine.backend" = tracing::field::Empty,
        "ironloom.engine.configuration" = tracing::field::Empty)
}
/// Records only allowlisted model/provenance/placement from an actual selection.
pub(crate) fn record_selection(selected: &ironloom_models::factory::ModelSelection) {
    let span = tracing::Span::current();
    span.record(
        "ironloom.model.mode",
        if selected.engine.is_some() {
            "local"
        } else {
            "remote"
        },
    );
    span.record("ironloom.model.id", selected.model_id.as_str());
    span.record("ironloom.model.profile", selected.profile_id.as_str());
    span.record("ironloom.model.provider", selected.provider.as_str());
    for (key, value) in [
        ("ironloom.model.revision", selected.revision.as_ref()),
        (
            "ironloom.model.quantization",
            selected.quantization.as_ref(),
        ),
        (
            "ironloom.model.checkpoint_hash",
            selected.checkpoint_hash.as_ref(),
        ),
        (
            "ironloom.model.reasoning",
            selected.reasoning_effort.as_ref(),
        ),
    ] {
        if let Some(value) = value {
            span.record(key, value.as_str());
        }
    }
    if !selected.devices.is_empty() {
        let devices: Vec<_> = selected
            .devices
            .iter()
            .map(|device| device.device_id.as_str())
            .collect();
        span.record("ironloom.model.devices", devices.join(","));
    }
    if let Some(engine) = &selected.engine {
        span.record("ironloom.engine.name", engine.name.as_str());
        span.record("ironloom.engine.version", engine.version.as_str());
        span.record("ironloom.engine.backend", engine.backend.as_str());
        span.record(
            "ironloom.engine.configuration",
            engine.configuration_hash.as_str(),
        );
    }
}
// Error classes are code-owned, never error Debug/Display, provider messages or tool output.
/// Settles the actual service outcome using code-owned redacted error classes.
pub(crate) fn finish<T>(
    measurement: ironloom_observability::telemetry::Operation,
    result: &Result<T, ServiceError>,
) {
    match result {
        Ok(_) => measurement.finish(true),
        Err(error) => measurement.failed(match error {
            ServiceError::Validation(_) => "validation",
            ServiceError::Authentication(_) => "authentication",
            ServiceError::Conflict => "conflict",
            ServiceError::CursorExpired => "cursor_expired",
            ServiceError::ResyncRequired => "resync_required",
            ServiceError::ApprovalRequired => "approval_required",
            ServiceError::Unavailable => "unavailable",
        }),
    }
}
/// Records the existing redacted cause without consuming pending report ownership.
pub(crate) fn finish_owned<T>(
    measurement: ironloom_observability::telemetry::Operation,
    result: &super::OwnedTaskResult<T>,
) {
    let measured = result
        .as_ref()
        .map_err(|error| error.source_error().clone());
    finish(measurement, &measured);
}
impl FactoryBackend {
    /// Correlates a saved call with its original request and exact approved task.
    pub(super) async fn record_tool_context(
        &self,
        run: &AssignmentRun,
        dialog: &roles::RoleDialog,
        call: &ironloom_models::factory::ToolInvocation,
    ) {
        self.record_project_name(run).await;
        record_worker(run, &dialog.role_id, &dialog.worker_id);
        let span = tracing::Span::current();
        span.record("ironloom.tool.id", call.tool_call_id.as_str());
        self.record_worker_task(run, &dialog.worker_id).await;

        // One original indexed request lookup supplies its actual model, not a current selection.
        if let Some(context) = dialog.call_contexts.get(&call.tool_call_id)
            && let Ok(Some(record)) = self.store.inference_record(&context.inference).await
            && record.assignment == run.assignment_id
            && record.worker == dialog.worker_id
            && let Ok(request) = read::<InferenceRequest>(record.request)
        {
            span.record("ironloom.inference.id", request.inference_id.as_str());
            span.record("ironloom.turn.id", request.turn_id.as_str());
            span.record("ironloom.item.id", request.item_id.as_str());
            record_selection(&request.selection);
        }
    }
}

impl FactoryBackend {
    /// Adds original binding dimensions without adopting or authorizing its engine.
    pub(crate) async fn record_engine_context(&self, binding: &EngineRequestBinding) {
        record_selection(&binding.load.selection);
        if let Ok(id) = actor(binding.claim.assignment_id.as_str())
            && let Ok(Some(record)) = self.store.get("assignment", &id).await
            && let Ok(run) = assignments::stored_run(record, &binding.claim.assignment_id)
        {
            self.record_project_name(&run).await;
            record_worker(&run, &binding.role_id, &binding.worker_id);
            self.record_worker_task(&run, &binding.worker_id).await;
        }
    }
}
/// Separates interruption from unavailable/unsupported adapter outcomes.
pub(crate) fn finish_adapter<T>(
    measurement: ironloom_observability::telemetry::Operation,
    result: &Result<T, ironloom_models::providers::AdapterError>,
) {
    match result {
        Ok(_) => measurement.finish(true),
        Err(ironloom_models::providers::AdapterError::Interrupted) => measurement.cancelled(),
        Err(ironloom_models::providers::AdapterError::Unsupported) => {
            measurement.failed("adapter_unsupported")
        }
        Err(ironloom_models::providers::AdapterError::Unavailable) => {
            measurement.failed("adapter_unavailable")
        }
    }
}

impl FactoryBackend {
    /// Reads only this existing worker dialog to identify its configured role.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn record_existing_worker(&self, run: &AssignmentRun, worker: &WorkerId) {
        if let Ok(id) = actor(worker.as_str())
            && let Ok(Some(record)) = self.store.get("role_dialog", &id).await
            && record.assignment.as_ref() == Some(&run.assignment_id)
            && let Ok(dialog) = read::<roles::RoleDialog>(record.body)
            && dialog.worker_id == *worker
            && dialog.assignment_id == run.assignment_id
        {
            record_worker(run, &dialog.role_id, worker);
            self.record_worker_task(run, worker).await;
        }
    }
}

impl FactoryBackend {
    /// Best-effort original metadata for failures before ownership can be acquired; never authority.
    pub(super) async fn record_claim_context(
        &self,
        claim: &DispatchLease,
    ) -> Option<AssignmentRun> {
        let id = actor(claim.assignment_id.as_str()).ok()?;
        let record = self.store.get("assignment", &id).await.ok()??;
        let run = assignments::stored_run(record, &claim.assignment_id).ok()?;
        self.record_project_name(&run).await;
        Some(run)
    }
}

impl FactoryBackend {
    /// Copies only a genuine service-created task mapping, never guesses a task from a role.
    pub(super) async fn record_worker_task(&self, run: &AssignmentRun, worker: &WorkerId) {
        if let Ok(id) = actor(worker.as_str())
            && let Ok(Some(record)) = self.store.get(tasks::TASK_WORKER_KIND, &id).await
            && record.assignment.as_ref() == Some(&run.assignment_id)
            && record.project.as_ref() == Some(&run.project_id)
            && record
                .body
                .get("assignment")
                .and_then(serde_json::Value::as_str)
                == Some(run.assignment_id.as_str())
            && let Ok(task) = read::<tasks::ApprovedTaskContext>(record.body)
            && task.worker == *worker
        {
            tracing::Span::current().record("ironloom.task.id", task.task.task_id.as_str());
        }
    }
}

/// Reports the correlated persisted workflow result separately from scheduler progress.
pub(super) fn finish_workflow<T>(
    measurement: ironloom_observability::telemetry::Operation,
    result: &Result<T, ServiceError>,
    dialog: &roles::RoleDialog,
    call: &ironloom_models::factory::ToolInvocation,
) {
    if result.is_ok()
        && dialog
            .messages
            .iter()
            .rev()
            .filter_map(|message| message.tool_result.as_ref())
            .find(|outcome| outcome.tool_call_id == call.tool_call_id)
            .is_some_and(|outcome| {
                outcome.status == ironloom_models::factory::ToolResultStatus::Failed
            })
    {
        measurement.failed("workflow_failed");
    } else {
        finish(measurement, result);
    }
}
