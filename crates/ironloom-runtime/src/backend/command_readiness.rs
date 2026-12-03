//! One owned neutral launch qualifies the selected command adapter without admitting user work.
use super::{FactoryBackend, owned_process};
use ironloom_core::{AssignmentId, CommandCleanupReceipt, CommandStopCause, WorkerId};
use ironloom_workers::{
    output, process,
    sandbox::{Launch, PendingLaunch, Runner},
};
use ironloom_worktrees::factory::{WorkerPaths, WorkerPathsData};
use std::{path::Path, sync::Arc, time::Duration};
use tracing::{Instrument, instrument::WithSubscriber};

const QUALIFICATION_TIMEOUT: Duration = Duration::from_secs(5);
const ALLOWED_DIRECTORY: &str = "allowed";
const ALLOWED_CONTENT: &str = "allowed";
const PRESERVED_CONTENT: &str = "preserve";
const QUALIFIED_OUTPUT: &str = "qualified";
const ARTIFACT_AREA: &str = "qualification";
// Both writes use the same shell builtin. The outside target exists before this launch.
const QUALIFICATION_SCRIPT: &str = "if ! printf allowed > allowed/inside; then exit 1; fi; if (printf overwrite > \"$1\") 2>/dev/null; then exit 1; fi; printf qualified";

/// Exceptional startup cleanup failure retaining its actual original Linux allocation.
/// Ordinary unavailable capabilities still leave command admission false and administration usable.
pub struct CommandQualificationFailure {
    #[cfg(target_os = "linux")]
    pub(crate) allocation: ironloom_workers::sandbox::PartialAllocation,
}
impl std::fmt::Debug for CommandQualificationFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("command qualification cleanup incomplete")
    }
}

impl FactoryBackend {
    /// Binds the selected trusted command runner and qualifies it once with neutral owned paths.
    /// Readiness requires actual allowed/denied filesystem behavior and matching process cleanup.
    /// Ordinary failure leaves commands unavailable while configuration/admin remains usable.
    /// An unremovable original allocation returns its typed cleanup owner to service startup.
    /// This never initializes models, devices, user assignments or another recurring service.
    pub async fn with_qualified_command_runner(
        mut self,
        runner: Arc<Runner>,
    ) -> Result<Self, CommandQualificationFailure> {
        self.infrastructure.sandbox_available = tokio::spawn(
            qualify(runner.clone())
                .in_current_span()
                .with_current_subscriber(),
        )
        .await
        .unwrap_or(Ok(false))?;
        self.command_runner = Some(runner);
        Ok(self)
    }
}

async fn qualify(runner: Arc<Runner>) -> Result<bool, CommandQualificationFailure> {
    let Ok(scratch) = tempfile::Builder::new()
        .prefix("ironloom-command-readiness-")
        .tempdir()
    else {
        return Ok(false);
    };
    let Ok(root) = scratch.path().canonicalize() else {
        return Ok(false);
    };
    let workspace = root.join("workspace");
    let artifacts = root.join("artifacts");
    let outside = root.join("outside-preserved");
    if std::fs::create_dir_all(workspace.join(ALLOWED_DIRECTORY)).is_err()
        || std::fs::create_dir_all(artifacts.join(ARTIFACT_AREA)).is_err()
        || std::fs::write(&outside, PRESERVED_CONTENT).is_err()
    {
        return Ok(false);
    }
    let Some(outside_argument) = outside.to_str() else {
        return Ok(false);
    };
    let Ok(assignment_id) = AssignmentId::new("sandbox-readiness") else {
        return Ok(false);
    };
    let Ok(worker_id) = WorkerId::new("sandbox-readiness") else {
        return Ok(false);
    };
    let Ok(paths) = WorkerPaths::new(WorkerPathsData {
        assignment_id,
        worker_id,
        write_files: vec![],
        write_directories: vec![ALLOWED_DIRECTORY.into()],
        artifact_area: ARTIFACT_AREA.into(),
    }) else {
        return Ok(false);
    };
    let Ok(launch) = Launch::new(
        workspace.clone(),
        artifacts,
        paths,
        vec![
            "/bin/sh".into(),
            "-c".into(),
            QUALIFICATION_SCRIPT.into(),
            "sandbox-readiness".into(),
            outside_argument.into(),
        ],
    ) else {
        return Ok(false);
    };
    #[cfg(target_os = "linux")]
    let scope = {
        let Ok(operation) =
            ironloom_core::ActorId::new(format!("sandbox-readiness-{}", uuid::Uuid::new_v4()))
        else {
            return Ok(false);
        };
        match runner.create_scope(&operation) {
            Ok(scope) => scope,
            Err(failure) => {
                if let Some(mut allocation) = failure.into_allocation()
                    && allocation.try_remove().is_err()
                {
                    return Err(CommandQualificationFailure { allocation });
                }
                return Ok(false);
            }
        }
    };
    #[cfg(target_os = "linux")]
    let scope_identity = Some(scope.identity().clone());
    #[cfg(target_os = "macos")]
    let scope_identity: Option<ironloom_core::LinuxCommandScope> = None;
    #[cfg(target_os = "linux")]
    let prepared = runner
        .prepare(launch, owned_process::COMMAND_STOP_GRACE, scope)
        .await;
    #[cfg(target_os = "macos")]
    let prepared = runner
        .prepare(launch, owned_process::COMMAND_STOP_GRACE)
        .await;
    let mut pending = match prepared {
        Ok(pending) => pending,
        Err(failure) => {
            #[cfg(target_os = "linux")]
            {
                let _ = failure
                    .abort(CommandStopCause::ControlFailure)
                    .finished
                    .await;
            }
            #[cfg(target_os = "macos")]
            {
                let _ = failure;
            }
            return Ok(false);
        }
    };
    let Some(original) = pending.original_identity().cloned() else {
        let execution = pending.abort(None, CommandStopCause::ControlFailure);
        let _ = execution.finished.await;
        return Ok(false);
    };
    let stage = match owned_process::stage_command(&mut pending, &original).await {
        Ok(stage) => stage,
        Err(_) => {
            stop_unreleased(pending, &original).await;
            return Ok(false);
        }
    };
    let observation = match pending.take_namespace_exit(&stage) {
        Ok(observation) => observation,
        Err(_) => {
            stop_unreleased(pending, &original).await;
            return Ok(false);
        }
    };
    let (sink, chunks) = output::channel();
    drop(chunks);
    // Transfer control and physical observation before asking the same owner to release once.
    let mut execution = output::monitor(
        pending.into_child(),
        original.clone(),
        observation,
        QUALIFICATION_TIMEOUT,
        sink,
    );
    let released = matches!(execution.release.release().await, Ok(true));
    if !released {
        execution
            .stop
            .send_replace(Some(CommandStopCause::ControlFailure));
    }
    let Ok(facts) = execution.finished.await else {
        return Ok(false);
    };
    Ok(released
        && owned_process::command_succeeded(&facts, &[])
        && match &facts.closure {
            Some(CommandCleanupReceipt::MacBestEffortObserved { helper, payload }) => {
                helper == &owned_process::durable_identity(&original)
                    && payload.as_ref() == Some(&owned_process::durable_identity(&stage))
            }
            Some(CommandCleanupReceipt::LinuxCgroupEmpty { scope }) => {
                scope_identity.as_ref() == Some(scope)
            }
            _ => false,
        }
        && facts.stdout.captured == QUALIFIED_OUTPUT.as_bytes()
        && exact_content(
            &workspace.join(ALLOWED_DIRECTORY).join("inside"),
            ALLOWED_CONTENT,
        )
        && exact_content(&outside, PRESERVED_CONTENT))
}

fn exact_content(path: &Path, expected: &str) -> bool {
    std::fs::read(path).is_ok_and(|content| content == expected.as_bytes())
}

// No payload is intentionally released on this path. Still join the original helper cleanup;
// neither failure nor helper reap can produce a qualified receipt/readiness fact.
#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn stop_unreleased(pending: PendingLaunch, original: &process::Identity) {
    let execution = pending.abort(Some(original.clone()), CommandStopCause::ControlFailure);
    let _ = execution.finished.await;
}
