//! Quiet exit when a downstream reader closes stdout early.
//!
//! Rust ignores `SIGPIPE`, so `eg query … | head` turns the next `println!`
//! into a panic ("failed printing to stdout: Broken pipe") and exit code 101,
//! which reads as a crash. A closed reader is not an error the operator can act
//! on: the output they wanted already arrived. [`install`] adds a panic hook
//! that exits with [`BROKEN_PIPE_EXIT_CODE`] and prints nothing for exactly
//! that panic, and defers to the previous hook for every other panic.
//!
//! The crate forbids `unsafe`, so restoring the default `SIGPIPE` disposition
//! through `libc` is not an option; matching the standard library's print
//! panic is the safe-Rust equivalent.

/// Exit code for a write to a closed stdout: 128 + `SIGPIPE` (13), the status
/// a shell reports for a process that the signal terminated.
pub const BROKEN_PIPE_EXIT_CODE: i32 = 141;

/// Installs the broken-pipe panic hook. Call once at the top of `main`.
pub fn install() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied());
        if message.is_some_and(is_stdout_broken_pipe) {
            std::process::exit(BROKEN_PIPE_EXIT_CODE);
        }
        previous(info);
    }));
}

/// `true` when a panic message is the standard library's failure to print to
/// a stdout whose reader has gone away.
///
/// The message is `failed printing to stdout: <io error>`. A broken pipe reads
/// `Broken pipe (os error 32)` on Unix; on Windows a closed pipe reports
/// `os error 232` (`ERROR_NO_DATA`) or `os error 109` (`ERROR_BROKEN_PIPE`).
/// Any other stdout failure (a full disk behind a redirect, say) is a real
/// error and still panics loudly.
#[must_use]
pub fn is_stdout_broken_pipe(message: &str) -> bool {
    let Some(error) = message.strip_prefix("failed printing to stdout: ") else {
        return false;
    };
    error.contains("Broken pipe")
        || error.contains("(os error 232)")
        || error.contains("(os error 109)")
}

#[cfg(test)]
mod tests {
    use super::is_stdout_broken_pipe;

    #[test]
    fn unix_broken_pipe_print_panic_is_recognized() {
        assert!(is_stdout_broken_pipe(
            "failed printing to stdout: Broken pipe (os error 32)"
        ));
    }

    #[test]
    fn windows_closed_pipe_print_panics_are_recognized() {
        assert!(is_stdout_broken_pipe(
            "failed printing to stdout: The pipe is being closed. (os error 232)"
        ));
        assert!(is_stdout_broken_pipe(
            "failed printing to stdout: The pipe has been ended. (os error 109)"
        ));
    }

    #[test]
    fn other_stdout_failures_still_panic() {
        assert!(!is_stdout_broken_pipe(
            "failed printing to stdout: No space left on device (os error 28)"
        ));
    }

    #[test]
    fn unrelated_panics_and_stderr_failures_are_not_swallowed() {
        assert!(!is_stdout_broken_pipe("index out of bounds: Broken pipe"));
        assert!(!is_stdout_broken_pipe(
            "failed printing to stderr: Broken pipe (os error 32)"
        ));
    }
}
