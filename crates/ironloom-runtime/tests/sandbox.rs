#![cfg(target_os = "linux")]
use ironloom_core::{
    ActorId, AssignmentId, CommandCleanupReceipt, CommandExecutionFacts, CommandPayloadExit,
    CommandStopCause, LinuxCommandScope, WorkerId,
};
use ironloom_workers::sandbox::{Launch, Runner};
use ironloom_workers::{output, process};
use ironloom_worktrees::factory::{WorkerPaths, WorkerPathsData};
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

fn paths() -> WorkerPaths {
    WorkerPaths::new(WorkerPathsData {
        assignment_id: AssignmentId::new("sandbox-assignment").unwrap(),
        worker_id: WorkerId::new("sandbox-worker").unwrap(),
        write_files: vec![],
        write_directories: vec!["src".into()],
        artifact_area: "worker".into(),
    })
    .unwrap()
}
fn command(script: &str) -> Vec<String> {
    vec!["/bin/sh".into(), "-c".into(), script.into()]
}
fn runner() -> Runner {
    Runner::new(
        env!("CARGO_BIN_EXE_ironloom").into(),
        "/usr/bin/bwrap".into(),
        std::env::var_os("IRONLOOM_COMMAND_CGROUP_ROOT")
            .expect("physical sandbox tests require a delegated cgroup-v2 root")
            .into(),
    )
    .unwrap()
}
const STOP_GRACE: Duration = Duration::from_millis(20);
const COMMAND_LIMIT: Duration = Duration::from_secs(10);
async fn staged(
    launch: Launch,
) -> (
    output::Execution,
    process::Identity,
    tokio::sync::mpsc::Receiver<output::Chunk>,
    LinuxCommandScope,
) {
    let runner = runner();
    let operation = ActorId::new(uuid::Uuid::new_v4().to_string()).unwrap();
    let scope = runner.create_scope(&operation).unwrap();
    let scope_identity = scope.identity().clone();
    let mut pending = match runner.prepare(launch, STOP_GRACE, scope).await {
        Ok(pending) => pending,
        Err(failure) => {
            let _ = failure
                .abort(CommandStopCause::ControlFailure)
                .finished
                .await;
            panic!("original scope preparation failed");
        }
    };
    let Some(original) = pending.original_identity().cloned() else {
        let _ = pending
            .abort(None, CommandStopCause::ControlFailure)
            .finished
            .await;
        panic!("original helper identity was unavailable");
    };
    assert!(pending.take_namespace_exit(&original).is_err());
    let namespace = match pending.stage(&original).await {
        Ok(namespace) => namespace,
        Err(_) => {
            // A failed metadata delivery still retains the same preallocated scope owner.
            let _ = pending
                .abort(Some(original), CommandStopCause::ControlFailure)
                .finished
                .await;
            panic!("original namespace staging failed");
        }
    };
    assert_eq!(pending.stage(&original).await.unwrap(), namespace);
    assert_ne!(namespace.pid, original.pid);
    assert!(pending.take_namespace_exit(&original).is_err());
    let observation = pending.take_namespace_exit(&namespace).unwrap();
    assert!(pending.take_namespace_exit(&namespace).is_err());
    let (sink, chunks) = output::channel();
    (
        output::monitor(
            pending.into_child(),
            original.clone(),
            observation,
            COMMAND_LIMIT,
            sink,
        ),
        original,
        chunks,
        scope_identity,
    )
}
async fn run(launch: Launch) -> CommandExecutionFacts {
    let (mut execution, _, chunks, scope) = staged(launch).await;
    drop(chunks);
    assert!(execution.release.release().await.unwrap());
    assert!(
        execution.release.release().await.is_err(),
        "the original payload release is once-only"
    );
    let facts = tokio::time::timeout(COMMAND_LIMIT, execution.finished)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        facts.closure,
        Some(CommandCleanupReceipt::LinuxCgroupEmpty { scope })
    );
    facts
}
// Negative preflight coverage only: these exact invalid inputs fail before any bwrap payload.
// This direct original-helper join does not qualify application missing-stage recovery.
async fn rejected(bwrap: &str, launch: Launch) {
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_ironloom"))
        .arg("sandbox-child")
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut request = serde_json::to_vec(&serde_json::json!({"parent_pid":std::process::id(),"bwrap":bwrap,"launch":launch,"stop_grace":STOP_GRACE})).unwrap();
    request.push(b'\n');
    input.write_all(&request).await.unwrap();
    drop(input);
    let output = tokio::time::timeout(COMMAND_LIMIT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !output.status.success(),
        "invalid grants/enforcement must reject before execution"
    );
    assert!(
        output.stdout.is_empty(),
        "preflight rejection must not emit trusted namespace stage metadata"
    );
}
fn roots(root: &Path) {
    std::fs::create_dir_all(root.join("workspace/src")).unwrap();
    std::fs::create_dir_all(root.join("artifacts/worker")).unwrap();
    std::fs::write(root.join("workspace/readonly"), "original").unwrap();
}
#[tokio::test]
async fn actual_namespace_seccomp_mounts_confine_writes_and_hide_host_paths_and_descriptors() {
    let root = tempfile::tempdir().unwrap();
    roots(root.path());
    let secret = root.path().join("host-secret");
    std::fs::write(&secret, "fixture-secret-not-a-credential").unwrap();
    std::os::unix::fs::symlink(&secret, root.path().join("workspace/src/escape")).unwrap();
    let mut args = command(
        "set -eu; test \"$HOME\" = /tmp; test ! -e \"$1\"; test ! -e src/escape; echo allowed > src/allowed; echo artifact > /artifacts/result; if echo forbidden > readonly 2>/dev/null; then exit 12; fi; if /usr/bin/unshare -Ur /bin/true 2>/dev/null; then exit 13; fi; for fd in /proc/self/fd/*; do readlink \"$fd\" || true; done",
    );
    args.extend(["fixture".into(), secret.to_str().unwrap().into()]);
    let launch = Launch::new(
        root.path().join("workspace"),
        root.path().join("artifacts"),
        paths(),
        args,
    )
    .unwrap();
    let output = run(launch).await;
    assert!(
        output.payload == Some(CommandPayloadExit::Code { code: 0 }),
        "{}",
        String::from_utf8_lossy(&output.stderr.captured)
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout.captured).contains(root.path().to_str().unwrap()),
        "mount setup descriptors must not reach the worker"
    );
    assert_eq!(
        std::fs::read_to_string(&secret).unwrap(),
        "fixture-secret-not-a-credential"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("workspace/readonly")).unwrap(),
        "original"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("workspace/src/allowed")).unwrap(),
        "allowed\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("artifacts/worker/result")).unwrap(),
        "artifact\n"
    );
}
#[tokio::test]
async fn missing_enforcement_or_symlinked_mount_never_runs_the_command() {
    let root = tempfile::tempdir().unwrap();
    roots(root.path());
    let launch = || {
        Launch::new(
            root.path().join("workspace"),
            root.path().join("artifacts"),
            paths(),
            command("echo forbidden > src/uncontained"),
        )
        .unwrap()
    };
    rejected("/missing/required-bubblewrap", launch()).await;
    assert!(!root.path().join("workspace/src/uncontained").exists());
    std::fs::remove_dir(root.path().join("workspace/src")).unwrap();
    std::os::unix::fs::symlink(
        root.path().join("artifacts/worker"),
        root.path().join("workspace/src"),
    )
    .unwrap();
    rejected("/usr/bin/bwrap", launch()).await;
    assert!(!root.path().join("artifacts/worker/uncontained").exists());
    let mut forbidden = (*paths()).clone();
    forbidden.write_directories = vec![".git".into()];
    assert!(WorkerPaths::new(forbidden).is_err());
}
fn children(pid: u32) -> Vec<u32> {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|pid| pid.parse().ok())
        .collect()
}
fn stopped(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return true;
    };
    stat.rsplit_once(')')
        .is_some_and(|(_, tail)| tail.trim_start().starts_with('Z'))
}
#[tokio::test]
async fn orphan_helper_rejects_a_parent_identity_that_changed_before_containment() {
    let root = tempfile::tempdir().unwrap();
    roots(root.path());
    let launch = Launch::new(
        root.path().join("workspace"),
        root.path().join("artifacts"),
        paths(),
        command("echo orphan > src/orphan"),
    )
    .unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_ironloom"))
        .arg("sandbox-child")
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input
        .write_all(
            &serde_json::to_vec(
                &serde_json::json!({"parent_pid":0,"bwrap":"/usr/bin/bwrap","launch":launch,"stop_grace":STOP_GRACE}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    input.shutdown().await.unwrap();
    drop(input);
    let output = child.wait_with_output().await.unwrap();
    assert!(!output.status.success());
    assert!(!root.path().join("workspace/src/orphan").exists());
    assert!(!String::from_utf8_lossy(&output.stderr).contains(root.path().to_str().unwrap()));
}
#[tokio::test]
async fn killing_owned_sandbox_stops_background_descendants_in_its_pid_namespace() {
    let root = tempfile::tempdir().unwrap();
    roots(root.path());
    let launch = Launch::new(
        root.path().join("workspace"),
        root.path().join("artifacts"),
        paths(),
        command("sleep 120 & echo ready; wait"),
    )
    .unwrap();
    let (mut execution, original, mut chunks, scope) = staged(launch).await;
    assert!(execution.release.release().await.unwrap());
    let ready = tokio::time::timeout(COMMAND_LIMIT, chunks.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ready.text, "ready\n");
    let mut descendants = children(original.pid);
    for pid in descendants.clone() {
        descendants.extend(children(pid));
    }
    for pid in descendants.clone() {
        descendants.extend(children(pid));
    }
    assert!(!descendants.is_empty());
    execution
        .stop
        .send_replace(Some(CommandStopCause::Cancellation));
    let facts = tokio::time::timeout(COMMAND_LIMIT, execution.finished)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        facts.closure,
        Some(CommandCleanupReceipt::LinuxCgroupEmpty { scope })
    );
    assert_eq!(
        facts.physical_stop.unwrap().cause,
        CommandStopCause::Cancellation
    );
    assert!(descendants.iter().all(|pid| stopped(*pid)));
}

#[tokio::test]
async fn hard_link_aliases_in_workspace_and_artifacts_fail_before_execution() {
    for (source, destination) in [
        ("workspace/readonly", "workspace/src/alias"),
        ("external", "workspace/src/alias"),
        ("external", "artifacts/worker/alias"),
    ] {
        let root = tempfile::tempdir().unwrap();
        roots(root.path());
        std::fs::write(root.path().join("external"), "external-original").unwrap();
        std::fs::hard_link(root.path().join(source), root.path().join(destination)).unwrap();
        rejected(
            "/usr/bin/bwrap",
            Launch::new(
                root.path().join("workspace"),
                root.path().join("artifacts"),
                paths(),
                command(
                    "echo escaped > src/alias; echo escaped > /artifacts/alias; echo ran > src/ran",
                ),
            )
            .unwrap(),
        )
        .await;
        assert!(!root.path().join("workspace/src/ran").exists());
        assert_eq!(
            std::fs::read_to_string(root.path().join("workspace/readonly")).unwrap(),
            "original"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("external")).unwrap(),
            "external-original"
        );
    }
}

#[tokio::test]
async fn running_worker_cannot_introduce_a_new_hard_link_alias() {
    let root = tempfile::tempdir().unwrap();
    roots(root.path());
    let output = run(Launch::new(
        root.path().join("workspace"), root.path().join("artifacts"), paths(),
        command("set -eu; echo private > src/private; if ln src/private src/alias 2>/dev/null; then exit 21; fi; if ln readonly src/escape 2>/dev/null; then exit 22; fi; echo finished > src/ran"),
    ).unwrap()).await;
    assert!(
        output.payload == Some(CommandPayloadExit::Code { code: 0 }),
        "{}",
        String::from_utf8_lossy(&output.stderr.captured)
    );
    assert!(!root.path().join("workspace/src/alias").exists());
    assert!(!root.path().join("workspace/src/escape").exists());
    assert!(root.path().join("workspace/src/ran").exists());
}

#[tokio::test]
async fn exact_file_tools_create_replace_move_remove_without_writable_siblings() {
    use ironloom_workers::files::Files;
    use ironloom_worktrees::files::FileAction;
    let root = tempfile::tempdir().unwrap();
    roots(root.path());
    let mut grant = (*paths()).clone();
    grant.write_directories.clear();
    grant.write_files = vec!["src/new".into(), "src/moved".into()];
    let grant = WorkerPaths::new(grant).unwrap();
    let files = Files::open(&root.path().join("workspace")).unwrap();
    let apply = |action: FileAction| files.apply(&action.scope(&grant).unwrap());
    // Neither an absent file nor a file-level grant expands the shell's writable mounts.
    let output=run(Launch::new(root.path().join("workspace"),root.path().join("artifacts"),grant.clone(),command("if echo denied > src/new 2>/dev/null; then exit 31; fi; if echo denied > src/sibling 2>/dev/null; then exit 32; fi")).unwrap()).await;
    assert!(
        output.payload == Some(CommandPayloadExit::Code { code: 0 }),
        "{}",
        String::from_utf8_lossy(&output.stderr.captured)
    );
    apply(FileAction::Write {
        path: "src/new".into(),
        contents: b"created".to_vec(),
    })
    .unwrap();
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    std::fs::set_permissions(
        root.path().join("workspace/src/new"),
        std::fs::Permissions::from_mode(0o751),
    )
    .unwrap();
    // A replacement never truncates an external inode even when the granted name is an alias.
    std::fs::hard_link(
        root.path().join("workspace/src/new"),
        root.path().join("outside-alias"),
    )
    .unwrap();
    apply(FileAction::Write {
        path: "src/new".into(),
        contents: b"edited".to_vec(),
    })
    .unwrap();
    assert_eq!(
        std::fs::read(root.path().join("outside-alias")).unwrap(),
        b"created"
    );
    assert_eq!(
        std::fs::metadata(root.path().join("workspace/src/new"))
            .unwrap()
            .mode()
            & 0o777,
        0o751
    );
    apply(FileAction::Write {
        path: "src/moved".into(),
        contents: b"old destination".to_vec(),
    })
    .unwrap();
    apply(FileAction::Move {
        from: "src/new".into(),
        to: "src/moved".into(),
    })
    .unwrap();
    assert!(!root.path().join("workspace/src/new").exists());
    assert_eq!(
        std::fs::read(root.path().join("workspace/src/moved")).unwrap(),
        b"edited"
    );
    apply(FileAction::Remove {
        path: "src/moved".into(),
    })
    .unwrap();
    assert!(!root.path().join("workspace/src/moved").exists());
    assert!(!root.path().join("workspace/src/sibling").exists());
    assert_eq!(
        std::fs::read(root.path().join("workspace/readonly")).unwrap(),
        b"original"
    );
    std::os::unix::fs::symlink(
        root.path().join("outside-alias"),
        root.path().join("workspace/src/new"),
    )
    .unwrap();
    assert!(
        apply(FileAction::Write {
            path: "src/new".into(),
            contents: b"escape".to_vec()
        })
        .is_err()
    );
    assert_eq!(
        std::fs::read(root.path().join("outside-alias")).unwrap(),
        b"created"
    );
}

#[tokio::test]
async fn staged_command_is_blocked_until_its_once_only_release() {
    let root = tempfile::tempdir().unwrap();
    roots(root.path());
    let marker = root.path().join("workspace/src/released");
    let launch = Launch::new(
        root.path().join("workspace"),
        root.path().join("artifacts"),
        paths(),
        command("printf released > src/released"),
    )
    .unwrap();
    let (mut execution, _, chunks, scope) = staged(launch).await;
    drop(chunks);
    assert!(
        !marker.exists(),
        "actual staging must leave the original payload blocked"
    );
    assert!(execution.release.release().await.unwrap());
    assert!(
        execution.release.release().await.is_err(),
        "a lost or consumed release never permits resending"
    );
    let facts = tokio::time::timeout(COMMAND_LIMIT, execution.finished)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(facts.payload, Some(CommandPayloadExit::Code { code: 0 }));
    assert_eq!(
        facts.closure,
        Some(CommandCleanupReceipt::LinuxCgroupEmpty { scope })
    );
    assert_eq!(std::fs::read(marker).unwrap(), b"released");
}
#[tokio::test]
async fn stop_before_release_prevents_the_original_payload_effect() {
    let root = tempfile::tempdir().unwrap();
    roots(root.path());
    let marker = root.path().join("workspace/src/stopped");
    let launch = Launch::new(
        root.path().join("workspace"),
        root.path().join("artifacts"),
        paths(),
        command("printf escaped > src/stopped"),
    )
    .unwrap();
    let (mut execution, _, chunks, scope) = staged(launch).await;
    drop(chunks);
    execution
        .stop
        .send_replace(Some(CommandStopCause::Cancellation));
    assert!(!execution.release.release().await.unwrap());
    let facts = tokio::time::timeout(COMMAND_LIMIT, execution.finished)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        facts.closure,
        Some(CommandCleanupReceipt::LinuxCgroupEmpty { scope })
    );
    assert!(
        facts.payload.is_none(),
        "blocked payload must never have been spawned"
    );
    assert_eq!(
        facts.physical_stop.unwrap().cause,
        CommandStopCause::Cancellation
    );
    assert!(!marker.exists());
}
