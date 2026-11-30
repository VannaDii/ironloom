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

#[cfg(test)]
mod tests {
    use super::*;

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
