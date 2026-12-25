#![cfg(target_os = "linux")]
use ironloom_core::{AssignmentId, WorkerId};
use ironloom_workers::{
    process,
    sandbox::{Launch, Runner},
};
use ironloom_worktrees::factory::{WorkerPaths, WorkerPathsData};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
const FIXTURE_STOP_GRACE: std::time::Duration = std::time::Duration::from_millis(20);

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

/// Writes a program through another process, which has ended before this returns. If this process
/// held the file open for writing, a test starting a child at that moment would hand the open file
/// to it, and Linux refuses to run a file that is open for writing ("Text file busy").
fn write_program(path: &std::path::Path, text: &str) {
    let source = path.with_extension("source");
    std::fs::write(&source, text).unwrap();
    let status = std::process::Command::new("/usr/bin/install")
        .args(["-m", "700"])
        .args([&source, path])
        .status()
        .unwrap();
    assert!(status.success());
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
    write_program(
        &helper,
        &format!(
            r#"#!/usr/bin/python3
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
            env_key = serde_json::to_string(RELEASE_ARGS_ENV).unwrap(),
            args = serde_json::to_string(&serde_json::to_string(&args).unwrap()).unwrap(),
            executable =
                serde_json::to_string(std::env::current_exe().unwrap().to_str().unwrap()).unwrap(),
        ),
    );
    helper
}

// This is the existing engine-style release guard fixture, not a command namespace or receipt.
async fn staged_guard(
    root: &std::path::Path,
    marker: &std::path::Path,
) -> (
    tokio::process::Child,
    tokio::process::ChildStdin,
    process::Identity,
) {
    let mut child = tokio::process::Command::new(faithful_helper(root, marker))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let original = process::identity(child.id().unwrap()).unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"{}\n").await.unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .await
        .unwrap();
    let pid = serde_json::from_str::<serde_json::Value>(&line).unwrap()["child-pid"]
        .as_u64()
        .unwrap();
    let payload = process::child_identity(u32::try_from(pid).unwrap(), &original).unwrap();
    assert_ne!(payload.pid, original.pid);
    assert!(!marker.exists(), "the original guard must remain blocked");
    (child, input, original)
}
#[tokio::test]
async fn original_release_guard_remains_blocked_until_explicit_release() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("released");
    let (child, mut input, original) = staged_guard(root.path(), &marker).await;
    assert!(!marker.exists());
    input.write_all(b"r").await.unwrap();
    drop(input);
    let result = tokio::time::timeout(STOP_TIMEOUT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(result.status.success());
    process::verify_gone(&original).unwrap();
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
        write_program(
            &helper,
            &format!(
                "#!/usr/bin/python3\nimport sys\nsys.stdin.buffer.readline()\nsys.stdout.write({})\nsys.stdout.flush()\n",
                serde_json::to_string(&report).unwrap()
            ),
        );
        let delegated = std::env::var_os("IRONLOOM_COMMAND_CGROUP_ROOT")
            .expect("physical scope controls require a delegated cgroup-v2 root");
        let runner = Runner::new(helper, "/usr/bin/bwrap".into(), delegated.into()).unwrap();
        let operation = ironloom_core::ActorId::new(uuid::Uuid::new_v4().to_string()).unwrap();
        let scope = runner.create_scope(&operation).unwrap();
        let scope_identity = scope.identity().clone();
        let mut pending = runner
            .prepare(launch(root.path()), FIXTURE_STOP_GRACE, scope)
            .await
            .unwrap();
        let original = process::identity(pending.child().id().unwrap()).unwrap();
        assert!(pending.stage(&original).await.is_err());
        assert!(pending.take_namespace_exit(&original).is_err());
        let mut execution = pending.abort(
            Some(original),
            ironloom_core::CommandStopCause::ControlFailure,
        );
        assert!(execution.release.release().await.is_err());
        tokio::time::timeout(
            STOP_TIMEOUT,
            execution.facts.wait_for(|facts| {
                facts.stdout.state != ironloom_core::CommandStreamState::Pending
                    && facts.stderr.state != ironloom_core::CommandStreamState::Pending
            }),
        )
        .await
        .unwrap()
        .unwrap();
        let facts = tokio::time::timeout(STOP_TIMEOUT, execution.finished)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            facts.closure,
            Some(ironloom_core::CommandCleanupReceipt::LinuxCgroupEmpty {
                scope: scope_identity
            })
        );
        assert!(
            facts.payload.is_none(),
            "helper status is not a payload result"
        );
    }
}

#[tokio::test]
async fn original_release_guard_rejects_service_writer_eof() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("released");
    let (child, input, original) = staged_guard(root.path(), &marker).await;
    // The faithful outer gate proceeds on EOF; the actual production guard must reject it.
    drop(input);
    let output = tokio::time::timeout(STOP_TIMEOUT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!output.status.success());
    process::verify_gone(&original).unwrap();
    assert!(
        !marker.exists(),
        "EOF must never execute the original payload"
    );
}
