//! Explicit product Git attribution, independent from the authenticated human audit actor.
use crate::validation::{ValidationErrors, required};

crate::contract! {
/// Exact operator-provided author and committer identity; dates belong to original operations.
GitIdentity, GitIdentityData {
    /// Explicit attribution name; never inferred from the service or host account.
    name: String,
    /// Explicit attribution email; this does not establish account ownership.
    email: String,
} |value| {
    for (field, text) in [("name", &value.name), ("email", &value.email)] {
        required(field, text)?;
        // Git's ident delimiters and trimming must not silently change the selected attribution.
        if text.trim() != text || text.contains(['<', '>', '\0', '\r', '\n']) {
            return Err(ValidationErrors::field(field, "exact_git_identity_required"));
        }
    }
    Ok(())
}
}

/// Validates a selected full branch name for fixed native Git and GitHub publication requests.
/// This excludes ref expressions/options; it never resolves or selects another branch.
pub fn publication_branch(branch: &crate::BranchName) -> Result<(), ValidationErrors> {
    let text = branch.as_str();
    if text == "HEAD"
        || text.starts_with('-')
        || text.ends_with('.')
        || text.contains("@{")
        || text.chars().any(|character| {
            character.is_ascii_control() || [':', '?', '*', '[', '^', '~'].contains(&character)
        })
        || text
            .split('/')
            .any(|component| component.starts_with('.') || component.ends_with(".lock"))
    {
        return Err(ValidationErrors::field(
            "branch",
            "invalid_publication_branch",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_branch_rejects_options_and_ref_expressions_but_keeps_selected_paths() {
        for name in ["delivery/exact", "main", "release-1.0"] {
            assert!(publication_branch(&crate::BranchName::new(name).unwrap()).is_ok());
        }
        for name in [
            "HEAD",
            "-delete",
            "feature:main",
            "bad~1",
            ".hidden/path",
            "nested.lock/branch",
            "bad@{1}",
            "end.",
        ] {
            assert!(
                publication_branch(&crate::BranchName::new(name).unwrap()).is_err(),
                "{name}"
            );
        }
    }
    #[test]
    fn exact_selected_attribution_round_trips_without_dates_or_actor_inference() {
        let identity = GitIdentity::new(GitIdentityData {
            name: "Operator Selected".into(),
            email: "selected@example.invalid".into(),
        })
        .unwrap();
        let json = serde_json::to_value(&identity).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"name":"Operator Selected","email":"selected@example.invalid"})
        );
        assert_eq!(
            serde_json::from_value::<GitIdentity>(json).unwrap(),
            identity
        );
    }

    #[test]
    fn missing_or_normalized_attribution_fails_at_the_wire_boundary() {
        for text in [
            "",
            " ",
            " selected",
            "selected ",
            "x<y",
            "x>y",
            "x\ny",
            "x\ry",
            "x\0y",
        ] {
            for field in ["name", "email"] {
                let mut value =
                    serde_json::json!({"name":"Selected","email":"selected@example.invalid"});
                value[field] = text.into();
                assert!(
                    serde_json::from_value::<GitIdentity>(value).is_err(),
                    "{field}: {text:?}"
                );
            }
        }
        assert!(
            serde_json::from_value::<GitIdentity>(serde_json::json!({"name":"Selected"})).is_err()
        );
        assert!(serde_json::from_value::<GitIdentity>(serde_json::json!({"name":"Selected","email":"selected@example.invalid","date":"now"})).is_err());
    }
}
