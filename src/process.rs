use std::{
    process::Command,
    thread,
    time::{Duration, Instant},
};

const GRACE: Duration = Duration::from_secs(5);

/// Start time of a live process. Together with the pid it survives pid reuse.
pub fn started(pid: u32) -> Option<String> {
    let output = Command::new("/bin/ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

pub fn signal(pid: u32, signal: i32) {
    // SAFETY: kill has no memory preconditions.
    unsafe { libc::kill(pid as i32, signal) };
}

/// Ends a process and everything below it: cargo leaves its rustc and test processes running
/// when it is terminated. Returns once they are gone; whatever outlasts the grace period is
/// killed.
pub fn terminate_tree(root: u32, sig: i32) {
    let mut tree = tree(root);
    for &pid in &tree {
        signal(pid, sig);
    }
    let begun = Instant::now();
    while begun.elapsed() < GRACE {
        // SAFETY: signal 0 only checks that the process exists.
        tree.retain(|&pid| unsafe { libc::kill(pid as i32, 0) } == 0);
        if tree.is_empty() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    for pid in tree {
        signal(pid, libc::SIGKILL);
    }
}

fn tree(root: u32) -> Vec<u32> {
    let output = Command::new("/bin/ps").args(["-axo", "pid=,ppid="]).output();
    let listing = output.map(|output| output.stdout).unwrap_or_default();
    let pairs: Vec<(u32, u32)> = String::from_utf8_lossy(&listing)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().map(str::parse);
            Some((fields.next()?.ok()?, fields.next()?.ok()?))
        })
        .collect();
    let mut found = vec![root];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next];
        found.extend(pairs.iter().filter(|(_, ppid)| *ppid == parent).map(|(pid, _)| *pid));
        next += 1;
    }
    found
}
