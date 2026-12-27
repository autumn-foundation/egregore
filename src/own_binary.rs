//! The path that starts this program again as a child.
//!
//! An install puts a new file over the running binary. From then on
//! [`std::env::current_exe`] answers `<path> (deleted)` on Linux, which names
//! no file. A path read before the install names the new version, or nothing.
//! So a long-running `eg serve` could not start its readers (2026-12-27).

use std::{io, path::PathBuf};

/// The link of the kernel to the file that this process runs. A child reads
/// it before its `exec`, when it still names the file of the parent. It works
/// after that file lost its name, and it is the same version as the parent.
#[cfg(target_os = "linux")]
const SELF: &str = "/proc/self/exe";

/// The path to give to [`std::process::Command`] to run this program again.
///
/// Use it only for a direct child. Another program that gets the path starts
/// itself.
///
/// # Errors
///
/// Returns an error when the system does not name the running file.
pub fn own_binary() -> io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    if std::fs::metadata(SELF).is_ok() {
        return Ok(PathBuf::from(SELF));
    }
    std::env::current_exe()
}
