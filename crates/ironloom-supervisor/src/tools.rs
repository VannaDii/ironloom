//! Typed workflow proposals. Model arguments describe work and never supply execution identities.
use ironloom_core::{
    ActorId, ModelProfileId, WorkItemId,
    validation::{Validate, Validated, ValidationErrors, decode, required},
};
use ironloom_models::factory::{ToolDefinition, ToolDefinitionData, ToolInvocation};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The workflow gateway tool advertised to configured roles.
pub const WORKFLOW_TOOL: &str = "workflow";

/// Plan permission required before a role can receive workspace write ownership.
pub const WORKSPACE_WRITE_PERMISSION: &str = "workspace.write";

/// Approved-plan permission for explicitly configured branch/PR delivery, never merge or deployment.
pub const PUBLICATION_PERMISSION: &str = "publication.publish";

/// A role's complete proposed workflow action; the service supplies all authority and correlation.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkflowActionData {
    /// Ask the human a material question and await its scoped durable answer.
    Ask {
        /// Original question wording, retained with the answer.
        text: String,
        /// Exact offered choice identifiers.
        choices: Vec<ActorId>,
        /// Whether more than one offered choice is permitted.
        allow_multiple: bool,
        /// Whether the human may supply free text.
        allow_text: bool,
    },
    /// Publish reviewable scope; the service assigns revision/hash and clears older approval.
    Plan {
        /// Proposed work scope, including tasks and dependencies.
        scope: String,
        /// Exact tasks and dependencies presented for human approval.
        tasks: Vec<ironloom_process_graph::factory::PlanTask>,
        /// Ordered source assignment/task selections; the service binds exact source provenance.
        integration_order: Vec<ironloom_process_graph::factory::PlanIntegrationSelection>,
        /// Unanswered assumptions retained for the approving human.
        assumptions: Vec<String>,
        /// Observable requirements that guide implementation, validation and review.
        acceptance_criteria: Vec<String>,
        /// Explicit existing configured profiles used by the proposed work.
        model_assignments: Vec<ModelProfileId>,
        /// Requested operation identifiers, still subject to grants and delivery configuration.
        allowed_permissions: Vec<ActorId>,
    },
    /// Schedule focused work for an enabled role, without selecting or substituting its model.
    Delegate {
        /// Existing human-configured role identity.
        role_id: ActorId,
        /// Focused requirements and expected result, excluding another role's private transcript.
        brief: String,
        /// Exact files proposed for this worker's write ownership.
        write_files: Vec<String>,
        /// Proposed writable subtrees; the service enforces overlap and approved scope.
        write_directories: Vec<String>,
    },
    /// Dispatch one task from the exact current human-approved plan; the service derives its role and scope.
    DelegateTask {
        /// Plan-local identity, never an actual worker identity or arbitrary replacement scope.
        task_id: WorkItemId,
    },
    /// Record the configured independent reviewer's opinion on its service-bound exact target.
    /// The service supplies the target and all authority; this never grants delivery permission.
    Review {
        /// Explicit original opinion, separate from role completion prose.
        decision: ironloom_gates::factory::ReviewDecision,
        /// Focused explanation bound to the exact inspected target.
        summary: String,
    },
    /// Commit explicit approved source paths in a service-prepared exact-content decision round.
    /// The service supplies the original target and authority; this never permits publication.
    CommitSource {
        /// Exact ordinary task paths to include, without ignored-file overrides.
        paths: Vec<String>,
        /// Original commit message, retained before native Git effects.
        message: String,
    },
    /// Materialize the next approved ordered source in a service-prepared exact-target round.
    /// Destination, source record and parents are derived by the service, never model arguments.
    IntegrateSource {
        /// Original intended integration message, retained before native effects.
        message: String,
    },
    /// Finalize an exact saved materialization after real repair and fresh combined gates/review.
    /// No remote publication or source/parent replacement is authorized by this proposal.
    FinalizeIntegration {
        /// Exact approved ordinary paths; ignored files are never force-added.
        paths: Vec<String>,
        /// Original final two-parent commit message.
        message: String,
    },
    /// Report this role task's outcome; this alone never proves assignment gates or delivery.
    Complete {
        /// Focused outcome passed back to the assigning role.
        summary: String,
    },
}

/// Validated immutable workflow proposal; construction and every decode enforce the same invariants.
pub type WorkflowAction = Validated<WorkflowActionData>;

/// Builds the single typed workflow schema; adapters only transport it and never execute it.
pub fn definition() -> Result<ToolDefinition, ValidationErrors> {
    let mut schema = serde_json::to_value(schemars::schema_for!(WorkflowAction))
        .map_err(|_| ValidationErrors::field("tools", "schema_unavailable"))?;
    schema["type"] = serde_json::Value::String("object".into());
    ToolDefinition::new(ToolDefinitionData {
        name: ActorId::new(WORKFLOW_TOOL).expect("static tool name"),
        description: "Ask material questions, propose an exact plan, delegate approved task IDs with exact configured roles and ownership (or read-only planning roles before approval), record an independent exact-target review, commit explicit approved paths or integrate the next approved ordered source only in an exact service-prepared round, finalize only after fresh combined validation, or report this task's outcome. All proposals are checked by the service; this tool grants no execution or delivery authority.".into(),
        input_schema: schema,
    })
}

/// Decodes only complete advertised workflow arguments, rejecting invented identity/authority fields.
pub fn action(call: &ToolInvocation) -> Result<WorkflowAction, ValidationErrors> {
    if call.name.as_str() != WORKFLOW_TOOL {
        return Err(ValidationErrors::field("name", "workflow_tool_required"));
    }
    decode(
        &serde_json::to_vec(&call.arguments)
            .map_err(|_| ValidationErrors::field("arguments", "invalid_workflow_action"))?,
    )
}

impl Validate for WorkflowActionData {
    fn validate(&self) -> Result<(), ValidationErrors> {
        match self {
            WorkflowActionData::Ask {
                text,
                choices,
                allow_text,
                ..
            } => {
                required("text", text)?;
                if choices.is_empty() && !allow_text {
                    return Err(ValidationErrors::field("choices", "answer_mode_required"));
                }
                if choices
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    != choices.len()
                {
                    return Err(ValidationErrors::field("choices", "duplicate_choice"));
                }
            }
            WorkflowActionData::Plan {
                scope,
                tasks,
                integration_order,
                assumptions,
                acceptance_criteria,
                model_assignments,
                allowed_permissions,
            } => {
                required("scope", scope)?;
                ironloom_process_graph::plan::validate_tasks(tasks)?;
                ironloom_process_graph::plan::validate_integration_selections(
                    tasks,
                    integration_order,
                )?;
                if acceptance_criteria.is_empty() {
                    return Err(ValidationErrors::field("acceptance_criteria", "required"));
                }
                for text in assumptions.iter().chain(acceptance_criteria) {
                    required("plan", text)?;
                }
                if model_assignments
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    != model_assignments.len()
                    || allowed_permissions
                        .iter()
                        .collect::<std::collections::BTreeSet<_>>()
                        .len()
                        != allowed_permissions.len()
                {
                    return Err(ValidationErrors::field("plan", "duplicate_selection"));
                }
            }
            WorkflowActionData::Delegate {
                brief,
                write_files,
                write_directories,
                ..
            } => {
                required("brief", brief)?;
                if write_files
                    .iter()
                    .chain(write_directories)
                    .any(|path| !ironloom_worktrees::files::ordinary_path(path))
                {
                    return Err(ValidationErrors::field(
                        "paths",
                        "relative_normal_path_required",
                    ));
                }
            }
            WorkflowActionData::DelegateTask { .. } => {}
            WorkflowActionData::IntegrateSource { message } => validate_commit_message(message)?,
            WorkflowActionData::CommitSource { paths, message }
            | WorkflowActionData::FinalizeIntegration { paths, message } => {
                validate_commit_message(message)?;
                if paths.is_empty()
                    || paths
                        .iter()
                        .any(|path| !ironloom_worktrees::files::ordinary_path(path))
                    || paths
                        .iter()
                        .collect::<std::collections::BTreeSet<_>>()
                        .len()
                        != paths.len()
                {
                    return Err(ValidationErrors::field(
                        "paths",
                        "unique_relative_paths_required",
                    ));
                }
            }
            WorkflowActionData::Complete { summary }
            | WorkflowActionData::Review { summary, .. } => required("summary", summary)?,
        }
        Ok(())
    }
}

fn validate_commit_message(message: &str) -> Result<(), ValidationErrors> {
    required("message", message)?;
    if message.contains('\0') {
        return Err(ValidationErrors::field("message", "invalid_commit_message"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironloom_core::ToolCallId;
    use ironloom_models::factory::ToolInvocationData;
    fn call(arguments: serde_json::Value) -> ToolInvocation {
        ToolInvocation::new(ToolInvocationData {
            tool_call_id: ToolCallId::new("call").unwrap(),
            name: ActorId::new(WORKFLOW_TOOL).unwrap(),
            arguments,
        })
        .unwrap()
    }
    #[test]
    fn bound_integration_construction_and_serde_reject_missing_or_invented_provenance() {
        use ironloom_process_graph::factory::PlanIntegration;
        let valid = serde_json::json!({"source_assignment":"source","source_start_revision":"exact-start","source_plan_id":"source-plan","source_plan_revision":"1","source_plan_hash":"source-hash","task_id":"integrate"});
        let bound: PlanIntegration = serde_json::from_value(valid.clone()).unwrap();
        assert!(PlanIntegration::new((*bound).clone()).is_ok());
        for field in ["revision", "missing", "destination"] {
            let mut invalid = valid.clone();
            match field {
                "revision" => invalid["source_plan_revision"] = serde_json::json!("0"),
                "missing" => {
                    invalid.as_object_mut().unwrap().remove("source_plan_hash");
                }
                _ => invalid["destination_assignment"] = serde_json::json!("other"),
            }
            assert!(
                serde_json::from_value::<PlanIntegration>(invalid).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn integration_selections_reference_real_tasks_without_accepting_refs_or_destination() {
        let valid = serde_json::json!({"action":"plan","scope":"Integrate approved source", "tasks":[{"task_id":"integrate", "role_id":"implementor", "brief":"Integrate exact source", "write_files":[], "write_directories":["src"], "depends_on":[]}], "integration_order":[{"source_assignment":"source", "task_id":"integrate"}], "assumptions":[], "acceptance_criteria":["Combined checks pass"], "model_assignments":[], "allowed_permissions":[]});
        assert!(action(&call(valid.clone())).is_ok());
        for field in ["missing", "duplicate", "task", "destination", "ref"] {
            let mut invalid = valid.clone();
            match field {
                "missing" => {
                    invalid.as_object_mut().unwrap().remove("integration_order");
                }
                "duplicate" => {
                    let step = invalid["integration_order"][0].clone();
                    invalid["integration_order"]
                        .as_array_mut()
                        .unwrap()
                        .push(step);
                }
                "task" => invalid["integration_order"][0]["task_id"] = serde_json::json!("missing"),
                "destination" => {
                    invalid["integration_order"][0]["destination_assignment"] =
                        serde_json::json!("other")
                }
                _ => invalid["integration_order"][0]["ref"] = serde_json::json!("arbitrary"),
            }
            assert!(action(&call(invalid)).is_err(), "{field}");
        }
    }

    #[test]
    fn ordered_integration_proposals_cannot_supply_targets_refs_or_override_paths() {
        for valid in [
            serde_json::json!({"action":"integrate_source","message":"Merge exact approved source"}),
            serde_json::json!({"action":"finalize_integration","paths":["src/change.rs"],"message":"Merge reviewed combined work"}),
        ] {
            let proposal = action(&call(valid.clone())).unwrap();
            assert!(WorkflowAction::new((*proposal).clone()).is_ok());
            for field in [
                "source_assignment",
                "destination_assignment",
                "ref",
                "position",
                "worker_id",
                "round",
                "force",
            ] {
                let mut invalid = valid.clone();
                invalid[field] = serde_json::json!("invented");
                assert!(action(&call(invalid.clone())).is_err(), "{field}");
                assert!(
                    serde_json::from_value::<WorkflowAction>(invalid).is_err(),
                    "{field}"
                );
            }
            for message in [" ", "message\0suffix"] {
                let mut invalid = valid.clone();
                invalid["message"] = serde_json::json!(message);
                assert!(action(&call(invalid)).is_err());
            }
        }
        for paths in [
            serde_json::json!([]),
            serde_json::json!(["../outside"]),
            serde_json::json!([".ironloom/private"]),
            serde_json::json!(["src/change.rs", "src/change.rs"]),
        ] {
            assert!(action(&call(serde_json::json!({"action":"finalize_integration","paths":paths,"message":"Exact merge"}))).is_err());
        }
    }

    #[test]
    fn source_commit_is_strict_data_without_authority_or_path_overrides() {
        let valid = serde_json::json!({"action":"commit_source", "paths":["src/change.rs"], "message":"fix: apply reviewed change"});
        let proposal = action(&call(valid.clone())).unwrap();
        assert!(WorkflowAction::new((*proposal).clone()).is_ok());
        for (field, value) in [
            ("paths", serde_json::json!([])),
            ("paths", serde_json::json!(["../outside"])),
            ("paths", serde_json::json!([".ironloom/private"])),
            (
                "paths",
                serde_json::json!(["src/change.rs", "src/change.rs"]),
            ),
            ("message", serde_json::json!(" ")),
            ("message", serde_json::json!("message\u{0000}suffix")),
            ("worker_id", serde_json::json!("invented")),
            ("round", serde_json::json!("invented")),
            ("force", serde_json::json!(true)),
        ] {
            let mut invalid = valid.clone();
            invalid[field] = value;
            assert!(action(&call(invalid.clone())).is_err(), "{field}");
            assert!(
                serde_json::from_value::<WorkflowAction>(invalid).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn task_constructor_direct_serde_and_nested_plan_decode_share_strict_scope_checks() {
        use ironloom_process_graph::factory::PlanTask;
        let valid = serde_json::json!({"task_id":"implement", "role_id":"custom-role", "brief":"Implement exactly this task",
            "write_files":["src/change.rs"], "write_directories":[], "depends_on":[]});
        let task: PlanTask = serde_json::from_value(valid.clone()).unwrap();
        assert!(PlanTask::new((*task).clone()).is_ok());
        assert!(decode::<PlanTask>(&serde_json::to_vec(&valid).unwrap()).is_ok());
        for field in ["brief", "paths", "self", "duplicate", "identity", "null"] {
            let mut invalid = valid.clone();
            match field {
                "brief" => invalid["brief"] = serde_json::json!(" "),
                "paths" => invalid["write_files"] = serde_json::json!(["../outside"]),
                "self" => invalid["depends_on"] = serde_json::json!(["implement"]),
                "duplicate" => invalid["depends_on"] = serde_json::json!(["other", "other"]),
                "identity" => invalid["worker_id"] = serde_json::json!("foreign"),
                _ => invalid["depends_on"] = serde_json::Value::Null,
            }
            assert!(
                serde_json::from_value::<PlanTask>(invalid.clone()).is_err(),
                "{field}"
            );
            assert!(
                decode::<PlanTask>(&serde_json::to_vec(&invalid).unwrap()).is_err(),
                "{field}"
            );
            let plan = serde_json::json!({"action":"plan", "scope":"Exact work", "integration_order":[], "tasks":[invalid],
                "assumptions":[], "acceptance_criteria":["Tested"], "model_assignments":[], "allowed_permissions":[]});
            assert!(action(&call(plan)).is_err(), "nested {field}");
        }
        let mut invalid = (*task).clone();
        invalid.brief.clear();
        assert!(PlanTask::new(invalid).is_err());
        let mut plan = serde_json::json!({"action":"plan", "scope":"Exact work", "integration_order":[], "tasks":[valid],
            "assumptions":[], "acceptance_criteria":["Tested"], "model_assignments":[], "allowed_permissions":[]});
        assert!(action(&call(plan.clone())).is_ok());
        plan.as_object_mut().unwrap().remove("tasks");
        assert!(
            action(&call(plan)).is_err(),
            "missing tasks must not imply a legacy approval scope"
        );
    }
    #[test]
    fn approved_task_delegation_accepts_only_the_plan_local_identity() {
        let valid = serde_json::json!({"action":"delegate_task", "task_id":"implement"});
        assert!(action(&call(valid.clone())).is_ok());
        for field in [
            "worker_id",
            "role_id",
            "brief",
            "write_files",
            "depends_on",
            "approved",
        ] {
            let mut invalid = valid.clone();
            invalid[field] = serde_json::json!("replacement");
            assert!(action(&call(invalid)).is_err(), "{field}");
        }
        for invalid in [
            serde_json::json!({"action":"delegate_task"}),
            serde_json::json!({"action":"delegate_task", "task_id":null}),
            serde_json::json!({"action":"delegate_task", "task_id":""}),
        ] {
            assert!(action(&call(invalid)).is_err());
        }
    }
    #[test]
    fn schema_describes_only_proposals_and_never_accepts_worker_supplied_authority() {
        assert_eq!(definition().unwrap().input_schema["type"], "object");
        let valid = serde_json::json!({"action":"delegate", "role_id":"reviewer", "brief":"Review these changes independently", "write_files":[], "write_directories":[]});
        assert!(action(&call(valid.clone())).is_ok());
        for field in [
            "operator_id",
            "worker_id",
            "model_id",
            "approved",
            "credential_id",
        ] {
            let mut changed = valid.clone();
            changed[field] = serde_json::json!("invented");
            assert!(action(&call(changed)).is_err(), "{field}");
        }
    }
    #[test]
    fn shared_construction_deserialization_and_decode_enforce_identical_invariants() {
        let valid = WorkflowActionData::Complete {
            summary: "Recorded task result".into(),
        };
        let constructed = WorkflowAction::new(valid).unwrap();
        let bytes = serde_json::to_vec(&constructed).unwrap();
        assert!(serde_json::from_slice::<WorkflowAction>(&bytes).is_ok());
        assert!(decode::<WorkflowAction>(&bytes).is_ok());
        assert!(
            WorkflowAction::new(WorkflowActionData::Complete {
                summary: " ".into()
            })
            .is_err()
        );
        for invalid in [
            serde_json::json!({"action":"complete","summary":" "}),
            serde_json::json!({"action":"ask","text":"Choose","choices":[],"allow_multiple":false,"allow_text":false}),
            serde_json::json!({"action":"delegate","role_id":"implementor","brief":"Work","write_files":["../escape"],"write_directories":[]}),
        ] {
            let bytes = serde_json::to_vec(&invalid).unwrap();
            let draft: WorkflowActionData = serde_json::from_slice(&bytes).unwrap();
            assert!(WorkflowAction::new(draft).is_err());
            assert!(serde_json::from_slice::<WorkflowAction>(&bytes).is_err());
            assert!(decode::<WorkflowAction>(&bytes).is_err());
        }
    }
    #[test]
    fn review_preserves_explicit_decision_and_rejects_invented_target_authority() {
        let valid = serde_json::json!({"action":"review","decision":"approve","summary":"Exact target inspected"});
        assert!(action(&call(valid.clone())).is_ok());
        let constructed = WorkflowAction::new(WorkflowActionData::Review {
            decision: ironloom_gates::factory::ReviewDecision::ChangesRequested,
            summary: "Correct the inspected target".into(),
        })
        .unwrap();
        let bytes = serde_json::to_vec(&constructed).unwrap();
        assert!(serde_json::from_slice::<WorkflowAction>(&bytes).is_ok());
        assert!(decode::<WorkflowAction>(&bytes).is_ok());
        for field in [
            "worker_id",
            "target",
            "plan_id",
            "approved_by",
            "source_digest",
        ] {
            let mut changed = valid.clone();
            changed[field] = serde_json::json!("invented");
            assert!(action(&call(changed)).is_err(), "{field}");
        }
        for invalid in [
            serde_json::json!({"action":"review","decision":"approve","summary":" "}),
            serde_json::json!({"action":"review","decision":"complete","summary":"Done"}),
            serde_json::json!({"action":"review","decision":null,"summary":"Done"}),
        ] {
            assert!(action(&call(invalid)).is_err());
        }
    }
    #[test]
    fn incomplete_questions_empty_outcomes_and_escaping_write_scope_fail_before_dispatch() {
        for invalid in [
            serde_json::json!({"action":"ask","text":"Choose","choices":[],"allow_multiple":false,"allow_text":false}),
            serde_json::json!({"action":"complete","summary":" "}),
            serde_json::json!({"action":"delegate","role_id":"implementor","brief":"Work","write_files":["../secret"],"write_directories":[]}),
            serde_json::json!({"action":"plan","scope":"Work","assumptions":[],"acceptance_criteria":[],"model_assignments":[],"allowed_permissions":[]}),
        ] {
            assert!(action(&call(invalid)).is_err());
        }
    }
}
