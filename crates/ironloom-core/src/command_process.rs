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
    /// Checks platform and original identity compatibility only. Storage additionally matches
    /// Linux scope identity or the exact Mac helper/payload against the original process row.
    pub fn accepts(&self, receipt: &CommandCleanupReceipt) -> bool {
        if !receipt.is_valid() {
            return false;
        }
        match (self, receipt) {
            (Self::Linux { boot, .. }, CommandCleanupReceipt::LinuxCgroupEmpty { scope }) => {
                &scope.boot == boot
            }
            (Self::Mac { .. }, CommandCleanupReceipt::MacBestEffortObserved { helper, .. }) => {
                helper == self
            }
            (_, CommandCleanupReceipt::ScopeNotCreated { helper }) => helper.as_ref() == Some(self),
            _ => false,
        }
    }
}

/// Immutable original Linux command cgroup, captured before creating its blocked helper.
/// The operation selects a safely encoded child beneath the trusted delegated root; the kernel
/// identity prevents replacement of that directory from being adopted as the original scope.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LinuxCommandScope {
    /// Kernel boot in which the original cgroup was created.
    pub boot: ActorId,
    /// Existing original process-operation key, never a new parallel operation identity.
    pub operation: ActorId,
    /// Positive kernel cgroup identity captured from the original cgroup directory.
    pub kernel_id: Counter,
}
impl LinuxCommandScope {
    /// Rejects an absent kernel identity before durable binding or observation use.
    pub fn is_valid(&self) -> bool {
        self.kernel_id.get() > 0
    }
}

/// Platform-specific original cleanup observation, independent from payload/output facts.
/// Linux closure is authoritative; Mac best effort is explicitly limited to known owned work.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "platform", rename_all = "snake_case", deny_unknown_fields)]
pub enum CommandCleanupReceipt {
    /// Original helper was reaped without attempting scope creation. A separately created
    /// Linux cgroup must still be closed; this receipt cannot replace its cleanup observation.
    ScopeNotCreated {
        /// Exact retained helper, or explicit null only for initial identity capture failure
        /// before any request attempt and actual same-Child reap; never inferred from absence.
        #[serde(deserialize_with = "Option::deserialize")]
        #[schemars(required, schema_with = "nullable_helper_schema")]
        helper: Option<CommandProcessIdentity>,
    },
    /// Enrollment was closed, original launch/helper joined, and the exact cgroup became empty.
    LinuxCgroupEmpty {
        /// Complete original scope, matched exactly to the operation's saved binding.
        scope: LinuxCommandScope,
    },
    /// Accepted Mac cleanup after original reap and known tracked execution/collection cleanup.
    /// This does not prove all descendants were found or guarantee supervisor-death cleanup.
    MacBestEffortObserved {
        /// Exact retained trusted helper/group anchor that was actually reaped.
        helper: CommandProcessIdentity,
        /// Exact staged payload when created; explicit null is required when none was staged.
        #[serde(deserialize_with = "Option::deserialize")]
        #[schemars(required, schema_with = "nullable_helper_schema")]
        payload: Option<CommandProcessIdentity>,
    },
}
impl CommandCleanupReceipt {
    /// Checks intrinsic identity bounds and platform consistency, without granting authority.
    pub fn is_valid(&self) -> bool {
        match self {
            Self::ScopeNotCreated { helper } => {
                helper.as_ref().is_none_or(CommandProcessIdentity::is_valid)
            }
            Self::LinuxCgroupEmpty { scope } => scope.is_valid(),
            Self::MacBestEffortObserved { helper, payload } => {
                matches!(helper, CommandProcessIdentity::Mac { .. })
                    && helper.is_valid()
                    && payload.as_ref().is_none_or(|payload| {
                        matches!(payload, CommandProcessIdentity::Mac { .. })
                            && payload.is_valid()
                            && payload.boot() == helper.boot()
                            && payload.pid() != helper.pid()
                    })
            }
        }
    }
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
            for (platform, field) in [
                ("scope_not_created", "helper"),
                ("mac_best_effort_observed", "payload"),
            ] {
                let variant = variants
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|variant| variant["properties"]["platform"]["const"] == platform)
                    .unwrap();
                assert!(
                    variant["required"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|value| value == field),
                    "missing {field} must remain invalid"
                );
                assert!(
                    variant["properties"][field]["anyOf"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|value| value["type"] == "null"),
                    "explicit null must remain valid for {field}"
                );
            }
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
    fn linux_scope_and_mac_observation_are_distinct_and_exactly_validated() {
        let linux = CommandProcessIdentity::Linux {
            boot: ActorId::new("boot").unwrap(),
            pid: 7,
            start: Counter::new(9),
        };
        let mac = CommandProcessIdentity::Mac {
            boot: ActorId::new("boot").unwrap(),
            pid: 8,
            birth_absolute: Counter::new(10),
        };
        let scope = LinuxCommandScope {
            boot: linux.boot().clone(),
            operation: ActorId::new("operation").unwrap(),
            kernel_id: Counter::new(11),
        };
        let receipt = CommandCleanupReceipt::LinuxCgroupEmpty {
            scope: scope.clone(),
        };
        assert!(linux.accepts(&receipt));
        assert!(!mac.accepts(&receipt));
        let observed = CommandCleanupReceipt::MacBestEffortObserved {
            helper: mac.clone(),
            payload: None,
        };
        assert!(mac.accepts(&observed));
        assert!(!linux.accepts(&observed));
        assert!(observed.is_valid());
        for value in [&receipt, &observed] {
            assert_eq!(
                serde_json::from_value::<CommandCleanupReceipt>(
                    serde_json::to_value(value).unwrap()
                )
                .unwrap(),
                *value
            );
        }
        assert!(
            serde_json::from_value::<CommandCleanupReceipt>(
                serde_json::json!({"platform":"mac_best_effort_observed","helper":mac})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<CommandCleanupReceipt>(
                serde_json::json!({"platform":"linux_namespace_gone","namespace":linux})
            )
            .is_err()
        );
        let mut invalid = scope.clone();
        invalid.kernel_id = Counter::new(0);
        assert!(!CommandCleanupReceipt::LinuxCgroupEmpty { scope: invalid }.is_valid());
        let foreign = CommandCleanupReceipt::MacBestEffortObserved {
            helper: mac.clone(),
            payload: Some(linux.clone()),
        };
        assert!(!foreign.is_valid());
        let reused = CommandCleanupReceipt::MacBestEffortObserved {
            helper: mac.clone(),
            payload: Some(mac.clone()),
        };
        assert!(!reused.is_valid());
        let mut other_boot = scope;
        other_boot.boot = ActorId::new("other-boot").unwrap();
        assert!(!linux.accepts(&CommandCleanupReceipt::LinuxCgroupEmpty { scope: other_boot }));
    }
}
