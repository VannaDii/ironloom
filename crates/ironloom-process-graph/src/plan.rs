//! Canonical current plan identity; approval binds exact scope, selected profiles and permissions.
use crate::factory::PlanRevision;
use ironloom_core::{ActorId, validation::ValidationErrors};
use sha2::{Digest, Sha256};

const PLAN_DIGEST_DOMAIN: &[u8] = b"ironloom-plan-v2";
fn text(hash: &mut Sha256, value: &str) {
    hash.update((value.len() as u64).to_be_bytes());
    hash.update(value.as_bytes());
}
/// Computes the service-owned digest, excluding any caller-supplied digest itself.
/// Length-framed fields and vectors prevent delimiter ambiguity and JSON key-order differences.
pub fn content_hash(plan: &PlanRevision) -> Result<ActorId, ValidationErrors> {
    let mut hash = Sha256::new();
    hash.update(PLAN_DIGEST_DOMAIN);
    text(&mut hash, plan.plan_id.as_str());
    hash.update(plan.revision.get().to_be_bytes());
    text(&mut hash, plan.project_id.as_str());
    text(&mut hash, &plan.scope);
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
        for field in ["epoch", "reviewer", "argv", "timeout", "gate"] {
            let mut changed = (*original).clone();
            if field == "epoch" {
                changed.validation_revision = Some(Counter::new(5));
            } else {
                let mut policy = (**changed.validation.as_ref().unwrap()).clone();
                if field == "reviewer" {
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
