//! Drives the installed layout: `bin/cargo` linked to cargoq, with a scripted cargo behind it.

use std::{
    fs,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

struct Machine {
    dir: TempDir,
}

impl Machine {
    /// The fake cargo logs its start and end, and in between runs the shell text in `$BODY`.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["bin", "real", "state"] {
            fs::create_dir(dir.path().join(sub)).unwrap();
        }
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_cargoq"), dir.path().join("bin/cargo")).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_cargoq"), dir.path().join("bin/cargoq")).unwrap();
        fs::remove_file(dir.path().join("bin/cargo")).unwrap();
        std::os::unix::fs::symlink("cargoq", dir.path().join("bin/cargo")).unwrap();
        let real = dir.path().join("real/cargo");
        fs::write(&real, "#!/bin/sh\necho \"+$NAME $1\" >> \"$LOG\"\neval \"$BODY\"\ncode=$?\necho \"-$NAME $1\" >> \"$LOG\"\nexit $code\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn cargo(&self, name: &str, args: &str, body: &str) -> Command {
        let mut command = Command::new(self.path("bin/cargo"));
        command
            .args(args.split_whitespace())
            .current_dir(self.dir.path())
            .env("PATH", format!("{}:{}:/usr/bin:/bin", self.path("bin").display(), self.path("real").display()))
            .env("CARGOQ_STATE_DIR", self.path("state"))
            .env("LOG", self.path("log"))
            .env("NAME", name)
            .env("BODY", body)
            .env_remove("CARGOQ_HELD")
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    fn log(&self) -> String {
        fs::read_to_string(self.path("log")).unwrap_or_default()
    }

    fn until_logged(&self, line: &str) {
        until(line, || self.log().lines().any(|logged| logged == line));
    }

    fn status(&self) -> String {
        let output = Command::new(self.path("bin/cargoq"))
            .arg("status")
            .env("CARGOQ_STATE_DIR", self.path("state"))
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    }

    /// Starts a command and returns once it is in the queue.
    fn enqueue(&self, name: &str, args: &str, body: &str) -> Child {
        let before = self.status().lines().filter(|line| line.contains("cargo ")).count();
        let child = self.cargo(name, args, body).spawn().unwrap();
        until("enqueued", || self.status().lines().filter(|line| line.contains("cargo ")).count() > before);
        child
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let begun = Instant::now();
    while !done() {
        assert!(begun.elapsed() < Duration::from_secs(15), "timed out: {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn signal(pid: u32, signal: i32) {
    unsafe { libc::kill(pid as i32, signal) };
}

#[test]
fn runs_one_at_a_time_in_order_of_arrival() {
    let machine = Machine::new();
    let mut children: Vec<Child> = ["a", "b", "c", "d", "e"]
        .iter()
        .zip(["build", "test", "nextest", "check", "clippy"])
        .map(|(name, command)| machine.enqueue(name, command, "sleep 0.4"))
        .collect();
    for child in &mut children {
        assert!(child.wait().unwrap().success());
    }
    assert_eq!(
        machine.log(),
        "+a build\n-a build\n+b test\n-b test\n+c nextest\n-c nextest\n+d check\n-d check\n+e clippy\n-e clippy\n"
    );
    assert_eq!(machine.status(), "队列空闲\n");
}

#[test]
fn simultaneous_arrivals_never_overlap() {
    let machine = Machine::new();
    let mut children: Vec<Child> =
        (0..20).map(|n| machine.cargo(&n.to_string(), "build", "sleep 0.02").spawn().unwrap()).collect();
    for child in &mut children {
        assert!(child.wait().unwrap().success());
    }
    let log = machine.log();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 40);
    for pair in lines.chunks(2) {
        assert_eq!((&pair[0][..1], &pair[1][..1], &pair[0][1..]), ("+", "-", &pair[1][1..]), "{log}");
    }
}

#[test]
fn cargo_inside_cargo_does_not_wait_for_itself() {
    let machine = Machine::new();
    let status = machine.cargo("outer", "test", "NAME=inner BODY= cargo build").status().unwrap();
    assert!(status.success());
    assert_eq!(machine.log(), "+outer test\n+inner build\n-inner build\n-outer test\n");
}

#[test]
fn a_leftover_ticket_number_does_not_skip_the_queue() {
    let machine = Machine::new();
    assert!(machine.cargo("a", "build", "").status().unwrap().success());
    let mut first = machine.enqueue("b", "build", "sleep 0.5");
    let status = machine.cargo("c", "build", "").env("CARGOQ_HELD", "1").status().unwrap();
    assert!(status.success() && first.wait().unwrap().success());
    assert!(machine.log().ends_with("-b build\n+c build\n-c build\n"), "{}", machine.log());
}

#[test]
fn light_commands_and_started_programs_do_not_hold_the_queue() {
    let machine = Machine::new();
    let mut server = machine.cargo("server", "run -- --port 1", "[ $1 = build ] || sleep 30").spawn().unwrap();
    machine.until_logged("+server run");
    assert!(machine.log().starts_with("+server build\n-server build\n"));
    let mut build = machine.enqueue("a", "build", "sleep 0.5");
    assert!(machine.cargo("b", "metadata", "").status().unwrap().success());
    assert!(build.wait().unwrap().success());
    assert!(machine.log().ends_with("+a build\n+b metadata\n-b metadata\n-a build\n"), "{}", machine.log());
    signal(server.id(), libc::SIGKILL);
    server.wait().unwrap();
}

#[test]
fn a_started_program_can_be_stopped() {
    let machine = Machine::new();
    for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGHUP, libc::SIGTERM] {
        let name = format!("signal{sig}");
        let mut program = machine.cargo(&name, "run", "[ $1 = build ] || exec sleep 10").spawn().unwrap();
        machine.until_logged(&format!("+{name} run"));
        signal(program.id(), sig);
        assert_eq!(program.wait().unwrap().signal(), Some(sig));
    }
}

#[test]
fn a_failed_build_is_not_run() {
    let machine = Machine::new();
    assert_eq!(machine.cargo("a", "run", "(exit 101)").status().unwrap().code(), Some(101));
    assert_eq!(machine.log(), "+a build\n-a build\n");
}

#[test]
fn a_killed_waiter_leaves_the_queue() {
    let machine = Machine::new();
    let mut first = machine.enqueue("a", "build", "sleep 1");
    let mut second = machine.enqueue("b", "build", "");
    let mut third = machine.enqueue("c", "build", "");
    second.kill().unwrap();
    second.wait().unwrap();
    assert!(first.wait().unwrap().success() && third.wait().unwrap().success());
    assert_eq!(machine.log(), "+a build\n-a build\n+c build\n-c build\n");
}

#[test]
fn cargo_whose_shim_was_killed_still_counts_as_running() {
    let machine = Machine::new();
    let mut first = machine.enqueue("a", "build", "sleep 1.5");
    until("child recorded", || machine.status().contains("运行"));
    let mut second = machine.enqueue("b", "build", "");
    first.kill().unwrap();
    first.wait().unwrap();
    assert!(second.wait().unwrap().success());
    assert_eq!(machine.log(), "+a build\n-a build\n+b build\n-b build\n");
}

#[test]
fn terminating_a_run_ends_its_test_processes_before_the_next_starts() {
    let machine = Machine::new();
    let pid = machine.path("pid");
    // Like a hung test binary that ignores the request to stop.
    let body = format!("sh -c 'trap \"\" TERM; echo $$ > {}; while :; do sleep 0.1; done'", pid.display());
    let mut first = machine.enqueue("a", "test", &body);
    until("test process", || fs::read_to_string(&pid).is_ok_and(|pid| !pid.trim().is_empty()));
    let hung: i32 = fs::read_to_string(&pid).unwrap().trim().parse().unwrap();
    let mut second = machine.enqueue("b", "build", &format!("! kill -0 {hung}"));
    signal(first.id(), libc::SIGTERM);
    assert_eq!(first.wait().unwrap().signal(), Some(libc::SIGTERM));
    assert!(second.wait().unwrap().success(), "the hung test was still alive");
}
