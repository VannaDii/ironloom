//! Builds only the service-owned metadata helper for the actual macOS Cargo target.
use std::{env, path::PathBuf, process::Command};

const SOURCE: &str = "src/devices/metal.swift";
const OUTPUT: &str = "ironloom-metal-probe";

fn main() {
    println!("cargo:rerun-if-changed={SOURCE}");
    println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");
    println!("cargo:rerun-if-env-changed=SDKROOT");
    println!("cargo:rerun-if-env-changed=DEVELOPER_DIR");
    println!("cargo:rerun-if-env-changed=TOOLCHAINS");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let target = env::var("TARGET").expect("Cargo target");
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86_64") => "x86_64",
        _ => panic!("unsupported macOS helper architecture"),
    };
    let deployment = Command::new(env::var_os("RUSTC").expect("Cargo compiler"))
        .args(["--print", "deployment-target", "--target", &target])
        .output()
        .expect("target deployment setting");
    assert!(
        deployment.status.success(),
        "target deployment setting unavailable"
    );
    let deployment = String::from_utf8(deployment.stdout).expect("deployment setting encoding");
    let deployment = deployment
        .trim()
        .strip_prefix("MACOSX_DEPLOYMENT_TARGET=")
        .expect("macOS deployment setting");
    let swift_target = format!("{arch}-apple-macosx{deployment}");
    assert!(
        target.ends_with("-apple-darwin"),
        "unsupported macOS Cargo target"
    );
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output")).join(OUTPUT);
    let status = Command::new("xcrun")
        .args([
            "--sdk",
            "macosx",
            "swiftc",
            "-O",
            "-target",
            &swift_target,
            SOURCE,
            "-o",
        ])
        .arg(output)
        .status()
        .expect("macOS target Swift compiler and SDK required");
    assert!(status.success(), "macOS metadata helper compilation failed");
}
