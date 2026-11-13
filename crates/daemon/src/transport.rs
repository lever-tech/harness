//! Bounded newline JSON shared by the server and the blocking client.
use lh_core::error::{Error, Result};
use serde::Serialize;
use std::io::{self, BufRead, Write};

pub(crate) const RECORD_LIMIT: usize = 16 * 1024 * 1024;
pub(crate) const PAGE_RECORDS: usize = 4;
pub(crate) const LINE_LIMIT: usize = PAGE_RECORDS * RECORD_LIMIT + 64 * 1024;

pub(crate) fn read_line(reader: &mut impl BufRead, limit: usize) -> Result<Option<Vec<u8>>> {
    read_line_checked(reader, limit, |_| Ok(()))
}

pub(crate) fn read_line_checked<R: BufRead>(
    reader: &mut R,
    limit: usize,
    mut before: impl FnMut(&mut R) -> Result<()>,
) -> Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        before(reader)?;
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err(Error::new("IncompleteLine"))
            };
        }
        let end = bytes.iter().position(|byte| *byte == b'\n');
        let count = end.unwrap_or(bytes.len());
        if count > limit - line.len() {
            return Err(Error::new("LineLimit"));
        }
        line.extend_from_slice(&bytes[..count]);
        reader.consume(count + usize::from(end.is_some()));
        if end.is_some() {
            return Ok(Some(line));
        }
    }
}

struct Line {
    bytes: Vec<u8>,
    limit: usize,
    full: bool,
}

impl Write for Line {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            self.full = true;
            return Err(io::Error::new(io::ErrorKind::InvalidData, "LineLimit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn encode(value: &impl Serialize, limit: usize) -> Result<Vec<u8>> {
    let mut line = Line {
        bytes: Vec::new(),
        limit,
        full: false,
    };
    let result = serde_json::to_writer(&mut line, value);
    if line.full {
        return Err(Error::new("LineLimit"));
    }
    result?;
    line.bytes.push(b'\n');
    Ok(line.bytes)
}
