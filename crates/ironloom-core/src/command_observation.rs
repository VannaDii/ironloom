//! Independent cumulative facts from one retained original command owner.
use crate::{CommandCleanupReceipt, Counter};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Maximum original bytes retained from each command output stream.
pub const COMMAND_OUTPUT_CAPTURE_BYTES: usize = 64 * 1024;

/// Actual payload result, never inferred from helper exit, output EOF or cleanup.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum CommandPayloadExit {
    /// Payload exited with its actual nonnegative code.
    Code {
        /// Actual exit code.
        code: i32,
    },
    /// Payload terminated through its actual positive signal.
    Signal {
        /// Actual terminating signal.
        signal: i32,
    },
}
impl CommandPayloadExit {
    /// Rejects impossible result values without inventing a missing result.
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Code { code } => *code >= 0,
            Self::Signal { signal } => *signal > 0,
        }
    }
}
/// Specific output collection failure; it does not erase captured bytes or physical facts.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CommandStreamError {
    /// Original pipe read failed.
    Read,
    /// Original collection task failed to join normally.
    Join,
    /// Output collection reached its own deadline, never a scope-closure deadline.
    Deadline,
}
/// Output collection progress independent from payload exit and scope closure.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum CommandStreamState {
    /// The original reader remains owned and may capture more bytes.
    Pending,
    /// The original reader observed EOF and joined.
    Complete,
    /// Collection ended with its explicit failure and retained partial capture.
    Failed {
        /// Specific original collection failure.
        error: CommandStreamError,
    },
}
impl<'de> Deserialize<'de> for CommandStreamState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
        enum State {
            Pending {},
            Complete {},
            Failed { error: CommandStreamError },
        }
        Ok(match State::deserialize(deserializer)? {
            State::Pending {} => Self::Pending,
            State::Complete {} => Self::Complete,
            State::Failed { error } => Self::Failed { error },
        })
    }
}
/// Bounded original bytes and their independent collection state.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommandStreamFacts {
    /// Original prefix bytes, before any lossy presentation decoding.
    pub captured: Vec<u8>,
    /// Total original bytes actually consumed, including uncaptured overflow.
    pub total_bytes: Counter,
    /// Whether the same reader remains active, completed or specifically failed.
    pub state: CommandStreamState,
}
impl CommandStreamFacts {
    /// Creates an original reader with no bytes consumed yet.
    pub fn empty() -> Self {
        Self {
            captured: Vec::new(),
            total_bytes: Counter::new(0),
            state: CommandStreamState::Pending,
        }
    }
    /// Checks the exact bounded prefix length against its actually consumed byte count.
    pub fn is_valid(&self) -> bool {
        self.captured.len() as u64
            == self
                .total_bytes
                .get()
                .min(COMMAND_OUTPUT_CAPTURE_BYTES as u64)
    }
    /// Accepts only cumulative prefixes; terminal collection facts cannot be replaced.
    pub fn extends(&self, previous: &Self) -> bool {
        self.is_valid()
            && previous.is_valid()
            && if previous.state == CommandStreamState::Pending {
                self.total_bytes >= previous.total_bytes
                    && self.captured.starts_with(&previous.captured)
            } else {
                self == previous
            }
    }
    /// Reports whether consumed output exceeded the retained prefix.
    pub fn truncated(&self) -> bool {
        self.total_bytes.get() > self.captured.len() as u64
    }
}
/// Physical trigger latched by the original owner, distinct from durable cancellation acceptance.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CommandStopCause {
    /// Original owner received cancellation.
    Cancellation,
    /// Original operation's actual execution deadline fired.
    Timeout,
    /// Assignment admission authority was lost.
    AuthorityLoss,
    /// Original operation persistence failed and required stopping physical work.
    PersistenceFailure,
    /// Owning service shutdown requested stopping work.
    Shutdown,
    /// Original output collection failed while execution remained active.
    OutputFailure,
    /// Original execution control failed.
    ControlFailure,
}
/// First physical stop trigger in the original owner's event ordering, never DB scheduling order.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommandStopTrigger {
    /// Actual first cause that triggered owned physical termination.
    pub cause: CommandStopCause,
    /// Positive sequence in that original owner's ordered observations.
    pub order: Counter,
}
/// Specific physical infrastructure failure, retained even if later closure is confirmed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CommandScopeError {
    /// Original control channel failed.
    Control,
    /// Original scope observation failed.
    Observation,
    /// A physical termination request failed; ownership remains retained until actual closure.
    Termination,
}
/// Monotonic facts from one original operation; absence of closure is owned nonterminal work.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommandExecutionFacts {
    /// Actual payload result when observed, independently of all other facts.
    pub payload: Option<CommandPayloadExit>,
    /// Retained original stdout collection.
    pub stdout: CommandStreamFacts,
    /// Retained original stderr collection.
    pub stderr: CommandStreamFacts,
    /// Accepted original cleanup: authoritative Linux closure or explicitly limited Mac best effort.
    pub closure: Option<CommandCleanupReceipt>,
    /// Immutable first physical stop trigger; durable request acceptance is stored separately.
    pub physical_stop: Option<CommandStopTrigger>,
    /// Distinct observed infrastructure failures in original observation order.
    pub scope_errors: Vec<CommandScopeError>,
}
impl CommandExecutionFacts {
    /// Creates the cumulative report before any physical observation is available.
    pub fn empty() -> Self {
        Self {
            payload: None,
            stdout: CommandStreamFacts::empty(),
            stderr: CommandStreamFacts::empty(),
            closure: None,
            physical_stop: None,
            scope_errors: Vec::new(),
        }
    }
    /// Checks intrinsic bounds without requiring an exit or usable output to confirm closure.
    pub fn is_valid(&self) -> bool {
        self.payload
            .as_ref()
            .is_none_or(CommandPayloadExit::is_valid)
            && self.stdout.is_valid()
            && self.stderr.is_valid()
            && self
                .physical_stop
                .as_ref()
                .is_none_or(|stop| stop.order.get() > 0)
            && self
                .scope_errors
                .iter()
                .enumerate()
                .all(|(index, error)| !self.scope_errors[..index].contains(error))
            && self.closure.as_ref().is_none_or(|receipt| {
                receipt.is_valid()
                    && (!matches!(
                        receipt,
                        CommandCleanupReceipt::ScopeNotCreated { .. }
                            | CommandCleanupReceipt::MacBestEffortObserved { payload: None, .. }
                    ) || self.payload.is_none())
            })
    }
    /// Rejects lost/conflicting facts while allowing closure with absent exit or failed output.
    pub fn extends(&self, previous: &Self) -> bool {
        self.is_valid()
            && previous.is_valid()
            && previous
                .payload
                .as_ref()
                .is_none_or(|fact| self.payload.as_ref() == Some(fact))
            && previous
                .closure
                .as_ref()
                .is_none_or(|fact| self.closure.as_ref() == Some(fact))
            && previous
                .physical_stop
                .as_ref()
                .is_none_or(|fact| self.physical_stop.as_ref() == Some(fact))
            && self.stdout.extends(&previous.stdout)
            && self.stderr.extends(&previous.stderr)
            && self.scope_errors.starts_with(&previous.scope_errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn closure() -> CommandCleanupReceipt {
        CommandCleanupReceipt::LinuxCgroupEmpty {
            scope: crate::LinuxCommandScope {
                boot: crate::ActorId::new("boot").unwrap(),
                operation: crate::ActorId::new("operation").unwrap(),
                kernel_id: Counter::new(9),
            },
        }
    }
    #[test]
    fn closure_survives_failed_output_without_inventing_payload_exit() {
        let before = CommandExecutionFacts::empty();
        let mut after = before.clone();
        after.stdout = CommandStreamFacts {
            captured: vec![0xff],
            total_bytes: Counter::new(1),
            state: CommandStreamState::Failed {
                error: CommandStreamError::Read,
            },
        };
        after.closure = Some(closure());
        assert!(after.extends(&before));
        assert_eq!(after.payload, None);
        let mut conflicting = after.clone();
        conflicting.stdout = CommandStreamFacts::empty();
        assert!(!conflicting.extends(&after));
        conflicting = after.clone();
        conflicting.closure = None;
        assert!(!conflicting.extends(&after));
    }
    #[test]
    fn mac_exit_requires_a_staged_payload_but_staging_does_not_invent_exit() {
        let helper = crate::CommandProcessIdentity::Mac {
            boot: crate::ActorId::new("boot").unwrap(),
            pid: 10,
            birth_absolute: Counter::new(1),
        };
        let payload = crate::CommandProcessIdentity::Mac {
            boot: crate::ActorId::new("boot").unwrap(),
            pid: 11,
            birth_absolute: Counter::new(2),
        };
        let mut facts = CommandExecutionFacts::empty();
        facts.closure = Some(CommandCleanupReceipt::MacBestEffortObserved {
            helper: helper.clone(),
            payload: None,
        });
        assert!(facts.is_valid());
        facts.payload = Some(CommandPayloadExit::Code { code: 0 });
        assert!(!facts.is_valid());
        facts.closure = Some(CommandCleanupReceipt::MacBestEffortObserved {
            helper,
            payload: Some(payload),
        });
        assert!(facts.is_valid());
        facts.payload = None;
        assert!(facts.is_valid());
    }
    #[test]
    fn actual_exit_and_stop_order_are_immutable_despite_later_errors() {
        let mut before = CommandExecutionFacts::empty();
        before.payload = Some(CommandPayloadExit::Code { code: 17 });
        before.physical_stop = Some(CommandStopTrigger {
            cause: CommandStopCause::Timeout,
            order: Counter::new(2),
        });
        let mut after = before.clone();
        after.scope_errors.push(CommandScopeError::Control);
        after.closure = Some(closure());
        assert!(after.extends(&before));
        assert!(after.extends(&after));
        after.payload = Some(CommandPayloadExit::Code { code: 0 });
        assert!(!after.extends(&before));
        after = before.clone();
        after.physical_stop.as_mut().unwrap().cause = CommandStopCause::Cancellation;
        assert!(!after.extends(&before));
    }
    #[test]
    fn original_binary_prefix_is_monotonic_and_capture_remains_bounded() {
        let mut before = CommandStreamFacts::empty();
        before.captured = vec![0xf0];
        before.total_bytes = Counter::new(1);
        let mut after = before.clone();
        after.captured.extend([0x9f, 0x8c, 0x9f]);
        after.total_bytes = Counter::new(4);
        assert!(after.extends(&before));
        after.captured[0] = b'x';
        assert!(!after.extends(&before));
        let overflow = CommandStreamFacts {
            captured: vec![0; COMMAND_OUTPUT_CAPTURE_BYTES],
            total_bytes: Counter::new(COMMAND_OUTPUT_CAPTURE_BYTES as u64 + 1),
            state: CommandStreamState::Complete,
        };
        assert!(overflow.is_valid() && overflow.truncated());
        let mut invalid = overflow;
        invalid.captured.push(0);
        assert!(!invalid.is_valid());
    }
    #[test]
    fn strict_shapes_and_impossible_facts_are_rejected() {
        let mut facts = CommandExecutionFacts::empty();
        facts.payload = Some(CommandPayloadExit::Signal { signal: 0 });
        assert!(!facts.is_valid());
        facts.payload = None;
        facts.scope_errors = vec![
            CommandScopeError::Observation,
            CommandScopeError::Observation,
        ];
        assert!(!facts.is_valid());
        assert!(
            serde_json::from_value::<CommandPayloadExit>(
                serde_json::json!({"type":"code","code":0,"signal":9})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<CommandStreamState>(
                serde_json::json!({"type":"pending","ignored":true})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<CommandExecutionFacts>(serde_json::json!({"payload":null}))
                .is_err()
        );
    }
}
