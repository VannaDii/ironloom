//! Shared software factory contracts.
use ironloom_core::validation::{ValidationErrors, positive};
use ironloom_core::*;
ironloom_core::contract! {
/// Validated factory record.
ValidationContent, ValidationContentData {
    /// Reviewed assignment.
    assignment_id: AssignmentId,
    /// Exact content including dirty files, not only commit SHA.
    source_digest: ActorId,
    /// Exclusive final-validation ownership.
    mutation_fence: Counter,
    /// Active edits drained before gates and coordinated commit.
    mutations_drained: bool,
} |value| {
    let _ = value;
    positive("mutation_fence", value.mutation_fence)?;
    if !value.mutations_drained {
        return Err(ValidationErrors::field("mutations_drained", "active_edits"));
    }
    Ok(())
}
}

ironloom_core::contract! {
/// One owner-configured required check. Exact argv is executed only through the runtime's
/// original-process gate boundary with read-only source and separately allowed artifact output.
/// This value never grants source writes, reviewer authority or delivery permission.
GateSpec, GateSpecData {
    /// Stable project-local identity, not an executable or a role-selected shortcut.
    gate_id: ActorId,
    /// Exact executable and arguments. No inferred shell or substituted command is selected.
    argv: Vec<String>,
    /// Explicit bounded lifetime in milliseconds.
    timeout_ms: Counter,
} |value| {
    ironloom_core::commands::validate_command(&value.argv,value.timeout_ms)
}
}

#[cfg(test)]
mod gate_spec_tests {
    use super::*;
    #[test]
    fn construction_preserves_exact_arguments_and_rejects_unbounded_commands() {
        let original = GateSpecData {
            gate_id: ActorId::new("tests").unwrap(),
            argv: vec![
                "/usr/bin/env".into(),
                "OUTPUT=/artifacts/checks".into(),
                "check".into(),
                "".into(),
            ],
            timeout_ms: Counter::new(1),
        };
        let valid = GateSpec::new(original.clone()).unwrap();
        assert_eq!(valid.argv, original.argv);
        for (argv, time) in [
            (vec![], 1),
            (vec!["x\0y".into()], 1),
            (vec!["check".into()], 0),
        ] {
            assert!(
                GateSpec::new(GateSpecData {
                    argv,
                    timeout_ms: Counter::new(time),
                    ..original.clone()
                })
                .is_err()
            );
        }
    }
}

ironloom_core::contract! {
/// Explicit project validation requirements set by a currently authorized project manager.
/// Missing configuration is unknown, not an empty gate list or a default reviewer.
ProjectValidation, ProjectValidationData {
    /// Exact owner/repository-required gate selections; no additional gates are invented.
    required_gates: Vec<GateSpec>,
    /// Exact existing enabled reviewer role; effective configuration checks role membership.
    reviewer_role_id: ActorId,
    /// Explicit finite automatic repair budget; absent disables automatic repair.
    max_repair_rounds: Option<Counter>,
} |value| {
    let ids=value.required_gates.iter().map(|gate|&gate.gate_id).collect::<std::collections::BTreeSet<_>>();
    if ids.len()!=value.required_gates.len() {
        return Err(ValidationErrors::field("required_gates","duplicate_gate"));
    }
    Ok(())
}
}

#[cfg(test)]
mod project_validation_tests {
    use super::*;
    #[test]
    fn exact_selection_has_no_default_reviewer_and_duplicate_gate_ids_fail() {
        let decode = ironloom_core::validation::decode::<ProjectValidation>;
        assert!(decode(br#"{"required_gates":[]}"#).is_err());
        assert!(decode(br#"{"required_gates":[{"gate_id":"tests","argv":["check"],"timeout_ms":"1"},{"gate_id":"tests","argv":["other"],"timeout_ms":"1"}],"reviewer_role_id":"custom-review"}"#).is_err());
        let value = decode(br#"{"required_gates":[],"reviewer_role_id":"custom-review"}"#).unwrap();
        assert!(value.max_repair_rounds.is_none());
        let explicit = decode(
            br#"{"required_gates":[],"reviewer_role_id":"custom-review","max_repair_rounds":"2"}"#,
        )
        .unwrap();
        assert_eq!(explicit.max_repair_rounds, Some(Counter::new(2)));
        assert!(decode(br#"{"required_gates":[],"reviewer_role_id":"custom-review","max_repair_rounds":2}"#).is_err());
        assert!(value.required_gates.is_empty());
        assert_eq!(value.reviewer_role_id.as_str(), "custom-review");
        assert!(ProjectValidation::new((*value).clone()).is_ok());
    }
}

/// The configured independent reviewer's explicit decision on one exact inspected target.
/// Neither decision grants human plan approval, source writes, GitHub merge or deployment rights.
#[derive(
    Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    /// The exact current content satisfies the approved requirements and configured checks.
    Approve,
    /// The exact target needs corrections; this does not automatically reopen frozen source.
    ChangesRequested,
}

impl ironloom_core::validation::Validate for ReviewDecision {
    fn validate(&self) -> Result<(), ValidationErrors> {
        Ok(())
    }
}

#[cfg(test)]
mod review_tests {
    use super::ReviewDecision;
    #[test]
    fn review_decisions_are_explicit_and_do_not_decode_completion_prose() {
        assert_eq!(
            *ironloom_core::validation::decode::<
                ironloom_core::validation::Validated<ReviewDecision>,
            >(br#""approve""#)
            .unwrap(),
            ReviewDecision::Approve
        );
        assert_eq!(
            *ironloom_core::validation::decode::<
                ironloom_core::validation::Validated<ReviewDecision>,
            >(br#""changes_requested""#)
            .unwrap(),
            ReviewDecision::ChangesRequested
        );
        for invalid in ["null", "\"complete\"", "{}", "true"] {
            assert!(
                ironloom_core::validation::decode::<
                    ironloom_core::validation::Validated<ReviewDecision>,
                >(invalid.as_bytes())
                .is_err(),
                "{invalid}"
            );
        }
    }
}
