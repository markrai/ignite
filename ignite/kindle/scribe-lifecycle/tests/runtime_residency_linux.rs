#![cfg(target_os = "linux")]
//! U1B.1 end-to-end: the real lifecycle binary, launched from an "installed" directory, stages
//! itself and its child into tmpfs and re-executes in place (same PID). LIPC is unavailable on the
//! build host, so every run ends at `lipc_load_failed` (exit 1) after the residency decision; that
//! is the observable boundary for these tests.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Tree {
    root: PathBuf,
    shm: PathBuf,
}

impl Tree {
    fn new(label: &str) -> Self {
        let id = format!(
            "ignite-u1b1-e2e-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        );
        let root = std::env::temp_dir().join(&id);
        let shm = PathBuf::from("/dev/shm").join(&id);
        fs::create_dir_all(root.join("installed/bin")).unwrap();
        fs::create_dir_all(&shm).unwrap();
        fs::copy(
            env!("CARGO_BIN_EXE_scribe-lifecycle"),
            root.join("installed/bin/scribe-lifecycle"),
        )
        .unwrap();
        let app = root.join("installed/bin/scribe-app");
        fs::write(&app, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&app, fs::Permissions::from_mode(0o755)).unwrap();
        Self { root, shm }
    }

    fn installed_lifecycle(&self) -> PathBuf {
        self.root.join("installed/bin/scribe-lifecycle")
    }

    fn installed_app(&self) -> PathBuf {
        self.root.join("installed/bin/scribe-app")
    }

    fn runtime(&self) -> PathBuf {
        self.shm.join("runtime")
    }

    fn log(&self) -> PathBuf {
        self.root.join("lifecycle-host.log")
    }

    fn ram_logs(&self) -> PathBuf {
        self.shm.join("logs")
    }

    /// Everything the host logged: persisted storage log, then RAM (incl. a pending flush).
    fn all_logs(&self) -> String {
        let mut text = fs::read_to_string(self.log()).unwrap_or_default();
        for name in ["lifecycle-host.log.flushing", "lifecycle-host.log"] {
            text.push_str(&fs::read_to_string(self.ram_logs().join(name)).unwrap_or_default());
        }
        text
    }

    fn command(&self, extra: &[&str]) -> Command {
        let mut command = Command::new(self.installed_lifecycle());
        for (env, name) in [
            ("IGNITE_TEST_LAUNCH_GATE_PATH", "gate.lock"),
            ("IGNITE_TEST_LAUNCH_HOST_PATH", "host.lock"),
            ("IGNITE_TEST_LAUNCH_CHILD_PATH", "child.lock"),
            ("IGNITE_TEST_EVIDENCE_WORKER_PATH", "worker.lock"),
            ("IGNITE_TEST_LAUNCH_CONTROL_PATH", "ctl.sock"),
        ] {
            command.env(env, self.root.join(name));
        }
        command
            .arg("--host")
            .args(["--service", "test.u1b1.residency"])
            .arg("--log")
            .arg(self.log())
            .arg("--child-log")
            .arg(self.root.join("child.log"))
            .arg("--lipc-so")
            .arg(self.root.join("no-liblipc.so"))
            .arg("--ram-log-dir")
            .arg(self.ram_logs())
            .args(extra)
            .arg("--child")
            .arg(self.installed_app())
            .args(["--", "--confirm-write", "--data-dir", "/nonexistent-data"])
            .stdin(Stdio::null());
        command
    }

    fn run(&self, extra: &[&str]) -> (Output, String) {
        let output = run_bounded(self.command(extra));
        (output, self.all_logs())
    }

    fn generations(&self) -> Vec<PathBuf> {
        fs::read_dir(self.runtime())
            .map(|it| {
                it.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("gen-"))
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
        let _ = fs::remove_dir_all(&self.shm);
    }
}

/// Parallel tests copy executables; a sibling's fork can briefly inherit the write descriptor and
/// make exec fail with ETXTBSY. Retry that (and only that) for a bounded time.
fn spawn(command: &mut Command) -> std::process::Child {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match command.spawn() {
            Ok(child) => return child,
            Err(e) if e.raw_os_error() == Some(26) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("spawn: {e}"),
        }
    }
}

fn run_bounded(mut command: Command) -> Output {
    let child = spawn(command.stdout(Stdio::piped()).stderr(Stdio::piped()));
    let pid = child.id();
    let deadline = Instant::now() + Duration::from_secs(20);
    let handle = std::thread::spawn(move || child.wait_with_output().unwrap());
    while !handle.is_finished() {
        assert!(Instant::now() < deadline, "lifecycle pid {pid} hung");
        std::thread::sleep(Duration::from_millis(20));
    }
    handle.join().unwrap()
}

fn field<'a>(log: &'a str, line_marker: &str, key: &str) -> Option<&'a str> {
    let line = log.lines().find(|l| l.contains(line_marker))?;
    line.split_whitespace()
        .find_map(|token| token.strip_prefix(&format!("{key}=")))
}

#[test]
fn installed_host_reexecs_from_verified_tmpfs_generation_with_same_pid() {
    let tree = Tree::new("stage");
    let runtime = tree.runtime();
    let (output, log) = tree.run(&["--runtime-dir", runtime.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1), "log:\n{log}");
    assert_eq!(
        field(&log, "runtime_staging status=ready", "outcome"),
        Some("published"),
        "log:\n{log}"
    );
    let generations = tree.generations();
    assert_eq!(generations.len(), 1);
    let generation = fs::canonicalize(&generations[0]).unwrap();
    let staged_exe = generation.join("scribe-lifecycle");
    assert_eq!(
        field(&log, "lifecycle_start", "runtime"),
        Some("staged"),
        "log:\n{log}"
    );
    assert_eq!(
        field(&log, "lifecycle_start", "exe"),
        Some(staged_exe.to_str().unwrap())
    );
    assert!(log.contains("lipc_load_failed"), "log:\n{log}");
    // The staged copies are byte-identical to the installed release.
    assert_eq!(
        fs::read(&staged_exe).unwrap(),
        fs::read(tree.installed_lifecycle()).unwrap()
    );
    assert_eq!(
        fs::read(generation.join("scribe-app")).unwrap(),
        fs::read(tree.installed_app()).unwrap()
    );
    // Lease is released at exit: the generation is collectable, and a relaunch reuses it.
    let (output, log) = tree.run(&["--runtime-dir", runtime.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    let reused = log
        .lines()
        .filter(|l| l.contains("runtime_staging status=ready"))
        .nth(1)
        .unwrap();
    assert!(reused.contains("outcome=reused"), "{reused}");
}

#[test]
fn same_pid_is_preserved_across_staging_reexec() {
    let tree = Tree::new("pid");
    let runtime = tree.runtime();
    let mut command = tree.command(&["--runtime-dir", runtime.to_str().unwrap()]);
    let child = spawn(command.stdout(Stdio::null()).stderr(Stdio::null()));
    let pid = child.id();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let log = tree.all_logs();
    assert_eq!(field(&log, "lifecycle_start", "runtime"), Some("staged"));
    assert_eq!(
        field(&log, "lifecycle_start", "pid"),
        Some(pid.to_string().as_str()),
        "appmgrd's direct child must remain the same process:\n{log}"
    );
}

#[test]
fn environment_failure_runs_explicitly_degraded_from_installed_paths() {
    let tree = Tree::new("fallback");
    let missing_parent = tree.shm.join("absent/runtime");
    let (output, log) = tree.run(&["--runtime-dir", missing_parent.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1), "log:\n{log}");
    assert_eq!(
        field(&log, "runtime_staging status=degraded", "reason"),
        Some("unsafe_runtime_dir")
    );
    assert_eq!(
        field(&log, "runtime_staging status=degraded", "executing_from"),
        Some("installed_storage")
    );
    // Degraded is distinguishable from staged in the canonical start line.
    let start = log.lines().find(|l| l.contains("lifecycle_start")).unwrap();
    assert!(
        start.contains("runtime=degraded reason=unsafe_runtime_dir"),
        "{start}"
    );
    assert!(start.contains(&format!("exe={}", tree.installed_lifecycle().display())));
    assert!(log.contains("lipc_load_failed"));
}

#[test]
fn unavailable_source_storage_declines_startup_before_registration() {
    let tree = Tree::new("nosource");
    fs::remove_file(tree.installed_app()).unwrap();
    let runtime = tree.runtime();
    let (output, log) = tree.run(&["--runtime-dir", runtime.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1), "log:\n{log}");
    assert_eq!(
        field(&log, "runtime_staging status=declined", "reason"),
        Some("source_unavailable")
    );
    assert!(log.contains("action=exit"));
    assert!(
        !log.contains("lifecycle_start"),
        "no registration attempted:\n{log}"
    );
    assert!(!log.contains("lipc_load_failed"));
    assert!(tree.generations().is_empty());
}

#[test]
fn opt_out_runs_from_installed_paths() {
    let tree = Tree::new("optout");
    let (output, log) = tree.run(&["--no-runtime-staging"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(log.contains("runtime_staging status=disabled executing_from=installed_storage"));
    assert_eq!(field(&log, "lifecycle_start", "runtime"), Some("disabled"));
    assert!(tree.generations().is_empty());
}

#[test]
fn forged_or_incomplete_handoff_is_refused() {
    let tree = Tree::new("forged");
    // Incomplete internal flags: usage error, nothing executed.
    let (output, _) = tree.run(&["--staged-runtime", "/dev/shm/nowhere"]);
    assert_eq!(output.status.code(), Some(2));

    // Complete but inconsistent handoff (installed binary claiming to be staged).
    let (output, log) = tree.run(&[
        "--staged-runtime",
        tree.shm.to_str().unwrap(),
        "--runtime-lease-fd",
        "7",
        "--installed-lifecycle",
        "/x",
        "--installed-child",
        "/y",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(log.contains("runtime_staging status=invalid_handoff action=exit"));
    assert!(!log.contains("lifecycle_start"));
}

#[test]
fn log_destination_failures_never_terminate_the_host() {
    let tree = Tree::new("logfail");
    let runtime = tree.runtime();
    for log_path in [
        PathBuf::from("/dev/full"), // every write fails with ENOSPC
        tree.root.join("missing-dir/lifecycle-host.log"), // storage path gone
    ] {
        let mut command = Command::new(tree.installed_lifecycle());
        command
            .args(["--host", "--service", "test.u1b1.logfail", "--log"])
            .arg(&log_path)
            .arg("--lipc-so")
            .arg(tree.root.join("no-liblipc.so"))
            .arg("--ram-log-dir")
            .arg(tree.ram_logs())
            .arg("--runtime-dir")
            .arg(&runtime)
            .arg("--child")
            .arg(tree.installed_app())
            .env("IGNITE_TEST_LAUNCH_GATE_PATH", tree.root.join("g.lock"))
            .env("IGNITE_TEST_LAUNCH_HOST_PATH", tree.root.join("h.lock"))
            .env("IGNITE_TEST_LAUNCH_CHILD_PATH", tree.root.join("c.lock"))
            .env("IGNITE_TEST_EVIDENCE_WORKER_PATH", tree.root.join("w.lock"))
            .env("IGNITE_TEST_LAUNCH_CONTROL_PATH", tree.root.join("s.sock"))
            .stdin(Stdio::null())
            // Inherited stdout/stderr also fail.
            .stdout(
                fs::OpenOptions::new()
                    .write(true)
                    .open("/dev/full")
                    .unwrap(),
            )
            .stderr(
                fs::OpenOptions::new()
                    .write(true)
                    .open("/dev/full")
                    .unwrap(),
            );
        let status = spawn(&mut command).wait().unwrap();
        // 1 = reached lipc_load_failed after staging; 101 would be a print panic.
        assert_eq!(status.code(), Some(1), "log={}", log_path.display());
    }
    // Broken pipe on stdout/stderr (reader closed before the host writes).
    let mut command = tree.command(&["--runtime-dir", runtime.to_str().unwrap()]);
    let mut child = spawn(command.stdout(Stdio::piped()).stderr(Stdio::piped()));
    drop(child.stdout.take());
    drop(child.stderr.take());
    assert_eq!(child.wait().unwrap().code(), Some(1));
    assert_eq!(tree.generations().len(), 1);
}

#[test]
fn staged_runtime_is_private_and_contains_only_the_generation() {
    let tree = Tree::new("private");
    let runtime = tree.runtime();
    let (output, _) = tree.run(&["--runtime-dir", runtime.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    let mode = fs::metadata(&runtime).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o700);
    let mut names: Vec<String> = fs::read_dir(&runtime)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names.len(), 2, "{names:?}");
    assert_eq!(names[0], ".stage.lock");
    assert!(names[1].starts_with("gen-"));
    let generation = runtime.join(&names[1]);
    let mut files: Vec<String> = fs::read_dir(&generation)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    assert_eq!(
        files,
        [".lease", "MANIFEST", "scribe-app", "scribe-lifecycle"]
    );
    assert!(!Path::new(&generation).join("tmp").exists());
}

#[test]
fn host_logs_go_to_ram_and_reach_storage_at_the_next_startup() {
    let tree = Tree::new("ramlog");
    let runtime = tree.runtime();
    let (output, _) = tree.run(&["--runtime-dir", runtime.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    // The host died at lipc_load_failed (no orderly exit): its session lines are only in RAM.
    let ram = fs::read_to_string(tree.ram_logs().join("lifecycle-host.log")).unwrap();
    assert!(ram.contains("log_sink route=ram"), "{ram}");
    assert!(ram.contains("lifecycle_start"));
    assert!(ram.contains("lipc_load_failed"));
    let storage = fs::read_to_string(tree.log()).unwrap_or_default();
    assert!(
        !storage.contains("lifecycle_start"),
        "no storage write during the session"
    );
    let mode = fs::metadata(tree.ram_logs()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);

    // Next launch (single host via host lock) persists the previous session first.
    let (output, _) = tree.run(&["--runtime-dir", runtime.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    let storage = fs::read_to_string(tree.log()).unwrap();
    assert!(storage.contains("lifecycle_start"), "{storage}");
    assert!(storage.contains("lipc_load_failed"));
    let ram = fs::read_to_string(tree.ram_logs().join("lifecycle-host.log")).unwrap();
    assert!(ram.contains("log_persist log=host status=ok"), "{ram}");
    assert_eq!(
        ram.matches("lifecycle_start").count(),
        1,
        "only the current session in RAM"
    );
}

#[test]
fn unusable_ram_log_dir_keeps_logging_on_storage() {
    let tree = Tree::new("ramunsafe");
    fs::create_dir_all(tree.ram_logs()).unwrap();
    fs::set_permissions(tree.ram_logs(), fs::Permissions::from_mode(0o777)).unwrap();
    let runtime = tree.runtime();
    let (output, _) = tree.run(&["--runtime-dir", runtime.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    let storage = fs::read_to_string(tree.log()).unwrap();
    assert!(
        storage.contains("log_sink route=storage reason=ram_dir_unusable"),
        "{storage}"
    );
    assert!(storage.contains("lifecycle_start"));
}
