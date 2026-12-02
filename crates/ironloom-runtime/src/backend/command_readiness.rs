//! One owned neutral launch qualifies the selected command adapter without admitting user work.
use super::{FactoryBackend, owned_process};
use ironloom_core::{AssignmentId, WorkerId};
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

impl FactoryBackend {
    /// Binds the selected trusted command runner and qualifies it once with neutral owned paths.
    /// Readiness requires actual allowed/denied filesystem behavior and matching process cleanup.
    /// Failure leaves command admission unavailable while configuration/admin access remains usable.
    /// This never initializes models, devices, user assignments or another recurring service.
    pub async fn with_qualified_command_runner(mut self, runner: Arc<Runner>) -> Self {
        self.infrastructure.sandbox_available = tokio::spawn(
            qualify(runner.clone())
                .in_current_span()
                .with_current_subscriber(),
        )
        .await
        .unwrap_or(false);
        self.command_runner = Some(runner);
        self
    }
}

async fn qualify(runner: Arc<Runner>) -> bool {
    let Ok(scratch) = tempfile::Builder::new()
        .prefix("ironloom-command-readiness-")
        .tempdir()
    else {
        return false;
    };
    let Ok(root) = scratch.path().canonicalize() else {
        return false;
    };
    let workspace = root.join("workspace");
    let artifacts = root.join("artifacts");
    let outside = root.join("outside-preserved");
    if std::fs::create_dir_all(workspace.join(ALLOWED_DIRECTORY)).is_err()
        || std::fs::create_dir_all(artifacts.join(ARTIFACT_AREA)).is_err()
        || std::fs::write(&outside, PRESERVED_CONTENT).is_err()
    {
        return false;
    }
    let Some(outside_argument) = outside.to_str() else {
        return false;
    };
    let Ok(assignment_id) = AssignmentId::new("sandbox-readiness") else {
        return false;
    };
    let Ok(worker_id) = WorkerId::new("sandbox-readiness") else {
        return false;
    };
    let Ok(paths) = WorkerPaths::new(WorkerPathsData {
        assignment_id,
        worker_id,
        write_files: vec![],
        write_directories: vec![ALLOWED_DIRECTORY.into()],
        artifact_area: ARTIFACT_AREA.into(),
    }) else {
        return false;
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
        return false;
    };
    let Ok(mut pending) = runner.prepare(launch).await else {
        return false;
    };
    let Some(original) = pending
        .child()
        .id()
        .and_then(|pid| process::identity(pid).ok())
    else {
        let _ = pending.child().kill().await;
        return false;
    };
    let stage = match owned_process::stage_command(&mut pending, &original).await {
        Ok(stage) => stage,
        Err(_) => {
            stop_unreleased(pending, &original).await;
            return false;
        }
    };
    // Stage has already registered the exact original exit/control observers. Release must
    // precede their transfer because PendingLaunch retains the one-shot release authority.
    if owned_process::release_payload(&mut pending).await.is_err() {
        let _ = owned_process::stop_staged(pending, &original, &stage).await;
        return false;
    }
    let observation = match owned_process::take_observation(&mut pending, &stage) {
        Ok(observation) => observation,
        Err(_) => {
            stop_unreleased(pending, &original).await;
            return false;
        }
    };
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let (sink, chunks) = output::channel();
    drop(chunks);
    let outcome = output::monitor(
        pending.into_child(),
        original.clone(),
        observation,
        QUALIFICATION_TIMEOUT,
        cancelled,
        sink,
    )
    .await;
    drop(cancel);
    let Ok(outcome) = outcome else { return false };
    outcome.status.success()
        && !outcome.cancelled
        && !outcome.timed_out
        && owned_process::durable_identity(&original).accepts(outcome.cleanup)
        && outcome.stdout.text == QUALIFIED_OUTPUT
        && exact_content(
            &workspace.join(ALLOWED_DIRECTORY).join("inside"),
            ALLOWED_CONTENT,
        )
        && exact_content(&outside, PRESERVED_CONTENT)
}

fn exact_content(path: &Path, expected: &str) -> bool {
    std::fs::read(path).is_ok_and(|content| content == expected.as_bytes())
}

// No payload is intentionally released on this path. Still join the original helper cleanup;
// neither failure nor helper reap can produce a qualified receipt/readiness fact.
async fn stop_unreleased(mut pending: PendingLaunch, original: &process::Identity) {
    if process::stop(pending.child(), original).await.is_err() {
        let _ = pending.child().kill().await;
    }
}
