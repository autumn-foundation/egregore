//! A Tokio runtime that sync code may use from any thread.
//!
//! Sync library code calls async embedding code through a runtime of its
//! own. The same sync code also runs inside a runtime: `eg serve` and `eg
//! mcp` run each MCP tool on a Tokio worker thread. There, a plain
//! `Runtime::block_on` panics with "Cannot start a runtime from within a
//! runtime", and so does the drop of a multi-thread runtime. The panic
//! ends the connection of the call, so the caller sees a gateway error.
//!
//! [`BlockingRuntime`] removes that trap. Outside a runtime it blocks the
//! calling thread, as before. Inside a runtime it runs the future on a
//! scoped thread of its own, so the worker thread never enters a second
//! runtime. Its drop shuts the runtime down in the background when a
//! runtime is current.
//!
//! A source scan in this module's tests keeps every production runtime of
//! a library path here. The few entry points that own the runtime of the
//! whole process are named in that scan.

use std::future::Future;
use std::io;

use tokio::runtime::{Handle, Runtime};

/// A Tokio runtime whose [`block_on`](Self::block_on) and drop are safe on
/// any thread, inside or outside another runtime.
#[derive(Debug)]
pub struct BlockingRuntime {
    // `None` only during the drop.
    runtime: Option<Runtime>,
}

impl BlockingRuntime {
    /// Builds a multi-thread runtime with every driver on.
    ///
    /// # Errors
    ///
    /// Returns an error when Tokio cannot build the runtime.
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            runtime: Some(Runtime::new()?),
        })
    }

    /// Runs `future` to completion and answers its output.
    ///
    /// Outside a runtime it blocks this thread. Inside a runtime it blocks
    /// this thread on a scoped thread that drives `future`, so it never
    /// starts a runtime within a runtime. A panic of `future` reaches the
    /// caller as a panic, as with `Runtime::block_on`.
    pub fn block_on<F>(&self, future: F) -> F::Output
    where
        F: Future + Send,
        F::Output: Send,
    {
        let Some(runtime) = self.runtime.as_ref() else {
            unreachable!("the runtime is taken only in the drop");
        };
        if Handle::try_current().is_err() {
            return runtime.block_on(future);
        }
        std::thread::scope(|scope| {
            scope
                .spawn(|| runtime.block_on(future))
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    }
}

impl Drop for BlockingRuntime {
    fn drop(&mut self) {
        let Some(runtime) = self.runtime.take() else {
            return;
        };
        // A runtime may not block on its own shutdown inside another
        // runtime. There it shuts down in the background.
        if Handle::try_current().is_ok() {
            runtime.shutdown_background();
        } else {
            drop(runtime);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    async fn answer(value: u32) -> u32 {
        tokio::task::yield_now().await;
        value + 1
    }

    /// Runs `body` on a worker thread of an outer runtime of `flavor`, as
    /// `eg serve` runs an MCP tool.
    fn inside(multi_thread: bool, body: impl FnOnce() + Send + 'static) {
        let outer = if multi_thread {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
        } else {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
        }
        .expect("outer runtime");
        outer.block_on(async move { body() });
    }

    #[test]
    fn blocks_on_a_future_outside_a_runtime() {
        let runtime = BlockingRuntime::new().expect("runtime");
        assert_eq!(runtime.block_on(answer(1)), 2);
    }

    /// Regression: `eg serve` ran `search_code` on a worker thread, and the
    /// embedding call panicked with "Cannot start a runtime from within a
    /// runtime".
    #[test]
    fn blocks_and_drops_inside_a_multi_thread_runtime() {
        inside(true, || {
            let runtime = BlockingRuntime::new().expect("runtime");
            assert_eq!(runtime.block_on(answer(41)), 42);
            drop(runtime);
        });
    }

    #[test]
    fn blocks_and_drops_inside_a_current_thread_runtime() {
        inside(false, || {
            let runtime = BlockingRuntime::new().expect("runtime");
            assert_eq!(runtime.block_on(answer(7)), 8);
            drop(runtime);
        });
    }

    #[test]
    fn borrows_from_the_caller_inside_a_runtime() {
        inside(true, || {
            let texts = [String::from("a"), String::from("bc")];
            let runtime = BlockingRuntime::new().expect("runtime");
            let total = runtime.block_on(async {
                tokio::task::yield_now().await;
                texts.iter().map(String::len).sum::<usize>()
            });
            assert_eq!(total, 3);
        });
    }

    #[test]
    fn a_panic_of_the_future_reaches_the_caller() {
        inside(true, || {
            let outcome = std::panic::catch_unwind(|| {
                let runtime = BlockingRuntime::new().expect("runtime");
                runtime.block_on(async { panic!("boom") });
            });
            assert!(outcome.is_err());
        });
    }

    fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read src dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    /// The entry points that own the runtime of a whole process or of a
    /// thread they spawn. Library code never builds a runtime of its own.
    const OWNERS: &[&str] = &[
        // `eg serve`: the runtime of the process.
        "serve.rs",
        // `eg mcp`: the runtime of the process.
        "mcp.rs",
        // A signal waiter on a thread of its own.
        "cli/refresh_watch_cmd.rs",
        // The signal waiter of the daemon, on a thread of its own.
        "run_log.rs",
    ];

    /// Every production runtime outside [`OWNERS`] is a [`BlockingRuntime`].
    /// Test modules (from the first `#[cfg(test)]` directly followed by a
    /// `mod` line) may build their own.
    #[test]
    fn no_library_code_builds_a_plain_runtime() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        files.sort();
        let this_file = src.join("runtime_bridge.rs");
        let owners: Vec<PathBuf> = OWNERS.iter().map(|owner| src.join(owner)).collect();
        let mut offenders = Vec::new();
        for file in files
            .iter()
            .filter(|f| **f != this_file && !owners.contains(f))
        {
            let text = std::fs::read_to_string(file).expect("read source");
            let lines: Vec<&str> = text.lines().collect();
            let test_start = lines
                .windows(2)
                .position(|w| {
                    w[0].trim() == "#[cfg(test)]" && w[1].trim_start().starts_with("mod ")
                })
                .unwrap_or(lines.len());
            for (index, line) in lines[..test_start].iter().enumerate() {
                let line = line.replace("BlockingRuntime::new()", "");
                if line.contains("Runtime::new()")
                    || line.contains("new_multi_thread()")
                    || line.contains("new_current_thread()")
                {
                    offenders.push(format!("{}:{}", file.display(), index + 1));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "build a runtime through crate::runtime_bridge::BlockingRuntime: {offenders:?}"
        );
    }
}
