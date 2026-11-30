//! Pure approval and configured-role checks. Editable role instructions retain workflow judgment.
use ironloom_config::factory::{ModelProfileConfiguration, RoleConfiguration};
use ironloom_core::{ActorId, OperatorId, ProjectId, validation::ValidationErrors};
use ironloom_process_graph::factory::{PlanApproval, PlanRevision};

/// Rejects changed scope/revision, forged human identity and cross-project approval.
pub fn approve(
    plan: &PlanRevision,
    approval: &PlanApproval,
    operator: &OperatorId,
    project: &ProjectId,
) -> Result<(), ValidationErrors> {
    if &plan.project_id != project
        || &approval.approved_by != operator
        || approval.plan_id != plan.plan_id
        || approval.revision != plan.revision
        || approval.content_hash != plan.content_hash
    {
        return Err(ValidationErrors::field(
            "plan",
            "exact_plan_approval_required",
        ));
    }
    Ok(())
}
/// Resolves only the enabled human-configured role/profile, without assigning a fallback.
pub fn configured_role<'a>(
    roles: &'a [RoleConfiguration],
    profiles: &'a [ModelProfileConfiguration],
    role: &ActorId,
) -> Result<(&'a RoleConfiguration, &'a ModelProfileConfiguration), ValidationErrors> {
    let selected = roles
        .iter()
        .find(|value| value.enabled && &value.role_id == role)
        .ok_or_else(|| ValidationErrors::field("role_id", "configured_role_required"))?;
    let profile = profiles
        .iter()
        .find(|value| Some(&value.profile_id) == selected.model_profile_id.as_ref())
        .ok_or_else(|| {
            ValidationErrors::field("model_profile_id", "configured_profile_required")
        })?;
    Ok((selected, profile))
}
#[cfg(test)]
mod tests {
    use super::*;
    use ironloom_core::*;
    use ironloom_process_graph::factory::{PlanApprovalData, PlanRevisionData};
    #[test]
    fn approval_is_exact_and_never_authorizes_another_human_or_scope() {
        let project = ProjectId::new("project").unwrap();
        let operator = OperatorId::new("owner").unwrap();
        let plan = PlanRevision::new(PlanRevisionData {
            git_identity: None,
            git_identity_revision: None,
            integration_order: vec![],
            tasks: vec![],
            validation: None,
            validation_revision: None,
            plan_id: PlanId::new("plan").unwrap(),
            revision: Counter::new(2),
            project_id: project.clone(),
            scope: "approved work".into(),
            assumptions: vec![],
            acceptance_criteria: vec!["focused tests".into()],
            content_hash: ActorId::new("scope-hash").unwrap(),
            model_assignments: vec![],
            allowed_permissions: vec![],
        })
        .unwrap();
        let approval = PlanApproval::new(PlanApprovalData {
            plan_id: plan.plan_id.clone(),
            revision: plan.revision,
            content_hash: plan.content_hash.clone(),
            approved_by: operator.clone(),
        })
        .unwrap();
        assert!(approve(&plan, &approval, &operator, &project).is_ok());
        for changed in ["revision", "scope", "human", "project"] {
            let mut value = (*approval).clone();
            let mut target = project.clone();
            match changed {
                "revision" => value.revision = Counter::new(1),
                "scope" => value.content_hash = ActorId::new("changed").unwrap(),
                "human" => value.approved_by = OperatorId::new("other").unwrap(),
                _ => target = ProjectId::new("other").unwrap(),
            }
            assert!(
                approve(
                    &plan,
                    &PlanApproval::new(value).unwrap(),
                    &operator,
                    &target
                )
                .is_err(),
                "{changed}"
            );
        }
    }
    #[test]
    fn disabled_or_unselected_roles_never_receive_a_substituted_profile() {
        let roles = ironloom_config::team::standard_team()
            .into_iter()
            .map(|role| role.unconfigured())
            .collect::<Vec<_>>();
        assert!(configured_role(&roles, &[], &ActorId::new("planner").unwrap()).is_err());
        assert!(configured_role(&roles, &[], &ActorId::new("unknown").unwrap()).is_err());
    }
}
