//! Scripted Linux process ownership and output-EOF regressions, without sandbox qualification.
#![cfg(target_os = "linux")]

use ironloom_workers::{output, process};
use nix::unistd::{Pid, getpgid};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{process::Command, sync::watch};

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
async fn exited_leader_with_descendant_held_output_is_uncertain_until_eof() {
    let directory = tempfile::tempdir().unwrap();
    let ready = directory.path().join("ready");
    let released = directory.path().join("released");
    // fd 3 retains the explicitly supplied input pipe despite background-shell stdin rules.
    // Closing our writer releases the descendant even if the test unwinds.
    let script = r#"exec 3<&0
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

    let (sink, _viewer) = output::channel();
    let (_control, cancel) = watch::channel(false);
    let result = tokio::time::timeout(
        FIXTURE_TIMEOUT,
        output::monitor(child, original, FIXTURE_TIMEOUT, cancel, sink),
    )
    .await;
    let held_until_release = !released.exists();
    drop(release);
    wait_for_file(&released).await;

    assert!(
        held_until_release,
        "the descendant must remain blocked during monitoring"
    );
    assert!(
        result
            .expect("output monitoring must return bounded uncertainty")
            .is_err(),
        "leader success without descendant pipe EOF must not become a quiescent outcome"
    );
}
