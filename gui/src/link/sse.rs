//! The server's event stream, decoded from bytes and never from text.
//!
//! An event is handed on only once a blank line closed it, so a frame that was
//! cut is never folded into the next. A line past the limit, and a frame the
//! server never sends, end the stream.

/// Room for what surrounds one line of the owner's: `data: ` and a return.
const FRAMING: usize = 8;

pub struct Decoder {
    limit: usize,
    /// A line begun and not ended.
    partial: Vec<u8>,
    /// A line whose event is not closed yet.
    event: Option<Vec<u8>>,
}

impl Decoder {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            partial: Vec::new(),
            event: None,
        }
    }

    /// Hands `each` every line `chunk` completed.
    pub fn push(
        &mut self,
        mut chunk: &[u8],
        mut each: impl FnMut(Vec<u8>),
    ) -> Result<(), &'static str> {
        while let Some(end) = chunk.iter().position(|byte| *byte == b'\n') {
            self.hold(&chunk[..end])?;
            chunk = &chunk[end + 1..];

            let line = std::mem::take(&mut self.partial);
            if let Some(event) = self.line(&line)? {
                each(event);
            }
        }
        self.hold(chunk)
    }

    fn hold(&mut self, bytes: &[u8]) -> Result<(), &'static str> {
        if self.partial.len() + bytes.len() > self.limit + FRAMING {
            return Err("the server's line is too long");
        }
        self.partial.extend_from_slice(bytes);
        Ok(())
    }

    fn line(&mut self, line: &[u8]) -> Result<Option<Vec<u8>>, &'static str> {
        let line = line.strip_suffix(b"\r").unwrap_or(line);

        if line.is_empty() {
            return Ok(self.event.take());
        }
        // A comment is what keeps the stream alive.
        if line[0] == b':' {
            return Ok(None);
        }

        let data = line.strip_prefix(b"data:");
        let data = data.map(|data| data.strip_prefix(b" ").unwrap_or(data));
        match data {
            Some(data) if !data.is_empty() && self.event.is_none() => {
                self.event = Some(data.to_vec());
                Ok(None)
            }
            _ => Err("the server sent what is not a line of the owner's"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(chunks: &[&[u8]]) -> Result<Vec<String>, &'static str> {
        let mut decoder = Decoder::new(16);
        let mut lines = Vec::new();

        for chunk in chunks {
            decoder.push(chunk, |line| {
                lines.push(String::from_utf8(line).expect("text"));
            })?;
        }
        Ok(lines)
    }

    #[test]
    fn a_line_arrives_whole_however_it_was_cut() {
        let whole = b": hello\r\n\r\ndata: one\n\ndata:two\r\n\r\n";

        for cut in 0..whole.len() {
            let (a, b) = whole.split_at(cut);
            assert_eq!(decode(&[a, b]), Ok(vec!["one".into(), "two".into()]));
        }
    }

    #[test]
    fn an_event_that_was_not_closed_is_not_handed_on() {
        assert_eq!(decode(&[b"data: one\n"]), Ok(Vec::new()));
    }

    #[test]
    fn a_line_past_the_limit_ends_the_stream() {
        assert!(decode(&[b"data: 0123456789abcdef\n\n"]).is_ok());
        assert!(decode(&[b"data: 0123456789", b"0123456789"]).is_err());
    }

    #[test]
    fn what_the_server_never_sends_ends_the_stream() {
        for odd in [&b"event: x\n"[..], b"data:\n", b"data: a\ndata: b\n"] {
            assert!(decode(&[odd]).is_err());
        }
    }
}
