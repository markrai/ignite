//! Non-panicking standard-stream output (U1B.1). Mirrors `scribe-lifecycle/src/stdio.rs`.
//!
//! `std::print!`/`println!` panic when the write fails ("failed printing to stdout"). The child's
//! stdout/stderr are the host-opened log file on `/mnt/us`, which can
//! disappear (USB drive mode) or fail with EIO/EPIPE/ENOSPC. Diagnostics must never terminate the
//! process, so the crate root shadows the four print macros with these best-effort writers.
//!
//! No buffering beyond std's bounded stdout `LineWriter`, no background worker, no retry. When the
//! host routes output to a RAM log it also sets a byte budget (see `BUDGET_ENV`).

use std::fmt;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;

/// U1B.1a: per-process byte budget for stdout+stderr, set by the lifecycle host when the child's
/// output goes to a RAM (tmpfs) log. Unset (CLI use, standalone runs) means unlimited.
pub const BUDGET_ENV: &str = "IGNITE_STDIO_BUDGET_BYTES";
static BUDGET: OnceLock<Option<u64>> = OnceLock::new();
static USED: AtomicU64 = AtomicU64::new(0);
static EXHAUSTED: AtomicBool = AtomicBool::new(false);

fn budget() -> Option<u64> {
    *BUDGET.get_or_init(|| {
        std::env::var(BUDGET_ENV)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
    })
}

/// None: write normally. Some(None): drop. Some(Some(marker)): write marker instead, then drop.
fn admit(len: u64) -> Option<Option<&'static str>> {
    let budget = budget()?;
    if EXHAUSTED.load(Ordering::Relaxed) {
        return Some(None);
    }
    if USED.fetch_add(len, Ordering::Relaxed) + len <= budget {
        return None;
    }
    if EXHAUSTED.swap(true, Ordering::Relaxed) {
        Some(None)
    } else {
        Some(Some("log_budget_exhausted further_output=dropped\n"))
    }
}

fn emit<W: Write>(stream: &mut W, args: fmt::Arguments<'_>, newline: bool) {
    if budget().is_none() {
        let _ = write_to(stream, args, newline);
        return;
    }
    let mut text = fmt::format(args);
    if newline {
        text.push('\n');
    }
    match admit(text.len() as u64) {
        None => {
            let _ = stream.write_all(text.as_bytes());
        }
        Some(Some(marker)) => {
            let _ = stream.write_all(marker.as_bytes());
        }
        Some(None) => {}
    }
}

/// Best-effort formatted write to stdout. Errors are discarded.
pub fn out(args: fmt::Arguments<'_>, newline: bool) {
    emit(&mut io::stdout().lock(), args, newline);
}

/// Best-effort formatted write to stderr. Errors are discarded.
pub fn err(args: fmt::Arguments<'_>, newline: bool) {
    emit(&mut io::stderr().lock(), args, newline);
}

/// Shared body, exposed for fault-injection tests with failing writers.
pub fn write_to<W: Write>(
    stream: &mut W,
    args: fmt::Arguments<'_>,
    newline: bool,
) -> io::Result<()> {
    stream.write_fmt(args)?;
    if newline {
        stream.write_all(b"\n")?;
    }
    Ok(())
}

/// Crate-root shadows of the std print macros. Under `cfg(test)` they defer to std so libtest
/// output capture keeps working; the production behavior is covered by subprocess tests.
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! println {
    () => { $crate::stdio::out(::core::format_args!(""), true) };
    ($($arg:tt)*) => { $crate::stdio::out(::core::format_args!($($arg)*), true) };
}
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! print {
    ($($arg:tt)*) => { $crate::stdio::out(::core::format_args!($($arg)*), false) };
}
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! eprintln {
    () => { $crate::stdio::err(::core::format_args!(""), true) };
    ($($arg:tt)*) => { $crate::stdio::err(::core::format_args!($($arg)*), true) };
}
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! eprint {
    ($($arg:tt)*) => { $crate::stdio::err(::core::format_args!($($arg)*), false) };
}

#[cfg(test)]
mod tests {
    use super::write_to;
    use std::io::{self, Write};

    struct Failing(io::ErrorKind);
    impl Write for Failing {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(self.0))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::from(self.0))
        }
    }

    #[test]
    fn failing_streams_return_errors_instead_of_panicking() {
        for kind in [
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::Other, // EIO surfaces as Other/Uncategorized
            io::ErrorKind::WriteZero,
        ] {
            let mut sink = Failing(kind);
            assert!(write_to(&mut sink, format_args!("x={}", 1), true).is_err());
        }
    }

    #[test]
    fn successful_stream_receives_line() {
        let mut buf = Vec::new();
        write_to(&mut buf, format_args!("a={} b={}", 1, "two"), true).unwrap();
        assert_eq!(buf, b"a=1 b=two\n");
    }

    #[test]
    fn process_stdout_and_stderr_failures_are_ignored() {
        // Exercise the real global writers on whatever the test harness attached; must not panic.
        super::out(format_args!("stdio-selftest"), true);
        super::err(format_args!("stdio-selftest"), true);
    }
}
