#![cfg(target_os = "macos")]
//! Deliberately surviving processes affect the finite system view. Keep adversarial
//! fixtures in a separate binary from tests requiring an undisturbed observational receipt.
use ironloom_workers::{output, process};
use nix::sys::{
    event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue},
    time::TimeSpec,
};
use std::{fs, io::Write, os::unix::fs::OpenOptionsExt, time::Duration};
use tokio::sync::watch;
#[path = "macos_commands/fixture.rs"]
mod fixture;
use fixture::{Fixture, LIFETIME};

#[tokio::test]
async fn actual_setsid_survivor_keeps_cleanup_uncertain_and_inherited_writes_confined() {
    let paired_fixture = Fixture::new();
    // Capture the other original's baseline BEFORE the new orphan exists.
    let (mut paired, paired_root, paired_payload) = paired_fixture
        .stage(vec!["/bin/sh".into(), "-c".into(), "printf paired".into()])
        .await;
    let fixture = Fixture::new();
    let gate = fixture.artifacts.join("role/detached-gate");
    let marker = fixture.artifacts.join("role/after-root-cleanup");
    let outside = fixture._root.path().join("outside");
    // This is an ordinary system interpreter, not a second trusted helper. Its child
    // stays alive through the production reconciliation, then finishes through a gate.
    // The one-shot alarm bounds every failure path; the test never signals a host PID.
    let script = r#"use POSIX qw(setsid mkfifo); pipe(my $r,my $w) or die; my $pid=fork(); defined($pid) or die;
if (!$pid) { close $r; alarm 15; setsid() == $$ or die; mkfifo($ARGV[0],0600)==0 or die;
 print $w "$$\n"; close $w; close STDOUT; close STDERR; open(my $g,'<',$ARGV[0]) or die; <$g>;
 open(my $f,'>',$ARGV[1]) or die; if(open(my $bad,'>',$ARGV[2])){print $bad 'breach'; print $f 'breach'}else{print $f 'outside denied'}; exit 0; }
close $w; my $line=<$r>; print $line; exit 0;"#;
    let (mut pending, root, payload) = fixture
        .stage(vec![
            "/usr/bin/perl".into(),
            "-e".into(),
            script.into(),
            gate.to_str().unwrap().into(),
            marker.to_str().unwrap().into(),
            outside.to_str().unwrap().into(),
        ])
        .await;
    pending.release().await.unwrap();
    let observation = pending.take_observation(&payload).unwrap();
    let (_cancel, receiver) = watch::channel(false);
    let (sink, mut display) = output::channel();
    let task = tokio::spawn(output::monitor(
        pending.into_child(),
        root.clone(),
        observation,
        LIFETIME,
        receiver,
        sink,
    ));
    let first = tokio::time::timeout(LIFETIME, display.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!first.stderr, "{}", first.text);
    let detached: u32 = first.text.trim().parse().unwrap();
    let original = process::identity(detached).unwrap();
    let pid = nix::unistd::Pid::from_raw(i32::try_from(detached).unwrap());
    assert_eq!(nix::unistd::getpgid(Some(pid)).unwrap(), pid);
    assert_eq!(nix::unistd::getsid(Some(pid)).unwrap(), pid);
    let exit = fixture_exit(&original);
    let result = tokio::time::timeout(LIFETIME, task).await.unwrap().unwrap();
    assert_eq!(process::identity(detached).unwrap(), original);
    paired.release().await.unwrap();
    let paired_observation = paired.take_observation(&paired_payload).unwrap();
    let (_paired_cancel, paired_cancel) = watch::channel(false);
    let (paired_sink, mut paired_output) = output::channel();
    let paired_result = output::monitor(
        paired.into_child(),
        paired_root.clone(),
        paired_observation,
        LIFETIME,
        paired_cancel,
        paired_sink,
    )
    .await;
    assert_eq!(paired_output.recv().await.unwrap().text, "paired");
    // Release only after actual production cleanup/reconciliation has returned. Existing
    // rights still constrain the detached child; uncertainty must retain/quarantine paths.
    let mut release = fs::OpenOptions::new()
        .write(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(&gate)
        .unwrap();
    release.write_all(b"finish\n").unwrap();
    drop(release);
    join_fixture_exit(exit).await;
    assert!(
        paired_result.is_err(),
        "a NEW unattributed live orphan also makes the overlapping original uncertain"
    );
    assert!(process::identity(paired_root.pid).is_err());
    assert!(
        result.is_err(),
        "observed detached survivor cannot produce a cleanup receipt"
    );
    assert_eq!(fs::read_to_string(marker).unwrap(), "outside denied");
    assert!(!outside.exists());
    assert!(process::identity(root.pid).is_err());
}

fn fixture_exit(original: &process::Identity) -> (Kqueue, KEvent) {
    assert_eq!(process::identity(original.pid).unwrap(), *original);
    let queue = Kqueue::new().unwrap();
    nix::fcntl::fcntl(
        &queue,
        nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC),
    )
    .unwrap();
    let event = KEvent::new(
        original.pid as _,
        EventFilter::EVFILT_PROC,
        EvFlags::EV_ADD | EvFlags::EV_RECEIPT,
        FilterFlag::NOTE_EXIT,
        0,
        0,
    );
    let mut receipt = [event];
    assert_eq!(
        queue
            .kevent(
                &[event],
                &mut receipt,
                Some(*TimeSpec::from_duration(Duration::ZERO).as_ref())
            )
            .unwrap(),
        1
    );
    assert!(receipt[0].flags().contains(EvFlags::EV_ERROR));
    assert_eq!(receipt[0].data(), 0);
    assert_eq!(process::identity(original.pid).unwrap(), *original);
    (queue, event)
}
async fn join_fixture_exit((queue, event): (Kqueue, KEvent)) {
    tokio::task::spawn_blocking(move || {
        let mut events = [event];
        assert_eq!(
            queue
                .kevent(
                    &[],
                    &mut events,
                    Some(*TimeSpec::from_duration(LIFETIME).as_ref())
                )
                .unwrap(),
            1
        );
        assert!(events[0].fflags().contains(FilterFlag::NOTE_EXIT));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn abrupt_anchor_death_never_turns_surviving_payload_into_a_cleanup_receipt() {
    use tokio::io::AsyncReadExt;
    let fixture = Fixture::new();
    let gate = fixture.artifacts.join("role/crash-gate");
    let marker = fixture.artifacts.join("role/after-anchor-death");
    let script = r#"use POSIX qw(mkfifo); $|=1; alarm 15; mkfifo($ARGV[0],0600)==0 or die; print 'ready'; open(my $g,'<',$ARGV[0]) or die; <$g>; open(my $f,'>',$ARGV[1]) or die; print $f 'survived'; exit 0;"#;
    let (mut pending, root, payload) = fixture
        .stage(vec![
            "/usr/bin/perl".into(),
            "-e".into(),
            script.into(),
            gate.to_str().unwrap().into(),
            marker.to_str().unwrap().into(),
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
    let exit = fixture_exit(&payload);
    let observation = pending.take_observation(&payload).unwrap();
    // Actual owned anchor death and reap, not a forged persisted process identifier.
    pending.child().kill().await.unwrap();
    assert!(process::identity(root.pid).is_err());
    assert_eq!(process::identity(payload.pid).unwrap(), payload);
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
    .await;
    let mut release = fs::OpenOptions::new()
        .write(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(gate)
        .unwrap();
    release.write_all(b"finish\n").unwrap();
    drop(release);
    join_fixture_exit(exit).await;
    assert!(
        result.is_err(),
        "loss of original ownership cannot settle cleanup"
    );
    assert_eq!(fs::read_to_string(marker).unwrap(), "survived");
}
