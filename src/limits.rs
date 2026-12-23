//! Caps what a single cargo run may use: left alone, each would start a job per core. Anything the
//! user or project configured wins.

use crate::load;
use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// Jobs of a run that has the machine to itself.
pub fn full(cores: usize) -> usize {
    (cores * 6 / 10).max(1)
}

pub fn apply(command: &mut Command, args: &[OsString], jobs: usize) {
    let test = (load::cores() * 4 / 10).clamp(1, jobs);
    let settings = settings(args);
    let configured = |key: &str| {
        settings.lines().any(|line| {
            let line = line.trim_start();
            !line.starts_with('#') && line.contains(key)
        })
    };
    for (name, value, key) in [
        ("CARGO_BUILD_JOBS", jobs, "jobs"),
        ("RUST_TEST_THREADS", test, "RUST_TEST_THREADS"),
        // The variable overrides a profile's `test-threads`, which may be 1 for correctness.
        ("NEXTEST_TEST_THREADS", test, "test-threads"),
    ] {
        if env::var_os(name).is_none() && !configured(key) {
            command.env(name, value.to_string());
        }
    }
}

/// The cargo and nextest config files that apply to this invocation, concatenated.
fn settings(args: &[OsString]) -> String {
    let mut roots: Vec<PathBuf> = env::current_dir().into_iter().collect();
    roots.extend(manifest_dir(args));
    let mut text = String::new();
    for dir in roots.iter().flat_map(|root| root.ancestors()) {
        for file in [".cargo/config.toml", ".cargo/config", ".config/nextest.toml"] {
            text.push_str(&fs::read_to_string(dir.join(file)).unwrap_or_default());
            text.push('\n');
        }
    }
    text
}

pub fn manifest_dir(args: &[OsString]) -> Option<PathBuf> {
    fs::canonicalize(option(args, "--manifest-path")?).ok()?.parent().map(Path::to_owned)
}

/// Where a run started for the package in `start` builds. A `build.target-dir` in a config file
/// goes unnoticed; cargo's own lock then makes the runs take turns.
pub fn target_dir(args: &[OsString], cwd: &Path, start: &Path) -> PathBuf {
    let set = option(args, "--target-dir")
        .map(OsString::from)
        .or_else(|| env::var_os("CARGO_TARGET_DIR"))
        .or_else(|| env::var_os("CARGO_BUILD_TARGET_DIR"));
    if let Some(dir) = set {
        return cwd.join(dir);
    }
    // The lock file marks the workspace root, except before the very first build.
    let holding = |name: &str| start.ancestors().find(|dir| dir.join(name).is_file());
    holding("Cargo.lock").or_else(|| holding("Cargo.toml")).unwrap_or(start).join("target")
}

/// The value of an option of cargo itself.
fn option(args: &[OsString], name: &str) -> Option<String> {
    let mut args = args.iter().map(|arg| arg.to_string_lossy());
    while let Some(arg) = args.next() {
        match arg.strip_prefix(name) {
            Some("") => return args.next().map(|value| value.into_owned()),
            Some(value) => return value.strip_prefix('=').map(str::to_owned),
            None if arg == "--" => return None,
            None => {}
        }
    }
    None
}
