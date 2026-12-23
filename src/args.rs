//! Decides from the command line alone whether a cargo invocation has to queue.

use std::ffi::OsString;

#[derive(Debug, PartialEq)]
pub enum Plan {
    /// Cheap or informational: run now.
    Direct,
    /// Compiles or tests, or is an alias or external subcommand we don't know: hold the queue for
    /// the whole run. Letting unknown ones pass would open a way around the queue, because cargo
    /// points `$CARGO` at itself and an xtask then calls that.
    Queue,
    /// `cargo run`: hold the queue only for this equivalent `cargo build`, so that a dev server
    /// doesn't block everyone else.
    BuildThenRun(Vec<OsString>),
}

const LIGHT: &[&str] = &[
    "add", "audit", "binstall", "clean", "config", "deny", "fetch", "fmt", "generate-lockfile",
    "help", "info", "init", "locate-project", "login", "logout", "machete", "metadata", "new",
    "outdated", "owner", "pkgid", "read-manifest", "remove", "report", "rm", "search", "shear",
    "tree", "uninstall", "update", "vendor", "version", "yank",
];

/// Stay up until stopped. The cargo they start for each build queues by itself.
const RESIDENT: &[&str] = &["leptos", "tauri", "watch"];

/// Options of `cargo` and `cargo run` whose value is the next argument.
const VALUED: &[&str] = &[
    "--config", "--color", "--explain", "-Z", "-C", "--bin", "--example", "-p", "--package", "-F",
    "--features", "--profile", "--target", "--target-dir", "--manifest-path", "--lockfile-path",
    "--message-format", "-j", "--jobs",
];

/// Index of the first argument that is neither an option nor an option's value.
fn positional(args: &[OsString]) -> Option<usize> {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].to_string_lossy();
        if arg == "--" {
            return None;
        }
        if VALUED.contains(&&*arg) {
            index += 2;
        } else if arg.starts_with('-') || arg.starts_with('+') {
            index += 1;
        } else {
            return Some(index);
        }
    }
    None
}

pub fn plan(args: &[OsString]) -> Plan {
    let Some(at) = positional(args) else {
        return Plan::Direct;
    };
    let rest = &args[at + 1..];
    let own = &rest[..rest.iter().position(|arg| arg == "--").unwrap_or(rest.len())];
    let command = args[at].to_string_lossy();
    if matches!(&*command, "run" | "r") {
        // Everything from the first positional on belongs to the program.
        let own = &own[..positional(own).unwrap_or(own.len())];
        if asks_for_help(own) {
            return Plan::Direct;
        }
        let mut build = args[..at].to_vec();
        build.push("build".into());
        build.extend_from_slice(own);
        return Plan::BuildThenRun(build);
    }
    if LIGHT.contains(&&*command) || RESIDENT.contains(&&*command) || asks_for_help(own) {
        Plan::Direct
    } else {
        Plan::Queue
    }
}

fn asks_for_help(args: &[OsString]) -> bool {
    args.iter().any(|arg| matches!(arg.to_str(), Some("-h" | "--help" | "-V" | "--version")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(line: &str) -> Vec<OsString> {
        line.split_whitespace().map(Into::into).collect()
    }

    #[test]
    fn options_before_the_subcommand_do_not_hide_it() {
        for line in ["test", "+nightly test", "--config build.jobs=2 build", "-Z unstable-options check", "--locked nextest run", "xtask dist"] {
            assert_eq!(plan(&split(line)), Plan::Queue, "{line}");
        }
    }

    #[test]
    fn cheap_commands_do_not_queue() {
        for line in ["", "--version", "metadata --no-deps", "fmt --check", "test --help", "nextest --version"] {
            assert_eq!(plan(&split(line)), Plan::Direct, "{line}");
        }
        assert_eq!(plan(&split("test -- --help")), Plan::Queue);
    }

    #[test]
    fn run_builds_the_same_target_without_program_arguments() {
        for (line, build) in [
            ("run", "build"),
            ("+nightly r --release --bin api -- --port 1", "+nightly build --release --bin api"),
            ("run -p api serve --release", "build -p api"),
        ] {
            assert_eq!(plan(&split(line)), Plan::BuildThenRun(split(build)), "{line}");
        }
    }
}
