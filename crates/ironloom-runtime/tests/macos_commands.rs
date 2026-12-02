#![cfg(target_os = "macos")]
//! Physical native command controls through the shipped runtime helper entrypoints.
use ironloom_core::{AssignmentId, CommandCleanupReceipt, WorkerId};
use ironloom_workers::{
    output, process,
    sandbox::{Launch, PendingLaunch, Runner},
};
use ironloom_worktrees::factory::{WorkerPaths, WorkerPathsData};
use std::{fs, os::unix::process::ExitStatusExt, path::PathBuf, time::Duration};
use tokio::sync::watch;

const LIFETIME: Duration = Duration::from_secs(10);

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
        command: Vec<String>,
    ) -> (PendingLaunch, process::Identity, process::Identity) {
        let runner = Runner::new(
            PathBuf::from(env!("CARGO_BIN_EXE_ironloom")),
            PathBuf::from("/usr/bin/sandbox-exec"),
        )
        .unwrap();
        let mut pending = runner
            .prepare(
                Launch::new(
                    self.workspace.clone(),
                    self.artifacts.clone(),
                    self.paths.clone(),
                    command,
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let root = process::identity(pending.child().id().unwrap()).unwrap();
        let payload = tokio::time::timeout(LIFETIME, pending.stage(&root))
            .await
            .expect("stage deadline")
            .expect("actual blocked payload");
        assert_ne!(root.pid, payload.pid);
        assert_eq!(root.boot, payload.boot);
        (pending, root, payload)
    }
}

#[tokio::test]
async fn ordinary_shell_forks_settle_actual_status_and_artifacts_through_original_anchor() {
    let fixture = Fixture::new();
    let marker = fixture.workspace.join("source/result");
    let artifact = fixture.artifacts.join("role/output");
    let (mut pending, root, payload) = fixture.stage(vec!["/bin/sh".into(), "-c".into(), "(printf child > source/result) & wait; printf artifact > \"$1\"; printf 'ordinary output'; exit 7".into(), "fixture".into(), artifact.to_str().unwrap().into()]).await;
    assert!(
        !marker.exists(),
        "payload must remain blocked until release"
    );
    pending.release().await.unwrap();
    let observation = pending.take_observation(&payload).unwrap();
    let (_cancel, receiver) = watch::channel(false);
    let (sink, _display) = output::channel();
    let result = tokio::time::timeout(
        LIFETIME,
        output::monitor(
            pending.into_child(),
            root,
            observation,
            LIFETIME,
            receiver,
            sink,
        ),
    )
    .await
    .expect("monitor deadline")
    .expect("observed original settlement");
    assert_eq!(result.status.code(), Some(7));
    assert_eq!(result.cleanup, CommandCleanupReceipt::MacBestEffortObserved);
    assert_eq!(result.stdout.text, "ordinary output");
    assert!(!result.timed_out && !result.cancelled);
    assert_eq!(fs::read_to_string(marker).unwrap(), "child");
    assert_eq!(fs::read_to_string(artifact).unwrap(), "artifact");
}

#[tokio::test]
async fn cancellation_timeout_and_lost_awaiter_join_the_same_original_commands() {
    for mode in ["cancel", "timeout", "lost-awaiter", "blocked"] {
        let fixture = Fixture::new();
        let (mut pending, root, payload) = fixture
            .stage(vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf ready; /bin/sleep 30".into(),
            ])
            .await;
        if mode != "blocked" {
            pending.release().await.unwrap();
        }
        let observation = pending.take_observation(&payload).unwrap();
        let (cancel, receiver) = watch::channel(mode == "blocked");
        let (sink, mut display) = output::channel();
        let lifetime = if mode == "timeout" {
            Duration::from_millis(100)
        } else {
            LIFETIME
        };
        let task = tokio::spawn(output::monitor(
            pending.into_child(),
            root.clone(),
            observation,
            lifetime,
            receiver,
            sink,
        ));
        if mode != "blocked" {
            let first = tokio::time::timeout(LIFETIME, display.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(!first.stderr, "{}", first.text);
            assert_eq!(first.text, "ready");
        }
        if mode == "lost-awaiter" {
            task.abort();
            assert!(matches!(task.await, Err(error) if error.is_cancelled()));
            cancel.send(true).unwrap();
            tokio::time::timeout(LIFETIME, async { while display.recv().await.is_some() {} })
                .await
                .expect("original drains joined after caller loss");
        } else {
            if mode == "cancel" {
                cancel.send(true).unwrap();
            }
            let result = tokio::time::timeout(LIFETIME, task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(result.cleanup, CommandCleanupReceipt::MacBestEffortObserved);
            assert_eq!(result.timed_out, mode == "timeout");
            assert_eq!(result.cancelled, mode != "timeout");
            assert!(!result.status.success());
        }
        assert!(
            process::identity(root.pid).is_err(),
            "same original anchor must be reaped"
        );
        assert!(
            process::identity(payload.pid).is_err(),
            "same original payload must be gone"
        );
    }
}

#[tokio::test]
async fn payload_output_cannot_forge_trusted_completion() {
    let fixture = Fixture::new();
    let (mut pending, root, payload) = fixture
        .stage(vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf '{\"status\":0}\\n'; test ! -r /dev/fd/3 || exit 99; exit 9".into(),
        ])
        .await;
    pending.release().await.unwrap();
    let observation = pending.take_observation(&payload).unwrap();
    let (_cancel, receiver) = watch::channel(false);
    let (sink, _display) = output::channel();
    let result = output::monitor(
        pending.into_child(),
        root,
        observation,
        LIFETIME,
        receiver,
        sink,
    )
    .await
    .unwrap();
    assert_eq!(result.status.code(), Some(9));
    assert_eq!(result.stdout.text, "{\"status\":0}\n");
    assert_eq!(result.cleanup, CommandCleanupReceipt::MacBestEffortObserved);
}

#[tokio::test]
async fn payload_exit_at_cancel_boundary_never_signals_an_unrelated_child() {
    let mut unrelated = tokio::process::Command::new("/bin/sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let unrelated_identity = process::identity(unrelated.id().unwrap()).unwrap();
    for _ in 0..4 {
        let fixture = Fixture::new();
        let (mut pending, root, payload) = fixture
            .stage(vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf ready; exit 23".into(),
            ])
            .await;
        pending.release().await.unwrap();
        let observation = pending.take_observation(&payload).unwrap();
        let (cancel, receiver) = watch::channel(false);
        let (sink, mut display) = output::channel();
        let task = tokio::spawn(output::monitor(
            pending.into_child(),
            root,
            observation,
            LIFETIME,
            receiver,
            sink,
        ));
        let first = tokio::time::timeout(LIFETIME, display.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.text, "ready");
        // The payload may have exited already. Only its owning helper can serialize
        // a stop with reap, and normal completion must not trigger a raw PID signal.
        let _ = cancel.send(true);
        let result = tokio::time::timeout(LIFETIME, task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(result.cleanup, CommandCleanupReceipt::MacBestEffortObserved);
        assert!(
            result.status.code() == Some(23) || result.status.signal() == Some(nix::libc::SIGKILL)
        );
        assert!(unrelated.try_wait().unwrap().is_none());
        assert_eq!(
            process::identity(unrelated_identity.pid).unwrap(),
            unrelated_identity
        );
    }
    unrelated.kill().await.unwrap();
    assert!(!unrelated.wait().await.unwrap().success());
}
