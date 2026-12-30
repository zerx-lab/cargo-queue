//! What runs when someone types `cargo`.

use crate::{
    args::{self, Plan},
    limits,
    load::{self, Meter},
    process,
    queue::{self, Place, Queue, Ticket},
};
use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io,
    os::{
        fd::{AsRawFd, IntoRawFd},
        unix::{fs::PermissionsExt, process::CommandExt, process::ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Command, ExitCode, ExitStatus},
    sync::Mutex,
    thread,
    time::Duration,
};

/// Number of the ticket an enclosing cargo runs under.
const HELD: &str = "CARGOQ_HELD";

/// How often a waiting run checks whether its turn has come.
const POLL: Duration = Duration::from_millis(200);

/// Held while the run's processes are being ended. The turn isn't over before they are gone.
static ENDING: Mutex<()> = Mutex::new(());

pub fn main(args: Vec<OsString>) -> ExitCode {
    let Some(real) = real_cargo() else {
        eprintln!("cargoq: PATH 里找不到真正的 cargo");
        return ExitCode::from(127);
    };
    let mut direct = Command::new(&real);
    direct.args(&args);
    match args::plan(&args) {
        Plan::Direct => {}
        Plan::Queue => return queued(&real, &args).into(),
        Plan::BuildThenRun(build) => {
            let outcome = queued(&real, &build);
            if !outcome.success() {
                return outcome.into();
            }
            limits::apply(&mut direct, &args, limits::full(load::cores()));
            // The mask from the build survives exec: the program could not be stopped.
            unblock_signals();
        }
    }
    let error = direct.exec();
    eprintln!("cargoq: 无法执行 {}: {error}", real.display());
    ExitCode::from(126)
}

struct Outcome(u8);

impl Outcome {
    fn success(&self) -> bool {
        self.0 == 0
    }

    /// A signal that ended cargo ends this process too, so callers see the same thing.
    fn of(status: ExitStatus) -> Self {
        if let Some(signal) = status.signal() {
            unblock_signals();
            // SAFETY: plain libc calls on this process.
            unsafe {
                libc::signal(signal, libc::SIG_DFL);
                libc::raise(signal);
            }
            return Self(128 + signal as u8);
        }
        Self(status.code().unwrap_or(1) as u8)
    }
}

impl From<Outcome> for ExitCode {
    fn from(outcome: Outcome) -> Self {
        outcome.0.into()
    }
}

fn queued(real: &Path, args: &[OsString]) -> Outcome {
    let mut command = Command::new(real);
    command.args(args);

    let place = Queue::open().and_then(|queue| {
        // A cargo started by the running cargo must not wait for it. A number whose ticket is
        // gone was inherited by something that outlived its cargo, and means nothing.
        let held = env::var(HELD).ok().and_then(|seq| seq.parse().ok());
        if let Some(seq) = held
            && queue.is_live(seq)?
        {
            return Ok(None);
        }
        let queue: &'static Queue = Box::leak(Box::new(queue));
        let mut place = queue.enter(ticket(args))?;
        wait(queue, &mut place)?;
        Ok(Some(place))
    });
    let mut place = place.unwrap_or_else(|error| {
        eprintln!("cargoq: 队列不可用，直接执行: {error}");
        None
    });

    if let Some(place) = &place {
        command.env(HELD, place.ticket.seq.to_string());
    }
    let grant = place.as_ref().and_then(|place| place.ticket.grant.as_ref());
    let jobs = grant.map_or_else(|| limits::full(load::cores()), |grant| grant.jobs);
    limits::apply(&mut command, args, jobs);
    let signals = Signals::block();
    // SAFETY: the hook only calls async-signal-safe functions.
    unsafe {
        command.pre_exec(|| {
            unblock_signals();
            Ok(())
        })
    };
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            eprintln!("cargoq: 无法执行 {}: {error}", real.display());
            return Outcome(126);
        }
    };
    signals.forward_to(child.id());
    if let Some(place) = &mut place
        && let Err(error) = place.start(child.id())
    {
        eprintln!("cargoq: 无法更新队列状态: {error}");
    }
    let status = match child.wait() {
        Ok(status) => status,
        Err(error) => {
            eprintln!("cargoq: {error}");
            return Outcome(1);
        }
    };
    drop(ENDING.lock());
    if let Some(place) = place
        && let Err(error) = place.finish(status.code())
    {
        eprintln!("cargoq: 无法写入历史: {error}");
    }
    Outcome::of(status)
}

fn wait(queue: &Queue, place: &mut Place) -> io::Result<()> {
    let mut meter = Meter::new();
    let mut announced = false;
    while !place.admit(&meter.sample())? {
        if !announced {
            let mut ahead = queue.tickets()?;
            ahead.retain(|other| other.seq < place.ticket.seq);
            if let Some(first) = ahead.first() {
                announced = true;
                eprintln!(
                    "cargoq: 排队中，前面 {} 个，当前 {}: {}。机器有余量时自动开始，不要重试",
                    ahead.len(),
                    first.project,
                    first.command
                );
            }
        }
        thread::sleep(POLL);
    }
    if announced {
        let waited = queue::now().saturating_sub(place.ticket.queued_at);
        eprintln!("cargoq: 等待 {} 后开始", queue::duration(waited));
    }
    Ok(())
}

fn ticket(args: &[OsString]) -> Ticket {
    let cwd = env::current_dir().unwrap_or_default();
    let start = limits::manifest_dir(args).unwrap_or_else(|| cwd.clone());
    let root = start.ancestors().find(|dir| dir.join("Cargo.toml").is_file()).unwrap_or(&start);
    let mut command = String::from("cargo");
    for arg in args {
        command.push(' ');
        command.push_str(&arg.to_string_lossy().replace(char::is_control, " "));
    }
    Ticket {
        seq: 0,
        pid: std::process::id(),
        command,
        project: root.file_name().unwrap_or(root.as_os_str()).to_string_lossy().into_owned(),
        target: limits::target_dir(args, &cwd, &start),
        cwd,
        session: env::var("PI_SESSION_ID").ok(),
        queued_at: queue::now(),
        grant: None,
        started_at: None,
        child: None,
    }
}

/// The first `cargo` in PATH that isn't this program.
fn real_cargo() -> Option<PathBuf> {
    let own = fs::canonicalize(env::current_exe().ok()?).ok()?;
    let home = env::home_dir().map(|home| home.join(".cargo/bin"));
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .chain(home)
        .map(|dir| dir.join("cargo"))
        .find(|path| {
            fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
                && fs::canonicalize(path).is_ok_and(|path| path != own)
        })
}

fn unblock_signals() {
    // SAFETY: the set is initialised by sigemptyset before use.
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::pthread_sigmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
    }
}

/// Signals that would end this process while cargo goes on without a place in the queue.
struct Signals(libc::sigset_t);

impl Signals {
    /// Must run before any thread starts, so that all of them inherit the mask. So does the child,
    /// which has to undo it.
    fn block() -> Self {
        // SAFETY: the set is initialised by sigemptyset before use.
        unsafe {
            let mut set = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for signal in [libc::SIGINT, libc::SIGQUIT, libc::SIGHUP, libc::SIGTERM] {
                libc::sigaddset(&mut set, signal);
            }
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            Self(set)
        }
    }

    fn forward_to(self, child: u32) {
        let terminal = File::open("/dev/tty").ok().map(IntoRawFd::into_raw_fd);
        thread::spawn(move || {
            loop {
                let mut signal = 0;
                // SAFETY: both pointers are valid for the call.
                if unsafe { libc::sigwait(&self.0, &mut signal) } != 0 {
                    return;
                }
                // The terminal sends these to the whole foreground group, cargo included. A second
                // Ctrl-C would make nextest skip its clean shutdown.
                // SAFETY: plain libc calls; the descriptor stays open for the process's lifetime.
                let foreground =
                    terminal.is_some_and(|tty| unsafe { libc::tcgetpgrp(tty.as_raw_fd()) == libc::getpgrp() });
                if signal == libc::SIGTERM || !foreground {
                    let _ending = ENDING.lock();
                    process::terminate_tree(child, signal);
                }
            }
        });
    }
}
