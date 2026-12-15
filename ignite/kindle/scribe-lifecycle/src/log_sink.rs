//! U1B.1a: RAM-first, bounded diagnostics.
//!
//! Ignoring write errors (U1B.1) prevents panics but not *blocking*: a write to a FUSE file on
//! `/mnt/us` waits for fsp, which may be mid-transition to USB drive mode. Every host log line is
//! written from LIPC callbacks (load/go/pause/unload, powerd relays) and the child prints during its
//! SIGTERM shutdown, so storage-backed logging sat on the shutdown-critical path.
//!
//! Design (no thread, no polling, bounded memory):
//! - While the host runs, the host log and the child's stdout/stderr go to files in a private
//!   tmpfs directory (`/dev/shm/ignite-logs`). Appends there never touch storage.
//! - Each RAM file has a byte budget per session; when exhausted, one marker line is written and
//!   further output is dropped (host: here; child: `IGNITE_STDIO_BUDGET_BYTES` in scribe-app).
//! - RAM content moves to the persistent `/mnt/us/scribe-app/logs/*` files only outside the
//!   shutdown-critical path: after the unload acknowledgment (child already reaped) and at the next
//!   host startup (recovering a crashed or unpersisted session). The move renames the RAM file to
//!   `*.flushing` first, so concurrent appends start a fresh file and nothing is lost; a failed
//!   copy leaves `*.flushing` for the next attempt.
//! - Persistent files rotate once (`.1`) above `PERSIST_ROTATE_BYTES`, bounding storage use too.
//! - If the RAM directory is unusable, logging stays on storage exactly as before (logged).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;

pub const DEFAULT_RAM_LOG_DIR: &str = "/dev/shm/ignite-logs";
/// Host lines per session (historical whole-device host log was 70 KB over many sessions).
pub const HOST_LOG_BUDGET: u64 = 512 * 1024;
/// Child stdout+stderr bytes per launch.
pub const CHILD_LOG_BUDGET: u64 = 2 * 1024 * 1024;
/// Rotate a persistent log to `.1` before appending once it exceeds this size.
pub const PERSIST_ROTATE_BYTES: u64 = 4 * 1024 * 1024;
/// Environment variable honored by scribe-app's stdio macros.
pub const STDIO_BUDGET_ENV: &str = "IGNITE_STDIO_BUDGET_BYTES";
const FLUSHING_SUFFIX: &str = ".flushing";

/// One RAM log and its persistent destination.
#[derive(Debug, Clone)]
pub struct RamLog {
    pub ram: PathBuf,
    pub persist: PathBuf,
}

impl RamLog {
    fn flushing(&self) -> PathBuf {
        let mut name = self.ram.as_os_str().to_owned();
        name.push(FLUSHING_SUFFIX);
        PathBuf::from(name)
    }

    /// Move RAM content to storage. Returns bytes persisted. Never called on a shutdown-critical
    /// path; it may block on storage.
    pub fn flush_to_storage(&self) -> Result<u64, String> {
        let flushing = self.flushing();
        // A previous failed flush is persisted first so ordering is preserved.
        let mut total = 0;
        if flushing.exists() {
            total += persist_file(&flushing, &self.persist)?;
        }
        match fs::rename(&self.ram, &flushing) {
            Ok(()) => total += persist_file(&flushing, &self.persist)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("rename {}: {e}", self.ram.display())),
        }
        Ok(total)
    }
}

fn persist_file(source: &Path, persist: &Path) -> Result<u64, String> {
    let bytes = fs::read(source).map_err(|e| format!("read {}: {e}", source.display()))?;
    if !bytes.is_empty() {
        if let Some(parent) = persist.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if fs::metadata(persist).map(|m| m.len()).unwrap_or(0) > PERSIST_ROTATE_BYTES {
            let mut rotated = persist.as_os_str().to_owned();
            rotated.push(".1");
            fs::rename(persist, PathBuf::from(rotated))
                .map_err(|e| format!("rotate {}: {e}", persist.display()))?;
        }
        let mut out = OpenOptions::new()
            .create(true)
            .append(true)
            .open(persist)
            .map_err(|e| format!("open {}: {e}", persist.display()))?;
        out.write_all(&bytes)
            .map_err(|e| format!("write {}: {e}", persist.display()))?;
    }
    fs::remove_file(source).map_err(|e| format!("remove {}: {e}", source.display()))?;
    Ok(bytes.len() as u64)
}

/// Prepared RAM routing for one host session.
#[derive(Debug, Clone)]
pub struct RamLogs {
    pub host: RamLog,
    pub child: RamLog,
}

impl RamLogs {
    /// Validate the private tmpfs directory and persist anything a previous session left behind.
    /// Must be called only while holding the host lock (single live host).
    pub fn prepare(dir: &Path, host_persist: &Path, child_persist: &Path) -> Result<Self, String> {
        crate::runtime_staging::ensure_private_tmpfs_dir(dir).map_err(|e| e.to_string())?;
        let name = |p: &Path| {
            p.file_name()
                .map(PathBuf::from)
                .ok_or_else(|| format!("log path has no file name: {}", p.display()))
        };
        Ok(Self {
            host: RamLog {
                ram: dir.join(name(host_persist)?),
                persist: host_persist.to_owned(),
            },
            child: RamLog {
                ram: dir.join(name(child_persist)?),
                persist: child_persist.to_owned(),
            },
        })
    }

    /// Persist both logs; errors are reported, never fatal.
    pub fn flush(&self) -> Vec<String> {
        let mut report = Vec::new();
        for (label, log) in [("host", &self.host), ("child", &self.child)] {
            match log.flush_to_storage() {
                Ok(bytes) => {
                    report.push(format!("log_persist log={label} status=ok bytes={bytes}"))
                }
                Err(e) => report.push(format!(
                    "log_persist log={label} status=deferred detail={e}"
                )),
            }
        }
        report
    }
}

static HOST_BUDGET: OnceLock<u64> = OnceLock::new();
static HOST_USED: AtomicU64 = AtomicU64::new(0);
static HOST_EXHAUSTED: AtomicBool = AtomicBool::new(false);

/// Enable the per-session byte budget for host lines (RAM route only).
pub fn set_host_budget(bytes: u64) {
    let _ = HOST_BUDGET.set(bytes);
}

#[derive(Debug, PartialEq, Eq)]
pub enum Admission {
    Write,
    /// Budget just ran out: write this marker instead, then drop everything after.
    Marker(String),
    Drop,
}

/// Shared budget arithmetic (also mirrored by scribe-app's stdio).
pub fn admit(used: &AtomicU64, exhausted: &AtomicBool, budget: Option<u64>, len: u64) -> Admission {
    let Some(budget) = budget else {
        return Admission::Write;
    };
    if exhausted.load(Ordering::Relaxed) {
        return Admission::Drop;
    }
    let before = used.fetch_add(len, Ordering::Relaxed);
    if before + len <= budget {
        return Admission::Write;
    }
    if exhausted.swap(true, Ordering::Relaxed) {
        Admission::Drop
    } else {
        Admission::Marker(format!(
            "log_budget_exhausted budget_bytes={budget} further_output=dropped\n"
        ))
    }
}

/// Best-effort host log line. Never panics; on the RAM route never touches storage.
pub fn host_line(log_path: &str, msg: &str) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!("ts={secs} {msg}\n");
    let text = match admit(
        &HOST_USED,
        &HOST_EXHAUSTED,
        HOST_BUDGET.get().copied(),
        line.len() as u64,
    ) {
        Admission::Write => line,
        Admission::Marker(marker) => format!("ts={secs} {marker}"),
        Admission::Drop => return,
    };
    let _ = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .and_then(|mut f: File| f.write_all(text.as_bytes()));
    let mut stdout = io::stdout().lock();
    let _ = stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush());
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dirs {
        shm: PathBuf,
        persist: PathBuf,
    }

    impl Dirs {
        fn new(tag: &str) -> Self {
            let id = format!("ignite-u1b1a-log-{tag}-{}", std::process::id());
            let shm = PathBuf::from("/dev/shm").join(&id);
            let persist = std::env::temp_dir().join(format!("{id}-persist"));
            let _ = fs::remove_dir_all(&shm);
            let _ = fs::remove_dir_all(&persist);
            fs::create_dir_all(&shm).unwrap();
            Self { shm, persist }
        }
        fn logs(&self) -> RamLogs {
            RamLogs::prepare(
                &self.shm.join("logs"),
                &self.persist.join("lifecycle-host.log"),
                &self.persist.join("scribe-app.child.log"),
            )
            .unwrap()
        }
    }

    impl Drop for Dirs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.shm);
            let _ = fs::remove_dir_all(&self.persist);
        }
    }

    fn append(path: &Path, text: &str) {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    #[test]
    fn ram_logs_persist_in_order_and_ram_is_emptied() {
        let d = Dirs::new("order");
        let logs = d.logs();
        assert_eq!(
            fs::metadata(d.shm.join("logs"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        append(&logs.host.ram, "a\n");
        append(&logs.child.ram, "child-1\n");
        let report = logs.flush();
        assert!(report.iter().all(|r| r.contains("status=ok")), "{report:?}");
        append(&logs.host.ram, "b\n");
        logs.flush();
        assert_eq!(fs::read_to_string(&logs.host.persist).unwrap(), "a\nb\n");
        assert_eq!(
            fs::read_to_string(&logs.child.persist).unwrap(),
            "child-1\n"
        );
        assert!(!logs.host.ram.exists());
    }

    #[test]
    fn unavailable_storage_keeps_ram_content_for_the_next_flush() {
        let d = Dirs::new("unavail");
        let logs = d.logs();
        append(&logs.host.ram, "first\n");
        // Persist destination's parent is a regular file: create/open fail like a vanished mount.
        fs::create_dir_all(d.persist.parent().unwrap()).unwrap();
        fs::write(&d.persist, b"not a directory").unwrap();
        let report = logs.flush();
        assert!(report[0].contains("status=deferred"), "{report:?}");
        assert!(logs.host.flushing().exists(), "content retained in RAM");
        append(&logs.host.ram, "second\n");
        // Storage returns.
        fs::remove_file(&d.persist).unwrap();
        logs.flush();
        assert_eq!(
            fs::read_to_string(&logs.host.persist).unwrap(),
            "first\nsecond\n"
        );
        assert!(!logs.host.flushing().exists());
    }

    #[test]
    fn persistent_log_rotates_once_above_the_cap() {
        let d = Dirs::new("rotate");
        let logs = d.logs();
        fs::create_dir_all(&d.persist).unwrap();
        let big = vec![b'x'; (PERSIST_ROTATE_BYTES + 1) as usize];
        fs::write(&logs.child.persist, &big).unwrap();
        append(&logs.child.ram, "new\n");
        logs.flush();
        assert_eq!(fs::read_to_string(&logs.child.persist).unwrap(), "new\n");
        let rotated = d.persist.join("scribe-app.child.log.1");
        assert_eq!(fs::metadata(rotated).unwrap().len(), big.len() as u64);
    }

    #[test]
    fn unsafe_ram_dir_is_refused() {
        let d = Dirs::new("unsafe");
        let dir = d.shm.join("logs");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            RamLogs::prepare(&dir, &d.persist.join("h.log"), &d.persist.join("c.log")).is_err()
        );
    }

    #[test]
    fn budget_writes_one_marker_then_drops() {
        let used = AtomicU64::new(0);
        let exhausted = AtomicBool::new(false);
        assert_eq!(admit(&used, &exhausted, None, 10_000), Admission::Write);
        assert_eq!(admit(&used, &exhausted, Some(10), 6), Admission::Write);
        assert!(matches!(
            admit(&used, &exhausted, Some(10), 6),
            Admission::Marker(_)
        ));
        assert_eq!(admit(&used, &exhausted, Some(10), 1), Admission::Drop);
    }

    use std::os::unix::fs::PermissionsExt;
}
