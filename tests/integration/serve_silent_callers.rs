//! What a caller with no serve token can do to `eg serve` by holding
//! connections open.
//!
//! Each connection takes one open file of the process. The tests start the
//! real binary with a small limit of open files, so a few dozen connections
//! stand for the thousand that reach the usual limit.

#![cfg(all(feature = "embedded-aletheiadb", unix))]

use std::fs::File;
use std::io::{BufRead as _, BufReader, ErrorKind, Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

const TOKEN: &str = "test-serve-token-0123456789abcdef0123";

/// The start of a request whose head never ends.
const HALF_A_HEAD: &[u8] = b"GET /health HTTP/1.1\r\nHost: localhost\r\n";

struct Served {
    child: Child,
    address: SocketAddr,
    log: PathBuf,
    _dir: tempfile::TempDir,
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Served {
    /// Starts `eg serve` with at most `files` open files.
    fn start(files: usize) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let log = dir.path().join("stderr");
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(format!("ulimit -n {files} && exec \"$@\""))
            .arg("sh")
            .arg(assert_cmd::cargo::cargo_bin("eg"))
            .args(["serve", "--listen", "127.0.0.1:0", "--data-dir"])
            .arg(dir.path().join("store"))
            .arg("--repo-path")
            .arg(dir.path())
            .env("EGREGORE_SERVE_TOKEN", TOKEN)
            .stdout(Stdio::piped())
            .stderr(File::create(&log).expect("log file"))
            .spawn()
            .expect("eg serve starts");
        let mut line = String::new();
        BufReader::new(child.stdout.take().expect("stdout piped"))
            .read_line(&mut line)
            .expect("eg serve prints its address");
        let line: Value = serde_json::from_str(&line).expect("address line is JSON");
        let address = line["listening"].as_str().expect("listening");
        Self {
            child,
            address: address.parse().expect("an address"),
            log,
            _dir: dir,
        }
    }

    /// A connection that sent `bytes` and nothing after them.
    fn say(&self, bytes: &[u8]) -> TcpStream {
        let mut stream = TcpStream::connect(self.address).expect("connects");
        stream.write_all(bytes).expect("sends");
        stream
    }

    /// Whether `/health` answers a new caller within `wait`.
    fn is_healthy(&self, wait: Duration) -> bool {
        let mut stream = self.say(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n");
        status(&mut stream, wait) == Some(200)
    }

    /// A connection that brought the serve token, and stays open.
    fn admitted(&self) -> TcpStream {
        let mut stream = self.say(
            format!(
                "GET /feed/status HTTP/1.1\r\nHost: localhost\r\n\
                 Authorization: Bearer {TOKEN}\r\n\r\n"
            )
            .as_bytes(),
        );
        assert_eq!(status(&mut stream, Duration::from_secs(10)), Some(200));
        stream
    }

    fn log_bytes(&self) -> u64 {
        self.log.metadata().expect("log file").len()
    }
}

/// The status of the next answer, when one comes within `wait`.
fn status(stream: &mut TcpStream, wait: Duration) -> Option<u16> {
    stream.set_read_timeout(Some(wait)).expect("timeout set");
    let mut answer = [0; 1024];
    let size = stream.read(&mut answer).ok()?;
    let head = std::str::from_utf8(&answer[..size]).ok()?;
    head.strip_prefix("HTTP/1.1 ")?.get(..3)?.parse().ok()
}

/// Whether the server closes the connection before `end`.
fn is_closed_before(stream: &mut TcpStream, end: Instant) -> bool {
    let mut rest = [0; 1024];
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        stream.set_read_timeout(Some(left)).expect("timeout set");
        match stream.read(&mut rest) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(error) => {
                return !matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut);
            }
        }
    }
}

#[test]
fn callers_without_the_token_never_shut_the_others_out() {
    let served = Served::start(200);
    let held: Vec<TcpStream> = (0..220).map(|_| served.say(HALF_A_HEAD)).collect();
    assert!(
        served.is_healthy(Duration::from_secs(5)),
        "{} connections that say nothing stop the server",
        held.len()
    );
    served.admitted();
}

#[test]
fn a_connection_without_the_token_ends() {
    let served = Served::start(200);
    let mut admitted = served.admitted();
    let mut held = [
        ("nothing", served.say(b"")),
        ("the start of an HTTP/2 preface", served.say(b"PRI * HT")),
        ("half a head", served.say(HALF_A_HEAD)),
        (
            "a wrong token",
            served.say(b"GET /mcp HTTP/1.1\r\nHost: localhost\r\nEgregore-Token: wrong\r\n\r\n"),
        ),
    ];
    let end = Instant::now() + Duration::from_secs(20);
    for (what, stream) in &mut held {
        assert!(
            is_closed_before(stream, end),
            "a connection that sent {what} stays open"
        );
    }
    // The one that brought the token goes on.
    admitted
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .expect("sends");
    assert_eq!(status(&mut admitted, Duration::from_secs(5)), Some(200));
}

#[test]
fn a_server_out_of_files_waits_and_comes_back() {
    let served = Served::start(128);
    // Callers with the token, so nothing but the limit of files stops them.
    let mut held = Vec::new();
    while held.len() < 128 {
        let request = format!(
            "GET /feed/status HTTP/1.1\r\nHost: localhost\r\nEgregore-Token: {TOKEN}\r\n\r\n"
        );
        let mut stream = served.say(request.as_bytes());
        let answer = status(&mut stream, Duration::from_secs(2));
        held.push(stream);
        if answer.is_none() {
            break;
        }
    }
    assert!(held.len() < 128, "the server never ran out of files");
    let before = served.log_bytes();
    std::thread::sleep(Duration::from_secs(2));
    let written = served.log_bytes() - before;
    assert!(written < 10_000, "{written} bytes of log in two seconds");
    drop(held);
    assert!(served.is_healthy(Duration::from_secs(10)));
}
