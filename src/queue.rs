//! A first-come first-served queue made of files.
//!
//! Every invocation owns `tickets/<seq>` and keeps it `flock`ed for as long as it lives, so the
//! kernel ends its turn however it dies. A waiter blocks on the lock of the ticket right before
//! its own: no daemon and no polling. Numbers are handed out, and dead tickets removed, only
//! under the `seq` lock; a ticket is locked before that lock is released, so every ticket with a
//! lower number is known to be either locked or dead.

use crate::process;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    env,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, ErrorKind, Read, Seek, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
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
    /// omp session that asked, if any.
    pub session: Option<String>,
    pub queued_at: u64,
    pub started_at: Option<u64>,
    pub child: Option<Child>,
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

#[derive(PartialEq)]
enum Owner {
    Alive,
    /// The shim was killed, but the cargo it started is still running.
    Orphan,
    Dead,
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

    fn owner(&self, seq: u64) -> io::Result<Owner> {
        let file = match File::open(self.path(seq)) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Owner::Dead),
            Err(error) => return Err(error),
        };
        match file.try_lock_shared() {
            Err(TryLockError::WouldBlock) => return Ok(Owner::Alive),
            Err(TryLockError::Error(error)) => return Err(error),
            Ok(()) => {}
        }
        let child = read::<Ticket>(&self.path(seq)).and_then(|ticket| ticket.child);
        Ok(match child {
            Some(child) if process::started(child.pid).as_ref() == Some(&child.started) => Owner::Orphan,
            _ => Owner::Dead,
        })
    }

    /// Whether this ticket still holds or waits for its turn.
    pub fn is_live(&self, seq: u64) -> bool {
        self.owner(seq).is_ok_and(|owner| owner != Owner::Dead)
    }

    /// Everything running or waiting, in order.
    pub fn tickets(&self) -> io::Result<Vec<Ticket>> {
        let live = self.sequence()?.into_iter().filter(|&seq| self.is_live(seq));
        Ok(live.filter_map(|seq| read(&self.path(seq))).collect())
    }

    pub fn enter(&self, mut ticket: Ticket) -> io::Result<Place<'_>> {
        let mut guard = self.guard()?;
        for seq in self.sequence()? {
            if self.owner(seq)? == Owner::Dead {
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

    /// The live ticket right before `seq`.
    fn before(&self, seq: u64) -> io::Result<Option<(u64, Owner)>> {
        for other in self.sequence()?.into_iter().rev().filter(|&other| other < seq) {
            match self.owner(other)? {
                Owner::Dead => {}
                owner => return Ok(Some((other, owner))),
            }
        }
        Ok(None)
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

    pub fn wait(&self) -> io::Result<()> {
        while let Some((seq, owner)) = self.queue.before(self.ticket.seq)? {
            if owner == Owner::Orphan {
                thread::sleep(Duration::from_millis(500));
                continue;
            }
            match File::open(self.queue.path(seq)) {
                Ok(file) => file.lock_shared()?,
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub fn start(&mut self, child: u32) -> io::Result<()> {
        self.ticket.started_at = Some(now());
        self.ticket.child = process::started(child).map(|started| Child { pid: child, started });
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
