//! Decides whether the next run may start beside the ones already running, and with how many jobs.
//!
//! A run gets as many jobs as the tightest of three budgets allows, and waits if that is less than
//! half of what it would get alone:
//!
//! - CPU: the cores not in use, whoever uses them.
//! - Memory: what is available beyond a reserve, at `JOB_MEMORY` per job.
//! - Commitment: the jobs of all runs together stay within `OVERCOMMIT` times the cores. Runs that
//!   happen to be linking or waiting look idle; this bounds what follows when all wake up at once.
//!
//! A run needs a while to reach its full use, and measurements miss it until then. So each grant
//! records what the machine should look like once the run is up to speed, and during `WARMUP` the
//! worse of measurement and expectation counts.
//!
//! With nothing running the next run always starts, however busy the machine is.

use crate::{limits, load::Load, queue::Ticket};
use serde::{Deserialize, Serialize};

const WARMUP: u64 = 10_000;
const OVERCOMMIT: f64 = 1.5;
/// A rustc or a test process of a mid-sized crate, with room for linking.
const JOB_MEMORY: u64 = 1 << 30;
/// Share of all memory left to everything else on the machine.
const RESERVE: u64 = 10;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Grant {
    pub jobs: usize,
    /// Cores in use once this run is up to speed.
    busy: f64,
    /// Memory available once this run is up to speed.
    available: u64,
}

/// `tickets` are all live ones in order of arrival. `None` means that `seq` has to wait.
pub fn decide(tickets: &[Ticket], seq: u64, now: u64, load: &Load) -> Option<Grant> {
    if next(tickets)? != seq {
        return None;
    }
    let full = limits::full(load.cores);
    let mut busy = load.busy.unwrap_or(0.0);
    let mut available = load.memory.as_ref().map_or(0, |memory| memory.available);
    let mut committed = 0;
    let mut alone = true;
    for run in tickets.iter().filter(|ticket| ticket.admitted()) {
        alone = false;
        committed += run.grant.as_ref().map_or(full, |grant| grant.jobs);
        if let Some(grant) = &run.grant
            && run.started_at.is_none_or(|at| now.saturating_sub(at) < WARMUP)
        {
            busy = busy.max(grant.busy);
            available = available.min(grant.available);
        }
    }

    let jobs = if alone {
        full
    } else {
        load.busy?;
        let memory = load.memory.as_ref().filter(|memory| !memory.tight)?;
        let cores = load.cores as f64;
        let cpu = (cores - busy).min(cores * OVERCOMMIT - committed as f64);
        let memory = available.saturating_sub(memory.total / RESERVE) / JOB_MEMORY;
        // A negative budget becomes 0.
        let jobs = (cpu as usize).min(memory as usize).min(full);
        if jobs < full.div_ceil(2) {
            return None;
        }
        jobs
    };
    Some(Grant {
        jobs,
        busy: busy + jobs as f64,
        available: available.saturating_sub(jobs as u64 * JOB_MEMORY),
    })
}

/// The first waiting ticket whose target directory is free. Cargo locks that directory, and a
/// build would replace test binaries that are still being run, so runs sharing one take turns.
/// Whoever waits for a directory lets others pass; whoever waits for the machine does not, or a
/// stream of later runs could keep it waiting forever.
fn next(tickets: &[Ticket]) -> Option<u64> {
    let clashes = |ticket: &Ticket| {
        tickets.iter().any(|other| {
            other.seq != ticket.seq
                && other.target == ticket.target
                && (other.admitted() || other.seq < ticket.seq)
        })
    };
    tickets.iter().find(|ticket| !ticket.admitted() && !clashes(ticket)).map(|ticket| ticket.seq)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load::Memory;

    const NOW: u64 = 1_000_000;
    const GIB: u64 = 1 << 30;

    fn waiting(seq: u64, target: &str) -> Ticket {
        Ticket {
            seq,
            pid: 1,
            command: "cargo build".into(),
            cwd: "/".into(),
            project: target.into(),
            target: target.into(),
            session: None,
            queued_at: 0,
            grant: None,
            started_at: None,
            child: None,
        }
    }

    /// Started `ago` milliseconds before `NOW` on an otherwise idle machine.
    fn running(seq: u64, target: &str, jobs: usize, ago: u64) -> Ticket {
        let grant = Grant { jobs, busy: jobs as f64, available: 30 * GIB };
        Ticket { grant: Some(grant), started_at: Some(NOW - ago), ..waiting(seq, target) }
    }

    fn load(busy: f64, available: u64) -> Load {
        let memory = Memory { total: 32 * GIB, available: available * GIB, tight: false };
        Load { cores: 10, busy: Some(busy), memory: Some(memory) }
    }

    fn jobs(tickets: &[Ticket], seq: u64, load: &Load) -> Option<usize> {
        decide(tickets, seq, NOW, load).map(|grant| grant.jobs)
    }

    #[test]
    fn the_only_run_starts_in_full_whatever_the_load() {
        let tickets = [waiting(1, "a"), waiting(2, "b")];
        let unknown = Load { cores: 10, busy: None, memory: None };
        let mut swamped = load(10.0, 0);
        swamped.memory.as_mut().unwrap().tight = true;
        for load in [unknown, swamped] {
            assert_eq!(jobs(&tickets, 1, &load), Some(6));
            assert_eq!(jobs(&tickets, 2, &load), None);
        }
    }

    #[test]
    fn a_second_run_gets_what_the_tightest_budget_leaves() {
        let tickets = [running(1, "a", 6, 60_000), waiting(2, "b")];
        for (busy, available, expected) in [
            (1.0, 30, Some(6)),
            (5.5, 30, Some(4)),
            (7.0, 30, Some(3)),
            (7.1, 30, None),
            (12.0, 30, None),
            (1.0, 8, Some(4)),
            (1.0, 6, None),
            (1.0, 0, None),
        ] {
            assert_eq!(jobs(&tickets, 2, &load(busy, available)), expected, "{busy} {available}");
        }
    }

    #[test]
    fn memory_pressure_or_a_missing_measurement_keeps_a_second_run_waiting() {
        let tickets = [running(1, "a", 6, 60_000), waiting(2, "b")];
        let mut tight = load(0.0, 30);
        tight.memory.as_mut().unwrap().tight = true;
        assert_eq!(jobs(&tickets, 2, &tight), None);
        assert_eq!(jobs(&tickets, 2, &Load { busy: None, ..load(0.0, 30) }), None);
        assert_eq!(jobs(&tickets, 2, &Load { memory: None, ..load(0.0, 30) }), None);
    }

    #[test]
    fn runs_that_just_started_count_before_they_show_up_in_the_load() {
        let idle = load(0.0, 30);
        let mut tickets = vec![waiting(1, "a"), waiting(2, "b"), waiting(3, "c")];
        tickets[0].grant = decide(&tickets, 1, NOW, &idle);
        tickets[1].grant = decide(&tickets, 2, NOW, &idle);
        assert_eq!(tickets[1].grant.as_ref().map(|grant| grant.jobs), Some(4));
        assert_eq!(jobs(&tickets, 3, &idle), None);
        for ticket in &mut tickets[..2] {
            ticket.started_at = Some(NOW - WARMUP);
        }
        assert_eq!(jobs(&tickets, 3, &idle), Some(5));
    }

    #[test]
    fn idle_looking_runs_do_not_let_in_more_than_the_commitment() {
        let idle = load(0.0, 30);
        let mut tickets = vec![running(1, "a", 6, 60_000), running(2, "b", 6, 60_000), waiting(3, "c")];
        assert_eq!(jobs(&tickets, 3, &idle), Some(3));
        tickets.insert(2, running(3, "c", 3, 60_000));
        tickets[3] = waiting(4, "d");
        assert_eq!(jobs(&tickets, 4, &idle), None);
    }

    #[test]
    fn one_target_directory_is_used_by_one_run_and_does_not_hold_up_others() {
        let idle = load(0.0, 30);
        let tickets = [running(1, "a", 6, 60_000), waiting(2, "a"), waiting(3, "b"), waiting(4, "b")];
        assert_eq!(jobs(&tickets, 2, &idle), None);
        assert_eq!(jobs(&tickets, 3, &idle), Some(6));
        assert_eq!(jobs(&tickets, 4, &idle), None);
    }

    #[test]
    fn nobody_overtakes_a_run_that_waits_for_the_machine() {
        let tickets = [running(1, "a", 6, 60_000), waiting(2, "b"), waiting(3, "c")];
        assert_eq!(jobs(&tickets, 3, &load(0.0, 30)), None);
    }
}
