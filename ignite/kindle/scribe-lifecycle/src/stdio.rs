//! Non-panicking standard-stream output (U1B.1).
//!
//! `std::print!`/`println!` panic when the write fails ("failed printing to stdout"). The host's
//! stdout is whatever appmgrd attached, and diagnostics may be redirected to `/mnt/us`, which can
//! disappear (USB drive mode) or fail with EIO/EPIPE/ENOSPC. Diagnostics must never terminate the
//! process, so the crate root shadows the four print macros with these best-effort writers.
//!
//! No buffering beyond std's bounded stdout `LineWriter`, no background worker, no retry.

use std::fmt;
use std::io::{self, Write};

/// Best-effort formatted write to stdout. Errors are discarded.
pub fn out(args: fmt::Arguments<'_>, newline: bool) {
    let mut stream = io::stdout().lock();
    let _ = write_to(&mut stream, args, newline);
}

/// Best-effort formatted write to stderr. Errors are discarded.
pub fn err(args: fmt::Arguments<'_>, newline: bool) {
    let mut stream = io::stderr().lock();
    let _ = write_to(&mut stream, args, newline);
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
