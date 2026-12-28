//! Bounded-memory canonical JSONL writer (issue #519).
//!
//! [`crate::ir::Graph::to_jsonl`] sorts every serialized line in memory and
//! joins them into one `String`, so peak memory is roughly three copies of the
//! whole output. That is fine for a current-tree scan, but `scan-history`
//! re-emits the full tree at every commit and its output grows with
//! commits × tree size: on a mid-sized repository a handful of commits filled
//! 14 GB of RAM before the first byte was written.
//!
//! [`ExternalLineSorter`] produces the **same bytes** as `to_jsonl` (every
//! line sorted bytewise, each followed by `\n`) while holding at most one run
//! buffer in memory: lines accumulate up to a byte budget, each full buffer is
//! sorted and spilled to a run file in a private temporary directory, and
//! [`ExternalLineSorter::finish`] k-way merges the runs into the output. The
//! trade is the usual one: more disk traffic for bounded RAM.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::error::{CodegraphError, Result};

/// Default in-memory run budget: 128 MiB of serialized lines.
pub const DEFAULT_RUN_BUDGET_BYTES: usize = 128 * 1024 * 1024;

/// Sorts newline-free lines with bounded memory, spilling sorted runs to disk.
///
/// Output contract: identical bytes to collecting every pushed line, sorting
/// with `sort_unstable` (bytewise `str` order), and writing each line
/// followed by `\n`. Duplicate lines are kept.
pub struct ExternalLineSorter {
    spill_dir: tempfile::TempDir,
    budget_bytes: usize,
    buffer: Vec<String>,
    buffer_bytes: usize,
    runs: Vec<PathBuf>,
    total_lines: usize,
}

impl ExternalLineSorter {
    /// Creates a sorter that spills runs under a fresh temporary directory
    /// inside `spill_parent` once `budget_bytes` of lines are buffered.
    ///
    /// # Errors
    ///
    /// Returns an IO error when the temporary directory cannot be created.
    pub fn new_in(spill_parent: &Path, budget_bytes: usize) -> Result<Self> {
        let spill_dir = tempfile::Builder::new()
            .prefix(".egregore-sort-")
            .tempdir_in(spill_parent)
            .map_err(|source| io_error(spill_parent, source))?;
        Ok(Self {
            spill_dir,
            budget_bytes: budget_bytes.max(1),
            buffer: Vec::new(),
            buffer_bytes: 0,
            runs: Vec::new(),
            total_lines: 0,
        })
    }

    /// Number of lines pushed so far.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.total_lines
    }

    /// True when no line has been pushed.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.total_lines == 0
    }

    /// Number of sorted runs spilled to disk so far.
    #[must_use]
    pub const fn spilled_runs(&self) -> usize {
        self.runs.len()
    }

    /// Adds one line (which must not contain `\n`).
    ///
    /// # Errors
    ///
    /// Returns an IO error when a full buffer cannot be spilled.
    pub fn push(&mut self, line: String) -> Result<()> {
        debug_assert!(
            !line.contains('\n'),
            "JSONL lines must not contain newlines"
        );
        self.buffer_bytes += line.len() + 1;
        self.buffer.push(line);
        self.total_lines += 1;
        if self.buffer_bytes >= self.budget_bytes {
            self.spill()?;
        }
        Ok(())
    }

    fn spill(&mut self) -> Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        self.buffer.sort_unstable();
        let path = self
            .spill_dir
            .path()
            .join(format!("run-{:06}.jsonl", self.runs.len()));
        let file = File::create(&path).map_err(|source| io_error(&path, source))?;
        let mut writer = BufWriter::new(file);
        for line in self.buffer.drain(..) {
            writer
                .write_all(line.as_bytes())
                .and_then(|()| writer.write_all(b"\n"))
                .map_err(|source| io_error(&path, source))?;
        }
        writer.flush().map_err(|source| io_error(&path, source))?;
        self.buffer_bytes = 0;
        self.runs.push(path);
        Ok(())
    }

    /// Writes every pushed line, sorted, to `out` (replacing it).
    ///
    /// The output is first written beside `out` and renamed into place, so a
    /// failure never leaves a truncated `out` behind. With zero pushed lines
    /// the output is a single `\n`, matching `Graph::to_jsonl` on an empty
    /// graph.
    ///
    /// # Errors
    ///
    /// Returns an IO error when a run cannot be read or the output cannot be
    /// written.
    pub fn finish(mut self, out: &Path) -> Result<()> {
        let staged = self.spill_dir.path().join("merged.jsonl");
        {
            let file = File::create(&staged).map_err(|source| io_error(&staged, source))?;
            let mut writer = BufWriter::new(file);
            if self.total_lines == 0 {
                writer
                    .write_all(b"\n")
                    .map_err(|source| io_error(&staged, source))?;
            } else if self.runs.is_empty() {
                // Everything fit in one buffer: no merge needed.
                self.buffer.sort_unstable();
                for line in &self.buffer {
                    write_line(&mut writer, line, &staged)?;
                }
            } else {
                self.spill()?;
                merge_runs(&self.runs, &mut writer, &staged)?;
            }
            writer.flush().map_err(|source| io_error(&staged, source))?;
        }
        // `rename` cannot cross filesystems; fall back to a copy when the
        // spill directory lives on another device than `out`.
        if fs::rename(&staged, out).is_err() {
            fs::copy(&staged, out).map_err(|source| io_error(out, source))?;
        }
        Ok(())
    }
}

/// Writes `lines` to `out` (replacing it) as the bytes `Graph::to_jsonl`
/// joins them into, without building that text.
///
/// # Errors
///
/// Returns an IO error when `out` cannot be written.
pub fn write_lines(out: &Path, lines: &[String]) -> std::io::Result<()> {
    let mut writer = BufWriter::new(File::create(out)?);
    if lines.is_empty() {
        writer.write_all(b"\n")?;
    }
    for line in lines {
        writer.write_all(line.as_bytes())?;
        writer.write_all(b"\n")?;
    }
    writer.flush()
}

fn write_line(writer: &mut impl Write, line: &str, path: &Path) -> Result<()> {
    writer
        .write_all(line.as_bytes())
        .and_then(|()| writer.write_all(b"\n"))
        .map_err(|source| io_error(path, source))
}

/// K-way merges sorted run files into `writer`.
fn merge_runs(runs: &[PathBuf], writer: &mut impl Write, out: &Path) -> Result<()> {
    let mut readers = runs
        .iter()
        .map(|path| {
            File::open(path)
                .map(BufReader::new)
                .map_err(|source| read_error(path, source))
        })
        .collect::<Result<Vec<_>>>()?;
    // Min-heap of (line, run index): ties between equal lines break on run
    // index, which only orders identical bytes, so output is deterministic.
    let mut heap = BinaryHeap::new();
    for (index, reader) in readers.iter_mut().enumerate() {
        if let Some(line) = next_line(reader, &runs[index])? {
            heap.push(Reverse((line, index)));
        }
    }
    while let Some(Reverse((line, index))) = heap.pop() {
        write_line(writer, &line, out)?;
        if let Some(next) = next_line(&mut readers[index], &runs[index])? {
            heap.push(Reverse((next, index)));
        }
    }
    Ok(())
}

fn next_line(reader: &mut BufReader<File>, path: &Path) -> Result<Option<String>> {
    let mut line = String::new();
    let read = reader
        .read_line(&mut line)
        .map_err(|source| read_error(path, source))?;
    if read == 0 {
        return Ok(None);
    }
    if line.ends_with('\n') {
        line.pop();
    }
    Ok(Some(line))
}

fn io_error(path: &Path, source: std::io::Error) -> CodegraphError {
    CodegraphError::WriteFile {
        path: path.to_path_buf(),
        source,
    }
}

fn read_error(path: &Path, source: std::io::Error) -> CodegraphError {
    CodegraphError::ReadFile {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(lines: &[String]) -> String {
        let mut sorted = lines.to_vec();
        sorted.sort_unstable();
        format!("{}\n", sorted.join("\n"))
    }

    fn run_sorter(lines: &[String], budget: usize) -> (String, usize) {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("out.jsonl");
        let mut sorter = ExternalLineSorter::new_in(dir.path(), budget).expect("sorter");
        for line in lines {
            sorter.push(line.clone()).expect("push");
        }
        let runs = sorter.spilled_runs();
        sorter.finish(&out).expect("finish");
        (fs::read_to_string(&out).expect("read"), runs)
    }

    #[test]
    fn single_buffer_matches_in_memory_sort() {
        let lines: Vec<String> = ["c", "a", "b", "a"].map(str::to_owned).into();
        let (got, runs) = run_sorter(&lines, DEFAULT_RUN_BUDGET_BYTES);
        assert_eq!(runs, 0);
        assert_eq!(got, reference(&lines));
    }

    #[test]
    fn spilled_runs_merge_to_the_same_bytes() {
        let lines: Vec<String> = (0..500)
            .map(|i| format!("{{\"n\":{}}}", (i * 7919) % 503))
            .collect();
        // A tiny budget forces one run every couple of lines.
        let (got, runs) = run_sorter(&lines, 16);
        assert!(runs > 10, "expected many spilled runs, got {runs}");
        assert_eq!(got, reference(&lines));
    }

    #[test]
    fn empty_input_writes_a_single_newline_like_to_jsonl() {
        let (got, _) = run_sorter(&[], 16);
        assert_eq!(got, crate::ir::Graph::new().to_jsonl().expect("jsonl"));
    }

    #[test]
    fn finish_replaces_an_existing_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("out.jsonl");
        fs::write(&out, "stale\nstale\nstale\n").expect("seed");
        let mut sorter = ExternalLineSorter::new_in(dir.path(), 4).expect("sorter");
        sorter.push("b".to_owned()).expect("push");
        sorter.push("a".to_owned()).expect("push");
        sorter.finish(&out).expect("finish");
        assert_eq!(fs::read_to_string(&out).expect("read"), "a\nb\n");
    }

    #[test]
    fn write_lines_writes_the_bytes_of_to_jsonl() {
        use crate::ir::{EdgeLabel, Graph, GraphRecord};

        let edge = |target: &str| {
            GraphRecord::edge(
                EdgeLabel::Calls,
                "a".to_owned(),
                target.to_owned(),
                None,
                format!("a calls {target}"),
            )
        };
        for targets in [&[][..], &["b"], &["d", "b", "c", "b"]] {
            let graph = Graph::from_records(targets.iter().map(|target| edge(target)).collect());
            let expected = graph.to_jsonl().expect("jsonl");
            let dir = tempfile::tempdir().expect("tempdir");
            let out = dir.path().join("graph.jsonl");
            fs::write(&out, "older, longer text that must go").expect("seed");
            write_lines(&out, &graph.into_jsonl_lines().expect("lines")).expect("write");
            assert_eq!(fs::read_to_string(&out).expect("read"), expected);
        }
    }

    /// Property-style sweep (no proptest dependency): many seeded random
    /// line sets, each sorted under many budgets, must equal the in-memory
    /// reference byte for byte.
    #[test]
    fn seeded_sweep_matches_in_memory_sort_for_every_budget() {
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _case in 0..40 {
            let count = usize::try_from(next() % 60).expect("small");
            let lines: Vec<String> = (0..count)
                .map(|_| {
                    let len = usize::try_from(next() % 10).expect("small");
                    (0..len)
                        .map(|_| char::from(b' ' + u8::try_from(next() % 95).expect("ascii")))
                        .collect()
                })
                .collect();
            let budget = usize::try_from(next() % 48 + 1).expect("small");
            let (got, _) = run_sorter(&lines, budget);
            let expected = if lines.is_empty() {
                "\n".to_owned()
            } else {
                reference(&lines)
            };
            assert_eq!(got, expected, "budget {budget}, lines {lines:?}");
        }
    }
}
