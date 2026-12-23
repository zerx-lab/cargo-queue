//! A queue made of files.
//!
//! Every invocation owns `tickets/<seq>` and keeps it `flock`ed for as long as it lives, so the
//! kernel ends its turn however it dies. There is no daemon: each waiter regularly checks whether
//! it is its turn, because no lock tells when the machine has room. Numbers are handed out, dead
//! tickets removed, and runs admitted and started only under the `seq` lock, so whoever holds it
//! sees every ticket complete and no two waiters take the same room.

use crate::{
    admission::{self, Grant},
    load::Load,
    process,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    env,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, ErrorKind, Read, Seek, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const HISTORY_BYTES: u64 = 256 * 1024;
const HISTORY_KEEP: usize = 300;

#[derive(Clone, Serialize, Deserialize)]
pub struct Ticket {
    #[serde(default)]
    pub seq: u64,
    pub pid: u32,
    pub command: String,
    pub cwd: PathBuf,
    pub project: String,
    /// Target directory. Runs that share one take turns.
    #[serde(default)]
    pub target: PathBuf,
    /// omp session that asked, if any.
    pub session: Option<String>,
    pub queued_at: u64,
    /// Set when its turn comes, right before cargo starts.
    pub grant: Option<Grant>,
    pub started_at: Option<u64>,
    pub child: Option<Child>,
}

impl Ticket {
    /// Whether its turn has come. Tickets of older versions have no grant.
    pub fn admitted(&self) -> bool {
        self.grant.is_some() || self.started_at.is_some()
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Child {
    pub pid: u32,
    pub started: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Finished {
    #[serde(flatten)]
    pub ticket: Ticket,
    pub ended_at: u64,
    /// Exit code; `None` when a signal ended it.
    pub code: Option<i32>,
}

impl Finished {
    pub fn ran(&self) -> u64 {
        self.ended_at.saturating_sub(self.ticket.started_at.unwrap_or(self.ended_at))
    }
}

pub struct Queue {
    dir: PathBuf,
}

/// A place in the queue. Dropping it, or dying, gives it up.
pub struct Place<'a> {
    queue: &'a Queue,
    file: File,
    pub ticket: Ticket,
}

impl Queue {
    pub fn open() -> io::Result<Self> {
        let dir = match env::var_os("CARGOQ_STATE_DIR") {
            Some(dir) => dir.into(),
            None => env::home_dir()
                .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "找不到用户目录"))?
                .join(".local/state/cargoq"),
        };
        fs::create_dir_all(dir.join("tickets"))?;
        Ok(Self { dir })
    }

    fn path(&self, seq: u64) -> PathBuf {
        self.dir.join("tickets").join(seq.to_string())
    }

    fn guard(&self) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.dir.join("seq"))?;
        file.lock()?;
        Ok(file)
    }

    fn sequence(&self) -> io::Result<Vec<u64>> {
        let mut all: Vec<u64> = fs::read_dir(self.dir.join("tickets"))?
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect();
        all.sort_unstable();
        Ok(all)
    }

    /// Whether this ticket still holds or waits for its turn.
    pub fn is_live(&self, seq: u64) -> io::Result<bool> {
        let file = match File::open(self.path(seq)) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        match file.try_lock_shared() {
            Err(TryLockError::WouldBlock) => return Ok(true),
            Err(TryLockError::Error(error)) => return Err(error),
            Ok(()) => {}
        }
        // The shim is gone, but the cargo it started may still be running.
        let child = read::<Ticket>(&self.path(seq)).and_then(|ticket| ticket.child);
        Ok(child.is_some_and(|child| process::started(child.pid).as_ref() == Some(&child.started)))
    }

    /// Everything running or waiting, in order.
    pub fn tickets(&self) -> io::Result<Vec<Ticket>> {
        let mut tickets = Vec::new();
        for seq in self.sequence()? {
            if self.is_live(seq)? {
                tickets.extend(read(&self.path(seq)));
            }
        }
        Ok(tickets)
    }

    pub fn enter(&self, mut ticket: Ticket) -> io::Result<Place<'_>> {
        let mut guard = self.guard()?;
        for seq in self.sequence()? {
            if !self.is_live(seq)? {
                remove(&self.path(seq))?;
            }
        }
        let mut last = String::new();
        guard.read_to_string(&mut last)?;
        ticket.seq = last.trim().parse::<u64>().unwrap_or(0) + 1;
        rewrite(&mut guard, ticket.seq.to_string().as_bytes())?;

        let path = self.path(ticket.seq);
        let file = OpenOptions::new().write(true).create_new(true).open(path)?;
        file.lock()?;
        let mut place = Place { queue: self, file, ticket };
        place.save()?;
        Ok(place)
    }

    /// Finished runs, oldest first.
    pub fn history(&self) -> Vec<Finished> {
        let text = fs::read_to_string(self.history_path()).unwrap_or_default();
        text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect()
    }

    pub fn history_path(&self) -> PathBuf {
        self.dir.join("history.jsonl")
    }

    fn record(&self, finished: &Finished) -> io::Result<()> {
        let _guard = self.guard()?;
        let path = self.history_path();
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        file.write_all(format!("{}\n", serde_json::to_string(finished)?).as_bytes())?;
        if file.metadata()?.len() > HISTORY_BYTES {
            let text = fs::read_to_string(&path)?;
            let lines: Vec<&str> = text.lines().collect();
            let kept = lines[lines.len().saturating_sub(HISTORY_KEEP)..].join("\n");
            let new = path.with_extension("new");
            fs::write(&new, kept + "\n")?;
            fs::rename(new, path)?;
        }
        Ok(())
    }
}

impl Place<'_> {
    fn save(&mut self) -> io::Result<()> {
        rewrite(&mut self.file, &serde_json::to_vec(&self.ticket)?)
    }

    /// Takes the turn if it has come. Returns whether it has.
    pub fn admit(&mut self, load: &Load) -> io::Result<bool> {
        let _guard = self.queue.guard()?;
        self.ticket.grant = admission::decide(&self.queue.tickets()?, self.ticket.seq, now(), load);
        if self.ticket.grant.is_none() {
            return Ok(false);
        }
        self.save()?;
        Ok(true)
    }

    pub fn start(&mut self, child: u32) -> io::Result<()> {
        self.ticket.started_at = Some(now());
        self.ticket.child = process::started(child).map(|started| Child { pid: child, started });
        let _guard = self.queue.guard()?;
        self.save()
    }

    pub fn finish(self, code: Option<i32>) -> io::Result<()> {
        let path = self.queue.path(self.ticket.seq);
        let finished = Finished { ticket: self.ticket.clone(), ended_at: now(), code };
        self.queue.record(&finished)?;
        remove(&path)
    }
}

fn rewrite(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(bytes)
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// `None` also covers a ticket caught in the middle of a rewrite.
fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_millis() as u64)
}

pub fn duration(millis: u64) -> String {
    let seconds = millis / 1000;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m{:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h{:02}m", seconds / 3600, seconds / 60 % 60),
    }
}
