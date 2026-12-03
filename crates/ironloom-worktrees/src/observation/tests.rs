use super::*;
use std::time::Duration;
use tempfile::TempDir;

const TEST_DEADLINE: Duration = Duration::from_secs(5);

fn temporary() -> TempDir {
    // The production watcher rejects symlink ancestors. macOS's default /var temp path
    // traverses a symlink, so retain a real temporary parent for these native fixtures.
    tempfile::tempdir_in(std::fs::canonicalize(std::env::temp_dir()).unwrap()).unwrap()
}

fn tree() -> TempDir {
    let temporary = temporary();
    std::fs::create_dir(temporary.path().join("source")).unwrap();
    std::fs::write(temporary.path().join("source/file"), b"original").unwrap();
    std::fs::write(temporary.path().join("source/.git"), b"gitdir: original").unwrap();
    temporary
}

async fn observe(temporary: &TempDir) -> SourceObservation {
    SourceObservation::register(
        temporary.path().join("source"),
        Instant::now() + TEST_DEADLINE,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn mutation_before_await_is_retained_even_after_bytes_are_restored() {
    let temporary = tree();
    let mut observation = observe(&temporary).await;
    let source = temporary.path().join("source/file");
    std::fs::write(&source, b"changed").unwrap();
    std::fs::write(&source, b"original").unwrap();
    tokio::time::timeout(TEST_DEADLINE, observation.changed())
        .await
        .unwrap()
        .unwrap();
    // A second decision cannot revive the old observation after restoration.
    observation.changed().await.unwrap();
    observation.close().await.unwrap();
}

#[tokio::test]
async fn replacement_root_rename_and_new_nested_entries_invalidate_original_observation() {
    for change in ["replace", "root", "nested", "git"] {
        let temporary = tree();
        let mut observation = observe(&temporary).await;
        let root = temporary.path().join("source");
        match change {
            "replace" => {
                std::fs::write(temporary.path().join("replacement"), b"replacement").unwrap();
                std::fs::rename(temporary.path().join("replacement"), root.join("file")).unwrap();
            }
            "root" => std::fs::rename(&root, temporary.path().join("moved")).unwrap(),
            "nested" => {
                std::fs::create_dir(root.join("new")).unwrap();
                std::fs::write(root.join("new/file"), b"new").unwrap();
            }
            "git" => std::fs::remove_file(root.join(".git")).unwrap(),
            _ => unreachable!(),
        }
        tokio::time::timeout(TEST_DEADLINE, observation.changed())
            .await
            .unwrap()
            .unwrap();
        observation.close().await.unwrap();
    }
}

#[tokio::test]
async fn source_reads_do_not_invalidate_but_expired_observation_fails_closed() {
    let temporary = tree();
    let mut observation = SourceObservation::register(
        temporary.path().join("source"),
        Instant::now() + Duration::from_millis(100),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read(temporary.path().join("source/file")).unwrap(),
        b"original"
    );
    assert!(observation.changed().await.is_err());
    assert!(observation.changed().await.is_err());
    observation.close().await.unwrap();
}

#[tokio::test]
async fn cancellation_joins_an_idle_native_waiter_without_waiting_for_its_deadline() {
    let temporary = tree();
    let observation = observe(&temporary).await;
    tokio::time::timeout(Duration::from_secs(1), observation.close())
        .await
        .unwrap()
        .unwrap();
    assert!(
        SourceObservation::register(
            temporary.path().join("missing"),
            Instant::now() + TEST_DEADLINE
        )
        .await
        .is_err()
    );
    assert!(
        SourceObservation::register(temporary.path().join("source"), Instant::now())
            .await
            .is_err()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn unrelated_parent_entry_does_not_claim_source_mutation() {
    let temporary = tree();
    let mut observation = SourceObservation::register(
        temporary.path().join("source"),
        Instant::now() + Duration::from_millis(100),
    )
    .await
    .unwrap();
    std::fs::write(temporary.path().join("unrelated"), b"not source").unwrap();
    assert!(observation.changed().await.is_err());
    observation.close().await.unwrap();
}

#[tokio::test]
async fn ancestor_swap_cannot_redirect_writes_away_from_the_original_observation() {
    let temporary = temporary();
    let outer = temporary.path().join("outer");
    let root = outer.join("inner/source");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("file"), b"original").unwrap();
    std::fs::write(root.join(".git"), b"gitdir: original").unwrap();
    let mut observation = SourceObservation::register(root.clone(), Instant::now() + TEST_DEADLINE)
        .await
        .unwrap();
    // Both the old source and its immediate parent stay alive and unmodified. Only a higher
    // ancestor moves; the same workspace pathname now resolves to different retained objects.
    std::fs::rename(&outer, temporary.path().join("retained")).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("file"), b"original").unwrap();
    std::fs::write(root.join(".git"), b"gitdir: original").unwrap();
    std::fs::write(
        root.join("file"),
        b"changed through original workspace path",
    )
    .unwrap();
    let changed = tokio::time::timeout(Duration::from_millis(500), observation.changed()).await;
    observation.close().await.unwrap();
    changed
        .expect("the original ancestor swap must notify before the observation deadline")
        .unwrap();
}

#[tokio::test]
async fn intentional_finish_joins_cleanly_and_retains_queued_changes() {
    let temporary = tree();
    let observation = observe(&temporary).await;
    assert_eq!(
        observation.finish().await.unwrap(),
        super::SourceFinish::Cancelled
    );
    let observation = observe(&temporary).await;
    std::fs::write(
        temporary.path().join("source/file"),
        b"changed before finish",
    )
    .unwrap();
    assert_eq!(
        observation.finish().await.unwrap(),
        super::SourceFinish::Changed
    );
}

#[test]
fn already_queued_native_change_wins_simultaneous_finish() {
    let temporary = tree();
    let root = temporary.path().join("source");
    let (owner, cancel) = UnixStream::pair().unwrap();
    let deadline = Instant::now() + TEST_DEADLINE;
    let mut observer = native::Observation::new(cancel, deadline).unwrap();
    let directory = open_directory(&root).unwrap();
    observer.watch(&root, &directory, false, &root).unwrap();
    observer.retain(directory);
    // Both notifications are already queued before the original waiter is first entered.
    std::fs::write(root.join("queued-change"), b"changed").unwrap();
    drop(owner);
    assert_eq!(observer.wait(deadline).unwrap(), SourceFinish::Changed);
}
