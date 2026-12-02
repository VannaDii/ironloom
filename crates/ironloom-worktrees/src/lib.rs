#![forbid(unsafe_code)]

use std::path::Path;

use ironloom_core::{BranchName, IronloomError, IronloomResult};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Validated worktree allocation request.
#[derive(Clone, Debug, Eq, JsonSchema, PartialEq, Deserialize, Serialize)]
pub struct WorktreeRequest {
    /// Branch to allocate.
    pub branch_name: BranchName,
    /// Repository-relative safe path.
    pub relative_path: String,
}

impl WorktreeRequest {
    /// Creates a request after validating branch and path safety.
    pub fn new(branch_name: BranchName, relative_path: impl Into<String>) -> IronloomResult<Self> {
        let relative_path = relative_path.into();
        if relative_path.trim().is_empty()
            || Path::new(&relative_path).is_absolute()
            || relative_path.contains("..")
            || relative_path.contains('\\')
        {
            return Err(IronloomError::InvalidDomainValue {
                field: "worktree_path",
                reason: "unsafe repository-relative path",
            });
        }
        Ok(Self {
            branch_name,
            relative_path,
        })
    }
}

/// Software factory contracts for the unreleased application.
pub mod factory;

/// Pure filesystem tool scope decisions.
pub mod files;

/// Assignment Git worktree creation and safe reattachment under runtime mutation ownership.
pub mod lifecycle;

/// Fixed frozen-source commit operations; runtime retains original authority and journal ownership.
pub mod commits;

/// Fixed ordered merge preparation, scoped materialization and exact reviewed finalization.
pub mod merges;

#[cfg(unix)]
mod content;

/// Native notification of changes to an originally observed source tree.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod observation;

/// Original creator-owned repository initialization and read-only native observation.
pub mod projects;

/// Fixed authenticated publication of an exact reviewed local Git commit.
pub mod publication;
