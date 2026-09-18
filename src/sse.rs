//! Bounded SSE framing, independent of provider completion. EOF publishes nothing.
use crate::error::{Error, Result};

#[derive(Debug)]
pub struct Event {
    pub name: String,
    pub data: Vec<u8>,
}
pub struct Decoder {
    line: Vec<u8>,
    data: Vec<u8>,
    name: String,
    seen_data: bool,
    after_cr: bool,
    first_line: bool,
    limit: usize,
}
impl Decoder {
    pub fn new(limit: usize) -> Self {
        Self {
            line: Vec::new(),
            data: Vec::new(),
            name: String::new(),
            seen_data: false,
            after_cr: false,
            first_line: true,
            limit,
        }
    }
    pub fn next(&mut self, input: &[u8]) -> Result<(usize, Option<Event>)> {
        for (i, &byte) in input.iter().enumerate() {
            if self.after_cr {
                self.after_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            if byte == b'\n' || byte == b'\r' {
                self.after_cr = byte == b'\r';
                if let Some(event) = self.end_line()? {
                    return Ok((i + 1, Some(event)));
                }
            } else {
                if self.line.len() == self.limit {
                    return Err(Error::new("SseLimit"));
                }
                self.line.push(byte);
            }
        }
        Ok((input.len(), None))
    }
    fn end_line(&mut self) -> Result<Option<Event>> {
        if self.first_line {
            self.first_line = false;
            if self.line.starts_with(b"\xef\xbb\xbf") {
                self.line.drain(..3);
            }
        }
        if self.line.is_empty() {
            let event = if self.seen_data {
                self.data.pop(); // Last data-line separator is not part of the event.
                Some(Event {
                    name: std::mem::take(&mut self.name),
                    data: std::mem::take(&mut self.data),
                })
            } else {
                self.name.clear();
                None
            };
            self.seen_data = false;
            return Ok(event);
        }
        let colon = self
            .line
            .iter()
            .position(|&b| b == b':')
            .unwrap_or(self.line.len());
        let key = &self.line[..colon];
        let value = self.line.get(colon + 1..).unwrap_or(&[]);
        let value = value.strip_prefix(b" ").unwrap_or(value);
        match key {
            b"data" => {
                self.data.extend_from_slice(value);
                self.data.push(b'\n');
                self.seen_data = true;
            }
            b"event" => {
                self.name = std::str::from_utf8(value)
                    .map_err(|_| Error::new("InvalidUtf8"))?
                    .into();
            }
            _ => {}
        }
        self.line.clear();
        if self.data.len() + self.name.len() > self.limit {
            return Err(Error::new("SseLimit"));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn split_crlf_and_multiline() {
        let input = b": comment\r\nevent: test\r\ndata: a\r\ndata: b\r\n\r\n";
        for width in 1..=input.len() {
            let mut decoder = Decoder::new(1024);
            let mut events = Vec::new();
            for chunk in input.chunks(width) {
                let mut rest = chunk;
                while !rest.is_empty() {
                    let (used, event) = decoder.next(rest).unwrap();
                    rest = &rest[used..];
                    if let Some(e) = event {
                        events.push(e);
                    }
                }
            }
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].name, "test");
            assert_eq!(events[0].data, b"a\nb");
        }
    }
    #[test]
    fn eof_does_not_dispatch_and_limits_apply() {
        assert!(
            Decoder::new(32)
                .next(b"data: unfinished")
                .unwrap()
                .1
                .is_none()
        );
        assert!(Decoder::new(3).next(b"data: a").is_err());
    }
}
