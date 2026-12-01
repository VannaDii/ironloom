//! Allowlisted execution metadata; never serialize a request, credential or raw error into telemetry.
use super::*;
use assignments::AssignmentRun;
use ironloom_models::factory::InferenceRequest;
use ironloom_storage::postgres::dispatch::DispatchLease;

pub(super) fn assignment(claim: &DispatchLease) -> tracing::Span {
    tracing::info_span!(target: ironloom_observability::telemetry::TARGET, "assignment",
        "ironloom.project.id" = claim.project_id.as_str(),
        "ironloom.assignment.id" = claim.assignment_id.as_str(),
        "ironloom.node.id" = claim.node_id.as_str(),
        "ironloom.worker.id" = tracing::field::Empty,
        "ironloom.worker.role" = tracing::field::Empty,
        "ironloom.worker.name" = tracing::field::Empty,
        "ironloom.attempt.instance" = claim.instance.as_str(),
        "ironloom.attempt.fence" = claim.fence.get(),
        "ironloom.project.name" = tracing::field::Empty)
}
pub(super) fn response(
    claim: &DispatchLease,
    role: &ActorId,
    request: &InferenceRequest,
) -> tracing::Span {
    let selected = &request.selection;
    let engine = selected.engine.as_ref();
    tracing::info_span!(target: ironloom_observability::telemetry::TARGET, "inference",
        "ironloom.project.id" = claim.project_id.as_str(),
        "ironloom.assignment.id" = claim.assignment_id.as_str(),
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
        "ironloom.engine.name" = engine.map(|v| v.name.as_str()),
        "ironloom.engine.version" = engine.map(|v| v.version.as_str()),
        "ironloom.engine.backend" = engine.map(|v| v.backend.as_str()),
        "ironloom.engine.configuration" = engine.map(|v| v.configuration_hash.as_str()),
        "ironloom.project.name" = tracing::field::Empty,
        "ironloom.worker.name" = tracing::field::Empty)
}
pub(super) fn record_worker(run: &AssignmentRun, role: &ActorId, worker: &WorkerId) {
    let span = tracing::Span::current();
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
    pub(super) async fn record_project_name(&self, run: &AssignmentRun) {
        // A single indexed metadata lookup is optional telemetry, never an authority substitute.
        if let Ok(Some(project)) = self.store.project_metadata(&run.project_id).await {
            tracing::Span::current().record("ironloom.project.name", project.name.as_str());
        }
    }
}
