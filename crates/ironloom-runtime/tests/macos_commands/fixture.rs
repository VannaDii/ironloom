//! Shared ordinary-process fixture; all command execution uses the shipped runtime binary.
use ironloom_core::{AssignmentId, WorkerId};
use ironloom_workers::{
    process,
    sandbox::{Launch, PendingLaunch, Runner},
};
use ironloom_worktrees::factory::{WorkerPaths, WorkerPathsData};
use std::{fs, path::PathBuf, time::Duration};

pub(super) const LIFETIME: Duration = Duration::from_secs(10);

pub(super) struct Fixture {
    pub(super) _root: tempfile::TempDir,
    pub(super) workspace: PathBuf,
    pub(super) artifacts: PathBuf,
    paths: WorkerPaths,
}
impl Fixture {
    pub(super) fn new() -> Self {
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
    pub(super) async fn stage(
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
