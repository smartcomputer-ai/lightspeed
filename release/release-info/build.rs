use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=LIGHTSPEED_GIT_SHA");
    // With the commit given, a new one in the checkout does not build everything
    // again that uses this package.
    let git_sha = std::env::var("LIGHTSPEED_GIT_SHA")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            watch_commit();
            command_output("git", &["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".to_owned())
        });
    let rust_version =
        command_output("rustc", &["--version"]).unwrap_or_else(|| "rustc unknown".to_owned());
    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".to_owned());
    emit("LIGHTSPEED_BUILD_GIT_SHA", &git_sha);
    emit("LIGHTSPEED_BUILD_RUST_VERSION", &rust_version);
    emit("LIGHTSPEED_BUILD_TARGET", &target);

    println!("cargo:rerun-if-changed=../metadata.env");
    let metadata = std::fs::read_to_string("../metadata.env")
        .expect("release/metadata.env names the versions");
    for part in ["ENVIRONMENTS", "RUNTIME"] {
        let key = format!("LIGHTSPEED_{part}_VERSION=");
        let version = metadata
            .lines()
            .find_map(|line| line.strip_prefix(&key))
            .unwrap_or_else(|| panic!("release/metadata.env has no line {key}"));
        emit(&format!("LIGHTSPEED_BUILD_{part}_VERSION"), version.trim());
    }
}

/// Resolves Git's own paths so linked worktrees and packed refs work too. HEAD alone
/// does not change when a commit advances the current branch.
fn watch_commit() {
    for name in [
        Some("HEAD".to_owned()),
        command_output("git", &["symbolic-ref", "-q", "HEAD"]),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(path) = command_output("git", &["rev-parse", "--git-path", &name]) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    if let Some(path) = command_output("git", &["rev-parse", "--git-path", "packed-refs"])
        && Path::new(&path).exists()
    {
        println!("cargo:rerun-if-changed={path}");
    }
}

fn command_output(command: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(command).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn emit(name: &str, value: &str) {
    println!("cargo:rustc-env={name}={value}");
}
