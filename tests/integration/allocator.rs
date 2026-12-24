//! The allocator of the shipped binaries (ADR 0022).

#![cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]

use assert_cmd::Command;

/// Both binaries run on jemalloc, with the thread that gives freed memory back
/// while the process is idle. Without that thread an idle server keeps it.
#[test]
fn both_binaries_return_freed_memory_while_idle() {
    for binary in ["egregore", "eg"] {
        let output = Command::cargo_bin(binary)
            .expect("the binary is built")
            .arg("--version")
            .env("_RJEM_MALLOC_CONF", "stats_print:true")
            .output()
            .expect("the binary runs");
        let stats = String::from_utf8_lossy(&output.stderr);
        assert!(
            stats.contains("opt.background_thread: true"),
            "{binary}: {stats}"
        );
    }
}
