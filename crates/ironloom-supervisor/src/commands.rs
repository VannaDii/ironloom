//! Validated command proposals; identities, writable scope, environment and roots come from the service.
use ironloom_core::{
    ActorId, Counter,
    validation::{Validate, Validated, ValidationErrors, decode},
};
use ironloom_models::factory::{ToolDefinition, ToolDefinitionData, ToolInvocation};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Complete role command tool; no shell parsing is used to infer filesystem permissions.
pub const COMMAND_TOOL: &str = "command";
/// Exact approved-plan permission needed before any contained command is released.
pub const COMMAND_EXECUTE_PERMISSION: &str = "command.execute";
const MAX_ARGUMENT_BYTES: usize = 64 * 1024;
const MAX_DURATION_MS: u64 = 300_000;
/// Model supplies only argv and a bounded lifetime, never identity, environment or host paths.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommandProposalData {
    /// Executable and arguments; a shell must be selected explicitly as an ordinary executable.
    pub argv: Vec<String>,
    /// Maximum command lifetime, independent from viewer connections.
    pub timeout_ms: Counter,
}
/// Construction, direct deserialization and shared decoding enforce the same argv/lifetime limits.
pub type CommandProposal = Validated<CommandProposalData>;
impl Validate for CommandProposalData {
    fn validate(&self) -> Result<(), ValidationErrors> {
        if self.argv.is_empty()
            || self.argv[0].trim().is_empty()
            || self.argv.iter().any(|arg| arg.contains('\0'))
            || self
                .argv
                .iter()
                .try_fold(0usize, |total, arg| total.checked_add(arg.len()))
                .is_none_or(|total| total > MAX_ARGUMENT_BYTES)
        {
            return Err(ValidationErrors::field("argv", "bounded_command_required"));
        }
        if self.timeout_ms.get() == 0 || self.timeout_ms.get() > MAX_DURATION_MS {
            return Err(ValidationErrors::field(
                "timeout_ms",
                "bounded_duration_required",
            ));
        }
        Ok(())
    }
}
/// Advertises only complete validated proposals; adapters cannot execute them.
pub fn definition() -> Result<ToolDefinition, ValidationErrors> {
    let mut schema = serde_json::to_value(schemars::schema_for!(CommandProposal))
        .map_err(|_| ValidationErrors::field("tools", "schema_unavailable"))?;
    schema["type"] = serde_json::Value::String("object".into());
    ToolDefinition::new(ToolDefinitionData {
        name:ActorId::new(COMMAND_TOOL).expect("static tool name"),
        description:"Run explicit argv inside the owned assignment workspace with a cleared environment and approved writable directories. Requires exact approved command.execute permission and current grants. Exact file grants never make parent directories writable; /artifacts is the role's managed output area. No unrestricted execution fallback exists.".into(),
        input_schema:schema,
    })
}
/// Resolves only a complete stored command invocation through the shared validated decode boundary.
pub fn action(call: &ToolInvocation) -> Result<CommandProposal, ValidationErrors> {
    if call.name.as_str() != COMMAND_TOOL {
        return Err(ValidationErrors::field("name", "command_tool_required"));
    }
    decode(
        &serde_json::to_vec(&call.arguments)
            .map_err(|_| ValidationErrors::field("arguments", "invalid_command"))?,
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_construction_path_rejects_injected_authority_and_unbounded_commands() {
        let valid =
            serde_json::json!({"argv":["/bin/sh","-c","printf complete"],"timeout_ms":"1000"});
        assert!(
            definition().is_ok(),
            "the advertised tool must satisfy the same object-schema contract"
        );
        let parsed: CommandProposal = serde_json::from_value(valid.clone()).unwrap();
        assert!(CommandProposal::new((*parsed).clone()).is_ok());
        assert!(decode::<CommandProposal>(&serde_json::to_vec(&valid).unwrap()).is_ok());
        let mut invalid = vec![
            serde_json::json!({"argv":[],"timeout_ms":"1"}),
            serde_json::json!({"argv":["x"],"timeout_ms":"0"}),
            serde_json::json!({"argv":["x"],"timeout_ms":"300001"}),
            serde_json::json!({"argv":["x\0y"],"timeout_ms":"1"}),
            serde_json::json!({"argv":["x"],"timeout_ms":"1","worker_id":"injected"}),
        ];
        invalid
            .push(serde_json::json!({"argv":["x".repeat(MAX_ARGUMENT_BYTES+1)],"timeout_ms":"1"}));
        for value in invalid {
            assert!(serde_json::from_value::<CommandProposal>(value.clone()).is_err());
            assert!(decode::<CommandProposal>(&serde_json::to_vec(&value).unwrap()).is_err());
        }
        let mut invalid = (*parsed).clone();
        invalid.argv.clear();
        assert!(CommandProposal::new(invalid).is_err());
    }
}
