//! Validated file proposals; only the owning service supplies workspace identity and authority.
use ironloom_core::{
    ActorId, MAX_WORKSPACE_FILE_BYTES,
    validation::{Validate, Validated, ValidationErrors, decode},
};
use ironloom_models::factory::{ToolDefinition, ToolDefinitionData, ToolInvocation};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Model-facing bounded text-file gateway; adapters never execute it.
pub const FILE_TOOL: &str = "files";
/// Proposed operation containing no host path, worker identity or approval claims.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum FileProposalData {
    /// Read bounded UTF-8 content from one ordinary workspace file.
    Read {
        /// Workspace-relative file.
        path: String,
    },
    /// Atomically create or replace one UTF-8 file within approved write ownership.
    Write {
        /// Workspace-relative file.
        path: String,
        /// Complete replacement text.
        contents: String,
    },
    /// Remove one ordinary file within approved write ownership.
    Remove {
        /// Workspace-relative file.
        path: String,
    },
    /// Move one file, independently checking source and destination ownership and grants.
    Move {
        /// Workspace-relative source.
        from: String,
        /// Workspace-relative destination.
        to: String,
    },
}
/// Construction, direct deserialization and shared decoding enforce identical path and size rules.
pub type FileProposal = Validated<FileProposalData>;
impl FileProposalData {
    /// Exact resources affected by the proposal, including both move endpoints.
    pub fn paths(&self) -> Vec<&str> {
        match self {
            Self::Read { path } | Self::Write { path, .. } | Self::Remove { path } => vec![path],
            Self::Move { from, to } => vec![from, to],
        }
    }
    /// True for mutations requiring an exact approved plan and worker write ownership.
    pub fn writes(&self) -> bool {
        !matches!(self, Self::Read { .. })
    }
    /// Converts a mutation to the existing pure scope-checking boundary; read access is separate.
    pub fn mutation(&self) -> Option<ironloom_worktrees::files::FileAction> {
        use ironloom_worktrees::files::FileAction;
        match self {
            Self::Read { .. } => None,
            Self::Write { path, contents } => Some(FileAction::Write {
                path: path.clone(),
                contents: contents.as_bytes().to_vec(),
            }),
            Self::Remove { path } => Some(FileAction::Remove { path: path.clone() }),
            Self::Move { from, to } => Some(FileAction::Move {
                from: from.clone(),
                to: to.clone(),
            }),
        }
    }
}
impl Validate for FileProposalData {
    fn validate(&self) -> Result<(), ValidationErrors> {
        if self
            .paths()
            .iter()
            .any(|path| !ironloom_worktrees::files::ordinary_path(path))
        {
            return Err(ValidationErrors::field(
                "paths",
                "ordinary_workspace_path_required",
            ));
        }
        if let Self::Write { contents, .. } = self
            && contents.len() > MAX_WORKSPACE_FILE_BYTES
        {
            return Err(ValidationErrors::field("contents", "file_too_large"));
        }
        if let Self::Move { from, to } = self
            && from == to
        {
            return Err(ValidationErrors::field(
                "to",
                "distinct_destination_required",
            ));
        }
        Ok(())
    }
}
/// Returns the one shared schema advertised to configured roles, without filesystem access.
pub fn definition() -> Result<ToolDefinition, ValidationErrors> {
    let mut schema = serde_json::to_value(schemars::schema_for!(FileProposal))
        .map_err(|_| ValidationErrors::field("files", "schema_unavailable"))?;
    schema["type"] = serde_json::json!("object");
    ToolDefinition::new(ToolDefinitionData {
        name: ActorId::new(FILE_TOOL).expect("static tool name"),
        description: format!(
            "Read ordinary UTF-8 workspace files or propose approved scoped writes, removals and moves. Reads and writes are bounded to {MAX_WORKSPACE_FILE_BYTES} bytes. Every affected path requires current service authorization. Host paths, Git/service metadata and invented authority are rejected."
        ),
        input_schema: schema,
    })
}
/// Decodes only a complete advertised file invocation through the shared validated boundary.
pub fn action(call: &ToolInvocation) -> Result<FileProposal, ValidationErrors> {
    if call.name.as_str() != FILE_TOOL {
        return Err(ValidationErrors::field("name", "file_tool_required"));
    }
    decode(
        &serde_json::to_vec(&call.arguments)
            .map_err(|_| ValidationErrors::field("arguments", "invalid_file_proposal"))?,
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_construction_paths_reject_escaping_metadata_oversized_and_self_move_proposals() {
        for value in [
            serde_json::json!({"action":"read","path":"../private"}),
            serde_json::json!({"action":"read","path":".git/config"}),
            serde_json::json!({"action":"move","from":"safe","to":".ironloom/key"}),
            serde_json::json!({"action":"move","from":"safe","to":"safe"}),
            serde_json::json!({"action":"write","path":"safe","contents":"x".repeat(MAX_WORKSPACE_FILE_BYTES+1)}),
        ] {
            let bytes = serde_json::to_vec(&value).unwrap();
            let draft: FileProposalData = serde_json::from_slice(&bytes).unwrap();
            assert!(FileProposal::new(draft).is_err());
            assert!(serde_json::from_slice::<FileProposal>(&bytes).is_err());
            assert!(decode::<FileProposal>(&bytes).is_err());
        }
        assert!(
            decode::<FileProposal>(br#"{"action":"read","path":"safe","approved":true}"#).is_err()
        );
    }
    #[test]
    fn schema_and_each_valid_operation_share_the_same_exact_resource_paths() {
        assert_eq!(definition().unwrap().input_schema["type"], "object");
        for data in [
            FileProposalData::Read {
                path: "src/main.rs".into(),
            },
            FileProposalData::Write {
                path: "src/main.rs".into(),
                contents: String::new(),
            },
            FileProposalData::Remove {
                path: "src/main.rs".into(),
            },
            FileProposalData::Move {
                from: "src/main.rs".into(),
                to: "src/lib.rs".into(),
            },
        ] {
            let value = FileProposal::new(data).unwrap();
            let bytes = serde_json::to_vec(&value).unwrap();
            assert_eq!(*decode::<FileProposal>(&bytes).unwrap(), *value);
            if let Some(mutation) = value.mutation() {
                assert_eq!(mutation.paths(), value.paths());
            }
        }
    }
}
