//! One binary, two names. Called as `cargo` it queues heavy subcommands machine-wide until the
//! machine has room and then runs the real cargo; called as `cargoq` it shows that queue.

mod admission;
mod args;
mod limits;
mod load;
mod process;
mod queue;
mod shim;
mod tui;

use std::{env, ffi::OsStr, io::IsTerminal, path::Path, process::ExitCode};

const USAGE: &str = "cargoq - 本机 cargo 队列\n\n  cargoq          打开队列面板\n  cargoq status   输出一次队列状态";

fn main() -> ExitCode {
    let mut argv = env::args_os();
    let name = argv.next().unwrap_or_default();
    let argv: Vec<_> = argv.collect();
    if Path::new(&name).file_name() == Some(OsStr::new("cargo")) {
        return shim::main(argv);
    }
    let result = match argv.first().and_then(|arg| arg.to_str()) {
        None if argv.is_empty() && std::io::stdout().is_terminal() => tui::run(),
        None if argv.is_empty() => status(),
        Some("status") => status(),
        Some("-h" | "--help") => {
            println!("{USAGE}");
            Ok(())
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("cargoq: {error}");
            ExitCode::FAILURE
        }
    }
}

fn status() -> std::io::Result<()> {
    let tickets = queue::Queue::open()?.tickets()?;
    if tickets.is_empty() {
        println!("队列空闲");
    }
    let now = queue::now();
    for ticket in tickets {
        let (label, since) = match ticket.started_at {
            Some(at) => ("运行", at),
            None => ("等待", ticket.queued_at),
        };
        println!(
            "{label} {:>7}  {}  {}",
            queue::duration(now.saturating_sub(since)),
            ticket.project,
            ticket.command
        );
    }
    Ok(())
}
