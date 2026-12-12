use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub(crate) const MANAGED_PARENT: &str = "ZRUN_STATS_MANAGED_PARENT";
const LOCAL_FILE: &str = "local-stats.json";

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Serialize)]
pub(crate) struct Counters {
    pub(crate) started: u64,
    pub(crate) memory_hits: u64,
    pub(crate) valkey_hits: u64,
    pub(crate) coalesced: u64,
    pub(crate) queued: u64,
    pub(crate) active: u64,
}

impl Counters {
    fn add(&mut self, other: Self) {
        self.started = self.started.saturating_add(other.started);
        self.memory_hits = self.memory_hits.saturating_add(other.memory_hits);
        self.valkey_hits = self.valkey_hits.saturating_add(other.valkey_hits);
        self.coalesced = self.coalesced.saturating_add(other.coalesced);
        self.queued = self.queued.saturating_add(other.queued);
        self.active = self.active.saturating_add(other.active);
    }
}

struct LocalStats {
    path: PathBuf,
    pending: PathBuf,
    lock: PathBuf,
}

impl LocalStats {
    fn update(&self, change: impl FnOnce(&mut Counters)) -> io::Result<()> {
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.lock)?;
        if !lock.metadata()?.is_file() {
            return Err(io::Error::other("invalid local stats lock"));
        }
        lock.lock()?;
        let mut counters = match read_snapshot(&self.path) {
            Ok(counters) => counters,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Counters::default(),
            Err(error) => return Err(error),
        };
        change(&mut counters);
        // A terminated writer can leave the temporary file. The lock
        // makes removing it and replacing the snapshot safe across CLI processes.
        match fs::remove_file(&self.pending) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        write_snapshot(&self.path, &self.pending, &counters)
    }
}

fn local_stats() -> Option<&'static LocalStats> {
    static LOCAL: OnceLock<Option<LocalStats>> = OnceLock::new();
    LOCAL
        .get_or_init(|| {
            let managed = std::env::var(MANAGED_PARENT)
                .ok()
                .and_then(|pid| pid.parse::<u32>().ok());
            if managed == Some(std::os::unix::process::parent_id()) {
                return None;
            }
            let directory = stats_directory().ok()?;
            let path = directory.join(LOCAL_FILE);
            Some(LocalStats {
                pending: path.with_extension("tmp"),
                lock: path.with_extension("lock"),
                path,
            })
        })
        .as_ref()
}

pub(crate) fn add_local(counters: Counters) -> bool {
    counters != Counters::default()
        && local_stats().is_some_and(|stats| stats.update(|total| total.add(counters)).is_ok())
}

pub(crate) fn started_local() -> bool {
    add_local(Counters {
        started: 1,
        ..Counters::default()
    })
}

pub(crate) fn exec(mut command: std::process::Command) -> io::Error {
    use std::os::unix::process::CommandExt;
    // exec keeps the PID and terminal signal behavior. Record before it
    // replaces zrun and roll back when exec returns an error.
    let counted = started_local();
    let error = command.exec();
    if counted && let Some(stats) = local_stats() {
        let _ = stats.update(|total| total.started = total.started.saturating_sub(1));
    }
    error
}

fn stats_directory() -> io::Result<PathBuf> {
    if std::env::var_os("XDG_RUNTIME_DIR").is_some() {
        return crate::mcp::runtime_directory();
    }
    // SAFETY: geteuid reads the process effective UID and has no arguments.
    let uid = unsafe { libc::geteuid() };
    crate::mcp::runtime_subdirectory(Path::new("/run/user").join(uid.to_string()).as_path())
}

#[derive(Deserialize, Serialize)]
struct Snapshot {
    start_ticks: u64,
    counters: Counters,
}

fn process_start(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    // Field 22 follows state (field 3) and 18 intervening fields.
    fields.nth(18)?.parse().ok()
}

fn read_snapshot<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("invalid stats snapshot"));
    }
    serde_json::from_reader(io::BufReader::new(file.take(4096))).map_err(io::Error::other)
}

fn write_snapshot(path: &Path, pending: &Path, snapshot: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(snapshot).map_err(io::Error::other)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(pending)?;
    let result = file
        .write_all(&bytes)
        .and_then(|()| fs::rename(pending, path));
    if result.is_err() {
        let _ = fs::remove_file(pending);
    }
    result
}

pub(crate) struct Publisher {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Publisher {
    pub(crate) fn start(read: impl Fn() -> Counters + Send + 'static) -> io::Result<Self> {
        let directory = stats_directory()?;
        let pid = std::process::id();
        let start_ticks = process_start(pid)
            .ok_or_else(|| io::Error::other("missing broker process identity"))?;
        let path = directory.join(format!("stats-{pid}-{start_ticks}.json"));
        let pending = path.with_extension("tmp");
        let mut snapshot = Snapshot {
            start_ticks,
            counters: Counters::default(),
        };
        let (stop, receive) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("zrun-stats".into())
            .spawn(move || {
                let mut published = None;
                loop {
                    snapshot.counters = read();
                    if published != Some(snapshot.counters)
                        && write_snapshot(&path, &pending, &snapshot).is_ok()
                    {
                        published = Some(snapshot.counters);
                    }
                    if receive.recv_timeout(Duration::from_secs(1))
                        != Err(RecvTimeoutError::Timeout)
                    {
                        break;
                    }
                }
                let _ = fs::remove_file(path);
            })?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(crate) fn print() -> io::Result<()> {
    let mut brokers = 0;
    let directory = stats_directory()?;
    let local: Counters = read_snapshot(&directory.join(LOCAL_FILE)).unwrap_or_default();
    let mut total = local;
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((identity, extension)) = name
            .to_str()
            .and_then(|name| name.strip_prefix("stats-"))
            .and_then(|name| name.rsplit_once('.'))
        else {
            continue;
        };
        let Some((pid, start_ticks)) = identity
            .split_once('-')
            .and_then(|(pid, ticks)| Some((pid.parse::<u32>().ok()?, ticks.parse::<u64>().ok()?)))
        else {
            continue;
        };
        if !matches!(extension, "json" | "tmp") || !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        if process_start(pid) != Some(start_ticks) {
            let _ = fs::remove_file(path);
            continue;
        }
        if extension != "json" {
            continue;
        }
        let Ok(snapshot) = read_snapshot::<Snapshot>(&path) else {
            continue;
        };
        if snapshot.start_ticks != start_ticks {
            continue;
        }
        total.add(snapshot.counters);
        brokers += 1;
    }
    let mut out = io::stdout().lock();
    serde_json::to_writer(
        &mut out,
        &serde_json::json!({
            "version": 1,
            "brokers": brokers,
            "local_started": local.started,
            "avoided": total.memory_hits.saturating_add(total.valkey_hits).saturating_add(total.coalesced),
            "counters": total,
        }),
    )?;
    writeln!(out)
}
