#![cfg(target_os = "linux")]
//! U1B.1: diagnostics written to a failing destination must never terminate scribe-app.
//!
//! The child's stdout/stderr are the host-opened log on `/mnt/us`; in USB drive mode writes fail
//! (EIO) and `std::println!` would panic. Covered here: ENOSPC (`/dev/full`), EPIPE (reader gone),
//! EBADF (descriptor closed), for both the library (runtime) and the binary (CLI) print sites.

use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};

const CHILD_MODE: &str = "IGNITE_U1B1_STDIO_CHILD";

/// Child body: redirect fd 1/2 to a failing destination, then print through the library.
fn child_main(mode: &str) -> ! {
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let mut pipe = [0; 2];
    assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
    unsafe { libc::close(pipe[0]) }; // reader gone: writes fail with EPIPE
    let target = match mode {
        "full" => full.as_raw_fd(),
        "epipe" => pipe[1],
        "closed" => -1,
        other => panic!("unknown mode {other}"),
    };
    for fd in [1, 2] {
        if target < 0 {
            unsafe { libc::close(fd) };
        } else {
            assert_eq!(unsafe { libc::dup2(target, fd) }, fd);
        }
    }
    // SIGPIPE is ignored by the Rust runtime, so EPIPE surfaces as an error, not a signal.
    for i in 0..200 {
        scribe_app::launch_clock::mark(&format!("u1b1-{i}"));
        scribe_app::launch_clock::mem_sample("u1b1");
    }
    std::process::exit(0);
}

fn run_child(mode: &str) -> std::process::ExitStatus {
    Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "library_print_sites_survive_failing_streams",
            "--nocapture",
        ])
        .env(CHILD_MODE, mode)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
}

#[test]
fn library_print_sites_survive_failing_streams() {
    if let Ok(mode) = std::env::var(CHILD_MODE) {
        child_main(&mode);
    }
    for mode in ["full", "epipe", "closed"] {
        let status = run_child(mode);
        assert_eq!(
            status.code(),
            Some(0),
            "mode={mode}: a print failure terminated the process ({status})"
        );
    }
}

#[test]
fn binary_print_sites_survive_failing_streams() {
    // `--inspect-storage-library` without its operands reports a usage error via eprintln! and
    // exits 1 without touching storage. A print panic would exit 101.
    let full = || {
        Stdio::from(
            std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap(),
        )
    };
    let status = Command::new(env!("CARGO_BIN_EXE_scribe-app"))
        .arg("--inspect-storage-library")
        .stdin(Stdio::null())
        .stdout(full())
        .stderr(full())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));

    let mut child = Command::new(env!("CARGO_BIN_EXE_scribe-app"))
        .arg("--inspect-storage-library")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    drop(child.stderr.take());
    assert_eq!(child.wait().unwrap().code(), Some(1));
}

const BUDGET_CHILD_MODE: &str = "IGNITE_U1B1A_BUDGET_CHILD";

#[test]
fn output_budget_writes_one_marker_then_drops_without_failing() {
    if std::env::var(BUDGET_CHILD_MODE).is_ok() {
        for i in 0..500 {
            scribe_app::launch_clock::mark(&format!("u1b1a-{i}"));
        }
        std::process::exit(0);
    }
    let path = std::env::temp_dir().join(format!("ignite-u1b1a-budget-{}.log", std::process::id()));
    let file = std::fs::File::create(&path).unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "output_budget_writes_one_marker_then_drops_without_failing",
            "--nocapture",
        ])
        .env(BUDGET_CHILD_MODE, "1")
        .env("IGNITE_STDIO_BUDGET_BYTES", "1000")
        .stdin(Stdio::null())
        .stdout(Stdio::from(file.try_clone().unwrap()))
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(0));
    let text = std::fs::read_to_string(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    // libtest's own "running 1 test" banner is written by the harness, not our budgeted macros.
    let ours: String = text
        .lines()
        .filter(|l| l.starts_with("launch_ms") || l.starts_with("log_budget"))
        .map(|l| format!("{l}\n"))
        .collect();
    assert_eq!(ours.matches("log_budget_exhausted").count(), 1, "{ours}");
    let budgeted = ours.len() - "log_budget_exhausted further_output=dropped\n".len();
    assert!(budgeted <= 1000, "budget exceeded: {budgeted}");
    assert!(ours.trim_end().ends_with("further_output=dropped"));
}
