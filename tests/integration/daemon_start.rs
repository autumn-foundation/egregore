//! `eg daemon start` names why its daemon failed to start (issue #668).

#![cfg(feature = "embedded-aletheiadb")]

use std::{
    net::TcpListener,
    path::Path,
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

use assert_cmd::cargo::cargo_bin;

/// The startup timeout in `src/daemon.rs`: a start that waited it out took at
/// least this long.
const START_TIMEOUT: Duration = Duration::from_secs(10);

fn daemon(verb: &str, data_dir: &Path, extra: &[&str]) -> Output {
    Command::new(cargo_bin("egregore"))
        .args(["daemon", verb, "--data-dir"])
        .arg(data_dir)
        .args(extra)
        .stdin(Stdio::null())
        .output()
        .expect("egregore should execute")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn start_on_a_held_port_names_the_bind_failure_without_waiting_out_the_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("store");
    let holder = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = holder.local_addr().unwrap().port().to_string();

    let started = Instant::now();
    let output = daemon("start", &data_dir, &["--port", &port]);
    let elapsed = started.elapsed();

    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.starts_with("daemon_start_failed: "), "{stderr}");
    assert!(
        stderr.contains(&format!("failed to bind 127.0.0.1:{port}: ")),
        "{stderr}"
    );
    assert!(stderr.contains("--port 0"), "{stderr}");
    assert!(elapsed < START_TIMEOUT, "waited {elapsed:?}: {stderr}");

    // The failed start leaves nothing behind that blocks the next one.
    let retry = daemon("start", &data_dir, &["--port", "0"]);
    let stop = daemon("stop", &data_dir, &[]);
    assert!(retry.status.success(), "{}", self::stderr(&retry));
    assert!(stop.status.success(), "{}", self::stderr(&stop));
}

#[test]
fn start_repeats_the_error_that_daemon_run_prints() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("store");
    let args = ["--port", "0", "--token-ttl-ms", "0"];

    let run = daemon("run", &data_dir, &args);
    let start = daemon("start", &data_dir, &args);

    assert_eq!(run.status.code(), Some(1));
    assert_eq!(start.status.code(), Some(1));
    let cause = stderr(&run);
    assert!(cause.contains("--token-ttl-ms must be positive"), "{cause}");
    assert!(stderr(&start).ends_with(&cause), "{}", stderr(&start));
}
