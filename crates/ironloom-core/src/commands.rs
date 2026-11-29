//! Shared existing command argument/lifetime bounds; authorization and containment stay runtime-owned.
use crate::{Counter, validation::ValidationErrors};

/// Maximum total UTF-8 argument bytes accepted by role commands and configured validation gates.
pub const MAX_COMMAND_ARGUMENT_BYTES: usize = 64 * 1024;
/// Maximum explicit command lifetime in milliseconds; zero never requests an unbounded process.
pub const MAX_COMMAND_DURATION_MS: u64 = 300_000;

/// Validates exact argv and lifetime without interpreting shell syntax, paths or permissions.
/// This preserves the existing command proposal rules and never grants execution authority.
pub fn validate_command(argv: &[String], timeout_ms: Counter) -> Result<(), ValidationErrors> {
    if argv.is_empty()
        || argv[0].trim().is_empty()
        || argv.iter().any(|arg| arg.contains('\0'))
        || argv
            .iter()
            .try_fold(0usize, |total, arg| total.checked_add(arg.len()))
            .is_none_or(|total| total > MAX_COMMAND_ARGUMENT_BYTES)
    {
        return Err(ValidationErrors::field("argv", "bounded_command_required"));
    }
    if timeout_ms.get() == 0 || timeout_ms.get() > MAX_COMMAND_DURATION_MS {
        return Err(ValidationErrors::field(
            "timeout_ms",
            "bounded_duration_required",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_existing_boundaries_and_redacted_errors_are_preserved() {
        for argv in [
            vec![],
            vec![" ".into()],
            vec!["x\0y".into()],
            vec!["x".repeat(MAX_COMMAND_ARGUMENT_BYTES + 1)],
        ] {
            let error = validate_command(&argv, Counter::new(1)).unwrap_err();
            assert_eq!(error.fields[0].field, "argv");
            assert_eq!(error.fields[0].code, "bounded_command_required");
        }
        let exact = vec!["x".repeat(MAX_COMMAND_ARGUMENT_BYTES)];
        assert!(validate_command(&exact, Counter::new(MAX_COMMAND_DURATION_MS)).is_ok());
        for timeout in [0, MAX_COMMAND_DURATION_MS + 1] {
            let error = validate_command(&["run".into()], Counter::new(timeout)).unwrap_err();
            assert_eq!(error.fields[0].field, "timeout_ms");
            assert_eq!(error.fields[0].code, "bounded_duration_required");
        }
        assert!(validate_command(&["run".into(), "".into(), "é".into()], Counter::new(1)).is_ok());
        assert!(
            validate_command(
                &["é".repeat(MAX_COMMAND_ARGUMENT_BYTES / 2 + 1)],
                Counter::new(1)
            )
            .is_err()
        );
    }
}
