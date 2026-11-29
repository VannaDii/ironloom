#![cfg(target_os = "linux")]
use ironloom_core::{AssignmentId, WorkerId};
use ironloom_workers::{
    process,
    sandbox::{Launch, Runner},
};
use ironloom_worktrees::factory::{WorkerPaths, WorkerPathsData};
use std::os::unix::fs::PermissionsExt;

fn launch(root: &std::path::Path) -> Launch {
    Launch::new(
        root.into(),
        root.into(),
        WorkerPaths::new(WorkerPathsData {
            assignment_id: AssignmentId::new("assignment").unwrap(),
            worker_id: WorkerId::new("worker").unwrap(),
            write_files: vec![],
            write_directories: vec![],
            artifact_area: "role".into(),
        })
        .unwrap(),
        vec!["/bin/true".into()],
    )
    .unwrap()
}
const RELEASE_ARGS_ENV: &str = "IRONLOOM_TEST_RELEASE_GUARD_ARGS";
const STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

// Explicit subprocess entry: exercise the production guard without a runtime binary or namespaces.
#[test]
#[ignore = "subprocess fixture entry, selected only with explicit guard arguments"]
fn production_release_guard_subprocess() {
    let args = std::env::var(RELEASE_ARGS_ENV).expect("explicit fixture arguments are required");
    let args: Vec<String> = serde_json::from_str(&args).unwrap();
    if ironloom_workers::sandbox::release_main(args).is_err() {
        std::process::exit(1);
    }
    unreachable!("successful release replaces the test subprocess");
}

fn faithful_helper(root: &std::path::Path, marker: &std::path::Path) -> std::path::PathBuf {
    let helper = root.join("fixture-helper");
    let args = vec![
        "/bin/sh",
        "-c",
        "printf released > \"$1\"",
        "fixture",
        marker.to_str().unwrap(),
    ];
    // The outer gate faithfully accepts a byte OR EOF, like bubblewrap. Only the real
    // production release guard may decide whether the original command can execute.
    std::fs::write(&helper, format!(r#"#!/usr/bin/python3
import json,os,sys
json.loads(sys.stdin.buffer.readline())
gate_read,gate_write=os.pipe()
release_read,release_write=os.pipe()
pid=os.fork()
if pid==0:
    os.close(gate_write)
    os.close(release_write)
    os.read(gate_read,1)
    os.close(gate_read)
    os.dup2(release_read,0)
    os.close(release_read)
    env=os.environ.copy()
    env[{env_key}]=json.dumps([str(os.getppid())]+json.loads({args}))
    os.execve({executable},[{executable},'--exact','production_release_guard_subprocess','--ignored','--nocapture'],env)
os.close(gate_read)
os.close(release_read)
print(json.dumps({{'child-pid':pid}}),flush=True)
release=sys.stdin.buffer.read(1)
if release:
    os.write(release_write,release)
    os.write(gate_write,release)
os.close(release_write)
os.close(gate_write)
_,status=os.waitpid(pid,0)
os._exit(os.waitstatus_to_exitcode(status) if os.WIFEXITED(status) else 1)
"#,
        env_key=serde_json::to_string(RELEASE_ARGS_ENV).unwrap(),
        args=serde_json::to_string(&serde_json::to_string(&args).unwrap()).unwrap(),
        executable=serde_json::to_string(std::env::current_exe().unwrap().to_str().unwrap()).unwrap(),
    )).unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    helper
}

#[tokio::test]
async fn original_helper_cannot_execute_before_both_durable_identity_releases() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("released");
    let helper = faithful_helper(root.path(), &marker);
    let runner = Runner::new(helper, "/usr/bin/bwrap".into()).unwrap();
    let mut pending = runner.prepare(launch(root.path())).await.unwrap();
    let identity = process::identity(pending.child().id().unwrap()).unwrap();
    assert!(!marker.exists());
    assert!(pending.take_namespace_exit(&identity).is_err());
    assert!(
        pending.release().await.is_err(),
        "payload cannot bypass namespace capture"
    );
    let namespace = pending.stage(&identity).await.unwrap();
    assert_ne!(namespace.pid, identity.pid);
    assert_eq!(
        process::child_identity(namespace.pid, &identity).unwrap(),
        namespace
    );
    assert!(
        !marker.exists(),
        "namespace capture must leave the payload blocked"
    );
    assert!(pending.stage(&identity).await.is_err());
    pending.release().await.unwrap();
    assert!(pending.release().await.is_err());
    assert!(pending.take_namespace_exit(&identity).is_err());
    let observation = pending.take_namespace_exit(&namespace).unwrap();
    assert!(pending.take_namespace_exit(&namespace).is_err());
    let mut child = pending.into_child();
    assert!(child.wait().await.unwrap().success());
    observation.wait_gone(STOP_TIMEOUT).await.unwrap();
    assert_eq!(std::fs::read(marker).unwrap(), b"released");
}
#[tokio::test]
async fn missing_malformed_or_unbounded_namespace_report_cannot_release_payload() {
    let root = tempfile::tempdir().unwrap();
    for (index, report) in [
        "{}\n".to_string(),
        "{\"child-pid\":\"other\"}\n".into(),
        "{\"child-pid\":0}\n".into(),
        "not-json\n".into(),
        "x".repeat(4097),
    ]
    .into_iter()
    .enumerate()
    {
        let helper = root.path().join(format!("invalid-helper-{index}"));
        std::fs::write(&helper,format!("#!/usr/bin/python3\nimport sys\nsys.stdin.buffer.readline()\nsys.stdout.write({})\nsys.stdout.flush()\n",serde_json::to_string(&report).unwrap())).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let runner = Runner::new(helper, "/usr/bin/bwrap".into()).unwrap();
        let mut pending = runner.prepare(launch(root.path())).await.unwrap();
        let original = process::identity(pending.child().id().unwrap()).unwrap();
        assert!(pending.stage(&original).await.is_err());
        assert!(pending.release().await.is_err());
        let _ = pending.child().wait().await.unwrap();
    }
}

#[tokio::test]
async fn staged_namespace_cannot_execute_when_service_release_writer_closes() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("released");
    let helper = faithful_helper(root.path(), &marker);
    let runner = Runner::new(helper, "/usr/bin/bwrap".into()).unwrap();
    let mut pending = runner.prepare(launch(root.path())).await.unwrap();
    let original = process::identity(pending.child().id().unwrap()).unwrap();
    let namespace = pending.stage(&original).await.unwrap();
    assert_eq!(
        process::child_identity(namespace.pid, &original).unwrap(),
        namespace
    );
    assert!(!marker.exists(), "staging must leave the command blocked");
    // Simulate the service losing its release writer after identity persistence but
    // before final admission. The faithful outer gate proceeds on this EOF.
    drop(pending.child().stdin.take().unwrap());
    let observation = pending.take_namespace_exit(&namespace).unwrap();
    let mut child = pending.into_child();
    let status = tokio::time::timeout(STOP_TIMEOUT, child.wait())
        .await
        .unwrap()
        .unwrap();
    observation.wait_gone(STOP_TIMEOUT).await.unwrap();
    assert!(
        !status.success(),
        "the production guard must reject missing explicit release"
    );
    assert!(
        !marker.exists(),
        "EOF must never execute the original payload"
    );
}
