#![allow(missing_docs)]
#![cfg(feature = "embedded-aletheiadb")]

use std::{
    fs,
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command as ProcessCommand, Stdio},
    thread,
    time::{Duration, Instant},
};

#[cfg(feature = "embeddings")]
use aletheia_egregore::embeddings::{EmbeddingVectorKey, EmbeddingVectorMap};
use aletheia_egregore::{
    adapters::{EmbeddedAletheiaSink, GraphSink},
    daemon::{
        DaemonClient, DaemonMetadata as ClientDaemonMetadata, DaemonState, StoreLease,
        discover_runtime_dir_for_working_dir, runtime_dir_for_data_dir, runtime_metadata_is_stale,
    },
    import_traj,
    ir::{
        AGENT_MEMORY_SCHEMA_VERSION, EdgeLabel, EvidenceLink, GraphRecord, IdentitySource,
        NodeKind, PROJECT_SCHEMA_VERSION, RepositoryIdentityPayload, SCHEMA_VERSION,
        SEMANTIC_SCHEMA_VERSION, SourceSpan, TemporalMetadata, USER_CONTEXT_SCHEMA_VERSION,
        agent_memory_stable_id, stable_id, user_context_stable_id,
    },
    traj::ImportOptions,
};
use assert_cmd::Command;
use predicates::prelude::*;
use serde::Deserialize;

fn fixture_repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rust_basic")
}

#[derive(Debug, Deserialize)]
pub struct DaemonMetadata {
    schema_version: u32,
    pid: u32,
    address: String,
    token: String,
    data_dir: PathBuf,
    version: String,
    started_at_unix_ms: serde_json::Value,
    state: String,
    api_version: Option<String>,
    transports: Option<Vec<serde_json::Value>>,
    token_expires_at_unix_ms: Option<serde_json::Value>,
    daemons_index_url: Option<String>,
}

#[test]
fn daemon_status_surfaces_idle_pressure_contract() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);

    let response = http_get_authed(&metadata, "/v1/status");
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "GET /v1/status should return 200, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(body["api_version"], "v1", "status must surface api_version");
    assert!(
        body.get("data_dir").is_some(),
        "status must surface store identity (data_dir), got {body}"
    );
    let pressure = &body["pressure"];
    assert_eq!(
        pressure["state"], "idle",
        "a daemon with no write pressure must report idle, got {body}"
    );
    assert_eq!(
        pressure["alive"], true,
        "pressure must report the daemon as alive, got {body}"
    );
    assert!(
        pressure["queue_capacity"].as_u64().is_some(),
        "pressure must expose a bounded queue_capacity, got {body}"
    );
    assert_eq!(
        pressure["total_rejections"], 0,
        "an idle daemon must report zero rejections, got {body}"
    );
    assert!(
        pressure["recent_events"]
            .as_array()
            .is_some_and(std::vec::Vec::is_empty),
        "an idle daemon must have no pressure events, got {body}"
    );

    // The CLI renders the pressure state and idle guidance to stdout.
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("daemon")
        .arg("status")
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success()
        .stdout(predicate::str::contains("pressure: idle"));

    daemon.stop();
}

#[test]
fn foreground_daemon_status_stop_and_requires_auth() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");

    let mut daemon = start_daemon(&data_dir);

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("daemon")
        .arg("status")
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success()
        .stdout(predicate::str::contains("daemon running"))
        .stderr(predicate::str::is_empty());

    let metadata = read_metadata(&data_dir);
    let response = http_request(
        &metadata.address,
        "GET /v1/status HTTP/1.1\r\nHost: egregore\r\nConnection: close\r\n\r\n",
    );
    assert!(
        response.starts_with("HTTP/1.1 401"),
        "status endpoint should require auth, got {response}"
    );

    daemon.stop();
}

#[test]
fn daemon_status_rejects_copied_metadata_for_another_data_dir() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let first_data_dir = temp.path().join("first-store");
    let second_data_dir = temp.path().join("second-store");
    let mut daemon = start_daemon(&second_data_dir);
    let second_metadata_path = runtime_dir(&second_data_dir).join("egregored.json");
    let first_metadata_path = runtime_dir(&first_data_dir).join("egregored.json");
    let second_metadata = fs::read_to_string(&second_metadata_path)
        .expect("second daemon metadata should be readable");
    {
        let _lease = StoreLease::acquire(&first_data_dir)
            .expect("lease should be acquired to secure first runtime dir");
    }
    fs::write(&first_metadata_path, second_metadata)
        .expect("copied daemon metadata should be written");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("daemon")
        .arg("status")
        .arg("--data-dir")
        .arg(&first_data_dir)
        .assert()
        .failure()
        .stderr(predicate::str::contains("daemon not running"));

    daemon.stop();
}

#[test]
fn daemon_status_propagates_runtime_lock_inspection_errors() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let runtime_dir = runtime_dir(&data_dir);
    {
        let _lease =
            StoreLease::acquire(&data_dir).expect("lease should be acquired to secure runtime dir");
    }
    fs::write(
        runtime_dir.join("egregored.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema_version": 1,
            "pid": 999_994,
            "address": "127.0.0.1:9",
            "token": "bad-lock-token",
            "data_dir": data_dir,
            "version": env!("CARGO_PKG_VERSION"),
            "started_at_unix_ms": 1_u64,
            "state": "running"
        }))
        .expect("metadata should serialize"),
    )
    .expect("metadata should write");
    let lock_path = runtime_dir.join("egregored.lock");
    if lock_path.exists() {
        fs::remove_file(&lock_path).expect("lock file should be removed");
    }
    fs::create_dir(&lock_path).expect("bad lock path should be created as a directory");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("daemon")
        .arg("status")
        .arg("--data-dir")
        .arg(temp.path().join("store"))
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("failed to open")
                .and(predicate::str::contains("egregored.lock")),
        );
}

#[test]
fn daemon_stop_does_not_wait_for_slow_request_headers() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let mut stream =
        TcpStream::connect(&metadata.address).expect("slow request connection should open");
    stream
        .write_all(b"POST /v1/status HTTP/1.1\r\nHost: egregore\r\n")
        .expect("partial request should write");
    thread::sleep(Duration::from_millis(100));

    let started = Instant::now();
    daemon.stop();
    let threshold = if cfg!(windows) { 60 } else { 5 };
    assert!(
        started.elapsed() < Duration::from_secs(threshold),
        "daemon shutdown should not wait for a trickling request"
    );
}

#[test]
fn second_daemon_for_same_data_dir_fails() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let runtime_dir = runtime_dir(&data_dir);

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("daemon")
        .arg("run")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--port")
        .arg("0")
        .assert()
        .failure()
        .stderr(predicate::str::contains("daemon already running"))
        .stderr(predicate::str::contains(format!("pid {}", metadata.pid)))
        .stderr(predicate::str::contains(runtime_dir.display().to_string()));

    daemon.stop();
}

#[test]
fn daemon_runtime_dir_contract_conforms() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join(".egregore");
    fs::create_dir_all(data_dir.join("nested").join("work"))
        .expect("working subdir should be created");
    let mut daemon = start_daemon(&data_dir);

    let runtime_dir = runtime_dir_for_data_dir(&data_dir);
    let canonical_data_dir = data_dir
        .canonicalize()
        .expect("daemon data dir should canonicalize");
    assert_eq!(
        runtime_dir,
        canonical_data_dir.with_file_name(".egregore.egregore-runtime"),
        "runtime dir must be adjacent to, not nested inside, the data dir"
    );
    assert!(runtime_dir.is_dir(), "runtime dir should exist");
    assert!(runtime_dir.join("egregored.lock").exists());
    assert!(runtime_dir.join("egregored.json").exists());
    wait_for_path(&runtime_dir.join("idempotency.json"));
    assert!(runtime_dir.join("idempotency.json").exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let runtime_mode = fs::metadata(&runtime_dir)
            .expect("runtime dir metadata")
            .permissions()
            .mode()
            & 0o777;
        let lock_mode = fs::metadata(runtime_dir.join("egregored.lock"))
            .expect("lock metadata")
            .permissions()
            .mode()
            & 0o777;
        let metadata_mode = fs::metadata(runtime_dir.join("egregored.json"))
            .expect("metadata file metadata")
            .permissions()
            .mode()
            & 0o777;

        assert_eq!(runtime_mode, 0o700);
        assert_eq!(lock_mode, 0o600);
        assert_eq!(metadata_mode, 0o600);
    }

    let metadata = read_metadata(&data_dir);
    assert_eq!(metadata.schema_version, 1);
    assert_ne!(metadata.pid, 0);
    assert!(!metadata.address.is_empty());
    assert!(!metadata.token.is_empty());
    assert_eq!(metadata.data_dir, canonical_data_dir);
    assert_eq!(metadata.version, env!("CARGO_PKG_VERSION"));
    assert!(metadata.started_at_unix_ms.is_u64() || metadata.started_at_unix_ms.is_string());
    assert_eq!(metadata.state, "running");
    assert!(metadata.api_version.is_none());
    assert!(metadata.transports.is_none());
    assert!(metadata.token_expires_at_unix_ms.is_none());
    assert!(metadata.daemons_index_url.is_none());

    let working_dir = data_dir.join("nested").join("work");
    assert_eq!(
        discover_runtime_dir_for_working_dir(&working_dir, None)
            .expect("walk-up discovery should find daemon runtime dir"),
        runtime_dir
    );

    let env_data_dir = temp.path().join("other-store");
    fs::create_dir_all(&env_data_dir).expect("env data dir should be created");
    let env_runtime_dir = runtime_dir_for_data_dir(&env_data_dir);
    fs::create_dir_all(&env_runtime_dir).expect("env runtime dir should be created");
    assert_eq!(
        discover_runtime_dir_for_working_dir(&working_dir, Some(env_data_dir.as_path()))
            .expect("env data dir should short-circuit walk-up discovery"),
        env_runtime_dir
    );

    daemon.stop();
    let stopped_metadata = read_metadata(&data_dir);
    assert_eq!(stopped_metadata.state, "stopped");
    assert!(
        runtime_dir.join("egregored.json").exists(),
        "graceful shutdown should preserve metadata for status/forensics"
    );
    assert!(
        runtime_metadata_is_stale(&data_dir).expect("stale check should inspect lock"),
        "stopped metadata with an unheld lock is stale for client connection"
    );
}

#[test]
fn daemon_client_rejects_future_runtime_metadata_schema() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    fs::create_dir_all(&data_dir).expect("data dir should be created");
    let runtime_dir = runtime_dir_for_data_dir(&data_dir);
    {
        let _lease =
            StoreLease::acquire(&data_dir).expect("lease should be acquired to secure runtime dir");
    }
    fs::write(
        runtime_dir.join("egregored.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema_version": 2,
            "pid": 1234,
            "address": "127.0.0.1:9",
            "token": "test-token",
            "data_dir": data_dir.canonicalize().expect("data dir should canonicalize"),
            "version": env!("CARGO_PKG_VERSION"),
            "started_at_unix_ms": 1,
            "state": "running"
        }))
        .expect("metadata should serialize"),
    )
    .expect("future metadata should be written");

    let Err(error) = DaemonClient::from_data_dir(&data_dir) else {
        panic!("future daemon runtime schema should be rejected");
    };
    assert!(
        error
            .to_string()
            .contains("unsupported daemon runtime schema_version 2"),
        "future runtime schema should fail explicitly, got {error:#}"
    );
}

#[test]
fn runtime_discovery_rejects_non_directory_runtime_candidates() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let working_dir = temp.path().join("repo").join("src");
    fs::create_dir_all(&working_dir).expect("working dir should be created");

    let env_data_dir = temp.path().join("env-store");
    fs::create_dir_all(&env_data_dir).expect("env data dir should be created");
    let env_runtime_dir = runtime_dir_for_data_dir(&env_data_dir);
    fs::write(&env_runtime_dir, "not a directory")
        .expect("runtime candidate file should be written");
    let env_error =
        discover_runtime_dir_for_working_dir(&working_dir, Some(env_data_dir.as_path()))
            .expect_err("env runtime candidate file should not be accepted");
    assert!(
        env_error
            .to_string()
            .contains("no daemon for this directory"),
        "non-directory env runtime should be rejected as undiscoverable, got {env_error:#}"
    );

    let default_data_dir = temp.path().join("repo").join(".egregore");
    let default_runtime_dir = runtime_dir_for_data_dir(&default_data_dir);
    fs::write(&default_runtime_dir, "not a directory")
        .expect("default runtime candidate file should be written");
    let default_error = discover_runtime_dir_for_working_dir(&working_dir, None)
        .expect_err("walk-up runtime candidate file should not be accepted");
    assert!(
        default_error
            .to_string()
            .contains("no daemon for this directory"),
        "non-directory walk-up runtime should be rejected as undiscoverable, got {default_error:#}"
    );
}

#[cfg(unix)]
#[test]
fn store_lease_rejects_symlinked_runtime_dir() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    fs::create_dir_all(&data_dir).expect("data dir should be created");
    let runtime_dir = runtime_dir_for_data_dir(&data_dir);
    let symlink_target = temp.path().join("symlink-target-runtime");
    fs::create_dir_all(&symlink_target).expect("symlink target should be created");
    std::os::unix::fs::symlink(&symlink_target, &runtime_dir)
        .expect("runtime dir symlink should be created");

    let Err(error) = StoreLease::acquire(&data_dir) else {
        panic!("symlinked runtime dir should be rejected");
    };
    assert!(
        error.to_string().contains("runtime_permissions_unsafe")
            && error.to_string().contains("symlink"),
        "symlinked runtime dir should fail as unsafe, got {error:#}"
    );
}

#[cfg(unix)]
#[test]
fn store_lease_rejects_symlinked_lock_file() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    fs::create_dir_all(&data_dir).expect("data dir should be created");
    let runtime_dir = runtime_dir_for_data_dir(&data_dir);
    fs::create_dir_all(&runtime_dir).expect("runtime dir should be created");
    let symlink_target = temp.path().join("target-lock");
    fs::write(&symlink_target, "target").expect("symlink target file should be written");
    std::os::unix::fs::symlink(&symlink_target, runtime_dir.join("egregored.lock"))
        .expect("lock file symlink should be created");

    let Err(error) = StoreLease::acquire(&data_dir) else {
        panic!("symlinked lock file should be rejected");
    };
    assert!(
        error.to_string().contains("runtime_permissions_unsafe")
            && error.to_string().contains("symlink"),
        "symlinked lock file should fail as unsafe, got {error:#}"
    );
}

/// RED: fails until the Windows ACL TODO is removed from the doc and replaced
/// with the implemented permission contract.
#[test]
fn daemon_runtime_windows_acl_todo_removed_from_docs() {
    let schema = read_repo_text("docs/schema/daemon-runtime.md");
    assert!(
        !schema.contains("TODO(windows-acl-runtime-permissions)"),
        "daemon-runtime.md must not contain the Windows ACL TODO after implementation; \
         remove the TODO marker and state the enforced Windows permission contract"
    );
    let plan = read_repo_text("docs/plans/2026-05-17-egregore-daemon-design.md");
    assert!(
        !plan.contains("TODO(windows-acl-runtime-permissions)"),
        "daemon design plan must not reference the Windows ACL TODO after implementation"
    );
}

/// On Windows: the runtime directory must have owner-only ACL after daemon
/// startup, with no broad-group (Everyone / BUILTIN\\Users / Authenticated
/// Users / Guests) read, write, or delete access.
#[cfg(windows)]
#[test]
fn windows_runtime_dir_acl_restricts_to_owner_after_enforce() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    fs::create_dir_all(&data_dir).expect("data dir should be created");

    // Acquiring the lease creates the runtime dir and enforces permissions.
    let lease = StoreLease::acquire(&data_dir).expect("lease should be acquired");

    let runtime_dir = runtime_dir_for_data_dir(&data_dir);
    assert!(
        !windows_acl_has_broad_access_for_test(&runtime_dir),
        "runtime dir must not grant access to broad groups after enforcement"
    );
    drop(lease);
}

/// On Windows: every runtime credential file must have owner-only ACL after
/// daemon startup.
#[cfg(windows)]
#[test]
fn windows_runtime_file_acl_restricts_to_owner_after_enforce() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    fs::create_dir_all(&data_dir).expect("data dir should be created");

    let lease = StoreLease::acquire(&data_dir).expect("lease should be acquired");
    let runtime_dir = runtime_dir_for_data_dir(&data_dir);
    let lock_path = runtime_dir.join("egregored.lock");

    assert!(
        !windows_acl_has_broad_access_for_test(&lock_path),
        "lock file must not grant access to broad groups after enforcement"
    );
    drop(lease);
}

/// On Windows: a pre-existing runtime directory that has been given permissive
/// access (e.g. Everyone-read) must cause daemon startup to fail with
/// `runtime_permissions_unsafe` before serving requests.
#[cfg(windows)]
#[test]
fn windows_permissive_runtime_dir_fails_startup() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    fs::create_dir_all(&data_dir).expect("data dir should be created");

    // Create the runtime dir and immediately broaden its ACL.
    let runtime_dir = runtime_dir_for_data_dir(&data_dir);
    fs::create_dir_all(&runtime_dir).expect("runtime dir should be created");
    windows_add_everyone_access_for_test(&runtime_dir);

    let err = StoreLease::acquire(&data_dir)
        .expect_err("startup with permissive runtime dir ACL should fail");
    assert!(
        err.to_string().contains("runtime_permissions_unsafe"),
        "permissive runtime dir should fail as unsafe, got {err:#}"
    );
}

/// On Windows: a pre-existing runtime lock file with permissive access must
/// cause startup to fail with `runtime_permissions_unsafe` before any credentials
/// are written.
#[cfg(windows)]
#[test]
fn windows_permissive_runtime_lock_file_fails_startup() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    fs::create_dir_all(&data_dir).expect("data dir should be created");

    let runtime_dir = runtime_dir_for_data_dir(&data_dir);
    fs::create_dir_all(&runtime_dir).expect("runtime dir should be created");
    let lock_path = runtime_dir.join("egregored.lock");
    fs::write(&lock_path, b"").expect("lock file should be written");
    windows_add_everyone_access_for_test(&lock_path);

    let err = StoreLease::acquire(&data_dir)
        .expect_err("startup with permissive lock file ACL should fail");
    assert!(
        err.to_string().contains("runtime_permissions_unsafe"),
        "permissive lock file should fail as unsafe, got {err:#}"
    );
}

/// On Windows: `eg daemon status` must report `runtime_permissions_unsafe` and
/// must not send the bearer token to the reported daemon address when the
/// runtime metadata file has permissive Windows access.
#[cfg(windows)]
#[test]
fn windows_status_with_permissive_metadata_acl_does_not_send_token() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);

    // Read the real token before tampering so we can assert it's not leaked.
    let live_metadata = read_running_metadata(&data_dir);
    let token = &live_metadata.token;

    // Wait for the daemon to be listening on its TCP port.
    // This guarantees that the daemon's startup (including the post-rename private ACL enforcement)
    // has completely finished and its powershell process has exited.
    let start_wait = Instant::now();
    loop {
        if let Ok(mut stream) = TcpStream::connect(&live_metadata.address) {
            let _ = stream.write_all(b"GET /v1/health HTTP/1.1\r\nConnection: close\r\n\r\n");
            let mut buf = [0; 16];
            let _ = stream.read(&mut buf);
            break;
        }
        assert!(
            start_wait.elapsed() < Duration::from_secs(30),
            "daemon at {} did not become ready",
            live_metadata.address
        );
        thread::sleep(Duration::from_millis(50));
    }

    let runtime_dir = runtime_dir_for_data_dir(&data_dir);
    let metadata_path = runtime_dir.join("egregored.json");

    // Broaden the metadata ACL while the daemon is still running.
    windows_add_everyone_access_for_test(&metadata_path);

    // DaemonClient::from_data_dir should refuse to read the credential.
    let err = aletheia_egregore::daemon::DaemonClient::from_data_dir(&data_dir)
        .expect_err("client should refuse metadata with permissive ACL");
    assert!(
        err.to_string().contains("runtime_permissions_unsafe"),
        "permissive metadata ACL should fail as unsafe, got {err:#}"
    );
    assert!(
        !err.to_string().contains(token),
        "runtime_permissions_unsafe error must not include the bearer token"
    );

    // Since we corrupted the metadata ACL, `daemon.stop()` (which runs `eg daemon stop`)
    // will fail because the client refuses to read the permissive metadata.
    // Instead, we kill the daemon process directly.
    if let Some(mut child) = daemon.child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// On Windows: a pre-existing idempotency.json with permissive access must have
/// its ACL enforced (repaired to owner-only) before daemon startup completes.
#[cfg(windows)]
#[test]
fn windows_permissive_idempotency_acl_repaired_on_startup() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    fs::create_dir_all(&data_dir).expect("data dir should be created");

    // Start and stop the daemon once to create a correctly-secured runtime directory.
    let mut initial_daemon = start_daemon(&data_dir);
    initial_daemon.stop();

    let runtime_dir = runtime_dir_for_data_dir(&data_dir);
    let idempotency_path = runtime_dir.join("idempotency.json");
    fs::write(&idempotency_path, br#"{"entries":{}}"#).expect("idempotency file should be written");
    windows_add_everyone_access_for_test(&idempotency_path);

    assert!(
        windows_acl_has_broad_access_for_test(&idempotency_path),
        "idempotency file must have broad access before daemon startup"
    );

    let mut daemon = start_daemon(&data_dir);
    daemon.stop();

    assert!(
        !windows_acl_has_broad_access_for_test(&idempotency_path),
        "idempotency file ACL must be repaired to owner-only on daemon startup"
    );
}

#[cfg(windows)]
#[allow(clippy::option_if_let_else, clippy::uninlined_format_args)]
fn clean_windows_path_for_test(path: &Path) -> std::path::PathBuf {
    let path_str = path.to_string_lossy();
    if let Some(stripped) = path_str.strip_prefix(r"\\?\UNC\") {
        std::path::PathBuf::from(format!(r"\\{}", stripped))
    } else if let Some(stripped) = path_str.strip_prefix(r"\\?\") {
        std::path::PathBuf::from(stripped)
    } else {
        path.to_path_buf()
    }
}

/// Add Everyone-read access to a path for test purposes only.
#[cfg(windows)]
#[allow(clippy::unnecessary_debug_formatting)]
fn windows_add_everyone_access_for_test(path: &Path) {
    let clean_path = clean_windows_path_for_test(path);
    // Use icacls to grant Everyone (SID: S-1-1-0) read access.
    // This is extremely fast, works across all Windows locales, and avoids the heavy
    // process-spawning overhead of powershell.exe under parallel test runs.
    let output = std::process::Command::new("icacls")
        .arg(&clean_path)
        .arg("/grant")
        .arg("*S-1-1-0:R")
        .output()
        .expect("icacls should run to add Everyone read access");
    println!(
        "ADD EVERYONE ACL OUTPUT: path={:?}, code={:?}, out={:?}, err={:?}",
        clean_path,
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success(),
        "icacls should add Everyone read access for test"
    );
    let debug_out = std::process::Command::new("icacls")
        .arg(&clean_path)
        .output()
        .unwrap();
    println!(
        "TEST ACL AFTER ADDING EVERYONE: path={:?}, out={:?}, err={:?}",
        clean_path,
        String::from_utf8_lossy(&debug_out.stdout),
        String::from_utf8_lossy(&debug_out.stderr)
    );
}

/// Returns true if the ACL on `path` has any Allow ACE for a principal other
/// than the current user or SYSTEM.  Mirrors the production `windows_acl_has_broad_access`
/// logic so tests catch the same class of violations.
#[cfg(windows)]
fn windows_acl_has_broad_access_for_test(path: &Path) -> bool {
    let clean_path = clean_windows_path_for_test(path);
    let script = r"
$ErrorActionPreference = 'Stop'
$target = $env:EGREGORE_ACL_PATH
$acl = Get-Acl -LiteralPath $target
$curSid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$sysSid = (New-Object System.Security.Principal.SecurityIdentifier(
    [System.Security.Principal.WellKnownSidType]::LocalSystemSid, $null)).Value
foreach ($ace in $acl.Access) {
    if ($ace.AccessControlType -eq 'Allow') {
        try {
            $sid = $ace.IdentityReference.Translate(
                [System.Security.Principal.SecurityIdentifier]).Value
            if ($sid -ne $curSid -and $sid -ne $sysSid) { exit 1 }
        } catch { exit 1 }
    }
}
exit 0
";
    std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("EGREGORE_ACL_PATH", &clean_path)
        .status()
        .is_ok_and(|s| s.code() == Some(1))
}

#[test]
fn daemon_runtime_schema_doc_is_cross_linked_and_names_contract() {
    let schema = read_repo_text("docs/schema/daemon-runtime.md");
    for needle in [
        "# `egregored` Runtime Directory Contract",
        "schema_version` | integer | Must be `1`",
        "`state` | enum | `\"running\"`, `\"stopped\"`, or `\"crashed\"`",
        "`runtime_permissions_unsafe`",
        "`token_rotated`",
        "EGREGORE_DATA_DIR",
        "no daemon for this directory",
    ] {
        assert!(
            schema.contains(needle),
            "runtime schema must contain {needle}"
        );
    }

    for (path, needle) in [
        ("README.md", "docs/schema/daemon-runtime.md"),
        (
            "docs/adr/0003-egregore-daemon-shared-store.md",
            "docs/schema/daemon-runtime.md",
        ),
        (
            "docs/plans/2026-05-17-egregore-daemon-design.md",
            "docs/schema/daemon-runtime.md",
        ),
        ("docs/schema/daemon-api.md", "daemon-runtime.md"),
        ("docs/schema/daemon-query.md", "daemon-runtime.md"),
    ] {
        let text = read_repo_text(path);
        assert!(
            text.contains(needle),
            "{path} must link to or coordinate with daemon-runtime.md"
        );
    }
}

#[test]
fn store_lease_uses_canonical_data_dir_identity() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let alias_dir = temp.path().join("store-alias");
    fs::create_dir_all(&data_dir).expect("store dir should be created");
    if let Err(error) = create_dir_symlink(&data_dir, &alias_dir) {
        eprintln!(
            "skipping canonical lease alias assertion because directory symlinks are unavailable: {error}"
        );
        return;
    }

    let _lease = StoreLease::acquire(&data_dir).expect("primary lease should acquire");
    let alias_attempt = StoreLease::acquire(&alias_dir);
    assert!(
        alias_attempt.is_err(),
        "alias path should contend for the same physical store lease"
    );
}

#[test]
fn public_embedded_sink_respects_store_lease() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let _lease = StoreLease::acquire(&data_dir).expect("test should hold store lease");

    let result = EmbeddedAletheiaSink::open(&data_dir);

    assert!(
        result.is_err(),
        "public embedded sink open should not bypass an active store lease"
    );
}

#[test]
fn daemon_stop_cleans_stale_metadata() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let runtime_dir = runtime_dir(&data_dir);
    {
        let _lease =
            StoreLease::acquire(&data_dir).expect("lease should be acquired to secure runtime dir");
    }
    let listener = TcpListener::bind("127.0.0.1:0").expect("ephemeral port should bind");
    let address = listener
        .local_addr()
        .expect("ephemeral address should exist")
        .to_string();
    drop(listener);
    let metadata_path = runtime_dir.join("egregored.json");
    fs::write(
        &metadata_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "pid": 999_999,
            "address": address,
            "token": "stale-token",
            "data_dir": data_dir,
            "version": "test",
            "started_at_unix_ms": 0_u64
        }))
        .expect("metadata should serialize"),
    )
    .expect("stale metadata should write");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("daemon")
        .arg("stop")
        .arg("--data-dir")
        .arg(temp.path().join("store"))
        .assert()
        .success()
        .stdout(predicate::str::contains("daemon stopped"));

    assert!(
        !metadata_path.exists(),
        "stale daemon metadata should be removed"
    );
}

#[test]
fn daemon_status_times_out_stalled_stale_metadata() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let runtime_dir = runtime_dir(&data_dir);
    let _lease = StoreLease::acquire(&data_dir).expect("test should hold store lease");
    let listener = TcpListener::bind("127.0.0.1:0").expect("ephemeral port should bind");
    let address = listener
        .local_addr()
        .expect("ephemeral address should exist")
        .to_string();
    let listener_thread = thread::spawn(move || {
        let Ok((_stream, _)) = listener.accept() else {
            return;
        };
        thread::sleep(Duration::from_secs(5));
    });
    fs::write(
        runtime_dir.join("egregored.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "pid": 999_998,
            "address": address,
            "token": "stalled-token",
            "data_dir": data_dir,
            "version": "test",
            "started_at_unix_ms": 0_u64
        }))
        .expect("metadata should serialize"),
    )
    .expect("stalled metadata should write");

    let start = Instant::now();
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("daemon")
        .arg("status")
        .arg("--data-dir")
        .arg(temp.path().join("store"))
        .assert()
        .failure()
        .stderr(predicate::str::contains("daemon not running"));
    let threshold = if cfg!(windows) { 15 } else { 4 };
    assert!(
        start.elapsed() < Duration::from_secs(threshold),
        "stalled metadata probe should time out promptly"
    );
    listener_thread
        .join()
        .expect("listener thread should finish");
}

#[test]
fn daemon_status_rejects_wrong_service_health_response() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let runtime_dir = runtime_dir(&data_dir);
    let _lease = StoreLease::acquire(&data_dir).expect("test should hold store lease");
    let listener = TcpListener::bind("127.0.0.1:0").expect("ephemeral port should bind");
    let address = listener
        .local_addr()
        .expect("ephemeral address should exist")
        .to_string();
    let listener_thread = thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut request = [0_u8; 1024];
        let _ = stream.read(&mut request);
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        );
    });
    fs::write(
        runtime_dir.join("egregored.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "pid": 999_997,
            "address": address,
            "token": "wrong-service-token",
            "data_dir": data_dir,
            "version": "test",
            "started_at_unix_ms": 0_u64
        }))
        .expect("metadata should serialize"),
    )
    .expect("wrong-service metadata should write");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("daemon")
        .arg("status")
        .arg("--data-dir")
        .arg(temp.path().join("store"))
        .assert()
        .failure()
        .stderr(predicate::str::contains("daemon not running"));
    listener_thread
        .join()
        .expect("listener thread should finish");
}

#[test]
fn daemon_status_rejects_same_version_wrong_store_health_response() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let runtime_dir = runtime_dir(&data_dir);
    let _lease = StoreLease::acquire(&data_dir).expect("test should hold store lease");
    let listener = TcpListener::bind("127.0.0.1:0").expect("ephemeral port should bind");
    let address = listener
        .local_addr()
        .expect("ephemeral address should exist")
        .to_string();
    let wrong_data_dir = temp.path().join("other-store");
    let response_body = serde_json::to_vec(&serde_json::json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "data_dir": wrong_data_dir
    }))
    .expect("health body should serialize");
    let listener_thread = thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut request = [0_u8; 1024];
        let _ = stream.read(&mut request);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_body.len(),
            String::from_utf8(response_body).expect("health body should be utf8")
        );
        let _ = stream.write_all(response.as_bytes());
    });
    fs::write(
        runtime_dir.join("egregored.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "pid": 999_993,
            "address": address,
            "token": "wrong-store-token",
            "data_dir": data_dir,
            "version": "test",
            "started_at_unix_ms": 0_u64
        }))
        .expect("metadata should serialize"),
    )
    .expect("wrong-store metadata should write");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("daemon")
        .arg("status")
        .arg("--data-dir")
        .arg(temp.path().join("store"))
        .assert()
        .failure()
        .stderr(predicate::str::contains("daemon not running"));
    listener_thread
        .join()
        .expect("listener thread should finish");
}

#[test]
fn daemon_ingest_rejects_stopped_stale_metadata_before_connecting() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("graph.jsonl");
    let runtime_dir = runtime_dir(&data_dir);
    {
        let _lease =
            StoreLease::acquire(&data_dir).expect("lease should be acquired to secure runtime dir");
    }
    write_graph(
        &graph_path,
        &[GraphRecord::node(
            "codegraph:v3:stopped-stale-ingest-node".to_owned(),
            NodeKind::Repository,
            None,
            None,
            Some("repo".to_owned()),
            "stopped stale ingest".to_owned(),
        )],
    );
    let (address, listener_thread) = spawn_request_capture_listener(Duration::from_millis(750));
    fs::write(
        runtime_dir.join("egregored.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "pid": 999_992,
            "address": address,
            "token": "stopped-stale-token",
            "data_dir": data_dir,
            "version": env!("CARGO_PKG_VERSION"),
            "started_at_unix_ms": 0_u64,
            "state": "stopped"
        }))
        .expect("metadata should serialize"),
    )
    .expect("stopped metadata should write");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("daemon")
        .arg("--data-dir")
        .arg(temp.path().join("store"))
        .arg("--idempotency-key")
        .arg("stopped-stale-ingest")
        .assert()
        .failure()
        .stderr(predicate::str::contains("daemon metadata is stale"));

    let request = listener_thread
        .join()
        .expect("listener thread should finish");
    assert!(
        request.is_none(),
        "stopped stale metadata should be rejected before connecting, got {request:?}"
    );
}

#[test]
fn daemon_stop_removes_stopped_stale_metadata_without_contacting_address() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let runtime_dir = runtime_dir(&data_dir);
    {
        let _lease =
            StoreLease::acquire(&data_dir).expect("lease should be acquired to secure runtime dir");
    }
    let metadata_path = runtime_dir.join("egregored.json");
    let (address, listener_thread) = spawn_request_capture_listener(Duration::from_millis(750));
    fs::write(
        &metadata_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "pid": 999_991,
            "address": address,
            "token": "stopped-stop-token",
            "data_dir": data_dir,
            "version": env!("CARGO_PKG_VERSION"),
            "started_at_unix_ms": 0_u64,
            "state": "stopped"
        }))
        .expect("metadata should serialize"),
    )
    .expect("stopped metadata should write");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("daemon")
        .arg("stop")
        .arg("--data-dir")
        .arg(temp.path().join("store"))
        .assert()
        .success()
        .stdout(predicate::str::contains("daemon stopped"));

    assert!(
        !metadata_path.exists(),
        "stopped stale metadata should be removed without contacting its address"
    );
    let request = listener_thread
        .join()
        .expect("listener thread should finish");
    assert!(
        request.is_none(),
        "daemon stop should not contact stopped stale metadata address, got {request:?}"
    );
}

#[test]
fn daemon_ingest_preflights_wrong_service_before_sending_records() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("graph.jsonl");
    let runtime_dir = runtime_dir(&data_dir);
    let _lease = StoreLease::acquire(&data_dir).expect("test should hold store lease");
    write_graph(
        &graph_path,
        &[GraphRecord::node(
            "codegraph:v3:wrong-service-ingest-node".to_owned(),
            NodeKind::Repository,
            None,
            None,
            Some("repo".to_owned()),
            "should not be sent".to_owned(),
        )],
    );
    let listener = TcpListener::bind("127.0.0.1:0").expect("ephemeral port should bind");
    let address = listener
        .local_addr()
        .expect("ephemeral address should exist")
        .to_string();
    let listener_thread = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("health request should arrive");
        let mut request = [0_u8; 4096];
        let read = stream
            .read(&mut request)
            .expect("health request should read");
        let request = String::from_utf8_lossy(&request[..read]).to_string();
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        );
        request
    });
    fs::write(
        runtime_dir.join("egregored.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "pid": 999_994,
            "address": address,
            "token": "wrong-service-token",
            "data_dir": data_dir,
            "version": "test",
            "started_at_unix_ms": 0_u64
        }))
        .expect("metadata should serialize"),
    )
    .expect("wrong-service metadata should write");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("daemon")
        .arg("--data-dir")
        .arg(temp.path().join("store"))
        .arg("--idempotency-key")
        .arg("wrong-service-ingest")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "daemon health validation failed before ingest",
        ));

    let request = listener_thread
        .join()
        .expect("listener thread should finish");
    assert!(
        request.starts_with("GET /v1/health "),
        "mutating daemon client should preflight health before POST, got {request}"
    );
    assert!(
        !request.contains("wrong-service-token") && !request.contains("record_type"),
        "health preflight should not send daemon token or graph records, got {request}"
    );
}

#[test]
fn daemon_health_probe_bounds_unroutable_connect() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let client = DaemonClient::new(ClientDaemonMetadata {
        schema_version: 1,
        pid: 999_995,
        address: "10.255.255.1:9".to_owned(),
        token: "blackhole-token".to_owned(),
        data_dir: temp.path().join("store"),
        version: "test".to_owned(),
        started_at_unix_ms: 0,
        state: DaemonState::Running,
        api_version: None,
        transports: None,
        token_expires_at_unix_ms: None,
        daemons_index_url: None,
        storage_mode: "plaintext".to_owned(),
        key_source: None,
    });

    let started = Instant::now();
    let result = client.health();
    assert!(result.is_err(), "blackhole probe should fail");
    let threshold = if cfg!(windows) { 15 } else { 5 };
    assert!(
        started.elapsed() < Duration::from_secs(threshold),
        "blackhole probe should be bounded by the daemon client timeout"
    );
}

#[test]
fn daemon_stop_preserves_unresponsive_metadata_when_store_lease_is_held() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let runtime_dir = runtime_dir(&data_dir);
    let _lease = StoreLease::acquire(&data_dir).expect("test should hold store lease");
    let metadata_path = runtime_dir.join("egregored.json");
    fs::write(
        &metadata_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "pid": 999_996,
            "address": "127.0.0.1:9",
            "token": "held-lease-token",
            "data_dir": data_dir,
            "version": "test",
            "started_at_unix_ms": 0_u64
        }))
        .expect("metadata should serialize"),
    )
    .expect("metadata should write");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("daemon")
        .arg("stop")
        .arg("--data-dir")
        .arg(temp.path().join("store"))
        .assert()
        .failure()
        .stderr(predicate::str::contains("store lease is still held"));

    assert!(
        metadata_path.exists(),
        "unresponsive owner metadata should not be deleted while the lease is held"
    );
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn embedded_cli_ingest_refuses_while_daemon_owns_data_dir() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("graph.jsonl");
    let mut daemon = start_daemon(&data_dir);

    let record = GraphRecord::node(
        "codegraph:v3:restart-recovery-node".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "restart recovery".to_owned(),
    );
    fs::write(
        &graph_path,
        serde_json::to_string(&record).expect("record should serialize") + "\n",
    )
    .expect("restart recovery graph should write");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("embedded")
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .failure()
        .stdout(predicate::str::contains(r#""code":"store_contended""#))
        .stderr(predicate::str::contains("store_contended"))
        .stderr(predicate::str::contains("egregored daemon"))
        .stderr(predicate::str::contains("--adapter daemon"));

    daemon.stop();
}

#[test]
fn embedded_cli_ingest_refuses_when_daemon_lock_exists_without_metadata() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("graph.jsonl");
    let mut daemon = start_daemon(&data_dir);

    let metadata_path = runtime_dir(&data_dir).join("egregored.json");
    let metadata = fs::read_to_string(&metadata_path).expect("metadata should be readable");
    fs::remove_file(&metadata_path).expect("metadata should be removable");
    let record = GraphRecord::node(
        "codegraph:v3:restart-recovery-node".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "restart recovery".to_owned(),
    );
    fs::write(
        &graph_path,
        serde_json::to_string(&record).expect("record should serialize") + "\n",
    )
    .expect("restart recovery graph should write");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("embedded")
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .failure()
        .stdout(predicate::str::contains(r#""code":"store_contended""#))
        .stderr(predicate::str::contains("store_contended"))
        .stderr(predicate::str::contains("retry"));

    fs::write(metadata_path, metadata).expect("metadata should be restored for shutdown");
    daemon.stop();
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn daemon_ingest_reads_back_records_and_deduplicates_retries() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("graph.jsonl");
    let mut daemon = start_daemon(&data_dir);

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("scan")
        .arg(fixture_repo())
        .arg("--out")
        .arg(&graph_path)
        .assert()
        .success();

    let stdout = Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--agent-id")
        .arg("test-agent")
        .arg("--session-id")
        .arg("test-session")
        .arg("--idempotency-key")
        .arg("fixture-ingest")
        .assert()
        .success()
        .stdout(predicate::str::contains("failed: 0"))
        .stderr(predicate::str::is_empty())
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8(stdout).expect("stdout should be utf8");
    assert!(stdout.contains("idempotent: false"));

    let retry_stdout = Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--agent-id")
        .arg("test-agent")
        .arg("--session-id")
        .arg("test-session")
        .arg("--idempotency-key")
        .arg("fixture-ingest")
        .assert()
        .success()
        .stdout(predicate::str::contains("idempotent: true"))
        .stderr(predicate::str::is_empty())
        .get_output()
        .stdout
        .clone();
    let retry_stdout = String::from_utf8(retry_stdout).expect("stdout should be utf8");
    assert!(retry_stdout.contains("failed: 0"));

    let first_record_id = first_record_id(&graph_path);
    let metadata = read_metadata(&data_dir);
    let response = http_request(
        &metadata.address,
        &format!(
            "GET /v1/records/{first_record_id} HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            metadata.token
        ),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "record read-back should succeed, got {response}"
    );
    assert!(response.contains(&first_record_id));

    daemon.stop();
}

/// One `eg ingest --adapter daemon` of `graph` with `extra` arguments.
fn daemon_ingest_stdout(graph: &Path, data_dir: &Path, key: &str, extra: &[&str]) -> String {
    let output = Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(graph)
        .args(["--adapter", "daemon", "--data-dir"])
        .arg(data_dir)
        .args(["--agent-id", "test-agent", "--session-id", "test-session"])
        .args(["--idempotency-key", key])
        .args(extra)
        .assert()
        .success()
        .stderr(predicate::str::is_empty())
        .get_output()
        .stdout
        .clone();
    String::from_utf8(output).expect("stdout should be utf8")
}

#[test]
fn daemon_ingest_streams_a_graph_in_bounded_batches() {
    // Issues #513 and #519: the daemon path sends a graph in bounded
    // requests, so neither the client memory nor the 32 MiB request limit
    // grows with the graph. The batches add up to one whole ingest.
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("graph.jsonl");
    let mut daemon = start_daemon(&data_dir);
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("scan")
        .arg(fixture_repo())
        .arg("--out")
        .arg(&graph_path)
        .assert()
        .success();
    let jsonl = fs::read_to_string(&graph_path).expect("graph should be readable");
    let total = jsonl.lines().filter(|line| !line.trim().is_empty()).count();
    assert!(total > 6, "the fixture spans several batches of three");

    let batched = ["--daemon-batch-records", "3"];
    let stdout = daemon_ingest_stdout(&graph_path, &data_dir, "batched", &batched);
    assert!(
        stdout.contains(&format!("attempted: {total}\n")),
        "{stdout}"
    );
    assert!(stdout.contains(&format!("inserted: {total}\n")), "{stdout}");
    assert!(stdout.contains("failed: 0"), "{stdout}");
    assert!(stdout.contains("idempotent: false"), "{stdout}");

    // A retry of the same key answers each batch from the cache.
    let retry = daemon_ingest_stdout(&graph_path, &data_dir, "batched", &batched);
    assert!(retry.contains("idempotent: true"), "{retry}");
    // A new key writes nothing new: every batch matches the store.
    let again = daemon_ingest_stdout(&graph_path, &data_dir, "batched-again", &batched);
    assert!(again.contains("inserted: 0"), "{again}");
    assert!(again.contains(&format!("unchanged: {total}\n")), "{again}");

    let metadata = read_metadata(&data_dir);
    for line in [jsonl.lines().next(), jsonl.lines().last()] {
        let value: serde_json::Value =
            serde_json::from_str(line.expect("a record")).expect("record should parse");
        let id = value["id"].as_str().expect("record should have id");
        let response = http_request(
            &metadata.address,
            &format!(
                "GET /v1/records/{id} HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
                metadata.token
            ),
        );
        assert!(response.starts_with("HTTP/1.1 200"), "{id}: {response}");
    }
    daemon.stop();
}

/// A Rust crate with the same `use` in two functions, and one module declared
/// under two `cfg` gates. A scan from before issue #623 was fixed gave each
/// pair one ID; [`share_repeated_ids`] restores that shape.
fn write_repeated_id_crate(root: &Path) {
    fs::create_dir_all(root.join("src")).expect("src dir should be created");
    fs::write(
        root.join("src/lib.rs"),
        "#[cfg(feature = \"fast\")]\nmod engine;\n#[cfg(not(feature = \"fast\"))]\nmod engine;\n\
         \npub fn first() -> usize {\n    use std::sync::atomic::Ordering;\n    let _ = Ordering::SeqCst;\n    1\n}\n\
         \npub fn second() -> usize {\n    use std::sync::atomic::Ordering;\n    let _ = Ordering::Relaxed;\n    2\n}\n",
    )
    .expect("lib.rs should be written");
    fs::write(root.join("src/engine.rs"), "pub fn run() {}\n")
        .expect("engine.rs should be written");
}

/// Rewrites `graph` to the shape of a scan from before issue #623 was fixed:
/// a repeated `Import` or `Module` takes the ID of the first one, and so do
/// the edges that then have equal endpoints.
fn share_repeated_ids(graph: &str) -> String {
    let mut records: Vec<serde_json::Value> = graph
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("record should parse"))
        .collect();
    // A scan orders records by ID, which varies with the temp dir. The old scan
    // kept the copies of one ID in source order.
    records.sort_by_key(|record| {
        (
            record["record_type"] == "edge",
            record["span"]["start_line"].as_u64(),
        )
    });
    let mut first_ids = std::collections::BTreeMap::<String, String>::new();
    let mut shared = std::collections::BTreeMap::<String, String>::new();
    for record in &mut records {
        if record["kind"] == "Import" || record["kind"] == "Module" {
            let id = record["id"].as_str().expect("id").to_owned();
            let key = format!(
                "{} {} {}",
                record["kind"], record["repo_relative_path"], record["name"]
            );
            let first = first_ids.entry(key).or_insert_with(|| id.clone()).clone();
            record["id"] = first.clone().into();
            record
                .as_object_mut()
                .expect("a record is an object")
                .remove("disambiguator");
            shared.insert(id, first);
        }
    }
    for record in &mut records {
        if record["record_type"] != "edge" {
            continue;
        }
        for end in ["source", "target"] {
            if let Some(first) = shared.get(record[end].as_str().expect("edge endpoint")) {
                record[end] = first.clone().into();
            }
        }
        let id = record["id"].as_str().expect("id").to_owned();
        let key = format!(
            "{} {} {}",
            record["label"], record["source"], record["target"]
        );
        record["id"] = first_ids.entry(key).or_insert(id).clone().into();
    }
    let lines: Vec<String> = records.iter().map(ToString::to_string).collect();
    lines.join("\n") + "\n"
}

/// The lines of `graph` whose ID another line repeats, and that ID.
fn repeated_import(graph: &str) -> (String, usize) {
    let mut seen = std::collections::BTreeMap::<String, usize>::new();
    for line in graph.lines().filter(|line| !line.trim().is_empty()) {
        let value: serde_json::Value = serde_json::from_str(line).expect("record should parse");
        if value["kind"] == "Import" {
            *seen
                .entry(value["id"].as_str().expect("id").to_owned())
                .or_default() += 1;
        }
    }
    seen.into_iter()
        .find(|(_, count)| *count > 1)
        .expect("the fixture repeats one Import ID")
}

#[test]
fn daemon_ingest_takes_a_graph_that_repeats_a_record_id() {
    // The code feed of a served index failed on littleguy with HTTP 409
    // `idempotency_conflict`: its scan repeated an Import and a Module ID,
    // and the daemon refuses two records of one recovery key in one
    // request. The client sends them in separate requests, as the embedded
    // ingest writes them: in order, so the last one stands.
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let repo = temp.path().join("repo");
    write_repeated_id_crate(&repo);
    let graph_path = temp.path().join("graph.jsonl");
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("scan")
        .arg(&repo)
        .arg("--out")
        .arg(&graph_path)
        .assert()
        .success();
    let jsonl =
        share_repeated_ids(&fs::read_to_string(&graph_path).expect("graph should be readable"));
    fs::write(&graph_path, &jsonl).expect("graph should be rewritten");
    let total = jsonl.lines().filter(|line| !line.trim().is_empty()).count();
    let (import_id, copies) = repeated_import(&jsonl);
    assert_eq!(copies, 2, "the fixture repeats the import once");

    // Whole (one request per domain), then batched (three records a batch).
    for (name, extra) in [
        ("whole", &[][..]),
        ("batched", &["--daemon-batch-records", "3"][..]),
    ] {
        let data_dir = temp.path().join(format!("store-{name}"));
        let mut daemon = start_daemon(&data_dir);
        let stdout = daemon_ingest_stdout(&graph_path, &data_dir, name, extra);
        assert!(stdout.contains("failed: 0"), "{name}: {stdout}");
        assert!(
            stdout.contains(&format!("attempted: {total}\n")),
            "{name}: every line is a write: {stdout}"
        );
        // A retry of the key answers every request from the cache.
        let retry = daemon_ingest_stdout(&graph_path, &data_dir, name, extra);
        assert!(retry.contains("idempotent: true"), "{name}: {retry}");
        assert!(retry.contains("failed: 0"), "{name}: {retry}");

        // The second `use` stands, as after an embedded ingest.
        let metadata = read_metadata(&data_dir);
        let response = http_request(
            &metadata.address,
            &format!(
                "GET /v1/records/{import_id} HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
                metadata.token
            ),
        );
        assert!(response.starts_with("HTTP/1.1 200"), "{name}: {response}");
        let body = response_json(&response).to_string();
        assert!(
            body.contains("\"start_line\":13"),
            "{name}: the last write of the import stands: {body}"
        );
        daemon.stop();
    }
}

/// Runs one `eg` command and asserts it succeeds.
fn run_eg_ok(args: &[&std::ffi::OsStr]) {
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .args(args)
        .assert()
        .success();
}

/// The count on the `<name>: <n>` line of an ingest summary.
fn summary_count(stdout: &str, name: &str) -> usize {
    let prefix = format!("{name}: ");
    stdout
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .and_then(|count| count.parse().ok())
        .unwrap_or_else(|| panic!("no {name} line in {stdout}"))
}

/// The ID of the first `Symbol` node of `graph`.
fn first_symbol_id(graph: &Path) -> String {
    fs::read_to_string(graph)
        .expect("graph should be readable")
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|value| value["kind"] == "Symbol")
        .and_then(|value| value["id"].as_str().map(str::to_owned))
        .expect("the fixture graph has a Symbol node")
}

/// Asserts that the daemon serves record `id` back.
fn assert_daemon_serves(metadata: &DaemonMetadata, id: &str) {
    let response = http_request(
        &metadata.address,
        &format!(
            "GET /v1/records/{id} HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            metadata.token
        ),
    );
    assert!(response.starts_with("HTTP/1.1 200"), "{id}: {response}");
}

/// The record IDs of a JSONL graph text, in file order.
fn jsonl_ids(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).expect("record should parse");
            value["id"].as_str().expect("record id").to_owned()
        })
        .collect()
}

/// The graphs of the issue #559 repro, written under `dir`: a code graph
/// with a stable repository identity, an observation that cites one of its
/// symbols, and a log graph.
struct DomainGraphs {
    obs: PathBuf,
    log: PathBuf,
    code_text: String,
    obs_text: String,
    log_text: String,
}

fn write_domain_graphs(dir: &Path) -> DomainGraphs {
    use std::ffi::OsStr;
    let code = dir.join("code.jsonl");
    let obs = dir.join("obs.jsonl");
    let log = dir.join("log.jsonl");
    let app_log = dir.join("app.log");
    let log_repo = dir.join("repo");
    fs::create_dir_all(&log_repo).expect("log repo dir");
    fs::write(&app_log, "2026-03-01T00:00:00Z ERROR request failed\n").expect("app log");
    run_eg_ok(&[
        OsStr::new("scan"),
        fixture_repo().as_os_str(),
        OsStr::new("--repo-id-override"),
        OsStr::new("fixture-559"),
        OsStr::new("--out"),
        code.as_os_str(),
    ]);
    let symbol = first_symbol_id(&code);
    let observation_args = [
        "write",
        "observation",
        "--agent-id",
        "a1",
        "--session-id",
        "s1",
        "--observed-at",
        "2026-03-01T00:00:00Z",
        "--source-handle",
        "notes.md",
        "--text",
        "an observation",
        "--confidence",
        "0.9",
        "--evidence-target",
        &symbol,
        "--out",
    ];
    let mut args: Vec<&OsStr> = observation_args.iter().map(OsStr::new).collect();
    args.push(obs.as_os_str());
    run_eg_ok(&args);
    run_eg_ok(&[
        OsStr::new("scan-logs"),
        app_log.as_os_str(),
        OsStr::new("--repo-path"),
        log_repo.as_os_str(),
        OsStr::new("--out"),
        log.as_os_str(),
    ]);
    let read = |path: &Path| fs::read_to_string(path).expect("graph should be readable");
    let graphs = DomainGraphs {
        code_text: read(&code),
        obs_text: read(&obs),
        log_text: read(&log),
        obs,
        log,
    };
    assert!(
        jsonl_ids(&graphs.obs_text)
            .iter()
            .all(|id| id.starts_with("agent_memory:v1:"))
    );
    assert!(
        jsonl_ids(&graphs.log_text)
            .iter()
            .all(|id| id.starts_with("log:v"))
    );
    graphs
}

#[test]
fn daemon_ingest_sends_agent_memory_log_and_mixed_graphs() {
    // Issue #559: `eg ingest --adapter daemon` sent every record under the
    // `codegraph` domain, so the daemon refused all agent-memory and log
    // records. Each record-ID domain now goes in its own request.
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let dir = temp.path();
    let data_dir = dir.join("store");
    let graphs = write_domain_graphs(dir);
    let (code_text, obs_text, log_text) = (&graphs.code_text, &graphs.obs_text, &graphs.log_text);

    // One file holding the code graph, the observation that cites it, and
    // the log graph: an `eg export`-style mixed dump. The observation comes
    // first in the file; the code graph still goes first, so its citation
    // resolves.
    let mixed = dir.join("mixed.jsonl");
    fs::write(&mixed, format!("{obs_text}{code_text}{log_text}")).expect("mixed graph");
    let total = jsonl_ids(obs_text).len() + jsonl_ids(code_text).len() + jsonl_ids(log_text).len();

    let mut daemon = start_daemon(&data_dir);
    let stdout = daemon_ingest_stdout(&mixed, &data_dir, "mixed", &[]);
    // The daemon may add records of its own (the observation's OBSERVES
    // edge), so every line of the file is attempted, and all are new.
    let attempted = summary_count(&stdout, "attempted");
    assert!(attempted >= total, "{stdout}");
    assert_eq!(summary_count(&stdout, "inserted"), attempted, "{stdout}");
    assert!(stdout.contains("failed: 0\n"), "{stdout}");
    assert!(stdout.contains("idempotent: false\n"), "{stdout}");

    // A retry under the same key replays every domain request.
    let retry = daemon_ingest_stdout(&mixed, &data_dir, "mixed", &[]);
    assert!(retry.contains("idempotent: true\n"), "{retry}");
    assert!(retry.contains("failed: 0\n"), "{retry}");

    let metadata = read_metadata(&data_dir);
    for id in jsonl_ids(obs_text)
        .into_iter()
        .chain(jsonl_ids(log_text))
        .chain(jsonl_ids(code_text).into_iter().take(1))
    {
        assert_daemon_serves(&metadata, &id);
    }

    // The single-domain files of the issue's repro go through on their own
    // too, under the caller's key unchanged.
    let obs_only = daemon_ingest_stdout(&graphs.obs, &data_dir, "k1", &[]);
    assert!(obs_only.contains("failed: 0\n"), "{obs_only}");
    assert!(obs_only.contains("inserted: 0\n"), "{obs_only}");
    let log_only = daemon_ingest_stdout(&graphs.log, &data_dir, "k2", &[]);
    assert!(log_only.contains("failed: 0\n"), "{log_only}");
    daemon.stop();
}

#[test]
fn a_mixed_graph_over_the_batch_bound_goes_whole_per_domain() {
    // Issue #559 review: the streaming planner keeps neither a project
    // `Task` with its `ExternalLink` nor an artifact with its producer
    // session in one batch, so a graph with records outside the code graph
    // never streams: it goes whole, one request per domain, under
    // `<key>:<domain>`, even past the batch bound.
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let dir = temp.path();
    let data_dir = dir.join("store");
    let graphs = write_domain_graphs(dir);
    let mut log_nodes = String::new();
    for line in graphs
        .log_text
        .lines()
        .filter(|line| line.starts_with(r#"{"record_type":"node""#))
    {
        log_nodes.push_str(line);
        log_nodes.push('\n');
    }
    let code_and_log = dir.join("code_and_log.jsonl");
    fs::write(&code_and_log, format!("{}{log_nodes}", graphs.code_text))
        .expect("code and log graph");
    let both = jsonl_ids(&graphs.code_text).len() + jsonl_ids(&log_nodes).len();
    let batched = ["--daemon-batch-records", "5"];
    let mut daemon = start_daemon(&data_dir);
    let stdout = daemon_ingest_stdout(&code_and_log, &data_dir, "batched", &batched);
    assert!(stdout.contains(&format!("attempted: {both}\n")), "{stdout}");
    assert!(stdout.contains(&format!("inserted: {both}\n")), "{stdout}");
    assert!(stdout.contains("failed: 0\n"), "{stdout}");
    let retry = daemon_ingest_stdout(&code_and_log, &data_dir, "batched", &batched);
    assert!(retry.contains("idempotent: true\n"), "{retry}");
    let receipts =
        fs::read_to_string(runtime_dir_for_data_dir(&data_dir).join("idempotency.journal.jsonl"))
            .expect("daemon receipts should be readable");
    assert!(
        receipts.contains("batched:codegraph\"")
            && receipts.contains("batched:log\"")
            && !receipts.contains("batched:batch:"),
        "a mixed graph goes whole, per domain: {receipts}"
    );
    let metadata = read_metadata(&data_dir);
    for id in jsonl_ids(&log_nodes) {
        assert_daemon_serves(&metadata, &id);
    }
    daemon.stop();
}

#[test]
fn daemon_ingest_sends_a_patch_artifact_after_its_producer_session() {
    // Issue #559 review: `eg write artifact` writes the producer
    // `AgentSession` and the `PatchArtifact` that names it in one file. The
    // daemon resolves `producer_session_id` against the request or the
    // store, so the agent sessions go before the artifact domain.
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let dir = temp.path();
    let data_dir = dir.join("store");
    let patch = dir.join("fix.diff");
    fs::write(
        &patch,
        "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-a\n+b\n",
    )
    .expect("patch file");
    let artifact = dir.join("artifact.jsonl");
    let patch_arg = patch.to_str().expect("utf8 path");
    let artifact_arg = artifact.to_str().expect("utf8 path");
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .args([
            "write",
            "artifact",
            "--agent-id",
            "a1",
            "--agent-kind",
            "other",
            "--session-id",
            "s1",
            "--observed-at",
            "2026-03-01T00:00:00Z",
            "--patch-file",
            patch_arg,
            "--source-artifact-path",
            patch_arg,
            "--source-artifact-hash",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "--validation-summary",
            "fixture patch",
            "--target-file",
            "src/lib.rs",
            "--out",
            artifact_arg,
        ])
        .assert()
        .success();
    let text = fs::read_to_string(&artifact).expect("artifact graph");
    let ids = jsonl_ids(&text);
    assert!(
        ids.iter().any(|id| id.starts_with("artifact:v1:")),
        "{text}"
    );
    assert!(
        ids.iter().any(|id| id.starts_with("agent_memory:v1:")),
        "{text}"
    );

    let mut daemon = start_daemon(&data_dir);
    let stdout = daemon_ingest_stdout(&artifact, &data_dir, "artifact", &[]);
    assert!(stdout.contains("failed: 0\n"), "{stdout}");
    let metadata = read_metadata(&data_dir);
    for id in &ids {
        assert_daemon_serves(&metadata, id);
    }
    daemon.stop();
}

#[test]
fn daemon_ingest_sends_an_imported_trajectory_with_run_to_session_edges() {
    // Issue #559 review: an importer writes the legacy
    // `AgentRun -SESSION_OF-> AgentSession` edge. Only the agent and session
    // nodes go in the early request, so the edge waits for its run.
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let traj = temp.path().join("traj.jsonl");
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/agent_memory/link_evidence_basic/trajectory.traj");
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("import-traj")
        .arg(&fixture)
        .arg("--out")
        .arg(&traj)
        .assert()
        .success();
    let text = fs::read_to_string(&traj).expect("trajectory graph");
    assert!(text.contains(r#""kind":"AgentRun""#), "{text}");
    assert!(text.contains(r#""label":"SESSION_OF""#), "{text}");

    let mut daemon = start_daemon(&data_dir);
    let stdout = daemon_ingest_stdout(&traj, &data_dir, "traj", &[]);
    assert!(stdout.contains("failed: 0\n"), "{stdout}");
    let metadata = read_metadata(&data_dir);
    for id in jsonl_ids(&text) {
        assert_daemon_serves(&metadata, &id);
    }
    daemon.stop();
}

/// Ingests `graph` through a daemon on `data_dir` under `key` and answers
/// the summary; asserts nothing failed.
fn daemon_ingest_without_failures(graph: &Path, data_dir: &Path, key: &str) -> String {
    let mut daemon = start_daemon(data_dir);
    let stdout = daemon_ingest_stdout(graph, data_dir, key, &[]);
    daemon.stop();
    assert!(stdout.contains("failed: 0\n"), "{stdout}");
    stdout
}

#[test]
fn daemon_ingest_keeps_importer_project_edges_and_criterion_links() {
    // Issue #578: the local-project importer writes EXTERNAL_HANDLE and
    // OWNED_BY_TASK edges that the daemon also makes from node fields, and
    // the daemon refused the request. A criterion's link is made by no node
    // field, so dropping the edges client-side would lose it.
    use std::ffi::OsStr;
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let dir = temp.path();
    let tasks = dir.join("p578.jsonl");
    fs::write(
        &tasks,
        concat!(
            "{\"kind\":\"header\",\"schema_version\":1,\"project_slug\":\"p578\",\"created_at\":\"2026-05-18T00:00:00Z\"}\n",
            "{\"kind\":\"task\",\"local_id\":\"t1\",\"title\":\"Keep criterion links\",\"status\":\"open\",\"priority\":\"normal\",\"assignees\":[],\"labels\":[],\"created_at\":\"2026-05-18T00:00:00Z\",\"updated_at\":\"2026-05-18T00:00:00Z\"}\n",
            "{\"kind\":\"acceptance_criterion\",\"local_id\":\"t1-ac-1\",\"parent_task_local_id\":\"t1\",\"ordinal\":1,\"text\":\"The link survives.\",\"status\":\"unverified\",\"updated_at\":\"2026-05-18T00:00:00Z\"}\n",
            "{\"kind\":\"external_link\",\"local_id\":\"t1-ac-1-gh\",\"parent_local_id\":\"t1-ac-1\",\"system\":\"github\",\"url\":\"https://github.com/acme/widget/issues/7\",\"system_native_id\":\"acme/widget#7\",\"discovered_at\":\"2026-05-18T00:00:00Z\",\"updated_at\":\"2026-05-18T00:00:00Z\"}\n",
        ),
    )
    .expect("task file");
    let project = dir.join("project.jsonl");
    run_eg_ok(&[
        OsStr::new("import-local-tasks"),
        tasks.as_os_str(),
        OsStr::new("--repo-root"),
        dir.as_os_str(),
        OsStr::new("--transaction-time"),
        OsStr::new("2026-05-18T00:00:00Z"),
        OsStr::new("--out"),
        project.as_os_str(),
    ]);
    let text = fs::read_to_string(&project).expect("project graph");
    assert_eq!(
        text.matches(r#""label":"EXTERNAL_HANDLE""#).count(),
        2,
        "{text}"
    );
    assert!(text.contains(r#""label":"OWNED_BY_TASK""#), "{text}");

    let data_dir = dir.join("store");
    let stdout = daemon_ingest_without_failures(&project, &data_dir, "project");
    // A restated edge is written once, as the daemon's own edge.
    assert_eq!(
        summary_count(&stdout, "attempted"),
        jsonl_ids(&text).len(),
        "{stdout}"
    );
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    for id in jsonl_ids(&text) {
        assert_daemon_serves(&metadata, &id);
    }
    let retry = daemon_ingest_stdout(&project, &data_dir, "project", &[]);
    assert!(retry.contains("idempotent: true\n"), "{retry}");
    let again = daemon_ingest_stdout(&project, &data_dir, "project-again", &[]);
    assert!(again.contains("failed: 0\n"), "{again}");
    assert!(again.contains("inserted: 0\n"), "{again}");
    daemon.stop();
}

#[test]
fn an_export_with_evidence_and_user_context_round_trips_through_the_daemon() {
    // Issue #578: an `eg export` dump carries each observation with its
    // evidence edge and each user-context candidate with its PROPOSED_BY
    // edges. The daemon makes those edges again from the nodes and refused
    // the dump with `synthesized evidence-edge ID ... conflicts`.
    use std::ffi::OsStr;
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let dir = temp.path();
    let data_dir = dir.join("store");
    let graphs = write_domain_graphs(dir);
    let mixed = dir.join("mixed.jsonl");
    fs::write(
        &mixed,
        format!("{}{}{}", graphs.code_text, graphs.obs_text, graphs.log_text),
    )
    .expect("mixed graph");
    seed_agent_memory_nodes(
        &data_dir,
        &[
            (
                "agent_memory:v1:turn-578-a",
                NodeKind::AgentTurn,
                "session-a",
                "Use thiserror for library errors.",
            ),
            (
                "agent_memory:v1:turn-578-b",
                NodeKind::AgentTurn,
                "session-b",
                "Use thiserror for library errors here too.",
            ),
            (
                "agent_memory:v1:decision-578",
                NodeKind::Decision,
                "session-c",
                "Library errors use thiserror.",
            ),
        ],
    );
    let mut daemon = start_daemon(&data_dir);
    let stdout = daemon_ingest_stdout(&mixed, &data_dir, "mixed", &[]);
    assert!(stdout.contains("failed: 0\n"), "{stdout}");
    let metadata = read_metadata(&data_dir);
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "issue-578-candidate",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "issue-578-candidate",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": {
                "records": [promote_candidate_json(
                    "user_context:v1:candidate-578",
                    "Use thiserror for library errors.",
                    &[
                        "agent_memory:v1:turn-578-a",
                        "agent_memory:v1:turn-578-b",
                        "agent_memory:v1:decision-578",
                    ],
                    None
                )]
            }
        }),
    );
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    daemon.stop();

    let dump = dir.join("dump.jsonl");
    run_eg_ok(&[
        OsStr::new("export"),
        OsStr::new("--data-dir"),
        data_dir.as_os_str(),
        OsStr::new("--out"),
        dump.as_os_str(),
    ]);
    let dump_text = fs::read_to_string(&dump).expect("export dump");
    assert!(dump_text.contains(r#""label":"OBSERVES""#), "{dump_text}");
    assert!(
        dump_text.contains(r#""label":"PROPOSED_BY""#),
        "{dump_text}"
    );

    // Back into the store it came from, and into a fresh one.
    let again = daemon_ingest_without_failures(&dump, &data_dir, "dump");
    assert!(again.contains("inserted: 0\n"), "{again}");
    daemon_ingest_without_failures(&dump, &dir.join("fresh"), "dump");
}

#[test]
fn daemon_ingest_refuses_an_unknown_record_domain_before_sending() {
    // Issue #559: a record whose ID names no daemon domain is refused by the
    // client, naming the record, and nothing of the graph is written.
    use std::ffi::OsStr;
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let code = temp.path().join("code.jsonl");
    run_eg_ok(&[
        OsStr::new("scan"),
        fixture_repo().as_os_str(),
        OsStr::new("--repo-id-override"),
        OsStr::new("fixture-559"),
        OsStr::new("--out"),
        code.as_os_str(),
    ]);
    let code_text = fs::read_to_string(&code).expect("graph should be readable");
    let first = code_text.lines().next().expect("a record").to_owned();
    let mut value: serde_json::Value = serde_json::from_str(&first).expect("record");
    value["id"] = serde_json::Value::from("mystery:v1:unknown");
    let bad = temp.path().join("bad.jsonl");
    fs::write(&bad, format!("{code_text}{value}\n")).expect("bad graph");

    let mut daemon = start_daemon(&data_dir);
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&bad)
        .args(["--adapter", "daemon", "--data-dir"])
        .arg(&data_dir)
        .args(["--idempotency-key", "bad"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "record 'mystery:v1:unknown' has an ID that names no domain the daemon ingests",
        ));
    let metadata = read_metadata(&data_dir);
    let response = http_request(
        &metadata.address,
        &format!(
            "GET /v1/records/{} HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            first_record_id(&code),
            metadata.token
        ),
    );
    assert!(
        response.contains(r#""record":null"#),
        "nothing of a refused graph is written: {response}"
    );
    daemon.stop();
}

#[test]
fn a_batched_ingest_that_the_store_identity_refuses_writes_nothing() {
    // The Repository nodes go in the first request, so a graph that the
    // local-path guard refuses writes none of its other records first.
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("graph.jsonl");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let local_repo = GraphRecord::node(
        "codegraph:v3:local-path-only-repo".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("only".to_owned()),
        "Only".to_owned(),
    )
    .with_repository_identity(RepositoryIdentityPayload {
        identity_source: IdentitySource::LocalPath,
        remote_url: None,
        root_commit_sha: None,
        canonical_path: Some("/tmp/only".to_owned()),
        basename: "only".to_owned(),
    });
    let first = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "local-path-only",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "local-path-only",
            "domain": "codegraph",
            "created_at": "2026-12-14T00:00:00Z",
            "payload": { "records": [local_repo] }
        }),
    );
    assert!(first.starts_with("HTTP/1.1 200"), "{first}");
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("scan")
        .arg(fixture_repo())
        .arg("--out")
        .arg(&graph_path)
        .assert()
        .success();
    let jsonl = fs::read_to_string(&graph_path).expect("graph should be readable");
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&graph_path)
        .args(["--adapter", "daemon", "--data-dir"])
        .arg(&data_dir)
        .args(["--agent-id", "test-agent", "--session-id", "test-session"])
        .args([
            "--idempotency-key",
            "foreign",
            "--daemon-batch-records",
            "3",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("daemon ingest batch 0 failed"));
    for line in jsonl.lines().filter(|line| !line.trim().is_empty()) {
        let value: serde_json::Value = serde_json::from_str(line).expect("record should parse");
        let id = value["id"].as_str().expect("record should have id");
        let response = http_request(
            &metadata.address,
            &format!(
                "GET /v1/records/{id} HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
                metadata.token
            ),
        );
        assert!(
            response.contains("\"record\":null"),
            "{id} was written: {response}"
        );
    }
    daemon.stop();
}

#[test]
fn daemon_recovers_pending_idempotency_receipt_after_restart() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("graph.jsonl");
    let mut daemon = start_daemon(&data_dir);

    let record = GraphRecord::node(
        "codegraph:v3:restart-recovery-node".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "restart recovery".to_owned(),
    );
    fs::write(
        &graph_path,
        serde_json::to_string(&record).expect("record should serialize") + "\n",
    )
    .expect("restart recovery graph should write");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--idempotency-key")
        .arg("restart-recovery")
        .assert()
        .success()
        .stdout(predicate::str::contains("idempotent: false"));

    daemon.stop();

    let idempotency_path = runtime_dir(&data_dir).join("idempotency.json");
    let mut idempotency_json: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&idempotency_path).expect("idempotency file should be readable"),
    )
    .expect("idempotency file should parse");
    let restart_recovery_key = cli_scoped_idempotency_key("restart-recovery");
    let entry = &mut idempotency_json["entries"][restart_recovery_key.as_str()];
    let payload_hash = entry["payload_hash"]
        .as_str()
        .expect("entry should include payload hash")
        .to_owned();
    let record_ids = entry["response"]["record_ids"].clone();
    *entry = serde_json::json!({
        "state": "pending",
        "payload_hash": payload_hash,
        "record_ids": record_ids,
        "records": graph_records_json(&graph_path),
    });
    fs::write(
        &idempotency_path,
        serde_json::to_vec_pretty(&idempotency_json).expect("idempotency JSON should serialize"),
    )
    .expect("pending idempotency file should write");

    let mut restarted = start_daemon(&data_dir);
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--idempotency-key")
        .arg("restart-recovery")
        .assert()
        .success()
        .stdout(predicate::str::contains("idempotent: true"));

    let recovered_json: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&idempotency_path).expect("idempotency file should be readable"),
    )
    .expect("idempotency file should parse");
    assert_eq!(
        recovered_json["entries"][restart_recovery_key.as_str()]["state"],
        "committed"
    );

    restarted.stop();
}

/// A committed receipt lasts 24 hours. A retry after that is a new write,
/// and it adds nothing to a store that already holds its records.
#[test]
fn daemon_drops_write_receipts_older_than_a_day() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let receipts_path = runtime_dir(&data_dir).join("idempotency.json");
    let write = |key: &str| {
        let record = GraphRecord::node(
            "codegraph:v3:receipt-expiry".to_owned(),
            NodeKind::Repository,
            None,
            None,
            Some("repo".to_owned()),
            "receipt expiry".to_owned(),
        );
        let response = http_json(
            &read_metadata(&data_dir),
            "POST",
            "/v1/records/ingest",
            &serde_json::json!({
                "request_id": key,
                "agent_id": "test-agent",
                "session_id": "test-session",
                "idempotency_key": key,
                "domain": "codegraph",
                "created_at": "2026-05-17T00:00:00Z",
                "payload": { "records": [record] }
            }),
        );
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        response_json(&response)["result"].clone()
    };

    let mut daemon = start_daemon(&data_dir);
    write("retry-old");
    write("retry-recent");
    daemon.stop();

    let mut receipts: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&receipts_path).expect("receipts should read"))
            .expect("receipts should parse");
    let hour = 60 * 60 * 1000;
    for (key, age) in [("retry-old", 25 * hour), ("retry-recent", 23 * hour)] {
        let key = scoped_test_idempotency_key("test-agent", "records/ingest", key);
        let at = &mut receipts["entries"][key.as_str()]["committed_at_unix_ms"];
        *at = (at.as_u64().expect("a commit is dated") - age).into();
    }
    fs::write(&receipts_path, receipts.to_string()).expect("receipts should write");

    let mut daemon = start_daemon(&data_dir);
    let status = response_json(&http_get_authed(&read_metadata(&data_dir), "/v1/status"));
    assert_eq!(status["idempotency_store_size"], 1, "{status}");
    let on_disk = fs::read_to_string(&receipts_path).expect("receipts should read");
    assert!(!on_disk.contains("retry-old"), "{on_disk}");
    assert!(on_disk.contains("retry-recent"), "{on_disk}");

    let recent = write("retry-recent");
    assert_eq!(recent["idempotent"], true, "{recent}");
    let old = write("retry-old");
    assert_eq!(old["idempotent"], false, "{old}");
    assert_eq!(old["inserted"], 0, "{old}");
    assert_eq!(old["unchanged"], 1, "{old}");
    daemon.stop();
}

#[test]
fn daemon_pending_recovery_rejects_same_id_mismatch() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);

    let first = GraphRecord::node(
        "codegraph:v3:same-id-node".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "old".to_owned(),
    );
    let second = GraphRecord::node(
        "codegraph:v3:same-id-node".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "new".to_owned(),
    );

    let metadata = read_metadata(&data_dir);
    let first_response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "same-id-first",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "same-id-first",
            "domain": "codegraph",
            "created_at": "2026-05-17T00:00:00Z",
            "payload": { "records": [first] }
        }),
    );
    assert!(
        first_response.starts_with("HTTP/1.1 200"),
        "first same-id ingest should succeed, got {first_response}"
    );
    daemon.stop();

    let second_hash = blake3::hash(
        &serde_json::to_vec(&vec![second.clone()]).expect("record JSON should serialize"),
    )
    .to_hex()
    .to_string();
    let idempotency_path = runtime_dir(&data_dir).join("idempotency.json");
    let mut idempotency_json: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&idempotency_path).expect("idempotency file should be readable"),
    )
    .expect("idempotency file should parse");
    let same_id_second_key = cli_scoped_idempotency_key("same-id-second");
    idempotency_json["entries"][same_id_second_key.as_str()] = serde_json::json!({
        "state": "pending",
        "payload_hash": second_hash,
        "record_ids": ["codegraph:v3:same-id-node"],
        "records": [second],
    });
    fs::write(
        &idempotency_path,
        serde_json::to_vec_pretty(&idempotency_json).expect("idempotency JSON should serialize"),
    )
    .expect("pending same-id idempotency file should write");

    let mut restarted = start_daemon(&data_dir);
    let graph_path = temp.path().join("same-id-update.jsonl");
    fs::write(&graph_path, serde_json::to_string(&second).unwrap() + "\n")
        .expect("same-id update graph should write");
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--idempotency-key")
        .arg("same-id-second")
        .assert()
        .failure()
        .stderr(predicate::str::contains("conflicting committed records"));

    let metadata = read_metadata(&data_dir);
    let read_response = http_request(
        &metadata.address,
        &format!(
            "GET /v1/records/codegraph:v3:same-id-node HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            metadata.token
        ),
    );
    assert!(
        read_response.contains("\"summary\":\"old\""),
        "ambiguous same-id pending retry should leave existing record current, got {read_response}"
    );

    restarted.stop();
}

#[test]
fn daemon_pending_recovery_rejects_stale_same_id_replay() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let old = GraphRecord::node(
        "codegraph:v3:stale-pending-node".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "old".to_owned(),
    );
    let new = GraphRecord::node(
        "codegraph:v3:stale-pending-node".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "new".to_owned(),
    );
    let new_graph_path = temp.path().join("new.jsonl");
    fs::write(
        &new_graph_path,
        serde_json::to_string(&new).expect("new record should serialize") + "\n",
    )
    .expect("new graph should write");

    let old_hash =
        blake3::hash(&serde_json::to_vec(&vec![old.clone()]).expect("old record should serialize"))
            .to_hex()
            .to_string();
    let runtime_dir = runtime_dir(&data_dir);
    {
        let _lease =
            StoreLease::acquire(&data_dir).expect("lease should be acquired to secure runtime dir");
    }
    let stale_old_key = cli_scoped_idempotency_key("stale-old");
    fs::write(
        runtime_dir.join("idempotency.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "entries": {
                stale_old_key: {
                    "state": "pending",
                    "payload_hash": old_hash,
                    "record_ids": ["codegraph:v3:stale-pending-node"],
                    "records": [old],
                }
            }
        }))
        .expect("idempotency JSON should serialize"),
    )
    .expect("stale pending idempotency file should write");

    let mut daemon = start_daemon(&data_dir);
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&new_graph_path)
        .arg("--adapter")
        .arg("daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--idempotency-key")
        .arg("new-write")
        .assert()
        .success();
    daemon.stop();

    let old_graph_path = temp.path().join("old.jsonl");
    fs::write(
        &old_graph_path,
        serde_json::to_string(&old).expect("old record should serialize") + "\n",
    )
    .expect("old graph should write");
    let mut restarted = start_daemon(&data_dir);
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&old_graph_path)
        .arg("--adapter")
        .arg("daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--idempotency-key")
        .arg("stale-old")
        .assert()
        .failure()
        .stderr(predicate::str::contains("conflicting committed records"));

    let metadata = read_metadata(&data_dir);
    let read_response = http_request(
        &metadata.address,
        &format!(
            "GET /v1/records/codegraph:v3:stale-pending-node HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            metadata.token
        ),
    );
    assert!(
        read_response.contains("\"summary\":\"new\""),
        "newer same-id write should remain current, got {read_response}"
    );

    restarted.stop();
}

/// Posts `records` to the daemon as one ingest request of the CLI agent, and
/// asserts that the daemon refuses the repeated recovery key with HTTP 409.
/// `eg ingest --adapter daemon` splits such a request into parts, so a test
/// of the daemon's own guard sends the request itself.
fn post_duplicate_ingest(data_dir: &Path, key: &str, records: &[GraphRecord]) {
    let metadata = read_metadata(data_dir);
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": format!("dup-{key}"),
            "agent_id": "egregore-cli",
            "session_id": "test-session",
            "idempotency_key": key,
            "domain": "codegraph",
            "created_at": "2026-05-18T00:00:00Z",
            "payload": {"records": records}
        }),
    );
    assert!(response.starts_with("HTTP/1.1 409"), "{response}");
    assert!(response.contains("duplicate record IDs"), "{response}");
}

#[test]
fn daemon_pending_recovery_rejects_duplicate_id_batches() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("duplicate-id.jsonl");
    let first = GraphRecord::node(
        "codegraph:v3:duplicate-pending-node".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "first".to_owned(),
    );
    let second = GraphRecord::node(
        "codegraph:v3:duplicate-pending-node".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "second".to_owned(),
    );
    fs::write(
        &graph_path,
        format!(
            "{}\n{}\n",
            serde_json::to_string(&first).expect("first record should serialize"),
            serde_json::to_string(&second).expect("second record should serialize")
        ),
    )
    .expect("duplicate-id graph should write");

    let records = vec![first, second];
    let payload_hash =
        blake3::hash(&serde_json::to_vec(&records).expect("duplicate records should serialize"))
            .to_hex()
            .to_string();
    let runtime_dir = runtime_dir(&data_dir);
    {
        let _lease =
            StoreLease::acquire(&data_dir).expect("lease should be acquired to secure runtime dir");
    }
    let duplicate_pending_key = cli_scoped_idempotency_key("duplicate-pending");
    fs::write(
        runtime_dir.join("idempotency.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "entries": {
                duplicate_pending_key: {
                    "state": "pending",
                    "payload_hash": payload_hash,
                    "record_ids": [
                        "codegraph:v3:duplicate-pending-node",
                        "codegraph:v3:duplicate-pending-node"
                    ],
                    "records": records,
                }
            }
        }))
        .expect("idempotency JSON should serialize"),
    )
    .expect("pending idempotency file should write");

    let mut daemon = start_daemon(&data_dir);
    // One request with both records reaches the pending receipt. The CLI
    // splits a repeated key into parts, so the test posts the request itself.
    post_duplicate_ingest(&data_dir, "duplicate-pending", &records);

    daemon.stop();
}

#[test]
fn daemon_rejects_fresh_duplicate_current_record_ids_before_commit() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("duplicate-fresh.jsonl");
    let first = GraphRecord::node(
        "codegraph:v3:fresh-duplicate-node".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "first".to_owned(),
    );
    let second = GraphRecord::node(
        "codegraph:v3:fresh-duplicate-node".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "second".to_owned(),
    );
    let records = [first, second];
    write_graph(&graph_path, &records);
    let mut daemon = start_daemon(&data_dir);

    post_duplicate_ingest(&data_dir, "duplicate-fresh", &records);

    let metadata = read_metadata(&data_dir);
    let read_response = http_request(
        &metadata.address,
        &format!(
            "GET /v1/records/codegraph:v3:fresh-duplicate-node HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            metadata.token
        ),
    );
    assert!(
        read_response.contains("\"record\":null"),
        "fresh duplicate rejection should happen before committing either record"
    );

    daemon.stop();
}

#[test]
fn daemon_rejects_identical_fresh_duplicate_current_record_ids_before_commit() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("identical-duplicate-fresh.jsonl");
    let record = GraphRecord::node(
        "codegraph:v3:identical-fresh-duplicate-node".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "same".to_owned(),
    );
    let records = [record.clone(), record];
    write_graph(&graph_path, &records);
    let mut daemon = start_daemon(&data_dir);

    post_duplicate_ingest(&data_dir, "identical-duplicate-fresh", &records);

    let metadata = read_metadata(&data_dir);
    let read_response = http_request(
        &metadata.address,
        &format!(
            "GET /v1/records/codegraph:v3:identical-fresh-duplicate-node HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            metadata.token
        ),
    );
    assert!(
        read_response.contains("\"record\":null"),
        "identical duplicate rejection should happen before committing either record"
    );

    daemon.stop();
}

#[test]
fn daemon_rejects_identical_duplicate_edge_observations_before_commit() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("duplicate-edge-fresh.jsonl");
    let file_id = "codegraph:v3:duplicate-edge-file".to_owned();
    let symbol_id = "codegraph:v3:duplicate-edge-symbol".to_owned();
    let file = GraphRecord::node(
        file_id.clone(),
        NodeKind::File,
        Some("src/lib.rs".to_owned()),
        None,
        Some("src/lib.rs".to_owned()),
        "file".to_owned(),
    );
    let symbol = GraphRecord::node(
        symbol_id.clone(),
        NodeKind::Symbol,
        Some("src/lib.rs".to_owned()),
        None,
        Some("thing".to_owned()),
        "symbol".to_owned(),
    );
    let edge = GraphRecord::edge(
        EdgeLabel::Defines,
        file_id,
        symbol_id,
        Some("1.0".to_owned()),
        "file defines symbol".to_owned(),
    );
    let records = [file, symbol, edge.clone(), edge];
    write_graph(&graph_path, &records);
    let mut daemon = start_daemon(&data_dir);

    post_duplicate_ingest(&data_dir, "duplicate-edge-fresh", &records);

    daemon.stop();
}

#[test]
fn daemon_pending_recovery_accepts_temporal_duplicate_ids() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("temporal-duplicates.jsonl");
    let first = temporal_node(
        "codegraph:v3:temporal-file",
        "1111111111111111111111111111111111111111",
        "2026-05-17T00:00:00Z",
        "first temporal observation",
    );
    let second = temporal_node(
        "codegraph:v3:temporal-file",
        "2222222222222222222222222222222222222222",
        "2026-05-18T00:00:00Z",
        "second temporal observation",
    );
    let records = vec![first, second];
    write_graph(&graph_path, &records);

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("embedded")
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();
    write_pending_idempotency(&data_dir, "temporal-pending", &records);

    let mut daemon = start_daemon(&data_dir);
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--idempotency-key")
        .arg("temporal-pending")
        .assert()
        .success()
        .stdout(predicate::str::contains("idempotent: true"));

    daemon.stop();
}

#[test]
fn daemon_does_not_commit_when_idempotency_receipt_reservation_fails() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);

    let metadata = read_metadata(&data_dir);
    let health = http_request(
        &metadata.address,
        "GET /v1/health HTTP/1.1\r\nHost: egregore\r\nConnection: close\r\n\r\n",
    );
    assert!(
        health.contains("200 OK"),
        "daemon should be healthy, got: {health}"
    );

    let blocked_tmp_path =
        runtime_dir(&data_dir).join(format!("idempotency.pending.tmp.{}", metadata.pid));
    fs::create_dir(&blocked_tmp_path).expect("idempotency temp path should be blocked");
    let record = GraphRecord::node(
        "codegraph:v3:test-node".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "test-node".to_owned(),
    );
    let first_record_id = record.id().to_owned();
    let records = vec![record];
    println!("TEST: Sending POST ingest request");
    let ingest_response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "locked-idempotency",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "locked-idempotency",
            "domain": "codegraph",
            "created_at": "2026-05-17T00:00:00Z",
            "payload": { "records": records }
        }),
    );
    println!("TEST: Received POST ingest response, validating 500");
    assert!(
        ingest_response.starts_with("HTTP/1.1 500"),
        "blocked idempotency receipt should fail before commit, got {ingest_response}"
    );
    println!("TEST: Removing blocked temp path");
    fs::remove_dir(&blocked_tmp_path).expect("blocked temp path should be removable");

    println!("TEST: Sending GET record request");
    let read_response = http_request(
        &metadata.address,
        &format!(
            "GET /v1/records/{first_record_id} HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            metadata.token
        ),
    );
    println!("TEST: Received GET record response, validating null");
    assert!(
        read_response.contains("\"record\":null"),
        "record should not commit when receipt reservation fails, got {read_response}"
    );

    daemon.stop();
}

/// Builds an observation node carrying one inline `OBSERVES` evidence link
/// (issue #241).
fn dangling_citation_observation(id: &str, target: &str, body: &str) -> GraphRecord {
    let link = EvidenceLink {
        target_record_id: Some(target.to_owned()),
        target_domain: "codegraph".to_owned(),
        relation: "OBSERVES".to_owned(),
        confidence: "0.9".to_owned(),
        as_of_commit: None,
        target_repo_relative_path: None,
        target_span: None,
        target_git_commit: None,
    };
    let mut record = GraphRecord::node(
        id.to_owned(),
        NodeKind::Observation,
        None,
        None,
        None,
        "observation".to_owned(),
    );
    if let GraphRecord::Node {
        evidence_links,
        text,
        schema_version,
        agent_id,
        agent_kind,
        session_id,
        observed_at,
        ingested_at,
        confidence,
        ..
    } = &mut record
    {
        *evidence_links = Some(vec![link]);
        *text = Some(body.to_owned().into());
        // Agent-memory observations validate against
        // AGENT_MEMORY_SCHEMA_VERSION, not the codegraph SCHEMA_VERSION
        // that GraphRecord::node stamps.
        *schema_version = AGENT_MEMORY_SCHEMA_VERSION;
        // The daemon requires these fields on agent-memory Observation nodes.
        *agent_id = Some("test-agent".into());
        *agent_kind = Some("codex".into());
        *session_id = Some("test-session".into());
        *observed_at = Some("2026-09-17T00:00:00Z".into());
        *ingested_at = Some("2026-09-17T00:00:00Z".into());
        *confidence = Some("0.9".into());
    }
    record
}

/// Asserts the quarantine diagnostic shape for a dangling citation (issue #241).
fn assert_dangling_diagnostic(
    result: &serde_json::Value,
    citing_record_id: &str,
    target_record_id: &str,
) {
    assert_eq!(result["attempted"], 2);
    assert_eq!(result["succeeded"], 1);
    assert_eq!(result["failed"], 1);
    let failure = &result["failures"][0];
    assert_eq!(failure["record_id"], citing_record_id);
    let message = failure["message"]
        .as_str()
        .expect("failure message should be text");
    assert!(
        !message.contains("SENTINEL_SECRET_BODY"),
        "diagnostic must never echo payload text"
    );
    let diagnostic: serde_json::Value =
        serde_json::from_str(message).expect("diagnostic should be machine-readable JSON");
    assert_eq!(diagnostic["code"], "dangling_evidence_citation");
    assert_eq!(diagnostic["citing_record_id"], citing_record_id);
    assert_eq!(diagnostic["target_record_id"], target_record_id);
    assert_eq!(diagnostic["relation"], "OBSERVES");
    assert_eq!(diagnostic["target_domain"], "codegraph");
}

/// Fetches a record by ID through the daemon's record GET endpoint.
fn fetch_record(metadata: &DaemonMetadata, record_id: &str) -> String {
    http_request(
        &metadata.address,
        &format!(
            "GET /v1/records/{record_id} HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            metadata.token
        ),
    )
}

/// Asserts an unknown dangling-citation policy value is rejected with a 400.
fn assert_unknown_policy_is_rejected(metadata: &DaemonMetadata) {
    // Unknown policy value is a 400.
    let response = http_json(
        metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "dangling-bogus",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "dangling-bogus",
            "domain": "agent_memory",
            "created_at": "2026-09-17T00:00:00Z",
            "payload": {
                "records": [],
                "dangling_citation_policy": "bogus",
            }
        }),
    );
    assert!(
        response.starts_with("HTTP/1.1 400"),
        "unknown policy should be a 400, got {response}"
    );
}

#[test]
fn daemon_ingest_applies_dangling_citation_policy() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let observation = dangling_citation_observation(
        "agent_memory:v1:daemon-obs1",
        "codegraph:v1:ghost",
        "SENTINEL_SECRET_BODY",
    );
    let mut agent = GraphRecord::node(
        "agent_memory:v1:daemon-agent1".to_owned(),
        NodeKind::Agent,
        None,
        None,
        None,
        "agent".to_owned(),
    );
    // Agent-memory nodes validate against AGENT_MEMORY_SCHEMA_VERSION, not
    // the codegraph SCHEMA_VERSION that GraphRecord::node stamps. The daemon
    // also requires agent_id/agent_kind/name on agent-memory Agent nodes.
    if let GraphRecord::Node {
        schema_version,
        agent_id,
        agent_kind,
        name,
        ..
    } = &mut agent
    {
        *schema_version = AGENT_MEMORY_SCHEMA_VERSION;
        *agent_id = Some("test-agent".into());
        *agent_kind = Some("codex".into());
        *name = Some("test-agent".to_owned());
    }

    // Default policy (no field): quarantine — the citing record is skipped
    // with a machine-readable diagnostic, the rest of the batch ingests.
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "dangling-quarantine",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "dangling-quarantine",
            "domain": "agent_memory",
            "created_at": "2026-09-17T00:00:00Z",
            "payload": { "records": [observation, agent] }
        }),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "quarantine ingest should succeed, got {response}"
    );
    let result = &response_json(&response)["result"];
    assert_dangling_diagnostic(result, "agent_memory:v1:daemon-obs1", "codegraph:v1:ghost");

    // The citing record never entered the store; the valid one did.
    let missing = fetch_record(&metadata, "agent_memory:v1:daemon-obs1");
    assert!(
        missing.contains("\"record\":null"),
        "quarantined record must be absent, got {missing}"
    );
    let present = fetch_record(&metadata, "agent_memory:v1:daemon-agent1");
    assert!(
        !present.contains("\"record\":null"),
        "valid record must persist, got {present}"
    );

    // Explicit reject-batch: nothing is written.
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "dangling-reject",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "dangling-reject",
            "domain": "agent_memory",
            "created_at": "2026-09-17T00:00:00Z",
            "payload": {
                "records": [observation, agent],
                "dangling_citation_policy": "reject-batch",
            }
        }),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "reject-batch ingest should succeed, got {response}"
    );
    let result = &response_json(&response)["result"];
    assert_eq!(result["succeeded"], 0);
    assert_eq!(result["failed"], 2);

    assert_unknown_policy_is_rejected(&metadata);

    daemon.stop();
}

#[test]
fn daemon_reports_error_when_committed_receipt_cannot_be_persisted() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("graph.jsonl");
    let record = GraphRecord::node(
        "codegraph:v3:blocked-commit-receipt-node".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "blocked committed receipt".to_owned(),
    );
    let records = vec![record];
    write_graph(&graph_path, &records);
    write_pending_idempotency(&data_dir, "blocked-commit-receipt", &records);
    let mut daemon = start_daemon(&data_dir);
    // A committed receipt goes to the journal.
    let blocked_tmp_path = runtime_dir(&data_dir).join("idempotency.journal.jsonl");
    fs::create_dir(&blocked_tmp_path).expect("the receipt journal should be blocked");

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--idempotency-key")
        .arg("blocked-commit-receipt")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "daemon ingest failed with HTTP 500",
        ));

    fs::remove_dir(&blocked_tmp_path).expect("blocked temp path should be removable");
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--idempotency-key")
        .arg("blocked-commit-receipt")
        .assert()
        .success()
        .stdout(predicate::str::contains("idempotent: true"));

    daemon.stop();
}

#[test]
fn daemon_rejects_oversized_unauthorized_body_before_reading_it() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let response = http_request(
        &metadata.address,
        "POST /v1/status HTTP/1.1\r\nHost: egregore\r\nContent-Length: 33554433\r\nConnection: close\r\n\r\n",
    );
    assert!(
        response.starts_with("HTTP/1.1 401"),
        "oversized unauthorized body should be rejected with 401 (auth precedes size check), got {response}"
    );

    daemon.stop();
}

#[test]
fn daemon_rejects_unauthorized_body_under_limit_before_reading_it() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let mut stream =
        TcpStream::connect(&metadata.address).expect("daemon should accept connections");
    let read_timeout = if cfg!(windows) { 15 } else { 2 };
    stream
        .set_read_timeout(Some(Duration::from_secs(read_timeout)))
        .expect("read timeout should configure");
    stream
        .write_all(
            b"POST /v1/status HTTP/1.1\r\nHost: egregore\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n",
        )
        .expect("headers should write");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("unauthorized response should arrive before body is sent");
    assert!(
        response.starts_with("HTTP/1.1 401"),
        "under-limit unauthorized body should be rejected before body read, got {response}"
    );

    daemon.stop();
}

#[test]
fn daemon_query_honors_positive_timeout_budget() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    // The budget clock starts before the body is parsed, and parsing and
    // domain-filtering every requested ID count against it. A ~4 MiB body
    // keeps the request well over 1 ms however fast each lookup is: missing
    // IDs resolve through in-memory indexes, so a short ID list can finish
    // inside the budget and is not a test of enforcement.
    let record_ids = (0..100_000)
        .map(|index| format!("codegraph:v3:missing-query-record-{index}"))
        .collect::<Vec<_>>();
    let response = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "tiny-budget-query",
            "agent_id": "test-agent",
            "verb": "get_records",
            "params": { "record_ids": record_ids },
            "budget": { "max_results": 1000, "timeout_ms": 1 }
        }),
    );
    assert!(
        response.starts_with("HTTP/1.1 408"),
        "positive timeout budget should be enforced, got {response}"
    );

    daemon.stop();
}

#[test]
fn daemon_agent_registration_distinguishes_colon_bearing_ids() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    for (request_id, agent_id, session_id) in [
        ("register-colon-1", "codex:alpha", "session"),
        ("register-colon-2", "codex", "alpha:session"),
    ] {
        let register_response = http_json(
            &metadata,
            "POST",
            "/v1/agents/register",
            &serde_json::json!({
                "request_id": request_id,
                "agent_id": agent_id,
                "session_id": session_id,
                "agent_kind": "codex",
                "project_scope": "egregore",
                "created_at": "2026-05-18T00:00:00Z"
            }),
        );
        assert!(
            register_response.starts_with("HTTP/1.1 200"),
            "colon-bearing agent/session identity should register distinctly, got {register_response}"
        );
    }

    let status = http_request(
        &metadata.address,
        &format!(
            "GET /v1/status HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            metadata.token
        ),
    );
    assert!(
        status.starts_with("HTTP/1.1 200"),
        "status should succeed, got {status}"
    );
    assert_eq!(response_json(&status)["agents"], 2);

    daemon.stop();
}

#[test]
fn daemon_job_ingest_retry_returns_original_job_handle() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let record = GraphRecord::node(
        "codegraph:v3:job-retry-node".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "job retry".to_owned(),
    );
    let request_body = serde_json::json!({
        "request_id": "retryable-job",
        "agent_id": "test-agent",
        "session_id": "test-session",
        "idempotency_key": "retryable-job-ingest",
        "domain": "codegraph",
        "created_at": "2026-05-17T00:00:00Z",
        "payload": { "records": [record] }
    });

    let first_response = http_json(&metadata, "POST", "/v1/jobs/ingest", &request_body);
    assert!(
        first_response.starts_with("HTTP/1.1 202"),
        "first job ingest should be accepted, got {first_response}"
    );
    let first_job_id = response_json(&first_response)["result"]["job_id"]
        .as_str()
        .expect("first job response should include id")
        .to_owned();
    thread::sleep(Duration::from_millis(5));
    let mut retry_body_value = request_body;
    retry_body_value["request_id"] = serde_json::json!("retryable-job-fresh-request");
    let retry_response = http_json(&metadata, "POST", "/v1/jobs/ingest", &retry_body_value);
    assert!(
        retry_response.starts_with("HTTP/1.1 200"),
        "job ingest idempotent replay should return 200, got {retry_response}"
    );
    let retry_body = response_json(&retry_response);
    let retry_job_id = retry_body["result"]["job_id"]
        .as_str()
        .expect("retry job response should include id");

    assert_eq!(retry_job_id, first_job_id);
    let job_status = wait_for_job(&metadata, &first_job_id);
    assert_eq!(job_status["status"], "completed");
    assert_eq!(job_status["report"]["failed"], 0);

    daemon.stop();
}

#[test]
fn daemon_job_ingest_rejects_same_key_with_different_payload() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let first_record = GraphRecord::node(
        "codegraph:v3:job-conflict-first".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "job conflict first".to_owned(),
    );
    let second_record = GraphRecord::node(
        "codegraph:v3:job-conflict-second".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "job conflict second".to_owned(),
    );
    let first_body = serde_json::json!({
        "request_id": "conflicting-job",
        "agent_id": "test-agent",
        "session_id": "test-session",
        "idempotency_key": "conflicting-job-ingest",
        "domain": "codegraph",
        "created_at": "2026-05-17T00:00:00Z",
        "payload": { "records": [first_record] }
    });
    let second_body = serde_json::json!({
        "request_id": "conflicting-job",
        "agent_id": "test-agent",
        "session_id": "test-session",
        "idempotency_key": "conflicting-job-ingest",
        "domain": "codegraph",
        "created_at": "2026-05-17T00:00:00Z",
        "payload": { "records": [second_record] }
    });

    let first_response = http_json(&metadata, "POST", "/v1/jobs/ingest", &first_body);
    assert!(
        first_response.starts_with("HTTP/1.1 202"),
        "first job ingest should be accepted, got {first_response}"
    );
    let second_response = http_json(&metadata, "POST", "/v1/jobs/ingest", &second_body);
    assert!(
        second_response.starts_with("HTTP/1.1 409"),
        "same job idempotency key with different payload should conflict, got {second_response}"
    );

    daemon.stop();
}

#[test]
fn daemon_job_ingest_accepts_user_context_domain() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_promotion_evidence(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/jobs/ingest",
        &serde_json::json!({
            "request_id": "job-user-context",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "job-user-context-key",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": {
                "records": [promote_candidate_json(
                    "user_context:v1:candidate-job-ingest",
                    "Use thiserror for library errors.",
                    &[
                        "agent_memory:v1:obs-1",
                        "agent_memory:v1:obs-2",
                        "agent_memory:v1:obs-3",
                    ],
                    None
                )]
            }
        }),
    );

    assert!(
        response.starts_with("HTTP/1.1 202"),
        "async user_context ingest should be accepted like sync ingest, got {response}"
    );
    let job_id = response_json(&response)["result"]["job_id"]
        .as_str()
        .expect("job response should include id")
        .to_owned();
    let job_status = wait_for_job(&metadata, &job_id);
    assert_eq!(job_status["status"], "completed");
    assert_eq!(job_status["report"]["failed"], 0);

    daemon.stop();
}

#[test]
fn daemon_ingest_idempotency_keys_are_scoped_by_agent_session() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let shared_key = "shared-scan-key";
    let first_record = GraphRecord::node(
        "codegraph:v3:agent-scope-first".to_owned(),
        NodeKind::Module,
        None,
        None,
        Some("repo".to_owned()),
        "agent scoped first".to_owned(),
    );
    let second_record = GraphRecord::node(
        "codegraph:v3:agent-scope-second".to_owned(),
        NodeKind::Module,
        None,
        None,
        Some("repo".to_owned()),
        "agent scoped second".to_owned(),
    );
    for (request_id, agent_id, session_id, record) in [
        ("agent-scope-1", "agent-a", "session", first_record),
        ("agent-scope-2", "agent", "a:session", second_record),
    ] {
        let response = http_json(
            &metadata,
            "POST",
            "/v1/records/ingest",
            &serde_json::json!({
                "request_id": request_id,
                "agent_id": agent_id,
                "session_id": session_id,
                "idempotency_key": shared_key,
                "domain": "codegraph",
                "created_at": "2026-05-17T00:00:00Z",
                "payload": { "records": [record] }
            }),
        );
        assert!(
            response.starts_with("HTTP/1.1 200"),
            "same local idempotency key should be independent per agent session, got {response}"
        );
        assert_eq!(response_json(&response)["result"]["failed"], 0);
    }

    daemon.stop();
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn daemon_registers_agents_runs_ingest_jobs_and_queries_records() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("graph.jsonl");
    let mut daemon = start_daemon(&data_dir);

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("scan")
        .arg(fixture_repo())
        .arg("--repo-id-override")
        .arg("fixture-rust-basic-stable")
        .arg("--out")
        .arg(&graph_path)
        .assert()
        .success();

    let metadata = read_metadata(&data_dir);
    let register_response = http_json(
        &metadata,
        "POST",
        "/v1/agents/register",
        &serde_json::json!({
            "request_id": "register-1",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "agent_kind": "codex",
            "project_scope": "egregore",
            "created_at": "2026-05-17T00:00:00Z"
        }),
    );
    assert!(
        register_response.starts_with("HTTP/1.1 200"),
        "agent registration should succeed, got {register_response}"
    );
    assert!(register_response.contains("AgentSession"));

    let records = graph_records_json(&graph_path);
    let job_response = http_json(
        &metadata,
        "POST",
        "/v1/jobs/ingest",
        &serde_json::json!({
            "request_id": "job-1",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "job-fixture-ingest",
            "domain": "codegraph",
            "created_at": "2026-05-17T00:00:00Z",
            "payload": { "records": records }
        }),
    );
    assert!(
        job_response.starts_with("HTTP/1.1 202"),
        "job ingest should be accepted, got {job_response}"
    );
    let job_id = response_json(&job_response)["result"]["job_id"]
        .as_str()
        .expect("job response should include id")
        .to_owned();

    let job_status = wait_for_job(&metadata, &job_id);
    assert_eq!(job_status["status"], "completed");
    assert_eq!(job_status["report"]["failed"], 0);

    let first_record_id = first_record_id(&graph_path);
    let query_response = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "query-1",
            "agent_id": "test-agent",
            "verb": "get_records",
            "params": { "record_ids": [&first_record_id] },
            "budget": { "max_results": 1 }
        }),
    );
    assert!(
        query_response.starts_with("HTTP/1.1 200"),
        "query should succeed, got {query_response}"
    );
    assert!(query_response.contains(&first_record_id));

    daemon.stop();
}

struct RunningDaemon {
    child: Option<Child>,
    data_dir: PathBuf,
}

impl RunningDaemon {
    fn stop(&mut self) {
        stop_daemon(&self.data_dir);
        if let Some(mut child) = self.child.take() {
            let start = std::time::Instant::now();
            let mut exited = false;
            let wait_limit = if cfg!(windows) { 15 } else { 2 };
            while start.elapsed() < std::time::Duration::from_secs(wait_limit) {
                if let Ok(Some(_)) = child.try_wait() {
                    exited = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            if !exited {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = ProcessCommand::new(assert_cmd::cargo::cargo_bin("egregore"))
                .arg("daemon")
                .arg("stop")
                .arg("--data-dir")
                .arg(&self.data_dir)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = child.kill();
            let _ = child.wait();

            if thread::panicking() {
                if let Ok(stderr_content) = fs::read_to_string(self.data_dir.join("daemon.stderr"))
                {
                    eprintln!("--- DAEMON STDERR ---\n{stderr_content}");
                }
                if let Ok(stdout_content) = fs::read_to_string(self.data_dir.join("daemon.stdout"))
                {
                    eprintln!("--- DAEMON STDOUT ---\n{stdout_content}");
                }
            }
        }
    }
}

fn start_daemon(data_dir: &Path) -> RunningDaemon {
    start_daemon_with_env(data_dir, &[])
}

/// Like `start_daemon`, but sets extra environment variables on the spawned
/// `egregore daemon run` subprocess — used to arm debug-build-only test
/// instrumentation (env vars gated behind `#[cfg(debug_assertions)]` in the
/// daemon binary itself) without affecting the ordinary daemon start path.
fn start_daemon_with_env(data_dir: &Path, envs: &[(&str, &str)]) -> RunningDaemon {
    fs::create_dir_all(data_dir).expect("should create data dir");
    let stdout_file = fs::File::create(data_dir.join("daemon.stdout")).expect("stdout file");
    let stderr_file = fs::File::create(data_dir.join("daemon.stderr")).expect("stderr file");
    let mut command = ProcessCommand::new(assert_cmd::cargo::cargo_bin("egregore"));
    command
        .arg("daemon")
        .arg("run")
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--port")
        .arg("0")
        .stdout(stdout_file)
        .stderr(stderr_file);
    for (key, value) in envs {
        command.env(key, value);
    }
    let child = command.spawn().expect("daemon should spawn");
    let _ = read_running_metadata(data_dir);
    RunningDaemon {
        child: Some(child),
        data_dir: data_dir.to_path_buf(),
    }
}

fn stop_daemon(data_dir: &Path) {
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("daemon")
        .arg("stop")
        .arg("--data-dir")
        .arg(data_dir)
        .assert()
        .success();
}

pub fn read_metadata(data_dir: &Path) -> DaemonMetadata {
    let metadata_path = runtime_dir(data_dir).join("egregored.json");
    let start = Instant::now();
    loop {
        if let Ok(contents) = fs::read_to_string(&metadata_path)
            && let Ok(metadata) = serde_json::from_str(&contents)
        {
            return metadata;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "daemon metadata should appear at {}",
            metadata_path.display()
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn read_running_metadata(data_dir: &Path) -> DaemonMetadata {
    let start = Instant::now();
    loop {
        let metadata = read_metadata(data_dir);
        if metadata.state == "running" {
            return metadata;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "daemon metadata should transition to running for {}",
            data_dir.display()
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_path(path: &Path) {
    let start = Instant::now();
    while !path.exists() {
        let threshold = if cfg!(windows) { 30 } else { 5 };
        assert!(
            start.elapsed() < Duration::from_secs(threshold),
            "{} should appear",
            path.display()
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn runtime_dir(data_dir: &Path) -> PathBuf {
    data_dir.file_name().map_or_else(
        || data_dir.join(".egregore-runtime"),
        |file_name| {
            let mut runtime_name = file_name.to_os_string();
            runtime_name.push(".egregore-runtime");
            data_dir.with_file_name(runtime_name)
        },
    )
}

fn create_dir_symlink(target: &Path, link: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(target, link).or_else(|symlink_error| {
            let status = ProcessCommand::new("cmd")
                .arg("/C")
                .arg("mklink")
                .arg("/J")
                .arg(link)
                .arg(target)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?;
            if status.success() {
                Ok(())
            } else {
                Err(symlink_error)
            }
        })
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
}

pub fn http_json(
    metadata: &DaemonMetadata,
    method: &str,
    path: &str,
    body: &serde_json::Value,
) -> String {
    let body = serde_json::to_string(body).expect("body should serialize");
    http_request(
        &metadata.address,
        &format!(
            "{method} {path} HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            metadata.token,
            body.len()
        ),
    )
}

/// Socket deadline for every daemon request a test issues.
///
/// Comfortably above any legitimate response — the daemon's own group-commit
/// acknowledgement path gives up at ~10s — but bounded, which is the point. A
/// daemon that accepts the connection and then stalls (a wedged write worker,
/// a store whose flush thread is starved under parallel test load) used to
/// block `read_to_string` forever: the enclosing poll loops all carry
/// deadlines, but none of them can fire while the read itself never returns,
/// so the whole test binary hung until the CI job timeout killed it an hour
/// later with no failing test named. With a deadline the same stall fails
/// fast, names the request, and leaves the other tests to finish.
const DAEMON_REQUEST_TIMEOUT: Duration = Duration::from_mins(1);

fn http_request(address: &str, request: &str) -> String {
    let mut stream = TcpStream::connect(address).expect("daemon should accept connections");
    stream
        .set_read_timeout(Some(DAEMON_REQUEST_TIMEOUT))
        .expect("read timeout should set");
    stream
        .set_write_timeout(Some(DAEMON_REQUEST_TIMEOUT))
        .expect("write timeout should set");
    stream
        .write_all(request.as_bytes())
        .expect("request should write");
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .unwrap_or_else(|error| {
            let line = request.lines().next().unwrap_or("<empty request>");
            panic!(
                "daemon did not answer `{line}` within {}s: {error}",
                DAEMON_REQUEST_TIMEOUT.as_secs()
            )
        });
    response
}

fn spawn_request_capture_listener(
    timeout: Duration,
) -> (String, thread::JoinHandle<Option<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("capture listener should bind");
    listener
        .set_nonblocking(true)
        .expect("capture listener should be nonblocking");
    let address = listener
        .local_addr()
        .expect("capture listener address should exist")
        .to_string();
    let handle = thread::spawn(move || {
        let started = Instant::now();
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut request = String::new();
                    let _ = stream.read_to_string(&mut request);
                    return Some(request);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if started.elapsed() >= timeout {
                        return None;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(_) => return None,
            }
        }
    });
    (address, handle)
}

fn graph_records_json(graph_path: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(graph_path)
        .expect("graph should be readable")
        .lines()
        .map(|line| serde_json::from_str(line).expect("record should parse as JSON"))
        .collect()
}

fn write_graph(graph_path: &Path, records: &[GraphRecord]) {
    let jsonl = records
        .iter()
        .map(|record| serde_json::to_string(record).expect("record should serialize"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(graph_path, jsonl).expect("graph should write");
}

fn write_pending_idempotency(data_dir: &Path, idempotency_key: &str, records: &[GraphRecord]) {
    let runtime_dir = runtime_dir(data_dir);
    {
        let _lease =
            StoreLease::acquire(data_dir).expect("lease should be acquired to secure runtime dir");
    }
    let payload_hash =
        blake3::hash(&serde_json::to_vec(records).expect("pending records should serialize"))
            .to_hex()
            .to_string();
    let record_ids = records.iter().map(GraphRecord::id).collect::<Vec<_>>();
    let idempotency_key = cli_scoped_idempotency_key(idempotency_key);
    fs::write(
        runtime_dir.join("idempotency.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "entries": {
                idempotency_key: {
                    "state": "pending",
                    "payload_hash": payload_hash,
                    "record_ids": record_ids,
                    "records": records,
                }
            }
        }))
        .expect("pending idempotency JSON should serialize"),
    )
    .expect("pending idempotency file should write");
}

fn cli_scoped_idempotency_key(idempotency_key: &str) -> String {
    scoped_test_idempotency_key("egregore-cli", "records/ingest", idempotency_key)
}

fn scoped_test_idempotency_key(agent_id: &str, route: &str, idempotency_key: &str) -> String {
    let mut key = String::new();
    key.push_str("idempotency:");
    key.push_str(&agent_id.len().to_string());
    key.push(':');
    key.push_str(&route.len().to_string());
    key.push(':');
    key.push_str(&idempotency_key.len().to_string());
    key.push(':');
    key.push_str(agent_id);
    key.push_str(route);
    key.push_str(idempotency_key);
    key
}

fn temporal_node(id: &str, git_commit: &str, valid_time: &str, summary: &str) -> GraphRecord {
    GraphRecord::node(
        id.to_owned(),
        NodeKind::File,
        Some("src/lib.rs".to_owned()),
        None,
        Some("src/lib.rs".to_owned()),
        summary.to_owned(),
    )
    .with_temporal(TemporalMetadata {
        git_commit: git_commit.to_owned(),
        git_parent_commits: Vec::new(),
        valid_time: valid_time.to_owned(),
        author_time: Some(valid_time.to_owned()),
        observed_at: valid_time.to_owned(),
        valid_time_source: None,
    })
}

fn wait_for_job(metadata: &DaemonMetadata, job_id: &str) -> serde_json::Value {
    let start = Instant::now();
    loop {
        let response = http_request(
            &metadata.address,
            &format!(
                "GET /v1/jobs/{job_id} HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
                metadata.token
            ),
        );
        if response.starts_with("HTTP/1.1 200") {
            let body = response_json(&response);
            let result = &body["result"];
            if result["status"] == "completed" || result["status"] == "failed" {
                return result.clone();
            }
        }
        let threshold = if cfg!(windows) { 60 } else { 10 };
        assert!(
            start.elapsed() < Duration::from_secs(threshold),
            "job should finish, last response: {response}"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn response_json(response: &str) -> serde_json::Value {
    let body = response
        .split("\r\n\r\n")
        .nth(1)
        .expect("response should contain body");
    serde_json::from_str(body).expect("response body should be JSON")
}

fn read_repo_text(path: &str) -> String {
    fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(path))
        .unwrap_or_else(|error| panic!("{path} should be readable: {error}"))
}

const PROJECT_EXTERNAL_LINK_ID: &str = "project:v1:test-external-link";
const PROJECT_TASK_ID: &str = "project:v1:test-task";

fn project_external_link_json(id: &str) -> serde_json::Value {
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "ExternalLink",
        "schema_version": PROJECT_SCHEMA_VERSION,
        "domain": "project",
        "entity_id": id,
        "system": "github",
        "url": "https://github.com/madmax983/egregore/issues/14",
        "system_native_id": "14",
        "repository_remote": "https://github.com/madmax983/egregore",
        "discovered_at": "2026-05-18T05:16:46Z",
        "valid_time": "2026-05-18T05:49:32Z",
        "valid_time_source": "github_updated_at",
        "transaction_time": "2026-05-22T00:00:00Z",
        "summary": "External GitHub handle for issue 14"
    })
}

fn project_task_json(id: &str, status: &str, transaction_time: &str) -> serde_json::Value {
    project_task_json_with_source_kind(id, status, transaction_time, "github_issue")
}

fn project_task_json_with_source_kind(
    id: &str,
    status: &str,
    transaction_time: &str,
    source_kind: &str,
) -> serde_json::Value {
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "Task",
        "schema_version": PROJECT_SCHEMA_VERSION,
        "domain": "project",
        "entity_id": id,
        "title": "Spec Task/AcceptanceCriterion shapes before any project-graph writer",
        "body_handle": {
            "inline": "Issue body truncated in fixture",
            "hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bytes": 31
        },
        "status": status,
        "source_kind": source_kind,
        "source_external_link_id": PROJECT_EXTERNAL_LINK_ID,
        "assignees": ["markm"],
        "labels": ["spec", "pm"],
        "priority": "normal",
        "confidence": "1.0",
        "valid_time": "2026-05-18T05:49:32Z",
        "valid_time_source": "github_updated_at",
        "transaction_time": transaction_time,
        "summary": format!("Project task issue 14 status {status}")
    })
}

fn project_review_json(id: &str, source_kind: &str) -> serde_json::Value {
    // Issue #334: a GitHub-imported Review node. The daemon REVIEWS_COMMIT
    // validator requires source_kind == "github_review".
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "Review",
        "schema_version": PROJECT_SCHEMA_VERSION,
        "domain": "project",
        "entity_id": id,
        "review_kind": "pr_review",
        "review_state": "approved",
        "author": "octocat",
        "source_kind": source_kind,
        "review_commit_sha": "deadbeef",
        "valid_time": "2026-05-18T05:49:32Z",
        "valid_time_source": "github_updated_at",
        "transaction_time": "2026-07-10T00:00:00Z",
        "summary": "pr_review on #14"
    })
}

fn project_external_identity_json(id: &str, login: &str) -> serde_json::Value {
    // Issue #335: a GitHub-imported ExternalIdentity node — only login (author)
    // and system (identity_system).
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "ExternalIdentity",
        "schema_version": PROJECT_SCHEMA_VERSION,
        "domain": "project",
        "entity_id": id,
        "author": login,
        "identity_system": "github",
        "valid_time": "2026-05-18T05:49:32Z",
        "valid_time_source": "github_updated_at",
        "transaction_time": "2026-07-10T00:00:00Z",
        "summary": format!("github identity {login}")
    })
}

fn project_review_state_transition_json(id: &str) -> serde_json::Value {
    // Issue #336: a GitHub-imported ReviewStateTransition node — transition_kind
    // (closed vocabulary) + actor login (author) + timeline:<id> native handle.
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "ReviewStateTransition",
        "schema_version": PROJECT_SCHEMA_VERSION,
        "domain": "project",
        "entity_id": id,
        "transition_kind": "review_dismissed",
        "author": "maintainer",
        "system_native_id": "timeline:5001",
        "valid_time": "2026-05-18T05:49:32Z",
        "valid_time_source": "github_updated_at",
        "transaction_time": "2026-07-10T00:00:00Z",
        "summary": "review_dismissed on PR #14"
    })
}

fn project_acceptance_criterion_json(
    id: &str,
    parent_task_id: &str,
    status: &str,
    verification_link_id: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "AcceptanceCriterion",
        "schema_version": PROJECT_SCHEMA_VERSION,
        "domain": "project",
        "entity_id": id,
        "parent_task_id": parent_task_id,
        "ordinal": 1,
        "text": "A new doc docs/schema/project-graph.md exists.",
        "status": status,
        "verification_link_id": verification_link_id,
        "confidence": "1.0",
        "valid_time": "2026-05-18T05:49:32Z",
        "valid_time_source": "github_updated_at",
        "transaction_time": "2026-05-22T00:00:02Z",
        "summary": format!("Acceptance criterion for {parent_task_id}")
    })
}

fn seed_observations(data_dir: &Path, observations: &[(&str, &str, &str)]) {
    let mut sink = EmbeddedAletheiaSink::open(data_dir).expect("embedded store should open");
    for (id, session_id, text_value) in observations {
        let mut record = GraphRecord::node(
            (*id).to_owned(),
            NodeKind::Observation,
            None,
            None,
            None,
            format!("Seeded observation {id}"),
        )
        .with_domain("agent_memory", AGENT_MEMORY_SCHEMA_VERSION);
        if let GraphRecord::Node {
            text,
            agent_id,
            agent_kind,
            session_id: node_session_id,
            observed_at,
            ingested_at,
            confidence,
            valid_time,
            valid_time_source,
            ..
        } = &mut record
        {
            *text = Some((*text_value).to_owned().into());
            *agent_id = Some("test-agent".into());
            *agent_kind = Some("codex".into());
            *node_session_id = Some((*session_id).to_owned().into());
            *observed_at = Some("2026-05-24T00:00:00Z".into());
            *ingested_at = Some("2026-05-24T00:00:00Z".into());
            *confidence = Some("1.0".into());
            *valid_time = Some("2026-05-24T00:00:00Z".to_owned());
            *valid_time_source = Some("observation_observed_at".to_owned());
        }
        sink.write_record(&record)
            .expect("seeded observation should write");
    }
    sink.persist_indexes()
        .expect("seeded observations should persist");
}

fn seed_agent_memory_nodes(data_dir: &Path, nodes: &[(&str, NodeKind, &str, &str)]) {
    let mut sink = EmbeddedAletheiaSink::open(data_dir).expect("embedded store should open");
    for (id, kind, session_id, summary) in nodes {
        let mut record = GraphRecord::node(
            (*id).to_owned(),
            *kind,
            None,
            None,
            None,
            (*summary).to_owned(),
        )
        .with_domain("agent_memory", AGENT_MEMORY_SCHEMA_VERSION);
        if let GraphRecord::Node {
            text,
            agent_id,
            agent_kind,
            session_id: node_session_id,
            observed_at,
            ingested_at,
            confidence,
            valid_time,
            valid_time_source,
            ..
        } = &mut record
        {
            *text = matches!(*kind, NodeKind::Observation)
                .then(|| (*summary).to_owned())
                .map(Into::into);
            *agent_id = Some("test-agent".into());
            *agent_kind = Some("codex".into());
            *node_session_id = Some((*session_id).to_owned().into());
            *observed_at = Some("2026-05-24T00:00:00Z".into());
            *ingested_at = Some("2026-05-24T00:00:00Z".into());
            *confidence = Some("1.0".into());
            *valid_time = Some("2026-05-24T00:00:00Z".to_owned());
            *valid_time_source = Some("observation_observed_at".to_owned());
        }
        sink.write_record(&record)
            .expect("seeded agent-memory node should write");
    }
    sink.persist_indexes()
        .expect("seeded agent-memory nodes should persist");
}

fn seed_repository_nodes(data_dir: &Path, repositories: &[(&str, &str)]) {
    let mut sink = EmbeddedAletheiaSink::open(data_dir).expect("embedded store should open");
    for (id, basename) in repositories {
        let record = GraphRecord::node(
            (*id).to_owned(),
            NodeKind::Repository,
            None,
            None,
            Some((*basename).to_owned()),
            format!("Repository {id}"),
        )
        .with_domain("codegraph", SCHEMA_VERSION)
        .with_repository_identity(RepositoryIdentityPayload {
            identity_source: IdentitySource::OperatorOverride,
            remote_url: None,
            root_commit_sha: None,
            canonical_path: None,
            basename: (*basename).to_owned(),
        });
        sink.write_record(&record)
            .expect("seeded repository node should write");
    }
    sink.persist_indexes()
        .expect("seeded repository nodes should persist");
}

fn seed_promotion_evidence(data_dir: &Path) {
    seed_observations(
        data_dir,
        &[
            (
                "agent_memory:v1:obs-1",
                "session-a",
                "Prefer thiserror for library errors.",
            ),
            (
                "agent_memory:v1:obs-2",
                "session-b",
                "Use thiserror in library crates.",
            ),
            (
                "agent_memory:v1:obs-3",
                "session-b",
                "Library errors should use thiserror.",
            ),
            (
                "agent_memory:v1:obs-4",
                "session-c",
                "Prefer thiserror for library errors.",
            ),
            (
                "agent_memory:v1:obs-5",
                "session-d",
                "Use thiserror for library errors.",
            ),
            (
                "agent_memory:v1:obs-6",
                "session-d",
                "Library errors should use thiserror.",
            ),
        ],
    );
}

fn promote_candidate_json(
    id: &str,
    proposed_rule_text: &str,
    evidence_ids: &[&str],
    superseded_by: Option<&str>,
) -> serde_json::Value {
    let supporting_evidence = evidence_ids
        .iter()
        .map(|target_record_id| {
            serde_json::json!({
                "target_record_id": target_record_id,
                "target_domain": "agent_memory",
                "relation": "PROPOSED_BY",
                "confidence": "1.0"
            })
        })
        .collect::<Vec<_>>();

    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "PromoteCandidate",
        "schema_version": USER_CONTEXT_SCHEMA_VERSION,
        "domain": "user_context",
        "proposed_rule_text": proposed_rule_text,
        "proposed_rule_kind": "preference",
        "scope": {
            "language": "rust"
        },
        "confidence": "0.75",
        "supporting_evidence": supporting_evidence,
        "contradicting_evidence": [],
        "superseded_by": superseded_by,
        "evidence_quality": "verbatim",
        "agent_id": "test-agent",
        "agent_kind": "codex",
        "session_id": "test-session",
        "observed_at": "2026-05-24T00:00:00Z",
        "ingested_at": "2026-05-24T00:00:00Z",
        "valid_time": "2026-05-24T00:00:00Z",
        "valid_time_source": "observation_observed_at",
        "summary": format!("PromoteCandidate {id}")
    })
}

fn promotion_prompt_json(id: &str, candidate_id: &str) -> serde_json::Value {
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "PromotionPrompt",
        "schema_version": USER_CONTEXT_SCHEMA_VERSION,
        "domain": "user_context",
        "candidate_id": candidate_id,
        "prompt_surface": "cli",
        "prompt_text": "Save this preference?",
        "prompted_at": "2026-05-24T00:00:10Z",
        "prompted_to": "operator",
        "valid_time": "2026-05-24T00:00:10Z",
        "valid_time_source": "prompted_at",
        "summary": format!("PromotionPrompt {id}")
    })
}

fn promotion_decision_json(
    id: &str,
    candidate_id: &str,
    prompt_id: &str,
    outcome: &str,
    materialized_record_id: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "PromotionDecision",
        "schema_version": USER_CONTEXT_SCHEMA_VERSION,
        "domain": "user_context",
        "candidate_id": candidate_id,
        "prompt_id": prompt_id,
        "outcome": outcome,
        "decided_at": "2026-05-24T00:00:30Z",
        "decided_by": "operator",
        "decision_rationale": "Fixture decision",
        "materialized_record_id": materialized_record_id,
        "valid_time": "2026-05-24T00:00:30Z",
        "valid_time_source": "decided_at",
        "summary": format!("PromotionDecision {id}")
    })
}

fn preference_json(id: &str, approval_decision_id: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "Preference",
        "schema_version": USER_CONTEXT_SCHEMA_VERSION,
        "domain": "user_context",
        "rule_text": "Use thiserror for library errors.",
        "proposed_rule_kind": "preference",
        "scope": {
            "language": "rust"
        },
        "approval_decision_id": approval_decision_id,
        "active_from": "2026-05-24T00:00:30Z",
        "valid_time": "2026-05-24T00:00:30Z",
        "valid_time_source": "active_from",
        "summary": format!("Preference {id}")
    })
}

fn durable_rule_json(
    kind: &str,
    id: &str,
    approval_decision_id: &str,
    proposed_rule_kind: &str,
) -> serde_json::Value {
    let mut record = serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": kind,
        "schema_version": USER_CONTEXT_SCHEMA_VERSION,
        "domain": "user_context",
        "rule_text": "Use thiserror for library errors.",
        "proposed_rule_kind": proposed_rule_kind,
        "scope": {
            "language": "rust"
        },
        "approval_decision_id": approval_decision_id,
        "active_from": "2026-05-24T00:00:30Z",
        "valid_time": "2026-05-24T00:00:30Z",
        "valid_time_source": "active_from",
        "summary": format!("{kind} {id}")
    });
    if kind == "WorkflowRule" {
        let object = record
            .as_object_mut()
            .expect("durable rule fixture should be a JSON object");
        object.insert(
            "triggers".to_owned(),
            serde_json::json!(["pre_commit", "pre_pr"]),
        );
        object.insert(
            "action_summary".to_owned(),
            serde_json::json!("Prefer thiserror for library error types."),
        );
    }
    record
}

fn naming_decision_json(id: &str, approval_decision_id: &str) -> serde_json::Value {
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "NamingDecision",
        "schema_version": USER_CONTEXT_SCHEMA_VERSION,
        "domain": "user_context",
        "entity_kind": "type",
        "canonical_name": "ResultAlias",
        "alternatives_rejected": [],
        "scope": {
            "language": "rust"
        },
        "approval_decision_id": approval_decision_id,
        "active_from": "2026-05-24T00:00:30Z",
        "valid_time": "2026-05-24T00:00:30Z",
        "valid_time_source": "active_from",
        "summary": format!("NamingDecision {id}")
    })
}

fn approved_preference_records(
    candidate_id: &str,
    prompt_id: &str,
    decision_id: &str,
    durable_id: &str,
) -> Vec<serde_json::Value> {
    vec![
        promote_candidate_json(
            candidate_id,
            "Use thiserror for library errors.",
            &[
                "agent_memory:v1:obs-1",
                "agent_memory:v1:obs-2",
                "agent_memory:v1:obs-3",
            ],
            None,
        ),
        promotion_prompt_json(prompt_id, candidate_id),
        promotion_decision_json(
            decision_id,
            candidate_id,
            prompt_id,
            "approved",
            Some(durable_id),
        ),
        preference_json(durable_id, Some(decision_id)),
    ]
}

fn approved_revocation_records(
    candidate_id: &str,
    prompt_id: &str,
    decision_id: &str,
    durable_id: &str,
) -> Vec<serde_json::Value> {
    let mut candidate = promote_candidate_json(
        candidate_id,
        "Revoke the preference to use thiserror for library errors.",
        &[
            "agent_memory:v1:obs-1",
            "agent_memory:v1:obs-2",
            "agent_memory:v1:obs-3",
        ],
        None,
    );
    candidate["proposed_rule_kind"] = serde_json::json!("revocation");

    let mut durable = preference_json(durable_id, Some(decision_id));
    durable["active_to"] = serde_json::json!("2026-05-24T00:00:30Z");

    vec![
        candidate,
        promotion_prompt_json(prompt_id, candidate_id),
        promotion_decision_json(
            decision_id,
            candidate_id,
            prompt_id,
            "approved",
            Some(durable_id),
        ),
        durable,
    ]
}

fn ingest_user_context_records(request_id: &str, records: &[serde_json::Value]) -> String {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_promotion_evidence(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": request_id,
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": request_id,
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": { "records": records }
        }),
    );

    daemon.stop();
    response
}

fn user_context_edge_json(
    id: &str,
    label: &str,
    source: &str,
    target: &str,
    confidence: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "record_type": "edge",
        "id": id,
        "schema_version": USER_CONTEXT_SCHEMA_VERSION,
        "label": label,
        "source": source,
        "target": target,
        "confidence": confidence,
        "summary": format!("{label} {source} -> {target}")
    })
}

fn verification_record_json(id: &str) -> serde_json::Value {
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "Verification",
        "schema_version": 1,
        "domain": "verification",
        "source_artifact_hash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "source_artifact_path": "tests/daemon.rs",
        "executed_at": "2026-05-22T00:00:00Z",
        "verification_kind": "manual",
        "status": "passed",
        "summary": "Manual verification fixture"
    })
}

fn codegraph_file_json(id: &str) -> serde_json::Value {
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "File",
        "schema_version": SCHEMA_VERSION,
        "repo_relative_path": "src/lib.rs",
        "name": "src/lib.rs",
        "summary": "Fixture codegraph file"
    })
}

fn codegraph_commit_json(id: &str) -> serde_json::Value {
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "Commit",
        "schema_version": SCHEMA_VERSION,
        "name": "mergeaaa1111111111111111111111111111111a",
        "summary": "Fixture codegraph commit"
    })
}

const PATCH_PRODUCER_SESSION_ID: &str = "agent_memory:v1:producer-session";

fn agent_session_json(id: &str) -> serde_json::Value {
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "AgentSession",
        "schema_version": 1,
        "agent_id": "test-agent",
        "agent_kind": "codex",
        "session_id": "test-session",
        "observed_at": "2026-05-22T00:00:00Z",
        "ingested_at": "2026-05-22T00:00:00Z",
        "name": "Test session",
        "summary": "Test AgentSession"
    })
}

fn agent_turn_json(id: &str) -> serde_json::Value {
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "AgentTurn",
        "schema_version": 1,
        "agent_id": "test-agent",
        "agent_kind": "codex",
        "session_id": "test-session",
        "observed_at": "2026-05-22T00:00:00Z",
        "ingested_at": "2026-05-22T00:00:00Z",
        "summary": "Test AgentTurn"
    })
}

fn valid_tool_call_json(id: &str, linked_turn_id: &str) -> serde_json::Value {
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "ToolCall",
        "schema_version": 1,
        "domain": "agent_memory",
        "agent_id": "test-agent",
        "agent_kind": "codex",
        "session_id": "test-session",
        "observed_at": "2026-05-22T00:00:00Z",
        "ingested_at": "2026-05-22T00:00:00Z",
        "summary": "ToolCall fixture",
        "source_artifact_path": "fixtures/session.traj",
        "source_artifact_hash": "1111111111111111111111111111111111111111111111111111111111111111",
        "linked_turn_id": linked_turn_id,
        "tool_name": "Bash",
        "tool_kind": "bash",
        "arguments_summary": "cargo test",
        "arguments_handle": {
            "hash": "2222222222222222222222222222222222222222222222222222222222222222",
            "bytes": 10,
            "inline": "cargo test"
        },
        "started_at": "2026-05-22T00:00:00Z",
        "finished_at": "2026-05-22T00:00:01Z",
        "status": "succeeded"
    })
}

fn valid_file_edit_json(id: &str, linked_turn_id: &str) -> serde_json::Value {
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "FileEdit",
        "schema_version": 1,
        "domain": "agent_memory",
        "agent_id": "test-agent",
        "agent_kind": "codex",
        "session_id": "test-session",
        "observed_at": "2026-05-22T00:00:00Z",
        "ingested_at": "2026-05-22T00:00:00Z",
        "summary": "FileEdit fixture",
        "source_artifact_path": "fixtures/session.traj",
        "source_artifact_hash": "1111111111111111111111111111111111111111111111111111111111111111",
        "repo_relative_path": "src/lib.rs",
        "edit_kind": "modify",
        "before_hash": "3333333333333333333333333333333333333333333333333333333333333333",
        "after_hash": "4444444444444444444444444444444444444444444444444444444444444444",
        "hunk_count": 1,
        "linked_turn_id": linked_turn_id
    })
}

fn ingest_patch_producer_session(metadata: &DaemonMetadata, idempotency_key: &str) {
    let response = http_json(
        metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": format!("seed-{idempotency_key}"),
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": idempotency_key,
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [agent_session_json(PATCH_PRODUCER_SESSION_ID)] }
        }),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "producer AgentSession seed should succeed, got {response}"
    );
}

fn patch_artifact_fixture(
    id: &str,
    patch_status: &str,
    patch_handle: &serde_json::Value,
) -> serde_json::Value {
    let patch_bytes_size = patch_handle
        .get("inline")
        .and_then(serde_json::Value::as_str)
        .map_or(32_u64, |inline| inline.len() as u64);
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "PatchArtifact",
        "schema_version": 1,
        "domain": "artifact",
        "summary": format!("PatchArtifact status={patch_status}"),
        "patch_status": patch_status,
        "base_commit": null,
        "unknown_base_reason": "unknown_base",
        "target_files": [],
        "patch_bytes_hash": "0000000000000000000000000000000000000000000000000000000000000000",
        "patch_bytes_size": patch_bytes_size,
        "patch_handle": patch_handle,
        "validation_summary": "fixture patch status",
        "source_artifact_path": "fixtures/session.traj",
        "source_artifact_hash": "1111111111111111111111111111111111111111111111111111111111111111",
        "producer_session_id": PATCH_PRODUCER_SESSION_ID,
        "valid_time": "2026-05-21T00:00:00Z",
        "valid_time_source": "produced_at",
        "ingested_at": "2026-05-21T00:00:00Z"
    })
}

fn http_get_authed(metadata: &DaemonMetadata, path: &str) -> String {
    http_request(
        &metadata.address,
        &format!(
            "GET {path} HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            metadata.token
        ),
    )
}

fn http_post_empty(metadata: &DaemonMetadata, path: &str) -> String {
    http_request(
        &metadata.address,
        &format!(
            "POST {path} HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            metadata.token
        ),
    )
}

/// Contract conformance: table-driven assertions over every daemon route.
///
/// Each assertion group maps to one of the five checks in issue #5 ACC item 8:
///   (a) missing required envelope field → `missing_field` + field path
///   (b) unknown domain → `invalid_domain`
///   (c) idempotency replay same payload → HTTP 200 + original result
///   (d) idempotency conflict different payload → `idempotency_conflict` + HTTP 409
///   (e) success envelope is `{ ok: true, request_id, result }` with no error key
///
/// Adding a new route to the daemon requires a new block here.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
#[allow(clippy::too_many_lines)]
fn contract_conformance_all_routes() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // ── GET /v1/health ──────────────────────────────────────────────────────────
    // (e) success + api_version surfaced
    {
        let res = http_request(
            &metadata.address,
            "GET /v1/health HTTP/1.1\r\nHost: egregore\r\nConnection: close\r\n\r\n",
        );
        assert!(
            res.starts_with("HTTP/1.1 200"),
            "GET /v1/health should return 200, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["api_version"], "v1",
            "GET /v1/health must include api_version: \"v1\", got {body}"
        );
    }

    // ── GET /v1/status ──────────────────────────────────────────────────────────
    // (e) success + api_version surfaced
    {
        let res = http_get_authed(&metadata, "/v1/status");
        assert!(
            res.starts_with("HTTP/1.1 200"),
            "GET /v1/status should return 200, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["api_version"], "v1",
            "GET /v1/status must include api_version: \"v1\", got {body}"
        );
        assert!(
            body.get("idempotency_store_size").is_some(),
            "GET /v1/status must include idempotency_store_size, got {body}"
        );
    }

    // ── POST /v1/records/ingest ─────────────────────────────────────────────────
    let ingest_record = serde_json::json!({
        "record_type": "node",
        "id": "codegraph:v3:conformance-ingest-node",
        "schema_version": 1,
        "kind": "Module",
        "name": "conformance",
        "summary": "conformance test node"
    });

    // (a) missing request_id
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/records/ingest",
            &serde_json::json!({
                "agent_id": "test-agent",
                "session_id": "test-session",
                "idempotency_key": "conf-ingest-key",
                "domain": "codegraph",
                "created_at": "2026-05-18T00:00:00Z",
                "payload": {"records": [ingest_record]}
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 400"),
            "POST /v1/records/ingest missing request_id should be 400, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], false,
            "error envelope must have ok:false, got {body}"
        );
        assert_eq!(
            body["error"]["code"], "missing_field",
            "missing request_id should return code missing_field, got {body}"
        );
        assert_eq!(
            body["error"]["field"], "request_id",
            "missing_field error must name the field, got {body}"
        );
        assert!(
            body.get("result").is_none(),
            "error envelope must not have a result key, got {body}"
        );
    }

    // (a) missing idempotency_key
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/records/ingest",
            &serde_json::json!({
                "request_id": "conf-ingest-missing-ikey",
                "agent_id": "test-agent",
                "session_id": "test-session",
                "domain": "codegraph",
                "created_at": "2026-05-18T00:00:00Z",
                "payload": {"records": [ingest_record]}
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 400"),
            "POST /v1/records/ingest missing idempotency_key should be 400, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], false,
            "error envelope must have ok:false, got {body}"
        );
        assert_eq!(
            body["error"]["code"], "missing_field",
            "missing idempotency_key should return code missing_field, got {body}"
        );
        assert_eq!(
            body["error"]["field"], "idempotency_key",
            "missing_field error must name the field, got {body}"
        );
    }

    // (b) unknown domain
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/records/ingest",
            &serde_json::json!({
                "request_id": "conf-ingest-baddomain",
                "agent_id": "test-agent",
                "session_id": "test-session",
                "idempotency_key": "conf-ingest-baddomain-key",
                "domain": "unknown_domain_xyz",
                "created_at": "2026-05-18T00:00:00Z",
                "payload": {"records": [ingest_record]}
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 400"),
            "POST /v1/records/ingest unknown domain should be 400, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], false,
            "error envelope must have ok:false, got {body}"
        );
        assert_eq!(
            body["error"]["code"], "invalid_domain",
            "unknown domain should return code invalid_domain, got {body}"
        );
    }

    // (e) success envelope shape
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/records/ingest",
            &serde_json::json!({
                "request_id": "conf-ingest-success",
                "agent_id": "test-agent",
                "session_id": "test-session",
                "idempotency_key": "conf-ingest-success-key",
                "domain": "codegraph",
                "created_at": "2026-05-18T00:00:00Z",
                "payload": {"records": [ingest_record]}
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 200"),
            "POST /v1/records/ingest valid request should be 200, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], true,
            "success envelope must have ok:true, got {body}"
        );
        assert_eq!(
            body["request_id"], "conf-ingest-success",
            "success envelope must echo request_id, got {body}"
        );
        assert!(
            body.get("result").is_some(),
            "success envelope must have result key, got {body}"
        );
        assert!(
            body.get("error").is_none(),
            "success envelope must not have error key, got {body}"
        );
    }

    // (c) idempotency replay same payload → HTTP 200 + result.idempotent=true
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/records/ingest",
            &serde_json::json!({
                "request_id": "conf-ingest-replay-2",
                "agent_id": "test-agent",
                "session_id": "test-session",
                "idempotency_key": "conf-ingest-success-key",
                "domain": "codegraph",
                "created_at": "2026-05-18T00:00:00Z",
                "payload": {"records": [ingest_record]}
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 200"),
            "POST /v1/records/ingest idempotent replay should return 200, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], true,
            "idempotent replay envelope must have ok:true, got {body}"
        );
        assert_eq!(
            body["result"]["idempotent"], true,
            "idempotent replay result must have idempotent:true, got {body}"
        );
    }

    // (d) idempotency conflict different payload → HTTP 409 + idempotency_conflict
    {
        let other_record = serde_json::json!({
            "record_type": "node",
            "id": "codegraph:v3:conformance-conflict-node",
            "schema_version": 1,
            "kind": "Module",
            "name": "conflict",
            "summary": "a different node"
        });
        let res = http_json(
            &metadata,
            "POST",
            "/v1/records/ingest",
            &serde_json::json!({
                "request_id": "conf-ingest-conflict",
                "agent_id": "test-agent",
                "session_id": "test-session",
                "idempotency_key": "conf-ingest-success-key",
                "domain": "codegraph",
                "created_at": "2026-05-18T00:00:00Z",
                "payload": {"records": [other_record]}
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 409"),
            "POST /v1/records/ingest conflict should return 409, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], false,
            "conflict envelope must have ok:false, got {body}"
        );
        assert_eq!(
            body["error"]["code"], "idempotency_conflict",
            "conflict should return code idempotency_conflict, got {body}"
        );
    }

    // ── POST /v1/query ──────────────────────────────────────────────────────────
    // (a) missing request_id
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "agent_id": "test-agent",
                "verb": "get_records",
                "params": { "record_ids": [] }
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 400"),
            "POST /v1/query missing request_id should be 400, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], false,
            "error envelope must have ok:false, got {body}"
        );
        assert_eq!(
            body["error"]["code"], "missing_field",
            "missing request_id on query should return missing_field, got {body}"
        );
        assert_eq!(body["error"]["field"], "request_id");
    }

    // (e) success envelope — verb envelope format
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "conf-query-success",
                "agent_id": "test-agent",
                "verb": "get_records",
                "params": { "record_ids": [] }
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 200"),
            "POST /v1/query valid request should be 200, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], true,
            "query success envelope must have ok:true, got {body}"
        );
        assert_eq!(body["request_id"], "conf-query-success");
        assert!(
            body.get("result").is_some(),
            "query success must have result, got {body}"
        );
        assert!(
            body.get("error").is_none(),
            "query success must not have error, got {body}"
        );
    }

    // ── POST /v1/agents/register ────────────────────────────────────────────────
    // (a) missing request_id
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/agents/register",
            &serde_json::json!({
                "agent_id": "conf-agent",
                "session_id": "conf-session",
                "agent_kind": "test",
                "project_scope": "egregore"
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 400"),
            "POST /v1/agents/register missing request_id should be 400, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"]["code"], "missing_field");
        assert_eq!(body["error"]["field"], "request_id");
    }

    // (e) success envelope
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/agents/register",
            &serde_json::json!({
                "request_id": "conf-register-success",
                "agent_id": "conf-agent",
                "session_id": "conf-session",
                "agent_kind": "other",
                "project_scope": "egregore",
                "created_at": "2026-05-18T00:00:00Z"
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 200"),
            "POST /v1/agents/register valid request should be 200, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], true,
            "register success envelope must have ok:true, got {body}"
        );
        assert_eq!(body["request_id"], "conf-register-success");
        assert!(
            body.get("result").is_some(),
            "register success must have result, got {body}"
        );
        assert!(
            body.get("error").is_none(),
            "register success must not have error, got {body}"
        );
    }

    // ── POST /v1/agents/heartbeat ───────────────────────────────────────────────
    // (a) missing request_id
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/agents/heartbeat",
            &serde_json::json!({
                "agent_id": "conf-agent",
                "session_id": "conf-session"
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 400"),
            "POST /v1/agents/heartbeat missing request_id should be 400, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"]["code"], "missing_field");
        assert_eq!(body["error"]["field"], "request_id");
    }

    // (e) success envelope
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/agents/heartbeat",
            &serde_json::json!({
                "request_id": "conf-heartbeat-success",
                "agent_id": "conf-agent",
                "session_id": "conf-session"
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 200"),
            "POST /v1/agents/heartbeat valid request should be 200, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], true,
            "heartbeat success envelope must have ok:true, got {body}"
        );
        assert_eq!(body["request_id"], "conf-heartbeat-success");
        assert!(body.get("result").is_some());
        assert!(body.get("error").is_none());
    }

    // ── POST /v1/jobs/ingest ────────────────────────────────────────────────────
    // (a) missing idempotency_key
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/jobs/ingest",
            &serde_json::json!({
                "request_id": "conf-job-missing-ikey",
                "agent_id": "test-agent",
                "session_id": "test-session",
                "domain": "codegraph",
                "created_at": "2026-05-18T00:00:00Z",
                "payload": {"records": []}
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 400"),
            "POST /v1/jobs/ingest missing idempotency_key should be 400, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"]["code"], "missing_field");
        assert_eq!(body["error"]["field"], "idempotency_key");
    }

    // (b) unknown domain
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/jobs/ingest",
            &serde_json::json!({
                "request_id": "conf-job-baddomain",
                "agent_id": "test-agent",
                "session_id": "test-session",
                "idempotency_key": "conf-job-baddomain-key",
                "domain": "unknown_domain",
                "created_at": "2026-05-18T00:00:00Z",
                "payload": {"records": []}
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 400"),
            "POST /v1/jobs/ingest unknown domain should be 400, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"]["code"], "invalid_domain");
    }

    // (e) success envelope (202 Accepted)
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/jobs/ingest",
            &serde_json::json!({
                "request_id": "conf-job-success",
                "agent_id": "test-agent",
                "session_id": "test-session",
                "idempotency_key": "conf-job-success-key",
                "domain": "codegraph",
                "created_at": "2026-05-18T00:00:00Z",
                "payload": {"records": []}
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 202"),
            "POST /v1/jobs/ingest valid request should be 202, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], true,
            "job ingest success envelope must have ok:true, got {body}"
        );
        assert_eq!(body["request_id"], "conf-job-success");
        assert!(
            body.get("result").is_some(),
            "job ingest must have result, got {body}"
        );
        assert!(
            body.get("error").is_none(),
            "job ingest must not have error, got {body}"
        );
    }

    // ── POST /v1/admin/checkpoint ───────────────────────────────────────────────
    // (e) success envelope (no request body, request_id is null)
    {
        let res = http_post_empty(&metadata, "/v1/admin/checkpoint");
        assert!(
            res.starts_with("HTTP/1.1 200"),
            "POST /v1/admin/checkpoint should return 200, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], true,
            "checkpoint success envelope must have ok:true, got {body}"
        );
        assert!(
            body.get("result").is_some(),
            "checkpoint must have result, got {body}"
        );
        assert!(
            body.get("error").is_none(),
            "checkpoint must not have error, got {body}"
        );
    }

    // ── GET /v1/records/{id} ────────────────────────────────────────────────────
    // (e) success envelope (record may be null if not present)
    {
        let res = http_get_authed(
            &metadata,
            "/v1/records/codegraph:v3:conformance-ingest-node",
        );
        assert!(
            res.starts_with("HTTP/1.1 200"),
            "GET /v1/records/{{id}} should return 200, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], true,
            "record read success envelope must have ok:true, got {body}"
        );
        assert!(
            body.get("result").is_some(),
            "record read must have result, got {body}"
        );
        assert!(
            body.get("error").is_none(),
            "record read must not have error, got {body}"
        );
    }

    daemon.stop();
}

fn first_record_id(graph_path: &Path) -> String {
    let jsonl = fs::read_to_string(graph_path).expect("graph should be readable");
    let value: serde_json::Value =
        serde_json::from_str(jsonl.lines().next().expect("graph should have records"))
            .expect("record should parse as JSON");
    value
        .get("id")
        .and_then(serde_json::Value::as_str)
        .expect("record should have id")
        .to_owned()
}

// ── Schema conformance: issue #6 ─────────────────────────────────────────────

// (a) Every NodeKind variant is either code-graph-documented,
// agent-memory-documented, agent-memory-reserved, project-domain-documented,
// project-domain-reserved, or verification-domain-documented.
// The exhaustive match enforces this at compile time: adding a new
// NodeKind variant without updating this list is a compile error.
#[test]
fn all_node_kinds_have_documented_schema() {
    let _ = |k: NodeKind| match k {
        // Documented in docs/prd/0001-codebase-knowledge-graph.md;
        // DependencyDeclaration documented in docs/cli/manifest-deps.md (issue #180)
        NodeKind::Repository
        | NodeKind::File
        | NodeKind::Module
        | NodeKind::Symbol
        | NodeKind::Import
        | NodeKind::Diagnostic
        | NodeKind::Commit
        | NodeKind::Change
        // Unwrap/expect panic-risk call sites (issue #223), documented in
        // docs/cli/unwrap-expect.md.
        | NodeKind::PanicRiskSite
        // Human-authored debt-comment markers (issue #218), documented in
        // docs/cli/debt-markers.md.
        | NodeKind::DebtMarker
        // Unsafe-surface sites (issue #222), documented in
        // docs/cli/unsafe-sites.md.
        | NodeKind::UnsafeSite
        // Lint-suppression inventory (issue #227), documented in
        // docs/cli/suppressions.md.
        | NodeKind::LintSuppression
        // Declared Cargo dependencies (issue #180), documented in
        // docs/cli/manifest-deps.md.
        | NodeKind::DependencyDeclaration
        // File-level scan-coverage summary (issue #135), documented in
        // docs/cli/scan.md and docs/cli/inspect.md.
        // History-replay window summary (issue #256), documented in
        // docs/cli/scan-history.md.
        | NodeKind::ScanCoverage
        | NodeKind::HistoryReplayWindow
        // History-replay resume marker (issue #224), documented in
        // docs/cli/scan-history.md.
        | NodeKind::HistoryReplayTip => "code-graph-documented",
        // Documented in docs/schema/semantic-drift.md
        NodeKind::SemanticDrift | NodeKind::EmbeddingModel | NodeKind::EmbeddingVector => {
            "semantic-domain-documented"
        }
        // Documented in docs/schema/agent-memory.md (full schema).
        // Retraction is the operator retraction event (issue #231):
        // docs/schema/agent-memory.md §4a and docs/cli/forget.md.
        // Retirement receipts (issue #156): docs/schema/agent-memory.md
        // and docs/cli/retire.md.
        NodeKind::Agent
        | NodeKind::AgentSession
        | NodeKind::Observation
        | NodeKind::Retraction
        | NodeKind::RetirementReceipt
        | NodeKind::ReinstatementReceipt
        // `CostUsage` (issue #132): promoted from a reserved kind to a
        // specified record — docs/schema/agent-memory.md §4a
        // ("`CostUsage` record shape"). The M3 Codex importer also emits
        // `CostUsage` nodes (per-turn, legacy text shape).
        | NodeKind::CostUsage => "agent-memory-documented",
        // Project-domain day-one shapes documented in docs/schema/project-graph.md
        NodeKind::Task | NodeKind::AcceptanceCriterion | NodeKind::ExternalLink => {
            "project-domain-documented"
        }
        // Project-domain reserved shapes documented in docs/schema/project-graph.md
        NodeKind::Product
        | NodeKind::Project
        | NodeKind::Plan
        | NodeKind::GitHubIssue
        | NodeKind::PR
        | NodeKind::Review
        // Reviewer identity (issue #335), documented in
        // docs/schema/project-graph.md + docs/schema/import-github.md.
        | NodeKind::ExternalIdentity
        // Review-state transition history (issue #336), documented in
        // docs/schema/project-graph.md + docs/schema/import-github.md.
        | NodeKind::ReviewStateTransition
        | NodeKind::LocalTask => "project-domain-reserved",
        // Reserved with one-line definitions in docs/schema/agent-memory.md §4b
        NodeKind::Artifact | NodeKind::CommandEvidence => "agent-memory-reserved",
        // M2 trajectory-importer node kinds (docs/schema/agent-memory.md §4b + PRD M2)
        NodeKind::AgentRun | NodeKind::AgentTurn | NodeKind::Failure | NodeKind::Decision => {
            "agent-memory-m2-traj-importer"
        }
        // Design-doc artifact kinds (issue #149): the reserved ADR/PRD/Plan
        // shapes, documented in docs/schema/agent-actions.md §10 and
        // docs/schema/doc-ingest.md — same documented status as the other
        // agent-actions kinds.
        NodeKind::ToolCall
        | NodeKind::FileEdit
        | NodeKind::PatchArtifact
        | NodeKind::Adr
        | NodeKind::Prd
        | NodeKind::PlanDoc => "agent-actions-documented",
        NodeKind::Verification => "verification-documented",
        // Reserved in docs/schema/verification.md §5 with one-line definitions
        NodeKind::CommandRun
        | NodeKind::TestRun
        | NodeKind::CIStatus
        | NodeKind::BenchmarkRun
        | NodeKind::CoverageReport
        | NodeKind::ProofResult => "verification-domain-documented",
        NodeKind::PromoteCandidate
        | NodeKind::PromotionPrompt
        | NodeKind::PromotionDecision
        | NodeKind::Preference
        | NodeKind::WorkflowRule
        | NodeKind::NamingDecision
        | NodeKind::Constraint => "user-context-documented",
        // Log-signature node kinds (issues #319 / #320), documented in
        // docs/schema/log-graph.md and docs/cli/scan-logs.md.
        NodeKind::LogSource
        | NodeKind::ErrorSignature
        | NodeKind::LogEvent
        | NodeKind::LogOccurrenceBucket => "log-domain-documented",
        // Span node kinds (ADR spans-in-the-index), documented in
        // docs/schema/span-rollup.md.
        NodeKind::SpanSignature | NodeKind::SpanBucket => "span-domain-documented",
    };
}

// (b) Every EdgeLabel variant is either code-graph-internal or has a row in
// the cross-domain edge registry in docs/schema/agent-memory.md.
// The exhaustive match enforces this at compile time.
#[test]
fn all_edge_labels_have_documented_schema() {
    let _ = |l: EdgeLabel| match l {
        // Code-graph-internal: documented in docs/prd/0001-codebase-knowledge-graph.md
        EdgeLabel::Contains
        | EdgeLabel::Defines
        | EdgeLabel::Imports
        | EdgeLabel::References
        | EdgeLabel::Calls
        | EdgeLabel::Implements
        | EdgeLabel::Mentions
        | EdgeLabel::ChangedIn
        | EdgeLabel::ParentOf
        | EdgeLabel::Constructs
        | EdgeLabel::RegistersRoute => "code-graph-internal",
        // Semantic drift registry: documented in docs/schema/semantic-drift.md
        EdgeLabel::DriftsFrom | EdgeLabel::DriftsPrior | EdgeLabel::MeasuredBy => {
            "semantic-domain-registry"
        }
        // Cross-domain registry: documented in docs/schema/agent-memory.md
        EdgeLabel::SessionOf
        | EdgeLabel::AuthoredBy
        | EdgeLabel::HasEvidence
        | EdgeLabel::Observes
        | EdgeLabel::MentionsSymbol
        | EdgeLabel::TouchedFile
        | EdgeLabel::ProducedPatch
        | EdgeLabel::ProducedEvidence
        | EdgeLabel::ValidatedBy
        | EdgeLabel::ClosesAcceptanceCriterion
        | EdgeLabel::OwnedByTask
        | EdgeLabel::ExternalHandle
        | EdgeLabel::DependsOn
        | EdgeLabel::TouchesFile
        | EdgeLabel::MergedAs
        | EdgeLabel::ReviewsCommit
        | EdgeLabel::ReviewedBy
        | EdgeLabel::RequestedReviewFrom
        | EdgeLabel::TransitionsReview
        | EdgeLabel::FailedOn
        | EdgeLabel::ExplainsChange
        | EdgeLabel::ReferencesTask
        | EdgeLabel::Contradicts
        | EdgeLabel::Supersedes
        | EdgeLabel::RelatesTo => "cross-domain-registry",
        EdgeLabel::ProposedBy
        | EdgeLabel::PromptedFor
        | EdgeLabel::DecidedOn
        | EdgeLabel::MaterializedAs
        | EdgeLabel::RevokedBy
        | EdgeLabel::ScopedToRepo => "user-context-registry",
        // Log-signature registry: documented in docs/schema/log-graph.md
        EdgeLabel::FingerprintedAs
        | EdgeLabel::CapturedFrom
        | EdgeLabel::Aggregates
        | EdgeLabel::FrameResolvesTo
        | EdgeLabel::EmittedDuring => "log-domain-registry",
    };
}

#[test]
fn user_context_only_labels_are_not_generic_evidence_links() {
    for label in [
        EdgeLabel::ProposedBy,
        EdgeLabel::PromptedFor,
        EdgeLabel::DecidedOn,
        EdgeLabel::MaterializedAs,
        EdgeLabel::RevokedBy,
        EdgeLabel::ScopedToRepo,
    ] {
        assert!(
            !label.is_evidence_link_label(),
            "{} is user-context-only and must not be accepted as a generic evidence link",
            label.as_str()
        );
    }
}

// -- Schema conformance: issue #19 ------------------------------------------------

#[test]
fn user_context_schema_doc_is_cross_linked_and_names_contract() {
    let schema = read_repo_text("docs/schema/user-context.md");
    for needle in [
        "# User-Context Domain Schema - v1",
        "schema_version` = `1`",
        "authorization-derived",
        "`PromoteCandidate` records MAY be created from agent observations",
        "`Preference`, `WorkflowRule`, `NamingDecision`, and `Constraint` records MAY exist only when an approved `PromotionDecision` references them",
        "`PromotionPrompt` and `PromotionDecision` are append-only audit records",
        "rejection-debounce window",
        "PromoteCandidate record shape",
        "PromotionPrompt record shape",
        "PromotionDecision record shape",
        "Evidence threshold",
        "Jaccard token similarity >= 0.6",
        "agent_policy_for(scope)",
        "pending_candidates(scope)",
        "audit_trail_for(durable_record_id)",
        "user_context:v<schema_version>:candidate:<blake3(normalized_proposed_rule_text || canonical_scope || earliest_supporting_observation_id)>",
    ] {
        assert!(
            schema.contains(needle),
            "user-context schema must document `{needle}`"
        );
    }

    for path in [
        "README.md",
        "docs/prd/0000-egregore-vision.md",
        "docs/schema/agent-memory.md",
        "docs/plans/2026-05-17-egregore-daemon-design.md",
    ] {
        let text = read_repo_text(path);
        assert!(
            text.contains("docs/schema/user-context.md") || text.contains("user-context.md"),
            "{path} must link to docs/schema/user-context.md"
        );
    }
}

#[test]
fn user_context_edge_registry_rows_are_documented() {
    let registry = read_repo_text("docs/schema/agent-memory.md");
    for needle in [
        "| `PROPOSED_BY` | `user_context` | `agent_memory` | `PromoteCandidate` | `Observation`, `AgentTurn`, `Decision` | many:many | yes |",
        "| `PROMPTED_FOR` | `user_context` | `user_context` | `PromotionPrompt` | `PromoteCandidate` | many:1 | no |",
        "| `DECIDED_ON` | `user_context` | `user_context` | `PromotionDecision` | `PromoteCandidate` | many:1 | no |",
        "| `MATERIALIZED_AS` | `user_context` | `user_context` | `PromotionDecision` | `Preference`, `WorkflowRule`, `NamingDecision`, `Constraint` | many:1 | no |",
        "| `REVOKED_BY` | `user_context` | `user_context` | `Preference`, `WorkflowRule`, `NamingDecision`, `Constraint` | `PromotionDecision` | many:1 | no |",
        "| `CONTRADICTS` | `user_context` | `user_context` | `PromoteCandidate` | `Preference`, `WorkflowRule` | many:many | yes |",
        "| `SCOPED_TO_REPO` | `user_context` | `codegraph` | `Preference`, `WorkflowRule`, `NamingDecision`, `Constraint` | `Repository` | many:1 | no |",
    ] {
        assert!(
            registry.contains(needle),
            "agent-memory edge registry must contain exact user-context row: {needle}"
        );
    }
}

#[test]
fn user_context_stable_ids_are_idempotent_for_same_candidate_inputs() {
    let first = user_context_stable_id(&[
        "candidate",
        "use thiserror for library errors",
        "{\"repo\":null,\"path_glob\":null,\"language\":\"rust\",\"lifecycle_phase\":null}",
        "agent_memory:v1:obs-1",
    ]);
    let second = user_context_stable_id(&[
        "candidate",
        "use thiserror for library errors",
        "{\"repo\":null,\"path_glob\":null,\"language\":\"rust\",\"lifecycle_phase\":null}",
        "agent_memory:v1:obs-1",
    ]);

    assert_eq!(first, second);
    assert!(
        first.starts_with("user_context:v1:"),
        "candidate IDs must use the user_context:v1: prefix, got {first}"
    );
}

#[test]
fn promote_candidate_with_insufficient_evidence_is_rejected() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_observations(
        &data_dir,
        &[(
            "agent_memory:v1:obs-1",
            "session-a",
            "Prefer thiserror for library errors.",
        )],
    );
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "issue-19-insufficient-evidence",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "issue-19-insufficient-evidence",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": {
                "records": [promote_candidate_json(
                    "user_context:v1:candidate-insufficient",
                    "Use thiserror for library errors.",
                    &["agent_memory:v1:obs-1"],
                    None
                )]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "candidate below the evidence threshold should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "insufficient_promotion_evidence",
        "thin candidates must use the documented daemon code, got {body}"
    );

    daemon.stop();
}

#[test]
fn promote_candidate_counts_unique_supporting_evidence_for_threshold() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_promotion_evidence(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "promotion-duplicate-supporting-evidence",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "promotion-duplicate-supporting-evidence",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": {
                "records": [promote_candidate_json(
                    "user_context:v1:candidate-duplicate-supporting-evidence",
                    "Use thiserror for library errors.",
                    &[
                        "agent_memory:v1:obs-1",
                        "agent_memory:v1:obs-2",
                        "agent_memory:v1:obs-2",
                    ],
                    None
                )]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "duplicated supporting evidence must not satisfy the evidence threshold, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "insufficient_promotion_evidence",
        "duplicate evidence threshold failure should use documented code, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("unique supporting observations")),
        "duplicate evidence rejection should explain unique evidence count, got {body}"
    );

    daemon.stop();
}

#[test]
fn promote_candidate_supporting_evidence_accepts_agent_turn_and_decision_targets() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_memory_nodes(
        &data_dir,
        &[
            (
                "agent_memory:v1:obs-support",
                NodeKind::Observation,
                "session-a",
                "Use thiserror for library errors.",
            ),
            (
                "agent_memory:v1:turn-support",
                NodeKind::AgentTurn,
                "session-b",
                "AgentTurn with preference-shaped correction.",
            ),
            (
                "agent_memory:v1:decision-support",
                NodeKind::Decision,
                "session-c",
                "Decision with preference-shaped correction.",
            ),
        ],
    );
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "issue-19-rich-evidence-targets",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "issue-19-rich-evidence-targets",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": {
                "records": [promote_candidate_json(
                    "user_context:v1:candidate-rich-evidence",
                    "Use thiserror for library errors.",
                    &[
                        "agent_memory:v1:obs-support",
                        "agent_memory:v1:turn-support",
                        "agent_memory:v1:decision-support",
                    ],
                    None
                )]
            }
        }),
    );

    assert!(
        response.starts_with("HTTP/1.1 200"),
        "supporting evidence may cite Observation, AgentTurn, or Decision nodes, got {response}"
    );

    daemon.stop();
}

#[test]
fn promote_candidate_requires_scope() {
    let mut candidate = promote_candidate_json(
        "user_context:v1:candidate-missing-scope",
        "Use thiserror for library errors.",
        &[
            "agent_memory:v1:obs-1",
            "agent_memory:v1:obs-2",
            "agent_memory:v1:obs-3",
        ],
        None,
    );
    candidate
        .as_object_mut()
        .expect("candidate fixture should be an object")
        .remove("scope");

    let response = ingest_user_context_records("candidate-missing-scope", &[candidate]);

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "PromoteCandidate without scope should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "missing_field",
        "missing candidate scope should use missing_field, got {body}"
    );
    assert_eq!(
        body["error"]["field"], "PromoteCandidate.scope",
        "missing candidate scope should name PromoteCandidate.scope, got {body}"
    );
}

#[test]
fn user_context_scope_validates_lifecycle_phase_enum() {
    let mut candidate = promote_candidate_json(
        "user_context:v1:candidate-invalid-lifecycle-phase",
        "Use thiserror for library errors.",
        &[
            "agent_memory:v1:obs-1",
            "agent_memory:v1:obs-2",
            "agent_memory:v1:obs-3",
        ],
        None,
    );
    candidate["scope"]["lifecycle_phase"] = serde_json::json!("pre_release");
    let candidate_response =
        ingest_user_context_records("candidate-invalid-lifecycle-phase", &[candidate]);
    assert!(
        !candidate_response.starts_with("HTTP/1.1 200"),
        "candidate scope.lifecycle_phase enum violation should be rejected, got {candidate_response}"
    );
    let candidate_body = response_json(&candidate_response);
    assert_eq!(
        candidate_body["error"]["code"], "bad_request",
        "candidate invalid lifecycle_phase should be a bad_request, got {candidate_body}"
    );
    assert!(
        candidate_body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("scope.lifecycle_phase")),
        "candidate invalid lifecycle_phase should name scope.lifecycle_phase, got {candidate_body}"
    );

    let mut records = approved_preference_records(
        "user_context:v1:candidate-durable-invalid-lifecycle",
        "user_context:v1:prompt-durable-invalid-lifecycle",
        "user_context:v1:decision-durable-invalid-lifecycle",
        "user_context:v1:preference-durable-invalid-lifecycle",
    );
    records[3]["scope"]["lifecycle_phase"] = serde_json::json!("pre_release");
    let durable_response = ingest_user_context_records("durable-invalid-lifecycle-phase", &records);
    assert!(
        !durable_response.starts_with("HTTP/1.1 200"),
        "durable scope.lifecycle_phase enum violation should be rejected, got {durable_response}"
    );
    let durable_body = response_json(&durable_response);
    assert_eq!(
        durable_body["error"]["code"], "bad_request",
        "durable invalid lifecycle_phase should be a bad_request, got {durable_body}"
    );
    assert!(
        durable_body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("scope.lifecycle_phase")),
        "durable invalid lifecycle_phase should name scope.lifecycle_phase, got {durable_body}"
    );
}

#[test]
fn promote_candidate_requires_contradicting_evidence_field() {
    let mut candidate = promote_candidate_json(
        "user_context:v1:candidate-missing-contradictions",
        "Use thiserror for library errors.",
        &[
            "agent_memory:v1:obs-1",
            "agent_memory:v1:obs-2",
            "agent_memory:v1:obs-3",
        ],
        None,
    );
    candidate
        .as_object_mut()
        .expect("candidate fixture should be an object")
        .remove("contradicting_evidence");

    let response = ingest_user_context_records("candidate-missing-contradictions", &[candidate]);

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "PromoteCandidate without contradicting_evidence should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "missing_field",
        "missing contradicting_evidence should use missing_field, got {body}"
    );
    assert_eq!(
        body["error"]["field"], "PromoteCandidate.contradicting_evidence",
        "missing field should name PromoteCandidate.contradicting_evidence, got {body}"
    );
}

#[test]
fn user_context_nodes_require_domain() {
    let mut candidate = promote_candidate_json(
        "user_context:v1:candidate-missing-domain",
        "Use thiserror for library errors.",
        &[
            "agent_memory:v1:obs-1",
            "agent_memory:v1:obs-2",
            "agent_memory:v1:obs-3",
        ],
        None,
    );
    candidate
        .as_object_mut()
        .expect("candidate fixture should be an object")
        .remove("domain");

    let response = ingest_user_context_records("candidate-missing-domain", &[candidate]);

    assert!(
        response.starts_with("HTTP/1.1 400"),
        "user-context node without domain should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "missing_field",
        "missing user-context domain should use missing_field, got {body}"
    );
    assert_eq!(
        body["error"]["field"], "domain",
        "missing user-context domain should name domain, got {body}"
    );
}

#[test]
fn user_context_nodes_require_valid_time_fields() {
    for (field, request_id) in [
        ("valid_time", "candidate-missing-valid-time"),
        ("valid_time_source", "candidate-missing-valid-time-source"),
    ] {
        let mut candidate = promote_candidate_json(
            &format!("user_context:v1:{request_id}"),
            "Use thiserror for library errors.",
            &[
                "agent_memory:v1:obs-1",
                "agent_memory:v1:obs-2",
                "agent_memory:v1:obs-3",
            ],
            None,
        );
        candidate
            .as_object_mut()
            .expect("candidate fixture should be an object")
            .remove(field);

        let response = ingest_user_context_records(request_id, &[candidate]);

        assert!(
            response.starts_with("HTTP/1.1 400"),
            "user-context node without {field} should be rejected, got {response}"
        );
        let body = response_json(&response);
        assert_eq!(
            body["error"]["code"], "missing_field",
            "missing {field} should use missing_field, got {body}"
        );
        assert_eq!(
            body["error"]["field"], field,
            "missing {field} should name {field}, got {body}"
        );
    }
}

#[test]
fn promote_candidate_contradicting_evidence_validates_link_semantics() {
    let cases = [
        (
            "wrong-relation",
            "user_context:v1:preference-contradiction-target-wrong-relation",
            "user_context",
            "PROPOSED_BY",
            "1.0",
        ),
        (
            "wrong-domain",
            "agent_memory:v1:obs-1",
            "agent_memory",
            "CONTRADICTS",
            "1.0",
        ),
        (
            "bad-confidence",
            "user_context:v1:preference-contradiction-target-bad-confidence",
            "user_context",
            "CONTRADICTS",
            "certain",
        ),
        (
            "wrong-target-kind",
            "user_context:v1:candidate-contradiction-wrong-target-kind",
            "user_context",
            "CONTRADICTS",
            "1.0",
        ),
    ];
    let mut accepted = Vec::new();

    for (suffix, target_id, target_domain, relation, confidence) in cases {
        let target_candidate_id = format!("user_context:v1:candidate-target-{suffix}");
        let target_prompt_id = format!("user_context:v1:prompt-target-{suffix}");
        let target_decision_id = format!("user_context:v1:decision-target-{suffix}");
        let target_preference_id =
            format!("user_context:v1:preference-contradiction-target-{suffix}");
        let candidate_id = format!("user_context:v1:candidate-contradiction-{suffix}");
        let mut candidate = promote_candidate_json(
            &candidate_id,
            "Stop applying the conflicting preference.",
            &[
                "agent_memory:v1:obs-4",
                "agent_memory:v1:obs-5",
                "agent_memory:v1:obs-6",
            ],
            None,
        );
        candidate["proposed_rule_kind"] = serde_json::json!("revocation");
        candidate["contradicting_evidence"] = serde_json::json!([{
            "target_record_id": if suffix == "wrong-target-kind" {
                candidate_id.as_str()
            } else {
                target_id
            },
            "target_domain": target_domain,
            "relation": relation,
            "confidence": confidence
        }]);

        let mut records = approved_preference_records(
            &target_candidate_id,
            &target_prompt_id,
            &target_decision_id,
            &target_preference_id,
        );
        records.push(candidate);
        let response =
            ingest_user_context_records(&format!("contradicting-evidence-{suffix}"), &records);

        if response.starts_with("HTTP/1.1 200") {
            accepted.push(suffix);
            continue;
        }
        let body = response_json(&response);
        assert_eq!(
            body["error"]["code"], "bad_request",
            "invalid contradicting evidence should be a bad_request, got {body}"
        );
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("PromoteCandidate.contradicting_evidence")),
            "invalid contradicting evidence should name the field, got {body}"
        );
    }

    assert!(
        accepted.is_empty(),
        "invalid contradicting_evidence cases were accepted: {accepted:?}"
    );
}

#[test]
fn promote_candidate_contradicting_evidence_synthesizes_edges() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_promotion_evidence(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let durable_id = "user_context:v1:preference-contradicts-edge-target";
    let mut records = approved_preference_records(
        "user_context:v1:candidate-contradicts-edge-target",
        "user_context:v1:prompt-contradicts-edge-target",
        "user_context:v1:decision-contradicts-edge-target",
        durable_id,
    );
    let contradicting_candidate_id = "user_context:v1:candidate-contradicts-edge-source";
    let mut contradicting_candidate = promote_candidate_json(
        contradicting_candidate_id,
        "Stop using thiserror for library errors.",
        &[
            "agent_memory:v1:obs-4",
            "agent_memory:v1:obs-5",
            "agent_memory:v1:obs-6",
        ],
        None,
    );
    contradicting_candidate["proposed_rule_kind"] = serde_json::json!("revocation");
    contradicting_candidate["contradicting_evidence"] = serde_json::json!([{
        "target_record_id": durable_id,
        "target_domain": "user_context",
        "relation": "CONTRADICTS",
        "confidence": "0.9"
    }]);
    records.push(contradicting_candidate);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "contradicting-evidence-synth-edge",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "contradicting-evidence-synth-edge",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": { "records": records }
        }),
    );

    assert!(
        response.starts_with("HTTP/1.1 200"),
        "candidate with valid contradicting evidence should ingest, got {response}"
    );
    daemon.stop();

    let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
    let stored = sink
        .read_all_records()
        .expect("read_all_records should succeed");
    assert!(
        stored.iter().any(|record| {
            matches!(
                record,
                GraphRecord::Edge {
                    label: EdgeLabel::Contradicts,
                    source,
                    target,
                    ..
                } if source == contradicting_candidate_id && target == durable_id
            )
        }),
        "contradicting_evidence should synthesize a traversable CONTRADICTS edge"
    );
}

#[test]
fn direct_proposed_by_edges_accept_all_supported_evidence_target_kinds() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_memory_nodes(
        &data_dir,
        &[
            (
                "agent_memory:v1:obs-direct-support",
                NodeKind::Observation,
                "session-a",
                "Use thiserror for library errors.",
            ),
            (
                "agent_memory:v1:turn-direct-support",
                NodeKind::AgentTurn,
                "session-b",
                "AgentTurn with preference-shaped correction.",
            ),
            (
                "agent_memory:v1:decision-direct-support",
                NodeKind::Decision,
                "session-c",
                "Decision with preference-shaped correction.",
            ),
        ],
    );
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let candidate_id = "user_context:v1:candidate-direct-evidence-edge";

    let candidate_response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "seed-direct-proposed-by-candidate",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "seed-direct-proposed-by-candidate",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": {
                "records": [promote_candidate_json(
                    candidate_id,
                    "Use thiserror for library errors.",
                    &[
                        "agent_memory:v1:obs-direct-support",
                        "agent_memory:v1:turn-direct-support",
                        "agent_memory:v1:decision-direct-support",
                    ],
                    None
                )]
            }
        }),
    );
    assert!(
        candidate_response.starts_with("HTTP/1.1 200"),
        "seed candidate with supported evidence targets should be accepted, got {candidate_response}"
    );

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "direct-proposed-by-supported-targets",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "direct-proposed-by-supported-targets",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:01Z",
            "payload": {
                "records": [
                    user_context_edge_json(
                        "user_context:v1:explicit-proposed-by-observation",
                        "PROPOSED_BY",
                        candidate_id,
                        "agent_memory:v1:obs-direct-support",
                        Some("1.0"),
                    ),
                    user_context_edge_json(
                        "user_context:v1:explicit-proposed-by-agent-turn",
                        "PROPOSED_BY",
                        candidate_id,
                        "agent_memory:v1:turn-direct-support",
                        Some("1.0"),
                    ),
                    user_context_edge_json(
                        "user_context:v1:explicit-proposed-by-decision",
                        "PROPOSED_BY",
                        candidate_id,
                        "agent_memory:v1:decision-direct-support",
                        Some("1.0"),
                    )
                ]
            }
        }),
    );

    assert!(
        response.starts_with("HTTP/1.1 200"),
        "direct PROPOSED_BY edges should accept Observation, AgentTurn, and Decision targets, got {response}"
    );

    daemon.stop();
}

#[test]
fn agent_memory_edges_reject_user_context_only_labels() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_memory_nodes(
        &data_dir,
        &[
            (
                "agent_memory:v1:user-context-label-source",
                NodeKind::AgentSession,
                "session-a",
                "AgentSession used as malformed edge source.",
            ),
            (
                "agent_memory:v1:user-context-label-target",
                NodeKind::AgentTurn,
                "session-a",
                "AgentTurn used as malformed edge target.",
            ),
        ],
    );
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "agent-memory-user-context-label-edge",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "agent-memory-user-context-label-edge",
            "domain": "agent_memory",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "edge",
                    "id": "agent_memory:v1:malformed-prompted-for-edge",
                    "schema_version": AGENT_MEMORY_SCHEMA_VERSION,
                    "label": "PROMPTED_FOR",
                    "source": "agent_memory:v1:user-context-label-source",
                    "target": "agent_memory:v1:user-context-label-target",
                    "summary": "Malformed user-context relation in agent-memory edge envelope"
                }]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "agent-memory edge should reject user-context-only label, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "user-context-only agent-memory edge should fail with bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("user-context-only")),
        "error should explain that the label is user-context-only, got {body}"
    );

    daemon.stop();
}

/// Issue #333: `MERGED_AS` is a project-only edge label (Task→Commit). An
/// agent-memory edge that carries it must be rejected, exactly like every other
/// project-only label (`TOUCHES_FILE`, `EXTERNAL_HANDLE`, ...).
#[test]
fn agent_memory_edges_reject_merged_as_label() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_memory_nodes(
        &data_dir,
        &[
            (
                "agent_memory:v1:merged-as-label-source",
                NodeKind::AgentSession,
                "session-a",
                "AgentSession used as malformed edge source.",
            ),
            (
                "agent_memory:v1:merged-as-label-target",
                NodeKind::AgentTurn,
                "session-a",
                "AgentTurn used as malformed edge target.",
            ),
        ],
    );
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "agent-memory-merged-as-label-edge",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "agent-memory-merged-as-label-edge",
            "domain": "agent_memory",
            "created_at": "2026-07-10T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "edge",
                    "id": "agent_memory:v1:malformed-merged-as-edge",
                    "schema_version": AGENT_MEMORY_SCHEMA_VERSION,
                    "label": "MERGED_AS",
                    "source": "agent_memory:v1:merged-as-label-source",
                    "target": "agent_memory:v1:merged-as-label-target",
                    "summary": "Malformed project-only relation in agent-memory edge envelope"
                }]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "agent-memory edge should reject the project-only MERGED_AS label, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "project-only agent-memory edge should fail with bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("project-only")),
        "error should explain that the label is project-only, got {body}"
    );

    daemon.stop();
}

#[test]
fn non_user_context_nodes_reject_user_context_fields() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "agent-memory-user-context-field-leak",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "agent-memory-user-context-field-leak",
            "domain": "agent_memory",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "agent_memory:v1:turn-with-user-context-fields",
                    "kind": "AgentTurn",
                    "schema_version": AGENT_MEMORY_SCHEMA_VERSION,
                    "domain": "agent_memory",
                    "agent_id": "test-agent",
                    "agent_kind": "codex",
                    "session_id": "session-a",
                    "observed_at": "2026-05-24T00:00:00Z",
                    "ingested_at": "2026-05-24T00:00:00Z",
                    "valid_time": "2026-05-24T00:00:00Z",
                    "valid_time_source": "observation_observed_at",
                    "proposed_rule_kind": "preference",
                    "summary": "Agent-memory node with leaked user-context fields"
                }]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "non-user-context node must reject flattened user-context fields, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "leaked user-context fields should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("user-context fields")),
        "error should explain that user-context fields are domain-local, got {body}"
    );

    daemon.stop();
}

#[test]
fn durable_user_context_without_approval_is_rejected() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "issue-19-unapproved-durable",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "issue-19-unapproved-durable",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": { "records": [preference_json("user_context:v1:preference-unapproved", None)] }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "durable preference without approval should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "unapproved_durable_user_context",
        "unapproved durable records must use the documented daemon code, got {body}"
    );

    daemon.stop();
}

#[test]
fn promotion_decision_prompt_must_match_decided_candidate() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_promotion_evidence(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let candidate_a = "user_context:v1:candidate-decision-a";
    let candidate_b = "user_context:v1:candidate-prompt-b";
    let prompt_for_b = "user_context:v1:prompt-for-b";
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "decision-prompt-candidate-mismatch",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "decision-prompt-candidate-mismatch",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": {
                "records": [
                    promote_candidate_json(candidate_a, "Use thiserror for library errors.", &[
                        "agent_memory:v1:obs-1",
                        "agent_memory:v1:obs-2",
                        "agent_memory:v1:obs-3",
                    ], None),
                    promote_candidate_json(candidate_b, "Prefer thiserror in library crates.", &[
                        "agent_memory:v1:obs-4",
                        "agent_memory:v1:obs-5",
                        "agent_memory:v1:obs-6",
                    ], None),
                    promotion_prompt_json(prompt_for_b, candidate_b),
                    promotion_decision_json(
                        "user_context:v1:decision-for-a-with-prompt-b",
                        candidate_a,
                        prompt_for_b,
                        "rejected",
                        None,
                    )
                ]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "decision must not reference a prompt issued for another candidate, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "candidate/prompt mismatch should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("PromotionDecision.prompt_id")),
        "candidate/prompt mismatch should name PromotionDecision.prompt_id, got {body}"
    );

    daemon.stop();
}

#[test]
fn revocation_decision_rejects_edited_approval_outcome() {
    let mut records = approved_revocation_records(
        "user_context:v1:candidate-edited-revocation",
        "user_context:v1:prompt-edited-revocation",
        "user_context:v1:decision-edited-revocation",
        "user_context:v1:preference-edited-revocation",
    );
    records[2]["outcome"] = serde_json::json!("edited_then_approved");
    records[2]["edited_rule_text"] = serde_json::json!("Revoke after operator edit.");

    let response = ingest_user_context_records("edited-revocation-rejected", &records);

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "revocation decisions must not use edited_then_approved, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "edited revocation should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"].as_str().is_some_and(|message| {
            message.contains("PromotionDecision.outcome") && message.contains("revocation")
        }),
        "edited revocation rejection should name outcome and revocation semantics, got {body}"
    );
}

#[test]
fn approved_promotion_decision_requires_materialized_target() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_promotion_evidence(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let candidate_id = "user_context:v1:candidate-missing-materialized-target";
    let prompt_id = "user_context:v1:prompt-missing-materialized-target";
    let decision_id = "user_context:v1:decision-missing-materialized-target";
    let missing_durable_id = "user_context:v1:preference-missing-materialized-target";

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "decision-missing-materialized-target",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "decision-missing-materialized-target",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": {
                "records": [
                    promote_candidate_json(
                        candidate_id,
                        "Use thiserror for library errors.",
                        &[
                            "agent_memory:v1:obs-1",
                            "agent_memory:v1:obs-2",
                            "agent_memory:v1:obs-3",
                        ],
                        None
                    ),
                    promotion_prompt_json(prompt_id, candidate_id),
                    promotion_decision_json(
                        decision_id,
                        candidate_id,
                        prompt_id,
                        "approved",
                        Some(missing_durable_id)
                    )
                ]
            }
        }),
    );

    assert!(
        response.starts_with("HTTP/1.1 422"),
        "approved decision with missing materialized target should be rejected before write, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "unresolved_evidence_target",
        "missing materialized target should use unresolved_evidence_target, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("PromotionDecision.materialized_record_id")),
        "missing materialized target should name PromotionDecision.materialized_record_id, got {body}"
    );

    daemon.stop();
    let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
    let stored = sink
        .read_all_records()
        .expect("read_all_records should succeed");
    assert!(
        stored.iter().all(|record| {
            !matches!(
                record,
                GraphRecord::Node { id, .. }
                    if id == candidate_id || id == prompt_id || id == decision_id
            )
        }),
        "pre-validation failure must not leave a partial approval audit chain"
    );
}

#[test]
fn direct_prompted_for_edge_must_match_prompt_candidate() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_promotion_evidence(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let candidate_a = "user_context:v1:candidate-prompted-edge-a";
    let candidate_b = "user_context:v1:candidate-prompted-edge-b";
    let prompt_a = "user_context:v1:prompt-prompted-edge-a";
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "direct-prompted-for-target-mismatch",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "direct-prompted-for-target-mismatch",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": {
                "records": [
                    promote_candidate_json(candidate_a, "Use thiserror for library errors.", &[
                        "agent_memory:v1:obs-1",
                        "agent_memory:v1:obs-2",
                        "agent_memory:v1:obs-3",
                    ], None),
                    promote_candidate_json(candidate_b, "Prefer thiserror in library crates.", &[
                        "agent_memory:v1:obs-4",
                        "agent_memory:v1:obs-5",
                        "agent_memory:v1:obs-6",
                    ], None),
                    promotion_prompt_json(prompt_a, candidate_a),
                    user_context_edge_json(
                        "user_context:v1:explicit-prompted-for-wrong-candidate",
                        "PROMPTED_FOR",
                        prompt_a,
                        candidate_b,
                        None,
                    )
                ]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "PROMPTED_FOR edge target must match PromotionPrompt.candidate_id, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "PROMPTED_FOR payload mismatch should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("PromotionPrompt.candidate_id")),
        "PROMPTED_FOR mismatch should name PromotionPrompt.candidate_id, got {body}"
    );

    daemon.stop();
}

#[test]
fn direct_decided_on_edge_must_match_decision_candidate() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_promotion_evidence(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let candidate_a = "user_context:v1:candidate-decided-edge-a";
    let candidate_b = "user_context:v1:candidate-decided-edge-b";
    let prompt_a = "user_context:v1:prompt-decided-edge-a";
    let decision_id = "user_context:v1:decision-decided-edge-a";
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "direct-decided-on-target-mismatch",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "direct-decided-on-target-mismatch",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": {
                "records": [
                    promote_candidate_json(candidate_a, "Use thiserror for library errors.", &[
                        "agent_memory:v1:obs-1",
                        "agent_memory:v1:obs-2",
                        "agent_memory:v1:obs-3",
                    ], None),
                    promote_candidate_json(candidate_b, "Prefer thiserror in library crates.", &[
                        "agent_memory:v1:obs-4",
                        "agent_memory:v1:obs-5",
                        "agent_memory:v1:obs-6",
                    ], None),
                    promotion_prompt_json(prompt_a, candidate_a),
                    promotion_decision_json(decision_id, candidate_a, prompt_a, "rejected", None),
                    user_context_edge_json(
                        "user_context:v1:explicit-decided-on-wrong-candidate",
                        "DECIDED_ON",
                        decision_id,
                        candidate_b,
                        None,
                    )
                ]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "DECIDED_ON edge target must match PromotionDecision.candidate_id, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "DECIDED_ON payload mismatch should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("PromotionDecision.candidate_id")),
        "DECIDED_ON mismatch should name PromotionDecision.candidate_id, got {body}"
    );

    daemon.stop();
}

#[test]
fn direct_materialized_as_edge_must_match_decision_payload() {
    let mut records = approved_preference_records(
        "user_context:v1:candidate-materialized-edge-a",
        "user_context:v1:prompt-materialized-edge-a",
        "user_context:v1:decision-materialized-edge-a",
        "user_context:v1:preference-materialized-edge-a",
    );
    records.extend(approved_preference_records(
        "user_context:v1:candidate-materialized-edge-b",
        "user_context:v1:prompt-materialized-edge-b",
        "user_context:v1:decision-materialized-edge-b",
        "user_context:v1:preference-materialized-edge-b",
    ));
    records.push(user_context_edge_json(
        "user_context:v1:explicit-materialized-as-wrong-target",
        "MATERIALIZED_AS",
        "user_context:v1:decision-materialized-edge-a",
        "user_context:v1:preference-materialized-edge-b",
        None,
    ));

    let response = ingest_user_context_records("direct-materialized-as-target-mismatch", &records);

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "MATERIALIZED_AS target must match PromotionDecision.materialized_record_id, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "MATERIALIZED_AS payload mismatch should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("PromotionDecision.materialized_record_id")),
        "MATERIALIZED_AS mismatch should name PromotionDecision.materialized_record_id, got {body}"
    );
}

#[test]
fn direct_materialized_as_edge_requires_approval_outcome() {
    let mut records = approved_preference_records(
        "user_context:v1:candidate-materialized-edge-target",
        "user_context:v1:prompt-materialized-edge-target",
        "user_context:v1:decision-materialized-edge-target",
        "user_context:v1:preference-materialized-edge-target",
    );
    let rejected_candidate_id = "user_context:v1:candidate-materialized-rejected-source";
    let rejected_prompt_id = "user_context:v1:prompt-materialized-rejected-source";
    let rejected_decision_id = "user_context:v1:decision-materialized-rejected-source";
    records.push(promote_candidate_json(
        rejected_candidate_id,
        "Use thiserror for library errors.",
        &[
            "agent_memory:v1:obs-4",
            "agent_memory:v1:obs-5",
            "agent_memory:v1:obs-6",
        ],
        None,
    ));
    records.push(promotion_prompt_json(
        rejected_prompt_id,
        rejected_candidate_id,
    ));
    records.push(promotion_decision_json(
        rejected_decision_id,
        rejected_candidate_id,
        rejected_prompt_id,
        "rejected",
        None,
    ));
    records.push(user_context_edge_json(
        "user_context:v1:explicit-materialized-as-rejected-source",
        "MATERIALIZED_AS",
        rejected_decision_id,
        "user_context:v1:preference-materialized-edge-target",
        None,
    ));

    let response = ingest_user_context_records("direct-materialized-as-rejected-source", &records);

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "MATERIALIZED_AS edge must require an approved decision, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "MATERIALIZED_AS non-approval should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("PromotionDecision.outcome")),
        "MATERIALIZED_AS non-approval should name PromotionDecision.outcome, got {body}"
    );
}

#[test]
fn edited_approval_durable_rule_body_must_match_decision() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_promotion_evidence(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let candidate_id = "user_context:v1:candidate-edited-body";
    let prompt_id = "user_context:v1:prompt-edited-body";
    let decision_id = "user_context:v1:decision-edited-body";
    let durable_id = "user_context:v1:preference-edited-body";
    let mut decision = promotion_decision_json(
        decision_id,
        candidate_id,
        prompt_id,
        "edited_then_approved",
        Some(durable_id),
    );
    decision["edited_rule_text"] = serde_json::json!("Use anyhow for application errors.");

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "edited-approval-body-mismatch",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "edited-approval-body-mismatch",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": {
                "records": [
                    promote_candidate_json(candidate_id, "Prefer thiserror for library errors.", &[
                        "agent_memory:v1:obs-1",
                        "agent_memory:v1:obs-2",
                        "agent_memory:v1:obs-3",
                    ], None),
                    promotion_prompt_json(prompt_id, candidate_id),
                    decision,
                    preference_json(durable_id, Some(decision_id))
                ]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "durable rule body must match edited approval text, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "edited approval body mismatch should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("PromotionDecision.edited_rule_text")),
        "edited approval body mismatch should name PromotionDecision.edited_rule_text, got {body}"
    );

    daemon.stop();
}

#[test]
fn approved_durable_rule_body_must_match_candidate_proposal() {
    let mut records = approved_preference_records(
        "user_context:v1:candidate-approved-body",
        "user_context:v1:prompt-approved-body",
        "user_context:v1:decision-approved-body",
        "user_context:v1:preference-approved-body",
    );
    records[0]["proposed_rule_text"] = serde_json::json!("Use anyhow for application errors.");

    let response = ingest_user_context_records("approved-body-mismatch", &records);

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "durable rule body must match approved candidate proposal, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "approved body mismatch should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("PromoteCandidate.proposed_rule_text")),
        "approved body mismatch should name PromoteCandidate.proposed_rule_text, got {body}"
    );
}

#[test]
fn durable_active_from_must_equal_approval_decided_at() {
    let mut records = approved_preference_records(
        "user_context:v1:candidate-active-from",
        "user_context:v1:prompt-active-from",
        "user_context:v1:decision-active-from",
        "user_context:v1:preference-active-from",
    );
    records[3]["active_from"] = serde_json::json!("2026-05-24T00:01:30Z");

    let response = ingest_user_context_records("durable-active-from-mismatch", &records);

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "durable active_from must equal approval decision time, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "active_from mismatch should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("durable.active_from")),
        "active_from mismatch should name durable.active_from, got {body}"
    );
}

#[test]
fn durable_active_from_accepts_equivalent_rfc3339_instant() {
    let mut records = approved_preference_records(
        "user_context:v1:candidate-active-from-equivalent",
        "user_context:v1:prompt-active-from-equivalent",
        "user_context:v1:decision-active-from-equivalent",
        "user_context:v1:preference-active-from-equivalent",
    );
    records[3]["active_from"] = serde_json::json!("2026-05-24T00:00:30+00:00");

    let response = ingest_user_context_records("durable-active-from-equivalent", &records);

    assert!(
        response.starts_with("HTTP/1.1 200"),
        "durable active_from should compare by RFC3339 instant, got {response}"
    );
}

#[test]
fn durable_user_context_requires_scope() {
    let mut records = approved_preference_records(
        "user_context:v1:candidate-durable-scope",
        "user_context:v1:prompt-durable-scope",
        "user_context:v1:decision-durable-scope",
        "user_context:v1:preference-durable-scope",
    );
    records[3]
        .as_object_mut()
        .expect("durable preference fixture should be an object")
        .remove("scope");

    let response = ingest_user_context_records("durable-missing-scope", &records);

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "durable user-context record without scope should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "missing_field",
        "missing durable scope should use missing_field, got {body}"
    );
    assert_eq!(
        body["error"]["field"], "durable.scope",
        "missing durable scope should name durable.scope, got {body}"
    );
}

#[test]
fn durable_rule_rejects_mismatched_proposed_rule_kind() {
    for (kind, expected_rule_kind, mismatched_rule_kind, suffix) in [
        ("Preference", "preference", "workflow_rule", "preference"),
        ("WorkflowRule", "workflow_rule", "preference", "workflow"),
    ] {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("store");
        seed_promotion_evidence(&data_dir);
        let mut daemon = start_daemon(&data_dir);
        let metadata = read_metadata(&data_dir);
        let candidate_id = format!("user_context:v1:candidate-kind-{suffix}");
        let prompt_id = format!("user_context:v1:prompt-kind-{suffix}");
        let decision_id = format!("user_context:v1:decision-kind-{suffix}");
        let durable_id = format!("user_context:v1:durable-kind-{suffix}");
        let mut candidate = promote_candidate_json(
            &candidate_id,
            "Use thiserror for library errors.",
            &[
                "agent_memory:v1:obs-1",
                "agent_memory:v1:obs-2",
                "agent_memory:v1:obs-3",
            ],
            None,
        );
        candidate["proposed_rule_kind"] = serde_json::json!(expected_rule_kind);

        let response = http_json(
            &metadata,
            "POST",
            "/v1/records/ingest",
            &serde_json::json!({
                "request_id": format!("durable-kind-mismatch-{suffix}"),
                "agent_id": "test-agent",
                "session_id": "test-session",
                "idempotency_key": format!("durable-kind-mismatch-{suffix}"),
                "domain": "user_context",
                "created_at": "2026-05-24T00:00:00Z",
                "payload": {
                    "records": [
                        candidate,
                        promotion_prompt_json(&prompt_id, &candidate_id),
                        promotion_decision_json(
                            &decision_id,
                            &candidate_id,
                            &prompt_id,
                            "approved",
                            Some(&durable_id),
                        ),
                        durable_rule_json(
                            kind,
                            &durable_id,
                            &decision_id,
                            mismatched_rule_kind,
                        )
                    ]
                }
            }),
        );

        assert!(
            !response.starts_with("HTTP/1.1 200"),
            "{kind} must reject proposed_rule_kind={mismatched_rule_kind}, got {response}"
        );
        let body = response_json(&response);
        assert_eq!(
            body["error"]["code"], "bad_request",
            "{kind} proposed_rule_kind mismatch should be a bad_request, got {body}"
        );
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("durable.proposed_rule_kind")),
            "{kind} proposed_rule_kind mismatch should name durable.proposed_rule_kind, got {body}"
        );

        daemon.stop();
    }
}

#[test]
fn approved_durable_rejects_mismatched_candidate_rule_kind() {
    let mut records = approved_preference_records(
        "user_context:v1:candidate-approved-kind-mismatch",
        "user_context:v1:prompt-approved-kind-mismatch",
        "user_context:v1:decision-approved-kind-mismatch",
        "user_context:v1:preference-approved-kind-mismatch",
    );
    records[0]["proposed_rule_kind"] = serde_json::json!("workflow_rule");

    let response = ingest_user_context_records("approved-candidate-kind-mismatch", &records);

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "approved Preference must reject a non-revocation kind mismatch, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "candidate/durable kind mismatch should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("PromoteCandidate.proposed_rule_kind")),
        "candidate/durable kind mismatch should name PromoteCandidate.proposed_rule_kind, got {body}"
    );
}

#[test]
fn approved_revocation_deactivates_durable_and_synthesizes_revoked_by() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_promotion_evidence(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let decision_id = "user_context:v1:decision-approved-revocation";
    let durable_id = "user_context:v1:preference-approved-revocation";
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "approved-revocation-synthesizes-revoked-by",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "approved-revocation-synthesizes-revoked-by",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": {
                "records": approved_revocation_records(
                    "user_context:v1:candidate-approved-revocation",
                    "user_context:v1:prompt-approved-revocation",
                    decision_id,
                    durable_id,
                )
            }
        }),
    );

    assert!(
        response.starts_with("HTTP/1.1 200"),
        "approved revocation should deactivate the durable record, got {response}"
    );
    daemon.stop();

    let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
    let stored = sink
        .read_all_records()
        .expect("read_all_records should succeed");
    assert!(
        stored.iter().any(|record| {
            matches!(
                record,
                GraphRecord::Edge {
                    label: EdgeLabel::RevokedBy,
                    source,
                    target,
                    ..
                } if source == durable_id && target == decision_id
            )
        }),
        "approved revocation should synthesize durable -> decision REVOKED_BY"
    );
    assert!(
        stored.iter().all(|record| {
            !matches!(
                record,
                GraphRecord::Edge {
                    label: EdgeLabel::MaterializedAs,
                    source,
                    target,
                    ..
                } if source == decision_id && target == durable_id
            )
        }),
        "approved revocation must not synthesize decision -> durable MATERIALIZED_AS"
    );
}

#[test]
fn direct_materialized_as_edge_rejects_revocation_decisions() {
    let mut records = approved_revocation_records(
        "user_context:v1:candidate-explicit-revocation-materialized",
        "user_context:v1:prompt-explicit-revocation-materialized",
        "user_context:v1:decision-explicit-revocation-materialized",
        "user_context:v1:preference-explicit-revocation-materialized",
    );
    records.push(user_context_edge_json(
        "user_context:v1:explicit-materialized-as-revocation",
        "MATERIALIZED_AS",
        "user_context:v1:decision-explicit-revocation-materialized",
        "user_context:v1:preference-explicit-revocation-materialized",
        None,
    ));

    let response =
        ingest_user_context_records("direct-materialized-as-revocation-decision", &records);

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "revocation decisions must use REVOKED_BY rather than MATERIALIZED_AS, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "MATERIALIZED_AS revocation edge should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("revocation")),
        "MATERIALIZED_AS revocation edge should explain revocation semantics, got {body}"
    );
}

#[test]
fn direct_revoked_by_edge_requires_revocation_decision_for_source() {
    let mut records = approved_preference_records(
        "user_context:v1:candidate-explicit-false-revocation",
        "user_context:v1:prompt-explicit-false-revocation",
        "user_context:v1:decision-explicit-false-revocation",
        "user_context:v1:preference-explicit-false-revocation",
    );
    records.push(user_context_edge_json(
        "user_context:v1:explicit-revoked-by-non-revocation",
        "REVOKED_BY",
        "user_context:v1:preference-explicit-false-revocation",
        "user_context:v1:decision-explicit-false-revocation",
        None,
    ));

    let response = ingest_user_context_records("direct-revoked-by-non-revocation", &records);

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "REVOKED_BY edge must reference an approved revocation decision for the source, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "false REVOKED_BY edge should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("revocation")),
        "false REVOKED_BY edge should explain revocation semantics, got {body}"
    );
}

#[test]
fn direct_revoked_by_edge_requires_approved_revocation_decision() {
    let mut records = approved_preference_records(
        "user_context:v1:candidate-explicit-revoked-target",
        "user_context:v1:prompt-explicit-revoked-target",
        "user_context:v1:decision-explicit-revoked-target",
        "user_context:v1:preference-explicit-revoked-target",
    );
    let revocation_candidate_id = "user_context:v1:candidate-rejected-revocation-edge";
    let revocation_prompt_id = "user_context:v1:prompt-rejected-revocation-edge";
    let revocation_decision_id = "user_context:v1:decision-rejected-revocation-edge";
    let mut revocation_candidate = promote_candidate_json(
        revocation_candidate_id,
        "Revoke the preference to use thiserror for library errors.",
        &[
            "agent_memory:v1:obs-4",
            "agent_memory:v1:obs-5",
            "agent_memory:v1:obs-6",
        ],
        None,
    );
    revocation_candidate["proposed_rule_kind"] = serde_json::json!("revocation");
    records.push(revocation_candidate);
    records.push(promotion_prompt_json(
        revocation_prompt_id,
        revocation_candidate_id,
    ));
    records.push(promotion_decision_json(
        revocation_decision_id,
        revocation_candidate_id,
        revocation_prompt_id,
        "rejected",
        None,
    ));
    records.push(user_context_edge_json(
        "user_context:v1:explicit-revoked-by-rejected-decision",
        "REVOKED_BY",
        "user_context:v1:preference-explicit-revoked-target",
        revocation_decision_id,
        None,
    ));

    let response = ingest_user_context_records("direct-revoked-by-rejected-decision", &records);

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "REVOKED_BY edge must require an approved revocation decision, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "rejected REVOKED_BY edge should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("PromotionDecision.outcome")),
        "rejected REVOKED_BY edge should name PromotionDecision.outcome, got {body}"
    );
}

#[test]
fn direct_scoped_to_repo_edge_must_match_durable_scope_repo() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_promotion_evidence(&data_dir);
    let expected_repo = stable_id(&["repository", "operator-override", "repo-scope-expected"]);
    let wrong_repo = stable_id(&["repository", "operator-override", "repo-scope-wrong"]);
    seed_repository_nodes(
        &data_dir,
        &[
            (&expected_repo, "repo-scope-expected"),
            (&wrong_repo, "repo-scope-wrong"),
        ],
    );
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let durable_id = "user_context:v1:preference-scoped-repo-edge";
    let mut records = approved_preference_records(
        "user_context:v1:candidate-scoped-repo-edge",
        "user_context:v1:prompt-scoped-repo-edge",
        "user_context:v1:decision-scoped-repo-edge",
        durable_id,
    );
    records[3]["scope"]["repo"] = serde_json::json!(expected_repo);
    records.push(user_context_edge_json(
        "user_context:v1:explicit-scoped-to-wrong-repo",
        "SCOPED_TO_REPO",
        durable_id,
        &wrong_repo,
        None,
    ));

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "direct-scoped-to-repo-target-mismatch",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "direct-scoped-to-repo-target-mismatch",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": { "records": records }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "SCOPED_TO_REPO target must match durable scope.repo, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "SCOPED_TO_REPO payload mismatch should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("scope.repo")),
        "SCOPED_TO_REPO mismatch should name scope.repo, got {body}"
    );

    daemon.stop();
}

#[test]
fn workflow_rule_requires_triggers_and_action_summary() {
    for (missing_field, suffix) in [
        ("triggers", "missing-triggers"),
        ("action_summary", "missing-action-summary"),
    ] {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("store");
        seed_promotion_evidence(&data_dir);
        let mut daemon = start_daemon(&data_dir);
        let metadata = read_metadata(&data_dir);
        let candidate_id = format!("user_context:v1:candidate-workflow-{suffix}");
        let prompt_id = format!("user_context:v1:prompt-workflow-{suffix}");
        let decision_id = format!("user_context:v1:decision-workflow-{suffix}");
        let durable_id = format!("user_context:v1:workflow-rule-{suffix}");
        let mut candidate = promote_candidate_json(
            &candidate_id,
            "Run cargo test before opening a PR.",
            &[
                "agent_memory:v1:obs-1",
                "agent_memory:v1:obs-2",
                "agent_memory:v1:obs-3",
            ],
            None,
        );
        candidate["proposed_rule_kind"] = serde_json::json!("workflow_rule");
        let mut workflow_rule =
            durable_rule_json("WorkflowRule", &durable_id, &decision_id, "workflow_rule");
        workflow_rule
            .as_object_mut()
            .expect("WorkflowRule fixture should be an object")
            .remove(missing_field);

        let response = http_json(
            &metadata,
            "POST",
            "/v1/records/ingest",
            &serde_json::json!({
                "request_id": format!("workflow-rule-required-{suffix}"),
                "agent_id": "test-agent",
                "session_id": "test-session",
                "idempotency_key": format!("workflow-rule-required-{suffix}"),
                "domain": "user_context",
                "created_at": "2026-05-24T00:00:00Z",
                "payload": {
                    "records": [
                        candidate,
                        promotion_prompt_json(&prompt_id, &candidate_id),
                        promotion_decision_json(
                            &decision_id,
                            &candidate_id,
                            &prompt_id,
                            "approved",
                            Some(&durable_id),
                        ),
                        workflow_rule
                    ]
                }
            }),
        );

        assert!(
            !response.starts_with("HTTP/1.1 200"),
            "WorkflowRule missing {missing_field} should be rejected, got {response}"
        );
        let body = response_json(&response);
        assert_eq!(
            body["error"]["code"], "missing_field",
            "WorkflowRule missing {missing_field} should use missing_field, got {body}"
        );
        assert_eq!(
            body["error"]["field"],
            format!("WorkflowRule.{missing_field}"),
            "WorkflowRule missing {missing_field} should name the missing field, got {body}"
        );

        daemon.stop();
    }
}

#[test]
fn workflow_rule_rejects_unknown_trigger_values() {
    let candidate_id = "user_context:v1:candidate-workflow-trigger";
    let prompt_id = "user_context:v1:prompt-workflow-trigger";
    let decision_id = "user_context:v1:decision-workflow-trigger";
    let durable_id = "user_context:v1:workflow-trigger";
    let mut candidate = promote_candidate_json(
        candidate_id,
        "Use thiserror for library errors.",
        &[
            "agent_memory:v1:obs-1",
            "agent_memory:v1:obs-2",
            "agent_memory:v1:obs-3",
        ],
        None,
    );
    candidate["proposed_rule_kind"] = serde_json::json!("workflow_rule");
    let mut workflow_rule =
        durable_rule_json("WorkflowRule", durable_id, decision_id, "workflow_rule");
    workflow_rule["triggers"] = serde_json::json!(["pre_push"]);

    let response = ingest_user_context_records(
        "workflow-rule-invalid-trigger",
        &[
            candidate,
            promotion_prompt_json(prompt_id, candidate_id),
            promotion_decision_json(
                decision_id,
                candidate_id,
                prompt_id,
                "approved",
                Some(durable_id),
            ),
            workflow_rule,
        ],
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "WorkflowRule with an unknown trigger should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "unknown trigger should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("WorkflowRule.triggers")),
        "unknown trigger rejection should name WorkflowRule.triggers, got {body}"
    );
}

#[test]
fn naming_decision_requires_alternatives_rejected() {
    let candidate_id = "user_context:v1:candidate-naming-alternatives";
    let prompt_id = "user_context:v1:prompt-naming-alternatives";
    let decision_id = "user_context:v1:decision-naming-alternatives";
    let durable_id = "user_context:v1:naming-alternatives";
    let mut candidate = promote_candidate_json(
        candidate_id,
        "ResultAlias",
        &[
            "agent_memory:v1:obs-1",
            "agent_memory:v1:obs-2",
            "agent_memory:v1:obs-3",
        ],
        None,
    );
    candidate["proposed_rule_kind"] = serde_json::json!("naming_decision");
    let mut naming_decision = naming_decision_json(durable_id, decision_id);
    naming_decision
        .as_object_mut()
        .expect("NamingDecision fixture should be an object")
        .remove("alternatives_rejected");

    let response = ingest_user_context_records(
        "naming-decision-missing-alternatives",
        &[
            candidate,
            promotion_prompt_json(prompt_id, candidate_id),
            promotion_decision_json(
                decision_id,
                candidate_id,
                prompt_id,
                "approved",
                Some(durable_id),
            ),
            naming_decision,
        ],
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "NamingDecision without alternatives_rejected should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "missing_field",
        "missing alternatives_rejected should use missing_field, got {body}"
    );
    assert_eq!(
        body["error"]["field"], "NamingDecision.alternatives_rejected",
        "missing alternatives should name NamingDecision.alternatives_rejected, got {body}"
    );
}

#[test]
fn naming_decision_validates_entity_kind_enum() {
    let candidate_id = "user_context:v1:candidate-naming-entity-kind";
    let prompt_id = "user_context:v1:prompt-naming-entity-kind";
    let decision_id = "user_context:v1:decision-naming-entity-kind";
    let durable_id = "user_context:v1:naming-entity-kind";
    let mut candidate = promote_candidate_json(
        candidate_id,
        "ResultAlias",
        &[
            "agent_memory:v1:obs-1",
            "agent_memory:v1:obs-2",
            "agent_memory:v1:obs-3",
        ],
        None,
    );
    candidate["proposed_rule_kind"] = serde_json::json!("naming_decision");
    let mut naming_decision = naming_decision_json(durable_id, decision_id);
    naming_decision["entity_kind"] = serde_json::json!("namespace");

    let response = ingest_user_context_records(
        "naming-decision-invalid-entity-kind",
        &[
            candidate,
            promotion_prompt_json(prompt_id, candidate_id),
            promotion_decision_json(
                decision_id,
                candidate_id,
                prompt_id,
                "approved",
                Some(durable_id),
            ),
            naming_decision,
        ],
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "NamingDecision with an unknown entity_kind should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "unknown entity_kind should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("NamingDecision.entity_kind")),
        "unknown entity_kind rejection should name NamingDecision.entity_kind, got {body}"
    );
}

#[test]
fn compatible_candidate_after_recent_rejection_is_superseded_but_written() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_promotion_evidence(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let rejected_candidate_id = "user_context:v1:candidate-rejected";
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "issue-19-rejected-seed",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "issue-19-rejected-seed",
            "domain": "user_context",
            "created_at": "2026-05-24T00:00:00Z",
            "payload": {
                "records": [
                    promote_candidate_json(rejected_candidate_id, "Use thiserror for library errors.", &[
                        "agent_memory:v1:obs-1",
                        "agent_memory:v1:obs-2",
                        "agent_memory:v1:obs-3",
                    ], None),
                    promotion_prompt_json("user_context:v1:prompt-rejected", rejected_candidate_id),
                    promotion_decision_json("user_context:v1:decision-rejected", rejected_candidate_id, "user_context:v1:prompt-rejected", "rejected", None)
                ]
            }
        }),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "seed rejected candidate should be accepted, got {response}"
    );

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "issue-19-debounced-candidate",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "issue-19-debounced-candidate",
            "domain": "user_context",
            "created_at": "2026-05-24T00:01:00Z",
            "payload": {
                "records": [
                    promote_candidate_json("user_context:v1:candidate-debounced", "Use thiserror for library errors.", &[
                        "agent_memory:v1:obs-4",
                        "agent_memory:v1:obs-5",
                        "agent_memory:v1:obs-6",
                    ], Some(rejected_candidate_id))
                ]
            }
        }),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "debounced compatible candidate should still be written, got {response}"
    );

    let read = http_get_authed(&metadata, "/v1/records/user_context:v1:candidate-debounced");
    let body = response_json(&read);
    assert_eq!(
        body["result"]["record"]["superseded_by"], rejected_candidate_id,
        "debounced candidate must point at the rejected candidate, got {body}"
    );

    daemon.stop();
}

#[test]
fn project_graph_schema_doc_is_cross_linked_and_names_day_one_contract() {
    let schema = read_repo_text("docs/schema/project-graph.md");
    for needle in [
        "# Project-Graph Domain Schema - v1",
        "schema_version` = `1`",
        "intent-shaped, externally-anchored when possible",
        "Task record shape",
        "AcceptanceCriterion record shape",
        "ExternalLink record shape",
        "acceptance_criterion_missing_verification",
        "one AC per top-level checklist item under the `Acceptance Criteria` heading",
        "project:v<schema_version>:<blake3(domain || kind || source_kind || source_native_id || entity_kind_identity)>",
        "append-with-same-entity-id",
        "Product` | Long-lived product/repository initiative",
        "LocalTask` | Named in the PRD as a sibling of `GitHubIssue`",
    ] {
        assert!(
            schema.contains(needle),
            "project-graph schema must document `{needle}`"
        );
    }

    for path in [
        "README.md",
        "docs/prd/0000-egregore-vision.md",
        "docs/schema/agent-memory.md",
        "docs/schema/verification.md",
    ] {
        let text = read_repo_text(path);
        assert!(
            text.contains("docs/schema/project-graph.md") || text.contains("project-graph.md"),
            "{path} must link to docs/schema/project-graph.md"
        );
    }
}

#[test]
fn project_graph_edge_registry_rows_are_documented() {
    let registry = read_repo_text("docs/schema/agent-memory.md");
    for needle in [
        "| `REFERENCES_TASK` | `agent_memory` | `project` | `Observation`, `Decision`, `Failure`, `Lesson` | `Task` | many:many | no |",
        "| `CLOSES_ACCEPTANCE_CRITERION` | `project` | `verification` | `AcceptanceCriterion` | `Verification`, `CommandRun`, `TestRun` | many:1 | no |",
        "| `OWNED_BY_TASK` | `project` | `project` | `AcceptanceCriterion` | `Task` | many:1 | no |",
        "| `EXTERNAL_HANDLE` | `project` | `project` | `Task`, `AcceptanceCriterion` | `ExternalLink` | many:1 | no |",
        "| `TOUCHES_FILE` | `project` | `codegraph` | `Task` | `File` | many:many | no |",
        "| `MENTIONS_SYMBOL` | `project` | `codegraph` | `Task` | `Symbol` | many:many | yes |",
    ] {
        assert!(
            registry.contains(needle),
            "agent-memory edge registry must contain exact project row: {needle}"
        );
    }
}

#[test]
fn project_acceptance_criterion_verified_requires_verification_link() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-ac-missing-verification",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-ac-missing-verification-key",
            "domain": "project",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [
                    project_external_link_json(PROJECT_EXTERNAL_LINK_ID),
                    project_task_json(PROJECT_TASK_ID, "open", "2026-05-22T00:00:01Z"),
                    project_acceptance_criterion_json(
                        "project:v1:test-ac-missing-verification",
                        PROJECT_TASK_ID,
                        "verified",
                        None
                    )
                ]
            }
        }),
    );

    assert!(
        response.starts_with("HTTP/1.1 422"),
        "verified AC missing verification should be rejected with 422, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "acceptance_criterion_missing_verification",
        "verified AC missing verification must use documented error code, got {body}"
    );

    daemon.stop();
}

#[test]
fn project_acceptance_criterion_parent_must_exist() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-ac-missing-parent",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-ac-missing-parent-key",
            "domain": "project",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [
                    project_acceptance_criterion_json(
                        "project:v1:test-ac-missing-parent",
                        "project:v1:missing-task",
                        "unverified",
                        None
                    )
                ]
            }
        }),
    );

    assert!(
        response.starts_with("HTTP/1.1 422"),
        "AC with missing parent task should be rejected with 422, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "unresolved_evidence_target",
        "missing parent task must use unresolved_evidence_target, got {body}"
    );

    daemon.stop();
}

#[test]
fn project_acceptance_criterion_with_verification_synthesizes_edges() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let verification_id = "verification:v1:project-ac-verification";

    let seed_verification = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-seed-verification",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-seed-verification-key",
            "domain": "verification",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {"records": [verification_record_json(verification_id)]}
        }),
    );
    assert!(
        seed_verification.starts_with("HTTP/1.1 200"),
        "verification fixture should ingest, got {seed_verification}"
    );

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-ac-with-verification",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-ac-with-verification-key",
            "domain": "project",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [
                    project_external_link_json(PROJECT_EXTERNAL_LINK_ID),
                    project_task_json(PROJECT_TASK_ID, "open", "2026-05-22T00:00:01Z"),
                    project_acceptance_criterion_json(
                        "project:v1:test-ac-with-verification",
                        PROJECT_TASK_ID,
                        "verified",
                        Some(verification_id)
                    )
                ]
            }
        }),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "verified AC with verification target should ingest, got {response}"
    );
    daemon.stop();

    let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
    let records = sink
        .read_all_records()
        .expect("read_all_records should succeed");
    for label in [
        EdgeLabel::ExternalHandle,
        EdgeLabel::OwnedByTask,
        EdgeLabel::ClosesAcceptanceCriterion,
    ] {
        assert!(
            records
                .iter()
                .any(|record| matches!(record, GraphRecord::Edge { label: actual, .. } if *actual == label)),
            "project ingest should synthesize {label:?} edge"
        );
    }
}

#[test]
fn project_merged_as_task_to_commit_edge_is_accepted() {
    // Issue #333 / Codex P2: the importer emits MERGED_AS as a `project:v1:`
    // edge (Task→Commit). The daemon project-edge validator only inspects edges
    // whose ID starts with `project:v1:`, so the codegraph-stamped edge it used
    // to emit was silently skipped. Confirm the project-domain shape the importer
    // now produces is actually validated and persisted.
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let commit_id = "codegraph:v5:merged-as-commit";
    let seed_commit = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "seed-merged-as-commit",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "seed-merged-as-commit-key",
            "domain": "codegraph",
            "created_at": "2026-07-10T00:00:00Z",
            "payload": {"records": [codegraph_commit_json(commit_id)]}
        }),
    );
    assert!(
        seed_commit.starts_with("HTTP/1.1 200"),
        "codegraph Commit fixture should ingest, got {seed_commit}"
    );

    let merged_as_edge = serde_json::json!({
        "record_type": "edge",
        "id": "project:v1:merged-as-task-to-commit",
        "schema_version": PROJECT_SCHEMA_VERSION,
        "label": "MERGED_AS",
        "source": PROJECT_TASK_ID,
        "target": commit_id,
        "summary": "PR merged as commit"
    });
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-merged-as-edge",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-merged-as-edge-key",
            "domain": "project",
            "created_at": "2026-07-10T00:00:00Z",
            "payload": {
                "records": [
                    project_external_link_json(PROJECT_EXTERNAL_LINK_ID),
                    project_task_json_with_source_kind(
                        PROJECT_TASK_ID,
                        "closed_completed",
                        "2026-07-10T00:00:01Z",
                        "github_pr"
                    ),
                    merged_as_edge
                ]
            }
        }),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "project-domain MERGED_AS Task→Commit edge should be accepted, got {response}"
    );
    daemon.stop();

    let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
    let records = sink
        .read_all_records()
        .expect("read_all_records should succeed");
    assert!(
        records.iter().any(|record| matches!(
            record,
            GraphRecord::Edge { label: EdgeLabel::MergedAs, id, .. } if id.starts_with("project:v1:")
        )),
        "the project-domain MERGED_AS edge should be persisted"
    );
}

/// Issue #333 / Codex round-3 P2: the #333 schema constrains `MERGED_AS` to PR
/// tasks (`source_kind: github_pr`). The daemon project-edge validator must
/// reject a `MERGED_AS` edge whose source Task is not a `github_pr` PR task (e.g.
/// a `github_issue` Task) even when the Task→Commit endpoint kinds are otherwise
/// valid, so downstream consumers never treat a non-PR task as landed evidence.
#[test]
fn project_merged_as_rejects_non_github_pr_source() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let commit_id = "codegraph:v5:merged-as-non-pr-commit";
    let seed_commit = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "seed-merged-as-non-pr-commit",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "seed-merged-as-non-pr-commit-key",
            "domain": "codegraph",
            "created_at": "2026-07-10T00:00:00Z",
            "payload": {"records": [codegraph_commit_json(commit_id)]}
        }),
    );
    assert!(
        seed_commit.starts_with("HTTP/1.1 200"),
        "codegraph Commit fixture should ingest, got {seed_commit}"
    );

    let merged_as_edge = serde_json::json!({
        "record_type": "edge",
        "id": "project:v1:merged-as-non-pr-task-to-commit",
        "schema_version": PROJECT_SCHEMA_VERSION,
        "label": "MERGED_AS",
        "source": PROJECT_TASK_ID,
        "target": commit_id,
        "summary": "non-PR task claimed as merged"
    });
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-merged-as-non-pr-edge",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-merged-as-non-pr-edge-key",
            "domain": "project",
            "created_at": "2026-07-10T00:00:00Z",
            "payload": {
                "records": [
                    project_external_link_json(PROJECT_EXTERNAL_LINK_ID),
                    // source_kind github_issue — NOT a github_pr PR task.
                    project_task_json(PROJECT_TASK_ID, "closed_completed", "2026-07-10T00:00:01Z"),
                    merged_as_edge
                ]
            }
        }),
    );
    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "MERGED_AS from a non-github_pr Task should be rejected, got {response}"
    );
    daemon.stop();

    let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
    let records = sink
        .read_all_records()
        .expect("read_all_records should succeed");
    assert!(
        !records.iter().any(|record| matches!(
            record,
            GraphRecord::Edge { label: EdgeLabel::MergedAs, id, .. }
                if id == "project:v1:merged-as-non-pr-task-to-commit"
        )),
        "the rejected MERGED_AS edge must not be persisted"
    );
}

// Issue #334: the importer emits REVIEWS_COMMIT as a project:v1: edge
// (Review->Commit). The daemon project-edge validator must accept and persist
// the project-domain shape (the review-side mirror of MERGED_AS).
#[test]
fn project_reviews_commit_review_to_commit_edge_is_accepted() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let commit_id = "codegraph:v5:reviews-commit-commit";
    let seed_commit = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "seed-reviews-commit",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "seed-reviews-commit-key",
            "domain": "codegraph",
            "created_at": "2026-07-10T00:00:00Z",
            "payload": {"records": [codegraph_commit_json(commit_id)]}
        }),
    );
    assert!(
        seed_commit.starts_with("HTTP/1.1 200"),
        "codegraph Commit fixture should ingest, got {seed_commit}"
    );

    let review_id = "project:v1:test-review";
    let reviews_commit_edge = serde_json::json!({
        "record_type": "edge",
        "id": "project:v1:reviews-commit-review-to-commit",
        "schema_version": PROJECT_SCHEMA_VERSION,
        "label": "REVIEWS_COMMIT",
        "source": review_id,
        "target": commit_id,
        "summary": "review anchored to commit"
    });
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-reviews-commit-edge",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-reviews-commit-edge-key",
            "domain": "project",
            "created_at": "2026-07-10T00:00:00Z",
            "payload": {
                "records": [
                    project_review_json(review_id, "github_review"),
                    reviews_commit_edge
                ]
            }
        }),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "project-domain REVIEWS_COMMIT Review→Commit edge should be accepted, got {response}"
    );
    daemon.stop();

    let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
    let records = sink
        .read_all_records()
        .expect("read_all_records should succeed");
    assert!(
        records.iter().any(|record| matches!(
            record,
            GraphRecord::Edge { label: EdgeLabel::ReviewsCommit, id, .. } if id.starts_with("project:v1:")
        )),
        "the project-domain REVIEWS_COMMIT edge should be persisted"
    );
}

// Issue #334 (contract #3): the daemon project-edge validator must reject a
// REVIEWS_COMMIT edge whose source Review node is not stamped
// source_kind github_review, mirroring MERGED_AS's github_pr rigor — so a
// forged non-importer node can never be persisted as having reviewed a commit.
#[test]
fn project_reviews_commit_rejects_non_github_review_source() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let commit_id = "codegraph:v5:reviews-commit-bad-source-commit";
    let seed_commit = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "seed-reviews-commit-bad-source",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "seed-reviews-commit-bad-source-key",
            "domain": "codegraph",
            "created_at": "2026-07-10T00:00:00Z",
            "payload": {"records": [codegraph_commit_json(commit_id)]}
        }),
    );
    assert!(
        seed_commit.starts_with("HTTP/1.1 200"),
        "codegraph Commit fixture should ingest, got {seed_commit}"
    );

    let review_id = "project:v1:test-review-bad-source";
    let reviews_commit_edge = serde_json::json!({
        "record_type": "edge",
        "id": "project:v1:reviews-commit-bad-source-edge",
        "schema_version": PROJECT_SCHEMA_VERSION,
        "label": "REVIEWS_COMMIT",
        "source": review_id,
        "target": commit_id,
        "summary": "forged review claims a commit"
    });
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-reviews-commit-bad-source-edge",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-reviews-commit-bad-source-edge-key",
            "domain": "project",
            "created_at": "2026-07-10T00:00:00Z",
            "payload": {
                "records": [
                    // source_kind local_jsonl — NOT an importer-stamped Review.
                    project_review_json(review_id, "local_jsonl"),
                    reviews_commit_edge
                ]
            }
        }),
    );
    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "REVIEWS_COMMIT from a non-github_review source should be rejected, got {response}"
    );
    daemon.stop();

    let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
    let records = sink
        .read_all_records()
        .expect("read_all_records should succeed");
    assert!(
        !records.iter().any(|record| matches!(
            record,
            GraphRecord::Edge { label: EdgeLabel::ReviewsCommit, id, .. }
                if id == "project:v1:reviews-commit-bad-source-edge"
        )),
        "the rejected REVIEWS_COMMIT edge must not be persisted"
    );
}

// Issue #335: the daemon must ACCEPT a REVIEWED_BY (Review→ExternalIdentity,
// github_review source) and a REQUESTED_REVIEW_FROM (Task→ExternalIdentity,
// github_pr source) project edge, and persist them with project:v1: identity.
#[test]
fn project_reviewer_identity_edges_are_accepted() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let review_id = "project:v1:test-review-rb";
    let task_id = "project:v1:test-task-rrf";
    let identity_id = "project:v1:test-identity-octocat";
    let reviewed_by = serde_json::json!({
        "record_type": "edge",
        "id": "project:v1:reviewed-by-edge",
        "schema_version": PROJECT_SCHEMA_VERSION,
        "label": "REVIEWED_BY",
        "source": review_id,
        "target": identity_id,
        "summary": "review authored by octocat"
    });
    let requested = serde_json::json!({
        "record_type": "edge",
        "id": "project:v1:requested-review-from-edge",
        "schema_version": PROJECT_SCHEMA_VERSION,
        "label": "REQUESTED_REVIEW_FROM",
        "source": task_id,
        "target": identity_id,
        "summary": "requested review from octocat"
    });
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-reviewer-identity-edges",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-reviewer-identity-edges-key",
            "domain": "project",
            "created_at": "2026-07-10T00:00:00Z",
            "payload": {
                "records": [
                    project_external_link_json(PROJECT_EXTERNAL_LINK_ID),
                    project_review_json(review_id, "github_review"),
                    project_task_json_with_source_kind(task_id, "open", "2026-07-10T00:00:00Z", "github_pr"),
                    project_external_identity_json(identity_id, "octocat"),
                    reviewed_by,
                    requested
                ]
            }
        }),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "reviewer-identity project edges should be accepted, got {response}"
    );
    daemon.stop();

    let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
    let records = sink
        .read_all_records()
        .expect("read_all_records should succeed");
    assert!(
        records.iter().any(|r| matches!(
            r,
            GraphRecord::Edge { label: EdgeLabel::ReviewedBy, id, .. } if id.starts_with("project:v1:")
        )),
        "the REVIEWED_BY edge should be persisted"
    );
    assert!(
        records.iter().any(|r| matches!(
            r,
            GraphRecord::Edge { label: EdgeLabel::RequestedReviewFrom, id, .. } if id.starts_with("project:v1:")
        )),
        "the REQUESTED_REVIEW_FROM edge should be persisted"
    );
    assert!(
        records.iter().any(|r| matches!(
            r,
            GraphRecord::Node {
                kind: NodeKind::ExternalIdentity,
                ..
            }
        )),
        "the ExternalIdentity node should be persisted"
    );
}

// Issue #335: the daemon must REJECT a REVIEWED_BY whose source Review is not
// stamped source_kind github_review (mirrors the REVIEWS_COMMIT rigor).
#[test]
fn project_reviewed_by_rejects_non_github_review_source() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let review_id = "project:v1:test-review-rb-bad";
    let identity_id = "project:v1:test-identity-bad";
    let reviewed_by = serde_json::json!({
        "record_type": "edge",
        "id": "project:v1:reviewed-by-bad-source-edge",
        "schema_version": PROJECT_SCHEMA_VERSION,
        "label": "REVIEWED_BY",
        "source": review_id,
        "target": identity_id,
        "summary": "forged review claims authorship"
    });
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-reviewed-by-bad-source",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-reviewed-by-bad-source-key",
            "domain": "project",
            "created_at": "2026-07-10T00:00:00Z",
            "payload": {
                "records": [
                    // source_kind local_jsonl — NOT an importer-stamped Review.
                    project_review_json(review_id, "local_jsonl"),
                    project_external_identity_json(identity_id, "octocat"),
                    reviewed_by
                ]
            }
        }),
    );
    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "REVIEWED_BY from a non-github_review source should be rejected, got {response}"
    );
    daemon.stop();

    let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
    let records = sink
        .read_all_records()
        .expect("read_all_records should succeed");
    assert!(
        !records.iter().any(|r| matches!(
            r,
            GraphRecord::Edge { label: EdgeLabel::ReviewedBy, id, .. }
                if id == "project:v1:reviewed-by-bad-source-edge"
        )),
        "the rejected REVIEWED_BY edge must not be persisted"
    );
}

// Issue #335: an ExternalIdentity node that omits its login (`author`) carries
// no citable identity, so a later REVIEWED_BY/REQUESTED_REVIEW_FROM edge would
// bind to an anonymous node. The daemon must REQUIRE `author` before accepting.
#[test]
fn project_external_identity_missing_author_is_rejected() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let identity_id = "project:v1:test-identity-no-author";
    let mut identity = project_external_identity_json(identity_id, "octocat");
    identity.as_object_mut().unwrap().remove("author");
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-identity-missing-author",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-identity-missing-author-key",
            "domain": "project",
            "created_at": "2026-07-10T00:00:00Z",
            "payload": { "records": [ identity ] }
        }),
    );
    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "ExternalIdentity missing author (login) should be rejected, got {response}"
    );
    daemon.stop();

    let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
    let records = sink
        .read_all_records()
        .expect("read_all_records should succeed");
    assert!(
        !records.iter().any(|r| matches!(
            r,
            GraphRecord::Node {
                kind: NodeKind::ExternalIdentity,
                ..
            }
        )),
        "the login-less ExternalIdentity node must not be persisted"
    );
}

// Issue #335: an ExternalIdentity node that omits its `identity_system` is not a
// well-formed source-system participant identity; the daemon must REQUIRE it.
#[test]
fn project_external_identity_missing_identity_system_is_rejected() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let identity_id = "project:v1:test-identity-no-system";
    let mut identity = project_external_identity_json(identity_id, "octocat");
    identity.as_object_mut().unwrap().remove("identity_system");
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-identity-missing-system",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-identity-missing-system-key",
            "domain": "project",
            "created_at": "2026-07-10T00:00:00Z",
            "payload": { "records": [ identity ] }
        }),
    );
    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "ExternalIdentity missing identity_system should be rejected, got {response}"
    );
    daemon.stop();

    let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
    let records = sink
        .read_all_records()
        .expect("read_all_records should succeed");
    assert!(
        !records.iter().any(|r| matches!(
            r,
            GraphRecord::Node {
                kind: NodeKind::ExternalIdentity,
                ..
            }
        )),
        "the system-less ExternalIdentity node must not be persisted"
    );
}

// Issue #335: a well-formed ExternalIdentity node (author + identity_system
// present) is ACCEPTED on its own and round-trips into the store.
#[test]
fn project_external_identity_well_formed_is_accepted() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let identity_id = "project:v1:test-identity-ok";
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-identity-well-formed",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-identity-well-formed-key",
            "domain": "project",
            "created_at": "2026-07-10T00:00:00Z",
            "payload": { "records": [ project_external_identity_json(identity_id, "octocat") ] }
        }),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "a well-formed ExternalIdentity should be accepted, got {response}"
    );
    daemon.stop();

    let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
    let records = sink
        .read_all_records()
        .expect("read_all_records should succeed");
    assert!(
        records.iter().any(|r| matches!(
            r,
            GraphRecord::Node { kind: NodeKind::ExternalIdentity, id, .. }
                if id == identity_id
        )),
        "the well-formed ExternalIdentity node should be persisted"
    );
}

// Issue #336: the daemon must ACCEPT a TRANSITIONS_REVIEW
// (ReviewStateTransition→Review) project edge and persist it and the transition
// node.
#[test]
fn project_transitions_review_edge_is_accepted() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let review_id = "project:v1:test-review-tr";
    let trans_id = "project:v1:test-transition-5001";
    let edge = serde_json::json!({
        "record_type": "edge",
        "id": "project:v1:transitions-review-edge",
        "schema_version": PROJECT_SCHEMA_VERSION,
        "label": "TRANSITIONS_REVIEW",
        "source": trans_id,
        "target": review_id,
        "summary": "review 301 dismissed"
    });
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-transitions-review",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-transitions-review-key",
            "domain": "project",
            "created_at": "2026-07-10T00:00:00Z",
            "payload": {
                "records": [
                    project_review_json(review_id, "github_review"),
                    project_review_state_transition_json(trans_id),
                    edge
                ]
            }
        }),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "TRANSITIONS_REVIEW edge should be accepted, got {response}"
    );
    daemon.stop();

    let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
    let records = sink
        .read_all_records()
        .expect("read_all_records should succeed");
    assert!(
        records.iter().any(|r| matches!(
            r,
            GraphRecord::Edge { label: EdgeLabel::TransitionsReview, id, .. } if id.starts_with("project:v1:")
        )),
        "the TRANSITIONS_REVIEW edge should be persisted"
    );
    assert!(
        records.iter().any(|r| matches!(
            r,
            GraphRecord::Node {
                kind: NodeKind::ReviewStateTransition,
                ..
            }
        )),
        "the ReviewStateTransition node should be persisted"
    );
}

// Issue #336: a ReviewStateTransition node missing its transition_kind (or actor
// login) is not a citable history record, so a later TRANSITIONS_REVIEW edge
// would bind to an anonymous event — the daemon must REJECT it before persistence.
#[test]
fn project_review_state_transition_missing_fields_are_rejected() {
    for missing in ["transition_kind", "author"] {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let data_dir = temp.path().join("store");
        let mut daemon = start_daemon(&data_dir);
        let metadata = read_metadata(&data_dir);

        let trans_id = "project:v1:test-transition-missing";
        let mut node = project_review_state_transition_json(trans_id);
        node.as_object_mut().unwrap().remove(missing);
        let response = http_json(
            &metadata,
            "POST",
            "/v1/records/ingest",
            &serde_json::json!({
                "request_id": "project-transition-missing",
                "agent_id": "project-test-agent",
                "session_id": "project-test-session",
                "idempotency_key": format!("project-transition-missing-{missing}-key"),
                "domain": "project",
                "created_at": "2026-07-10T00:00:00Z",
                "payload": { "records": [ node ] }
            }),
        );
        assert!(
            !response.starts_with("HTTP/1.1 200"),
            "ReviewStateTransition missing {missing} should be rejected, got {response}"
        );
        daemon.stop();

        let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
        let records = sink
            .read_all_records()
            .expect("read_all_records should succeed");
        assert!(
            !records.iter().any(|r| matches!(
                r,
                GraphRecord::Node {
                    kind: NodeKind::ReviewStateTransition,
                    ..
                }
            )),
            "the {missing}-less ReviewStateTransition node must not be persisted"
        );
    }
}

#[test]
fn project_trust_class_rejects_wrong_domain_and_wrong_verification_target() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let mut wrong_domain_task = project_task_json(
        "project:v1:test-task-wrong-domain",
        "open",
        "2026-05-22T00:00:01Z",
    );
    wrong_domain_task["domain"] = serde_json::Value::String("agent_memory".to_owned());
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-task-wrong-domain",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-task-wrong-domain-key",
            "domain": "project",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [
                    project_external_link_json(PROJECT_EXTERNAL_LINK_ID),
                    wrong_domain_task
                ]
            }
        }),
    );
    assert!(
        response.starts_with("HTTP/1.1 400"),
        "Task with non-project domain should be rejected, got {response}"
    );

    let file_id = "codegraph:v4:project-ac-not-verification";
    let seed_file = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-seed-codegraph-file",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-seed-codegraph-file-key",
            "domain": "codegraph",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {"records": [codegraph_file_json(file_id)]}
        }),
    );
    assert!(
        seed_file.starts_with("HTTP/1.1 200"),
        "codegraph target fixture should ingest, got {seed_file}"
    );

    let wrong_target = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-ac-wrong-verification-target",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-ac-wrong-verification-target-key",
            "domain": "project",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [
                    project_external_link_json(PROJECT_EXTERNAL_LINK_ID),
                    project_task_json(PROJECT_TASK_ID, "open", "2026-05-22T00:00:01Z"),
                    project_acceptance_criterion_json(
                        "project:v1:test-ac-wrong-verification-target",
                        PROJECT_TASK_ID,
                        "verified",
                        Some(file_id)
                    )
                ]
            }
        }),
    );
    assert!(
        wrong_target.starts_with("HTTP/1.1 400"),
        "AC verification_link_id pointing at codegraph should be rejected, got {wrong_target}"
    );

    daemon.stop();
}

#[test]
fn project_task_reimport_preserves_rows_by_transaction_time() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let first = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-task-first-import",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-task-first-import-key",
            "domain": "project",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [
                    project_external_link_json(PROJECT_EXTERNAL_LINK_ID),
                    project_task_json(PROJECT_TASK_ID, "open", "2026-05-22T00:00:01Z")
                ]
            }
        }),
    );
    assert!(
        first.starts_with("HTTP/1.1 200"),
        "first task import should succeed, got {first}"
    );

    let second = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "project-task-second-import",
            "agent_id": "project-test-agent",
            "session_id": "project-test-session",
            "idempotency_key": "project-task-second-import-key",
            "domain": "project",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [
                    project_task_json(PROJECT_TASK_ID, "closed_completed", "2026-05-22T00:00:02Z")
                ]
            }
        }),
    );
    assert!(
        second.starts_with("HTTP/1.1 200"),
        "second task import should succeed, got {second}"
    );
    daemon.stop();

    let sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should reopen");
    let records = sink
        .read_all_records()
        .expect("read_all_records should succeed");
    let mut task_rows = records
        .iter()
        .filter_map(|record| {
            if let GraphRecord::Node {
                id,
                kind: NodeKind::Task,
                entity_id: Some(entity_id),
                status: Some(status),
                transaction_time: Some(transaction_time),
                ..
            } = record
                && id == PROJECT_TASK_ID
            {
                Some((
                    entity_id.as_str(),
                    status.as_str(),
                    transaction_time.as_str(),
                ))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    task_rows.sort_unstable();

    assert_eq!(
        task_rows,
        vec![
            (PROJECT_TASK_ID, "closed_completed", "2026-05-22T00:00:02Z"),
            (PROJECT_TASK_ID, "open", "2026-05-22T00:00:01Z")
        ],
        "re-importing the same task should preserve both mutation rows with the same entity_id"
    );
}

#[test]
fn agent_actions_schema_doc_is_linked_and_defines_day_one_shapes() {
    let actions = read_repo_text("docs/schema/agent-actions.md");
    for needle in [
        "PatchArtifact -> `artifact` domain",
        "FileEdit -> `agent_memory` domain",
        "ToolCall -> `agent_memory` domain",
        "patch_status",
        "applied_clean",
        "applied_with_conflicts",
        "invalid_syntax",
        "invalid_no_base",
        "rejected_validation",
        "unverified",
        "superseded",
        "PatchArtifact record shape",
        "FileEdit record shape",
        "ToolCall record shape",
        "PatchArtifact.validation_summary",
        "ToolCall.arguments_summary",
        "validity-pinning",
        "SUPERSEDED_BY",
        "schema_version` is `1`",
    ] {
        assert!(
            actions.contains(needle),
            "agent-actions schema must document `{needle}`"
        );
    }

    for path in [
        "README.md",
        "docs/prd/0000-egregore-vision.md",
        "docs/schema/agent-memory.md",
        "docs/schema/verification.md",
        "docs/plans/2026-05-17-egregore-daemon-design.md",
    ] {
        let text = read_repo_text(path);
        assert!(
            text.contains("docs/schema/agent-actions.md") || text.contains("agent-actions.md"),
            "{path} must link to docs/schema/agent-actions.md"
        );
    }
}

#[test]
fn agent_actions_edge_registry_rows_are_documented_with_endpoint_rules() {
    let registry = read_repo_text("docs/schema/agent-memory.md");
    for needle in [
        "| `PRODUCED_PATCH` | `agent_memory` | `artifact` | `FileEdit`, `AgentTurn` | `PatchArtifact` | many:1; FileEdit at most one | no |",
        "| `TOUCHED_FILE` | `agent_memory`, `verification` | `codegraph` | `FileEdit`, `ToolCall`, `CommandRun`, `TestRun`, `CIStatus` | `File` | many:many | no |",
        "| `PRODUCED_EVIDENCE` | `agent_memory` | `verification`, `agent_memory` | `ToolCall` | `CommandRun`, `TestRun`; an `agent_memory` target must be a `CommandRun` | many:1 | no |",
    ] {
        assert!(
            registry.contains(needle),
            "agent-memory edge registry must contain exact row: {needle}"
        );
    }
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn patch_artifact_patch_status_is_pinned() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    ingest_patch_producer_session(&metadata, "patch-status-pinned-producer-session-key");

    let first_response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "patch-status-pinned-first",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "patch-status-pinned-first-key",
            "domain": "artifact",
            "created_at": "2026-05-21T00:00:00Z",
            "payload": {
                "records": [patch_artifact_fixture(
                    "artifact:v1:patch-status-pinned-fixture",
                    "invalid_syntax",
                    &serde_json::json!({"path": "artifacts/rejected.diff", "inline": "not a diff"}),
                )]
            }
        }),
    );
    assert!(
        first_response.starts_with("HTTP/1.1 200"),
        "initial invalid PatchArtifact should be accepted, got {first_response}"
    );

    let update_response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "patch-status-pinned-update",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "patch-status-pinned-update-key",
            "domain": "artifact",
            "created_at": "2026-05-21T00:01:00Z",
            "payload": {
                "records": [patch_artifact_fixture(
                    "artifact:v1:patch-status-pinned-fixture",
                    "applied_clean",
                    &serde_json::json!({"path": "artifacts/repaired.diff", "inline": "diff --git a/src/lib.rs b/src/lib.rs\n"}),
                )]
            }
        }),
    );
    assert!(
        !update_response.starts_with("HTTP/1.1 200"),
        "editing PatchArtifact.patch_status should be rejected, got {update_response}"
    );
    let body = response_json(&update_response);
    assert_eq!(
        body["error"]["code"], "patch_status_pinned",
        "patch-status mutation must return patch_status_pinned, got {body}"
    );

    daemon.stop();
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn patch_artifact_oversized_inline_patch_handle_rejected() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    ingest_patch_producer_session(&metadata, "patch-oversized-inline-producer-session-key");
    let oversized_inline = "x".repeat(17 * 1024);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "patch-oversized-inline",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "patch-oversized-inline-key",
            "domain": "artifact",
            "created_at": "2026-05-21T00:00:00Z",
            "payload": {
                "records": [patch_artifact_fixture(
                    "artifact:v1:oversized-inline-patch-fixture",
                    "unverified",
                    &serde_json::json!({
                        "path": "artifacts/too-large.diff",
                        "inline": oversized_inline
                    }),
                )]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "PatchArtifact.patch_handle.inline over 16 KiB should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "inline_payload_exceeds_ceiling",
        "oversized patch inline payload must reuse inline_payload_exceeds_ceiling, got {body}"
    );

    daemon.stop();
}

// (c) Agent and AgentSession records produced by POST /v1/agents/register
// use the documented agent_memory:v1: ID prefix and return the documented
// field set.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn agent_registration_produces_agent_memory_ids() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/agents/register",
        &serde_json::json!({
            "request_id": "schema-shape-test",
            "agent_id": "test-agent-schema",
            "session_id": "test-session-schema",
            "agent_kind": "claude-code",
            "project_scope": "egregore",
            "created_at": "2026-05-18T00:00:00Z"
        }),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "agent registration should succeed, got {response}"
    );

    let body = response_json(&response);
    let result = &body["result"];

    assert_eq!(
        result["status"], "registered",
        "agent registration must return status=registered per schema doc"
    );

    let record_ids = result["record_ids"]
        .as_array()
        .expect("record_ids must be an array per schema doc");
    assert!(
        record_ids.len() >= 2,
        "agent registration must produce at least Agent and AgentSession records"
    );

    let all_agent_memory = record_ids.iter().all(|id| {
        id.as_str()
            .is_some_and(|s| s.starts_with("agent_memory:v1:"))
    });
    assert!(
        all_agent_memory,
        "all agent-registration record IDs must use agent_memory:v1: prefix per schema doc, got {record_ids:?}"
    );

    let node_kinds = result["node_kinds"]
        .as_array()
        .expect("node_kinds must be an array per schema doc");
    assert!(
        node_kinds.contains(&serde_json::Value::String("Agent".to_owned())),
        "node_kinds must include Agent, got {node_kinds:?}"
    );
    assert!(
        node_kinds.contains(&serde_json::Value::String("AgentSession".to_owned())),
        "node_kinds must include AgentSession, got {node_kinds:?}"
    );

    daemon.stop();
}

// (d) An evidence link whose target_record_id does not exist in the store
// is quarantined under the default dangling-citation policy (issue #241):
// the batch returns 200, the citing record is skipped with a
// machine-readable `dangling_evidence_citation` diagnostic, and it never
// enters the store. (Before #241 this was a hard non-200
// `unresolved_evidence_target` rejection; the policy now owns the decision.)
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn evidence_link_with_missing_target_is_quarantined() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "evidence-link-missing-target",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "evidence-link-missing-target-key",
            "domain": "agent_memory",
            "created_at": "2026-05-18T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "agent_memory:v1:evidence-link-test-obs",
                    "kind": "Observation",
                    "schema_version": 1,
                    "text": "test observation",
                    "agent_id": "test-agent",
                    "agent_kind": "other",
                    "session_id": "test-session",
                    "observed_at": "2026-05-18T00:00:00Z",
                    "ingested_at": "2026-05-18T00:00:00Z",
                    "confidence": "0.9",
                    "summary": "test observation with unresolved evidence link",
                    "evidence_links": [{
                        "target_record_id": "codegraph:v3:nonexistent-symbol-xyzzy",
                        "target_domain": "codegraph",
                        "relation": "OBSERVES",
                        "confidence": "0.9"
                    }]
                }]
            }
        }),
    );

    assert!(
        response.starts_with("HTTP/1.1 200"),
        "quarantine ingest should succeed with the record skipped, got {response}"
    );

    let body = response_json(&response);
    let result = &body["result"];
    assert_eq!(result["attempted"], 1);
    assert_eq!(result["succeeded"], 0);
    assert_eq!(result["failed"], 1);
    let message = result["failures"][0]["message"]
        .as_str()
        .expect("failure message should be text");
    let diagnostic: serde_json::Value =
        serde_json::from_str(message).expect("diagnostic should be machine-readable JSON");
    assert_eq!(diagnostic["code"], "dangling_evidence_citation");
    assert_eq!(
        diagnostic["citing_record_id"],
        "agent_memory:v1:evidence-link-test-obs"
    );
    assert_eq!(
        diagnostic["target_record_id"],
        "codegraph:v3:nonexistent-symbol-xyzzy"
    );

    // The quarantined record never entered the store.
    let missing = http_request(
        &metadata.address,
        &format!(
            "GET /v1/records/agent_memory:v1:evidence-link-test-obs HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            metadata.token
        ),
    );
    assert!(
        missing.contains("\"record\":null"),
        "quarantined record must be absent, got {missing}"
    );

    daemon.stop();
}

#[test]
fn daemon_ingest_accepts_current_traj_importer_agent_memory_records() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let graph = import_traj(
        Path::new("tests/fixtures/agent_memory/swe_agent_basic/trajectory.traj"),
        &ImportOptions::default(),
    )
    .expect("fixture .traj should import");
    let records = graph.records().to_vec();
    let agent_run_ids = records
        .iter()
        .filter(|record| {
            matches!(
                record,
                GraphRecord::Node {
                    kind: NodeKind::AgentRun,
                    ..
                }
            )
        })
        .map(|record| record.id().to_owned())
        .collect::<Vec<_>>();
    assert!(
        records.iter().any(|record| matches!(
            record,
            GraphRecord::Node {
                id,
                kind: NodeKind::CommandRun | NodeKind::Verification | NodeKind::PatchArtifact,
                ..
            } if id.starts_with("agent_memory:v1:")
        )),
        ".traj fixture must exercise legacy agent_memory:v1 action/evidence node kinds"
    );
    assert!(
        records.iter().any(|record| matches!(
            record,
            GraphRecord::Edge {
                label: EdgeLabel::ProducedPatch,
                source,
                target,
                ..
            } if agent_run_ids.contains(source) && target.starts_with("agent_memory:v1:")
        )),
        ".traj fixture must exercise legacy AgentRun -> agent_memory PatchArtifact edge"
    );
    let records_json = records
        .iter()
        .map(|record| serde_json::to_value(record).expect("record should serialize"))
        .collect::<Vec<_>>();

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "traj-importer-agent-memory-ingest",
            "agent_id": "traj-test-agent",
            "session_id": "traj-test-session",
            "idempotency_key": "traj-importer-agent-memory-ingest-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": records_json }
        }),
    );

    assert!(
        response.starts_with("HTTP/1.1 200"),
        "current .traj importer output should ingest during migration, got {response}"
    );

    daemon.stop();
}

#[test]
fn produced_patch_evidence_link_requires_artifact_id_target() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let legacy_patch_id = "agent_memory:v1:legacy-patch-evidence-link-target";
    {
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        let legacy_patch = GraphRecord::node(
            legacy_patch_id.to_owned(),
            NodeKind::PatchArtifact,
            None,
            None,
            None,
            "legacy agent-memory PatchArtifact target".to_owned(),
        )
        .with_domain("agent_memory", AGENT_MEMORY_SCHEMA_VERSION);
        sink.write_record(&legacy_patch)
            .expect("legacy patch target should pre-seed");
        sink.persist_indexes()
            .expect("pre-seeded target should persist");
    }
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "produced-patch-evidence-link-artifact-prefix",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "produced-patch-evidence-link-artifact-prefix-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "agent_memory:v1:produced-patch-evidence-link-source",
                    "kind": "AgentTurn",
                    "schema_version": 1,
                    "agent_id": "test-agent",
                    "agent_kind": "other",
                    "session_id": "test-session",
                    "observed_at": "2026-05-22T00:00:00Z",
                    "ingested_at": "2026-05-22T00:00:00Z",
                    "summary": "AgentTurn with inconsistent PRODUCED_PATCH evidence link",
                    "evidence_links": [{
                        "target_record_id": legacy_patch_id,
                        "target_domain": "artifact",
                        "relation": "PRODUCED_PATCH",
                        "confidence": "1.0"
                    }]
                }]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "PRODUCED_PATCH evidence links must reject non-artifact targets, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "artifact prefix mismatch should be a bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("artifact:v1:")),
        "artifact prefix mismatch should name artifact:v1:, got {body}"
    );

    daemon.stop();
}

#[test]
fn failed_on_evidence_link_accepts_legacy_agent_memory_patch_target() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let legacy_patch_id = "agent_memory:v1:legacy-patch-failed-on-target";
    {
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        let legacy_patch = GraphRecord::node(
            legacy_patch_id.to_owned(),
            NodeKind::PatchArtifact,
            None,
            None,
            None,
            "legacy agent-memory PatchArtifact failure target".to_owned(),
        )
        .with_domain("agent_memory", AGENT_MEMORY_SCHEMA_VERSION);
        sink.write_record(&legacy_patch)
            .expect("legacy patch target should pre-seed");
        sink.persist_indexes()
            .expect("pre-seeded target should persist");
    }
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "failed-on-legacy-agent-memory-patch",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "failed-on-legacy-agent-memory-patch-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "agent_memory:v1:failed-on-legacy-source",
                    "kind": "Failure",
                    "schema_version": 1,
                    "domain": "agent_memory",
                    "agent_id": "test-agent",
                    "agent_kind": "other",
                    "session_id": "test-session",
                    "observed_at": "2026-05-22T00:00:00Z",
                    "ingested_at": "2026-05-22T00:00:00Z",
                    "summary": "Failure with legacy patch evidence target",
                    "failure_kind": "patch_invalid",
                    "evidence_links": [{
                        "target_record_id": legacy_patch_id,
                        "target_domain": "agent_memory",
                        "relation": "FAILED_ON",
                        "confidence": "1.0"
                    }]
                }]
            }
        }),
    );

    assert!(
        response.starts_with("HTTP/1.1 200"),
        "FAILED_ON evidence links should accept legacy agent_memory PatchArtifact targets, got {response}"
    );

    daemon.stop();
}

#[test]
fn legacy_agent_memory_artifact_and_diagnostic_nodes_are_accepted() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "legacy-agent-memory-artifact-diagnostic",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "legacy-agent-memory-artifact-diagnostic-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "agent_memory:v1:legacy-generic-artifact",
                    "kind": "Artifact",
                    "schema_version": 1,
                    "domain": "agent_memory",
                    "agent_id": "test-agent",
                    "agent_kind": "other",
                    "session_id": "test-session",
                    "observed_at": "2026-05-22T00:00:00Z",
                    "ingested_at": "2026-05-22T00:00:00Z",
                    "summary": "Legacy generic artifact"
                }, {
                    "record_type": "node",
                    "id": "agent_memory:v1:legacy-traj-diagnostic",
                    "kind": "Diagnostic",
                    "schema_version": 1,
                    "domain": "agent_memory",
                    "agent_id": "test-agent",
                    "agent_kind": "other",
                    "session_id": "test-session",
                    "observed_at": "2026-05-22T00:00:00Z",
                    "ingested_at": "2026-05-22T00:00:00Z",
                    "summary": "Legacy trajectory diagnostic"
                }]
            }
        }),
    );

    assert!(
        response.starts_with("HTTP/1.1 200"),
        "legacy agent-memory Artifact and Diagnostic nodes should ingest during migration, got {response}"
    );

    daemon.stop();
}

#[test]
fn incomplete_tool_call_is_rejected() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "incomplete-tool-call",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "incomplete-tool-call-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "agent_memory:v1:incomplete-tool-call",
                    "kind": "ToolCall",
                    "schema_version": 1,
                    "domain": "agent_memory",
                    "agent_id": "test-agent",
                    "agent_kind": "other",
                    "session_id": "test-session",
                    "observed_at": "2026-05-22T00:00:00Z",
                    "ingested_at": "2026-05-22T00:00:00Z",
                    "summary": "Incomplete tool call"
                }]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "ToolCall missing required agent-actions fields should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "missing_field",
        "incomplete ToolCall should fail with missing_field, got {body}"
    );

    daemon.stop();
}

#[test]
fn incomplete_file_edit_is_rejected() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "incomplete-file-edit",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "incomplete-file-edit-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "agent_memory:v1:incomplete-file-edit",
                    "kind": "FileEdit",
                    "schema_version": 1,
                    "domain": "agent_memory",
                    "agent_id": "test-agent",
                    "agent_kind": "other",
                    "session_id": "test-session",
                    "observed_at": "2026-05-22T00:00:00Z",
                    "ingested_at": "2026-05-22T00:00:00Z",
                    "summary": "Incomplete file edit"
                }]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "FileEdit missing required agent-actions fields should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "missing_field",
        "incomplete FileEdit should fail with missing_field, got {body}"
    );

    daemon.stop();
}

#[test]
fn file_edit_modify_requires_before_and_after_hashes() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "file-edit-missing-modify-hashes",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "file-edit-missing-modify-hashes-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "agent_memory:v1:turn-for-file-edit-hash-check",
                    "kind": "AgentTurn",
                    "schema_version": 1,
                    "agent_id": "test-agent",
                    "agent_kind": "codex",
                    "session_id": "test-session",
                    "observed_at": "2026-05-22T00:00:00Z",
                    "ingested_at": "2026-05-22T00:00:00Z",
                    "summary": "Turn anchoring a FileEdit"
                }, {
                    "record_type": "node",
                    "id": "agent_memory:v1:file-edit-missing-modify-hashes",
                    "kind": "FileEdit",
                    "schema_version": 1,
                    "domain": "agent_memory",
                    "agent_id": "test-agent",
                    "agent_kind": "codex",
                    "session_id": "test-session",
                    "observed_at": "2026-05-22T00:00:00Z",
                    "ingested_at": "2026-05-22T00:00:00Z",
                    "summary": "Modify without hashes",
                    "repo_relative_path": "src/lib.rs",
                    "edit_kind": "modify",
                    "hunk_count": 1,
                    "linked_turn_id": "agent_memory:v1:turn-for-file-edit-hash-check"
                }]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "FileEdit modify without before_hash/after_hash should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "missing_field",
        "missing FileEdit hashes should fail with missing_field, got {body}"
    );

    daemon.stop();
}

#[test]
fn linked_turn_id_must_resolve_to_agent_turn() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "linked-turn-id-must-be-turn",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "linked-turn-id-must-be-turn-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "agent_memory:v1:not-a-turn-session",
                    "kind": "AgentSession",
                    "schema_version": 1,
                    "agent_id": "test-agent",
                    "agent_kind": "codex",
                    "session_id": "test-session",
                    "observed_at": "2026-05-22T00:00:00Z",
                    "ingested_at": "2026-05-22T00:00:00Z",
                    "name": "Not a turn",
                    "summary": "Session, not AgentTurn"
                }, {
                    "record_type": "node",
                    "id": "agent_memory:v1:tool-call-linked-to-session",
                    "kind": "ToolCall",
                    "schema_version": 1,
                    "domain": "agent_memory",
                    "agent_id": "test-agent",
                    "agent_kind": "codex",
                    "session_id": "test-session",
                    "observed_at": "2026-05-22T00:00:00Z",
                    "ingested_at": "2026-05-22T00:00:00Z",
                    "summary": "ToolCall linked to wrong node kind",
                    "source_artifact_path": "fixtures/session.traj",
                    "source_artifact_hash": "1111111111111111111111111111111111111111111111111111111111111111",
                    "linked_turn_id": "agent_memory:v1:not-a-turn-session",
                    "tool_name": "Bash",
                    "tool_kind": "bash",
                    "arguments_summary": "cargo test",
                    "arguments_handle": {
                        "hash": "2222222222222222222222222222222222222222222222222222222222222222",
                        "bytes": 10,
                        "inline": "cargo test"
                    },
                    "started_at": "2026-05-22T00:00:00Z",
                    "finished_at": "2026-05-22T00:00:01Z",
                    "status": "succeeded"
                }]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "linked_turn_id pointing at AgentSession should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "wrong linked_turn_id kind should fail with bad_request, got {body}"
    );

    daemon.stop();
}

#[test]
fn artifact_domain_record_requires_artifact_id_prefix() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let mut patch = patch_artifact_fixture(
        "agent_memory:v1:artifact-domain-wrong-prefix",
        "unverified",
        &serde_json::json!({"path": "artifacts/legacy.diff", "inline": "diff --git a/src/lib.rs b/src/lib.rs\n"}),
    );
    let patch_obj = patch
        .as_object_mut()
        .expect("patch fixture should be a JSON object");
    patch_obj.insert("agent_id".to_owned(), serde_json::json!("test-agent"));
    patch_obj.insert("agent_kind".to_owned(), serde_json::json!("codex"));
    patch_obj.insert("session_id".to_owned(), serde_json::json!("test-session"));
    patch_obj.insert(
        "observed_at".to_owned(),
        serde_json::json!("2026-05-22T00:00:00Z"),
    );

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "artifact-domain-wrong-prefix",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "artifact-domain-wrong-prefix-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [patch] }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "artifact-domain record with agent_memory:v1: ID should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "artifact-domain ID prefix mismatch should fail with bad_request, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("artifact:v1:")),
        "artifact-domain ID prefix mismatch should mention artifact:v1:, got {body}"
    );

    daemon.stop();
}

#[test]
fn tool_call_produced_evidence_id_must_resolve_to_verification_record() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let turn_id = "agent_memory:v1:turn-for-produced-evidence-check";
    let mut tool_call = valid_tool_call_json(
        "agent_memory:v1:tool-call-missing-produced-evidence",
        turn_id,
    );
    tool_call
        .as_object_mut()
        .expect("tool call fixture should be an object")
        .insert(
            "produced_evidence_id".to_owned(),
            serde_json::json!("verification:v1:missing-produced-evidence"),
        );

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "tool-call-missing-produced-evidence",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "tool-call-missing-produced-evidence-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [agent_turn_json(turn_id), tool_call] }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "ToolCall.produced_evidence_id with missing verification target should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "missing produced_evidence_id target should fail with bad_request, got {body}"
    );

    daemon.stop();
}

#[test]
fn file_edit_linked_patch_id_must_resolve_to_patch_artifact() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let turn_id = "agent_memory:v1:turn-for-linked-patch-check";
    let mut file_edit =
        valid_file_edit_json("agent_memory:v1:file-edit-missing-linked-patch", turn_id);
    file_edit
        .as_object_mut()
        .expect("file edit fixture should be an object")
        .insert(
            "linked_patch_id".to_owned(),
            serde_json::json!("artifact:v1:missing-linked-patch"),
        );

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "file-edit-missing-linked-patch",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "file-edit-missing-linked-patch-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [agent_turn_json(turn_id), file_edit] }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "FileEdit.linked_patch_id with missing artifact target should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "missing linked_patch_id target should fail with bad_request, got {body}"
    );

    daemon.stop();
}

#[test]
fn tool_call_result_handle_must_be_valid_when_present() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let turn_id = "agent_memory:v1:turn-for-result-handle-check";
    let mut tool_call =
        valid_tool_call_json("agent_memory:v1:tool-call-invalid-result-handle", turn_id);
    tool_call
        .as_object_mut()
        .expect("tool call fixture should be an object")
        .insert(
            "result_handle".to_owned(),
            serde_json::json!({
                "hash": "",
                "bytes": 6,
                "inline": "output"
            }),
        );

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "tool-call-invalid-result-handle",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "tool-call-invalid-result-handle-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [agent_turn_json(turn_id), tool_call] }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "ToolCall.result_handle with empty hash should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "invalid result_handle should fail with bad_request, got {body}"
    );

    daemon.stop();
}

#[test]
fn tool_call_finished_at_must_be_rfc3339_when_present() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let turn_id = "agent_memory:v1:turn-for-finished-at-check";
    let mut tool_call =
        valid_tool_call_json("agent_memory:v1:tool-call-invalid-finished-at", turn_id);
    tool_call
        .as_object_mut()
        .expect("tool call fixture should be an object")
        .insert("finished_at".to_owned(), serde_json::json!("not-rfc3339"));

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "tool-call-invalid-finished-at",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "tool-call-invalid-finished-at-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [agent_turn_json(turn_id), tool_call] }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "ToolCall.finished_at with invalid timestamp should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "invalid finished_at should fail with bad_request, got {body}"
    );

    daemon.stop();
}

#[test]
fn patch_artifact_producer_session_id_must_resolve_to_agent_session() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let mut patch = patch_artifact_fixture(
        "artifact:v1:missing-producer-session-patch",
        "unverified",
        &serde_json::json!({"path": "artifacts/missing-producer.diff", "inline": "diff --git a/src/lib.rs b/src/lib.rs\n"}),
    );
    patch
        .as_object_mut()
        .expect("patch fixture should be an object")
        .insert(
            "producer_session_id".to_owned(),
            serde_json::json!("agent_memory:v1:missing-producer-session"),
        );

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "patch-missing-producer-session",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "patch-missing-producer-session-key",
            "domain": "artifact",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [patch] }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "PatchArtifact.producer_session_id with missing AgentSession should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "missing producer_session_id target should fail with bad_request, got {body}"
    );

    daemon.stop();
}

#[test]
fn patch_artifact_rejects_unknown_base_reason_when_base_commit_is_set() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    ingest_patch_producer_session(&metadata, "patch-known-base-producer-session-key");
    let mut patch = patch_artifact_fixture(
        "artifact:v1:known-base-with-unknown-reason",
        "unverified",
        &serde_json::json!({"path": "artifacts/known-base.diff", "inline": "diff --git a/src/lib.rs b/src/lib.rs\n"}),
    );
    let patch_obj = patch
        .as_object_mut()
        .expect("patch fixture should be an object");
    patch_obj.insert(
        "base_commit".to_owned(),
        serde_json::json!("0123456789abcdef0123456789abcdef01234567"),
    );
    patch_obj.insert(
        "unknown_base_reason".to_owned(),
        serde_json::json!("unknown_base"),
    );

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "patch-known-base-with-unknown-reason",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "patch-known-base-with-unknown-reason-key",
            "domain": "artifact",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [patch] }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "PatchArtifact with base_commit and unknown_base_reason should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "contradictory base provenance should fail with bad_request, got {body}"
    );

    daemon.stop();
}

#[test]
fn invalid_syntax_patch_artifact_requires_empty_target_files() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    ingest_patch_producer_session(
        &metadata,
        "invalid-syntax-target-files-producer-session-key",
    );
    let mut patch = patch_artifact_fixture(
        "artifact:v1:invalid-syntax-with-target-files",
        "invalid_syntax",
        &serde_json::json!({"path": "artifacts/invalid.diff", "inline": "not a diff"}),
    );
    patch
        .as_object_mut()
        .expect("patch fixture should be an object")
        .insert("target_files".to_owned(), serde_json::json!(["src/lib.rs"]));

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "invalid-syntax-target-files",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "invalid-syntax-target-files-key",
            "domain": "artifact",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [patch] }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "invalid_syntax PatchArtifact with target_files should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "invalid_syntax target_files should fail with bad_request, got {body}"
    );

    daemon.stop();
}

#[test]
fn invalid_no_base_patch_artifact_rejects_base_commit() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    ingest_patch_producer_session(&metadata, "invalid-no-base-producer-session-key");
    let mut patch = patch_artifact_fixture(
        "artifact:v1:invalid-no-base-with-base-commit",
        "invalid_no_base",
        &serde_json::json!({"path": "artifacts/invalid-no-base.diff", "inline": "diff --git a/src/lib.rs b/src/lib.rs\n"}),
    );
    let patch_obj = patch
        .as_object_mut()
        .expect("patch fixture should be an object");
    patch_obj.insert(
        "base_commit".to_owned(),
        serde_json::json!("0123456789abcdef0123456789abcdef01234567"),
    );
    patch_obj.remove("unknown_base_reason");

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "invalid-no-base-with-base-commit",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "invalid-no-base-with-base-commit-key",
            "domain": "artifact",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [patch] }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "invalid_no_base PatchArtifact with base_commit should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "invalid_no_base base_commit should fail with bad_request, got {body}"
    );

    daemon.stop();
}

#[test]
fn tool_call_and_file_edit_reject_confidence() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let tool_turn_id = "agent_memory:v1:turn-for-tool-confidence-check";
    let mut tool_call =
        valid_tool_call_json("agent_memory:v1:tool-call-with-confidence", tool_turn_id);
    tool_call
        .as_object_mut()
        .expect("tool call fixture should be an object")
        .insert("confidence".to_owned(), serde_json::json!("0.5"));

    let tool_response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "tool-call-confidence",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "tool-call-confidence-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [agent_turn_json(tool_turn_id), tool_call] }
        }),
    );
    assert!(
        !tool_response.starts_with("HTTP/1.1 200"),
        "ToolCall with confidence should be rejected, got {tool_response}"
    );

    let file_turn_id = "agent_memory:v1:turn-for-file-confidence-check";
    let mut file_edit =
        valid_file_edit_json("agent_memory:v1:file-edit-with-confidence", file_turn_id);
    file_edit
        .as_object_mut()
        .expect("file edit fixture should be an object")
        .insert("confidence".to_owned(), serde_json::json!("0.5"));

    let file_response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "file-edit-confidence",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "file-edit-confidence-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [agent_turn_json(file_turn_id), file_edit] }
        }),
    );
    assert!(
        !file_response.starts_with("HTTP/1.1 200"),
        "FileEdit with confidence should be rejected, got {file_response}"
    );

    daemon.stop();
}

#[test]
fn tool_call_requires_source_artifact_fields() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let turn_id = "agent_memory:v1:turn-for-tool-source-artifact-check";
    let mut tool_call =
        valid_tool_call_json("agent_memory:v1:tool-call-missing-source-artifact", turn_id);
    let tool_obj = tool_call
        .as_object_mut()
        .expect("tool call fixture should be an object");
    tool_obj.remove("source_artifact_path");
    tool_obj.remove("source_artifact_hash");

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "tool-call-missing-source-artifact",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "tool-call-missing-source-artifact-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [agent_turn_json(turn_id), tool_call] }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "ToolCall without source artifact fields should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "missing_field",
        "missing ToolCall source artifact fields should fail with missing_field, got {body}"
    );

    daemon.stop();
}

#[test]
fn file_edit_requires_source_artifact_fields() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let turn_id = "agent_memory:v1:turn-for-file-source-artifact-check";
    let mut file_edit =
        valid_file_edit_json("agent_memory:v1:file-edit-missing-source-artifact", turn_id);
    let file_obj = file_edit
        .as_object_mut()
        .expect("file edit fixture should be an object");
    file_obj.remove("source_artifact_path");
    file_obj.remove("source_artifact_hash");

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "file-edit-missing-source-artifact",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "file-edit-missing-source-artifact-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [agent_turn_json(turn_id), file_edit] }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "FileEdit without source artifact fields should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "missing_field",
        "missing FileEdit source artifact fields should fail with missing_field, got {body}"
    );

    daemon.stop();
}

#[test]
fn tool_call_completed_status_requires_finished_at() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let turn_id = "agent_memory:v1:turn-for-completed-finished-at-check";
    let mut tool_call = valid_tool_call_json(
        "agent_memory:v1:tool-call-completed-without-finished-at",
        turn_id,
    );
    tool_call
        .as_object_mut()
        .expect("tool call fixture should be an object")
        .remove("finished_at");

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "tool-call-completed-without-finished-at",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "tool-call-completed-without-finished-at-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [agent_turn_json(turn_id), tool_call] }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "completed ToolCall without finished_at should be rejected, got {response}"
    );

    daemon.stop();
}

#[test]
fn tool_call_interrupted_status_forbids_finished_at() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let turn_id = "agent_memory:v1:turn-for-interrupted-finished-at-check";
    let mut tool_call = valid_tool_call_json(
        "agent_memory:v1:tool-call-interrupted-with-finished-at",
        turn_id,
    );
    tool_call
        .as_object_mut()
        .expect("tool call fixture should be an object")
        .insert("status".to_owned(), serde_json::json!("interrupted"));

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "tool-call-interrupted-with-finished-at",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "tool-call-interrupted-with-finished-at-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [agent_turn_json(turn_id), tool_call] }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "interrupted ToolCall with finished_at should be rejected, got {response}"
    );

    daemon.stop();
}

#[test]
fn file_edit_create_and_delete_forbid_opposite_side_hashes() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let create_turn_id = "agent_memory:v1:turn-for-create-opposite-hash-check";
    let mut create_edit = valid_file_edit_json(
        "agent_memory:v1:file-edit-create-with-before-hash",
        create_turn_id,
    );
    create_edit
        .as_object_mut()
        .expect("file edit fixture should be an object")
        .insert("edit_kind".to_owned(), serde_json::json!("create"));
    let create_response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "file-edit-create-with-before-hash",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "file-edit-create-with-before-hash-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [agent_turn_json(create_turn_id), create_edit] }
        }),
    );
    assert!(
        !create_response.starts_with("HTTP/1.1 200"),
        "FileEdit create with before_hash should be rejected, got {create_response}"
    );

    let delete_turn_id = "agent_memory:v1:turn-for-delete-opposite-hash-check";
    let mut delete_edit = valid_file_edit_json(
        "agent_memory:v1:file-edit-delete-with-after-hash",
        delete_turn_id,
    );
    delete_edit
        .as_object_mut()
        .expect("file edit fixture should be an object")
        .insert("edit_kind".to_owned(), serde_json::json!("delete"));
    let delete_response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "file-edit-delete-with-after-hash",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "file-edit-delete-with-after-hash-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [agent_turn_json(delete_turn_id), delete_edit] }
        }),
    );
    assert!(
        !delete_response.starts_with("HTTP/1.1 200"),
        "FileEdit delete with after_hash should be rejected, got {delete_response}"
    );

    daemon.stop();
}

#[test]
fn file_edit_rename_to_forbidden_unless_edit_kind_is_rename() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let turn_id = "agent_memory:v1:file-edit-rename-to-non-rename-turn";
    let mut file_edit =
        valid_file_edit_json("agent_memory:v1:file-edit-modify-with-rename-to", turn_id);
    file_edit
        .as_object_mut()
        .expect("file edit fixture should be an object")
        .insert("rename_to".to_owned(), serde_json::json!("src/new_lib.rs"));

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "file-edit-rename-to-non-rename",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "file-edit-rename-to-non-rename-key",
            "domain": "agent_memory",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": [agent_turn_json(turn_id), file_edit] }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "FileEdit modify with rename_to should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "rename_to on non-rename FileEdit should fail with bad_request, got {body}"
    );

    daemon.stop();
}

#[test]
fn artifact_patch_records_can_supersede_artifact_patches() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    ingest_patch_producer_session(&metadata, "artifact-supersedes-producer-session-key");
    let prior_patch = patch_artifact_fixture(
        "artifact:v1:prior-patch-to-supersede",
        "invalid_syntax",
        &serde_json::json!({"path": "artifacts/prior.diff", "inline": "not a diff"}),
    );
    let replacement_patch = patch_artifact_fixture(
        "artifact:v1:replacement-patch-supersedes-prior",
        "unverified",
        &serde_json::json!({"path": "artifacts/replacement.diff", "inline": "diff --git a/src/lib.rs b/src/lib.rs\n"}),
    );

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "artifact-patch-supersedes",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "artifact-patch-supersedes-key",
            "domain": "artifact",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [
                    prior_patch,
                    replacement_patch,
                    {
                        "record_type": "edge",
                        "id": "artifact:v1:replacement-supersedes-prior-edge",
                        "schema_version": 1,
                        "label": "SUPERSEDES",
                        "source": "artifact:v1:replacement-patch-supersedes-prior",
                        "target": "artifact:v1:prior-patch-to-supersede",
                        "summary": "Replacement patch supersedes prior patch"
                    }
                ]
            }
        }),
    );

    assert!(
        response.starts_with("HTTP/1.1 200"),
        "artifact-domain PatchArtifact SUPERSEDES edge should be accepted, got {response}"
    );

    daemon.stop();
}

#[test]
fn artifact_domain_edge_rejects_unsupported_labels() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    ingest_patch_producer_session(&metadata, "artifact-unsupported-label-producer-session-key");
    let source_patch = patch_artifact_fixture(
        "artifact:v1:unsupported-label-source-patch",
        "invalid_syntax",
        &serde_json::json!({"path": "artifacts/source.diff", "inline": "not a diff"}),
    );
    let target_patch = patch_artifact_fixture(
        "artifact:v1:unsupported-label-target-patch",
        "unverified",
        &serde_json::json!({"path": "artifacts/target.diff", "inline": "diff --git a/src/lib.rs b/src/lib.rs\n"}),
    );

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "artifact-unsupported-label-edge",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "artifact-unsupported-label-edge-key",
            "domain": "artifact",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [
                    source_patch,
                    target_patch,
                    {
                        "record_type": "edge",
                        "id": "artifact:v1:unsupported-contains-edge",
                        "schema_version": 1,
                        "label": "CONTAINS",
                        "source": "artifact:v1:unsupported-label-source-patch",
                        "target": "artifact:v1:unsupported-label-target-patch",
                        "summary": "Unsupported artifact edge label"
                    }
                ]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "artifact-domain edge with unsupported label should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "unsupported artifact edge label should fail with bad_request, got {body}"
    );

    daemon.stop();
}

#[test]
fn verification_touched_file_evidence_links_accept_verification_sources() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let touched_file_id = "codegraph:v3:verification-touched-file-target";
    {
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
        let touched_file = GraphRecord::node(
            touched_file_id.to_owned(),
            NodeKind::File,
            Some("src/lib.rs".to_owned()),
            None,
            Some("src/lib.rs".to_owned()),
            "verification touched file target".to_owned(),
        );
        sink.write_record(&touched_file)
            .expect("touched file target should pre-seed");
        sink.persist_indexes()
            .expect("pre-seeded touched file target should persist");
    }
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "verification-touched-file-link",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "verification-touched-file-link-key",
            "domain": "verification",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [
                    {
                        "record_type": "node",
                        "id": "verification:v1:test-run-touched-file-source",
                        "kind": "TestRun",
                        "schema_version": 1,
                        "domain": "verification",
                        "summary": "TestRun touched file source",
                        "source_artifact_hash": "1111111111111111111111111111111111111111111111111111111111111111",
                        "executed_at": "2026-05-22T00:00:00Z",
                        "evidence_links": [
                            {
                                "relation": "TOUCHED_FILE",
                                "target_domain": "codegraph",
                                "target_record_id": touched_file_id,
                                "confidence": "1.0"
                            }
                        ]
                    }
                ]
            }
        }),
    );

    assert!(
        response.starts_with("HTTP/1.1 200"),
        "verification TestRun TOUCHED_FILE evidence link should be accepted, got {response}"
    );

    daemon.stop();
}

#[test]
fn local_path_repository_identity_rejected_in_shared_store() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let first_repo = GraphRecord::node(
        "codegraph:v3:local-path-repo-first".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo-a".to_owned()),
        "Repo A".to_owned(),
    )
    .with_repository_identity(RepositoryIdentityPayload {
        identity_source: IdentitySource::LocalRootCommit,
        remote_url: None,
        root_commit_sha: Some("aaaa1111".to_owned()),
        canonical_path: None,
        basename: "repo-a".to_owned(),
    });

    let first_response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "local-path-shared-store-first",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "local-path-shared-store-first",
            "domain": "codegraph",
            "created_at": "2026-05-18T00:00:00Z",
            "payload": { "records": [first_repo] }
        }),
    );
    assert!(
        first_response.starts_with("HTTP/1.1 200"),
        "first repo ingest should succeed, got {first_response}"
    );

    let local_path_repo = GraphRecord::node(
        "codegraph:v3:local-path-repo-second".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo-b".to_owned()),
        "Repo B".to_owned(),
    )
    .with_repository_identity(RepositoryIdentityPayload {
        identity_source: IdentitySource::LocalPath,
        remote_url: None,
        root_commit_sha: None,
        canonical_path: Some("/tmp/some-path/repo-b".to_owned()),
        basename: "repo-b".to_owned(),
    });

    let second_response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "local-path-shared-store-second",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "local-path-shared-store-second",
            "domain": "codegraph",
            "created_at": "2026-05-18T00:00:00Z",
            "payload": { "records": [local_path_repo] }
        }),
    );
    assert!(
        !second_response.starts_with("HTTP/1.1 200"),
        "local_path repository in shared store should be rejected, got {second_response}"
    );

    let body = response_json(&second_response);
    assert_eq!(
        body["error"]["code"], "local_path_identity_unsupported",
        "rejection must carry local_path_identity_unsupported code, got {body}"
    );

    daemon.stop();
}

/// Asks the verbs that answer the tools: what they refuse, and that a handle
/// that names nothing is an answer.
#[allow(clippy::too_many_lines)]
fn assert_tool_verbs(metadata: &DaemonMetadata) {
    let ask = |verb: &str, params: &serde_json::Value, as_of: &serde_json::Value| {
        response_json(&http_json(
            metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": format!("tool-{verb}"), "agent_id": "verb-test-agent",
                "verb": verb, "params": params, "as_of": as_of,
            }),
        ))
    };
    let now = serde_json::Value::Null;
    for (verb, params, code) in [
        ("blast_radius", serde_json::json!({}), "missing_field"),
        (
            "blast_radius",
            serde_json::json!({"handle": ""}),
            "missing_field",
        ),
        (
            "blast_radius",
            serde_json::json!({"handle": 7}),
            "bad_request",
        ),
        (
            "blast_radius",
            serde_json::json!({"handle": "x", "depth": -1}),
            "bad_request",
        ),
        (
            "blast_radius",
            serde_json::json!({"handle": "x", "repo": 7}),
            "bad_request",
        ),
        (
            "symbol_context",
            serde_json::json!({"name": ""}),
            "missing_field",
        ),
        (
            "symbol_context",
            serde_json::json!({"candidate": 7}),
            "bad_request",
        ),
        ("task_evidence", serde_json::json!({}), "missing_field"),
        (
            "failure_history",
            serde_json::json!({"handle": null}),
            "missing_field",
        ),
        (
            "blast_radius",
            serde_json::json!({"handle": "x", "range": "a..b"}),
            "bad_request",
        ),
        (
            "blast_radius",
            serde_json::json!({"range": "abc"}),
            "bad_request",
        ),
        (
            "symbol_at",
            serde_json::json!({"commit": "abc"}),
            "missing_field",
        ),
        ("symbol_at", serde_json::json!({"name": "x"}), "bad_request"),
        (
            "symbol_at",
            serde_json::json!({"name": "x", "commit": "abc", "instant": "2026-01-01T00:00:00Z"}),
            "bad_request",
        ),
        (
            "symbol_at",
            serde_json::json!({"name": "x", "commit": " "}),
            "bad_request",
        ),
        (
            "hot_paths",
            serde_json::json!({"limit": "x"}),
            "bad_request",
        ),
        (
            "browse_nodes",
            serde_json::json!({"limit": -1}),
            "bad_request",
        ),
        (
            "browse_nodes",
            serde_json::json!({"text": 7}),
            "bad_request",
        ),
        ("node_neighbors", serde_json::json!({}), "missing_field"),
    ] {
        let body = ask(verb, &params, &now);
        assert_eq!(body["error"]["code"], code, "{verb} {params}: {body}");
    }
    let past = serde_json::json!({"valid_time": "2026-01-01T00:00:00Z"});
    for (verb, params) in [
        ("freshness_basis", serde_json::json!({})),
        ("inspect_store", serde_json::json!({})),
        ("hot_paths", serde_json::json!({})),
        ("browse_nodes", serde_json::json!({})),
        ("node_neighbors", serde_json::json!({"id": "x"})),
        ("blast_radius", serde_json::json!({"range": "a..b"})),
        (
            "symbol_at",
            serde_json::json!({"name": "x", "commit": "abc"}),
        ),
    ] {
        let body = ask(verb, &params, &past);
        assert_eq!(body["error"]["code"], "not_implemented", "{verb}: {body}");
    }

    for (verb, params, code) in [
        (
            "blast_radius",
            serde_json::json!({"handle": "no_such_symbol"}),
            "no_match",
        ),
        (
            "symbol_context",
            serde_json::json!({"name": "no_such_symbol"}),
            "no_match",
        ),
        (
            "symbol_context",
            serde_json::json!({"candidate": "src/none.rs:1-2"}),
            "no_match",
        ),
        (
            "task_evidence",
            serde_json::json!({"handle": "acme/widget#1"}),
            "no_match",
        ),
        (
            "task_evidence",
            serde_json::json!({"handle": ""}),
            "unsupported_handle",
        ),
        (
            "failure_history",
            serde_json::json!({"handle": "no_such_symbol"}),
            "no_match",
        ),
        (
            "symbol_at",
            serde_json::json!({"name": "no_such_symbol", "commit": "abc"}),
            "no_match",
        ),
        (
            "symbol_at",
            serde_json::json!({"name": "x", "instant": "yesterday"}),
            "invalid_timestamp",
        ),
        ("hot_paths", serde_json::json!({}), "no_spans"),
        (
            "browse_nodes",
            serde_json::json!({"repo": "no/such"}),
            "unknown_repository_selector",
        ),
        (
            "node_neighbors",
            serde_json::json!({"id": "no-such-id"}),
            "no_match",
        ),
    ] {
        let body = ask(verb, &params, &now);
        assert_eq!(body["ok"], true, "{verb} {params}: {body}");
        assert_eq!(body["result"]["verb"], verb);
        let payload = &body["result"]["payload"];
        assert_eq!(payload["ok"], false, "{verb} {params}: {payload}");
        assert_eq!(payload["error"]["code"], code, "{verb} {params}: {payload}");
    }
    let body = ask("freshness_basis", &serde_json::json!({}), &now);
    assert!(body["result"]["repositories"].is_array(), "{body}");
    assert!(body["result"]["cited_files"].is_object(), "{body}");
}

// ── RED: query verb conformance ───────────────────────────────────────────────

#[test]
#[allow(clippy::too_many_lines)]
fn query_verb_conformance() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("graph.jsonl");
    let mut daemon = start_daemon(&data_dir);

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("scan")
        .arg(fixture_repo())
        .arg("--repo-id-override")
        .arg("fixture-rust-basic-stable")
        .arg("--out")
        .arg(&graph_path)
        .assert()
        .success();

    let metadata = read_metadata(&data_dir);
    let stored = || {
        let body = response_json(&http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-inspect", "agent_id": "verb-test-agent",
                "verb": "inspect_store", "params": {},
            }),
        ));
        body["result"]["payload"]["records"].clone()
    };
    assert_eq!(stored(), 0);
    let basis = |as_of: &serde_json::Value| {
        response_json(&http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-basis", "agent_id": "verb-test-agent",
                "verb": "freshness_basis", "params": {}, "as_of": as_of,
            }),
        ))
    };
    let empty = basis(&serde_json::Value::Null);
    assert_eq!(empty["result"]["repositories"], serde_json::json!([]));

    let records = graph_records_json(&graph_path);
    let ingest_res = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "vqc-ingest",
            "agent_id": "verb-test-agent",
            "session_id": "verb-test-session",
            "idempotency_key": "vqc-ingest-key",
            "domain": "codegraph",
            "created_at": "2026-05-19T00:00:00Z",
            "payload": { "records": records }
        }),
    );
    assert!(
        ingest_res.starts_with("HTTP/1.1 200"),
        "fixture ingest should succeed, got {ingest_res}"
    );
    // The kept counts end at a write.
    let ids: std::collections::BTreeSet<String> = graph_records_json(&graph_path)
        .iter()
        .map(|record| record["id"].to_string())
        .collect();
    assert_eq!(stored(), ids.len());
    // So does the kept freshness basis, which gives the same answer twice and
    // answers no other instant.
    let first = basis(&serde_json::Value::Null);
    assert_eq!(
        first["result"]["repositories"].as_array().map(Vec::len),
        Some(1),
        "{first}"
    );
    assert_eq!(basis(&serde_json::Value::Null), first);
    let past = basis(&serde_json::json!({"valid_time": "2026-01-01T00:00:00Z"}));
    assert_eq!(past["error"]["code"], "not_implemented", "{past}");

    // ── (e) unknown verb → bad_request with field: "verb" ─────────────────────
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-unknown-verb",
                "agent_id": "verb-test-agent",
                "verb": "totally_unknown_verb_xyz",
                "params": {}
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 400"),
            "unknown verb should return 400, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(body["ok"], false, "error must have ok:false, got {body}");
        assert_eq!(
            body["error"]["code"], "bad_request",
            "unknown verb must return bad_request code, got {body}"
        );
        assert_eq!(
            body["error"]["field"], "verb",
            "unknown verb error must name field:verb, got {body}"
        );
        // A newer client reads this as "the daemon is an older build".
        let refusal = aletheia_egregore::daemon::DaemonQueryRejection::from_body(&body.to_string());
        assert!(refusal.is_unknown_verb(), "{refusal:?}");
    }

    // ── the answers of the tools (ADR 0024) ───────────────────────────────────
    assert_tool_verbs(&metadata);

    // ── (b) implemented: observations_for_symbol → 404 for unknown symbol ───────
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-reserved-obs",
                "agent_id": "verb-test-agent",
                "verb": "observations_for_symbol",
                "params": { "name": "no_such_symbol_xyz" }
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 404"),
            "observations_for_symbol with unknown symbol should return 404, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(body["ok"], false, "error must have ok:false, got {body}");
        assert_eq!(
            body["error"]["code"], "not_found",
            "unknown symbol must return not_found, got {body}"
        );
    }

    // ── (b) reserved: drift → not_implemented ─────────────────────────────────
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-reserved-drift",
                "agent_id": "verb-test-agent",
                "verb": "drift",
                "params": {}
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 501"),
            "drift should return 501, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(body["ok"], false, "error must have ok:false, got {body}");
        assert_eq!(
            body["error"]["code"], "not_implemented",
            "reserved verb must return not_implemented, got {body}"
        );
    }

    // ── (b) implemented: agent_sessions_for_repo → 200 digest (issue #112) ────
    // The verb is no longer reserved: it answers with a (possibly empty)
    // repo-scoped session digest, never `not_implemented`.
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-sessions-implemented",
                "agent_id": "verb-test-agent",
                "verb": "agent_sessions_for_repo",
                "params": { "repo": "fixture-rust-basic-stable" }
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 200"),
            "agent_sessions_for_repo must be implemented (200), got {res}"
        );
        let body = response_json(&res);
        assert_eq!(body["ok"], true, "response must be ok:true, got {body}");
        let result = &body["result"];
        assert_eq!(result["verb"], "agent_sessions_for_repo");
        assert!(
            result["sessions"].is_array(),
            "the digest must carry a sessions array, got {body}"
        );
        assert!(
            result["disclaimer"].as_str().is_some_and(|d| !d.is_empty()),
            "the digest must carry the standing disclaimer, got {body}"
        );
        // A scanned code-only store holds zero agent sessions: that is an
        // explicit empty answer (200 + no_sessions), never a 404.
        assert_eq!(result["sessions"], serde_json::json!([]));
        assert!(
            result["diagnostics"]
                .as_array()
                .is_some_and(|d| d.iter().any(|entry| entry["code"] == "no_sessions")),
            "zero sessions must be signalled by a no_sessions diagnostic, got {body}"
        );
    }

    // ── (c) as_of.transaction_time on symbol_by_name → implemented (issue #66) ──
    // Scanned current-tree symbols carry an inferred valid_time equal to the
    // scan's wall-clock instant, which resolves as their transaction time. A
    // far-future tx-as-of therefore includes them; a far-past tx-as-of excludes
    // them with a before_first_transaction diagnostic (no current-state fallback).
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-tx-time-future",
                "agent_id": "verb-test-agent",
                "verb": "symbol_by_name",
                "params": { "name": "nested::Widget" },
                "as_of": { "transaction_time": "2099-01-01T00:00:00Z" }
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 200"),
            "as_of.transaction_time on symbol_by_name must be implemented (200), got {res}"
        );
        let body = response_json(&res);
        assert_eq!(body["ok"], true, "tx query must be ok, got {body}");
        assert_ne!(
            body["error"]["code"], "not_implemented",
            "as_of.transaction_time must no longer be reserved, got {body}"
        );
        let records = body["result"]["records"].as_array().expect("records array");
        assert!(
            !records.is_empty(),
            "far-future tx-as-of must include scanned symbols, got {body}"
        );
        // AC5: every returned row carries a transaction-time handle.
        assert!(
            records
                .iter()
                .all(|r| r["transaction_time"].as_str().is_some()),
            "every tx row must carry a transaction_time handle, got {body}"
        );
    }

    // ── (c2) as_of.transaction_time on a non-symbol verb → not_implemented ─────
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-tx-time-unsupported",
                "agent_id": "verb-test-agent",
                "verb": "file_defines",
                "params": { "repo_relative_path": "src/lib.rs" },
                "as_of": { "transaction_time": "2099-01-01T00:00:00Z" }
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 501"),
            "transaction_time on a non-symbol verb stays reserved (501), got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["error"]["code"], "not_implemented",
            "non-symbol tx query must return not_implemented, got {body}"
        );
    }

    // ── (d) as_of.since set → not_implemented ─────────────────────────────────
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-since",
                "agent_id": "verb-test-agent",
                "verb": "symbol_by_name",
                "params": { "name": "Widget" },
                "as_of": { "since": "2026-01-01T00:00:00Z" }
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 501"),
            "as_of.since should return 501, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["error"]["code"], "not_implemented",
            "as_of.since must return not_implemented, got {body}"
        );
    }

    // ── get_records: existing batch-read behavior preserved ───────────────────
    {
        let first_id = first_record_id(&graph_path);
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-get-records",
                "agent_id": "verb-test-agent",
                "verb": "get_records",
                "params": { "record_ids": [&first_id] }
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 200"),
            "get_records should return 200, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], true,
            "get_records must have ok:true, got {body}"
        );
        assert_eq!(
            body["result"]["verb"], "get_records",
            "result.verb must be get_records, got {body}"
        );
        assert!(
            body["result"].get("snapshot").is_some(),
            "result must include snapshot, got {body}"
        );
        assert!(
            body["result"].get("page").is_some(),
            "result must include page, got {body}"
        );
        assert_eq!(
            body["result"]["page"]["has_more"], false,
            "page.has_more must be false, got {body}"
        );
        let records_arr = body["result"]["records"]
            .as_array()
            .expect("records must be array");
        assert!(
            !records_arr.is_empty(),
            "get_records should return at least one record, got {body}"
        );
        assert!(
            res.contains(&first_id),
            "get_records response must contain the requested record_id"
        );
    }

    // ── symbol_by_name: finds nested::Widget ──────────────────────────────────
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-symbol-by-name",
                "agent_id": "verb-test-agent",
                "verb": "symbol_by_name",
                "params": { "name": "nested::Widget" }
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 200"),
            "symbol_by_name should return 200, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], true,
            "symbol_by_name must have ok:true, got {body}"
        );
        assert_eq!(
            body["result"]["verb"], "symbol_by_name",
            "result.verb must be symbol_by_name, got {body}"
        );
        let records_arr = body["result"]["records"]
            .as_array()
            .expect("records must be array");
        assert!(
            !records_arr.is_empty(),
            "symbol_by_name(nested::Widget) must return at least one record"
        );
        for r in records_arr {
            assert!(
                r.get("record_id").is_some(),
                "record must have record_id, got {r}"
            );
            assert_eq!(
                r["name"], "nested::Widget",
                "record must have name=nested::Widget, got {r}"
            );
            assert_eq!(r["kind"], "Symbol", "record must have kind=Symbol, got {r}");
        }
    }

    // ── symbol_at_commit: no history in current-tree fixture → empty ──────────
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-symbol-at-commit",
                "agent_id": "verb-test-agent",
                "verb": "symbol_at_commit",
                "params": { "name": "nested::Widget", "commit": "abc123dummy" }
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 200"),
            "symbol_at_commit should return 200, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], true,
            "symbol_at_commit must have ok:true, got {body}"
        );
        assert_eq!(
            body["result"]["verb"], "symbol_at_commit",
            "result.verb must be symbol_at_commit, got {body}"
        );
        let records_arr = body["result"]["records"]
            .as_array()
            .expect("records must be array");
        // Current-tree fixture has no temporal metadata, so commit query returns empty
        assert_eq!(
            records_arr.len(),
            0,
            "symbol_at_commit on non-history fixture should return empty, got {body}"
        );
    }

    // ── file_defines: lists symbols in src/lib.rs ──────────────────────────────
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-file-defines",
                "agent_id": "verb-test-agent",
                "verb": "file_defines",
                "params": { "repo_relative_path": "src/lib.rs" }
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 200"),
            "file_defines should return 200, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], true,
            "file_defines must have ok:true, got {body}"
        );
        assert_eq!(
            body["result"]["verb"], "file_defines",
            "result.verb must be file_defines, got {body}"
        );
        let records_arr = body["result"]["records"]
            .as_array()
            .expect("records must be array");
        assert!(
            !records_arr.is_empty(),
            "file_defines(src/lib.rs) must return at least one symbol"
        );
        for r in records_arr {
            assert!(
                r.get("record_id").is_some(),
                "record must have record_id, got {r}"
            );
            assert_eq!(
                r["kind"], "Symbol",
                "file_defines must return Symbol records, got {r}"
            );
        }
    }

    // ── drift_top_n: empty for current-tree fixture ───────────────────────────
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-drift-top-n",
                "agent_id": "verb-test-agent",
                "verb": "drift_top_n",
                "params": {}
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 200"),
            "drift_top_n should return 200, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["ok"], true,
            "drift_top_n must have ok:true, got {body}"
        );
        assert_eq!(
            body["result"]["verb"], "drift_top_n",
            "result.verb must be drift_top_n, got {body}"
        );
        // Current-tree fixture has no SemanticDrift records
        let records_arr = body["result"]["records"]
            .as_array()
            .expect("records must be array");
        assert_eq!(
            records_arr.len(),
            0,
            "fixture has no drift records, expected empty list, got {body}"
        );
    }

    // ── response envelope: snapshot is RFC3339, page has correct shape ─────────
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-envelope-check",
                "agent_id": "verb-test-agent",
                "verb": "get_records",
                "params": { "record_ids": [] }
            }),
        );
        let body = response_json(&res);
        let snapshot = body["result"]["snapshot"]
            .as_str()
            .expect("snapshot must be a string");
        assert!(
            chrono::DateTime::parse_from_rfc3339(snapshot).is_ok(),
            "snapshot must be a valid RFC3339 instant, got '{snapshot}'"
        );
        let page = &body["result"]["page"];
        assert!(
            page.get("has_more").is_some(),
            "page must include has_more, got {page}"
        );
        assert!(
            page.get("returned").is_some(),
            "page must include returned, got {page}"
        );
        assert_eq!(
            page["has_more"], false,
            "page.has_more must be false for empty result, got {page}"
        );
        assert_eq!(
            page["returned"], 0,
            "page.returned must be 0 for empty result, got {page}"
        );
    }

    // ── missing verb → missing_field ──────────────────────────────────────────
    {
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-missing-verb",
                "agent_id": "verb-test-agent",
                "params": {}
            }),
        );
        assert!(
            res.starts_with("HTTP/1.1 400"),
            "missing verb should return 400, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["error"]["code"], "missing_field",
            "missing verb must return missing_field code, got {body}"
        );
        assert_eq!(
            body["error"]["field"], "verb",
            "missing verb error must name field:verb, got {body}"
        );
    }

    // ── parity: symbol_by_name daemon matches eg query symbol JSONL output ─────
    {
        // Run CLI to get JSONL output for nested::Widget
        let cli_output = Command::cargo_bin("egregore")
            .expect("binary should run")
            .arg("query")
            .arg("symbol")
            .arg("nested::Widget")
            .arg("--graph")
            .arg(&graph_path)
            .output()
            .expect("CLI query should succeed");
        let cli_lines: Vec<serde_json::Value> = String::from_utf8_lossy(&cli_output.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).expect("CLI output must be valid JSON"))
            .collect();

        // Query daemon
        let res = http_json(
            &metadata,
            "POST",
            "/v1/query",
            &serde_json::json!({
                "request_id": "vqc-parity-symbol",
                "agent_id": "verb-test-agent",
                "verb": "symbol_by_name",
                "params": { "name": "nested::Widget" }
            }),
        );
        let body = response_json(&res);
        let daemon_records = body["result"]["records"]
            .as_array()
            .expect("records must be array");

        // Both sides must be non-empty (the fixture always has nested::Widget)
        assert!(
            !cli_lines.is_empty(),
            "CLI query symbol nested::Widget must return at least one record"
        );
        // Compare record_ids (parity check)
        let mut cli_ids: Vec<&str> = cli_lines
            .iter()
            .filter_map(|v| v["record_id"].as_str())
            .collect();
        let mut daemon_ids: Vec<&str> = daemon_records
            .iter()
            .filter_map(|v| v["record_id"].as_str())
            .collect();
        cli_ids.sort_unstable();
        daemon_ids.sort_unstable();
        assert_eq!(
            cli_ids, daemon_ids,
            "daemon symbol_by_name record_ids must match CLI eg query symbol output"
        );
    }

    daemon.stop();
}

#[test]
#[allow(clippy::too_many_lines)]
fn daemon_locate_verb_returns_full_envelope() {
    // Issue #212 `--daemon`: the `locate` verb must return the same full
    // locate/context envelope as `eg query locate --graph` — the located
    // symbol, its enclosing chain, and the trust-separated cross-domain
    // bundle — plus the typed positional errors.
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("graph.jsonl");
    let mut daemon = start_daemon(&data_dir);

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("scan")
        .arg(fixture_repo())
        .arg("--repo-id-override")
        .arg("fixture-rust-basic-stable")
        .arg("--out")
        .arg(&graph_path)
        .assert()
        .success();

    let metadata = read_metadata(&data_dir);

    let records = graph_records_json(&graph_path);
    let ingest_res = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "locate-ingest",
            "agent_id": "verb-test-agent",
            "session_id": "verb-test-session",
            "idempotency_key": "locate-ingest-key",
            "domain": "codegraph",
            "created_at": "2026-05-19T00:00:00Z",
            "payload": { "records": records }
        }),
    );
    assert!(
        ingest_res.starts_with("HTTP/1.1 200"),
        "fixture ingest should succeed, got {ingest_res}"
    );

    // ── locate: line 15 is inside `nested::Widget` ──────────────────────────
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "locate-ok",
            "agent_id": "verb-test-agent",
            "verb": "locate",
            "params": { "repo_relative_path": "src/lib.rs", "line": 15 }
        }),
    );
    assert!(
        res.starts_with("HTTP/1.1 200"),
        "locate should return 200, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(body["ok"], true, "locate must have ok:true, got {body}");
    assert_eq!(
        body["result"]["verb"], "locate",
        "result.verb must be locate, got {body}"
    );
    let envelope = &body["result"]["locate"];
    assert_eq!(envelope["ok"], true, "locate envelope must have ok:true");
    assert_eq!(
        envelope["symbol"]["name"], "nested::Widget",
        "line 15 must resolve inside nested::Widget, got {envelope}"
    );
    // The full trust-separated bundle is present.
    for section in [
        "source_facts",
        "observations",
        "project_state",
        "artifacts",
        "verification_evidence",
        "unresolved",
    ] {
        assert!(
            envelope[section].is_array(),
            "locate envelope must carry section {section}, got {envelope}"
        );
    }
    assert!(
        envelope["enclosing_chain"].is_array(),
        "locate envelope must carry the enclosing chain, got {envelope}"
    );

    // ── locate: line past the file's last line → typed 404 ─────────────────
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "locate-oor",
            "agent_id": "verb-test-agent",
            "verb": "locate",
            "params": { "repo_relative_path": "src/lib.rs", "line": 99999 }
        }),
    );
    assert!(
        res.starts_with("HTTP/1.1 404"),
        "out-of-range locate should return 404, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(body["ok"], false, "error must have ok:false, got {body}");
    assert_eq!(
        body["error"]["code"], "line_out_of_range",
        "error code must be the typed line_out_of_range, got {body}"
    );

    // ── locate: unknown path → typed 404 ────────────────────────────────────
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "locate-nomatch",
            "agent_id": "verb-test-agent",
            "verb": "locate",
            "params": { "repo_relative_path": "src/nope.rs", "line": 1 }
        }),
    );
    assert!(
        res.starts_with("HTTP/1.1 404"),
        "unknown-path locate should return 404, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(
        body["error"]["code"], "no_match",
        "error code must be the typed no_match, got {body}"
    );

    // ── locate: missing line → 400 ──────────────────────────────────────────
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "locate-bad",
            "agent_id": "verb-test-agent",
            "verb": "locate",
            "params": { "repo_relative_path": "src/lib.rs" }
        }),
    );
    assert!(
        res.starts_with("HTTP/1.1 400"),
        "locate without line should return 400, got {res}"
    );

    daemon.stop();
}

#[test]
fn eg_query_daemon_smoke() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("graph.jsonl");
    let mut daemon = start_daemon(&data_dir);

    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("scan")
        .arg(fixture_repo())
        .arg("--repo-id-override")
        .arg("fixture-rust-basic-stable")
        .arg("--out")
        .arg(&graph_path)
        .assert()
        .success();

    let metadata = read_metadata(&data_dir);
    let records = graph_records_json(&graph_path);
    let ingest_res = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "smoke-ingest",
            "agent_id": "smoke-agent",
            "session_id": "smoke-session",
            "idempotency_key": "smoke-ingest-key",
            "domain": "codegraph",
            "created_at": "2026-05-19T00:00:00Z",
            "payload": { "records": records }
        }),
    );
    assert!(
        ingest_res.starts_with("HTTP/1.1 200"),
        "smoke ingest should succeed, got {ingest_res}"
    );

    // eg query symbol nested::Widget --daemon --data-dir <dir>
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("query")
        .arg("symbol")
        .arg("nested::Widget")
        .arg("--daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success()
        .stdout(predicate::str::contains("nested::Widget"))
        .stdout(predicate::str::contains("Symbol"));

    // eg query file src/lib.rs --daemon --data-dir <dir>
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("query")
        .arg("file")
        .arg("src/lib.rs")
        .arg("--daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success()
        .stdout(predicate::str::contains("Symbol"));

    // eg query drift --daemon --data-dir <dir> → no drift records → exit 2
    Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("query")
        .arg("drift")
        .arg("--daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .failure()
        .stderr(predicate::str::contains("no match found"));

    daemon.stop();
}

#[test]
fn semantic_drift_rejects_non_codegraph_prior_target() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    ingest_semantic_codegraph_targets(&metadata, "semantic-bad-prior-targets");

    let drift_id = "semantic:v1:bad-prior-fixture";
    let target_id = "codegraph:v4:semantic-target-file";
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "semantic-bad-prior",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "semantic-bad-prior-key",
            "domain": "semantic",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [
                    semantic_drift_json(drift_id, target_id, "agent_memory:v1:not-codegraph-prior", 0.75),
                    semantic_edge_json("semantic:v1:bad-prior-from", "DRIFTS_FROM", drift_id, target_id),
                    semantic_edge_json("semantic:v1:bad-prior-prior", "DRIFTS_PRIOR", drift_id, "agent_memory:v1:not-codegraph-prior")
                ]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "non-codegraph semantic prior should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "drift_prior_target_mismatch",
        "bad prior target must use drift_prior_target_mismatch, got {body}"
    );

    daemon.stop();
}

#[test]
fn semantic_drift_records_are_immutable_at_stable_id() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    ingest_semantic_codegraph_targets(&metadata, "semantic-immutable-targets");

    let drift_id = "semantic:v1:immutable-drift-fixture";
    let target_id = "codegraph:v4:semantic-target-file";
    let prior_id = "codegraph:v4:semantic-prior-file";
    let valid_records = serde_json::json!([
        semantic_drift_json(drift_id, target_id, prior_id, 0.75),
        semantic_edge_json(
            "semantic:v1:immutable-from",
            "DRIFTS_FROM",
            drift_id,
            target_id
        ),
        semantic_edge_json(
            "semantic:v1:immutable-prior",
            "DRIFTS_PRIOR",
            drift_id,
            prior_id
        )
    ]);
    let first = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "semantic-immutable-first",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "semantic-immutable-first-key",
            "domain": "semantic",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": { "records": valid_records }
        }),
    );
    assert!(
        first.starts_with("HTTP/1.1 200"),
        "valid semantic drift ingest should succeed, got {first}"
    );

    let mutation = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "semantic-immutable-mutation",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "semantic-immutable-mutation-key",
            "domain": "semantic",
            "created_at": "2026-05-22T00:01:00Z",
            "payload": {
                "records": [
                    semantic_drift_json(drift_id, target_id, prior_id, 0.9)
                ]
            }
        }),
    );
    assert!(
        !mutation.starts_with("HTTP/1.1 200"),
        "mutating a same-ID semantic drift score should be rejected, got {mutation}"
    );
    let body = response_json(&mutation);
    assert_eq!(
        body["error"]["code"], "drift_record_immutable",
        "same-ID score mutation must use drift_record_immutable, got {body}"
    );

    daemon.stop();
}

fn ingest_semantic_codegraph_targets(metadata: &DaemonMetadata, key_suffix: &str) {
    let response = http_json(
        metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": format!("{key_suffix}-codegraph"),
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": format!("{key_suffix}-codegraph-key"),
            "domain": "codegraph",
            "created_at": "2026-05-22T00:00:00Z",
            "payload": {
                "records": [
                    codegraph_file_json("codegraph:v4:semantic-prior-file"),
                    codegraph_file_json("codegraph:v4:semantic-target-file")
                ]
            }
        }),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "codegraph target fixture ingest should succeed, got {response}"
    );
}

fn semantic_drift_json(
    id: &str,
    target_record_id: &str,
    prior_record_id: &str,
    score: f64,
) -> serde_json::Value {
    serde_json::json!({
        "record_type": "node",
        "id": id,
        "kind": "SemanticDrift",
        "schema_version": SEMANTIC_SCHEMA_VERSION,
        "repo_relative_path": "src/lib.rs",
        "name": "src/lib.rs",
        "summary": "semantic drift fixture",
        "domain": "semantic",
        "valid_time": "2026-05-22T00:00:00Z",
        "valid_time_source": "after_valid_time",
        "ingested_at": "2026-05-22T00:00:01Z",
        "semantic_drift": {
            "embedding_model": {
                "provider": "test",
                "name": "fixture-model",
                "version": "v1",
                "dim": 384,
                "content_hash": "fixture-hash"
            },
            "target_record_id": target_record_id,
            "prior_record_id": prior_record_id,
            "before_git_commit": "aaaaaaaa",
            "after_git_commit": "bbbbbbbb",
            "before_valid_time": "2026-05-21T00:00:00Z",
            "after_valid_time": "2026-05-22T00:00:00Z",
            "metric_kind": "cosine_distance",
            "score": score,
            "selection_threshold": 0.7,
            "selection_basis": "threshold_only"
        }
    })
}

fn semantic_edge_json(id: &str, label: &str, source: &str, target: &str) -> serde_json::Value {
    serde_json::json!({
        "record_type": "edge",
        "id": id,
        "schema_version": SEMANTIC_SCHEMA_VERSION,
        "label": label,
        "source": source,
        "target": target,
        "confidence": "1.0",
        "summary": "semantic drift edge fixture"
    })
}

// ── Schema conformance: issue #11 (verification domain) ──────────────────────

// RED: (d) A Verification record without an evidence handle is rejected
// with the documented `missing_evidence_handle` error code.
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn verification_missing_evidence_handle_rejected() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ver-missing-evidence-handle",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "ver-missing-evidence-handle-key",
            "domain": "verification",
            "created_at": "2026-05-19T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "verification:v1:no-evidence-handle-fixture",
                    "kind": "TestRun",
                    "schema_version": 1,
                    "summary": "TestRun with no evidence handle",
                    "executed_at": "2026-05-19T00:00:00Z",
                    "ingested_at": "2026-05-19T00:00:00Z",
                    "verification_kind": "command_run",
                    "status": "passed",
                    "evidence_quality": "verbatim"
                }]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "Verification record without evidence handle should be rejected, got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "missing_evidence_handle",
        "rejection must carry missing_evidence_handle code per schema doc, got {body}"
    );

    daemon.stop();
}

// RED: (c) A CommandRun with stdout_handle.inline set and bytes > 16 KiB
// is rejected; accepted when correctly demoted to handle-only (inline=null).
#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn verification_command_run_oversized_inline_rejected() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // 17 KiB of inline content — exceeds the 16 KiB ceiling
    let oversized_inline: String = "x".repeat(17 * 1024);

    let reject_response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ver-oversized-inline-reject",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "ver-oversized-inline-reject-key",
            "domain": "verification",
            "created_at": "2026-05-19T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "verification:v1:oversized-inline-fixture",
                    "kind": "TestRun",
                    "schema_version": 1,
                    "summary": "TestRun with oversized inline stdout",
                    "source_artifact_hash": "0000000000000000000000000000000000000000000000000000000000000000",
                    "executed_at": "2026-05-19T00:00:00Z",
                    "ingested_at": "2026-05-19T00:00:00Z",
                    "evidence_quality": "verbatim",
                    "stdout_handle": {
                        "inline": oversized_inline,
                        "hash": "0000000000000000000000000000000000000000000000000000000000000000",
                        "bytes": 17408_u64
                    }
                }]
            }
        }),
    );

    assert!(
        !reject_response.starts_with("HTTP/1.1 200"),
        "CommandRun with oversized stdout_handle.inline should be rejected, got {reject_response}"
    );
    let reject_body = response_json(&reject_response);
    assert_eq!(
        reject_body["error"]["code"], "inline_payload_exceeds_ceiling",
        "oversized inline stdout rejection must carry inline_payload_exceeds_ceiling, got {reject_body}"
    );

    // Accept when inline demoted to null (handle-only)
    let accept_response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ver-oversized-inline-accept",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "ver-oversized-inline-accept-key",
            "domain": "verification",
            "created_at": "2026-05-19T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "verification:v1:handle-only-fixture",
                    "kind": "TestRun",
                    "schema_version": 1,
                    "summary": "TestRun with handle-only stdout (demoted)",
                    "source_artifact_hash": "0000000000000000000000000000000000000000000000000000000000000000",
                    "executed_at": "2026-05-19T00:00:00Z",
                    "ingested_at": "2026-05-19T00:00:00Z",
                    "evidence_quality": "referenced_only",
                    "stdout_handle": {
                        "hash": "0000000000000000000000000000000000000000000000000000000000000000",
                        "bytes": 17408_u64
                    }
                }]
            }
        }),
    );

    assert!(
        accept_response.starts_with("HTTP/1.1 200"),
        "CommandRun with handle-only stdout (inline=null) should be accepted, got {accept_response}"
    );

    daemon.stop();
}

#[test]
fn verification_empty_artifact_hash_rejected() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // source_artifact_hash present but empty — must be treated as missing
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ver-empty-hash-reject",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "ver-empty-hash-reject-key",
            "domain": "verification",
            "created_at": "2026-05-19T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "verification:v1:empty-hash-fixture",
                    "kind": "TestRun",
                    "schema_version": 1,
                    "summary": "TestRun with empty source_artifact_hash - should be rejected",
                    "source_artifact_hash": ""
                }]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "empty source_artifact_hash should be rejected; got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "missing_evidence_handle",
        "empty hash must produce missing_evidence_handle, got {body}"
    );

    daemon.stop();
}

#[test]
fn verification_wrong_schema_version_rejected() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ver-wrong-schema-version",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "ver-wrong-schema-version-key",
            "domain": "verification",
            "created_at": "2026-05-19T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "verification:v1:wrong-schema-version-fixture",
                    "kind": "TestRun",
                    "schema_version": 2,
                    "summary": "TestRun with unsupported schema_version",
                    "source_artifact_hash": "0000000000000000000000000000000000000000000000000000000000000000"
                }]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "unsupported schema_version should be rejected; got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "unknown_schema_version",
        "wrong schema_version must produce unknown_schema_version, got {body}"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("verification TestRun v2")),
        "unknown schema-version error must surface the tuple, got {body}"
    );

    daemon.stop();
}

#[test]
fn verification_spoofed_bytes_oversized_inline_rejected() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // 17 KiB inline but bytes field claims only 100 bytes — should still be rejected
    let oversized_inline: String = "x".repeat(17 * 1024);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ver-spoofed-bytes-reject",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "ver-spoofed-bytes-reject-key",
            "domain": "verification",
            "created_at": "2026-05-19T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "verification:v1:spoofed-bytes-fixture",
                    "kind": "TestRun",
                    "schema_version": 1,
                    "summary": "TestRun with spoofed bytes field",
                    "source_artifact_hash": "0000000000000000000000000000000000000000000000000000000000000000",
                    "stdout_handle": {
                        "inline": oversized_inline,
                        "hash": "0000000000000000000000000000000000000000000000000000000000000000",
                        "bytes": 100_u64
                    }
                }]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "spoofed bytes with oversized inline should be rejected; got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "spoofed bytes rejection must carry bad_request, got {body}"
    );

    daemon.stop();
}

#[test]
fn verification_wrong_node_kind_rejected() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // NodeKind::File is not a verification kind
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ver-wrong-kind",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "ver-wrong-kind-key",
            "domain": "verification",
            "created_at": "2026-05-19T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "verification:v1:wrong-kind-fixture",
                    "kind": "File",
                    "schema_version": 1,
                    "summary": "File node under verification domain - should be rejected",
                    "source_artifact_hash": "0000000000000000000000000000000000000000000000000000000000000000"
                }]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "non-verification kind under verification domain should be rejected; got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "wrong kind must produce bad_request, got {body}"
    );

    daemon.stop();
}

#[test]
fn verification_invalid_executed_at_rejected() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ver-bad-executed-at",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "ver-bad-executed-at-key",
            "domain": "verification",
            "created_at": "2026-05-19T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "verification:v1:bad-executed-at-fixture",
                    "kind": "TestRun",
                    "schema_version": 1,
                    "summary": "TestRun with malformed executed_at",
                    "source_artifact_hash": "0000000000000000000000000000000000000000000000000000000000000000",
                    "executed_at": "not-a-timestamp"
                }]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "invalid executed_at should be rejected; got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "invalid executed_at must produce bad_request, got {body}"
    );

    daemon.stop();
}

#[test]
fn verification_v2_id_prefix_rejected() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // verification:v2: does not match the accepted v1 prefix
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ver-v2-prefix",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "ver-v2-prefix-key",
            "domain": "verification",
            "created_at": "2026-05-19T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "verification:v2:some-future-fixture",
                    "kind": "TestRun",
                    "schema_version": 1,
                    "summary": "TestRun with v2 ID prefix - should be rejected",
                    "source_artifact_hash": "0000000000000000000000000000000000000000000000000000000000000000"
                }]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "verification:v2: prefix should be rejected; got {response}"
    );

    daemon.stop();
}

#[test]
fn verification_stdout_handle_empty_hash_rejected() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // stdout_handle present with empty hash — must be rejected even when source_artifact_hash is valid
    let response = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ver-empty-stdout-hash",
            "agent_id": "test-agent",
            "session_id": "test-session",
            "idempotency_key": "ver-empty-stdout-hash-key",
            "domain": "verification",
            "created_at": "2026-05-19T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "verification:v1:empty-stdout-hash-fixture",
                    "kind": "TestRun",
                    "schema_version": 1,
                    "summary": "TestRun with empty stdout_handle.hash",
                    "source_artifact_hash": "0000000000000000000000000000000000000000000000000000000000000000",
                    "stdout_handle": {
                        "hash": "",
                        "bytes": 100_u64
                    }
                }]
            }
        }),
    );

    assert!(
        !response.starts_with("HTTP/1.1 200"),
        "stdout_handle with empty hash should be rejected; got {response}"
    );
    let body = response_json(&response);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "empty stdout_handle.hash must produce bad_request, got {body}"
    );

    daemon.stop();
}

/// The closed `trust` vocabulary (issue #114), mirrored from
/// `crate::query::TrustClass` so a daemon response cannot invent a class.
const TRUST_VOCABULARY: &[&str] = &[
    "source_derived",
    "verification_evidence",
    "agent_verified",
    "agent_unverified",
    "agent_contradicted",
    "project_state",
    "artifact",
    "runtime_observation",
    "other",
];

// ── observations_for_symbol: cross-domain context query (issue #38) ───────────

/// Unique constant IDs for the `observations_for_symbol` fixture.
/// Kept out of the shared `PROJECT_TASK_ID` / `PROJECT_EXTERNAL_LINK_ID` namespace
/// so this test can run in parallel with other project-domain tests.
const OFS_SYMBOL_ID: &str = "codegraph:v4:obs4sym-symbol00000001";
const OFS_EXTERNAL_LINK_ID: &str = "project:v1:obs4sym-external-link01";
const OFS_TASK_ID: &str = "project:v1:obs4sym-task000000000001";
const OFS_TASK_EDGE_ID: &str = "project:v1:obs4sym-mentions-sym0001";
const OFS_VERIFICATION_ID: &str = "verification:v1:obs4sym-ver000000001";
const OFS_OBSERVATION_ID: &str = "agent_memory:v1:obs4sym-obs000000001";

/// AC1+AC2+AC3+AC4+AC6: `observations_for_symbol` returns all trust-separated
/// sections for a symbol with linked cross-domain records, and returns 404 for
/// symbols that do not exist.
#[test]
#[allow(clippy::too_many_lines)]
fn observations_for_symbol_returns_cross_domain_context() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // ── seed codegraph: one Symbol ───────────────────────────────────────────
    let cg_ingest = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ofs-cg-ingest",
            "agent_id": "ofs-test-agent",
            "session_id": "ofs-test-session",
            "idempotency_key": "ofs-cg-key",
            "domain": "codegraph",
            "created_at": "2026-05-30T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": OFS_SYMBOL_ID,
                    "kind": "Symbol",
                    "schema_version": SCHEMA_VERSION,
                    "repo_relative_path": "src/lib.rs",
                    "name": "obs4sym_fn",
                    "symbol_kind": "fn",
                    "span": {"start_byte": 0, "end_byte": 50,
                             "start_line": 10, "end_line": 15},
                    "summary": "fn obs4sym_fn in src/lib.rs"
                }]
            }
        }),
    );
    assert!(
        cg_ingest.starts_with("HTTP/1.1 200"),
        "codegraph symbol ingest must succeed, got {cg_ingest}"
    );

    // ── seed project: ExternalLink + Task + MENTIONS_SYMBOL edge ─────────────
    let proj_ingest = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ofs-proj-ingest",
            "agent_id": "ofs-test-agent",
            "session_id": "ofs-test-session",
            "idempotency_key": "ofs-proj-key",
            "domain": "project",
            "created_at": "2026-05-30T00:00:00Z",
            "payload": {
                "records": [
                    project_external_link_json(OFS_EXTERNAL_LINK_ID),
                    {
                        "record_type": "node",
                        "id": OFS_TASK_ID,
                        "kind": "Task",
                        "schema_version": PROJECT_SCHEMA_VERSION,
                        "domain": "project",
                        "entity_id": OFS_TASK_ID,
                        "title": "Implement obs4sym_fn",
                        "body_handle": {
                            "inline": "Task body for obs4sym fixture",
                            "hash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                            "bytes": 30
                        },
                        "status": "open",
                        "source_kind": "github_issue",
                        "source_external_link_id": OFS_EXTERNAL_LINK_ID,
                        "assignees": [],
                        "labels": [],
                        "priority": "normal",
                        "confidence": "1.0",
                        "valid_time": "2026-05-30T00:00:01Z",
                        "valid_time_source": "github_updated_at",
                        "transaction_time": "2026-05-30T00:00:01Z",
                        "summary": "Task: Implement obs4sym_fn"
                    },
                    {
                        "record_type": "edge",
                        "id": OFS_TASK_EDGE_ID,
                        "label": "MENTIONS_SYMBOL",
                        "source": OFS_TASK_ID,
                        "target": OFS_SYMBOL_ID,
                        "schema_version": PROJECT_SCHEMA_VERSION,
                        "confidence": "1.0",
                        "summary": "Task mentions obs4sym_fn"
                    }
                ]
            }
        }),
    );
    assert!(
        proj_ingest.starts_with("HTTP/1.1 200"),
        "project task ingest must succeed, got {proj_ingest}"
    );

    // ── seed verification: Verification record ────────────────────────────────
    let ver_ingest = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ofs-ver-ingest",
            "agent_id": "ofs-test-agent",
            "session_id": "ofs-test-session",
            "idempotency_key": "ofs-ver-key",
            "domain": "verification",
            "created_at": "2026-05-30T00:00:00Z",
            "payload": {
                "records": [verification_record_json(OFS_VERIFICATION_ID)]
            }
        }),
    );
    assert!(
        ver_ingest.starts_with("HTTP/1.1 200"),
        "verification ingest must succeed, got {ver_ingest}"
    );

    // ── seed agent_memory: Observation with cross-domain evidence links ───────
    // Links: MENTIONS_SYMBOL → Symbol + VALIDATED_BY → Verification
    let am_ingest = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ofs-am-ingest",
            "agent_id": "ofs-test-agent",
            "session_id": "ofs-test-session",
            "idempotency_key": "ofs-am-key",
            "domain": "agent_memory",
            "created_at": "2026-05-30T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": OFS_OBSERVATION_ID,
                    "kind": "Observation",
                    "schema_version": 1,
                    "agent_id": "ofs-test-agent",
                    "agent_kind": "claude-code",
                    "session_id": "ofs-test-session",
                    "observed_at": "2026-05-30T10:00:00Z",
                    "ingested_at": "2026-05-30T10:00:00Z",
                    "confidence": "0.9",
                    "text": "obs4sym_fn is well-tested",
                    "summary": "Observation: obs4sym_fn is well-tested",
                    "evidence_links": [
                        {
                            "target_record_id": OFS_SYMBOL_ID,
                            "target_domain": "codegraph",
                            "relation": "MENTIONS_SYMBOL",
                            "confidence": "0.9"
                        },
                        {
                            "target_record_id": OFS_VERIFICATION_ID,
                            "target_domain": "verification",
                            "relation": "VALIDATED_BY",
                            "confidence": "1.0"
                        }
                    ]
                }]
            }
        }),
    );
    assert!(
        am_ingest.starts_with("HTTP/1.1 200"),
        "agent_memory observation ingest must succeed, got {am_ingest}"
    );

    // ── call observations_for_symbol ──────────────────────────────────────────
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "ofs-query",
            "agent_id": "ofs-test-agent",
            "verb": "observations_for_symbol",
            "params": {"name": "obs4sym_fn"}
        }),
    );
    assert!(
        res.starts_with("HTTP/1.1 200"),
        "observations_for_symbol must return 200, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(body["ok"], true, "response must be ok:true, got {body}");

    let result = &body["result"];
    assert_eq!(result["verb"], "observations_for_symbol", "verb must match");
    assert_eq!(
        result["symbol_name"], "obs4sym_fn",
        "symbol_name must match"
    );
    assert!(
        !result["snapshot"].as_str().unwrap_or("").is_empty(),
        "snapshot must be present"
    );

    // AC1: all four sections populated
    let source_facts = result["source_facts"]
        .as_array()
        .expect("source_facts is array");
    let observations = result["observations"]
        .as_array()
        .expect("observations is array");
    let project_state = result["project_state"]
        .as_array()
        .expect("project_state is array");
    let ver_evidence = result["verification_evidence"]
        .as_array()
        .expect("verification_evidence is array");
    assert!(
        !source_facts.is_empty(),
        "source_facts must be non-empty (AC1)"
    );
    assert!(
        !observations.is_empty(),
        "observations must be non-empty (AC1)"
    );
    assert!(
        !project_state.is_empty(),
        "project_state must be non-empty (AC1)"
    );
    assert!(
        !ver_evidence.is_empty(),
        "verification_evidence must be non-empty (AC1)"
    );

    // AC2: every source fact carries record_id plus path/span or commit
    for fact in source_facts {
        let rid = fact["record_id"].as_str().unwrap_or("");
        assert!(
            !rid.is_empty(),
            "AC2: source_fact must have non-empty record_id"
        );
        let has_path = !fact["repo_relative_path"].is_null();
        let has_span = !fact["span"].is_null();
        let has_commit = !fact["git_commit"].is_null();
        assert!(
            has_path || has_span || has_commit,
            "AC2: source_fact {rid} must carry repo_relative_path, span, or git_commit"
        );
    }

    // AC3: every observation carries provenance fields
    for obs in observations {
        let rid = obs["record_id"].as_str().unwrap_or("");
        assert!(
            !rid.is_empty(),
            "AC3: observation must have non-empty record_id"
        );
        assert!(
            !obs["agent_id"].is_null(),
            "AC3: observation {rid} must carry agent_id"
        );
        assert!(
            !obs["observed_at"].is_null(),
            "AC3: observation {rid} must carry observed_at"
        );
        assert!(
            !obs["confidence"].is_null(),
            "AC3: observation {rid} must carry confidence"
        );
    }

    // AC4: no Observation node in source_facts
    for fact in source_facts {
        assert_ne!(
            fact["kind"].as_str().unwrap_or(""),
            "Observation",
            "AC4: Observation must not appear in source_facts"
        );
    }

    // AC4: symbol must be in source_facts
    assert!(
        source_facts.iter().any(|r| r["record_id"] == OFS_SYMBOL_ID),
        "AC4: Symbol must be in source_facts"
    );
    // AC4: task must be in project_state, not source_facts
    assert!(
        project_state.iter().any(|r| r["record_id"] == OFS_TASK_ID),
        "AC4: Task must be in project_state"
    );
    assert!(
        !source_facts.iter().any(|r| r["record_id"] == OFS_TASK_ID),
        "AC4: Task must not be in source_facts"
    );

    // ── issue #114: every returned record carries a derived `trust` class, and
    // the daemon derives it identically to `eg query context` ────────────────
    for (section_name, section) in [
        ("source_facts", source_facts),
        ("observations", observations),
        ("project_state", project_state),
        ("verification_evidence", ver_evidence),
    ] {
        for row in section {
            let trust = row["trust"].as_str().unwrap_or_else(|| {
                panic!("#114: row in `{section_name}` carries no `trust` field: {row}")
            });
            assert!(
                TRUST_VOCABULARY.contains(&trust),
                "#114: `{trust}` in `{section_name}` is outside the closed vocabulary"
            );
        }
    }
    // The symbol is source-derived; the Task is project state; the Verification
    // is verification evidence — never an agent class.
    assert_eq!(
        source_facts
            .iter()
            .find(|r| r["record_id"] == OFS_SYMBOL_ID)
            .map(|r| r["trust"].as_str().unwrap_or("")),
        Some("source_derived"),
        "#114: Symbol must be source_derived"
    );
    assert_eq!(
        project_state
            .iter()
            .find(|r| r["record_id"] == OFS_TASK_ID)
            .map(|r| r["trust"].as_str().unwrap_or("")),
        Some("project_state"),
        "#114: Task must be project_state"
    );
    assert_eq!(
        ver_evidence
            .iter()
            .find(|r| r["record_id"] == OFS_VERIFICATION_ID)
            .map(|r| r["trust"].as_str().unwrap_or("")),
        Some("verification_evidence"),
        "#114: Verification must be verification_evidence"
    );
    // The seeded Observation cites the `status: passed` Verification through
    // VALIDATED_BY, so the daemon must derive `agent_verified` — the same label
    // the CLI derives for the same shape (see `tests/integration/trust_class.rs`).
    assert_eq!(
        observations
            .iter()
            .find(|r| r["record_id"] == OFS_OBSERVATION_ID)
            .map(|r| r["trust"].as_str().unwrap_or("")),
        Some("agent_verified"),
        "#114: an observation citing a passing verification record is agent_verified"
    );
    // Zero mislabels in either direction.
    for row in observations {
        assert!(
            row["trust"].as_str().unwrap_or("").starts_with("agent_"),
            "#114: an agent-authored row escaped the agent classes: {row}"
        );
    }
    for row in source_facts.iter().chain(ver_evidence) {
        assert!(
            !row["trust"].as_str().unwrap_or("").starts_with("agent_"),
            "#114: a code/verification row was labelled with an agent class: {row}"
        );
    }

    // AC6: no-match returns machine-readable 404
    let nomatch = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "ofs-nomatch",
            "agent_id": "ofs-test-agent",
            "verb": "observations_for_symbol",
            "params": {"name": "nonexistent_fn_zzz_xyz"}
        }),
    );
    assert!(
        nomatch.starts_with("HTTP/1.1 404"),
        "no-match must return 404, got {nomatch}"
    );
    let nm_body = response_json(&nomatch);
    assert_eq!(nm_body["ok"], false, "no-match must be ok:false");
    assert!(!nm_body["error"]["code"].as_str().unwrap_or("").is_empty());

    // AC6: missing name param returns bad request
    let missing_name = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "ofs-missing-name",
            "agent_id": "ofs-test-agent",
            "verb": "observations_for_symbol",
            "params": {}
        }),
    );
    assert!(
        missing_name.starts_with("HTTP/1.1 4"),
        "missing params.name must return 4xx, got {missing_name}"
    );

    daemon.stop();
}

/// AC6 (issue #108): `observations_for_symbol` returns the same
/// `drift_history` section as `eg query context`, ordered score descending,
/// so daemon and CLI answers stay at parity.
#[test]
#[allow(clippy::too_many_lines)]
fn observations_for_symbol_includes_drift_history() {
    const SYMBOL_ID: &str = "codegraph:v4:ofs-drift-symbol0000001";
    const DRIFT_SMALL_ID: &str = "semantic:v1:ofs-drift-small00000001";
    const DRIFT_LARGE_ID: &str = "semantic:v1:ofs-drift-large00000001";

    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // ── seed codegraph: one Symbol ───────────────────────────────────────────
    let cg_ingest = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ofs-drift-cg-ingest",
            "agent_id": "ofs-test-agent",
            "session_id": "ofs-test-session",
            "idempotency_key": "ofs-drift-cg-key",
            "domain": "codegraph",
            "created_at": "2026-05-30T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": SYMBOL_ID,
                    "kind": "Symbol",
                    "schema_version": SCHEMA_VERSION,
                    "repo_relative_path": "src/lib.rs",
                    "name": "ofs_drift_fn",
                    "symbol_kind": "fn",
                    "span": {"start_byte": 0, "end_byte": 50,
                             "start_line": 10, "end_line": 15},
                    "summary": "fn ofs_drift_fn in src/lib.rs"
                }]
            }
        }),
    );
    assert!(
        cg_ingest.starts_with("HTTP/1.1 200"),
        "codegraph symbol ingest must succeed, got {cg_ingest}"
    );

    // ── seed semantic: two SemanticDrift records + DriftsFrom edges ─────────
    let sem_ingest = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ofs-drift-sem-ingest",
            "agent_id": "ofs-test-agent",
            "session_id": "ofs-test-session",
            "idempotency_key": "ofs-drift-sem-key",
            "domain": "semantic",
            "created_at": "2026-05-30T00:00:00Z",
            "payload": {
                "records": [
                    semantic_drift_json(DRIFT_SMALL_ID, SYMBOL_ID, SYMBOL_ID, 0.2),
                    semantic_drift_json(DRIFT_LARGE_ID, SYMBOL_ID, SYMBOL_ID, 0.9),
                    semantic_edge_json(
                        "semantic:v1:ofs-drift-small-edge01",
                        "DRIFTS_FROM",
                        DRIFT_SMALL_ID,
                        SYMBOL_ID
                    ),
                    semantic_edge_json(
                        "semantic:v1:ofs-drift-large-edge01",
                        "DRIFTS_FROM",
                        DRIFT_LARGE_ID,
                        SYMBOL_ID
                    ),
                    semantic_edge_json(
                        "semantic:v1:ofs-drift-small-prior01",
                        "DRIFTS_PRIOR",
                        DRIFT_SMALL_ID,
                        SYMBOL_ID
                    ),
                    semantic_edge_json(
                        "semantic:v1:ofs-drift-large-prior01",
                        "DRIFTS_PRIOR",
                        DRIFT_LARGE_ID,
                        SYMBOL_ID
                    ),
                ]
            }
        }),
    );
    assert!(
        sem_ingest.starts_with("HTTP/1.1 200"),
        "semantic drift ingest must succeed, got {sem_ingest}"
    );

    // ── call observations_for_symbol ──────────────────────────────────────────
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "ofs-drift-query",
            "agent_id": "ofs-test-agent",
            "verb": "observations_for_symbol",
            "params": {"name": "ofs_drift_fn"}
        }),
    );
    assert!(
        res.starts_with("HTTP/1.1 200"),
        "observations_for_symbol must return 200, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(body["ok"], true, "response must be ok:true, got {body}");
    let result = &body["result"];

    let drift_history = result["drift_history"]
        .as_array()
        .expect("drift_history is array");
    assert_eq!(
        drift_history.len(),
        2,
        "both drift records must surface: {drift_history:?}"
    );
    assert_eq!(
        drift_history[0]["record_id"], DRIFT_LARGE_ID,
        "AC3: drift_history must be ordered score-descending"
    );
    assert_eq!(drift_history[1]["record_id"], DRIFT_SMALL_ID);
    assert_eq!(drift_history[0]["embedding_model"]["provider"], "test");
    assert_eq!(drift_history[0]["embedding_model"]["name"], "fixture-model");
    assert_eq!(drift_history[0]["embedding_model"]["dim"], 384);
    assert_eq!(
        drift_history[0]["embedding_model"]["content_hash"],
        "fixture-hash"
    );
    assert_eq!(drift_history[0]["before_commit"], "aaaaaaaa");
    assert_eq!(drift_history[0]["after_commit"], "bbbbbbbb");

    // The row must carry the same resolved target handle `eg query drift`
    // renders, matching the CLI (Codex review: the citation audit classifies
    // this row by its resolved path/span, so it must actually be rendered).
    assert_eq!(drift_history[0]["repo_relative_path"], "src/lib.rs");
    assert_eq!(drift_history[0]["span"]["start_line"], 10);
    assert_eq!(drift_history[0]["span"]["end_line"], 15);

    daemon.stop();
}

#[test]
fn test_daemon_inspect_get_records_endpoint() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // 1. Authorized GET /v1/records should return a valid 200 OK with empty records array initially
    let response = http_request(
        &metadata.address,
        &format!(
            "GET /v1/records HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            metadata.token
        ),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "GET /v1/records should succeed, got {response}"
    );
    let json = response_json(&response);
    assert!(
        json["result"]["records"].is_array(),
        "should return records array"
    );
    assert_eq!(json["result"]["records"].as_array().unwrap().len(), 0);
    assert!(
        json["result"]["snapshot_timestamp"].is_string(),
        "should return snapshot timestamp"
    );

    // 2. Unauthorized GET /v1/records (wrong token) should fail with 401
    let response_unauth = http_request(
        &metadata.address,
        "GET /v1/records HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer bad-token\r\nConnection: close\r\n\r\n",
    );
    assert!(
        response_unauth.starts_with("HTTP/1.1 401"),
        "GET /v1/records unauthorized should fail with 401"
    );

    daemon.stop();
}

#[test]
fn test_cli_inspect_text_and_json_format() {
    let temp = tempfile::tempdir().expect("temp dir");
    let graph_path = temp.path().join("graph.jsonl");

    // Write a mixed fixture with at least two schema-version tuples and records across multiple domains
    let record1 = GraphRecord::node(
        "codegraph:v3:test-repo".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "test repo".to_owned(),
    );
    let mut record2 = GraphRecord::node(
        "agent_memory:v1:obs-1".to_owned(),
        NodeKind::Observation,
        None,
        None,
        Some("obs1".to_owned()),
        "agent memory observation".to_owned(),
    );
    if let GraphRecord::Node { schema_version, .. } = &mut record2 {
        *schema_version = 1;
    }
    // Write them to a JSONL file
    let jsonl = serde_json::to_string(&record1).unwrap()
        + "\n"
        + &serde_json::to_string(&record2).unwrap()
        + "\n";
    fs::write(&graph_path, jsonl).unwrap();

    // Run eg inspect on the JSONL file and assert the domain-grouped output
    let inspect_output = Command::cargo_bin("egregore")
        .unwrap()
        .arg("inspect")
        .arg(&graph_path)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let inspect_str = String::from_utf8(inspect_output).unwrap();

    // Verify it clearly groups and labels under our new taxonomy
    assert!(inspect_str.contains("Deterministic Source Facts (codegraph)"));
    assert!(inspect_str.contains("Agent-Authored Claims (agent_memory)"));
    assert!(inspect_str.contains("records: 2"));

    // Run eg inspect --format json and assert structured JSON schema
    let inspect_json_output = Command::cargo_bin("egregore")
        .unwrap()
        .arg("inspect")
        .arg(&graph_path)
        .arg("--format")
        .arg("json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let inspect_json_str = String::from_utf8(inspect_json_output).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&inspect_json_str).unwrap();

    assert_eq!(parsed["records"], 2);
    assert!(
        parsed["snapshot_timestamp"].is_string(),
        "must contain snapshot timestamp"
    );
    assert!(
        parsed["schema_versions"].is_object(),
        "schema_versions must be object"
    );

    // Ensure no narrative comment or raw secrets exist in output
    assert!(!inspect_json_str.contains("agent memory observation"));
}

#[test]
fn test_cli_inspect_daemon() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("graph.jsonl");

    let record1 = GraphRecord::node(
        "codegraph:v3:test-repo".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "test repo".to_owned(),
    );
    let mut record2 = GraphRecord::node(
        "agent_memory:v1:obs-1".to_owned(),
        NodeKind::Observation,
        None,
        None,
        Some("obs1".to_owned()),
        "agent memory observation".to_owned(),
    );
    if let GraphRecord::Node { schema_version, .. } = &mut record2 {
        *schema_version = 1;
    }
    let jsonl = serde_json::to_string(&record1).unwrap()
        + "\n"
        + &serde_json::to_string(&record2).unwrap()
        + "\n";
    fs::write(&graph_path, jsonl).unwrap();

    // Ingest the mixed fixture through the embedded adapter first
    Command::cargo_bin("egregore")
        .unwrap()
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("embedded")
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    let mut daemon = start_daemon(&data_dir);

    // Inspect via daemon
    let inspect_daemon_output = Command::cargo_bin("egregore")
        .unwrap()
        .arg("inspect")
        .arg("--daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let inspect_daemon_str = String::from_utf8(inspect_daemon_output).unwrap();

    assert!(inspect_daemon_str.contains("records: 2"));
    assert!(inspect_daemon_str.contains("Deterministic Source Facts (codegraph)"));
    assert!(inspect_daemon_str.contains("Agent-Authored Claims (agent_memory)"));

    daemon.stop();
}

#[test]
fn test_cli_inspect_daemon_errors() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("store");

    // Case 1: Missing Daemon (not running, metadata missing)
    Command::cargo_bin("egregore")
        .unwrap()
        .arg("inspect")
        .arg("--daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("daemon not running")
                .or(predicate::str::contains("no daemon metadata found"))
                .or(predicate::str::contains(
                    "daemon metadata is missing or invalid",
                )),
        );

    // Case 2: Stale/stopped daemon
    let runtime_dir = runtime_dir(&data_dir);
    {
        let _lease =
            StoreLease::acquire(&data_dir).expect("lease should be acquired to secure runtime dir");
    }
    fs::write(
        runtime_dir.join("egregored.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "pid": 999_992,
            "address": "127.0.0.1:37383",
            "token": "stopped-stale-token",
            "data_dir": data_dir,
            "version": env!("CARGO_PKG_VERSION"),
            "started_at_unix_ms": 0_u64,
            "state": "stopped"
        }))
        .unwrap(),
    )
    .unwrap();

    Command::cargo_bin("egregore")
        .unwrap()
        .arg("inspect")
        .arg("--daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("daemon metadata is stale")
                .or(predicate::str::contains("daemon not running"))
                .or(predicate::str::contains(
                    "daemon metadata is missing or invalid",
                )),
        );
}

#[test]
fn test_cli_inspect_daemon_readonly() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("store");
    let graph_path = temp.path().join("graph.jsonl");

    let record1 = GraphRecord::node(
        "codegraph:v3:test-repo".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "test repo".to_owned(),
    );
    let jsonl = serde_json::to_string(&record1).unwrap() + "\n";
    fs::write(&graph_path, jsonl).unwrap();

    let mut daemon = start_daemon(&data_dir);

    // Ingest the mixed fixture through the daemon
    Command::cargo_bin("egregore")
        .unwrap()
        .arg("ingest")
        .arg(&graph_path)
        .arg("--adapter")
        .arg("daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--idempotency-key")
        .arg("mixed-ingest-readonly")
        .assert()
        .success();

    // Get list of files in data_dir
    let before_files = get_dir_file_times(&data_dir);

    // Inspect via daemon
    Command::cargo_bin("egregore")
        .unwrap()
        .arg("inspect")
        .arg("--daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .success();

    let after_files = get_dir_file_times(&data_dir);
    assert_eq!(
        before_files, after_files,
        "inspecting live daemon store must be strictly read-only"
    );

    daemon.stop();
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn test_cli_inspect_daemon_future_schema_version() {
    use aletheia_egregore::{GraphRecord, NodeKind, SCHEMA_VERSION};

    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("store");

    // Construct a Repository node record that has a future/unknown schema version
    let record = GraphRecord::node(
        "codegraph:v5:test-repo".to_owned(),
        NodeKind::Repository,
        None,
        None,
        Some("repo".to_owned()),
        "test repo".to_owned(),
    );
    let mut record_val = serde_json::to_value(&record).unwrap();
    let future_version = SCHEMA_VERSION + 1;
    record_val["schema_version"] = serde_json::Value::from(future_version);

    let mock_response = serde_json::json!({
        "ok": true,
        "result": {
            "records": [record_val],
            "snapshot_timestamp": "2026-06-01T00:00:00Z"
        }
    });

    // Spawn mock daemon server
    let listener = TcpListener::bind("127.0.0.1:0").expect("mock daemon listener should bind");
    let address = listener
        .local_addr()
        .expect("should get address")
        .to_string();

    // Acquire store lease to hold the lock on egregored.lock (preventing metadata from being stale)
    let _lease = StoreLease::acquire(&data_dir).expect("should acquire store lease");

    // Write fake egregored.json metadata
    let runtime_path = runtime_dir(&data_dir);
    fs::create_dir_all(&runtime_path).expect("should create runtime dir");
    let metadata_path = runtime_path.join("egregored.json");

    let metadata = serde_json::json!({
        "schema_version": 1,
        "pid": std::process::id(),
        "address": address,
        "token": "mock-token",
        "data_dir": data_dir,
        "version": "0.1.0",
        "started_at_unix_ms": 1_716_300_000_000_u64,
        "state": "running"
    });
    fs::write(&metadata_path, serde_json::to_string(&metadata).unwrap())
        .expect("should write metadata");

    let data_dir_canonical = fs::create_dir_all(&data_dir)
        .and_then(|()| data_dir.canonicalize())
        .unwrap_or_else(|_| data_dir.clone());
    let store_identity = data_dir_canonical.to_string_lossy().into_owned();

    let _mock_thread = thread::spawn(move || {
        for _ in 0..10 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };

            let mut request_bytes = [0; 4096];
            let read_bytes = match stream.read(&mut request_bytes) {
                Ok(n) if n > 0 => n,
                _ => continue,
            };
            let request_str = String::from_utf8_lossy(&request_bytes[..read_bytes]);

            let response_body = if request_str.contains("GET /v1/health") {
                serde_json::json!({
                    "status": "ok",
                    "version": env!("CARGO_PKG_VERSION"),
                    "data_dir": store_identity
                })
            } else if request_str.contains("GET /v1/records") {
                mock_response.clone()
            } else {
                serde_json::json!({ "error": "not found" })
            };

            let body_str = serde_json::to_string(&response_body).unwrap();
            let response_str = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_str.len(),
                body_str
            );

            let _ = stream.write_all(response_str.as_bytes());
            let _ = stream.flush();
        }
    });

    // 4. Inspect via daemon with JSON format
    let inspect_output = Command::cargo_bin("egregore")
        .unwrap()
        .arg("inspect")
        .arg("--daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--format")
        .arg("json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let inspect_str = String::from_utf8(inspect_output).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&inspect_str).unwrap();

    // The record must be counted under unknown_schema_versions, not schema_versions
    assert_eq!(parsed["records"], 1);
    let unknown_key = format!("codegraph:Repository:{future_version}");
    assert_eq!(parsed["unknown_schema_versions"][unknown_key], 1);
    assert_eq!(parsed["schema_versions"].as_object().unwrap().len(), 0);
    // Ensure it's not counted as nodes, edges, or tombstones!
    assert_eq!(parsed["nodes"], 0);
    assert_eq!(parsed["edges"], 0);
    assert_eq!(parsed["tombstones"], 0);
}

#[cfg(feature = "embedded-aletheiadb")]
#[test]
fn test_cli_inspect_daemon_fails_on_corrupt_known_version() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("store");

    // Write a corrupt node directly to AletheiaDB
    {
        let config = aletheiadb::config::durable_config_for_data_dir(&data_dir);
        let db = aletheiadb::AletheiaDB::with_unified_config(config).expect("should open raw db");
        let record_id = "codegraph:v4:corrupt-node";
        let properties = aletheiadb::PropertyMapBuilder::new()
            .insert("codegraph_id", record_id)
            .insert("record_type", "node")
            // missing "kind", but has known schema_version
            .insert("schema_version", i64::from(SCHEMA_VERSION))
            .insert("domain", "codegraph")
            .build();

        db.create_node("Repository", properties)
            .expect("should create raw node");
    } // drop db to close database and release locks

    // Start daemon on the database containing the corrupt node
    let mut daemon = start_daemon(&data_dir);

    // Running eg inspect --daemon should fail because the known version record is corrupt
    let assert_res = Command::cargo_bin("egregore")
        .unwrap()
        .arg("inspect")
        .arg("--daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .assert();

    let output = assert_res.get_output();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);

    // Stop daemon before asserting to avoid orphaned background processes
    daemon.stop();

    assert!(
        !output.status.success(),
        "Expected inspect --daemon to fail, but it succeeded. stdout: {stdout}, stderr: {stderr}"
    );
    assert!(
        stderr.contains("missing required property")
            || stderr.contains("inspect_all_records")
            || stderr.contains("ReadBack")
            || stderr.contains("failed with HTTP"),
        "stderr should mention the read/deserialization failure, got: {stderr}"
    );
}

fn get_dir_file_times(dir: &Path) -> std::collections::BTreeMap<PathBuf, std::time::SystemTime> {
    let mut files = std::collections::BTreeMap::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                let _ = path
                    .metadata()
                    .and_then(|m| m.modified())
                    .map(|mtime| files.insert(path, mtime));
            }
        }
    }
    files
}

// ════════════════════════════════════════════════════════════════════════════
// Issue #59 — daemon-backed semantic code search (`semantic_search` verb)
//
// These tests drive a daemon over a semantic-enabled fixture store using
// synthetic embedding vectors, so they never invoke the real embedding model
// (no network, no Hugging Face download, no background worker). The daemon
// performs the same vector similarity search the embedded path uses; the
// client supplies the query vector. This is the deterministic substrate the
// acceptance criteria require.
// ════════════════════════════════════════════════════════════════════════════

#[cfg(feature = "embeddings")]
const SEMANTIC_FIXTURE_DIM: usize = 4;

/// Allowed JSON keys on a daemon semantic result row (AC2/AC6/AC7).
///
/// Semantic results are retrieval *leads*: bounded handles only. Any key
/// outside this set would risk leaking raw content or implying the row is
/// proof/evidence/memory, which the redaction and trust-boundary ACs forbid.
#[cfg(feature = "embeddings")]
const SEMANTIC_ROW_ALLOWED_KEYS: &[&str] = &[
    "record_id",
    "name",
    "repo_relative_path",
    "score",
    "span",
    // Repository identity handles (issue #67); bounded, never raw content.
    "repository_id",
    "repository",
];

/// A deterministic synthetic embedding on two independent 2-D circles, so
/// different records rank differently for different queries without the model.
#[cfg(feature = "embeddings")]
fn semantic_vec_at(theta: f32) -> Vec<f32> {
    vec![
        theta.cos(),
        theta.sin(),
        (2.0 * theta).cos() * 0.5,
        (2.0 * theta).sin() * 0.5,
    ]
}

/// Eleven distinct natural-language-stand-in query vectors (≥ 10 per AC3),
/// offset from the record angles so each query has a non-trivial ranking.
#[cfg(feature = "embeddings")]
fn semantic_fixture_query_vectors() -> Vec<Vec<f32>> {
    let count = 11_usize;
    (0..count)
        .map(|q| {
            #[allow(clippy::cast_precision_loss)]
            let theta = (q as f32 + 0.37) * std::f32::consts::TAU / count as f32;
            semantic_vec_at(theta)
        })
        .collect()
}

/// Records the vector index's embedding-model identity, as every real
/// `--embed` ingest does (issue #104): the built-in default model at the
/// fixture width. Without it the daemon's identity gate (#59/#53) refuses
/// the store as `embedding_identity_unrecorded`, exactly like the local lane.
#[cfg(feature = "embeddings")]
fn write_default_identity(sink: &mut EmbeddedAletheiaSink) {
    let model =
        aletheia_egregore::embeddings::default_embedding_model_identity(SEMANTIC_FIXTURE_DIM);
    sink.write_record(&aletheia_egregore::embeddings::embedding_index_identity_record(&model))
        .expect("fixture embedding identity should write");
}

/// Builds a semantic-enabled fixture store with `count` embeddable symbol
/// records carrying distinct synthetic vectors, persists the vector index, and
/// returns the stable record IDs in creation order. The store is closed (lease
/// released) before returning so a daemon can open it.
#[cfg(feature = "embeddings")]
fn build_semantic_fixture_store(data_dir: &Path, count: usize) -> Vec<String> {
    let mut vectors = EmbeddingVectorMap::new();
    let mut records = Vec::new();
    let mut record_ids = Vec::new();
    for i in 0..count {
        let id = stable_id(&["node", "symbol", "src/lib.rs", &format!("sym{i:02}")]);
        let record = GraphRecord::symbol(
            id.clone(),
            "function",
            "src/lib.rs".to_owned(),
            SourceSpan {
                start_byte: 0,
                end_byte: 10 + i,
                start_line: i + 1,
                end_line: i + 1,
                start_column: None,
                end_column: None,
            },
            format!("sym{i:02}"),
            format!("fixture symbol number {i}"),
        );
        #[allow(clippy::cast_precision_loss)]
        let theta = (i as f32) * std::f32::consts::TAU / count as f32;
        vectors.insert(
            EmbeddingVectorKey::from_record(&record).expect("symbol must be embeddable"),
            semantic_vec_at(theta),
        );
        records.push(record);
        record_ids.push(id);
    }
    let mut sink =
        EmbeddedAletheiaSink::open_with_embeddings(data_dir, vectors, SEMANTIC_FIXTURE_DIM)
            .expect("semantic fixture store should open");
    write_default_identity(&mut sink);
    for record in &records {
        sink.write_record(record)
            .expect("fixture semantic record should write");
    }
    sink.persist_indexes()
        .expect("semantic fixture indexes should persist");
    drop(sink);
    record_ids
}

/// Reference top-k record IDs computed against the persisted store via the same
/// embedded `semantic_search` the non-daemon CLI uses. Reads through a leased
/// `open`, then releases before any daemon starts.
#[cfg(feature = "embeddings")]
fn embedded_reference_top_k(
    data_dir: &Path,
    queries: &[Vec<f32>],
    k: usize,
) -> Vec<Vec<(String, f32)>> {
    let sink = EmbeddedAletheiaSink::open(data_dir).expect("reference store should reopen");
    let reference = queries
        .iter()
        .map(|q| {
            sink.semantic_search(q, k)
                .expect("reference semantic search should succeed")
                .into_iter()
                .map(|m| (m.record_id, m.score))
                .collect::<Vec<_>>()
        })
        .collect();
    drop(sink);
    reference
}

/// Issues a `semantic_search` query verb against the running daemon and returns
/// the parsed result rows (the `result.records` array).
#[cfg(feature = "embeddings")]
fn daemon_semantic_rows(
    metadata: &DaemonMetadata,
    request_id: &str,
    query_vector: &[f32],
    limit: usize,
) -> serde_json::Value {
    let res = http_json(
        metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": request_id,
            "agent_id": "semantic-test-agent",
            "verb": "semantic_search",
            "params": { "query_vector": query_vector, "limit": limit as u64 }
        }),
    );
    assert!(
        res.starts_with("HTTP/1.1 200"),
        "semantic_search should return 200, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(body["ok"], true, "semantic_search must be ok, got {body}");
    assert_eq!(
        body["result"]["verb"], "semantic_search",
        "result must echo verb, got {body}"
    );
    body["result"]["records"].clone()
}

#[cfg(feature = "embeddings")]
fn semantic_row_ids(rows: &serde_json::Value) -> Vec<String> {
    rows.as_array()
        .expect("records must be an array")
        .iter()
        .map(|row| {
            row["record_id"]
                .as_str()
                .expect("each row must carry record_id")
                .to_owned()
        })
        .collect()
}

// ── AC1 + AC2: one documented daemon workflow; rows carry the required fields ──
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_bad_repo_selector_wins_over_missing_index() {
    // Issue #67: a repo-scoped `semantic_search` with an unknown selector must
    // return the stable `unknown_repository_selector` diagnostic even when the
    // store has no embedding index — selector validation precedes the
    // semantic-index checks, matching the other repo-scoped verbs.
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-selector-store");
    {
        // A valid store ingested WITHOUT --embed: no vector index exists.
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("store should open");
        let record = GraphRecord::symbol(
            stable_id(&["node", "symbol", "src/lib.rs", "plain"]),
            "function",
            "src/lib.rs".to_owned(),
            SourceSpan {
                start_byte: 0,
                end_byte: 10,
                start_line: 1,
                end_line: 1,
                start_column: None,
                end_column: None,
            },
            "plain".to_owned(),
            "fixture symbol".to_owned(),
        );
        sink.write_record(&record).expect("record should write");
    }

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "sem-selector-1",
            "agent_id": "semantic-test-agent",
            "verb": "semantic_search",
            "params": { "query_vector": [0.1, 0.2, 0.3, 0.4], "repo": "no-such-repo" }
        }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 400"),
        "selector failure must precede semantic-index failure, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(
        body["error"]["code"], "unknown_repository_selector",
        "selector diagnostic must stay stable for semantic queries, got {body}"
    );
}

#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_returns_record_id_score_path_and_span() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-fields-store");
    build_semantic_fixture_store(&data_dir, 12);

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);

    let rows = daemon_semantic_rows(&metadata, "sem-fields", &semantic_vec_at(0.1), 5);
    daemon.stop();

    let arr = rows.as_array().expect("records array");
    assert!(!arr.is_empty(), "fixture query should match records");
    for row in arr {
        assert!(
            row["record_id"].as_str().is_some(),
            "row must carry record_id, got {row}"
        );
        assert!(row["score"].is_number(), "row must carry score, got {row}");
        assert_eq!(
            row["repo_relative_path"], "src/lib.rs",
            "row must carry repo-relative path, got {row}"
        );
        assert!(
            row["span"]["start_line"].is_number(),
            "row must carry a span when available, got {row}"
        );
    }
}

// ── AC3: parity with embedded semantic query over ≥ 10 fixture queries ────────
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_matches_embedded_top_k_for_fixture_queries() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-parity-store");
    build_semantic_fixture_store(&data_dir, 12);

    let queries = semantic_fixture_query_vectors();
    assert!(
        queries.len() >= 10,
        "AC3 requires at least 10 fixture queries"
    );
    let k = 5;
    let reference = embedded_reference_top_k(&data_dir, &queries, k);

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);

    let mut mismatches = Vec::new();
    for (idx, query) in queries.iter().enumerate() {
        let rows = daemon_semantic_rows(&metadata, &format!("sem-parity-{idx}"), query, k);
        let daemon_ids = semantic_row_ids(&rows);
        let expected_ids: Vec<String> = reference[idx].iter().map(|(id, _)| id.clone()).collect();
        if daemon_ids != expected_ids {
            mismatches.push(format!(
                "query {idx}: daemon {daemon_ids:?} != embedded {expected_ids:?}"
            ));
        }
        // Documented score tolerance: daemon and embedded read the same
        // persisted index, so scores must agree within a tight epsilon.
        for (row, (_, ref_score)) in rows.as_array().unwrap().iter().zip(reference[idx].iter()) {
            #[allow(clippy::cast_possible_truncation)]
            let daemon_score = row["score"].as_f64().expect("score number") as f32;
            assert!(
                (daemon_score - ref_score).abs() <= 1e-4,
                "query {idx} score drift: {daemon_score} vs {ref_score}"
            );
        }
    }
    daemon.stop();

    assert!(
        mismatches.is_empty(),
        "daemon semantic search must match embedded top-{k} ordering for every fixture query:\n{}",
        mismatches.join("\n")
    );
}

// ── AC4: repeating the fixture set five times is stable and order-equivalent ──
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_repeated_runs_are_stable() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-stable-store");
    build_semantic_fixture_store(&data_dir, 12);

    let queries = semantic_fixture_query_vectors();
    let k = 5;

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);

    let mut first_run: Option<Vec<Vec<String>>> = None;
    for run in 0..5 {
        let this_run: Vec<Vec<String>> = queries
            .iter()
            .enumerate()
            .map(|(idx, query)| {
                let rows =
                    daemon_semantic_rows(&metadata, &format!("sem-stable-{run}-{idx}"), query, k);
                semantic_row_ids(&rows)
            })
            .collect();
        match &first_run {
            None => first_run = Some(this_run),
            Some(baseline) => assert_eq!(
                baseline, &this_run,
                "run {run} produced different ordered results than the first run"
            ),
        }
    }
    daemon.stop();
}

// ── AC2 absent-span rule: a record without a span omits the span field ────────
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_omits_span_when_absent() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-nospan-store");

    // A File node has no source span; it is still an embeddable target.
    let file_id = stable_id(&["node", "file", "src/lib.rs"]);
    let file = GraphRecord::node(
        file_id.clone(),
        NodeKind::File,
        Some("src/lib.rs".to_owned()),
        None,
        Some("src/lib.rs".to_owned()),
        "fixture file summary".to_owned(),
    );
    let mut vectors = EmbeddingVectorMap::new();
    vectors.insert(
        EmbeddingVectorKey::from_record(&file).expect("file must be embeddable"),
        semantic_vec_at(0.0),
    );
    {
        let mut sink =
            EmbeddedAletheiaSink::open_with_embeddings(&data_dir, vectors, SEMANTIC_FIXTURE_DIM)
                .expect("store should open");
        write_default_identity(&mut sink);
        sink.write_record(&file).expect("file record should write");
        sink.persist_indexes().expect("indexes should persist");
    }

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);
    let rows = daemon_semantic_rows(&metadata, "sem-nospan", &semantic_vec_at(0.0), 5);
    daemon.stop();

    let arr = rows.as_array().expect("records array");
    let row = arr
        .iter()
        .find(|row| row["record_id"] == serde_json::json!(file_id))
        .expect("file record should be returned");
    assert!(
        row.get("span").is_none(),
        "absent span must be omitted, matching the embedded CLI contract, got {row}"
    );
}

// ── Issue #243: the verb result carries the embedding-provenance envelope ────
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_result_carries_embedding_provenance() {
    // The envelope is built from the same store/index that produced the
    // ranking, so `--daemon` CLI answers and future MCP consumers get the same
    // contract as the embedded lane. Driven with a synthetic query vector — no
    // embedding model is loaded anywhere in this test.
    use aletheia_egregore::embeddings::{
        default_embedding_model_identity, embedding_index_identity_record,
    };

    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-provenance-store");
    build_semantic_fixture_store(&data_dir, 8);

    // Stamp the index identity the daemon reads back: the default model
    // identity at the fixture's synthetic dimension, so the query identity
    // (derived from the actual query vector length) matches it exactly.
    let identity = default_embedding_model_identity(SEMANTIC_FIXTURE_DIM);
    {
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("store should reopen");
        sink.write_record(&embedding_index_identity_record(&identity))
            .expect("identity record should write");
        sink.persist_indexes().expect("indexes should persist");
    }

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "provenance-verb",
            "agent_id": "semantic-test-agent",
            "verb": "semantic_search",
            "params": { "query_vector": semantic_vec_at(0.0), "limit": 5_u64 }
        }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 200"),
        "semantic_search should return 200, got {res}"
    );
    let body = response_json(&res);
    let provenance = &body["result"]["embedding_provenance"];
    assert!(
        provenance.is_object(),
        "verb result must carry the embedding_provenance envelope, got {body}"
    );
    assert_eq!(
        provenance["query_model"]["provider"], "aletheiadb_re_export",
        "query identity names the embedder, got {provenance}"
    );
    assert_eq!(
        provenance["query_model"]["name"], "sentence-transformers/all-MiniLM-L6-v2",
        "got {provenance}"
    );
    assert_eq!(
        provenance["query_model"]["dim"], SEMANTIC_FIXTURE_DIM as u64,
        "query identity reflects the ACTUAL query vector length, got {provenance}"
    );
    assert_eq!(
        provenance["index_model"]["name"], "sentence-transformers/all-MiniLM-L6-v2",
        "index identity is read from the ranked store, got {provenance}"
    );
    assert_eq!(provenance["metric"], "cosine", "got {provenance}");
    assert_eq!(provenance["model_match"], true, "got {provenance}");
    assert_eq!(
        provenance["mismatch_fields"],
        serde_json::json!([]),
        "got {provenance}"
    );
    assert_eq!(
        provenance["index_fingerprint"].as_str().map(str::len),
        Some(64),
        "fingerprint is BLAKE3 hex, got {provenance}"
    );
    // Rows are unchanged: still bounded retrieval leads.
    let rows = body["result"]["records"]
        .as_array()
        .expect("records must be an array");
    assert!(!rows.is_empty(), "expected ranked rows, got {body}");
}

// ── Issue #221: the semantic_search verb result carries a top-level ─────────
// confidence verdict (confident | weak | abstain) derived deterministically
// from the ranked score distribution against the documented thresholds.
// Driven with a synthetic query vector — no embedding model is loaded
// anywhere in this test.

/// Valid verdict tags for the issue #221 answer-level confidence verdict.
#[cfg(feature = "embeddings")]
const SEMANTIC_CONFIDENCE_VERDICT_TAGS: &[&str] = &["confident", "weak", "abstain"];

/// Issues a `semantic_search` verb and returns the full parsed response body.
#[cfg(feature = "embeddings")]
fn daemon_semantic_search_body(
    metadata: &DaemonMetadata,
    request_id: &str,
    query_vector: &[f32],
    limit: usize,
) -> serde_json::Value {
    let res = http_json(
        metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": request_id,
            "agent_id": "semantic-test-agent",
            "verb": "semantic_search",
            "params": { "query_vector": query_vector, "limit": limit as u64 }
        }),
    );
    assert!(
        res.starts_with("HTTP/1.1 200"),
        "semantic_search should return 200, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(body["ok"], true, "semantic_search must be ok, got {body}");
    body
}

#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_result_carries_confidence_verdict() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-confidence-store");
    build_semantic_fixture_store(&data_dir, 8);

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // limit < pool so total_candidates can be checked against the
    // pre-truncation pool, not the returned window.
    let query = semantic_vec_at(0.0);
    let body = daemon_semantic_search_body(&metadata, "confidence-verb-1", &query, 5);
    // Second identical call: the verdict must be byte-identical (determinism).
    let again = daemon_semantic_search_body(&metadata, "confidence-verb-2", &query, 5);
    daemon.stop();

    for (n, body) in ["first", "second"].iter().zip([&body, &again]) {
        let confidence = &body["result"]["confidence"];
        assert!(
            confidence.is_object(),
            "{n} verb result must carry the top-level confidence verdict object (issue #221), got {body}"
        );
        let verdict = confidence["verdict"].as_str().unwrap_or_default();
        assert!(
            SEMANTIC_CONFIDENCE_VERDICT_TAGS.contains(&verdict),
            "{n} confidence.verdict must be one of confident|weak|abstain, got {verdict} in {confidence}"
        );
    }

    // The verdict is derived from the returned rows' score distribution: the
    // best row's band must agree with the verdict. The calibrated bands under
    // test are confident >= 0.39, weak in [0.34, 0.39), abstain < 0.34
    // (docs/cli/query.md, "Confidence verdicts").
    let rows = body["result"]["records"]
        .as_array()
        .expect("records must be an array");
    assert_eq!(rows.len(), 5, "limit bounds the returned rows, got {body}");
    let best = rows
        .iter()
        .map(|r| r["score"].as_f64().unwrap_or(0.0))
        .fold(f64::NEG_INFINITY, f64::max);
    let expected = if best >= 0.39 {
        "confident"
    } else if best >= 0.34 {
        "weak"
    } else {
        "abstain"
    };
    assert_eq!(
        body["result"]["confidence"]["verdict"].as_str(),
        Some(expected),
        "verdict must be derived from the best row score {best}"
    );
    // The verdict carries its derivation for machine consumers. Thresholds
    // are f32 constants, so compare with an epsilon: 0.39 is not
    // exactly representable in binary.
    let confidence = &body["result"]["confidence"];
    assert!(
        (confidence["confident_threshold"].as_f64().unwrap_or(-1.0) - 0.39).abs() < 1e-6,
        "verdict must name the confident threshold, got {confidence}"
    );
    assert!(
        (confidence["weak_threshold"].as_f64().unwrap_or(-1.0) - 0.34).abs() < 1e-6,
        "verdict must name the weak threshold, got {confidence}"
    );
    assert_eq!(
        confidence["selection_basis"].as_str(),
        Some("corpus_calibrated_confidence_floor"),
        "verdict must name the selection basis, got {confidence}"
    );
    assert_eq!(
        confidence["total_candidates"].as_u64(),
        Some(8),
        "total_candidates covers the pre-truncation pool, got {confidence}"
    );
    assert!(
        (confidence["best_score"].as_f64().unwrap_or(-1.0) - best).abs() < 1e-6,
        "best_score must match the best row score, got {confidence}"
    );

    // Determinism: two identical verbs yield byte-identical verdict objects.
    let first = serde_json::to_string(&body["result"]["confidence"]).expect("serialize");
    let second = serde_json::to_string(&again["result"]["confidence"]).expect("serialize");
    assert_eq!(
        first, second,
        "identical store+query+model must yield byte-identical verdicts"
    );
}

// ── Issue #221: embedded/daemon classifier parity ───────────────────────────
// The daemon's verdict wiring must agree with the library classifier
// (`SemanticConfidence::of_best`): for each query, the daemon's verdict tag
// must equal the classifier applied to the daemon's own best score. This
// locks the wiring, not just the constants — if the daemon ever hardcodes
// divergent thresholds, this fails even when the constants change.
#[cfg(feature = "embeddings")]
#[test]
fn daemon_verdict_matches_library_classifier() {
    use aletheia_egregore::semantic_confidence::SemanticConfidence;

    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-classifier-parity-store");
    build_semantic_fixture_store(&data_dir, 12);

    let queries = semantic_fixture_query_vectors();
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);

    for (idx, query) in queries.iter().enumerate().take(5) {
        let body =
            daemon_semantic_search_body(&metadata, &format!("classifier-parity-{idx}"), query, 5);
        let confidence = &body["result"]["confidence"];
        let daemon_tag = confidence["verdict"].as_str().expect("verdict tag");
        #[allow(clippy::cast_possible_truncation)]
        let best = confidence["best_score"].as_f64().expect("best_score") as f32;
        // Skip near-boundary scores: a 1e-4 score drift across transports
        // could flip the verdict, which is correct behavior, not a bug.
        let near_boundary = [
            aletheia_egregore::semantic_confidence::SEMANTIC_CONFIDENT_THRESHOLD,
            aletheia_egregore::semantic_confidence::SEMANTIC_WEAK_THRESHOLD,
        ]
        .iter()
        .any(|t| (best - t).abs() < 1e-3);
        if near_boundary {
            continue;
        }
        let expected = SemanticConfidence::of_best(best).as_str();
        assert_eq!(
            daemon_tag, expected,
            "daemon verdict wiring must match the library classifier for query {idx} (best {best})"
        );
    }
    daemon.stop();
}

// ── AC6 + AC7: rows are bounded retrieval leads, never raw content or proof ───
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_rows_are_bounded_leads_only() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-leads-store");
    build_semantic_fixture_store(&data_dir, 12);

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);
    let rows = daemon_semantic_rows(&metadata, "sem-leads", &semantic_vec_at(0.2), 5);
    daemon.stop();

    for row in rows.as_array().expect("records array") {
        let obj = row.as_object().expect("each row is an object");
        for key in obj.keys() {
            assert!(
                SEMANTIC_ROW_ALLOWED_KEYS.contains(&key.as_str()),
                "semantic row leaked disallowed key '{key}'; rows must stay bounded leads, got {row}"
            );
        }
    }
}

// ── AC5: missing semantic index → stable machine-readable diagnostic ──────────
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_reports_missing_index() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-noindex-store");

    // Build a structural store with NO embedding index.
    {
        let symbol = GraphRecord::symbol(
            stable_id(&["node", "symbol", "src/lib.rs", "plain"]),
            "function",
            "src/lib.rs".to_owned(),
            SourceSpan {
                start_byte: 0,
                end_byte: 10,
                start_line: 1,
                end_line: 1,
                start_column: None,
                end_column: None,
            },
            "plain".to_owned(),
            "no embedding here".to_owned(),
        );
        let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("structural store should open");
        sink.write_record(&symbol).expect("symbol should write");
        sink.persist_indexes().expect("indexes should persist");
    }

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "sem-noindex",
            "verb": "semantic_search",
            "params": { "query_vector": semantic_vec_at(0.0) }
        }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 422"),
        "missing semantic index should be 422, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(body["ok"], false, "must be ok:false, got {body}");
    assert_eq!(
        body["error"]["code"], "missing_semantic_index",
        "missing index must use a stable code, got {body}"
    );
}

// ── #489: a skipped (corrupt) index must not report as a missing one ──────────
/// `AletheiaDB` 0.2.0 SKIPS a corrupted vector index at load instead of failing
/// the open, so a damaged index reaches the verb looking exactly like a store
/// that was never embedded. Answering it with `missing_semantic_index`
/// ("re-ingest with --embed") would report a data-loss condition as a benign
/// configuration one, so the verb reports its own stable code instead.
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_reports_an_unreadable_index_distinctly() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-corrupt-store");
    build_semantic_fixture_store(&data_dir, 8);

    // Corrupt the metadata file upstream's loader requires, which is exactly
    // the condition it skips the index for.
    let meta = data_dir
        .join("indexes")
        .join("indexes")
        .join("vector")
        .join("embedding")
        .join("meta.idx");
    assert!(meta.is_file(), "fixture must persist {}", meta.display());
    std::fs::write(&meta, b"not a valid meta file").expect("corruption writes");

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "sem-unreadable",
            "verb": "semantic_search",
            "params": { "query_vector": semantic_vec_at(0.0) }
        }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 422"),
        "an unreadable semantic index should be 422, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(body["ok"], false, "must be ok:false, got {body}");
    assert_eq!(
        body["error"]["code"], "semantic_index_unreadable",
        "a skipped index must not be reported as a missing one, got {body}"
    );
    let message = body["error"]["message"]
        .as_str()
        .expect("message is a string");
    assert!(
        message.contains("NOT absent"),
        "the message must refuse the absent framing: {message}"
    );
}

// ── AC5: incompatible embedding dimension → stable diagnostic ─────────────────
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_reports_incompatible_dimension() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-dim-store");
    build_semantic_fixture_store(&data_dir, 12);

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);
    // The fixture index is 4-D; send a 3-D query vector.
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "sem-dim",
            "verb": "semantic_search",
            "params": { "query_vector": [0.1_f32, 0.2, 0.3] }
        }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 422"),
        "dimension mismatch should be 422, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(
        body["error"]["code"], "incompatible_embedding_dimension",
        "dimension mismatch must use a stable code, got {body}"
    );
}

// ── AC5: no-match result is a stable empty success, not an error or fallback ──
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_no_match_is_empty_success() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-empty-store");

    // Enable an embedding index but embed no records → no candidates.
    {
        let mut sink = EmbeddedAletheiaSink::open_with_embeddings(
            &data_dir,
            EmbeddingVectorMap::new(),
            SEMANTIC_FIXTURE_DIM,
        )
        .expect("empty semantic store should open");
        write_default_identity(&mut sink);
        sink.persist_indexes().expect("indexes should persist");
    }

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "sem-empty",
            "verb": "semantic_search",
            "params": { "query_vector": semantic_vec_at(0.0) }
        }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 200"),
        "no-match should still be 200, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(body["ok"], true, "no-match must be ok:true, got {body}");
    assert_eq!(
        body["result"]["records"],
        serde_json::json!([]),
        "no-match must return an empty records array, got {body}"
    );
    assert_eq!(
        body["result"]["page"]["returned"], 0,
        "no-match returned count must be 0, got {body}"
    );
}

// ── AC5: invalid token → unauthorized diagnostic ──────────────────────────────
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_rejects_invalid_token() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-token-store");
    build_semantic_fixture_store(&data_dir, 12);

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);
    let body = serde_json::json!({
        "request_id": "sem-token",
        "verb": "semantic_search",
        "params": { "query_vector": semantic_vec_at(0.0) }
    })
    .to_string();
    let res = http_request(
        &metadata.address,
        &format!(
            "POST /v1/query HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer not-the-real-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 401"),
        "invalid token should be 401, got {res}"
    );
    let parsed = response_json(&res);
    assert_eq!(
        parsed["error"]["code"], "unauthorized",
        "invalid token must use the unauthorized code, got {parsed}"
    );
}

// ── AC5: query timeout → stable diagnostic, no partial result ─────────────────
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_honours_query_timeout() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-timeout-store");
    build_semantic_fixture_store(&data_dir, 12);

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "sem-timeout",
            "verb": "semantic_search",
            "params": { "query_vector": semantic_vec_at(0.0) },
            "budget": { "timeout_ms": 0 }
        }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 408"),
        "zero budget should time out, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(
        body["error"]["code"], "query_timeout",
        "timeout must use the query_timeout code, got {body}"
    );
}

// ── AC5: missing query vector → missing_field diagnostic ──────────────────────
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_requires_query_vector() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-noparam-store");
    build_semantic_fixture_store(&data_dir, 12);

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "sem-noparam",
            "verb": "semantic_search",
            "params": {}
        }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 400"),
        "missing query_vector should be 400, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(
        body["error"]["code"], "missing_field",
        "missing query_vector must use missing_field, got {body}"
    );
}

// ── AC5 (missing daemon): the CLI workflow fails cleanly without a daemon ──────
#[cfg(feature = "embeddings")]
#[test]
fn cli_semantic_daemon_without_running_daemon_errors_cleanly() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("no-daemon-store");

    let assert = Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("query")
        .arg("semantic")
        .arg("find the parser")
        .arg("--daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr).to_string();
    assert!(
        stderr.to_lowercase().contains("daemon"),
        "missing-daemon error should mention the daemon, got: {stderr}"
    );
}

// ── AC8: the verb is documented through the parity client method too ──────────
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_via_client_verb_matches_embedded() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("semantic-client-store");
    build_semantic_fixture_store(&data_dir, 12);

    let query = semantic_vec_at(0.42);
    let reference = embedded_reference_top_k(&data_dir, std::slice::from_ref(&query), 5);
    let expected: Vec<String> = reference[0].iter().map(|(id, _)| id.clone()).collect();

    let mut daemon = start_daemon(&data_dir);
    read_running_metadata(&data_dir);
    let client = DaemonClient::from_data_dir(&data_dir).expect("client should connect");
    let records = client
        .query_verb(
            "semantic_search",
            &serde_json::json!({ "query_vector": query, "limit": 5_u64 }),
            None,
        )
        .expect("client semantic_search should succeed");
    daemon.stop();

    let ids: Vec<String> = records
        .iter()
        .map(|r| r["record_id"].as_str().expect("record_id").to_owned())
        .collect();
    assert_eq!(
        ids, expected,
        "DaemonClient::query_verb semantic_search must match embedded ordering"
    );
}

// ── AC8: documentation describes the daemon semantic verb and its boundaries ──
#[test]
fn daemon_query_doc_documents_semantic_search_verb() {
    let doc_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docs/schema/daemon-query.md");
    let text = std::fs::read_to_string(&doc_path).expect("daemon-query doc should read");
    assert!(
        text.contains("semantic_search"),
        "daemon-query.md must document the semantic_search verb"
    );
    assert!(
        text.contains("query_vector"),
        "daemon-query.md must document the query_vector param"
    );
    for code in [
        "missing_semantic_index",
        "semantic_index_unreadable",
        "incompatible_embedding_dimension",
    ] {
        assert!(
            text.contains(code),
            "daemon-query.md must document the {code} diagnostic"
        );
    }
}

#[test]
fn semantic_guidance_doc_covers_daemon_backed_search() {
    let doc_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docs/cli/semantic-search-guidance.md");
    let text = std::fs::read_to_string(&doc_path).expect("guidance doc should read");
    assert!(
        text.contains("--daemon"),
        "guidance must describe the daemon-backed semantic workflow"
    );
    // When to prefer the structural / boring substitutes.
    assert!(
        text.contains("eg query symbol") && text.contains("eg query file"),
        "guidance must say when eg query symbol / eg query file is the better tool"
    );
    assert!(
        text.contains("rg") || text.contains("ripgrep"),
        "guidance must say when rg is the better tool"
    );
    // Relationship to issue #58's relevance gate.
    assert!(
        text.contains("#58"),
        "guidance must relate daemon semantic search to issue #58's relevance gate"
    );
}

#[test]
#[allow(clippy::too_many_lines, clippy::similar_names)]
fn daemon_observations_for_symbol_supersession() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // 1. Ingest Symbol node
    let cg_ingest = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ofs-ss-cg-ingest",
            "agent_id": "ofs-ss-agent",
            "session_id": "ofs-ss-session",
            "idempotency_key": "ofs-ss-cg-key",
            "domain": "codegraph",
            "created_at": "2026-05-30T00:00:00Z",
            "payload": {
                "records": [{
                    "record_type": "node",
                    "id": "codegraph:v4:ofs-ss-symbol",
                    "kind": "Symbol",
                    "schema_version": SCHEMA_VERSION,
                    "repo_relative_path": "src/lib.rs",
                    "name": "supersession_fn",
                    "symbol_kind": "fn",
                    "span": {"start_byte": 0, "end_byte": 50,
                             "start_line": 10, "end_line": 15},
                    "summary": "fn supersession_fn in src/lib.rs"
                }]
            }
        }),
    );
    assert!(
        cg_ingest.starts_with("HTTP/1.1 200"),
        "symbol ingest failed: {cg_ingest}"
    );

    // 2. Ingest Observations and edges.
    let make_obs_payload = |id_suffix: &str, superseded_by: Option<&str>| -> serde_json::Value {
        let mut node = serde_json::json!({
            "record_type": "node",
            "id": format!("agent_memory:v1:ofs-ss-obs-{}", id_suffix),
            "kind": "Observation",
            "schema_version": 1,
            "agent_id": "ofs-ss-agent",
            "agent_kind": "claude-code",
            "session_id": format!("session-{}", id_suffix),
            "observed_at": "2026-05-30T10:00:00Z",
            "ingested_at": "2026-05-30T10:00:00Z",
            "confidence": "0.9",
            "text": format!("obs {}", id_suffix),
            "summary": format!("Observation {}", id_suffix),
            "evidence_links": [{
                "target_record_id": "codegraph:v4:ofs-ss-symbol",
                "target_domain": "codegraph",
                "relation": "MENTIONS_SYMBOL",
                "confidence": "0.9"
            }]
        });
        if let Some(sub_by) = superseded_by {
            node["superseded_by"] =
                serde_json::json!(format!("agent_memory:v1:ofs-ss-obs-{}", sub_by));
        }
        node
    };

    let obs_a = make_obs_payload("a", Some("b"));
    let obs_b = make_obs_payload("b", Some("c"));
    let obs_c = make_obs_payload("c", None);
    let obs_x = make_obs_payload("x", None);
    let obs_y = make_obs_payload("y", None);
    let obs_u = make_obs_payload("u", None);

    let edge_contradicts = serde_json::json!({
        "record_type": "edge",
        "id": "agent_memory:v1:ofs-ss-edge-contradicts",
        "label": "CONTRADICTS",
        "source": "agent_memory:v1:ofs-ss-obs-x",
        "target": "agent_memory:v1:ofs-ss-obs-y",
        "schema_version": 1,
        "confidence": "1.0",
        "summary": "obs-x contradicts obs-y"
    });

    let am_ingest = http_json(
        &metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "ofs-ss-am-ingest",
            "agent_id": "ofs-ss-agent",
            "session_id": "ofs-ss-session",
            "idempotency_key": "ofs-ss-am-key",
            "domain": "agent_memory",
            "created_at": "2026-05-30T00:00:00Z",
            "payload": {
                "records": [
                    obs_a,
                    obs_b,
                    obs_c,
                    obs_x,
                    obs_y,
                    edge_contradicts,
                    obs_u
                ]
            }
        }),
    );
    assert!(
        am_ingest.starts_with("HTTP/1.1 200"),
        "agent_memory ingest failed: {am_ingest}"
    );

    // Test Case 1: Exclude (default)
    let res_exclude = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "ofs-ss-query-exclude",
            "agent_id": "ofs-ss-agent",
            "verb": "observations_for_symbol",
            "params": {
                "name": "supersession_fn",
                "supersession": "exclude"
            }
        }),
    );
    assert!(
        res_exclude.starts_with("HTTP/1.1 200"),
        "exclude query failed: {res_exclude}"
    );
    let body_exclude = response_json(&res_exclude);
    let result_exclude = &body_exclude["result"];
    let observations_ex = result_exclude["observations"].as_array().expect("array");
    assert_eq!(
        observations_ex.len(),
        2,
        "Exclude mode should only return 2 observations: {observations_ex:?}"
    );
    let ids_ex: Vec<&str> = observations_ex
        .iter()
        .map(|o| o["record_id"].as_str().unwrap())
        .collect();
    assert!(ids_ex.contains(&"agent_memory:v1:ofs-ss-obs-c"));
    assert!(ids_ex.contains(&"agent_memory:v1:ofs-ss-obs-u"));

    let excluded_ex = result_exclude["excluded"].as_array().expect("array");
    assert_eq!(
        excluded_ex.len(),
        4,
        "Exclude mode should exclude 4 observations: {excluded_ex:?}"
    );

    // Test Case 2: Include But Flag
    let res_flag = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "ofs-ss-query-flag",
            "agent_id": "ofs-ss-agent",
            "verb": "observations_for_symbol",
            "params": {
                "name": "supersession_fn",
                "supersession": "include-but-flag"
            }
        }),
    );
    assert!(
        res_flag.starts_with("HTTP/1.1 200"),
        "include-but-flag query failed: {res_flag}"
    );
    let body_flag = response_json(&res_flag);
    let result_flag = &body_flag["result"];
    let observations_fl = result_flag["observations"].as_array().expect("array");
    assert_eq!(
        observations_fl.len(),
        6,
        "IncludeButFlag should return all 6 observations: {observations_fl:?}"
    );

    let get_obs = |id: &str| {
        observations_fl
            .iter()
            .find(|o| o["record_id"].as_str().unwrap() == id)
            .cloned()
            .unwrap()
    };

    let obs_a_fl = get_obs("agent_memory:v1:ofs-ss-obs-a");
    assert_eq!(obs_a_fl["temporal_status"], "superseded");
    let sub_by = obs_a_fl["superseded_by"].as_array().unwrap();
    assert_eq!(sub_by.len(), 1);
    assert_eq!(sub_by[0]["record_id"], "agent_memory:v1:ofs-ss-obs-c");

    let obs_x_fl = get_obs("agent_memory:v1:ofs-ss-obs-x");
    assert_eq!(obs_x_fl["temporal_status"], "contradicted");
    let contra_by = obs_x_fl["contradicted_by"].as_array().unwrap();
    assert_eq!(contra_by.len(), 1);
    assert_eq!(contra_by[0]["record_id"], "agent_memory:v1:ofs-ss-obs-y");

    let obs_u_fl = get_obs("agent_memory:v1:ofs-ss-obs-u");
    assert_eq!(obs_u_fl["temporal_status"], "current");

    daemon.stop();
}

#[test]
fn daemon_observations_for_symbol_invalid_supersession() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "ofs-invalid-ss",
            "agent_id": "ofs-ss-agent",
            "verb": "observations_for_symbol",
            "params": {
                "name": "supersession_fn",
                "supersession": "invalid-value-typo"
            }
        }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 400"),
        "invalid supersession value should return 400, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "invalid supersession parameter should return bad_request error code, got {body}"
    );
}

// ---------------------------------------------------------------------------
// `agent_sessions_for_repo` (issue #112) — the daemon face of
// `eg query sessions <REPO>`. The verb is no longer reserved: it returns the
// same repo-scoped, recency-ordered session digest the CLI prints.
// ---------------------------------------------------------------------------

/// Selector every `agent_sessions_for_repo` fixture answers to.
const SESSIONS_REPO_SELECTOR: &str = "sessions-repo";

/// Raw payload sentinel seeded into the session summary: the digest reduces a
/// summary to a structured label plus a BLAKE3 hash, so these bytes must never
/// appear anywhere in the daemon response.
const SESSIONS_RAW_SENTINEL: &str = "RAW_SESSION_PAYLOAD_SHOULD_NOT_LEAK";

/// Builds the deterministic session-digest fixture: one repository with a file
/// and a symbol, one agent, one session with a templated run and one
/// symbol-citing observation.
///
/// Returned in a fixed order so the same record set can be replayed into a
/// JSONL graph for the CLI parity check.
#[allow(clippy::too_many_lines)]
fn agent_sessions_fixture_records() -> Vec<GraphRecord> {
    let repo_id = stable_id(&["repository", "operator-override", SESSIONS_REPO_SELECTOR]);
    let file_id = stable_id(&["node", "file", &repo_id, "src/lib.rs"]);
    let symbol_id = stable_id(&["node", "symbol", &repo_id, "src/lib.rs", "widget"]);
    let agent_id = agent_memory_stable_id(&["node", "agent", "sessions-agent-1"]);
    let session_id = agent_memory_stable_id(&["node", "agent_session", "sessions-sess-1"]);
    let run_id = agent_memory_stable_id(&["node", "agent_run", "sessions-run-1"]);
    let observation_id = agent_memory_stable_id(&["node", "observation", "sessions-obs-1"]);

    let memory_node = |id: &str, kind: NodeKind, observed: &str, summary: &str| -> GraphRecord {
        let mut record =
            GraphRecord::node(id.to_owned(), kind, None, None, None, summary.to_owned())
                .with_domain("agent_memory", AGENT_MEMORY_SCHEMA_VERSION);
        if let GraphRecord::Node {
            agent_id: node_agent_id,
            agent_kind,
            session_id: node_session_id,
            observed_at,
            ingested_at,
            confidence,
            ..
        } = &mut record
        {
            *node_agent_id = Some("sessions-agent-1".into());
            *agent_kind = Some("claude-code".into());
            *node_session_id = Some("sessions-sess-1".into());
            *observed_at = Some(observed.to_owned().into());
            *ingested_at = Some(observed.to_owned().into());
            *confidence = Some("1.0".into());
        }
        record
    };

    let mut agent = GraphRecord::node(
        agent_id.clone(),
        NodeKind::Agent,
        None,
        None,
        Some("sessions-agent-1".to_owned()),
        "Agent sessions-agent-1".to_owned(),
    )
    .with_domain("agent_memory", AGENT_MEMORY_SCHEMA_VERSION);
    if let GraphRecord::Node {
        agent_id: node_agent_id,
        agent_kind,
        ..
    } = &mut agent
    {
        *node_agent_id = Some("sessions-agent-1".into());
        *agent_kind = Some("claude-code".into());
    }

    vec![
        GraphRecord::node(
            repo_id.clone(),
            NodeKind::Repository,
            None,
            None,
            Some(SESSIONS_REPO_SELECTOR.to_owned()),
            format!("Repository {SESSIONS_REPO_SELECTOR}"),
        )
        .with_domain("codegraph", SCHEMA_VERSION)
        .with_repository_identity(RepositoryIdentityPayload {
            identity_source: IdentitySource::OperatorOverride,
            remote_url: None,
            root_commit_sha: None,
            canonical_path: None,
            basename: SESSIONS_REPO_SELECTOR.to_owned(),
        }),
        GraphRecord::syntax_node(
            file_id.clone(),
            NodeKind::File,
            "src/lib.rs".to_owned(),
            SourceSpan {
                start_byte: 0,
                end_byte: 100,
                start_line: 1,
                end_line: 100,
                start_column: None,
                end_column: None,
            },
            "src/lib.rs".to_owned(),
            "rust",
            "Source file src/lib.rs".to_owned(),
        ),
        GraphRecord::edge(
            EdgeLabel::Contains,
            repo_id,
            file_id.clone(),
            Some("1.0".to_owned()),
            "repository contains file".to_owned(),
        ),
        GraphRecord::syntax_node(
            symbol_id.clone(),
            NodeKind::Symbol,
            "src/lib.rs".to_owned(),
            SourceSpan {
                start_byte: 10,
                end_byte: 40,
                start_line: 10,
                end_line: 20,
                start_column: None,
                end_column: None,
            },
            "widget".to_owned(),
            "rust",
            "Symbol widget".to_owned(),
        ),
        GraphRecord::edge(
            EdgeLabel::Defines,
            file_id,
            symbol_id.clone(),
            Some("1.0".to_owned()),
            "file defines symbol".to_owned(),
        ),
        agent,
        memory_node(
            &session_id,
            NodeKind::AgentSession,
            "2026-03-01T10:00:00Z",
            &format!("AgentSession {SESSIONS_RAW_SENTINEL}"),
        ),
        GraphRecord::agent_memory_edge(
            EdgeLabel::SessionOf,
            session_id.clone(),
            agent_id,
            Some("1.0".to_owned()),
            "session of agent".to_owned(),
        ),
        memory_node(
            &run_id,
            NodeKind::AgentRun,
            "2026-03-01T10:05:00Z",
            "AgentRun outcome=success exit_reason=completed",
        ),
        GraphRecord::agent_memory_edge(
            EdgeLabel::SessionOf,
            run_id,
            session_id.clone(),
            Some("1.0".to_owned()),
            "run of session".to_owned(),
        ),
        memory_node(
            &observation_id,
            NodeKind::Observation,
            "2026-03-01T11:00:00Z",
            "Observation about widget",
        ),
        GraphRecord::agent_memory_edge(
            EdgeLabel::AuthoredBy,
            observation_id.clone(),
            session_id,
            Some("1.0".to_owned()),
            "observation authored by session".to_owned(),
        ),
        GraphRecord::agent_memory_edge(
            EdgeLabel::MentionsSymbol,
            observation_id,
            symbol_id,
            Some("1.0".to_owned()),
            "observation mentions symbol".to_owned(),
        ),
    ]
}

/// Writes the fixture straight into a fresh embedded store (before the daemon
/// takes the write lease), mirroring `seed_observations`/`seed_repository_nodes`.
fn seed_agent_sessions_store(data_dir: &Path) -> Vec<GraphRecord> {
    let records = agent_sessions_fixture_records();
    let mut sink = EmbeddedAletheiaSink::open(data_dir).expect("embedded store should open");
    for record in &records {
        sink.write_record(record)
            .expect("seeded session fixture record should write");
    }
    sink.persist_indexes()
        .expect("seeded session fixture should persist");
    records
}

fn agent_sessions_query(
    metadata: &DaemonMetadata,
    request_id: &str,
    params: &serde_json::Value,
) -> String {
    http_json(
        metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": request_id,
            "agent_id": "sessions-test-agent",
            "verb": "agent_sessions_for_repo",
            "params": params
        }),
    )
}

#[test]
fn agent_sessions_for_repo_returns_digest() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let records = seed_agent_sessions_store(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let res = agent_sessions_query(
        &metadata,
        "sessions-digest",
        &serde_json::json!({ "repo": SESSIONS_REPO_SELECTOR }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 200"),
        "agent_sessions_for_repo must return 200, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(body["ok"], true, "response must be ok:true, got {body}");
    let result = &body["result"];
    assert_eq!(result["verb"], "agent_sessions_for_repo");

    let repo_id = records[0].id();
    assert_eq!(
        result["repository_id"], repo_id,
        "the digest must name the resolved repository, got {body}"
    );
    assert!(
        result["disclaimer"].as_str().is_some_and(|d| !d.is_empty()),
        "the digest must carry the standing disclaimer, got {body}"
    );
    assert_eq!(
        result["unsupported_count_kinds"],
        serde_json::json!(["lesson"]),
        "the digest must disclose unsupported count kinds, got {body}"
    );

    let sessions = result["sessions"].as_array().expect("sessions array");
    assert_eq!(sessions.len(), 1, "exactly one seeded session, got {body}");
    let row = &sessions[0];
    assert_eq!(row["session_id"], "sessions-sess-1");
    assert_eq!(row["trust_class"], "agent_authored");
    assert_eq!(row["agent_id"], "sessions-agent-1");
    assert_eq!(row["first_activity"], "2026-03-01T10:00:00Z");
    assert_eq!(row["last_activity"], "2026-03-01T11:00:00Z");
    assert_eq!(row["run_status"], "outcome_recorded");
    let runs = row["runs"].as_array().expect("runs array");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["outcome"], "success");
    assert_eq!(runs[0]["exit_reason"], "completed");
    assert_eq!(row["record_counts"]["observation"], 1);
    assert!(
        row["record_counts"]["lesson"].is_null(),
        "lesson has no backing node kind and must be null, got {body}"
    );
}

#[test]
fn agent_sessions_for_repo_missing_repo_param_is_bad_request() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_sessions_store(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let res = agent_sessions_query(&metadata, "sessions-missing-repo", &serde_json::json!({}));
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 400"),
        "a missing repository selector must be a 400, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(body["ok"], false, "error must have ok:false, got {body}");
    assert_eq!(
        body["error"]["code"], "missing_field",
        "a missing selector must report missing_field, got {body}"
    );
    assert_eq!(
        body["error"]["field"], "params.repo",
        "the error must name params.repo, got {body}"
    );
}

#[test]
fn agent_sessions_for_repo_unknown_selector_maps_to_unknown_repository_selector() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_sessions_store(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let res = agent_sessions_query(
        &metadata,
        "sessions-unknown-repo",
        &serde_json::json!({ "repo": "no-such-repository-xyz" }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 400"),
        "an unknown selector must be a 400, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(body["ok"], false, "error must have ok:false, got {body}");
    assert_eq!(
        body["error"]["code"], "unknown_repository_selector",
        "an unknown selector must reuse the shared selector mapping, got {body}"
    );
}

#[test]
fn agent_sessions_for_repo_accepts_repository_id_alias() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_sessions_store(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let canonical = agent_sessions_query(
        &metadata,
        "sessions-alias-canonical",
        &serde_json::json!({ "repo": SESSIONS_REPO_SELECTOR }),
    );
    let aliased = agent_sessions_query(
        &metadata,
        "sessions-alias-aliased",
        &serde_json::json!({ "repository_id": SESSIONS_REPO_SELECTOR }),
    );
    daemon.stop();

    assert!(
        aliased.starts_with("HTTP/1.1 200"),
        "params.repository_id must be accepted as an alias of params.repo, got {aliased}"
    );
    assert!(
        canonical.starts_with("HTTP/1.1 200"),
        "params.repo must resolve, got {canonical}"
    );
    assert_eq!(
        response_json(&aliased)["result"],
        response_json(&canonical)["result"],
        "the alias must produce the identical digest"
    );
}

#[test]
fn agent_sessions_for_repo_never_leaks_raw_payloads() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_sessions_store(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let res = agent_sessions_query(
        &metadata,
        "sessions-no-raw-payload",
        &serde_json::json!({ "repo": SESSIONS_REPO_SELECTOR }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 200"),
        "agent_sessions_for_repo must return 200, got {res}"
    );
    assert!(
        !res.contains(SESSIONS_RAW_SENTINEL),
        "the stored session summary must never reach the daemon response body, got {res}"
    );
    let row = &response_json(&res)["result"]["sessions"][0];
    assert_eq!(
        row["summary_label"], "AgentSession by sessions-agent-1:sessions-sess-1",
        "the summary must be reduced to a structured label, got {row}"
    );
    assert!(
        row["summary_hash"]
            .as_str()
            .is_some_and(|hash| hash.starts_with("blake3:")),
        "the stored summary is exposed only as a BLAKE3 handle, got {row}"
    );
}

#[test]
fn agent_sessions_for_repo_limit_out_of_range_is_invalid_limit() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_sessions_store(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let res = agent_sessions_query(
        &metadata,
        "sessions-limit-zero",
        &serde_json::json!({ "repo": SESSIONS_REPO_SELECTOR, "limit": 0 }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 400"),
        "an out-of-range limit must be a 400, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(body["ok"], false, "error must have ok:false, got {body}");
    assert_eq!(
        body["error"]["code"], "invalid_limit",
        "an out-of-range limit is distinct from a shape error, got {body}"
    );
    assert_eq!(
        body["error"]["field"], "params.limit",
        "the error must name params.limit, got {body}"
    );
    assert_eq!(
        body["error"]["message"], "params.limit must be between 1 and 200 (default 20)",
        "the message must state the accepted range and the default, got {body}"
    );
}

#[test]
fn agent_sessions_for_repo_non_integer_limit_is_bad_request() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_sessions_store(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let res = agent_sessions_query(
        &metadata,
        "sessions-limit-not-integer",
        &serde_json::json!({ "repo": SESSIONS_REPO_SELECTOR, "limit": "twenty" }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 400"),
        "a non-integer limit must be a 400, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "a shape error stays bad_request, distinct from invalid_limit, got {body}"
    );
    assert_eq!(
        body["error"]["field"], "params.limit",
        "the error must name params.limit, got {body}"
    );
}

#[test]
fn agent_sessions_for_repo_non_string_alias_names_the_key_the_caller_sent() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_sessions_store(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let res = agent_sessions_query(
        &metadata,
        "sessions-non-string-alias",
        &serde_json::json!({ "repository_id": 42 }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 400"),
        "a non-string selector must be a 400, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(body["error"]["code"], "bad_request", "got {body}");
    assert_eq!(
        body["error"]["field"], "params.repository_id",
        "the error must name the key the CALLER sent, not the canonical alias \
         target it is rewrapped under, got {body}"
    );
}

#[test]
fn agent_sessions_for_repo_matches_cli_payload() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let records = seed_agent_sessions_store(&data_dir);

    // The same record set, replayed as a JSONL graph for the CLI lane.
    let graph_path = temp.path().join("sessions-parity.jsonl");
    let mut jsonl = String::new();
    for record in &records {
        jsonl.push_str(&serde_json::to_string(record).expect("record should serialize"));
        jsonl.push('\n');
    }
    fs::write(&graph_path, jsonl).expect("write parity graph");

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    let res = agent_sessions_query(
        &metadata,
        "sessions-cli-parity",
        &serde_json::json!({ "repo": SESSIONS_REPO_SELECTOR }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 200"),
        "agent_sessions_for_repo must return 200, got {res}"
    );
    let daemon_result = response_json(&res)["result"].clone();

    let cli_output = Command::cargo_bin("egregore")
        .expect("binary should run")
        .args(["query", "sessions", SESSIONS_REPO_SELECTOR, "--graph"])
        .arg(&graph_path)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let cli: serde_json::Value =
        serde_json::from_slice(&cli_output).expect("CLI stdout must be one JSON envelope");

    for field in [
        "repository_id",
        "repository",
        "disclaimer",
        "unsupported_count_kinds",
        "sessions",
        "diagnostics",
    ] {
        assert_eq!(
            daemon_result[field], cli[field],
            "daemon and CLI must agree on `{field}`; daemon={daemon_result} cli={cli}"
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn agent_sessions_for_repo_budget_max_results_bounds_rows() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");

    // The standard fixture plus a SECOND, newer session citing the same
    // symbol, so a row cap of 1 has something real to truncate.
    let repo_id = stable_id(&["repository", "operator-override", SESSIONS_REPO_SELECTOR]);
    let symbol_id = stable_id(&["node", "symbol", &repo_id, "src/lib.rs", "widget"]);
    let session2_id = agent_memory_stable_id(&["node", "agent_session", "sessions-sess-2"]);
    let obs2_id = agent_memory_stable_id(&["node", "observation", "sessions-obs-2"]);
    let second_session_node = |id: &str, kind: NodeKind, observed: &str| -> GraphRecord {
        let mut record = GraphRecord::node(
            id.to_owned(),
            kind,
            None,
            None,
            None,
            "second session".to_owned(),
        )
        .with_domain("agent_memory", AGENT_MEMORY_SCHEMA_VERSION);
        if let GraphRecord::Node {
            agent_id: node_agent_id,
            agent_kind,
            session_id: node_session_id,
            observed_at,
            ingested_at,
            confidence,
            ..
        } = &mut record
        {
            *node_agent_id = Some("sessions-agent-1".into());
            *agent_kind = Some("claude-code".into());
            *node_session_id = Some("sessions-sess-2".into());
            *observed_at = Some(observed.to_owned().into());
            *ingested_at = Some(observed.to_owned().into());
            *confidence = Some("1.0".into());
        }
        record
    };
    let mut records = agent_sessions_fixture_records();
    records.push(second_session_node(
        &session2_id,
        NodeKind::AgentSession,
        "2026-03-02T10:00:00Z",
    ));
    records.push(second_session_node(
        &obs2_id,
        NodeKind::Observation,
        "2026-03-02T11:00:00Z",
    ));
    records.push(GraphRecord::agent_memory_edge(
        EdgeLabel::AuthoredBy,
        obs2_id.clone(),
        session2_id,
        Some("1.0".to_owned()),
        "observation authored by session".to_owned(),
    ));
    records.push(GraphRecord::agent_memory_edge(
        EdgeLabel::MentionsSymbol,
        obs2_id,
        symbol_id,
        Some("1.0".to_owned()),
        "observation mentions symbol".to_owned(),
    ));
    let mut sink = EmbeddedAletheiaSink::open(&data_dir).expect("embedded store should open");
    for record in &records {
        sink.write_record(record)
            .expect("seeded session fixture record should write");
    }
    sink.persist_indexes()
        .expect("seeded session fixture should persist");
    drop(sink);

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // `params.limit` allows 200 rows, but the common budget contract caps the
    // response at `budget.max_results` = 1: the effective limit is the MINIMUM.
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "sessions-budget-cap",
            "agent_id": "sessions-test-agent",
            "verb": "agent_sessions_for_repo",
            "params": { "repo": SESSIONS_REPO_SELECTOR, "limit": 200 },
            "budget": { "max_results": 1 }
        }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 200"),
        "a budget-capped digest is still a 200, got {res}"
    );
    let result = &response_json(&res)["result"];
    let sessions = result["sessions"].as_array().expect("sessions array");
    assert_eq!(
        sessions.len(),
        1,
        "budget.max_results must bound the rows, got {result}"
    );
    assert_eq!(
        sessions[0]["session_id"], "sessions-sess-2",
        "the surviving row must be the newest session, got {result}"
    );
    let diagnostics = result["diagnostics"].as_array().expect("diagnostics");
    let truncated = diagnostics
        .iter()
        .find(|d| d["code"] == "results_truncated")
        .unwrap_or_else(|| panic!("a budget-capped digest must disclose truncation: {result}"));
    assert_eq!(truncated["matched"], 2, "true total, got {truncated}");
    assert_eq!(truncated["returned"], 1, "returned rows, got {truncated}");
    assert_eq!(
        truncated["limit"], 1,
        "the cap that ACTUALLY applied (the budget), got {truncated}"
    );
}

#[test]
fn agent_sessions_for_repo_zero_budget_never_reports_no_sessions() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_sessions_store(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // budget.max_results: 0 truncates every matched row away, but the
    // repository genuinely HAS a scoped session — `no_sessions` would claim
    // otherwise and must not appear alongside `results_truncated`.
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "sessions-zero-budget",
            "agent_id": "sessions-test-agent",
            "verb": "agent_sessions_for_repo",
            "params": { "repo": SESSIONS_REPO_SELECTOR },
            "budget": { "max_results": 0 }
        }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 200"),
        "a zero-budget digest is still a 200, got {res}"
    );
    let result = &response_json(&res)["result"];
    assert_eq!(
        result["sessions"],
        serde_json::json!([]),
        "zero budget truncates every row, got {result}"
    );
    let diagnostics = result["diagnostics"].as_array().expect("diagnostics");
    assert!(
        diagnostics.iter().any(|d| d["code"] == "results_truncated"),
        "the zero-row response must disclose truncation, got {result}"
    );
    assert!(
        !diagnostics.iter().any(|d| d["code"] == "no_sessions"),
        "a budget-truncated repo with real sessions must never report \
         no_sessions, got {result}"
    );
}

#[test]
fn agent_sessions_for_repo_negative_limit_is_invalid_limit_not_bad_request() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_sessions_store(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // -1 is a WELL-FORMED integer, just outside the 1..=200 range: the
    // diagnosis must be `invalid_limit`, never `bad_request` ("not an
    // integer"), which would misdescribe the input.
    let res = agent_sessions_query(
        &metadata,
        "sessions-negative-limit",
        &serde_json::json!({ "repo": SESSIONS_REPO_SELECTOR, "limit": -1 }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 400"),
        "an out-of-range limit must be a 400, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(
        body["error"]["code"], "invalid_limit",
        "a negative but well-formed integer is out-of-range, not a shape \
         error, got {body}"
    );
    assert_eq!(
        body["error"]["field"], "params.limit",
        "the error must name params.limit, got {body}"
    );
}

#[test]
fn agent_sessions_for_repo_limit_wider_than_u64_is_bad_request_not_misclassified() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_sessions_store(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // 2^64 overflows both i64 and u64: once parsed, this is indistinguishable
    // from an ordinary whole-valued float (`1.0`, `2e0`) without the
    // `arbitrary_precision` feature this crate does not enable (see the
    // sibling test `agent_sessions_for_repo_whole_valued_float_limit_is_bad_request`,
    // which proves the reverse direction of the SAME ambiguity). The request
    // body is hand-built to exercise the raw wire payload rather than going
    // through `serde_json::to_value`, which cannot even construct a number
    // this large. `bad_request` here is a documented, honest limit, not a bug.
    let body = format!(
        "{{\"request_id\":\"sessions-huge-limit\",\"agent_id\":\"sessions-test-agent\",\
         \"verb\":\"agent_sessions_for_repo\",\"params\":{{\"repo\":\"{SESSIONS_REPO_SELECTOR}\",\
         \"limit\":18446744073709551616}}}}"
    );
    let res = http_request(
        &metadata.address,
        &format!(
            "POST /v1/query HTTP/1.1\r\nHost: egregore\r\nAuthorization: Bearer {}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            metadata.token,
            body.len()
        ),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 400"),
        "an unrepresentable limit must be a 400, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(
        body["error"]["code"], "bad_request",
        "indistinguishable from a whole-valued float once parsed, got {body}"
    );
}

#[test]
fn agent_sessions_for_repo_whole_valued_float_limit_is_bad_request() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_sessions_store(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // `1.0` is LEXICALLY a float (it has a decimal point), even though its
    // VALUE happens to be a whole number in range. It must stay `bad_request`
    // ("not an integer") -- never reclassified as `invalid_limit` just
    // because `fract() == 0.0`, which would conflate it with the genuinely
    // out-of-range-integer case the sibling test covers.
    for limit_literal in ["1.0", "2e0"] {
        let res = agent_sessions_query(
            &metadata,
            "sessions-float-limit",
            &serde_json::json!({ "repo": SESSIONS_REPO_SELECTOR, "limit": serde_json::from_str::<serde_json::Value>(limit_literal).unwrap() }),
        );
        assert!(
            res.starts_with("HTTP/1.1 400"),
            "a float-shaped limit ({limit_literal}) must be a 400, got {res}"
        );
        let body = response_json(&res);
        assert_eq!(
            body["error"]["code"], "bad_request",
            "{limit_literal} is a FLOAT shape, not an out-of-range integer, got {body}"
        );
    }
    daemon.stop();
}

#[test]
fn agent_sessions_for_repo_rejects_as_of_valid_time() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_sessions_store(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    // This lane has no temporal selectors in this slice: an `as_of.valid_time`
    // must be REJECTED, never silently dropped in favor of the current-state
    // digest — that would answer an unrequested (and here, malformed) question
    // with a misleading 200.
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "sessions-as-of-rejected",
            "agent_id": "sessions-test-agent",
            "verb": "agent_sessions_for_repo",
            "params": { "repo": SESSIONS_REPO_SELECTOR },
            "as_of": { "valid_time": "not-a-real-timestamp" }
        }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 501"),
        "an unsupported as_of.valid_time must be rejected, not silently \
         answered, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(body["ok"], false, "error must have ok:false, got {body}");
    assert_eq!(body["error"]["code"], "not_implemented", "got {body}");
}

// The delay hook this test arms (`EGREGORE_TEST_SESSIONS_PRE_DIGEST_DELAY_MS`
// in `src/daemon.rs`) is itself `#[cfg(debug_assertions)]`, compiled out of
// release binaries entirely. Under `cargo test --release` the hook would be
// absent, the injected delay would never happen, and the request would
// return a fast 200 instead of the asserted 408 — an unrelated build-profile
// difference failing this test, not a real regression. Gate the test the
// same way as its hook so the two can never drift out of sync.
#[cfg(debug_assertions)]
#[test]
fn agent_sessions_for_repo_timeout_fires_only_after_pre_digest_check_passes() {
    // Proves the SECOND (post-digest) `check_query_budget` call in
    // `handle_verb_agent_sessions_for_repo` is load-bearing, not the first.
    // A prior version of this verb checked the deadline once before calling
    // `sessions_for_repo` and never again; removing that second check would
    // not fail without a test like this one, since
    // `daemon_semantic_search_honours_query_timeout` only exercises
    // `handle_query`'s global `budget.timeout_ms == 0` short-circuit, which
    // fires before ANY verb-specific code runs.
    //
    // An earlier version of this test tried to reach this proof by timing a
    // large (800-session) store and deriving a "tight" deadline as a
    // fraction of a measured warm-run total. That was flagged as
    // insufficiently rigorous: nothing bounds `load_cross_domain_records` +
    // `RepositoryIndex::build` (the PRE-digest work) staying under that
    // fraction on every machine, so the derived deadline could not prove
    // *which* of the two checks actually caught it — deleting the
    // post-digest check might still leave the test green if the pre-digest
    // check happened to fire first on a slower CI runner.
    //
    // This version removes the guesswork entirely via a debug-build-only
    // delay hook (`EGREGORE_TEST_SESSIONS_PRE_DIGEST_DELAY_MS`, compiled out
    // of release binaries) that sleeps immediately AFTER the pre-digest
    // check and BEFORE computing the digest. Against the small standard
    // fixture (pre-digest work: sub-millisecond) with a deadline set well
    // above realistic pre-digest time but well below the injected delay,
    // the pre-digest check is deterministically guaranteed to pass — so a
    // 408 can only come from the post-digest check. Removing that check
    // would deterministically flip this test to 200 on every machine.
    //
    // A well-founded follow-up: the assumption above ("pre-digest work
    // finishes within 30ms") is exactly the kind of machine-dependent claim
    // the calibration approach was rejected for making. A slow or
    // contended CI worker could in principle exceed 30ms of REAL pre-digest
    // work and get 408 from the FIRST check, never reaching the delay hook
    // at all — which would leave this test green even with the
    // post-digest check deleted. Closing that gap needs a signal that the
    // request actually passed through the delay, not just the final status
    // code: this test therefore also asserts the request's wall-clock
    // duration is at least close to the injected delay. A 408 returned by
    // the pre-digest check (before the delay hook ever runs) would return
    // in a few milliseconds, not 150ms+ — so this positively proves
    // execution reached and completed the delay before the timeout fired.
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_sessions_store(&data_dir);
    let delay_ms: u64 = 150;
    let mut daemon = start_daemon_with_env(
        &data_dir,
        &[(
            "EGREGORE_TEST_SESSIONS_PRE_DIGEST_DELAY_MS",
            &delay_ms.to_string(),
        )],
    );
    let metadata = read_metadata(&data_dir);

    // 30ms comfortably exceeds real pre-digest work on the tiny fixture
    // (load + index-build over a handful of records) while sitting well
    // below the 150ms injected delay, so the deadline is crossed strictly
    // between the two checks, never before the first one runs.
    let started = Instant::now();
    let res = http_json(
        &metadata,
        "POST",
        "/v1/query",
        &serde_json::json!({
            "request_id": "sessions-pre-digest-delay-timeout",
            "agent_id": "sessions-test-agent",
            "verb": "agent_sessions_for_repo",
            "params": { "repo": SESSIONS_REPO_SELECTOR },
            "budget": { "timeout_ms": 30 }
        }),
    );
    let elapsed = started.elapsed();
    daemon.stop();

    // A margin below the full 150ms tolerates normal scheduling jitter
    // around the sleep call while still being far above anything a
    // pre-digest-only failure (a few milliseconds) could produce — so this
    // assertion cannot pass unless execution actually reached and ran the
    // delay hook, proving the pre-digest check passed first.
    assert!(
        elapsed >= Duration::from_millis(120),
        "the request returned in {elapsed:?}, too fast to have passed \
         through the {delay_ms}ms delay hook — this means the PRE-digest \
         check (not the post-digest one under test) is what produced the \
         response, so this run does not prove what it claims"
    );

    assert!(
        res.starts_with("HTTP/1.1 408"),
        "a deadline crossed only by the post-pre-digest-check delay must \
         still time out, got {res}"
    );
    let body = response_json(&res);
    assert_eq!(
        body["error"]["code"], "query_timeout",
        "timeout must use the query_timeout code, got {body}"
    );
}

#[test]
fn agent_sessions_for_repo_pre_digest_delay_hook_does_not_fire_without_the_env_var() {
    // Sanity check on the test hook itself: with the SAME env var never set,
    // an ordinary request against the same fixture succeeds — the delay is
    // opt-in per request/process, never an ambient slowdown. This
    // deliberately does NOT assert an absolute wall-clock upper bound: a
    // slow or contended CI worker can legitimately take longer than any
    // fixed ceiling for an ordinary request, for reasons unrelated to this
    // hook, which would make the ceiling flaky rather than meaningful. The
    // 200 itself is the signal — a leaking (always-on) hook would instead
    // time out or otherwise fail the request under the daemon's normal
    // budget, which this still catches.
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    seed_agent_sessions_store(&data_dir);
    let mut daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);

    let res = agent_sessions_query(
        &metadata,
        "sessions-no-delay-hook",
        &serde_json::json!({ "repo": SESSIONS_REPO_SELECTOR }),
    );
    daemon.stop();

    assert!(
        res.starts_with("HTTP/1.1 200"),
        "without the delay hook armed, a normal query must succeed, got {res}"
    );
}

// ── `query resolve` through the daemon's `resolve_record` verb (issue #160) ──

/// A fixed, well-formed codegraph handle for daemon resolve tests.
const RESOLVE_TEST_ID: &str =
    "codegraph:v1:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// Builds a minimal Symbol node with a temporal block for daemon resolve tests.
fn resolve_test_symbol(start_line: u32, commit: &str, valid_time: &str) -> serde_json::Value {
    serde_json::json!({
        "record_type": "node",
        "id": RESOLVE_TEST_ID,
        "kind": "Symbol",
        "schema_version": 1,
        "summary": "daemon resolve test fixture",
        "user_context": {},
        "name": "target",
        "repo_relative_path": "src/lib.rs",
        "span": {
            "start_byte": 0,
            "end_byte": 10,
            "start_line": start_line,
            "end_line": start_line,
            "start_column": 1,
            "end_column": 10
        },
        "signature": "pub fn target() -> u32",
        "content_signature": format!("content@{start_line}"),
        "temporal": {
            "git_commit": commit,
            "git_parent_commits": [],
            "valid_time": valid_time,
            "observed_at": valid_time
        },
    })
}

/// Ingests `records` into the daemon at `metadata` and asserts HTTP 200.
fn ingest_records_for_resolve(metadata: &DaemonMetadata, records: &[serde_json::Value]) {
    let res = http_json(
        metadata,
        "POST",
        "/v1/records/ingest",
        &serde_json::json!({
            "request_id": "resolve-ingest",
            "agent_id": "resolve-agent",
            "session_id": "resolve-session",
            "idempotency_key": "resolve-ingest-key",
            "domain": "codegraph",
            "created_at": "2026-05-19T00:00:00Z",
            "payload": { "records": records }
        }),
    );
    assert!(
        res.starts_with("HTTP/1.1 200"),
        "resolve ingest should succeed, got {res}"
    );
}

/// Starts a daemon with two temporal versions of one symbol ingested:
/// c1 (`aaa…`, line 1, 2026-03-01) and c2 (`bbb…`, line 5, 2026-03-03).
/// Returns the temp dir guard, the running daemon, and the data dir.
fn start_daemon_with_resolve_history() -> (tempfile::TempDir, RunningDaemon, PathBuf) {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let daemon = start_daemon(&data_dir);
    let metadata = read_metadata(&data_dir);
    ingest_records_for_resolve(
        &metadata,
        &[
            resolve_test_symbol(
                1,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "2026-03-01T00:00:00Z",
            ),
            resolve_test_symbol(
                5,
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "2026-03-03T00:00:00Z",
            ),
        ],
    );
    // Re-read metadata after ingest so the daemon has flushed; the CLI only
    // needs the data dir.
    (temp, daemon, data_dir)
}

#[test]
fn eg_query_resolve_daemon_current_is_valid() {
    let (_temp, mut daemon, data_dir) = start_daemon_with_resolve_history();
    let output = Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("query")
        .arg("resolve")
        .arg(RESOLVE_TEST_ID)
        .arg("--daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--format")
        .arg("json")
        .output()
        .expect("query resolve should run");
    daemon.stop();
    assert!(
        output.status.success(),
        "daemon resolve should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let answer: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be JSON");
    assert_eq!(answer["record_id"], RESOLVE_TEST_ID);
    assert_eq!(answer["verdict"], "valid");
    assert_eq!(answer["repo_relative_path"], "src/lib.rs");
    // The current view is the c2 version (line 5).
    assert_eq!(answer["span"]["start_line"], 5);
}

#[test]
fn eg_query_resolve_daemon_at_pins_the_old_snapshot() {
    let (_temp, mut daemon, data_dir) = start_daemon_with_resolve_history();
    let output = Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("query")
        .arg("resolve")
        .arg(RESOLVE_TEST_ID)
        .arg("--daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--at")
        .arg("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .arg("--format")
        .arg("json")
        .output()
        .expect("query resolve should run");
    daemon.stop();
    assert!(
        output.status.success(),
        "daemon resolve --at should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let answer: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be JSON");
    assert_eq!(answer["record_id"], RESOLVE_TEST_ID);
    // c1's coordinates (line 1) differ from the current view (line 5).
    assert_eq!(answer["verdict"], "drifted");
    assert_eq!(answer["span"]["start_line"], 1);
    assert_eq!(answer["current_span"]["start_line"], 5);
    assert!(answer["detail"].is_string());
}

#[test]
fn eg_query_resolve_daemon_as_of_pins_the_old_snapshot() {
    let (_temp, mut daemon, data_dir) = start_daemon_with_resolve_history();
    let output = Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("query")
        .arg("resolve")
        .arg(RESOLVE_TEST_ID)
        .arg("--daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--as-of")
        .arg("2026-03-02T00:00:00Z")
        .arg("--format")
        .arg("json")
        .output()
        .expect("query resolve should run");
    daemon.stop();
    assert!(
        output.status.success(),
        "daemon resolve --as-of should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let answer: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be JSON");
    assert_eq!(answer["record_id"], RESOLVE_TEST_ID);
    assert_eq!(answer["verdict"], "drifted");
    assert_eq!(answer["span"]["start_line"], 1);
    assert_eq!(answer["current_span"]["start_line"], 5);
}

#[test]
fn eg_query_resolve_daemon_dangling_is_exit_two() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let data_dir = temp.path().join("store");
    let mut daemon = start_daemon(&data_dir);
    let output = Command::cargo_bin("egregore")
        .expect("binary should run")
        .arg("query")
        .arg("resolve")
        .arg("codegraph:v1:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff")
        .arg("--daemon")
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--format")
        .arg("json")
        .output()
        .expect("query resolve should run");
    daemon.stop();
    assert_eq!(
        output.status.code(),
        Some(2),
        "dangling daemon resolve should exit 2, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout should be JSON");
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["error"]["code"], "dangling_handle");
}

// ════════════════════════════════════════════════════════════════════════════
// #59/#53 — the #104 identity gate and transaction time on `semantic_search`
//
// The daemon used to check only the vector WIDTH, so a store indexed by a
// different model of the same width answered with a confident ranking across
// incompatible spaces. It now runs the embedded lane's full gate, and
// `as_of.transaction_time` answers as the store knew it at a past instant.
// ════════════════════════════════════════════════════════════════════════════

#[cfg(feature = "embeddings")]
fn semantic_symbol(name: &str, line: usize) -> GraphRecord {
    GraphRecord::symbol(
        stable_id(&["node", "symbol", "src/lib.rs", name]),
        "function",
        "src/lib.rs".to_owned(),
        SourceSpan {
            start_byte: 0,
            end_byte: 10 + line,
            start_line: line,
            end_line: line,
            start_column: None,
            end_column: None,
        },
        name.to_owned(),
        format!("fixture symbol {name}"),
    )
}

/// Writes `names` (each with its synthetic vector) into the store, plus the
/// index identity `identity` when given, then persists and closes.
#[cfg(feature = "embeddings")]
fn write_semantic_phase(
    data_dir: &Path,
    names: &[(&str, f32)],
    identity: Option<&aletheia_egregore::ir::EmbeddingModel>,
) -> Vec<String> {
    let mut vectors = EmbeddingVectorMap::new();
    let mut records = Vec::new();
    for (index, (name, theta)) in names.iter().enumerate() {
        let record = semantic_symbol(name, index + 1);
        vectors.insert(
            EmbeddingVectorKey::from_record(&record).expect("symbol must be embeddable"),
            semantic_vec_at(*theta),
        );
        records.push(record);
    }
    let mut sink =
        EmbeddedAletheiaSink::open_with_embeddings(data_dir, vectors, SEMANTIC_FIXTURE_DIM)
            .expect("semantic store should open");
    if let Some(model) = identity {
        sink.write_record(&aletheia_egregore::embeddings::embedding_index_identity_record(model))
            .expect("identity should write");
    }
    for record in &records {
        sink.write_record(record).expect("record should write");
    }
    sink.persist_indexes().expect("indexes should persist");
    drop(sink);
    records.iter().map(|r| r.id().to_owned()).collect()
}

#[cfg(feature = "embeddings")]
fn semantic_query(
    metadata: &DaemonMetadata,
    params: &serde_json::Value,
    as_of: Option<&serde_json::Value>,
) -> (String, serde_json::Value) {
    let mut body = serde_json::json!({
        "request_id": "sem-gate",
        "verb": "semantic_search",
        "params": params,
        "budget": { "timeout_ms": 25_000 },
    });
    if let Some(as_of) = as_of {
        body["as_of"] = as_of.clone();
    }
    let res = http_json(metadata, "POST", "/v1/query", &body);
    let status = res.split_whitespace().nth(1).unwrap_or_default().to_owned();
    (status, response_json(&res))
}

#[cfg(feature = "embeddings")]
fn other_model(dim: usize) -> aletheia_egregore::ir::EmbeddingModel {
    let mut model = aletheia_egregore::embeddings::default_embedding_model_identity(dim);
    "fixture/other-model".clone_into(&mut model.name);
    model
}

#[cfg(feature = "embeddings")]
fn pin_between_commits() -> String {
    thread::sleep(Duration::from_millis(20));
    let pin = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    thread::sleep(Duration::from_millis(20));
    pin
}

/// A legacy store (vector index, no recorded identity) is UNVERIFIABLE over
/// the daemon exactly as on the local lane — never assumed compatible.
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_refuses_unrecorded_identity() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("store");
    write_semantic_phase(&data_dir, &[("a", 0.0), ("b", 1.0)], None);

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);
    let (status, body) = semantic_query(
        &metadata,
        &serde_json::json!({ "query_vector": semantic_vec_at(0.1) }),
        None,
    );
    daemon.stop();

    assert_eq!(status, "422", "{body}");
    assert_eq!(body["error"]["code"], "embedding_identity_unrecorded");
    let details = &body["error"]["details"];
    assert_eq!(details["code"], "embedding_identity_unrecorded", "{body}");
    assert_eq!(details["index_dimensions"], SEMANTIC_FIXTURE_DIM);
    assert!(details["remedy"].as_str().is_some_and(|r| !r.is_empty()));
    assert!(
        details.get("query_vector").is_none() && !body.to_string().contains("0.0998"),
        "refusals never echo the query vector: {body}"
    );
}

/// Same width, different model: the silent-failure case. A declared identity
/// that differs from the recorded one is refused with the CLI's exit-10 code
/// and the differing fields; the matching identity answers, and the answer
/// discloses where its identity came from.
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_gates_on_the_declared_model_identity() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("store");
    let recorded = other_model(SEMANTIC_FIXTURE_DIM);
    write_semantic_phase(&data_dir, &[("a", 0.0), ("b", 1.0)], Some(&recorded));

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);
    let vector = semantic_vec_at(0.1);
    // No declared identity: the daemon assumes the built-in default model,
    // which did NOT build this index — refused, never ranked.
    let (assumed_status, assumed) = semantic_query(
        &metadata,
        &serde_json::json!({ "query_vector": vector }),
        None,
    );
    // The built-in identity declared explicitly: same refusal.
    let default_identity =
        aletheia_egregore::embeddings::default_embedding_model_identity(SEMANTIC_FIXTURE_DIM);
    let (declared_status, declared) = semantic_query(
        &metadata,
        &serde_json::json!({ "query_vector": vector, "query_identity": default_identity }),
        None,
    );
    // The model that built the index answers.
    let (ok_status, ok) = semantic_query(
        &metadata,
        &serde_json::json!({ "query_vector": vector, "query_identity": recorded }),
        None,
    );
    // A declared width that disagrees with the vector is malformed.
    let (bad_status, bad) = semantic_query(
        &metadata,
        &serde_json::json!({ "query_vector": vector, "query_identity": other_model(8) }),
        None,
    );
    daemon.stop();

    for (status, body) in [(&assumed_status, &assumed), (&declared_status, &declared)] {
        assert_eq!(status, "422", "{body}");
        assert_eq!(body["error"]["code"], "embedding_model_mismatch");
        assert_eq!(body["error"]["details"]["code"], "embedding_model_mismatch");
        assert_eq!(
            body["error"]["details"]["differing_fields"],
            serde_json::json!(["name"])
        );
        assert_eq!(
            body["error"]["details"]["indexed_model"]["name"],
            "fixture/other-model"
        );
    }
    assert_eq!(assumed["error"], declared["error"]);

    assert_eq!(ok_status, "200", "{ok}");
    assert_eq!(ok["result"]["query_identity_basis"], "declared");
    assert_eq!(
        ok["result"]["embedding_provenance"]["query_model"]["name"], "fixture/other-model",
        "provenance names the identity the gate checked: {ok}"
    );
    assert_eq!(semantic_row_ids(&ok["result"]["records"]).len(), 2);

    assert_eq!(bad_status, "400", "{bad}");
    assert_eq!(bad["error"]["field"], "params.query_identity");
}

/// `semantic_search` has no valid-time axis: naming one is refused, never
/// silently answered with the current-state ranking.
#[cfg(feature = "embeddings")]
#[test]
fn daemon_semantic_search_refuses_valid_time() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("store");
    build_semantic_fixture_store(&data_dir, 4);

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);
    let (status, body) = semantic_query(
        &metadata,
        &serde_json::json!({ "query_vector": semantic_vec_at(0.1) }),
        Some(&serde_json::json!({ "valid_time": "2026-01-01T00:00:00Z" })),
    );
    daemon.stop();

    assert_eq!(status, "501", "{body}");
    assert_eq!(body["error"]["code"], "not_implemented");
}

/// `as_of.transaction_time` answers as the store knew itself at the instant:
/// rows written later are invisible, the identity recorded then is the one
/// gated on (so a store whose identity changed since answers its past for the
/// model that built it), the answer carries the `tx_as_of` disclosure, and the
/// distinct empty / malformed outcomes keep their own codes.
#[cfg(feature = "embeddings")]
#[test]
#[allow(clippy::too_many_lines)] // One story: two phases, then every as-of outcome.
fn daemon_semantic_search_answers_as_of_transaction_time() {
    let temp = tempfile::tempdir().expect("temp dir");
    let data_dir = temp.path().join("store");
    let default_identity =
        aletheia_egregore::embeddings::default_embedding_model_identity(SEMANTIC_FIXTURE_DIM);

    fs::create_dir_all(&data_dir).expect("data dir");
    let before_anything = pin_between_commits();
    let past_ids = write_semantic_phase(
        &data_dir,
        &[("past_a", 0.0), ("past_b", 2.0), ("past_c", 4.0)],
        Some(&default_identity),
    );
    let pin = pin_between_commits();
    // The present: more rows, and the index identity superseded by another
    // model of the same width (what an in-place re-embed records).
    let present_ids = write_semantic_phase(
        &data_dir,
        &[("now_a", 0.05), ("now_b", 2.05)],
        Some(&other_model(SEMANTIC_FIXTURE_DIM)),
    );

    let mut daemon = start_daemon(&data_dir);
    let metadata = read_running_metadata(&data_dir);
    let params = serde_json::json!({
        "query_vector": semantic_vec_at(0.02),
        "limit": 10,
        "query_identity": default_identity,
    });
    let (present_status, present) = semantic_query(&metadata, &params, None);
    let as_of = serde_json::json!({ "transaction_time": pin });
    let (past_status, past) = semantic_query(&metadata, &params, Some(&as_of));
    let (again_status, again) = semantic_query(&metadata, &params, Some(&as_of));
    let mut other_params = params.clone();
    other_params["query_identity"] = serde_json::json!(other_model(SEMANTIC_FIXTURE_DIM));
    let (other_present_status, _) = semantic_query(&metadata, &other_params, None);
    let (other_past_status, other_past) = semantic_query(&metadata, &other_params, Some(&as_of));
    let (empty_status, empty) = semantic_query(
        &metadata,
        &params,
        Some(&serde_json::json!({ "transaction_time": before_anything })),
    );
    let (bad_status, bad) = semantic_query(
        &metadata,
        &params,
        Some(&serde_json::json!({ "transaction_time": "yesterday" })),
    );
    daemon.stop();

    // The present belongs to the other model: the default identity is refused.
    assert_eq!(present_status, "422", "{present}");
    assert_eq!(present["error"]["code"], "embedding_model_mismatch");
    assert_eq!(other_present_status, "200");

    // The past belongs to the default model, rows and identity alike.
    assert_eq!(past_status, "200", "{past}");
    let rows = semantic_row_ids(&past["result"]["records"]);
    assert_eq!(rows.len(), past_ids.len(), "{past}");
    for id in &rows {
        assert!(past_ids.contains(id), "row {id} was written after the pin");
        assert!(!present_ids.contains(id));
    }
    let disclosure = &past["result"]["tx_as_of"];
    assert_eq!(disclosure["tx_as_of"], pin.as_str(), "{past}");
    assert_eq!(disclosure["clock"], "store_commit_clock");
    assert!(disclosure["temporal_snapshots"].as_u64().unwrap_or(0) >= 1);
    assert!(
        disclosure["disclaimer"]
            .as_str()
            .is_some_and(|d| d.contains("historical lead"))
    );
    assert!(past["result"]["confidence"].is_object());
    assert_eq!(
        past["result"]["embedding_provenance"]["index_model"],
        serde_json::json!(default_identity),
        "the provenance names the identity recorded AT the instant: {past}"
    );
    assert_eq!(past["result"]["embedding_provenance"]["model_match"], true);

    // Deterministic: the same pin answers byte-identically.
    assert_eq!(again_status, "200");
    let strip = |mut body: serde_json::Value| {
        body["request_id"] = serde_json::Value::Null;
        body
    };
    assert_eq!(strip(again), strip(past.clone()));

    // The model that built the PRESENT never built the past.
    assert_eq!(other_past_status, "422", "{other_past}");
    assert_eq!(other_past["error"]["code"], "embedding_model_mismatch");

    // Before anything was embedded: the distinct as-of empty code.
    assert_eq!(empty_status, "422", "{empty}");
    assert_eq!(empty["error"]["code"], "semantic_index_absent_as_of");

    // A malformed instant is a field-level bad request, never a current read.
    assert_eq!(bad_status, "400", "{bad}");
    assert_eq!(bad["error"]["field"], "as_of.transaction_time");
}
