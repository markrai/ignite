//! U1B.1: storage-independent executable residency.
//!
//! The production host and child were executed straight from `/mnt/us` (FUSE `fsp` over the
//! user-store vfat). Their clean text pages are file-backed and reclaimable; once evicted (or
//! invalidated by FUSE) a later instruction fetch must re-read them from `/mnt/us`. When USB drive
//! mode makes the user store unavailable, that fault cannot be satisfied and the kernel delivers
//! SIGBUS. Staging verified copies of both executables in a private tmpfs generation directory
//! and re-executing the host from there (same PID, so appmgrd's parent relation is unchanged)
//! removes that executable dependency. It does not make data on `/mnt/us` available.
//!
//! Layout (root-owned, 0700, on tmpfs):
//!
//! ```text
//! RUNTIME_DIR/.stage.lock                      exclusive staging lock (flock)
//! RUNTIME_DIR/tmp.<pid>.<nanos>/               in-progress staging; never executed
//! RUNTIME_DIR/gen-<life16>-<app16>/            published generation (atomic rename)
//!     scribe-lifecycle  scribe-app  (0500)
//!     MANIFEST          (0400, canonical, written before publication)
//!     .lease            (shared flock held by every host running this generation)
//! ```
//!
//! Invariants:
//! - A generation directory exists only after both copies were written, re-read from tmpfs and
//!   matched against the digests of two independent reads of the installed sources. Interrupted
//!   staging leaves only `tmp.*`, which is never executed and is removed by the next stager.
//! - A generation is reused only when both staged files are byte-for-byte identical to the
//!   installed sources at this launch (streamed comparison) and its manifest/name/modes are
//!   canonical. Hashing is needed only when a new generation is published.
//! - Lifecycle and application are always taken from the same generation (no mixed versions).
//! - Generations are content addressed; a changed installation selects a new generation.
//! - Generations whose `.lease` is held are never removed; all others are removed before a new
//!   copy is made, bounding peak tmpfs use.
//! - Nothing is written outside the runtime directory; tmpfs content vanishes at reboot.

use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const DEFAULT_RUNTIME_DIR: &str = "/dev/shm/ignite-runtime";
pub const STAGED_LIFECYCLE_NAME: &str = "scribe-lifecycle";
pub const STAGED_APP_NAME: &str = "scribe-app";
pub const MANIFEST_NAME: &str = "MANIFEST";
pub const LEASE_NAME: &str = ".lease";
const STAGE_LOCK_NAME: &str = ".stage.lock";
const GENERATION_PREFIX: &str = "gen-";
const TMP_PREFIX: &str = "tmp.";
const MANIFEST_HEADER: &str = "ignite-runtime-generation-v1";
/// Upper bound for one staged executable (current release: 8.6 MB app, 0.7 MB lifecycle).
pub const EXECUTABLE_MAX_BYTES: u64 = 64 * 1024 * 1024;
const COPY_BUFFER: usize = 64 * 1024;
const LOCK_WAIT: Duration = Duration::from_secs(5);
const LOCK_POLL: Duration = Duration::from_millis(25);
const TMPFS_MAGIC: i64 = 0x0102_1994;

#[derive(Debug)]
pub enum StageError {
    /// Runtime directory is missing, not tmpfs, not private, not owned by us or a symlink.
    UnsafeRuntimeDir(String),
    /// Another stager held the lock past the bounded wait.
    Busy,
    /// Installed source missing, unreadable, unbounded, not a regular file, or changed during
    /// staging (e.g. storage unavailable or an install in progress).
    Source(String),
    /// Staged copy did not match the source digest.
    Verification(String),
    Io(String),
}

impl StageError {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::UnsafeRuntimeDir(_) => "unsafe_runtime_dir",
            Self::Busy => "staging_busy",
            Self::Source(_) => "source_unavailable",
            Self::Verification(_) => "verification_failed",
            Self::Io(_) => "io",
        }
    }
}

impl fmt::Display for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsafeRuntimeDir(d) => write!(f, "unsafe runtime dir: {d}"),
            Self::Busy => write!(f, "staging lock busy"),
            Self::Source(d) => write!(f, "source: {d}"),
            Self::Verification(d) => write!(f, "verification: {d}"),
            Self::Io(d) => write!(f, "io: {d}"),
        }
    }
}

fn io_err(action: &str, error: io::Error) -> StageError {
    StageError::Io(format!("{action}: {error}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceDigest {
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageOutcome {
    /// A verified generation for these exact digests already existed.
    Reused,
    /// A new generation was copied, verified and published.
    Published,
}

impl StageOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reused => "reused",
            Self::Published => "published",
        }
    }
}

/// A verified generation plus the shared lease that keeps it from being collected.
#[derive(Debug)]
pub struct StagedRuntime {
    pub generation: PathBuf,
    pub lifecycle: PathBuf,
    pub app: PathBuf,
    pub lifecycle_digest: SourceDigest,
    pub app_digest: SourceDigest,
    pub outcome: StageOutcome,
    pub removed_generations: usize,
    pub removed_partials: usize,
    pub elapsed: Duration,
    /// Shared flock on `generation/.lease`. Must stay open for the host's lifetime (it is
    /// inherited across the re-exec).
    pub lease: File,
}

/// Stage `lifecycle_src` and `app_src` into `runtime_dir`.
pub fn stage(
    runtime_dir: &Path,
    lifecycle_src: &Path,
    app_src: &Path,
) -> Result<StagedRuntime, StageError> {
    let started = Instant::now();
    ensure_private_tmpfs_dir(runtime_dir)?;
    // Canonical paths so the re-exec'd host can compare /proc/self/exe exactly.
    let runtime_dir = &fs::canonicalize(runtime_dir).map_err(|e| io_err("canonicalize", e))?;
    let _lock = acquire_stage_lock(runtime_dir)?;
    let removed_partials = remove_partials(runtime_dir);

    // Relaunch path: an existing generation whose bytes equal the installed sources exactly
    // (streamed byte comparison; no hashing, so the common launch costs one read of the sources).
    let reusable = find_identical_generation(runtime_dir, lifecycle_src, app_src)?;
    let mut removed_generations = 0;
    let (generation, lifecycle_digest, app_digest, outcome) = match reusable {
        Some((generation, lifecycle_digest, app_digest)) => (
            generation,
            lifecycle_digest,
            app_digest,
            StageOutcome::Reused,
        ),
        None => {
            // Collect every unleased generation before copying, so peak tmpfs use is one new
            // generation plus any generation still executing.
            removed_generations += remove_unleased_generations(runtime_dir, None);
            // Pass 1: digests of the installed sources select the generation name.
            let lifecycle_digest = digest_source(lifecycle_src, "lifecycle")?;
            let app_digest = digest_source(app_src, "application")?;
            let generation = runtime_dir.join(generation_name(&lifecycle_digest, &app_digest));
            if fs::symlink_metadata(&generation).is_ok() {
                // Same digests but not byte-identical/valid, and still leased by a running host.
                return Err(StageError::Verification(
                    "leased generation does not match the installed executables".into(),
                ));
            }
            publish_generation(
                runtime_dir,
                &generation,
                &manifest_text(&lifecycle_digest, &app_digest),
                (lifecycle_src, &lifecycle_digest),
                (app_src, &app_digest),
            )?;
            (
                generation,
                lifecycle_digest,
                app_digest,
                StageOutcome::Published,
            )
        }
    };
    let keep = generation
        .file_name()
        .map(|n| n.to_string_lossy().into_owned());
    removed_generations += remove_unleased_generations(runtime_dir, keep.as_deref());

    let lease = take_shared_lease(&generation)?;
    Ok(StagedRuntime {
        lifecycle: generation.join(STAGED_LIFECYCLE_NAME),
        app: generation.join(STAGED_APP_NAME),
        generation,
        lifecycle_digest,
        app_digest,
        outcome,
        removed_generations,
        removed_partials,
        elapsed: started.elapsed(),
        lease,
    })
}

/// Verify, after re-exec, that the staged host is running inside a published generation and that
/// the inherited lease descriptor is that generation's lease.
pub fn validate_handoff(
    generation: &Path,
    running_exe: &Path,
    child: &Path,
    lease_fd: i32,
) -> Result<(), String> {
    if running_exe != generation.join(STAGED_LIFECYCLE_NAME) {
        return Err(format!(
            "running executable {} is not the staged lifecycle",
            running_exe.display()
        ));
    }
    if child != generation.join(STAGED_APP_NAME) {
        return Err(format!(
            "child {} is not the staged application",
            child.display()
        ));
    }
    let lease_meta = fs::symlink_metadata(generation.join(LEASE_NAME))
        .map_err(|e| format!("lease missing: {e}"))?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(lease_fd, &mut st) } != 0 {
        return Err(format!(
            "lease fd {lease_fd} invalid: {}",
            io::Error::last_os_error()
        ));
    }
    if st.st_dev as u64 != lease_meta.dev() || st.st_ino as u64 != lease_meta.ino() {
        return Err("lease fd does not refer to the generation lease".into());
    }
    // The child must not inherit the lease.
    set_cloexec(lease_fd, true).map_err(|e| format!("lease cloexec: {e}"))?;
    Ok(())
}

pub fn set_cloexec(fd: i32, enabled: bool) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let next = if enabled {
        flags | libc::FD_CLOEXEC
    } else {
        flags & !libc::FD_CLOEXEC
    };
    if unsafe { libc::fcntl(fd, libc::F_SETFD, next) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn generation_name(lifecycle: &SourceDigest, app: &SourceDigest) -> String {
    format!(
        "{GENERATION_PREFIX}{}-{}",
        &lifecycle.sha256[..16],
        &app.sha256[..16]
    )
}

pub fn manifest_text(lifecycle: &SourceDigest, app: &SourceDigest) -> String {
    format!(
        "{MANIFEST_HEADER}\n\
         lifecycle_bytes={}\nlifecycle_sha256={}\n\
         app_bytes={}\napp_sha256={}\n",
        lifecycle.bytes, lifecycle.sha256, app.bytes, app.sha256
    )
}

fn euid() -> u32 {
    unsafe { libc::geteuid() }
}

pub(crate) fn ensure_private_tmpfs_dir(dir: &Path) -> Result<(), StageError> {
    let parent = dir
        .parent()
        .ok_or_else(|| StageError::UnsafeRuntimeDir("runtime dir has no parent".into()))?;
    let parent_meta = fs::metadata(parent)
        .map_err(|e| StageError::UnsafeRuntimeDir(format!("parent {}: {e}", parent.display())))?;
    if !parent_meta.is_dir() {
        return Err(StageError::UnsafeRuntimeDir(
            "parent is not a directory".into(),
        ));
    }
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(StageError::UnsafeRuntimeDir(format!("create: {e}"))),
    }
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| StageError::UnsafeRuntimeDir(format!("lstat: {e}")))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(StageError::UnsafeRuntimeDir("not a real directory".into()));
    }
    if meta.uid() != euid() {
        return Err(StageError::UnsafeRuntimeDir(format!(
            "owned by uid {} not {}",
            meta.uid(),
            euid()
        )));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(StageError::UnsafeRuntimeDir(format!(
            "mode {:o} is not private",
            meta.mode() & 0o7777
        )));
    }
    let fs_type =
        statfs_type(dir).map_err(|e| StageError::UnsafeRuntimeDir(format!("statfs: {e}")))?;
    if fs_type != TMPFS_MAGIC {
        return Err(StageError::UnsafeRuntimeDir(format!(
            "filesystem type {fs_type:#x} is not tmpfs"
        )));
    }
    Ok(())
}

fn statfs_type(path: &Path) -> io::Result<i64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)]
    Ok(st.f_type as i64)
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

fn try_flock(file: &File, operation: i32) -> io::Result<bool> {
    if unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(false)
    } else {
        Err(error)
    }
}

fn acquire_stage_lock(dir: &Path) -> Result<File, StageError> {
    let file = open_lock_file(&dir.join(STAGE_LOCK_NAME)).map_err(|e| io_err("stage lock", e))?;
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        if try_flock(&file, libc::LOCK_EX).map_err(|e| io_err("stage flock", e))? {
            return Ok(file);
        }
        if Instant::now() >= deadline {
            return Err(StageError::Busy);
        }
        std::thread::sleep(LOCK_POLL);
    }
}

fn remove_partials(dir: &Path) -> usize {
    let mut removed = 0;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(TMP_PREFIX)
                && fs::remove_dir_all(entry.path()).is_ok()
            {
                removed += 1;
            }
        }
    }
    removed
}

/// True when no host holds this generation's lease (or the lease file is missing).
fn lease_is_free(generation: &Path) -> bool {
    let path = generation.join(LEASE_NAME);
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
    {
        Ok(file) => matches!(try_flock(&file, libc::LOCK_EX), Ok(true)),
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

fn remove_unleased_generations(dir: &Path, keep: Option<&str>) -> usize {
    let mut removed = 0;
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(GENERATION_PREFIX) || Some(name.as_str()) == keep {
            continue;
        }
        let path = entry.path();
        // Exclusive probe holds the lock until the directory is gone; a host that arrives later
        // must first take the stage lock, which we hold.
        if lease_is_free(&path) && fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

struct Identity {
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    ino: u64,
    dev: u64,
}

fn identity(meta: &fs::Metadata) -> Identity {
    Identity {
        len: meta.len(),
        mtime: (meta.mtime(), meta.mtime_nsec()),
        ctime: (meta.ctime(), meta.ctime_nsec()),
        ino: meta.ino(),
        dev: meta.dev(),
    }
}

fn same_identity(a: &Identity, b: &Identity) -> bool {
    a.len == b.len && a.mtime == b.mtime && a.ctime == b.ctime && a.ino == b.ino && a.dev == b.dev
}

fn open_source(path: &Path, label: &str) -> Result<(File, Identity), StageError> {
    // O_NONBLOCK: a FIFO or device planted at the source path must not block the launch; it is
    // refused below. Regular-file reads ignore the flag.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| StageError::Source(format!("{label} {}: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| StageError::Source(format!("{label} fstat: {e}")))?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > EXECUTABLE_MAX_BYTES {
        return Err(StageError::Source(format!(
            "{label} is not a bounded regular file ({} bytes)",
            meta.len()
        )));
    }
    Ok((file, identity(&meta)))
}

/// Stream `source` through SHA-256, optionally teeing into `sink`, and confirm the source did not
/// change while being read.
fn stream_source(
    path: &Path,
    label: &str,
    mut sink: Option<&mut File>,
) -> Result<SourceDigest, StageError> {
    let (mut file, before) = open_source(path, label)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; COPY_BUFFER];
    let mut total = 0_u64;
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|e| StageError::Source(format!("{label} read: {e}")))?;
        if count == 0 {
            break;
        }
        total += count as u64;
        if total > EXECUTABLE_MAX_BYTES {
            return Err(StageError::Source(format!("{label} exceeds bound")));
        }
        hasher.update(&buffer[..count]);
        if let Some(out) = sink.as_deref_mut() {
            out.write_all(&buffer[..count])
                .map_err(|e| io_err("staged write", e))?;
        }
    }
    let after = identity(
        &file
            .metadata()
            .map_err(|e| StageError::Source(format!("{label} fstat: {e}")))?,
    );
    if total != before.len || !same_identity(&before, &after) {
        return Err(StageError::Source(format!(
            "{label} changed while being read"
        )));
    }
    // The installed copy's page cache is not needed after staging; let it be reclaimed early.
    unsafe {
        libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
    Ok(SourceDigest {
        bytes: total,
        sha256: hex(&hasher.finalize()),
    })
}

pub fn digest_source(path: &Path, label: &str) -> Result<SourceDigest, StageError> {
    stream_source(path, label, None)
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 15) as usize] as char);
    }
    out
}

/// Parse a canonical manifest; any deviation from the exact rendering is rejected.
fn parse_manifest(text: &str) -> Option<(SourceDigest, SourceDigest)> {
    let mut lines = text.lines();
    if lines.next()? != MANIFEST_HEADER {
        return None;
    }
    let mut value = |key: &str| lines.next()?.strip_prefix(key).map(str::to_owned);
    let lifecycle = SourceDigest {
        bytes: value("lifecycle_bytes=")?.parse().ok()?,
        sha256: value("lifecycle_sha256=")?,
    };
    let app = SourceDigest {
        bytes: value("app_bytes=")?.parse().ok()?,
        sha256: value("app_sha256=")?,
    };
    (manifest_text(&lifecycle, &app) == text).then_some((lifecycle, app))
}

/// Structure check of a published generation; returns its recorded digests.
fn generation_structure(generation: &Path) -> Option<(SourceDigest, SourceDigest)> {
    let meta = fs::symlink_metadata(generation).ok()?;
    if !meta.is_dir() || meta.uid() != euid() || meta.mode() & 0o077 != 0 {
        return None;
    }
    let (lifecycle, app) =
        parse_manifest(&fs::read_to_string(generation.join(MANIFEST_NAME)).ok()?)?;
    let name = generation.file_name()?.to_string_lossy().into_owned();
    if name != generation_name(&lifecycle, &app) {
        return None;
    }
    for (file, digest) in [(STAGED_LIFECYCLE_NAME, &lifecycle), (STAGED_APP_NAME, &app)] {
        let staged = fs::symlink_metadata(generation.join(file)).ok()?;
        if !staged.is_file()
            || staged.uid() != euid()
            || staged.mode() & 0o7777 != 0o500
            || staged.len() != digest.bytes
        {
            return None;
        }
    }
    Some((lifecycle, app))
}

/// Find a structurally valid generation whose staged executables are byte-identical to the
/// installed sources. Source read failures are fatal (storage unavailable); generation read
/// failures only disqualify that generation.
fn find_identical_generation(
    runtime_dir: &Path,
    lifecycle_src: &Path,
    app_src: &Path,
) -> Result<Option<(PathBuf, SourceDigest, SourceDigest)>, StageError> {
    let (_, lifecycle_id) = open_source(lifecycle_src, "lifecycle")?;
    let (_, app_id) = open_source(app_src, "application")?;
    let mut candidates: Vec<PathBuf> = fs::read_dir(runtime_dir)
        .map_err(|e| io_err("read runtime dir", e))?
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(GENERATION_PREFIX)
        })
        .map(|e| e.path())
        .collect();
    candidates.sort();
    for generation in candidates {
        let Some((lifecycle, app)) = generation_structure(&generation) else {
            continue;
        };
        if lifecycle.bytes != lifecycle_id.len || app.bytes != app_id.len {
            continue;
        }
        if same_bytes(
            lifecycle_src,
            &generation.join(STAGED_LIFECYCLE_NAME),
            "lifecycle",
        )? && same_bytes(app_src, &generation.join(STAGED_APP_NAME), "application")?
        {
            return Ok(Some((generation, lifecycle, app)));
        }
    }
    Ok(None)
}

/// Streamed exact comparison of an installed source with a staged copy.
fn same_bytes(src: &Path, staged: &Path, label: &str) -> Result<bool, StageError> {
    let (mut source, before) = open_source(src, label)?;
    let Ok(mut copy) = File::open(staged) else {
        return Ok(false);
    };
    let mut a = vec![0_u8; COPY_BUFFER];
    let mut b = vec![0_u8; COPY_BUFFER];
    let mut total = 0_u64;
    let identical = loop {
        let count = source
            .read(&mut a)
            .map_err(|e| StageError::Source(format!("{label} read: {e}")))?;
        if count == 0 {
            // Staged copy must also be at EOF.
            break matches!(copy.read(&mut b[..1]), Ok(0));
        }
        total += count as u64;
        if total > EXECUTABLE_MAX_BYTES || copy.read_exact(&mut b[..count]).is_err() {
            break false;
        }
        if a[..count] != b[..count] {
            break false;
        }
    };
    let after = identity(
        &source
            .metadata()
            .map_err(|e| StageError::Source(format!("{label} fstat: {e}")))?,
    );
    if !same_identity(&before, &after) {
        return Err(StageError::Source(format!(
            "{label} changed while being read"
        )));
    }
    if identical && total != before.len {
        return Ok(false);
    }
    unsafe {
        libc::posix_fadvise(source.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
    Ok(identical)
}

fn publish_generation(
    runtime_dir: &Path,
    generation: &Path,
    manifest: &str,
    lifecycle: (&Path, &SourceDigest),
    app: (&Path, &SourceDigest),
) -> Result<(), StageError> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = runtime_dir.join(format!("{TMP_PREFIX}{}.{nanos}", std::process::id()));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&tmp)
        .map_err(|e| io_err("create staging dir", e))?;
    let result = (|| {
        for (name, (src, expected)) in [(STAGED_LIFECYCLE_NAME, lifecycle), (STAGED_APP_NAME, app)]
        {
            copy_verified(src, &tmp.join(name), expected, name)?;
        }
        write_private(&tmp.join(MANIFEST_NAME), manifest.as_bytes(), 0o400)?;
        write_private(&tmp.join(LEASE_NAME), b"", 0o600)?;
        #[cfg(test)]
        test_hooks::maybe_interrupt_before_publish()?;
        fs::rename(&tmp, generation).map_err(|e| io_err("publish rename", e))
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    result
}

fn write_private(path: &Path, bytes: &[u8], mode: u32) -> Result<(), StageError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| io_err("create", e))?;
    file.write_all(bytes).map_err(|e| io_err("write", e))?;
    file.set_permissions(fs::Permissions::from_mode(mode))
        .map_err(|e| io_err("chmod", e))?;
    Ok(())
}

/// Pass 2 (copy + digest) must equal pass 1; pass 3 re-reads the staged bytes from tmpfs.
fn copy_verified(
    src: &Path,
    dst: &Path,
    expected: &SourceDigest,
    label: &str,
) -> Result<(), StageError> {
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dst)
        .map_err(|e| io_err("create staged executable", e))?;
    let copied = stream_source(src, label, Some(&mut out))?;
    if &copied != expected {
        return Err(StageError::Source(format!(
            "{label} changed between digest and copy"
        )));
    }
    out.set_permissions(fs::Permissions::from_mode(0o500))
        .map_err(|e| io_err("chmod staged executable", e))?;
    drop(out);
    let staged = stream_source(dst, label, None)
        .map_err(|e| StageError::Verification(format!("{label} re-read: {e}")))?;
    if &staged != expected {
        return Err(StageError::Verification(format!(
            "{label} staged bytes differ from source"
        )));
    }
    Ok(())
}

fn take_shared_lease(generation: &Path) -> Result<File, StageError> {
    let lease = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(generation.join(LEASE_NAME))
        .map_err(|e| io_err("open lease", e))?;
    // We hold the stage lock, so no collector holds LOCK_EX on this lease now.
    if !try_flock(&lease, libc::LOCK_SH).map_err(|e| io_err("lease flock", e))? {
        return Err(StageError::Busy);
    }
    Ok(lease)
}

#[cfg(test)]
pub(crate) mod test_hooks {
    use super::StageError;
    use std::cell::Cell;

    thread_local! {
        pub static INTERRUPT_BEFORE_PUBLISH: Cell<bool> = const { Cell::new(false) };
    }

    pub fn maybe_interrupt_before_publish() -> Result<(), StageError> {
        if INTERRUPT_BEFORE_PUBLISH.with(Cell::get) {
            // Simulate power loss / kill: leave tmp.* in place by panicking past cleanup.
            panic!("simulated interruption before publish");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
