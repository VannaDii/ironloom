#![forbid(unsafe_code)]

use std::process::Command;

#[test]
fn binary_without_serve_prints_runtime_banner() {
    let output = Command::new(env!("CARGO_BIN_EXE_ironloom"))
        .output()
        .expect("runtime binary should execute");

    assert!(
        output.status.success(),
        "runtime banner command should succeed"
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout should be utf-8");
    assert!(
        stdout.contains("ironloom runtime"),
        "runtime banner should identify the binary"
    );
}

#[test]
fn binary_external_probe_requires_repository_slug() {
    let output = Command::new(env!("CARGO_BIN_EXE_ironloom"))
        .arg("external-probe")
        .output()
        .expect("runtime binary should execute");

    assert!(!output.status.success(), "missing repository should fail");
    assert_eq!(Some(2), output.status.code());
    assert!(
        String::from_utf8(output.stderr)
            .expect("stderr should be utf-8")
            .contains("usage: ironloom external-probe <github-owner/repo>"),
        "usage should explain the required repository slug"
    );
}

#[test]
fn binary_external_probe_rejects_missing_runtime_config_before_network_calls() {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ironloom"));
    command.args(["external-probe", "VannaDii/ironloom"]);
    for name in [
        "IRONLOOM_GITHUB_TOKEN",
        "IRONLOOM_SONARCLOUD_TOKEN",
        "IRONLOOM_SONARCLOUD_ORGANIZATION",
        "IRONLOOM_SONARCLOUD_PROJECT_KEY",
    ] {
        command.env_remove(name);
    }
    let output = command.output().expect("runtime binary should execute");

    assert!(
        !output.status.success(),
        "missing runtime config should fail"
    );
    assert_eq!(Some(1), output.status.code());
    assert!(
        String::from_utf8(output.stderr)
            .expect("stderr should be utf-8")
            .contains("failed to resolve runtime config"),
        "error should explain that runtime config is missing"
    );
}

/// The service without any setting of the shell that runs the tests, which could be set up to start
/// a real one. Coverage tells the program where to write its data, so that setting stays.
fn unconfigured_service() -> Command {
    const COVERAGE_FILE: &str = "LLVM_PROFILE_FILE";
    let mut command = Command::new(env!("CARGO_BIN_EXE_ironloom"));
    command.env_clear();
    if let Some(file) = std::env::var_os(COVERAGE_FILE) {
        command.env(COVERAGE_FILE, file);
    }
    command
}

#[test]
fn authenticated_service_and_explicit_initializer_require_selected_database() {
    for operation in ["serve", "initialize"] {
        let directory = tempfile::tempdir().unwrap();
        let output = unconfigured_service()
            .arg(operation)
            .env("IRONLOOM_INSTALLER_TOKEN", "must-not-appear-in-errors")
            .current_dir(directory.path())
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("configuration or dependency unavailable"));
        assert!(!stderr.contains("must-not-appear-in-errors"));
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}

/// The report comes before any configuration is read, so it needs no database.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn serve_first_reports_the_engines_built_into_this_binary() {
    let directory = tempfile::tempdir().unwrap();
    let output = unconfigured_service()
        .arg("serve")
        .current_dir(directory.path())
        .output()
        .unwrap();
    let revision = "21da642fdd2210c30ca4028e1eabdd28e9c602fd";
    let expected = if !cfg!(feature = "embedded-mistral") {
        "this build has no local engine\n".to_owned()
    } else if cfg!(target_os = "macos") {
        format!(
            "local engines built in: mistral.rs {revision} for cpu, mistral.rs {revision} for metal\n"
        )
    } else {
        format!("local engines built in: mistral.rs {revision} for cpu\n")
    };
    assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    assert_eq!(output.status.code(), Some(1), "nothing is configured");
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("configuration or dependency unavailable")
    );
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
}

/// The write end stays open after the release: macOS can lose an end-of-stream signal, so the
/// command must start on the release byte alone. Anything else must never start it.
#[cfg(target_os = "macos")]
#[test]
fn mac_release_byte_alone_starts_the_command_and_nothing_else_does() {
    use std::{
        io::{BufRead, BufReader, Write},
        os::{fd::OwnedFd, unix::net::UnixStream},
        process::Stdio,
        time::{Duration, Instant},
    };
    const LIMIT: Duration = Duration::from_secs(10);
    const COMMAND_CODE: i32 = 7;
    let own = std::process::id();
    for (case, parent, input, close, code) in [
        ("release", own, &b"r"[..], false, COMMAND_CODE),
        ("wrong byte", own, &b"x"[..], false, 1),
        ("closed without a byte", own, &b""[..], true, 1),
        ("wrong parent", i32::MAX as u32, &b"r"[..], false, 1),
    ] {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("started");
        let (mut control, guard) = UnixStream::pair().unwrap();
        control.set_read_timeout(Some(LIMIT)).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_ironloom"))
            .arg(ironloom_core::SANDBOX_RELEASE_EXEC)
            .arg(parent.to_string())
            .args(["/bin/sh", "-c", "printf started > \"$1\"; exit 7", "guard"])
            .arg(&marker)
            .stdin(Stdio::from(OwnedFd::from(guard)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        if parent == own {
            let mut ready = String::new();
            BufReader::new(&control).read_line(&mut ready).unwrap();
            assert_eq!(ready, "\"ready\"\n", "{case}");
            assert!(
                !marker.exists(),
                "{case}: nothing starts before the release"
            );
            control.write_all(input).unwrap();
        }
        let control = (!close).then_some(control);
        let expires = Instant::now() + LIMIT;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > expires {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("{case}: still waiting after its input");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.code(), Some(code), "{case}");
        let started = std::fs::read(&marker).ok();
        let expected = (code == COMMAND_CODE).then(|| b"started".to_vec());
        assert_eq!(started, expected, "{case}");
        drop(control);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn private_contained_release_guard_rejects_eof_invalid_and_repeated_input() {
    use std::{io::Write, process::Stdio};
    for (input, admitted) in [
        (&b""[..], false),
        (&b"x"[..], false),
        (&b"rr"[..], false),
        (&b"r"[..], true),
    ] {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("admitted");
        // The real private guard runs here without namespace setup solely to test its
        // input/exec boundary. This does not qualify containment or expose a service route.
        let mut child = Command::new(env!("CARGO_BIN_EXE_ironloom"))
            .arg(ironloom_core::SANDBOX_RELEASE_EXEC)
            .arg(std::process::id().to_string())
            .args(["/bin/sh", "-c", "printf admitted > \"$1\"", "guard"])
            .arg(&marker)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            output.status.success(),
            admitted,
            "input {input:?}, status {:?}, stderr {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(marker.exists(), admitted);
        if admitted {
            assert_eq!(std::fs::read(marker).unwrap(), b"admitted");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn private_release_guard_rejects_wrong_or_already_lost_original_parent() {
    use std::{io::Write, process::Stdio};
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("not-admitted");
    let mut wrong = Command::new(env!("CARGO_BIN_EXE_ironloom"))
        .arg(ironloom_core::SANDBOX_RELEASE_EXEC)
        .arg(i32::MAX.to_string())
        .args(["/bin/sh", "-c", "printf admitted > \"$1\"", "guard"])
        .arg(&marker)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _ = wrong.stdin.take().unwrap().write_all(b"r");
    assert!(!wrong.wait().unwrap().success());
    assert!(!marker.exists());

    // Only this isolated fixture supervisor becomes a subreaper. The actual original parent
    // exits before the real guard starts; the supervisor reaps the adopted guard afterward.
    let script = r#"
import ctypes,os,sys
PR_SET_CHILD_SUBREAPER=36
assert ctypes.CDLL(None).prctl(PR_SET_CHILD_SUBREAPER,1,0,0,0)==0
read,write=os.pipe()
parent=os.fork()
if parent==0:
    expected=os.getpid()
    child=os.fork()
    if child==0:
        os.close(write)
        assert os.read(read,1)==b'r'
        os.close(read)
        os.execv(sys.argv[1],[sys.argv[1],sys.argv[2],str(expected),'/bin/sh','-c','printf admitted > "$1"','guard',sys.argv[3]])
    os._exit(0)
os.close(read)
assert os.waitpid(parent,0)[1]==0
os.write(write,b'r')
os.close(write)
_,status=os.waitpid(-1,0)
assert os.WIFEXITED(status) and os.WEXITSTATUS(status)!=0
assert not os.path.exists(sys.argv[3])
"#;
    let mut lost = Command::new("/usr/bin/python3")
        .env_clear()
        .args(["-c", script])
        .arg(env!("CARGO_BIN_EXE_ironloom"))
        .arg(ironloom_core::SANDBOX_RELEASE_EXEC)
        .arg(&marker)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    lost.stdin.take().unwrap().write_all(b"r").unwrap();
    let output = lost.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!marker.exists());
}
