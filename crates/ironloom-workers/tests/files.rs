//! Native descriptor-relative file operations, without command namespaces or model execution.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use ironloom_core::{AssignmentId, MAX_WORKSPACE_FILE_BYTES, WorkerId};
use ironloom_workers::files::Files;
use ironloom_worktrees::{
    factory::{WorkerPaths, WorkerPathsData},
    files::FileAction,
};

#[test]
fn bounded_reads_reject_aliases_metadata_directories_and_non_text() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("text"), "current text").unwrap();
    let files = Files::open(root.path()).unwrap();
    assert_eq!(files.read("text").unwrap(), "current text");
    std::os::unix::fs::symlink("text", root.path().join("symlink")).unwrap();
    std::fs::hard_link(root.path().join("text"), root.path().join("hardlink")).unwrap();
    std::fs::write(root.path().join("binary"), [255, 254]).unwrap();
    std::fs::write(
        root.path().join("large"),
        vec![b'x'; MAX_WORKSPACE_FILE_BYTES + 1],
    )
    .unwrap();
    std::fs::create_dir(root.path().join("directory")).unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    std::fs::write(root.path().join(".git/config"), "private").unwrap();
    for path in [
        "../outside",
        ".git/config",
        "symlink",
        "hardlink",
        "text",
        "binary",
        "large",
        "directory",
    ] {
        assert!(
            files.read(path).is_err(),
            "unexpected readable path: {path}"
        );
    }
}
#[test]
fn exact_write_move_remove_preserve_unrelated_files_and_detach_hard_links() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("outside"), "retain").unwrap();
    std::fs::hard_link(root.path().join("outside"), root.path().join("one")).unwrap();
    let files = Files::open(root.path()).unwrap();
    let grants = WorkerPaths::new(WorkerPathsData {
        assignment_id: AssignmentId::new("assignment").unwrap(),
        worker_id: WorkerId::new("worker").unwrap(),
        write_files: vec!["one".into(), "two".into()],
        write_directories: vec![],
        artifact_area: "role".into(),
    })
    .unwrap();
    files
        .apply(
            &FileAction::Write {
                path: "one".into(),
                contents: b"owned".to_vec(),
            }
            .scope(&grants)
            .unwrap(),
        )
        .unwrap();
    assert_eq!(files.read("one").unwrap(), "owned");
    assert_eq!(
        std::fs::read_to_string(root.path().join("outside")).unwrap(),
        "retain"
    );
    files
        .apply(
            &FileAction::Move {
                from: "one".into(),
                to: "two".into(),
            }
            .scope(&grants)
            .unwrap(),
        )
        .unwrap();
    assert!(!root.path().join("one").exists());
    assert_eq!(files.read("two").unwrap(), "owned");
    files
        .apply(
            &FileAction::Remove { path: "two".into() }
                .scope(&grants)
                .unwrap(),
        )
        .unwrap();
    assert!(!root.path().join("two").exists());
    assert_eq!(
        std::fs::read_to_string(root.path().join("outside")).unwrap(),
        "retain"
    );
}
