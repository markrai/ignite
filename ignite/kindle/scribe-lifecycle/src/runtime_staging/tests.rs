use super::*;
use std::os::unix::fs::symlink;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A unique root on real tmpfs (/dev/shm) plus a source directory on the build filesystem.
struct Fixture {
    shm_root: PathBuf,
    runtime: PathBuf,
    src: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let id = format!(
            "ignite-u1b1-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        );
        let shm_root = PathBuf::from("/dev/shm").join(&id);
        fs::create_dir_all(&shm_root).unwrap();
        let src = std::env::temp_dir().join(format!("{id}-src"));
        fs::create_dir_all(&src).unwrap();
        let fixture = Self {
            runtime: shm_root.join("runtime"),
            shm_root,
            src,
        };
        fixture.write_sources(b"lifecycle-v1", b"application-v1");
        fixture
    }

    fn lifecycle(&self) -> PathBuf {
        self.src.join("scribe-lifecycle")
    }

    fn app(&self) -> PathBuf {
        self.src.join("scribe-app")
    }

    fn write_sources(&self, lifecycle: &[u8], app: &[u8]) {
        // Replace (new inode), as the installer does.
        for (path, bytes) in [(self.lifecycle(), lifecycle), (self.app(), app)] {
            let tmp = path.with_extension("new");
            fs::write(&tmp, bytes).unwrap();
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
            fs::rename(&tmp, &path).unwrap();
        }
    }

    fn stage(&self) -> Result<StagedRuntime, StageError> {
        stage(&self.runtime, &self.lifecycle(), &self.app())
    }

    fn entries(&self, prefix: &str) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.runtime)
            .map(|it| {
                it.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with(prefix))
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.shm_root);
        let _ = fs::remove_dir_all(&self.src);
    }
}

fn assert_generation_matches(staged: &StagedRuntime, lifecycle: &[u8], app: &[u8]) {
    assert_eq!(fs::read(&staged.lifecycle).unwrap(), lifecycle);
    assert_eq!(fs::read(&staged.app).unwrap(), app);
    for path in [&staged.lifecycle, &staged.app] {
        assert_eq!(fs::metadata(path).unwrap().mode() & 0o7777, 0o500);
    }
    let dir_mode = fs::metadata(&staged.generation).unwrap().mode() & 0o7777;
    assert_eq!(dir_mode & 0o077, 0, "generation must be private");
    let manifest = fs::read_to_string(staged.generation.join(MANIFEST_NAME)).unwrap();
    assert_eq!(
        manifest,
        manifest_text(&staged.lifecycle_digest, &staged.app_digest)
    );
    assert_eq!(staged.app_digest.bytes, app.len() as u64);
}

#[test]
fn publishes_verified_private_generation_then_reuses_it() {
    let fx = Fixture::new("publish");
    let first = fx.stage().unwrap();
    assert_eq!(first.outcome, StageOutcome::Published);
    assert_generation_matches(&first, b"lifecycle-v1", b"application-v1");
    let runtime_mode = fs::metadata(&fx.runtime).unwrap().mode() & 0o7777;
    assert_eq!(runtime_mode, 0o700);
    drop(first);

    let second = fx.stage().unwrap();
    assert_eq!(second.outcome, StageOutcome::Reused);
    assert_eq!(fx.entries(GENERATION_PREFIX).len(), 1);
    assert!(fx.entries(TMP_PREFIX).is_empty());
}

#[test]
fn repeated_launches_while_leased_share_one_generation() {
    let fx = Fixture::new("repeat");
    let leases: Vec<StagedRuntime> = (0..5).map(|_| fx.stage().unwrap()).collect();
    assert_eq!(leases[0].outcome, StageOutcome::Published);
    assert!(leases[1..]
        .iter()
        .all(|s| s.outcome == StageOutcome::Reused));
    assert!(leases.iter().all(|s| s.generation == leases[0].generation));
    assert_eq!(fx.entries(GENERATION_PREFIX).len(), 1);
}

#[test]
fn changed_installation_selects_new_generation_and_never_mixes_versions() {
    let fx = Fixture::new("change");
    let old = fx.stage().unwrap();
    // Update only the application: lifecycle digest is unchanged, generation must still differ.
    fx.write_sources(b"lifecycle-v1", b"application-v2");
    let new = fx.stage().unwrap();
    assert_ne!(old.generation, new.generation);
    assert_generation_matches(&new, b"lifecycle-v1", b"application-v2");
    // Old generation is still leased by a running host: it must survive collection.
    assert!(old.generation.exists());
    assert_generation_matches(&old, b"lifecycle-v1", b"application-v1");
    drop(old);
    drop(new);

    fx.write_sources(b"lifecycle-v3", b"application-v3");
    let third = fx.stage().unwrap();
    assert_eq!(
        third.removed_generations, 2,
        "unleased generations are collected"
    );
    assert_eq!(fx.entries(GENERATION_PREFIX).len(), 1);
}

#[test]
fn interrupted_staging_is_never_executed_and_is_recovered() {
    let fx = Fixture::new("interrupt");
    test_hooks::INTERRUPT_BEFORE_PUBLISH.with(|f| f.set(true));
    let crashed = std::panic::catch_unwind(|| fx.stage());
    test_hooks::INTERRUPT_BEFORE_PUBLISH.with(|f| f.set(false));
    assert!(crashed.is_err());
    assert_eq!(fx.entries(TMP_PREFIX).len(), 1, "partial staging remains");
    assert!(
        fx.entries(GENERATION_PREFIX).is_empty(),
        "nothing was published"
    );

    let recovered = fx.stage().unwrap();
    assert_eq!(recovered.removed_partials, 1);
    assert_eq!(recovered.outcome, StageOutcome::Published);
    assert!(fx.entries(TMP_PREFIX).is_empty());
    assert_generation_matches(&recovered, b"lifecycle-v1", b"application-v1");
}

#[test]
fn truncated_or_tampered_generation_is_replaced_not_executed() {
    let fx = Fixture::new("tamper");
    let staged = fx.stage().unwrap();
    let app = staged.app.clone();
    drop(staged);
    // Simulate a torn copy that somehow became visible.
    fs::set_permissions(&app, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&app, b"appl").unwrap();
    fs::set_permissions(&app, fs::Permissions::from_mode(0o500)).unwrap();

    let restaged = fx.stage().unwrap();
    assert_eq!(restaged.outcome, StageOutcome::Published);
    assert_generation_matches(&restaged, b"lifecycle-v1", b"application-v1");
}

#[test]
fn same_size_corruption_is_detected_by_byte_comparison() {
    let fx = Fixture::new("flip");
    let staged = fx.stage().unwrap();
    let app = staged.app.clone();
    drop(staged);
    let mut bytes = fs::read(&app).unwrap();
    bytes[3] ^= 0x01;
    fs::set_permissions(&app, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&app, &bytes).unwrap();
    fs::set_permissions(&app, fs::Permissions::from_mode(0o500)).unwrap();

    let restaged = fx.stage().unwrap();
    assert_eq!(restaged.outcome, StageOutcome::Published);
    assert_eq!(restaged.removed_generations, 1);
    assert_generation_matches(&restaged, b"lifecycle-v1", b"application-v1");
}

#[test]
fn manifest_must_be_canonical() {
    let l = SourceDigest {
        bytes: 3,
        sha256: "a".repeat(64),
    };
    let a = SourceDigest {
        bytes: 4,
        sha256: "b".repeat(64),
    };
    let text = manifest_text(&l, &a);
    assert_eq!(parse_manifest(&text), Some((l, a)));
    assert_eq!(parse_manifest(&text.replace("bytes=3", "bytes=03")), None);
    assert_eq!(parse_manifest(&format!("{text}extra=1\n")), None);
    assert_eq!(parse_manifest(""), None);
}

#[test]
fn tampered_generation_still_leased_refuses_instead_of_executing() {
    let fx = Fixture::new("tamperleased");
    let held = fx.stage().unwrap();
    fs::set_permissions(&held.generation, fs::Permissions::from_mode(0o700)).unwrap();
    let manifest = held.generation.join(MANIFEST_NAME);
    fs::set_permissions(&manifest, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&manifest, b"forged\n").unwrap();
    match fx.stage() {
        Err(StageError::Verification(_)) => {}
        other => panic!("expected verification refusal, got {other:?}"),
    }
}

#[test]
fn missing_or_unavailable_source_fails_without_residue() {
    let fx = Fixture::new("missing");
    fs::remove_file(fx.app()).unwrap();
    match fx.stage() {
        Err(StageError::Source(_)) => {}
        other => panic!("expected source error, got {other:?}"),
    }
    assert!(fx.entries(GENERATION_PREFIX).is_empty());
    assert!(fx.entries(TMP_PREFIX).is_empty());

    // Directory, empty file and FIFO sources are refused.
    fs::create_dir(fx.app()).unwrap();
    assert!(matches!(fx.stage(), Err(StageError::Source(_))));
    fs::remove_dir(fx.app()).unwrap();
    fs::write(fx.app(), b"").unwrap();
    assert!(matches!(fx.stage(), Err(StageError::Source(_))));
    fs::remove_file(fx.app()).unwrap();
    let c = std::ffi::CString::new(fx.app().as_os_str().to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    assert!(matches!(fx.stage(), Err(StageError::Source(_))));
    assert!(fx.entries(GENERATION_PREFIX).is_empty());
}

#[test]
fn source_on_unavailable_storage_fails_closed() {
    // Model the user store disappearing: the installed directory is gone at launch. (EIO from
    // fsp mid-read is covered by the identity/length checks and needs physical qualification.)
    let fx = Fixture::new("unavail");
    fs::remove_dir_all(&fx.src).unwrap();
    assert!(matches!(fx.stage(), Err(StageError::Source(_))));
    assert!(fx.entries(GENERATION_PREFIX).is_empty());
    fs::create_dir_all(&fx.src).unwrap();
}

#[test]
fn runtime_dir_must_be_private_owned_real_tmpfs() {
    let fx = Fixture::new("unsafe");
    // World-readable existing directory.
    fs::create_dir(&fx.runtime).unwrap();
    fs::set_permissions(&fx.runtime, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(fx.stage(), Err(StageError::UnsafeRuntimeDir(_))));
    fs::remove_dir(&fx.runtime).unwrap();

    // Symlink to an otherwise acceptable directory.
    let real = fx.shm_root.join("real");
    fs::create_dir(&real).unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
    symlink(&real, &fx.runtime).unwrap();
    assert!(matches!(fx.stage(), Err(StageError::UnsafeRuntimeDir(_))));
    fs::remove_file(&fx.runtime).unwrap();

    // Not tmpfs (the build directory is a persistent filesystem on CI and development hosts).
    let target = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../target"));
    let persistent = target.join(format!("ignite-u1b1-persistent-{}", std::process::id()));
    let _ = fs::remove_dir_all(&persistent);
    if statfs_type(&target).unwrap() != TMPFS_MAGIC {
        assert!(matches!(
            stage(&persistent, &fx.lifecycle(), &fx.app()),
            Err(StageError::UnsafeRuntimeDir(_))
        ));
        assert!(!persistent.join("gen-").exists());
    }
    let _ = fs::remove_dir_all(&persistent);

    // Missing parent: never created recursively.
    let orphan = fx.shm_root.join("no-such-parent").join("runtime");
    assert!(matches!(
        stage(&orphan, &fx.lifecycle(), &fx.app()),
        Err(StageError::UnsafeRuntimeDir(_))
    ));
}

#[test]
fn concurrent_stagers_publish_exactly_one_verified_generation() {
    let fx = Fixture::new("concurrent");
    let runtime = fx.runtime.clone();
    let (life, app) = (fx.lifecycle(), fx.app());
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let (runtime, life, app) = (runtime.clone(), life.clone(), app.clone());
            std::thread::spawn(move || stage(&runtime, &life, &app))
        })
        .collect();
    let results: Vec<StagedRuntime> = handles
        .into_iter()
        .map(|h| h.join().unwrap().unwrap())
        .collect();
    let published = results
        .iter()
        .filter(|r| r.outcome == StageOutcome::Published)
        .count();
    assert_eq!(published, 1);
    assert_eq!(fx.entries(GENERATION_PREFIX).len(), 1);
    assert!(fx.entries(TMP_PREFIX).is_empty());
    assert_generation_matches(&results[0], b"lifecycle-v1", b"application-v1");
}

#[test]
fn stage_lock_wait_is_bounded_and_succeeds_after_release() {
    let fx = Fixture::new("lock");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fx.runtime)
        .unwrap();
    let holder = open_lock_file(&fx.runtime.join(STAGE_LOCK_NAME)).unwrap();
    assert!(try_flock(&holder, libc::LOCK_EX).unwrap());
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        drop(holder);
    });
    let started = Instant::now();
    let staged = fx.stage().unwrap();
    assert!(started.elapsed() >= Duration::from_millis(150));
    assert!(started.elapsed() < LOCK_WAIT);
    assert_eq!(staged.outcome, StageOutcome::Published);
    releaser.join().unwrap();
}

#[test]
fn handoff_validation_binds_executable_child_and_lease() {
    let fx = Fixture::new("handoff");
    let staged = fx.stage().unwrap();
    let fd = staged.lease.as_raw_fd();
    set_cloexec(fd, false).unwrap();
    validate_handoff(&staged.generation, &staged.lifecycle, &staged.app, fd).unwrap();
    // CLOEXEC is restored so the child never inherits the lease.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    assert_ne!(flags & libc::FD_CLOEXEC, 0);

    assert!(validate_handoff(&staged.generation, &fx.lifecycle(), &staged.app, fd).is_err());
    assert!(validate_handoff(&staged.generation, &staged.lifecycle, &fx.app(), fd).is_err());
    let other = File::open(staged.generation.join(MANIFEST_NAME)).unwrap();
    assert!(validate_handoff(
        &staged.generation,
        &staged.lifecycle,
        &staged.app,
        other.as_raw_fd()
    )
    .is_err());
    assert!(validate_handoff(&staged.generation, &staged.lifecycle, &staged.app, 9999).is_err());
}

#[test]
fn staging_reads_installed_bytes_exactly_for_large_binaries() {
    let fx = Fixture::new("large");
    // Larger than the copy buffer and not a multiple of it.
    let app: Vec<u8> = (0..(3 * COPY_BUFFER + 17))
        .map(|i| (i % 251) as u8)
        .collect();
    fx.write_sources(b"lifecycle-large", &app);
    let staged = fx.stage().unwrap();
    assert_generation_matches(&staged, b"lifecycle-large", &app);
    let expected = hex(&Sha256::digest(&app));
    assert_eq!(staged.app_digest.sha256, expected);
}
