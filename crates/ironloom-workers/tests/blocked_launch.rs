#![cfg(target_os = "linux")]
use ironloom_core::{AssignmentId, WorkerId};
use ironloom_workers::sandbox::{Launch, Runner};
use ironloom_worktrees::factory::{WorkerPaths, WorkerPathsData};
use std::os::unix::fs::PermissionsExt;

#[tokio::test]
async fn original_helper_cannot_execute_before_durable_identity_release() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("released");
    let helper = root.path().join("fixture-helper");
    // This scripted helper tests the launch barrier only; it never substitutes for containment.
    std::fs::write(
        &helper,
        format!(
            "#!/bin/sh\nIFS= read -r request\nprintf released > '{}'\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let paths = WorkerPaths::new(WorkerPathsData {
        assignment_id: AssignmentId::new("assignment").unwrap(),
        worker_id: WorkerId::new("worker").unwrap(),
        write_files: vec![],
        write_directories: vec![],
        artifact_area: "role".into(),
    })
    .unwrap();
    let launch = Launch::new(
        root.path().into(),
        root.path().into(),
        paths,
        vec!["/bin/true".into()],
    )
    .unwrap();
    let runner = Runner::new(helper, "/usr/bin/bwrap".into()).unwrap();
    let mut pending = runner.prepare(launch).await.unwrap();
    let identity = ironloom_workers::process::identity(pending.child().id().unwrap()).unwrap();
    assert!(!marker.exists());
    assert!(pending.child().try_wait().unwrap().is_none());
    assert!(identity.start.get() > 0);
    pending.release().await.unwrap();
    assert!(
        pending.release().await.is_err(),
        "one launch request cannot be released twice"
    );
    let mut child = pending.into_child();
    assert!(child.wait().await.unwrap().success());
    assert_eq!(std::fs::read(marker).unwrap(), b"released");
}
