//! Scripted Linux process ownership and output-EOF regressions, without sandbox qualification.
#![cfg(target_os = "linux")]

use ironloom_workers::process;
use nix::unistd::{Pid, getpgid};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

const FIXTURE_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

async fn wait_for_file(path: &Path) {
    tokio::time::timeout(FIXTURE_TIMEOUT, async {
        while !path.exists() {
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .expect("scripted process did not reach its synchronization point");
}

#[tokio::test]
async fn matching_identity_without_group_leadership_cannot_signal_the_child() {
    // Inherit the test process group: this child is deliberately not a group leader.
    let mut child = Command::new("/bin/sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let original = process::identity(child.id().unwrap()).unwrap();
    assert_ne!(
        getpgid(Some(Pid::from_raw(original.pid as i32)))
            .unwrap()
            .as_raw(),
        original.pid as i32
    );

    let result = process::stop(&mut child, &original).await;
    let still_running = child.try_wait().unwrap().is_none();
    // Cleanup uses the owned Child, never the inherited process group.
    child.kill().await.unwrap();
    assert!(result.is_err(), "a nonleader must not authorize group stop");
    assert!(
        still_running,
        "rejected group stop must leave the child alive"
    );
}

#[tokio::test]
async fn reaped_leader_does_not_close_descendant_held_output() {
    let directory = tempfile::tempdir().unwrap();
    let ready = directory.path().join("ready");
    let released = directory.path().join("released");
    // fd 3 retains the explicitly supplied input pipe despite background-shell stdin rules.
    // Closing our writer releases the descendant even if the test unwinds.
    let script = r#"read -r start
exec 3<&0
/bin/sh -c 'printf ready > "$1"; read -r release <&3; printf released > "$2"' fixture "$1" "$2" &
exit 0"#;
    let mut child = Command::new("/bin/sh")
        .args(["-c", script, "fixture"])
        .arg(&ready)
        .arg(&released)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let original = process::identity(child.id().unwrap()).unwrap();
    let observation = process::observe_exit(&original).unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"\n")
        .await
        .unwrap();
    let release = child.stdin.take().unwrap();
    wait_for_file(&ready).await;
    let status = tokio::time::timeout(FIXTURE_TIMEOUT, child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(
        status.success(),
        "the original leader actually exited successfully"
    );
    assert!(
        !released.exists(),
        "the descendant still holds its output pipes"
    );

    observation.wait_closed().await.unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let mut drained = tokio::spawn(async move {
        let mut stdout = stdout;
        let mut stderr = stderr;
        let mut out = Vec::new();
        let mut err = Vec::new();
        tokio::try_join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err)).unwrap();
        (out, err)
    });
    assert!(
        tokio::time::timeout(POLL_INTERVAL, &mut drained)
            .await
            .is_err(),
        "actual leader reap does not complete descendant-held output"
    );
    let held_until_release = !released.exists();
    drop(release);
    wait_for_file(&released).await;
    let (stdout, stderr) = tokio::time::timeout(FIXTURE_TIMEOUT, drained)
        .await
        .unwrap()
        .unwrap();
    assert!(
        held_until_release,
        "the descendant remained blocked until its owned input closed"
    );
    assert!(stdout.is_empty() && stderr.is_empty());
}

#[tokio::test]
async fn closed_pipes_and_reaped_outer_do_not_release_a_live_original_descendant() {
    let directory = tempfile::tempdir().unwrap();
    let ready = directory.path().join("pid");
    let gate = directory.path().join("outer-exit");
    let released = directory.path().join("released");
    let script = r#"exec 3<&0
/bin/sh -c 'read -r release <&3; printf released > "$1"' fixture "$3" >/dev/null 2>&1 &
printf '%s' "$!" > "$1"
while [ ! -e "$2" ]; do sleep 0.01; done
exit 0"#;
    let mut child = Command::new("/bin/sh")
        .args(["-c", script, "fixture"])
        .args([&ready, &gate, &released])
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let original = process::identity(child.id().unwrap()).unwrap();
    let release = child.stdin.take().unwrap();
    wait_for_file(&ready).await;
    let pid = tokio::time::timeout(FIXTURE_TIMEOUT, async {
        loop {
            if let Ok(pid) = std::fs::read_to_string(&ready).unwrap().parse() {
                break pid;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .expect("the outer helper must publish a complete child PID");
    let namespace = process::child_identity(pid, &original).unwrap();
    let observation = process::observe_exit(&namespace).unwrap();
    for invalid in [0, u32::MAX, original.pid, std::process::id()] {
        assert!(process::child_identity(invalid, &original).is_err());
    }
    std::fs::write(&gate, b"exit").unwrap();
    assert!(child.wait().await.unwrap().success());
    assert_eq!(process::identity(pid).unwrap(), namespace);
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    tokio::try_join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err)).unwrap();
    assert!(
        out.is_empty() && err.is_empty(),
        "both original output pipes reached EOF"
    );

    let mut closed = Box::pin(observation.wait_closed());
    assert!(
        tokio::time::timeout(POLL_INTERVAL, &mut closed)
            .await
            .is_err(),
        "outer exit and pipe EOF cannot close the separately identified live descendant"
    );
    let still_original = process::identity(pid).unwrap() == namespace;
    let still_blocked = !released.exists();
    drop(release);
    wait_for_file(&released).await;
    assert!(
        still_original && still_blocked,
        "the separately identified descendant remained alive after pipe EOF"
    );
    tokio::time::timeout(FIXTURE_TIMEOUT, closed)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn invalid_or_replaced_namespace_observation_never_signals_a_live_process() {
    let mut child = Command::new("/bin/sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let original = process::identity(child.id().unwrap()).unwrap();
    let mut missing = original.clone();
    missing.pid = 0;
    let mut malformed = original.clone();
    malformed.start = ironloom_core::Counter::new(0);
    let mut replacement = original.clone();
    replacement.start = ironloom_core::Counter::new(original.start.get() + 1);
    for observation in [missing, malformed, replacement] {
        assert!(process::observe_exit(&observation).is_err());
        assert!(process::verify_gone(&observation).is_err());
        assert_eq!(process::identity(original.pid).unwrap(), original);
        assert!(child.try_wait().unwrap().is_none());
    }
    let observation = process::observe_exit(&original).unwrap();
    child.kill().await.unwrap();
    observation.wait_gone(FIXTURE_TIMEOUT).await.unwrap();
}

#[tokio::test]
async fn closed_pipes_do_not_complete_identified_surrogate_before_reap() {
    let mut namespace_child = Command::new("/bin/sh")
        .args(["-c", "read -r release"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let release = namespace_child.stdin.take().unwrap();
    let parent = process::identity(std::process::id()).unwrap();
    let namespace = process::child_identity(namespace_child.id().unwrap(), &parent).unwrap();
    let observation = process::observe_exit(&namespace).unwrap();
    let mut outer = Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let original = process::identity(outer.id().unwrap()).unwrap();
    assert!(outer.wait().await.unwrap().success());
    process::verify_gone(&original).unwrap();
    let mut stdout = outer.stdout.take().unwrap();
    let mut stderr = outer.stderr.take().unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    tokio::try_join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err)).unwrap();
    assert!(out.is_empty() && err.is_empty());
    let mut closed = Box::pin(observation.wait_closed());
    assert!(
        tokio::time::timeout(POLL_INTERVAL, &mut closed)
            .await
            .is_err(),
        "closed pipes cannot complete while the identified surrogate lives"
    );
    drop(release);
    namespace_child.wait().await.unwrap();
    tokio::time::timeout(FIXTURE_TIMEOUT, closed)
        .await
        .unwrap()
        .unwrap();
}
