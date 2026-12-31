//! Packed data: places in the source, and the small facts of a file.
//!
//! One property of a `File` node holds the place of each symbol in it, and one
//! holds its [`Mark`]s. A commit that moves code then adds one version, not one
//! per symbol. The `sites` of an edge count from the start of its source, so
//! they do not change when the source only moves.
//!
//! Numbers are LEB128. A signed one is zigzag encoded first.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ir::GraphRecord;

/// The zstd level of [`pack_records`].
const RECORD_LEVEL: i32 = 3;

/// Packed data that cannot be read, or facts that cannot be packed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum PackError {
    /// The data ends too early, goes on too long, or holds a number or a text
    /// that nothing writes.
    #[error("the packed data is damaged")]
    Damaged,
    /// Two symbols of one file have the same tag.
    #[error("two symbols of one file cannot be told apart")]
    SameTag,
}

/// A place in a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Span {
    /// The first byte.
    pub start_byte: u64,
    /// The byte after the last one.
    pub end_byte: u64,
    /// The first line. The first line of a file is 1.
    pub start_line: u64,
    /// The last line.
    pub end_line: u64,
    /// The first column and the column after the last one, in bytes from the
    /// start of their lines, where they are known.
    pub columns: Option<(u64, u64)>,
}

/// A small fact at one place of a file. Only some questions read them, and
/// those read every file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Mark {
    /// A call that can panic.
    Panic {
        /// The method, such as `unwrap`.
        call: String,
        /// Whether only tests run it.
        test: bool,
    },
    /// Unsafe code.
    Unsafe {
        /// What is unsafe, such as `block`.
        what: String,
    },
    /// A lint that the code turns off.
    Lint {
        /// How much it covers, such as `item`.
        scope: String,
        /// The lints, sorted.
        lints: Vec<String>,
        /// Whether a comment next to it says why.
        justified: bool,
        /// Whether it is an inner attribute.
        inner: bool,
    },
    /// A comment that names work to do.
    Debt {
        /// The word, such as `todo`.
        category: String,
        /// The text after it.
        note: String,
    },
    /// Text that the parser could not read. A file has one of these, at the
    /// first such place.
    Broken {
        /// How many places the parser could not read.
        places: u64,
    },
}

/// Packs the place of each symbol of a file.
///
/// # Errors
///
/// When two keys have the same tag. For keys that are hashes this does not
/// happen in practice.
pub fn pack_lines<'a>(
    symbols: impl IntoIterator<Item = (&'a str, Span)>,
) -> Result<Vec<u8>, PackError> {
    let mut places: Vec<(Span, u64)> = symbols
        .into_iter()
        .map(|(key, span)| (span, tag(key)))
        .collect();
    let tags: BTreeSet<u64> = places.iter().map(|(_, tag)| *tag).collect();
    if tags.len() != places.len() {
        return Err(PackError::SameTag);
    }
    places.sort_unstable();
    let mut out = Writer::default();
    for (span, tag) in places {
        out.0.extend_from_slice(&tag.to_le_bytes());
        out.span(span);
    }
    Ok(out.0)
}

/// The place of the symbol with this key, or `None` when the file does not
/// have it.
///
/// # Errors
///
/// When the data is damaged.
pub fn find_line(lines: &[u8], key: &str) -> Result<Option<Span>, PackError> {
    let wanted = tag(key);
    let mut input = Reader(lines);
    while !input.0.is_empty() {
        let found = input.tag()?;
        let span = input.span()?;
        if found == wanted {
            return Ok(Some(span));
        }
    }
    Ok(None)
}

/// The place of each symbol of a file, for many questions.
#[derive(Debug, Clone, Default)]
pub struct Places(HashMap<u64, Span>);

impl Places {
    /// Reads what [`pack_lines`] wrote.
    ///
    /// # Errors
    ///
    /// When the data is damaged.
    pub fn unpack(lines: &[u8]) -> Result<Self, PackError> {
        let mut input = Reader(lines);
        let mut places = HashMap::new();
        while !input.0.is_empty() {
            places.insert(input.tag()?, input.span()?);
        }
        Ok(Self(places))
    }

    /// The place of the symbol with this key.
    #[must_use]
    pub fn of(&self, key: &str) -> Option<Span> {
        self.0.get(&tag(key)).copied()
    }
}

/// Packs the places where the source of an edge uses its target. `start` is
/// the place of the source.
#[must_use]
pub fn pack_sites(start: Span, sites: impl IntoIterator<Item = Span>) -> Vec<u8> {
    let sites: BTreeSet<Span> = sites.into_iter().collect();
    let mut out = Writer::default();
    for site in sites {
        out.signed(site.start_line, start.start_line);
        out.signed(site.start_byte, start.start_byte);
        out.size(site);
    }
    out.0
}

/// The sites of an edge, in the file as it is when its source is at `start`.
///
/// # Errors
///
/// When the data is damaged.
pub fn unpack_sites(start: Span, sites: &[u8]) -> Result<Vec<Span>, PackError> {
    let mut input = Reader(sites);
    let mut found = Vec::new();
    while !input.0.is_empty() {
        let line = input.signed(start.start_line)?;
        let byte = input.signed(start.start_byte)?;
        found.push(input.size(line, byte)?);
    }
    Ok(found)
}

/// Packs the marks of a file.
#[must_use]
pub fn pack_marks(marks: impl IntoIterator<Item = (Span, Mark)>) -> Vec<u8> {
    let marks: BTreeSet<(Span, Mark)> = marks.into_iter().collect();
    let mut out = Writer::default();
    for (span, mark) in marks {
        out.span(span);
        match mark {
            Mark::Panic { call, test } => {
                out.0.push(u8::from(test));
                out.text(&call);
            }
            Mark::Unsafe { what } => {
                out.0.push(2);
                out.text(&what);
            }
            Mark::Lint {
                scope,
                lints,
                justified,
                inner,
            } => {
                out.0.push(4 | u8::from(justified) | (u8::from(inner) << 1));
                out.text(&scope);
                out.texts(&lints);
            }
            Mark::Debt { category, note } => {
                out.0.push(3);
                out.text(&category);
                out.text(&note);
            }
            Mark::Broken { places } => {
                out.0.push(8);
                out.number(places);
            }
        }
    }
    out.0
}

/// The marks of a file, in the order of the source.
///
/// # Errors
///
/// When the data is damaged.
pub fn unpack_marks(marks: &[u8]) -> Result<Vec<(Span, Mark)>, PackError> {
    let mut input = Reader(marks);
    let mut found = Vec::new();
    while !input.0.is_empty() {
        let span = input.span()?;
        let mark = match input.byte()? {
            kind @ (0 | 1) => Mark::Panic {
                call: input.text()?,
                test: kind == 1,
            },
            2 => Mark::Unsafe {
                what: input.text()?,
            },
            3 => Mark::Debt {
                category: input.text()?,
                note: input.text()?,
            },
            kind @ 4..=7 => {
                let scope = input.text()?;
                Mark::Lint {
                    scope,
                    lints: input.texts()?,
                    justified: kind & 1 != 0,
                    inner: kind & 2 != 0,
                }
            }
            8 => Mark::Broken {
                places: input.number()?,
            },
            _ => return Err(PackError::Damaged),
        };
        found.push((span, mark));
    }
    Ok(found)
}

/// Packs moments, as microseconds from the start of their hour. It sorts them.
#[must_use]
pub fn pack_moments(moments: impl IntoIterator<Item = u64>) -> Vec<u8> {
    let mut moments: Vec<u64> = moments.into_iter().collect();
    moments.sort_unstable();
    let mut packed = Writer::default();
    let mut last = 0;
    for moment in moments {
        packed.number(moment - last);
        last = moment;
    }
    packed.0
}

/// Reads what [`pack_moments`] wrote.
///
/// # Errors
///
/// When the data is damaged.
pub fn unpack_moments(packed: &[u8]) -> Result<Vec<u64>, PackError> {
    let mut packed = Reader(packed);
    let mut moments = Vec::new();
    let mut last = 0_u64;
    while !packed.0.is_empty() {
        last = last
            .checked_add(packed.number()?)
            .ok_or(PackError::Damaged)?;
        moments.push(last);
    }
    Ok(moments)
}

/// What the spans of one kind say about one hour.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hour {
    /// How many there were.
    pub count: u64,
    /// How many of them failed.
    pub errors: u64,
    /// The kinds of error.
    pub error_kinds: Vec<String>,
    /// Half of the spans took at most this many microseconds.
    pub p50_us: u64,
    /// 95 of 100 spans took at most this many microseconds.
    pub p95_us: u64,
    /// The longest span, in microseconds.
    pub max_us: u64,
    /// The steps of the histogram: which one, and how many spans it has.
    pub histogram: Vec<(u8, u64)>,
    /// The IDs of some of the traces.
    pub exemplars: Vec<String>,
    /// The agents that had the spans.
    pub agents: Vec<String>,
}

/// Packs an hour of a service: the key of each kind of span, and what it says.
#[must_use]
pub fn pack_spans(spans: &BTreeMap<String, Hour>) -> Vec<u8> {
    let mut out = Writer::default();
    for (key, hour) in spans {
        let mut said = Writer::default();
        said.hour(hour);
        out.text(key);
        // With its length, so that a reader can step over it.
        out.number(said.0.len() as u64);
        out.0.extend_from_slice(&said.0);
    }
    out.0
}

/// Reads what [`pack_spans`] wrote, for the keys that are `wanted`.
///
/// # Errors
///
/// When the data is damaged.
pub fn unpack_spans(
    packed: &[u8],
    wanted: impl Fn(&str) -> bool,
) -> Result<BTreeMap<String, Hour>, PackError> {
    let mut input = Reader(packed);
    let mut found = BTreeMap::new();
    while !input.0.is_empty() {
        let key = std::str::from_utf8(input.part()?).map_err(|_| PackError::Damaged)?;
        let mut said = Reader(input.part()?);
        if !wanted(key) {
            continue;
        }
        let hour = said.hour()?;
        if !said.0.is_empty() {
            return Err(PackError::Damaged);
        }
        found.insert(key.to_owned(), hour);
    }
    Ok(found)
}

/// Packs the records of one report, the report first.
///
/// # Errors
///
/// When a record cannot be written as JSON.
pub fn pack_records<'r>(
    records: impl IntoIterator<Item = &'r GraphRecord>,
) -> Result<Vec<u8>, PackError> {
    let mut lines = Vec::new();
    for record in records {
        serde_json::to_writer(&mut lines, record).map_err(|_| PackError::Damaged)?;
        lines.push(b'\n');
    }
    zstd::encode_all(lines.as_slice(), RECORD_LEVEL).map_err(|_| PackError::Damaged)
}

/// Reads what [`pack_records`] wrote.
///
/// # Errors
///
/// When the data is damaged.
pub fn unpack_records(packed: &[u8]) -> Result<Vec<GraphRecord>, PackError> {
    let lines = zstd::decode_all(packed).map_err(|_| PackError::Damaged)?;
    let lines = std::str::from_utf8(&lines).map_err(|_| PackError::Damaged)?;
    lines
        .lines()
        .map(|line| GraphRecord::from_json_str(line).map_err(|_| PackError::Damaged))
        .collect()
}

/// Stands for a key inside one file (FNV-1a). It is a quarter of the size.
fn tag(key: &str) -> u64 {
    key.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

#[derive(Default)]
struct Writer(Vec<u8>);

impl Writer {
    fn number(&mut self, mut number: u64) {
        loop {
            let [low, ..] = (number & 0x7f).to_le_bytes();
            number >>= 7;
            if number == 0 {
                self.0.push(low);
                return;
            }
            self.0.push(low | 0x80);
        }
    }

    /// The way from `base` to `number`. It wraps, so each pair has one.
    fn signed(&mut self, number: u64, base: u64) {
        let way = number.wrapping_sub(base).cast_signed();
        self.number(((way << 1) ^ (way >> 63)).cast_unsigned());
    }

    fn text(&mut self, text: &str) {
        self.number(text.len() as u64);
        self.0.extend_from_slice(text.as_bytes());
    }

    fn texts(&mut self, texts: &[String]) {
        self.number(texts.len() as u64);
        for text in texts {
            self.text(text);
        }
    }

    fn hour(&mut self, hour: &Hour) {
        for number in [
            hour.count,
            hour.errors,
            hour.p50_us,
            hour.p95_us,
            hour.max_us,
            hour.histogram.len() as u64,
        ] {
            self.number(number);
        }
        for (step, count) in &hour.histogram {
            self.0.push(*step);
            self.number(*count);
        }
        for texts in [&hour.error_kinds, &hour.exemplars, &hour.agents] {
            self.texts(texts);
        }
    }

    fn span(&mut self, span: Span) {
        self.number(span.start_line);
        self.number(span.start_byte);
        self.size(span);
    }

    /// Everything of a span that does not change when it moves by lines.
    fn size(&mut self, span: Span) {
        self.signed(span.end_line, span.start_line);
        self.signed(span.end_byte, span.start_byte);
        match span.columns {
            None => self.number(0),
            Some((start, end)) => {
                self.number(start.wrapping_add(1));
                self.number(end);
            }
        }
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn byte(&mut self) -> Result<u8, PackError> {
        let (byte, rest) = self.0.split_first().ok_or(PackError::Damaged)?;
        self.0 = rest;
        Ok(*byte)
    }

    fn number(&mut self) -> Result<u64, PackError> {
        let mut number = 0_u64;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            let part = u64::from(byte & 0x7f);
            if shift == 63 && part > 1 {
                return Err(PackError::Damaged);
            }
            number |= part << shift;
            if byte & 0x80 == 0 {
                return Ok(number);
            }
        }
        Err(PackError::Damaged)
    }

    fn signed(&mut self, base: u64) -> Result<u64, PackError> {
        let number = self.number()?;
        let way = (number >> 1) ^ (number & 1).wrapping_neg();
        Ok(base.wrapping_add(way))
    }

    fn tag(&mut self) -> Result<u64, PackError> {
        let (tag, rest) = self.0.split_first_chunk().ok_or(PackError::Damaged)?;
        self.0 = rest;
        Ok(u64::from_le_bytes(*tag))
    }

    /// The bytes after their length.
    fn part(&mut self) -> Result<&'a [u8], PackError> {
        let length = usize::try_from(self.number()?).map_err(|_| PackError::Damaged)?;
        let (part, rest) = self.0.split_at_checked(length).ok_or(PackError::Damaged)?;
        self.0 = rest;
        Ok(part)
    }

    fn text(&mut self) -> Result<String, PackError> {
        String::from_utf8(self.part()?.to_vec()).map_err(|_| PackError::Damaged)
    }

    fn texts(&mut self) -> Result<Vec<String>, PackError> {
        let count = self.number()?;
        (0..count).map(|_| self.text()).collect()
    }

    fn hour(&mut self) -> Result<Hour, PackError> {
        let (count, errors) = (self.number()?, self.number()?);
        let (p50_us, p95_us, max_us) = (self.number()?, self.number()?, self.number()?);
        let steps = self.number()?;
        let histogram = (0..steps)
            .map(|_| Ok((self.byte()?, self.number()?)))
            .collect::<Result<_, _>>()?;
        Ok(Hour {
            count,
            errors,
            p50_us,
            p95_us,
            max_us,
            histogram,
            error_kinds: self.texts()?,
            exemplars: self.texts()?,
            agents: self.texts()?,
        })
    }

    fn span(&mut self) -> Result<Span, PackError> {
        let line = self.number()?;
        let byte = self.number()?;
        self.size(line, byte)
    }

    fn size(&mut self, start_line: u64, start_byte: u64) -> Result<Span, PackError> {
        let end_line = self.signed(start_line)?;
        let end_byte = self.signed(start_byte)?;
        let columns = match self.number()? {
            0 => None,
            start => Some((start - 1, self.number()?)),
        };
        Ok(Span {
            start_byte,
            end_byte,
            start_line,
            end_line,
            columns,
        })
    }
}

/// A commit that a merge brought in. It is not on the line of first parents, so
/// the store has what Git says of it and not its code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedCommit {
    /// Its SHA.
    pub sha: String,
    /// The SHA of each parent.
    pub parents: Vec<String>,
    /// When it was committed, in seconds.
    pub committed: i64,
    /// When it was written, in seconds.
    pub authored: i64,
    /// The name of who wrote it.
    pub author: String,
    /// Their address.
    pub email: String,
    /// The first line of its message.
    pub summary: String,
    /// `A path`, `M path` or `D path` for each file that differs from the first
    /// parent.
    pub changed: String,
}

impl MergedCommit {
    /// `A`, `M` or `D`, and the path, for each file that it changed.
    pub fn changes(&self) -> impl Iterator<Item = (&str, &str)> {
        self.changed.lines().filter_map(|line| line.split_once(' '))
    }
}

/// Packs the commits that one merge brought in. A node for each of them would
/// take about 4 KB of memory.
///
/// # Errors
///
/// Never for these fields. It is the error of the writer of JSON.
pub fn pack_merged(commits: &[MergedCommit]) -> Result<String, PackError> {
    serde_json::to_string(commits).map_err(|_| PackError::Damaged)
}

/// Reads what [`pack_merged`] wrote.
///
/// # Errors
///
/// When the data is damaged.
pub fn unpack_merged(merged: &str) -> Result<Vec<MergedCommit>, PackError> {
    serde_json::from_str(merged).map_err(|_| PackError::Damaged)
}
