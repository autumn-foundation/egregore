use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use super::*;

/// Requests that a fake Sprite API saw, as `request line + body`.
pub type Seen = Arc<Mutex<Vec<String>>>;

/// A fake Sprite API on `socket` that records each request and answers
/// 200, or 503 for the first `fail_first` requests.
pub fn fake_api(socket: &Path, fail_first: usize) -> Seen {
    let seen: Seen = Arc::default();
    let listener = UnixListener::bind(socket).expect("bind the fake socket");
    let log = Arc::clone(&seen);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = vec![0_u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let text = String::from_utf8_lossy(&buf[..n]).into_owned();
            let line = text.lines().next().unwrap_or_default().to_owned();
            let body = text.split("\r\n\r\n").nth(1).unwrap_or_default();
            let count = {
                let mut log = log.lock().expect("log");
                log.push(format!("{line} {body}").trim().to_owned());
                log.len()
            };
            let answer: &[u8] = if count <= fail_first {
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n"
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"
            };
            let _ = stream.write_all(answer);
        }
    });
    seen
}

/// Waits until `seen` holds `n` requests, or two seconds pass.
pub fn settle(seen: &Seen, n: usize) -> Vec<String> {
    for _ in 0..200 {
        if seen.lock().expect("log").len() >= n {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    seen.lock().expect("log").clone()
}

const PUT: &str = "PUT /v1/tasks/eg-test HTTP/1.1 {\"expire\":300}";
const DELETE: &str = "DELETE /v1/tasks/eg-test HTTP/1.1";

const fn slow() -> Pace {
    Pace {
        every: Duration::from_hours(1),
        retry: Duration::from_millis(20),
    }
}

#[test]
fn the_step_holds_exactly_while_a_guard_is_due() {
    for due in 0..4 {
        for held in [false, true] {
            let step = hold_step(due, held);
            let holds_after = matches!(step, HoldStep::Put | HoldStep::Keep);
            assert_eq!(holds_after, due > 0, "due {due} held {held}");
            if step == HoldStep::Put {
                assert!(!held, "a put only starts a task that is not held");
            }
            if step == HoldStep::Delete {
                assert!(held, "a delete only ends a held task");
            }
        }
    }
}

#[test]
fn a_host_with_no_socket_holds_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let keeper = Keeper::start_at(&dir.path().join("missing.sock"), "eg-test", slow());
    assert!(!keeper.holds());
    let guard = keeper.busy();
    assert!(guard.held.is_none());
}

#[test]
fn a_keeper_holds_while_any_guard_lives() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("api.sock");
    let seen = fake_api(&socket, 0);
    let keeper = Keeper::start_at(&socket, "eg-test", slow());
    assert!(keeper.holds());
    let feed = keeper.busy();
    let request = keeper.busy();
    assert_eq!(settle(&seen, 1), vec![PUT]);
    drop(feed);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(seen.lock().expect("log").len(), 1, "one guard still lives");
    drop(request);
    assert_eq!(settle(&seen, 2).last().map(String::as_str), Some(DELETE));
    let again = keeper.busy();
    assert_eq!(settle(&seen, 3).last().map(String::as_str), Some(PUT));
    drop(again);
    assert_eq!(settle(&seen, 4).last().map(String::as_str), Some(DELETE));
    keeper.stop();
}

#[test]
fn quick_work_under_a_soon_guard_holds_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("api.sock");
    let seen = fake_api(&socket, 0);
    let keeper = Keeper::start_at(&socket, "eg-test", slow());
    let quick = keeper.soon(Duration::from_millis(300));
    thread::sleep(Duration::from_millis(20));
    drop(quick);
    thread::sleep(Duration::from_millis(400));
    assert!(
        seen.lock().expect("log").is_empty(),
        "a quick request never calls the API"
    );
    keeper.stop();
}

#[test]
fn long_work_under_a_soon_guard_holds_once_due() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("api.sock");
    let seen = fake_api(&socket, 0);
    let keeper = Keeper::start_at(&socket, "eg-test", slow());
    let long = keeper.soon(Duration::from_millis(50));
    thread::sleep(Duration::from_millis(10));
    assert!(seen.lock().expect("log").is_empty(), "not due yet");
    assert_eq!(settle(&seen, 1), vec![PUT]);
    drop(long);
    assert_eq!(settle(&seen, 2).last().map(String::as_str), Some(DELETE));
    keeper.stop();
}

#[test]
fn a_held_task_is_refreshed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("api.sock");
    let seen = fake_api(&socket, 0);
    let pace = Pace {
        every: Duration::from_millis(20),
        retry: Duration::from_millis(20),
    };
    let keeper = Keeper::start_at(&socket, "eg-test", pace);
    let work = keeper.busy();
    let puts = settle(&seen, 3);
    assert!(puts.iter().all(|line| line == PUT), "{puts:?}");
    drop(work);
    let after = settle(&seen, puts.len() + 1);
    assert!(after.iter().any(|line| line == DELETE), "{after:?}");
    keeper.stop();
}

#[test]
fn a_failed_put_tries_again_soon() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("api.sock");
    let seen = fake_api(&socket, 1);
    let keeper = Keeper::start_at(&socket, "eg-test", slow());
    let work = keeper.busy();
    let lines = settle(&seen, 2);
    assert_eq!(
        lines,
        vec![PUT, PUT],
        "the retry comes well before the refresh"
    );
    drop(work);
    keeper.stop();
}

#[test]
fn a_stop_deletes_a_held_task() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("api.sock");
    let seen = fake_api(&socket, 0);
    let keeper = Keeper::start_at(&socket, "eg-test", slow());
    let work = keeper.busy();
    assert_eq!(settle(&seen, 1), vec![PUT]);
    keeper.stop();
    assert_eq!(settle(&seen, 2).last().map(String::as_str), Some(DELETE));
    drop(work);
}

/// Each detached start in the code that runs on the index Sprite, with why
/// it holds the Sprite. A new spawn fails this test until it is classified
/// here, so no background work escapes the hold.
const CLASSIFIED: &[(&str, &str, usize, &str)] = &[
    (
        "serve.rs",
        "tokio::spawn(",
        1,
        "one per connection; `route` takes a soon guard per served call",
    ),
    (
        "serve.rs",
        "spawn_blocking(",
        1,
        "a data feed write, awaited inside `route` under its guard",
    ),
    (
        "serve_feed.rs",
        "thread::spawn(",
        2,
        "a feed run takes a busy guard before it starts; its pipe drains live inside the run",
    ),
    (
        "daemon.rs",
        "thread::spawn(",
        4,
        "a connection takes a soon guard, the write worker one per write, each ingest job a busy guard",
    ),
];

fn production(source: &str) -> &str {
    source
        .find("#[cfg(test)]\nmod tests")
        .map_or(source, |at| &source[..at])
}

#[test]
fn every_detached_start_on_the_index_sprite_holds_it() {
    let sources = [
        ("serve.rs", include_str!("../serve.rs")),
        ("serve_feed.rs", include_str!("../serve_feed.rs")),
        ("serve_data.rs", include_str!("../serve_data.rs")),
        ("daemon.rs", include_str!("../daemon.rs")),
        ("mcp.rs", include_str!("../mcp.rs")),
    ];
    for (file, source) in sources {
        let code = production(source);
        for pattern in [
            "thread::spawn(",
            "tokio::spawn(",
            "spawn_blocking(",
            "Builder::new()",
        ] {
            let found = code.matches(pattern).count();
            let expected = CLASSIFIED
                .iter()
                .find(|(f, p, _, _)| *f == file && *p == pattern)
                .map_or(0, |(_, _, count, _)| *count);
            assert_eq!(
                found, expected,
                "{file} has {found} `{pattern}` starts and {expected} are classified; \
                 hold the Sprite in the new one and list it in CLASSIFIED"
            );
        }
    }
}

#[test]
fn each_process_holds_its_own_task() {
    assert_eq!(task_name(DAEMON_TASK, 41), "egd-41");
    assert_ne!(task_name(DAEMON_TASK, 41), task_name(DAEMON_TASK, 42));
    assert_ne!(task_name(SERVE_TASK, 41), task_name(DAEMON_TASK, 41));
}

#[test]
fn a_delete_by_one_process_never_ends_the_hold_of_another() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("api.sock");
    let seen = fake_api(&socket, 0);
    let first = Keeper::start_at(&socket, &task_name(DAEMON_TASK, 1), slow());
    let second = Keeper::start_at(&socket, &task_name(DAEMON_TASK, 2), slow());
    let job = first.busy();
    let other = second.busy();
    settle(&seen, 2);
    drop(other);
    let lines = settle(&seen, 3);
    assert_eq!(
        lines.last().map(String::as_str),
        Some("DELETE /v1/tasks/egd-2 HTTP/1.1")
    );
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with("DELETE /v1/tasks/egd-1")),
        "{lines:?}"
    );
    drop(job);
    first.stop();
    second.stop();
}
