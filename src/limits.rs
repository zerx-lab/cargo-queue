//! Caps what a single cargo run may use. Queueing stops runs from adding up; one run would still
//! start a job per core. Anything the user or project configured wins.

use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

pub fn apply(command: &mut Command, args: &[OsString]) {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let (build, test) = ((cores * 6 / 10).max(1), (cores * 4 / 10).max(1));
    let settings = settings(args);
    let configured = |key: &str| {
        settings.lines().any(|line| {
            let line = line.trim_start();
            !line.starts_with('#') && line.contains(key)
        })
    };
    for (name, value, key) in [
        ("CARGO_BUILD_JOBS", build, "jobs"),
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
    let mut args = args.iter().map(|arg| arg.to_string_lossy());
    while let Some(arg) = args.next() {
        let path = match arg.strip_prefix("--manifest-path") {
            Some("") => args.next()?.into_owned(),
            Some(value) => value.strip_prefix('=')?.to_owned(),
            None if arg == "--" => return None,
            None => continue,
        };
        return fs::canonicalize(path).ok()?.parent().map(Path::to_owned);
    }
    None
}
