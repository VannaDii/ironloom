//! Original command identities and platform-specific cleanup observations.
use crate::{ActorId, Counter};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Original kernel process identity; the platform tag fixes the meaning of its birth value.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "platform", rename_all = "snake_case", deny_unknown_fields)]
pub enum CommandProcessIdentity {
    /// Linux process start ticks on the captured kernel boot.
    Linux {
        /// Original kernel boot identity.
        boot: ActorId,
        /// Original positive OS process identifier.
        pid: u32,
        /// Original kernel process start ticks.
        start: Counter,
    },
    /// macOS command birth identity, separate from in-process SDK ownership.
    Mac {
        /// Original kernel boot-session UUID.
        boot: ActorId,
        /// Original positive OS process identifier.
        pid: u32,
        /// Kernel process birth in absolute clock units.
        birth_absolute: Counter,
    },
}
impl CommandProcessIdentity {
    /// Returns the captured original kernel boot identity.
    pub fn boot(&self) -> &ActorId {
        match self {
            Self::Linux { boot, .. } | Self::Mac { boot, .. } => boot,
        }
    }
    /// Returns the original process identifier, never authority to signal a replacement process.
    pub fn pid(&self) -> u32 {
        match self {
            Self::Linux { pid, .. } | Self::Mac { pid, .. } => *pid,
        }
    }
    /// Checks the common identity bounds before durable use.
    pub fn is_valid(&self) -> bool {
        let birth = match self {
            Self::Linux { start, .. } => start,
            Self::Mac { birth_absolute, .. } => birth_absolute,
        };
        self.pid() > 0 && i32::try_from(self.pid()).is_ok() && birth.get() > 0
    }
    /// Checks that the authoritative closure belongs to this process platform and kernel boot.
    /// Storage additionally requires its exact namespace identity to match the saved stage.
    pub fn accepts(&self, receipt: &CommandCleanupReceipt) -> bool {
        match (self, receipt) {
            (Self::Linux { boot, .. }, CommandCleanupReceipt::LinuxNamespaceGone { namespace }) => {
                matches!(namespace, Self::Linux { .. })
                    && namespace.is_valid()
                    && namespace.boot() == boot
            }
            (_, CommandCleanupReceipt::ScopeNotCreated { helper }) => helper
                .as_ref()
                .is_some_and(|helper| helper.is_valid() && helper == self),
            _ => false,
        }
    }
}

/// Authoritative closure of the original execution scope, independent from payload/output facts.
/// No macOS observation-only variant satisfies this contract.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "platform", rename_all = "snake_case", deny_unknown_fields)]
pub enum CommandCleanupReceipt {
    /// Original trusted helper was reaped without ever attempting scope-creation request delivery.
    /// Missing stage metadata alone is never evidence for this fact.
    ScopeNotCreated {
        /// Exact retained helper identity when capture succeeded. Null is permitted only for
        /// capture failure before any request attempt and actual same-Child reap; never by inference.
        #[serde(deserialize_with = "Option::deserialize")]
        #[schemars(required, schema_with = "nullable_helper_schema")]
        helper: Option<CommandProcessIdentity>,
    },
    /// Exact original Linux namespace disappeared after its init process was reaped.
    LinuxNamespaceGone {
        /// Captured original namespace-init identity, matched to the operation's stored stage.
        namespace: CommandProcessIdentity,
    },
}

// `required` controls presence while this explicit field schema preserves the admitted null value.
// Schemars' default required-Option path otherwise strips null from its value schema.
fn nullable_helper_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    generator.subschema_for::<Option<CommandProcessIdentity>>()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn never_requested_scope_receipt_binds_exact_reaped_helper() {
        let helper = CommandProcessIdentity::Linux {
            boot: ActorId::new("boot").unwrap(),
            pid: 8,
            start: Counter::new(2),
        };
        let receipt = CommandCleanupReceipt::ScopeNotCreated {
            helper: Some(helper.clone()),
        };
        assert!(helper.accepts(&receipt));
        let foreign = CommandProcessIdentity::Linux {
            boot: ActorId::new("boot").unwrap(),
            pid: 8,
            start: Counter::new(3),
        };
        assert!(!foreign.accepts(&receipt));
        assert_eq!(
            serde_json::from_value::<CommandCleanupReceipt>(
                serde_json::to_value(&receipt).unwrap()
            )
            .unwrap(),
            receipt
        );
        assert!(
            serde_json::from_value::<CommandCleanupReceipt>(
                serde_json::json!({"platform":"scope_not_created"})
            )
            .is_err()
        );
        assert!(serde_json::from_value::<CommandCleanupReceipt>(serde_json::json!({"platform":"scope_not_created","helper":helper,"requested":false})).is_err());
    }
    #[test]
    fn identityless_no_scope_is_explicit_and_never_matches_a_captured_identity() {
        let receipt = CommandCleanupReceipt::ScopeNotCreated { helper: None };
        assert_eq!(
            serde_json::to_value(&receipt).unwrap(),
            serde_json::json!({"platform":"scope_not_created","helper":null})
        );
        assert_eq!(
            serde_json::from_value::<CommandCleanupReceipt>(
                serde_json::json!({"platform":"scope_not_created","helper":null})
            )
            .unwrap(),
            receipt
        );
        assert!(
            serde_json::from_value::<CommandCleanupReceipt>(
                serde_json::json!({"platform":"scope_not_created"})
            )
            .is_err()
        );
        let saved = CommandProcessIdentity::Linux {
            boot: ActorId::new("boot").unwrap(),
            pid: 8,
            start: Counter::new(2),
        };
        assert!(!saved.accepts(&receipt));
    }
    #[test]
    fn required_nullable_helper_matches_actual_rust_and_both_generated_schemas() {
        let cleanup = serde_json::to_value(schemars::schema_for!(CommandCleanupReceipt)).unwrap();
        let facts =
            serde_json::to_value(schemars::schema_for!(crate::CommandExecutionFacts)).unwrap();
        for schema in [&cleanup, &facts["$defs"]["CommandCleanupReceipt"]] {
            let variants = schema.get("oneOf").or_else(|| schema.get("anyOf")).unwrap();
            let variant = variants
                .as_array()
                .unwrap()
                .iter()
                .find(|variant| variant["properties"]["platform"]["const"] == "scope_not_created")
                .unwrap();
            assert!(
                variant["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|field| field == "helper"),
                "missing helper must remain invalid"
            );
            assert!(
                variant["properties"]["helper"]["anyOf"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|value| value["type"] == "null"),
                "explicit null must remain a valid helper value"
            );
        }
        assert!(
            serde_json::from_value::<CommandCleanupReceipt>(
                serde_json::json!({"platform":"scope_not_created","helper":null})
            )
            .is_ok()
        );
        assert!(
            serde_json::from_value::<CommandCleanupReceipt>(
                serde_json::json!({"platform":"scope_not_created"})
            )
            .is_err()
        );
    }
    #[test]
    fn only_exact_platform_closure_is_supported() {
        let linux = CommandProcessIdentity::Linux {
            boot: ActorId::new("boot").unwrap(),
            pid: 7,
            start: Counter::new(9),
        };
        let mac = CommandProcessIdentity::Mac {
            boot: ActorId::new("boot").unwrap(),
            pid: 7,
            birth_absolute: Counter::new(9),
        };
        let receipt = CommandCleanupReceipt::LinuxNamespaceGone {
            namespace: linux.clone(),
        };
        assert!(linux.is_valid() && mac.is_valid());
        assert!(linux.accepts(&receipt));
        assert!(!mac.accepts(&receipt));
        assert_eq!(
            serde_json::from_value::<CommandCleanupReceipt>(
                serde_json::to_value(&receipt).unwrap()
            )
            .unwrap(),
            receipt
        );
        assert!(
            serde_json::from_str::<CommandCleanupReceipt>(
                r#"{"platform":"mac_best_effort_observed"}"#
            )
            .is_err()
        );
        assert!(serde_json::from_value::<CommandCleanupReceipt>(serde_json::json!({"platform":"linux_namespace_gone","namespace":linux,"proof":true})).is_err());
        let invalid = CommandProcessIdentity::Mac {
            boot: ActorId::new("boot").unwrap(),
            pid: 0,
            birth_absolute: Counter::new(0),
        };
        assert!(!invalid.is_valid());
        let foreign = CommandCleanupReceipt::LinuxNamespaceGone {
            namespace: CommandProcessIdentity::Linux {
                boot: ActorId::new("other-boot").unwrap(),
                pid: 8,
                start: Counter::new(10),
            },
        };
        assert!(!linux.accepts(&foreign));
    }
}
