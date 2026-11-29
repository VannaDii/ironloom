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

#[test]
fn authenticated_service_and_explicit_initializer_require_selected_database() {
    for operation in ["serve", "initialize"] {
        let directory = tempfile::tempdir().unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_ironloom"))
            .arg(operation)
            .env_remove("IRONLOOM_DATABASE_URL")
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
            .args([
                ironloom_core::SANDBOX_RELEASE_EXEC,
                "/bin/sh",
                "-c",
                "printf admitted > \"$1\"",
                "guard",
            ])
            .arg(&marker)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.success(), admitted);
        assert_eq!(marker.exists(), admitted);
        if admitted {
            assert_eq!(std::fs::read(marker).unwrap(), b"admitted");
        }
    }
}
