//! The answer of `GET /v1/records`, packed.
//!
//! The daemon keeps the answer until the next write, so that a burst of
//! readers costs one read of the store. It kept the records themselves,
//! turned them into a JSON tree for each answer, and rendered the tree into
//! two strings. Over a store of 760,000 records that took the daemon past
//! 13 GB, and the kernel killed it: an 8 GB Sprite answered every explorer
//! page with a bare 502.
//!
//! The records now go from the store through the JSON encoder into a zstd
//! stream, one at a time, and from there to the socket. Nothing holds them
//! all as records or as plain text.

use std::io::{self, BufWriter, Write};

use serde::Serialize as _;

use crate::{
    adapters::{AdapterError, AdapterResult, EmbeddedAletheiaSink},
    schema_version::UnknownSchemaVersion,
};

/// The plain JSON handed to the compressor at a time.
const PACK_BUFFER_BYTES: usize = 64 * 1024;

/// The current records of the store, as one compressed JSON array.
#[derive(Debug)]
pub(super) struct PackedRecords {
    /// zstd of `[record,record,...]`.
    array: Vec<u8>,
    /// The bytes of the array before compression.
    array_len: u64,
    unknown_schema_versions: Vec<UnknownSchemaVersion>,
}

impl PackedRecords {
    /// Reads and packs the current view of the store
    /// ([`EmbeddedAletheiaSink::visit_current_records`]).
    pub(super) fn read(sink: &EmbeddedAletheiaSink) -> AdapterResult<Self> {
        // Level 1: JSON of this shape already packs about ten to one, and the
        // caller holds the store lock meanwhile.
        let encoder = zstd::Encoder::new(Vec::new(), 1).map_err(|error| pack_error(&error))?;
        let mut array = Counted {
            // The JSON encoder writes a few bytes at a time.
            inner: BufWriter::with_capacity(PACK_BUFFER_BYTES, encoder),
            written: 0,
        };
        let mut separator: &[u8] = b"[";
        let unknown_schema_versions = sink.visit_current_records(|record| {
            array
                .write_all(separator)
                .and_then(|()| serde_json::to_writer(&mut array, &record).map_err(io::Error::from))
                .map_err(|error| pack_error(&error))?;
            separator = b",";
            Ok(())
        })?;
        let end: &[u8] = if separator == b"[" { b"[]" } else { b"]" };
        array.write_all(end).map_err(|error| pack_error(&error))?;
        let array_len = array.written;
        let array = array
            .inner
            .into_inner()
            .map_err(io::IntoInnerError::into_error)
            .and_then(zstd::Encoder::finish)
            .map_err(|error| pack_error(&error))?;
        Ok(Self {
            array,
            array_len,
            unknown_schema_versions,
        })
    }

    /// The success envelope around these records, for one answer.
    pub(super) fn envelope(&self, snapshot_timestamp: &str) -> io::Result<RecordsEnvelope<'_>> {
        let mut tail = b",\"snapshot_timestamp\":".to_vec();
        serde_json::to_writer(&mut tail, snapshot_timestamp)?;
        tail.extend_from_slice(b",\"unknown_schema_versions\":");
        self.unknown_schema_versions
            .serialize(&mut serde_json::Serializer::new(&mut tail))?;
        tail.extend_from_slice(b"}}");
        Ok(RecordsEnvelope { packed: self, tail })
    }
}

/// The bytes before the records in the success envelope of the daemon.
const ENVELOPE_HEAD: &[u8] = br#"{"ok":true,"request_id":null,"result":{"records":"#;

/// One `GET /v1/records` body.
pub(super) struct RecordsEnvelope<'a> {
    packed: &'a PackedRecords,
    /// Everything after the records.
    tail: Vec<u8>,
}

impl RecordsEnvelope<'_> {
    /// The length of the body in bytes.
    pub(super) fn len(&self) -> u64 {
        let around = ENVELOPE_HEAD.len() + self.tail.len();
        self.packed.array_len + u64::try_from(around).unwrap_or(u64::MAX)
    }

    /// Writes the body to `out`, unpacking the records as they go.
    pub(super) fn write_to(&self, out: &mut impl Write) -> io::Result<()> {
        out.write_all(ENVELOPE_HEAD)?;
        zstd::stream::copy_decode(self.packed.array.as_slice(), &mut *out)?;
        out.write_all(&self.tail)
    }
}

/// A writer that counts what goes through it.
struct Counted<W> {
    inner: W,
    written: u64,
}

impl<W: Write> Write for Counted<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.written += u64::try_from(written).unwrap_or(u64::MAX);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn pack_error(error: &io::Error) -> AdapterError {
    AdapterError::ReadBack {
        record_id: "GET /v1/records".to_owned(),
        message: format!("failed to pack the records: {error}"),
    }
}

#[cfg(test)]
mod tests;
