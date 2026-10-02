//! Bounded SSE framing. Lines end with LF or CRLF. EOF publishes nothing.
use crate::error::{Error, Result};
use std::io::{BufRead, Read};

#[derive(Debug)]
pub struct Event {
    pub name: String,
    pub data: Vec<u8>,
}
/// The events in `input`, each at most `limit` bytes.
pub struct Events<R> {
    input: R,
    limit: usize,
    first: bool,
}
impl<R: BufRead> Events<R> {
    pub fn new(input: R, limit: usize) -> Self {
        Self {
            input,
            limit,
            first: true,
        }
    }
    /// The next event, or `None` at the end of input.
    pub fn event(&mut self) -> Result<Option<Event>> {
        let (mut name, mut data, mut seen) = (String::new(), Vec::new(), false);
        let mut line = Vec::new();
        while self.line(&mut line)? {
            if std::mem::take(&mut self.first) && line.starts_with(b"\xef\xbb\xbf") {
                line.drain(..3);
            }
            if line.is_empty() {
                if seen {
                    data.pop(); // Last data-line separator is not part of the event.
                    return Ok(Some(Event { name, data }));
                }
                name.clear();
                continue;
            }
            let colon = line.iter().position(|&b| b == b':').unwrap_or(line.len());
            let value = line.get(colon + 1..).unwrap_or(&[]);
            let value = value.strip_prefix(b" ").unwrap_or(value);
            match &line[..colon] {
                b"data" => {
                    data.extend_from_slice(value);
                    data.push(b'\n');
                    seen = true;
                }
                b"event" => {
                    name = std::str::from_utf8(value)
                        .map_err(|_| Error::new("InvalidUtf8"))?
                        .into();
                }
                _ => {}
            }
            if data.len() + name.len() > self.limit {
                return Err(Error::new("SseLimit"));
            }
        }
        Ok(None)
    }
    /// Reads one line into `line` without its end. False at the end of input,
    /// which drops an unended line.
    fn line(&mut self, line: &mut Vec<u8>) -> Result<bool> {
        line.clear();
        let max = self.limit + 2;
        (&mut self.input).take(max as u64).read_until(b'\n', line)?;
        if line.pop() != Some(b'\n') {
            return match line.len() + 1 {
                n if n >= max => Err(Error::new("SseLimit")),
                _ => Ok(false),
            };
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if line.len() > self.limit {
            return Err(Error::new("SseLimit"));
        }
        Ok(true)
    }
    /// After a stream's end marker only whitespace may follow.
    pub fn finish(mut self) -> Result<()> {
        loop {
            let bytes = self.input.fill_buf()?;
            if bytes.is_empty() {
                return Ok(());
            }
            if !bytes.iter().all(u8::is_ascii_whitespace) {
                return Err(Error::new("InvalidStream"));
            }
            let count = bytes.len();
            self.input.consume(count);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    fn events(input: &[u8], width: usize, limit: usize) -> Result<Vec<Event>> {
        let mut events = Events::new(BufReader::with_capacity(width, input), limit);
        std::iter::from_fn(|| events.event().transpose()).collect()
    }
    #[test]
    fn split_crlf_and_multiline() {
        let input = b"\xef\xbb\xbf: comment\r\nevent: test\r\ndata: a\r\ndata: b\r\n\r\n";
        for width in 1..=input.len() {
            let events = events(input, width, 1024).unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].name, "test");
            assert_eq!(events[0].data, b"a\nb");
        }
    }
    #[test]
    fn eof_does_not_dispatch_and_limits_apply() {
        assert!(events(b"data: unfinished", 4, 32).unwrap().is_empty());
        assert!(events(b"data: unfinished\n", 4, 32).unwrap().is_empty());
        assert_eq!(events(b"data: a", 4, 3).unwrap_err().name(), "SseLimit");
        assert_eq!(events(b"data: a\n", 4, 3).unwrap_err().name(), "SseLimit");
        assert_eq!(events(b"data\n\n", 4, 4).unwrap()[0].data, b"");
    }
}
