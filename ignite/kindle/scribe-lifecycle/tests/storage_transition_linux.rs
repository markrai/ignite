//! FT.5B.2b host lifecycle tests: USB drive-mode (storage) notices against the real host binary.
//!
//! A fake liblipc (`tests/support/fake_liblipc.c`, compiled here with `cc`) plays appmgrd and
//! volumd; a fake `lipc-set-prop` on PATH records the host's volumd and handoff requests; the
//! child is a shell script standing in for scribe-app. Runtime staging is off (covered by
//! `runtime_residency_linux.rs`).
#![cfg(target_os = "linux")]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const VOLUMD: &str = "com.lab126.volumd";

struct Fixture {
    root: PathBuf,
    host: Option<Child>,
    ctl_lines: usize,
}

fn fake_lipc(root: &Path) -> PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/fake_liblipc.c");
    let library = root.join("fake-liblipc.so");
    let status = Command::new("cc")
        .args(["-shared", "-fPIC", "-O1", "-pthread", "-o"])
        .arg(&library)
        .arg(&source)
        .status()
        .expect("a C compiler (cc) is needed for the fake liblipc");
    assert!(status.success(), "compile fake liblipc");
    library
}

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

impl Fixture {
    /// `child_on_term`: what the stand-in child does on SIGTERM (`exit 0`, or `''` to ignore it).
    fn start(label: &str, child_on_term: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "ignite-ft5b2b-{label}-{}-{}",
            std::process::id(),
            uuid_like()
        ));
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(root.join("update")).unwrap();
        fs::write(root.join("ctl"), "").unwrap();
        let library = fake_lipc(&root);
        write_executable(
            &root.join("bin/lipc-set-prop"),
            &format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\n",
                root.join("lipc-set-prop.log").display()
            ),
        );
        let marks = root.join("child.marks");
        write_executable(
            &root.join("child.sh"),
            &format!(
                "#!/bin/sh\ntrap \"echo term >> '{m}'; {t}\" TERM\necho started >> '{m}'\n\
                 while :; do sleep 0.05; done\n",
                m = marks.display(),
                t = child_on_term
            ),
        );
        let path = format!(
            "{}:{}",
            root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut command = Command::new(env!("CARGO_BIN_EXE_scribe-lifecycle"));
        for (env, name) in [
            ("IGNITE_TEST_LAUNCH_GATE_PATH", "gate.lock"),
            ("IGNITE_TEST_LAUNCH_HOST_PATH", "host.lock"),
            ("IGNITE_TEST_LAUNCH_CHILD_PATH", "child.lock"),
            ("IGNITE_TEST_EVIDENCE_WORKER_PATH", "worker.lock"),
            ("IGNITE_TEST_LAUNCH_CONTROL_PATH", "ctl.sock"),
        ] {
            command.env(env, root.join(name));
        }
        command
            .env("IGNITE_TEST_UPDATE_DIR", root.join("update"))
            .env("FAKE_LIPC_CTL", root.join("ctl"))
            .env("FAKE_LIPC_LOG", root.join("lipc.log"))
            .env("PATH", path)
            .arg("--host")
            .args(["--service", "test.ft5b2b"])
            .arg("--log")
            .arg(root.join("host.log"))
            .arg("--child-log")
            .arg(root.join("child.log"))
            .arg("--lipc-so")
            .arg(&library)
            .arg("--no-runtime-staging")
            .arg("--no-ram-log")
            .arg("--child")
            .arg(root.join("child.sh"))
            .args(["--", "--confirm-write", "--data-dir", "/nonexistent-data"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let host = command.spawn().expect("spawn host");
        let fixture = Self {
            root,
            host: Some(host),
            ctl_lines: 0,
        };
        fixture.wait_for_log("runresult_set", Duration::from_secs(10));
        fixture
    }

    fn send(&mut self, line: &str) {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(self.root.join("ctl"))
            .unwrap();
        writeln!(file, "{line}").unwrap();
        self.ctl_lines += 1;
    }

    fn volumd(&mut self, event: &str, param: Option<i32>) {
        let param = param.map_or_else(|| "-".to_owned(), |value| value.to_string());
        self.send(&format!("event {VOLUMD} {event} {param}"));
    }

    fn log(&self) -> String {
        fs::read_to_string(self.root.join("host.log")).unwrap_or_default()
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name)).unwrap_or_default()
    }

    fn wait_until(&self, what: &str, timeout: Duration, ready: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if ready(self) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "timed out waiting for {what}\n--- host log ---\n{}",
            self.log()
        );
    }

    fn wait_for_log(&self, needle: &str, timeout: Duration) {
        self.wait_until(needle, timeout, |f| f.log().contains(needle));
    }

    fn launch(&mut self) {
        self.send("prop go 7:app://test.ft5b2b");
        self.wait_until("child start", Duration::from_secs(10), |f| {
            f.read("child.marks").contains("started")
        });
    }

    /// appmgrd's unload; returns how long the host took to exit and its success.
    fn unload_and_wait(&mut self, timeout: Duration) -> (Duration, bool) {
        let started = Instant::now();
        self.send("prop unload 9:app://test.ft5b2b");
        let host = self.host.as_mut().unwrap();
        while started.elapsed() < timeout {
            if let Some(status) = host.try_wait().unwrap() {
                self.host = None;
                return (started.elapsed(), status.success());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("host did not exit after unload\n{}", self.log());
    }

    fn count(&self, needle: &str) -> usize {
        self.log().matches(needle).count()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(mut host) = self.host.take() {
            let _ = host.kill();
            let _ = host.wait();
        }
        // The stand-in child may have been abandoned by a failing test.
        let _ = Command::new("pkill")
            .args([
                "-KILL",
                "-f",
                &self.root.join("child.sh").display().to_string(),
            ])
            .status();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn uuid_like() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

#[test]
fn drive_mode_notice_leaves_gracefully_once_and_skips_post_shutdown_work() {
    let mut f = Fixture::start("graceful", "exit 0");
    f.launch();
    f.volumd("driveModeStateChanged", Some(2)); // STARTING
    f.wait_for_log(
        "storage_leave done child_stopped=true",
        Duration::from_secs(10),
    );
    assert!(f.read("child.marks").contains("term"), "child got SIGTERM");
    assert!(
        f.log().contains("outcome=Exited { success: true"),
        "{}",
        f.log()
    );

    let calls = f.read("lipc-set-prop.log");
    let defer = calls
        .find(&format!("-i {VOLUMD} userstoreDeferUnmountRequest 1"))
        .expect("deferral requested");
    let release = calls
        .find(&format!("-i {VOLUMD} userstoreReadyToUnMount 1"))
        .expect("deferral released");
    let home = calls
        .find("com.lab126.appmgrd start app://com.lab126.KPPMainApp")
        .expect("handed to Kindle Home");
    assert!(defer < release && release < home, "{calls}");

    // Duplicates and the rest of the observed sequence start nothing new.
    f.volumd("userstoreIsLikelyToUnMount", None);
    f.volumd("driveModeStateChanged", Some(1)); // ON
    f.volumd("userstoreUnAvailable", None);
    f.volumd("driveModeStateChanged", Some(2));
    f.wait_until("duplicates logged", Duration::from_secs(5), |f| {
        f.count("storage_event ") >= 5
    });
    assert_eq!(f.count("storage_leave begin"), 1);

    // appmgrd then unloads Ignite through the ordinary path.
    let (elapsed, success) = f.unload_and_wait(Duration::from_secs(10));
    assert!(success);
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    let log = f.log();
    assert!(
        log.contains("child_stop skipped reason=unload no_child"),
        "{log}"
    );
    assert!(
        log.contains("post_shutdown_skipped reason=storage_transition"),
        "{log}"
    );
    assert!(
        !log.contains("qualify_"),
        "no qualification after a storage leave\n{log}"
    );
}

#[test]
fn a_child_stuck_on_storage_is_killed_and_the_host_stays_responsive() {
    let mut f = Fixture::start("stuck", "");
    f.launch();
    let started = Instant::now();
    f.volumd("driveModeStateChanged", Some(2));
    f.wait_for_log(
        "storage_leave done child_stopped=true",
        Duration::from_secs(10),
    );
    // 2 s SIGTERM budget, then SIGKILL and reap; plus helper calls and polling.
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );
    assert!(f.log().contains("outcome=Killed"), "{}", f.log());
    let (elapsed, success) = f.unload_and_wait(Duration::from_secs(10));
    assert!(success);
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}

#[test]
fn storage_already_gone_leaves_without_requesting_a_deferral() {
    // STARTING was missed: the first notice is that storage is already unavailable.
    let mut f = Fixture::start("late", "exit 0");
    f.launch();
    f.volumd("userstoreUnAvailable", None);
    f.wait_for_log(
        "storage_leave done child_stopped=true",
        Duration::from_secs(10),
    );
    let calls = f.read("lipc-set-prop.log");
    assert!(!calls.contains("userstoreDeferUnmountRequest"), "{calls}");
    assert!(!calls.contains("userstoreReadyToUnMount"), "{calls}");
    assert!(calls.contains("app://com.lab126.KPPMainApp"), "{calls}");
    let (_, success) = f.unload_and_wait(Duration::from_secs(10));
    assert!(success);
    assert!(f
        .log()
        .contains("post_shutdown_skipped reason=storage_transition"));
}

#[test]
fn a_charger_warning_does_not_stop_the_session_and_ordinary_exit_is_unchanged() {
    let mut f = Fixture::start("charger", "exit 0");
    f.launch();
    f.volumd("userstoreIsLikelyToUnMount", None);
    f.volumd("userstoreNotUnMountingNevermind", None);
    f.volumd("driveModeStateChanged", None); // unreadable state: never a guess
    f.wait_until("notices logged", Duration::from_secs(5), |f| {
        f.count("storage_event ") >= 3
    });
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !f.read("child.marks").contains("term"),
        "child still running"
    );
    assert_eq!(f.count("storage_leave begin"), 0);

    // Ordinary Exit: SIGTERM through unload, then the ordinary post-shutdown work runs.
    let (_, success) = f.unload_and_wait(Duration::from_secs(20));
    assert!(success);
    assert!(f.read("child.marks").contains("term"));
    let log = f.log();
    assert!(
        log.contains("requested_stop_outcome=intentional_stop"),
        "{log}"
    );
    assert!(!log.contains("post_shutdown_skipped"), "{log}");
    assert!(
        log.contains("qualify_"),
        "ordinary post-shutdown work ran\n{log}"
    );
    assert!(f.read("lipc-set-prop.log").is_empty());
}

#[test]
fn a_notice_while_ignite_is_paused_does_not_force_kindle_home() {
    let mut f = Fixture::start("paused", "exit 0");
    f.launch();
    f.send("prop pause 8:app://test.ft5b2b");
    f.wait_for_log("child_exited", Duration::from_secs(10));
    f.volumd("driveModeStateChanged", Some(2));
    f.wait_for_log(
        "storage_leave done child_stopped=false",
        Duration::from_secs(10),
    );
    let calls = f.read("lipc-set-prop.log");
    assert!(!calls.contains("KPPMainApp"), "{calls}");
    let (_, success) = f.unload_and_wait(Duration::from_secs(10));
    assert!(success);
    assert!(f
        .log()
        .contains("post_shutdown_skipped reason=storage_transition"));
}

// FT.5B.3: launch attempts while storage is unavailable.

#[test]
fn a_launch_during_drive_mode_is_refused_and_allowed_again_once_storage_is_back() {
    let mut f = Fixture::start("launch-gate", "exit 0");
    f.volumd("driveModeStateChanged", Some(2)); // STARTING, nothing running yet
    f.wait_for_log(
        "storage_leave done child_stopped=false",
        Duration::from_secs(10),
    );
    f.send("prop go 7:app://test.ft5b2b");
    f.wait_for_log(
        "go_refused reason=storage_transition state=leaving",
        Duration::from_secs(10),
    );
    f.volumd("userstoreUnAvailable", None);
    f.wait_until("unavailable logged", Duration::from_secs(5), |f| {
        f.count("storage_event ") >= 2
    });
    f.send("prop go 7:app://test.ft5b2b");
    f.wait_for_log(
        "go_refused reason=storage_transition state=unavailable",
        Duration::from_secs(10),
    );
    assert!(f.read("child.marks").is_empty(), "the app never started");

    // Drive mode ends and storage returns: the same host admits a launch again, and a second
    // USB connection leaves gracefully again.
    f.volumd("driveModeStateChanged", Some(0));
    f.volumd("userstoreAvailable", None);
    f.wait_until("settled", Duration::from_secs(5), |f| {
        f.log().contains("state=available_after_transition")
    });
    f.launch();
    f.volumd("driveModeStateChanged", Some(2));
    f.wait_for_log(
        "storage_leave done child_stopped=true",
        Duration::from_secs(10),
    );
    assert_eq!(f.count("storage_leave begin"), 2);
    let (_, success) = f.unload_and_wait(Duration::from_secs(10));
    assert!(success);
    let log = f.log();
    assert!(
        log.contains("post_shutdown_skipped reason=storage_transition"),
        "{log}"
    );
    assert!(!log.contains("qualify_"), "{log}");
}

#[test]
fn a_launch_is_refused_when_the_installed_app_is_unreachable_without_any_notice() {
    // Storage exported before this host subscribed (or the notice was lost): the installed app
    // cannot be reached, so the launch is refused instead of starting an app without its data.
    let mut f = Fixture::start("unreachable", "exit 0");
    let child = f.root.join("child.sh");
    let hidden = f.root.join("child.sh.hidden");
    fs::rename(&child, &hidden).unwrap();
    f.send("prop go 7:app://test.ft5b2b");
    f.wait_for_log(
        "go_refused reason=storage_unavailable",
        Duration::from_secs(10),
    );
    assert!(f.read("child.marks").is_empty());
    assert_eq!(f.count("storage_leave begin"), 0, "no notice, no leave");

    fs::rename(&hidden, &child).unwrap();
    f.launch();
    let (_, success) = f.unload_and_wait(Duration::from_secs(20));
    assert!(success);
    assert!(
        f.log().contains("qualify_"),
        "ordinary post-shutdown work ran"
    );
}
