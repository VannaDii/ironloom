//! Canonical current plan identity; approval binds exact scope, selected profiles and permissions.
use crate::factory::PlanRevision;
use ironloom_core::{ActorId, validation::ValidationErrors};
use sha2::{Digest, Sha256};

const PLAN_DIGEST_DOMAIN: &[u8] = b"ironloom-plan-v1";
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
