#![cfg(target_os = "macos")]
//! Ordinary-process qualification of the approved native best-effort command policy.
//! These controls do not establish complete descendant membership or owner-death guarantees.
use ironloom_core::{
    AssignmentId, CommandCleanupReceipt, CommandPayloadExit, CommandStopCause, WorkerId,
};
use ironloom_workers::{
    output::{self, Execution},
    sandbox::{Launch, Runner},
};
use ironloom_worktrees::factory::{WorkerPaths, WorkerPathsData};
use std::{fs, path::PathBuf, time::Duration};

const LIMIT: Duration = Duration::from_secs(10);
/// A stopped command keeps its own exit status only when it exits within this time. When it ends,
/// Ironloom is right to kill the command, so this must outlast a busy machine.
const STOP_GRACE: Duration = Duration::from_secs(1);
/// The command must be running, with its signal handler set, before its lifetime ends.
const STARTED: Duration = Duration::from_secs(1);
struct Fixture {
    _root: tempfile::TempDir,
    workspace: PathBuf,
    artifacts: PathBuf,
    paths: WorkerPaths,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let artifacts = root.path().join("project/.ironloom/artifacts/assignment");
        fs::create_dir_all(workspace.join("source")).unwrap();
        fs::create_dir_all(artifacts.join("role")).unwrap();
        Self {
            _root: root,
            workspace,
            artifacts,
            paths: WorkerPaths::new(WorkerPathsData {
                assignment_id: AssignmentId::new("assignment").unwrap(),
                worker_id: WorkerId::new("worker").unwrap(),
                write_files: vec![],
                write_directories: vec!["source".into()],
                artifact_area: "role".into(),
            })
            .unwrap(),
        }
    }
    async fn stage(
        &self,
        script: &str,
        lifetime: Duration,
    ) -> (Execution, tokio::sync::mpsc::Receiver<output::Chunk>) {
        let runner = Runner::new(
            PathBuf::from(env!("CARGO_BIN_EXE_ironloom")),
            PathBuf::from("/usr/bin/sandbox-exec"),
        )
        .unwrap();
        let launch = Launch::new(
            self.workspace.clone(),
            self.artifacts.clone(),
            self.paths.clone(),
            vec!["/bin/sh".into(), "-c".into(), script.into()],
        )
        .unwrap();
        let mut pending = runner.prepare(launch, STOP_GRACE).await.unwrap();
        let root = pending.original_identity().unwrap().clone();
        let payload = pending.stage(&root).await.unwrap();
        assert_ne!(root.pid, payload.pid);
        assert_eq!(pending.stage(&root).await.unwrap(), payload);
        let observation = pending.take_namespace_exit(&payload).unwrap();
        assert!(pending.take_namespace_exit(&payload).is_err());
        let (sink, display) = output::channel();
        (
            output::monitor(pending.into_child(), root, observation, lifetime, sink),
            display,
        )
    }
}
fn receipt(facts: &ironloom_core::CommandExecutionFacts) {
    assert!(
        matches!(
            facts.closure,
            Some(CommandCleanupReceipt::MacBestEffortObserved { .. })
        ),
        "native cleanup must remain distinct from Linux scope closure: {facts:?}"
    );
    assert!(
        facts.scope_errors.is_empty(),
        "known cleanup errors: {facts:?}"
    );
}
#[tokio::test]
async fn staged_once_only_release_preserves_forked_build_status_and_artifacts() {
    let fixture = Fixture::new();
    let (mut execution, _display) = fixture
        .stage(
            "(printf child > source/result) & wait; printf output; exit 7",
            LIMIT,
        )
        .await;
    assert!(!fixture.workspace.join("source/result").exists());
    assert!(execution.release.release().await.unwrap());
    assert!(execution.release.release().await.is_err());
    let facts = tokio::time::timeout(LIMIT, execution.finished)
        .await
        .unwrap()
        .unwrap();
    receipt(&facts);
    assert_eq!(facts.payload, Some(CommandPayloadExit::Code { code: 7 }));
    assert_eq!(facts.stdout.captured, b"output");
    assert_eq!(
        fs::read(fixture.workspace.join("source/result")).unwrap(),
        b"child"
    );
}
#[tokio::test]
async fn stop_before_release_has_no_payload_effect_or_fabricated_payload_exit() {
    let fixture = Fixture::new();
    let (mut execution, _display) = fixture
        .stage("printf forbidden > source/result", LIMIT)
        .await;
    execution
        .stop
        .send(Some(CommandStopCause::Cancellation))
        .unwrap();
    assert!(!execution.release.release().await.unwrap());
    let facts = tokio::time::timeout(LIMIT, execution.finished)
        .await
        .unwrap()
        .unwrap();
    receipt(&facts);
    assert_eq!(facts.payload, None);
    assert_eq!(
        facts.physical_stop.unwrap().cause,
        CommandStopCause::Cancellation
    );
    assert!(!fixture.workspace.join("source/result").exists());
}
#[tokio::test]
async fn graceful_stop_and_timeout_retain_actual_payload_status_and_original_owner() {
    for timeout in [false, true] {
        let fixture = Fixture::new();
        let lifetime = if timeout { STARTED } else { LIMIT };
        let (mut execution, mut display) = fixture
            .stage(
                "trap 'exit 23' TERM; printf ready; while :; do :; done",
                lifetime,
            )
            .await;
        assert!(execution.release.release().await.unwrap());
        assert_eq!(
            tokio::time::timeout(LIMIT, display.recv())
                .await
                .unwrap()
                .unwrap()
                .text,
            "ready"
        );
        if !timeout {
            execution
                .stop
                .send(Some(CommandStopCause::Cancellation))
                .unwrap();
        }
        let facts = tokio::time::timeout(LIMIT, execution.finished)
            .await
            .unwrap()
            .unwrap();
        receipt(&facts);
        assert_eq!(facts.payload, Some(CommandPayloadExit::Code { code: 23 }));
        assert_eq!(facts.stdout.captured, b"ready");
        assert_eq!(
            facts.physical_stop.as_ref().map(|stop| stop.cause),
            Some(if timeout {
                CommandStopCause::Timeout
            } else {
                CommandStopCause::Cancellation
            }),
            "actual retained facts: {facts:?}"
        );
    }
}
