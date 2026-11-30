//! Shared software factory contracts.
use ironloom_core::validation::{ValidationErrors, positive, required};
use ironloom_core::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
ironloom_core::contract! {
/// Validated factory record.
PlanApproval, PlanApprovalData {
    /// Approved plan.
    plan_id: PlanId,
    /// Exact revision.
    revision: Counter,
    /// Hash of approved scope and permissions.
    content_hash: ActorId,
    /// Authenticated approver; recheck grant on dispatch.
    approved_by: OperatorId,
} |value| {
    let _ = value;
    positive("revision", value.revision)
}
}
ironloom_core::contract! {
/// Validated factory record.
InstructionCopy, InstructionCopyData {
    /// Copied template identity.
    instruction_id: InstructionId,
    /// Owning assignment storage.
    assignment_id: AssignmentId,
    /// Applied copy revision.
    revision: Counter,
    /// Revision consumed at worker decision boundary; zero means none.
    acknowledged_revision: Counter,
    /// Effective copied instructions.
    content: String,
} |value| {
    let _ = value;
    positive("revision", value.revision)?;
    required("content", &value.content)?;
    if value.acknowledged_revision > value.revision {
        return Err(ValidationErrors::field(
            "acknowledged_revision",
            "future_revision",
        ));
    }
    Ok(())
}
}
/// Explicit active instruction update choice, separate from immediate lesson propagation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActiveInstructionUpdate {
    /// No: template affects new work only.
    PreserveCopies,
    /// Yes: persist selected copies and notify affected workers.
    UpdateSelectedCopies,
}
ironloom_core::contract! {
/// One plan-local task; the service derives its actual worker from approved role and scope.
PlanTask, PlanTaskData {
    /// Stable task identity within this exact plan revision.
    task_id: WorkItemId,
    /// Exact enabled configured role; never a model or worker substitution.
    role_id: ActorId,
    /// Focused requirements supplied to the task's actual worker.
    brief: String,
    /// Exact source files this task may request for write ownership.
    write_files: Vec<String>,
    /// Exact source subtrees this task may request for write ownership.
    write_directories: Vec<String>,
    /// Plan-local tasks whose actual completion is required before dispatch.
    depends_on: Vec<WorkItemId>,
} |value| {
    required("brief", &value.brief)?;
    let mut paths = std::collections::BTreeSet::new();
    for path in value.write_files.iter().chain(&value.write_directories) {
        if !ironloom_worktrees::files::ordinary_path(path) {
            return Err(ValidationErrors::field("paths", "relative_normal_path_required"));
        }
        if !paths.insert(path) {
            return Err(ValidationErrors::field("paths", "duplicate_path"));
        }
    }
    let mut dependencies = std::collections::BTreeSet::new();
    for dependency in &value.depends_on {
        if dependency == &value.task_id {
            return Err(ValidationErrors::field("depends_on", "self_dependency"));
        }
        if !dependencies.insert(dependency) {
            return Err(ValidationErrors::field("depends_on", "duplicate_dependency"));
        }
    }
    Ok(())
}
}
ironloom_core::contract! {
/// Planner-selected source assignment and the current assignment's implementing task.
/// The service binds all source revision and approval facts before saving the original plan intent.
PlanIntegrationSelection, PlanIntegrationSelectionData {
    /// Existing source assignment, never an arbitrary repository ref or alternate destination.
    source_assignment: AssignmentId,
    /// Plan-local destination implementor task; the service resolves its actual worker.
    task_id: WorkItemId,
} |value| {
    let _ = value;
    Ok(())
}
}
ironloom_core::contract! {
/// One exact source integration approved in the destination plan's explicit list order.
/// These source facts are service-resolved, visible and hashed before human approval.
PlanIntegration, PlanIntegrationData {
    /// Existing source assignment in the same project.
    source_assignment: AssignmentId,
    /// Original source worktree starting revision.
    source_start_revision: ActorId,
    /// Exact approved source plan identity.
    source_plan_id: PlanId,
    /// Exact approved source plan revision, never a later resnapshot.
    source_plan_revision: Counter,
    /// Canonical approved source plan content hash.
    source_plan_hash: ActorId,
    /// Destination plan-local implementor task, resolved to its actual registered worker.
    task_id: WorkItemId,
} |value| {
    positive("source_plan_revision", value.source_plan_revision)
}
}
ironloom_core::contract! {
/// Validated factory record.
PlanRevision, PlanRevisionData {
    /// Exact installation attribution shown at approval; absent means unknown.
    git_identity: Option<ironloom_core::git::GitIdentity>,
    /// Installation configuration revision at the last actual attribution change.
    git_identity_revision: Option<Counter>,
    /// Exact project requirements shown for human approval; None is unknown.
    validation: Option<ironloom_gates::factory::ProjectValidation>,
    /// Existing project configuration CAS revision of that material validation selection.
    validation_revision: Option<Counter>,
    /// Stable plan identity.
    plan_id: PlanId,
    /// Specific immutable revision.
    revision: Counter,
    /// Authority scope.
    project_id: ProjectId,
    /// Human-readable approved work scope.
    scope: String,
    /// Explicit approved tasks and their dependencies; no implicit decomposition.
    tasks: Vec<PlanTask>,
    /// Explicit cross-assignment integration order; the destination is this plan's actual assignment.
    integration_order: Vec<PlanIntegration>,
    /// Visible unanswered assumptions.
    assumptions: Vec<String>,
    /// Content-specific validation expectations.
    acceptance_criteria: Vec<String>,
    /// Canonical hash including model assignments and permissions.
    content_hash: ActorId,
    /// Human-selected configured role profiles.
    model_assignments: Vec<ModelProfileId>,
    /// Explicit versioned operation scope, checked by policy.
    allowed_permissions: Vec<ActorId>,
} |value| {
    let _ = value;
    positive("revision", value.revision)?;
    if value.git_identity.is_some() != value.git_identity_revision.is_some() {
        return Err(ValidationErrors::field("git_identity_revision", "git_identity_pair_required"));
    }
    if let Some(revision) = value.git_identity_revision { positive("git_identity_revision", revision)?; }
    required("scope", &value.scope)?;
    crate::plan::validate_tasks(&value.tasks)?;
    crate::plan::validate_integrations(&value.tasks, &value.integration_order)?;
    if value.validation.is_some() != value.validation_revision.is_some() {
        return Err(ValidationErrors::field("validation_revision","validation_pair_required"));
    }
    if let Some(revision)=value.validation_revision { positive("validation_revision",revision)?; }
    if value.acceptance_criteria.is_empty() {
        return Err(ValidationErrors::field("acceptance_criteria", "required"));
    }
    for criterion in &value.acceptance_criteria {
        required("acceptance_criteria", criterion)?;
    }
    Ok(())
}
}
