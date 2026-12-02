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

#[test]
fn atomic_mutations_do_not_require_read_access_to_existing_files_or_directories() {
    use std::os::unix::fs::PermissionsExt;
    struct SearchDirectory(std::path::PathBuf);
    impl Drop for SearchDirectory {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }
    let root = tempfile::tempdir().unwrap();
    let directory = SearchDirectory(root.path().to_owned());
    let grants = WorkerPaths::new(WorkerPathsData {
        assignment_id: AssignmentId::new("assignment").unwrap(),
        worker_id: WorkerId::new("worker").unwrap(),
        write_files: vec!["original".into(), "moved".into()],
        write_directories: vec![],
        artifact_area: "role".into(),
    })
    .unwrap();
    std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o300)).unwrap();
    let files = Files::open(&directory.0).unwrap();
    for mode in [0o000, 0o200] {
        let original = directory.0.join("original");
        std::fs::write(&original, "old").unwrap();
        std::fs::set_permissions(&original, std::fs::Permissions::from_mode(mode)).unwrap();
        assert!(files.read("original").is_err());
        files
            .apply(
                &FileAction::Write {
                    path: "original".into(),
                    contents: b"replacement".to_vec(),
                }
                .scope(&grants)
                .unwrap(),
            )
            .unwrap();
        assert_eq!(
            std::fs::metadata(&original).unwrap().permissions().mode() & 0o777,
            mode
        );
        assert!(files.read("original").is_err());
        std::fs::set_permissions(&original, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(files.read("original").unwrap(), "replacement");
        std::fs::set_permissions(&original, std::fs::Permissions::from_mode(mode)).unwrap();
        files
            .apply(
                &FileAction::Move {
                    from: "original".into(),
                    to: "moved".into(),
                }
                .scope(&grants)
                .unwrap(),
            )
            .unwrap();
        assert!(!original.exists());
        assert_eq!(
            std::fs::metadata(directory.0.join("moved"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            mode
        );
        files
            .apply(
                &FileAction::Remove {
                    path: "moved".into(),
                }
                .scope(&grants)
                .unwrap(),
            )
            .unwrap();
        assert!(!directory.0.join("moved").exists());
    }
}
