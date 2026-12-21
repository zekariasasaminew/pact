//! `run_check` (issue #461): run one check command in a lane's tree, but
//! only while one of N machine-wide check slots is free. A slot is an OS
//! file lock on `<coord root>/check-slots/slot-<i>.lock`, so every pact
//! process on the machine shares the same N and a crashed holder frees
//! its slot. A check joins running ones only when memory has room for
//! all of them. See docs/design/coord.md ("run_check and check slots").

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt};

pub const DEFAULT_CHECK_SLOTS: usize = 2;
/// Memory (MiB) one check is expected to need at its peak: a measured
/// test run or build takes 1.5-1.9 GB (issue #320).
pub const DEFAULT_CHECK_RESERVE_MB: u64 = 1900;
pub const DEFAULT_TIMEOUT_SECONDS: u64 = 600;
pub const MAX_TIMEOUT_SECONDS: u64 = 1800;
pub(crate) const CHECK_SLOTS_DIR: &str = "check-slots";
const CHECK_RESERVE_ENV: &str = "PACT_CHECK_RESERVE_MB";

const SLOT_POLL: Duration = Duration::from_millis(500);
const DRAIN_GRACE: Duration = Duration::from_secs(2);
const TAIL_LINES: usize = 200;
const TAIL_CHARS: usize = 20_000;
const CAPTURE_LIMIT_BYTES: usize = 1024 * 1024;

/// The directory every pact process on this machine takes slots from.
pub fn slot_dir() -> Result<PathBuf> {
    Ok(crate::db::coord_root()?.join(CHECK_SLOTS_DIR))
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckReport {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub waited_ms: u64,
    pub ran_ms: u64,
    pub slots: usize,
    pub output: String,
}

/// Waits for a free slot, runs `command` in `cwd`, and returns its report.
/// The slot is held until the command and everything it started has ended
/// or been killed.
pub(crate) async fn run_check(slot_dir: &Path, slots: usize, command: &str, cwd: &Path, timeout: Duration) -> Result<CheckReport> {
    let slots = slots.max(1);
    let queued = Instant::now();
    let _slot = acquire_slot(slot_dir, slots, check_reserve_mb()).await?;
    let waited_ms = queued.elapsed().as_millis() as u64;
    let started = Instant::now();
    let (status, timed_out, output) = run_command(command, cwd, timeout).await?;
    Ok(CheckReport {
        exit_code: status.and_then(|s| s.code()),
        timed_out,
        waited_ms,
        ran_ms: started.elapsed().as_millis() as u64,
        slots,
        output,
    })
}

fn check_reserve_mb() -> u64 {
    std::env::var(CHECK_RESERVE_ENV).ok().and_then(|value| value.trim().parse().ok()).unwrap_or(DEFAULT_CHECK_RESERVE_MB)
}

fn available_memory_mb() -> u64 {
    let mut system = sysinfo::System::new();
    system.refresh_memory();
    system.available_memory() / (1024 * 1024)
}

/// Whether one more check may start beside `running` others. The first
/// always may, so checks make progress on any machine. The running ones
/// are counted in full because they may not have grown yet.
fn has_room(running: usize, reserve_mb: u64, available_mb: u64) -> bool {
    running == 0 || available_mb >= (running as u64 + 1).saturating_mul(reserve_mb)
}

async fn acquire_slot(dir: &Path, slots: usize, reserve_mb: u64) -> Result<File> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating the check slot directory {}", dir.display()))?;
    loop {
        if let Some(slot) = try_slot(dir, slots, |running| has_room(running, reserve_mb, available_memory_mb()))? {
            return Ok(slot);
        }
        tokio::time::sleep(SLOT_POLL).await;
    }
}

/// Takes a free slot if `room` allows a check beside the ones already
/// running. `gate.lock` makes counting them and taking the slot one step
/// across processes; it is never held across an await.
fn try_slot(dir: &Path, slots: usize, room: impl Fn(usize) -> bool) -> Result<Option<File>> {
    let gate = open_lock(&dir.join("gate.lock"))?;
    gate.lock().context("locking the check slot gate")?;
    let mut mine = None;
    let mut running = 0;
    for index in 0..slots {
        let path = dir.join(format!("slot-{index}.lock"));
        let file = open_lock(&path)?;
        match file.try_lock() {
            Ok(()) => {
                mine.get_or_insert(file);
            }
            Err(std::fs::TryLockError::WouldBlock) => running += 1,
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(err).with_context(|| format!("locking check slot {}", path.display()));
            }
        }
    }
    Ok(mine.filter(|_| room(running)))
}

fn open_lock(path: &Path) -> Result<File> {
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("opening check slot {}", path.display()))
}

fn shell(command: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        let mut c = tokio::process::Command::new("cmd");
        // `/S /C "<command>"` hands cmd the text exactly as the caller
        // wrote it; Rust's own argument quoting would escape its quotes.
        c.raw_arg(format!("/S /C \"{command}\""));
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = tokio::process::Command::new("sh");
        c.args(["-c", command]);
        c.process_group(0);
        c
    }
}

async fn run_command(command: &str, cwd: &Path, timeout: Duration) -> Result<(Option<ExitStatus>, bool, String)> {
    let mut child = shell(command)
        .current_dir(cwd)
        .env("CI", "true")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("failed to start `{command}` in {}", cwd.display()))?;
    let stdout = child.stdout.take().context("child stdout")?;
    let stderr = child.stderr.take().context("child stderr")?;
    let captured = Mutex::new(Captured::default());
    let mut pumps = std::pin::pin!(async { tokio::join!(pump(stdout, &captured), pump(stderr, &captured)) });
    let mut pumps_done = false;
    let deadline = tokio::time::Instant::now() + timeout;
    let ended = loop {
        tokio::select! {
            status = child.wait() => break Some(status),
            _ = &mut pumps, if !pumps_done => pumps_done = true,
            _ = tokio::time::sleep_until(deadline) => break None,
        }
    };
    let status = match ended {
        Some(status) => Some(status.with_context(|| format!("waiting for `{command}`"))?),
        None => {
            kill_tree(&mut child).await;
            None
        }
    };
    if !pumps_done {
        // Something the command started may still hold its output open;
        // the check itself is over, so stop reading after a short grace.
        let _ = tokio::time::timeout(DRAIN_GRACE, &mut pumps).await;
    }
    let output = captured.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).tail();
    Ok((status, status.is_none(), output))
}

async fn kill_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        #[cfg(windows)]
        let mut killer = {
            let mut c = tokio::process::Command::new("taskkill");
            c.args(["/T", "/F", "/PID", &pid.to_string()]);
            c
        };
        #[cfg(not(windows))]
        let mut killer = {
            let mut c = tokio::process::Command::new("kill");
            c.args(["-s", "KILL", "--", &format!("-{pid}")]);
            c
        };
        let _ = killer.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().await;
    }
    let _ = child.kill().await;
}

async fn pump(mut reader: impl AsyncRead + Unpin, sink: &Mutex<Captured>) {
    let mut buffer = [0u8; 8192];
    while let Ok(n) = reader.read(&mut buffer).await {
        if n == 0 {
            break;
        }
        sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(&buffer[..n]);
    }
}

/// Combined stdout and stderr in arrival order. Only the tail is ever
/// returned, so the front is dropped past `CAPTURE_LIMIT_BYTES`, counting
/// the lines it held.
#[derive(Default)]
struct Captured {
    bytes: Vec<u8>,
    dropped_lines: usize,
}

impl Captured {
    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > CAPTURE_LIMIT_BYTES {
            let cut = self.bytes.len() - CAPTURE_LIMIT_BYTES / 2;
            self.dropped_lines += self.bytes[..cut].iter().filter(|&&b| b == b'\n').count();
            self.bytes.drain(..cut);
        }
    }

    fn tail(&self) -> String {
        tail(&String::from_utf8_lossy(&self.bytes), self.dropped_lines)
    }
}

/// The last `TAIL_LINES` lines of `text`, at most `TAIL_CHARS` characters,
/// after a line saying how many earlier lines were cut when any were.
fn tail(text: &str, already_cut: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut kept: Vec<String> = Vec::new();
    let mut chars = 0;
    for line in lines.iter().rev() {
        if kept.len() == TAIL_LINES {
            break;
        }
        let len = line.chars().count() + 1;
        if chars + len > TAIL_CHARS {
            if kept.is_empty() {
                let skip = line.chars().count().saturating_sub(TAIL_CHARS);
                kept.push(line.chars().skip(skip).collect());
            }
            break;
        }
        chars += len;
        kept.push((*line).to_string());
    }
    kept.reverse();
    let cut = already_cut + lines.len() - kept.len();
    let body = kept.join("\n");
    if cut > 0 {
        format!("[{cut} earlier lines cut]\n{body}")
    } else {
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_joins_running_ones_only_when_memory_holds_them_all() {
        assert!(has_room(0, 1900, 0), "the first check always starts");
        assert!(!has_room(1, 1900, 3799));
        assert!(has_room(1, 1900, 3800));
        assert!(!has_room(2, 1900, 3800));
        assert!(has_room(1, 0, 0), "a zero reserve disables the memory check");
    }

    /// The count must not depend on which slot is free: slot 0 opening up
    /// while slot 1 is still held is one running check, not none.
    #[test]
    fn try_slot_counts_every_held_slot_and_takes_nothing_without_room() {
        let dir = std::env::temp_dir().join(format!("pact-try-slot-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let alone = |running: usize| running == 0;

        let first = try_slot(&dir, 2, alone).unwrap().expect("nothing is running");
        assert!(try_slot(&dir, 2, alone).unwrap().is_none(), "no room beside the first");
        let second = try_slot(&dir, 2, |_| true).unwrap().expect("a slot is free and there is room");
        assert!(try_slot(&dir, 2, |_| true).unwrap().is_none(), "both slots are held");
        drop(first);
        assert!(try_slot(&dir, 2, alone).unwrap().is_none(), "slot 0 is free but slot 1 still runs a check");
        drop(second);
        assert!(try_slot(&dir, 2, alone).unwrap().is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tail_stops_at_the_character_cap_and_counts_lines_dropped_before_it() {
        let wide: String = (1..=10).map(|i| format!("{i}{}\n", "x".repeat(4_999))).collect();
        let out = tail(&wide, 3);
        assert!(out.starts_with("[10 earlier lines cut]\n8x"), "7 cut by the cap plus 3 dropped earlier: {}", &out[..40]);
        assert!(out.chars().count() <= TAIL_CHARS + 40);

        let one_huge_line = "y".repeat(TAIL_CHARS * 2);
        assert_eq!(tail(&one_huge_line, 0).chars().count(), TAIL_CHARS);
        assert_eq!(tail("ok\n", 0), "ok");
    }
}
