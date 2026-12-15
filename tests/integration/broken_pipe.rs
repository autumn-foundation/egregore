//! `eg … | head` must not crash when the reader closes stdout early.

use std::process::{Command, Stdio};

/// Runs `bin args` with stdout connected to a pipe whose read end is already
/// closed, so the first write fails with a broken pipe deterministically.
fn run_with_closed_stdout(bin: &str, args: &[&str]) -> std::process::Output {
    let (reader, writer) = std::io::pipe().expect("create pipe");
    drop(reader);
    Command::new(bin)
        .args(args)
        .stdout(Stdio::from(writer))
        .stderr(Stdio::piped())
        .output()
        .expect("run binary")
}

#[cfg(unix)]
#[test]
fn closed_stdout_exits_141_without_a_panic_message() {
    for bin in [env!("CARGO_BIN_EXE_egregore"), env!("CARGO_BIN_EXE_eg")] {
        let output = run_with_closed_stdout(bin, &["query", "lanes"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(aletheia_egregore::broken_pipe::BROKEN_PIPE_EXIT_CODE),
            "{bin}: stderr={stderr}"
        );
        assert!(stderr.is_empty(), "{bin}: expected no stderr, got {stderr}");
    }
}

#[test]
fn open_stdout_still_succeeds() {
    let output = Command::new(env!("CARGO_BIN_EXE_eg"))
        .args(["query", "lanes"])
        .output()
        .expect("run eg");
    assert!(output.status.success());
    assert!(!output.stdout.is_empty());
}
