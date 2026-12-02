#![cfg(target_os = "macos")]
//! Physical native command controls through the shipped runtime helper entrypoints.
use ironloom_core::CommandCleanupReceipt;
use ironloom_workers::{output, process};
use std::{fs, os::unix::process::ExitStatusExt, time::Duration};
use tokio::sync::watch;

#[path = "macos_commands/fixture.rs"]
mod fixture;
use fixture::{Fixture, LIFETIME};

#[tokio::test]
async fn ordinary_shell_forks_settle_actual_status_and_artifacts_through_original_anchor() {
    let fixture = Fixture::new();
    let marker = fixture.workspace.join("source/result");
    let artifact = fixture.artifacts.join("role/output");
    let (mut pending, root, payload) = fixture.stage(vec!["/bin/sh".into(), "-c".into(), "(printf child > source/result) & wait; printf artifact > \"$1\"; printf 'ordinary output'; exit 7".into(), "fixture".into(), artifact.to_str().unwrap().into()]).await;
    assert!(
        !marker.exists(),
        "payload must remain blocked until release"
    );
    pending.release().await.unwrap();
    let observation = pending.take_observation(&payload).unwrap();
    let (_cancel, receiver) = watch::channel(false);
    let (sink, _display) = output::channel();
    let result = tokio::time::timeout(
        LIFETIME,
        output::monitor(
            pending.into_child(),
            root,
            observation,
            LIFETIME,
            receiver,
            sink,
        ),
    )
    .await
    .expect("monitor deadline")
    .expect("observed original settlement");
    assert_eq!(result.status.code(), Some(7));
    assert_eq!(result.cleanup, CommandCleanupReceipt::MacBestEffortObserved);
    assert_eq!(result.stdout.text, "ordinary output");
    assert!(!result.timed_out && !result.cancelled);
    assert_eq!(fs::read_to_string(marker).unwrap(), "child");
    assert_eq!(fs::read_to_string(artifact).unwrap(), "artifact");
}

#[tokio::test]
async fn cancellation_timeout_and_lost_awaiter_join_the_same_original_commands() {
    for mode in ["cancel", "timeout", "lost-awaiter", "blocked"] {
        let fixture = Fixture::new();
        let (mut pending, root, payload) = fixture
            .stage(vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf ready; /bin/sleep 30".into(),
            ])
            .await;
        if mode != "blocked" {
            pending.release().await.unwrap();
        }
        let observation = pending.take_observation(&payload).unwrap();
        let (cancel, receiver) = watch::channel(mode == "blocked");
        let (sink, mut display) = output::channel();
        let lifetime = if mode == "timeout" {
            Duration::from_millis(100)
        } else {
            LIFETIME
        };
        let task = tokio::spawn(output::monitor(
            pending.into_child(),
            root.clone(),
            observation,
            lifetime,
            receiver,
            sink,
        ));
        if mode != "blocked" {
            let first = tokio::time::timeout(LIFETIME, display.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(!first.stderr, "{}", first.text);
            assert_eq!(first.text, "ready");
        }
        if mode == "lost-awaiter" {
            task.abort();
            assert!(matches!(task.await, Err(error) if error.is_cancelled()));
            cancel.send(true).unwrap();
            tokio::time::timeout(LIFETIME, async { while display.recv().await.is_some() {} })
                .await
                .expect("original drains joined after caller loss");
        } else {
            if mode == "cancel" {
                cancel.send(true).unwrap();
            }
            let result = tokio::time::timeout(LIFETIME, task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(result.cleanup, CommandCleanupReceipt::MacBestEffortObserved);
            assert_eq!(result.timed_out, mode == "timeout");
            assert_eq!(result.cancelled, mode != "timeout");
            assert!(!result.status.success());
        }
        assert!(
            process::identity(root.pid).is_err(),
            "same original anchor must be reaped"
        );
        assert!(
            process::identity(payload.pid).is_err(),
            "same original payload must be gone"
        );
    }
}

#[tokio::test]
async fn payload_output_cannot_forge_trusted_completion() {
    let fixture = Fixture::new();
    const MAX_FIXTURE_FD: u32 = 4096;
    let script = r#"my $n=sysread(STDIN,my $data,1); defined($n) && $n==0 or exit 98;
for my $fd (3..$ARGV[0]) { if(open(my $f,"<&=$fd")) {print "inherited descriptor $fd";exit 99;} }
print "{\"status\":0}\n";exit 9;"#;
    let (mut pending, root, payload) = fixture
        .stage(vec![
            "/usr/bin/perl".into(),
            "-e".into(),
            script.into(),
            MAX_FIXTURE_FD.to_string(),
        ])
        .await;
    pending.release().await.unwrap();
    let observation = pending.take_observation(&payload).unwrap();
    let (_cancel, receiver) = watch::channel(false);
    let (sink, _display) = output::channel();
    let result = output::monitor(
        pending.into_child(),
        root,
        observation,
        LIFETIME,
        receiver,
        sink,
    )
    .await
    .unwrap();
    assert_eq!(result.status.code(), Some(9));
    assert_eq!(result.stdout.text, "{\"status\":0}\n");
    assert_eq!(result.cleanup, CommandCleanupReceipt::MacBestEffortObserved);
}

#[tokio::test]
async fn payload_exit_at_cancel_boundary_never_signals_an_unrelated_child() {
    let mut unrelated = tokio::process::Command::new("/bin/sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let unrelated_identity = process::identity(unrelated.id().unwrap()).unwrap();
    for _ in 0..4 {
        let fixture = Fixture::new();
        let (mut pending, root, payload) = fixture
            .stage(vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf ready; exit 23".into(),
            ])
            .await;
        pending.release().await.unwrap();
        let observation = pending.take_observation(&payload).unwrap();
        let (cancel, receiver) = watch::channel(false);
        let (sink, mut display) = output::channel();
        let task = tokio::spawn(output::monitor(
            pending.into_child(),
            root,
            observation,
            LIFETIME,
            receiver,
            sink,
        ));
        let first = tokio::time::timeout(LIFETIME, display.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.text, "ready");
        // The payload may have exited already. Only its owning helper can serialize
        // a stop with reap, and normal completion must not trigger a raw PID signal.
        let _ = cancel.send(true);
        let result = tokio::time::timeout(LIFETIME, task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(result.cleanup, CommandCleanupReceipt::MacBestEffortObserved);
        assert!(
            result.status.code() == Some(23) || result.status.signal() == Some(nix::libc::SIGKILL)
        );
        assert!(unrelated.try_wait().unwrap().is_none());
        assert_eq!(
            process::identity(unrelated_identity.pid).unwrap(),
            unrelated_identity
        );
    }
    unrelated.kill().await.unwrap();
    assert!(!unrelated.wait().await.unwrap().success());
}

#[tokio::test]
async fn lost_private_owner_channel_stops_the_same_original_payload() {
    use tokio::io::AsyncReadExt;
    let fixture = Fixture::new();
    let (mut pending, root, payload) = fixture
        .stage(vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf ready; /bin/sleep 30".into(),
        ])
        .await;
    pending.release().await.unwrap();
    let mut ready = [0; 5];
    tokio::time::timeout(
        LIFETIME,
        pending
            .child()
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut ready),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(&ready, b"ready");
    // Consuming pending without transferring the observation closes only the original
    // private owner channel. The helper must request cleanup rather than keep running.
    let mut child = pending.into_child();
    let status = tokio::time::timeout(LIFETIME, child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(!status.success());
    assert!(process::identity(root.pid).is_err());
    assert!(process::identity(payload.pid).is_err());
}

#[tokio::test]
async fn ordinary_make_build_keeps_real_tool_forks_and_artifacts_usable() {
    let fixture = Fixture::new();
    fs::write(fixture.workspace.join("source/input"), "native build\n").unwrap();
    fs::write(
        fixture.workspace.join("source/Makefile"),
        "all:\n\t/bin/cat source/input | /usr/bin/tr a-z A-Z > source/output\n",
    )
    .unwrap();
    let (mut pending, root, payload) = fixture
        .stage(vec![
            "/usr/bin/make".into(),
            "-f".into(),
            "source/Makefile".into(),
        ])
        .await;
    pending.release().await.unwrap();
    let observation = pending.take_observation(&payload).unwrap();
    let (_cancel, receiver) = watch::channel(false);
    let (sink, _display) = output::channel();
    let result = tokio::time::timeout(
        LIFETIME,
        output::monitor(
            pending.into_child(),
            root,
            observation,
            LIFETIME,
            receiver,
            sink,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(result.status.success(), "{}", result.stderr.text);
    assert_eq!(result.cleanup, CommandCleanupReceipt::MacBestEffortObserved);
    assert_eq!(
        fs::read_to_string(fixture.workspace.join("source/output")).unwrap(),
        "NATIVE BUILD\n"
    );
}

#[tokio::test]
async fn stalled_display_does_not_block_owned_bounded_output_or_cleanup() {
    const OUTPUT_BYTES: u64 = 128 * 1024;
    const CAPTURE_BYTES: usize = 64 * 1024;
    let fixture = Fixture::new();
    let (mut pending, root, payload) = fixture
        .stage(vec![
            "/usr/bin/perl".into(),
            "-e".into(),
            "print 'x' x $ARGV[0]; print STDERR 'e' x $ARGV[0]; exit 0".into(),
            OUTPUT_BYTES.to_string(),
        ])
        .await;
    pending.release().await.unwrap();
    let observation = pending.take_observation(&payload).unwrap();
    let (_cancel, receiver) = watch::channel(false);
    let (sink, _stalled_display) = output::channel();
    let result = tokio::time::timeout(
        LIFETIME,
        output::monitor(
            pending.into_child(),
            root,
            observation,
            LIFETIME,
            receiver,
            sink,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(result.status.success());
    assert_eq!(result.cleanup, CommandCleanupReceipt::MacBestEffortObserved);
    assert_eq!(result.stdout.bytes, OUTPUT_BYTES);
    assert_eq!(result.stderr.bytes, OUTPUT_BYTES);
    assert_eq!(result.stdout.text.len(), CAPTURE_BYTES);
    assert_eq!(result.stderr.text.len(), CAPTURE_BYTES);
    assert!(result.stdout.truncated && result.stderr.truncated);
}
