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
    /// Checks that a cleanup observation belongs to this identity's platform.
    pub fn accepts(&self, receipt: CommandCleanupReceipt) -> bool {
        matches!(
            (self, receipt),
            (
                Self::Linux { .. },
                CommandCleanupReceipt::LinuxNamespaceGone
            ) | (
                Self::Mac { .. },
                CommandCleanupReceipt::MacBestEffortObserved
            )
        )
    }
}

/// Original-owner cleanup observation, independent from the command's exit status.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(tag = "platform", rename_all = "snake_case", deny_unknown_fields)]
pub enum CommandCleanupReceipt {
    /// Original Linux containment namespace disappeared after its init process was reaped.
    LinuxNamespaceGone,
    /// Uninterrupted Mac owner joined root/output/control work, cleaned its original group and
    /// observed descendants, and completed one finite reconciliation without observed survivors
    /// or observation errors. This is best effort, not Linux namespace disappearance proof.
    MacBestEffortObserved,
}

impl<'de> Deserialize<'de> for CommandCleanupReceipt {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "platform", rename_all = "snake_case", deny_unknown_fields)]
        enum Receipt {
            LinuxNamespaceGone {},
            MacBestEffortObserved {},
        }
        Ok(match Receipt::deserialize(deserializer)? {
            Receipt::LinuxNamespaceGone {} => Self::LinuxNamespaceGone,
            Receipt::MacBestEffortObserved {} => Self::MacBestEffortObserved,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn platform_identity_and_cleanup_cannot_be_interchanged() {
        let boot = ActorId::new("boot").unwrap();
        let linux = CommandProcessIdentity::Linux {
            boot: boot.clone(),
            pid: 7,
            start: Counter::new(9),
        };
        let mac = CommandProcessIdentity::Mac {
            boot,
            pid: 7,
            birth_absolute: Counter::new(9),
        };
        for (identity, receipt) in [
            (&linux, CommandCleanupReceipt::LinuxNamespaceGone),
            (&mac, CommandCleanupReceipt::MacBestEffortObserved),
        ] {
            assert!(identity.is_valid());
            assert!(identity.accepts(receipt));
            let encoded = serde_json::to_value(identity).unwrap();
            assert_eq!(
                serde_json::from_value::<CommandProcessIdentity>(encoded).unwrap(),
                *identity
            );
        }
        assert!(!linux.accepts(CommandCleanupReceipt::MacBestEffortObserved));
        assert!(!mac.accepts(CommandCleanupReceipt::LinuxNamespaceGone));
        assert!(serde_json::from_str::<CommandProcessIdentity>(r#"{"pid":7,"start":9}"#).is_err());
        assert!(
            serde_json::from_str::<CommandCleanupReceipt>(
                r#"{"platform":"mac_best_effort_observed","proof":true}"#
            )
            .is_err()
        );
        let invalid = CommandProcessIdentity::Mac {
            boot: ActorId::new("boot").unwrap(),
            pid: 0,
            birth_absolute: Counter::new(0),
        };
        assert!(!invalid.is_valid());
    }
}
