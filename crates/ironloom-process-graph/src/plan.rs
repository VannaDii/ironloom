//! Canonical current plan identity; approval binds exact scope, selected profiles and permissions.
use crate::factory::{PlanIntegration, PlanIntegrationSelection, PlanRevision, PlanTask};
use ironloom_core::{ActorId, validation::ValidationErrors};
use sha2::{Digest, Sha256};

const PLAN_DIGEST_DOMAIN: &[u8] = b"ironloom-plan-v2";
fn text(hash: &mut Sha256, value: &str) {
    hash.update((value.len() as u64).to_be_bytes());
    hash.update(value.as_bytes());
}
/// Validates unique plan-local task identities, exact dependency references and an acyclic graph.
/// This checks the planner's supplied order constraints; it never chooses tasks or placement.
pub fn validate_tasks(tasks: &[PlanTask]) -> Result<(), ValidationErrors> {
    let mut remaining = std::collections::BTreeMap::new();
    for task in tasks {
        if remaining.insert(&task.task_id, task).is_some() {
            return Err(ValidationErrors::field("tasks", "duplicate_task"));
        }
    }
    for task in tasks {
        if task.depends_on.iter().any(|id| !remaining.contains_key(id)) {
            return Err(ValidationErrors::field("depends_on", "unknown_task"));
        }
    }
    // Iterative removal keeps deep but valid plans independent of the call stack.
    while !remaining.is_empty() {
        let ready = remaining.iter().find_map(|(id, task)| {
            task.depends_on
                .iter()
                .all(|dependency| !remaining.contains_key(dependency))
                .then_some(*id)
        });
        let Some(ready) = ready else {
            return Err(ValidationErrors::field("depends_on", "dependency_cycle"));
        };
        remaining.remove(ready);
    }
    Ok(())
}
/// Validates the planner's source selections before the service binds their immutable provenance.
pub fn validate_integration_selections(
    tasks: &[PlanTask],
    order: &[PlanIntegrationSelection],
) -> Result<(), ValidationErrors> {
    let mut sources = std::collections::BTreeSet::new();
    for step in order {
        if !sources.insert(&step.source_assignment) {
            return Err(ValidationErrors::field(
                "integration_order",
                "duplicate_source",
            ));
        }
        if !tasks.iter().any(|task| task.task_id == step.task_id) {
            return Err(ValidationErrors::field("integration_order", "unknown_task"));
        }
    }
    Ok(())
}
/// Validates exact destination task references and unique source assignments without choosing order.
pub fn validate_integrations(
    tasks: &[PlanTask],
    order: &[PlanIntegration],
) -> Result<(), ValidationErrors> {
    let mut sources = std::collections::BTreeSet::new();
    for step in order {
        if !sources.insert(&step.source_assignment) {
            return Err(ValidationErrors::field(
                "integration_order",
                "duplicate_source",
            ));
        }
        if !tasks.iter().any(|task| task.task_id == step.task_id) {
            return Err(ValidationErrors::field("integration_order", "unknown_task"));
        }
    }
    Ok(())
}
/// Computes the service-owned digest, excluding any caller-supplied digest itself.
/// Length-framed fields and vectors prevent delimiter ambiguity and JSON key-order differences.
pub fn content_hash(plan: &PlanRevision) -> Result<ActorId, ValidationErrors> {
    let mut hash = Sha256::new();
    hash.update(PLAN_DIGEST_DOMAIN);
    match (&plan.git_identity, plan.git_identity_revision) {
        (Some(identity), Some(revision)) => {
            hash.update([1]);
            text(&mut hash, &identity.name);
            text(&mut hash, &identity.email);
            hash.update(revision.get().to_be_bytes());
        }
        (None, None) => hash.update([0]),
        _ => {
            return Err(ValidationErrors::field(
                "git_identity_revision",
                "git_identity_pair_required",
            ));
        }
    }
    text(&mut hash, plan.plan_id.as_str());
    hash.update(plan.revision.get().to_be_bytes());
    text(&mut hash, plan.project_id.as_str());
    text(&mut hash, &plan.scope);
    hash.update((plan.tasks.len() as u64).to_be_bytes());
    for task in &plan.tasks {
        text(&mut hash, task.task_id.as_str());
        text(&mut hash, task.role_id.as_str());
        text(&mut hash, &task.brief);
        for values in [
            task.write_files
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            task.write_directories.iter().map(String::as_str).collect(),
            task.depends_on.iter().map(|id| id.as_str()).collect(),
        ] {
            hash.update((values.len() as u64).to_be_bytes());
            for value in values {
                text(&mut hash, value);
            }
        }
    }
    hash.update((plan.integration_order.len() as u64).to_be_bytes());
    for step in &plan.integration_order {
        text(&mut hash, step.source_assignment.as_str());
        text(&mut hash, step.source_start_revision.as_str());
        text(&mut hash, step.source_plan_id.as_str());
        hash.update(step.source_plan_revision.get().to_be_bytes());
        text(&mut hash, step.source_plan_hash.as_str());
        text(&mut hash, step.task_id.as_str());
    }
    for values in [
        plan.assumptions
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        plan.acceptance_criteria
            .iter()
            .map(String::as_str)
            .collect(),
        plan.model_assignments
            .iter()
            .map(|id| id.as_str())
            .collect(),
        plan.allowed_permissions
            .iter()
            .map(|id| id.as_str())
            .collect(),
    ] {
        hash.update((values.len() as u64).to_be_bytes());
        for value in values {
            text(&mut hash, value);
        }
    }
    match (&plan.validation, plan.validation_revision) {
        (Some(validation), Some(revision)) => {
            hash.update([1]);
            hash.update(revision.get().to_be_bytes());
            text(&mut hash, validation.reviewer_role_id.as_str());
            match validation.max_repair_rounds {
                Some(limit) => {
                    hash.update([1]);
                    hash.update(limit.get().to_be_bytes());
                }
                None => hash.update([0]),
            }
            hash.update((validation.required_gates.len() as u64).to_be_bytes());
            for gate in &validation.required_gates {
                text(&mut hash, gate.gate_id.as_str());
                hash.update(gate.timeout_ms.get().to_be_bytes());
                hash.update((gate.argv.len() as u64).to_be_bytes());
                for argument in &gate.argv {
                    text(&mut hash, argument);
                }
            }
        }
        (None, None) => hash.update([0]),
        _ => {
            return Err(ValidationErrors::field(
                "validation_revision",
                "validation_pair_required",
            ));
        }
    }
    ActorId::new(hex::encode(hash.finalize()))
        .map_err(|_| ValidationErrors::field("content_hash", "invalid_plan_digest"))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::{PlanRevision, PlanRevisionData};
    use ironloom_core::*;
    fn plan() -> PlanRevision {
        PlanRevision::new(PlanRevisionData {
            git_identity: None,
            git_identity_revision: None,
            integration_order: vec![],
            tasks: vec![],
            validation: None,
            validation_revision: None,
            plan_id: PlanId::new("plan").unwrap(),
            revision: Counter::new(1),
            project_id: ProjectId::new("project").unwrap(),
            scope: "exact work".into(),
            assumptions: vec!["one".into()],
            acceptance_criteria: vec!["tested".into()],
            content_hash: ActorId::new("untrusted-input").unwrap(),
            model_assignments: vec![ModelProfileId::new("selected").unwrap()],
            allowed_permissions: vec![ActorId::new("workspace.read:v1").unwrap()],
        })
        .unwrap()
    }
    #[test]
    fn git_attribution_and_material_revision_are_approval_content() {
        let unknown = plan();
        let unknown_hash = content_hash(&unknown).unwrap();
        let mut selected = (*unknown).clone();
        selected.git_identity = Some(
            ironloom_core::git::GitIdentity::new(ironloom_core::git::GitIdentityData {
                name: "Selected Author".into(),
                email: "selected@example.invalid".into(),
            })
            .unwrap(),
        );
        selected.git_identity_revision = Some(Counter::new(2));
        let selected = PlanRevision::new(selected).unwrap();
        let selected_hash = content_hash(&selected).unwrap();
        assert_ne!(unknown_hash, selected_hash);
        for (name, email, revision) in [
            ("Changed Author", "selected@example.invalid", 2),
            ("Selected Author", "changed@example.invalid", 2),
            ("Selected Author", "selected@example.invalid", 4),
        ] {
            let mut changed = (*selected).clone();
            changed.git_identity = Some(
                ironloom_core::git::GitIdentity::new(ironloom_core::git::GitIdentityData {
                    name: name.into(),
                    email: email.into(),
                })
                .unwrap(),
            );
            changed.git_identity_revision = Some(Counter::new(revision));
            assert_ne!(
                content_hash(&PlanRevision::new(changed).unwrap()).unwrap(),
                selected_hash
            );
        }
        let mut unpaired = (*selected).clone();
        unpaired.git_identity_revision = None;
        assert!(PlanRevision::new(unpaired).is_err());
    }
    fn task(id: &str, dependencies: &[&str]) -> PlanTask {
        PlanTask::new(crate::factory::PlanTaskData {
            task_id: WorkItemId::new(id).unwrap(),
            role_id: ActorId::new("implementor").unwrap(),
            brief: "Implement exactly the approved change".into(),
            write_files: vec!["src/change.rs".into()],
            write_directories: vec![],
            depends_on: dependencies
                .iter()
                .map(|id| WorkItemId::new(*id).unwrap())
                .collect(),
        })
        .unwrap()
    }
    #[test]
    fn task_graph_accepts_forward_dependencies_but_rejects_ambiguous_or_cyclic_work() {
        let valid = vec![task("test", &["implement"]), task("implement", &[])];
        assert!(validate_tasks(&valid).is_ok());
        assert!(
            validate_tasks(&[]).is_ok(),
            "read-only plans need not invent implementation tasks"
        );
        for tasks in [
            vec![task("same", &[]), task("same", &[])],
            vec![task("test", &["missing"])],
            vec![task("a", &["b"]), task("b", &["a"])],
            vec![task("a", &["b"]), task("b", &["c"]), task("c", &["a"])],
        ] {
            assert!(validate_tasks(&tasks).is_err());
            let mut plan = (*plan()).clone();
            plan.tasks = tasks;
            assert!(
                PlanRevision::new(plan).is_err(),
                "invalid dependencies must never reach approval"
            );
        }
        let mut invalid = (*task("a", &[])).clone();
        invalid.depends_on = vec![invalid.task_id.clone()];
        assert!(PlanTask::new(invalid).is_err());
        let mut invalid = (*task("a", &["b"])).clone();
        invalid.depends_on.push(WorkItemId::new("b").unwrap());
        assert!(PlanTask::new(invalid).is_err());
        for path in [
            "../outside",
            ".git/config",
            ".ironloom/private",
            "a//b",
            "",
            "a\\b",
        ] {
            let mut invalid = (*task("a", &[])).clone();
            invalid.write_files = vec![path.into()];
            assert!(PlanTask::new(invalid).is_err(), "{path}");
        }
        let mut invalid = (*task("a", &[])).clone();
        invalid.write_directories = invalid.write_files.clone();
        assert!(PlanTask::new(invalid).is_err());
        let mut invalid = (*task("a", &[])).clone();
        invalid.brief = "  ".into();
        assert!(PlanTask::new(invalid).is_err());
    }
    fn integration(source: &str, task: &str) -> PlanIntegration {
        PlanIntegration::new(crate::factory::PlanIntegrationData {
            source_assignment: AssignmentId::new(source).unwrap(),
            source_start_revision: ActorId::new("source-start").unwrap(),
            source_plan_id: PlanId::new("source-plan").unwrap(),
            source_plan_revision: Counter::new(1),
            source_plan_hash: ActorId::new("source-plan-hash").unwrap(),
            task_id: WorkItemId::new(task).unwrap(),
        })
        .unwrap()
    }
    #[test]
    fn ordered_integrations_are_strict_and_hash_every_original_source_binding() {
        let mut data = (*plan()).clone();
        data.tasks = vec![task("integrate", &[]), task("other", &[])];
        data.integration_order = vec![
            integration("source-a", "integrate"),
            integration("source-b", "other"),
        ];
        let original = PlanRevision::new(data).unwrap();
        let expected = content_hash(&original).unwrap();
        for field in [
            "assignment",
            "start",
            "plan",
            "revision",
            "hash",
            "task",
            "order",
        ] {
            let mut changed = (*original).clone();
            let mut step = (*changed.integration_order[0]).clone();
            match field {
                "assignment" => {
                    step.source_assignment = AssignmentId::new("different-source").unwrap()
                }
                "start" => step.source_start_revision = ActorId::new("different-start").unwrap(),
                "plan" => step.source_plan_id = PlanId::new("different-plan").unwrap(),
                "revision" => step.source_plan_revision = Counter::new(2),
                "hash" => step.source_plan_hash = ActorId::new("different-hash").unwrap(),
                "task" => step.task_id = WorkItemId::new("other").unwrap(),
                _ => {}
            }
            changed.integration_order[0] = PlanIntegration::new(step).unwrap();
            if field == "order" {
                changed.integration_order.reverse();
            }
            assert_ne!(
                content_hash(&PlanRevision::new(changed).unwrap()).unwrap(),
                expected,
                "{field}"
            );
        }
        let mut duplicate = (*original).clone();
        duplicate.integration_order[1] = duplicate.integration_order[0].clone();
        assert!(PlanRevision::new(duplicate).is_err());
        let mut missing = (*original).clone();
        missing.integration_order = vec![integration("source", "missing")];
        assert!(PlanRevision::new(missing).is_err());
    }

    #[test]
    fn every_task_authority_field_is_hashed_before_human_approval() {
        let mut data = (*plan()).clone();
        data.tasks = vec![task("first", &[]), task("second", &[])];
        let original = PlanRevision::new(data).unwrap();
        let expected = content_hash(&original).unwrap();
        assert_ne!(expected, content_hash(&plan()).unwrap());
        for field in [
            "id",
            "role",
            "brief",
            "files",
            "directories",
            "dependencies",
            "order",
        ] {
            let mut changed = (*original).clone();
            let mut selected = (*changed.tasks[1]).clone();
            match field {
                "id" => selected.task_id = WorkItemId::new("other").unwrap(),
                "role" => selected.role_id = ActorId::new("tester").unwrap(),
                "brief" => selected.brief.push('!'),
                "files" => selected.write_files.push("src/other.rs".into()),
                "directories" => selected.write_directories.push("tests".into()),
                "dependencies" => selected.depends_on.push(WorkItemId::new("first").unwrap()),
                _ => {}
            }
            changed.tasks[1] = PlanTask::new(selected).unwrap();
            if field == "order" {
                changed.tasks.reverse();
            }
            assert_ne!(
                expected,
                content_hash(&PlanRevision::new(changed).unwrap()).unwrap(),
                "{field}"
            );
        }
    }
    #[test]
    fn every_approved_scope_component_changes_the_service_digest() {
        let original = plan();
        let expected = content_hash(&original).unwrap();
        for field in [
            "id",
            "revision",
            "project",
            "scope",
            "assumptions",
            "criteria",
            "models",
            "permissions",
        ] {
            let mut changed = (*original).clone();
            match field {
                "id" => changed.plan_id = PlanId::new("other").unwrap(),
                "revision" => changed.revision = Counter::new(2),
                "project" => changed.project_id = ProjectId::new("other").unwrap(),
                "scope" => changed.scope.push('!'),
                "assumptions" => changed.assumptions.push("another".into()),
                "criteria" => changed.acceptance_criteria.push("another".into()),
                "models" => changed
                    .model_assignments
                    .push(ModelProfileId::new("other").unwrap()),
                _ => changed
                    .allowed_permissions
                    .push(ActorId::new("workspace.write:v1").unwrap()),
            }
            assert_ne!(
                content_hash(&PlanRevision::new(changed).unwrap()).unwrap(),
                expected,
                "{field}"
            );
        }
        let mut ignored = (*original).clone();
        ignored.content_hash = ActorId::new("forged-approval").unwrap();
        assert_eq!(
            content_hash(&PlanRevision::new(ignored).unwrap()).unwrap(),
            expected
        );
    }
    #[test]
    fn validation_policy_and_its_material_revision_are_approval_content() {
        let mut data = (*plan()).clone();
        data.validation = Some(
            ironloom_gates::factory::ProjectValidation::new(
                ironloom_gates::factory::ProjectValidationData {
                    max_repair_rounds: None,
                    required_gates: vec![
                        ironloom_gates::factory::GateSpec::new(
                            ironloom_gates::factory::GateSpecData {
                                gate_id: ActorId::new("tests").unwrap(),
                                argv: vec!["check".into(), "".into()],
                                timeout_ms: Counter::new(10),
                            },
                        )
                        .unwrap(),
                    ],
                    reviewer_role_id: ActorId::new("reviewer").unwrap(),
                },
            )
            .unwrap(),
        );
        assert!(PlanRevision::new(data.clone()).is_err());
        data.validation_revision = Some(Counter::new(3));
        let original = PlanRevision::new(data).unwrap();
        let expected = content_hash(&original).unwrap();
        assert_ne!(expected, content_hash(&plan()).unwrap());
        for field in ["epoch", "reviewer", "repair", "argv", "timeout", "gate"] {
            let mut changed = (*original).clone();
            if field == "epoch" {
                changed.validation_revision = Some(Counter::new(5));
            } else {
                let mut policy = (**changed.validation.as_ref().unwrap()).clone();
                if field == "repair" {
                    policy.max_repair_rounds = Some(Counter::new(1));
                } else if field == "reviewer" {
                    policy.reviewer_role_id = ActorId::new("other").unwrap();
                } else {
                    let mut gate = (*policy.required_gates[0]).clone();
                    match field {
                        "argv" => gate.argv.push("--all".into()),
                        "timeout" => gate.timeout_ms = Counter::new(11),
                        _ => gate.gate_id = ActorId::new("other").unwrap(),
                    }
                    policy.required_gates[0] =
                        ironloom_gates::factory::GateSpec::new(gate).unwrap();
                }
                changed.validation =
                    Some(ironloom_gates::factory::ProjectValidation::new(policy).unwrap());
            }
            assert_ne!(
                expected,
                content_hash(&PlanRevision::new(changed).unwrap()).unwrap(),
                "{field}"
            );
        }
        let mut missing = (*original).clone();
        missing.validation = None;
        assert!(PlanRevision::new(missing).is_err());
        let mut zero = (*original).clone();
        zero.validation_revision = Some(Counter::new(0));
        assert!(PlanRevision::new(zero).is_err());
    }
    #[test]
    fn adjacent_values_cannot_collide_by_delimiter_or_vector_boundaries() {
        let mut first = (*plan()).clone();
        first.assumptions = vec!["ab".into(), "c".into()];
        let mut second = first.clone();
        second.assumptions = vec!["a".into(), "bc".into()];
        assert_ne!(
            content_hash(&PlanRevision::new(first).unwrap()).unwrap(),
            content_hash(&PlanRevision::new(second).unwrap()).unwrap()
        );
    }
}
