//! Bounded SSE framing. Lines end with LF or CRLF. EOF publishes nothing.
use crate::error::{Error, Result};
use std::io::BufRead;

#[derive(Debug)]
pub struct Event {
    pub name: String,
    pub data: Vec<u8>,
}
pub struct Events<R> {
    input: R,
    limit: usize,
    first: bool,
}
impl<R: BufRead> Events<R> {
    pub(crate) fn input_mut(&mut self) -> &mut R {
        &mut self.input
    }
    pub fn new(input: R, limit: usize) -> Self {
        Self {
            input,
            limit,
            first: true,
        }
    }
    pub fn event(&mut self) -> Result<Option<Event>> {
        self.event_with(&mut |_, _| {})
    }
    /// Like `event`, reporting to `framing` before each buffered read whether
    /// an event or partial line is already underway.
    pub(crate) fn event_with(
        &mut self,
        framing: &mut dyn FnMut(&mut R, bool),
    ) -> Result<Option<Event>> {
        let (mut name, mut data, mut seen) = (String::new(), Vec::new(), false);
        while let Some(mut line) = self.line(seen || !name.is_empty(), framing)? {
            if std::mem::take(&mut self.first) && line.starts_with(b"\xef\xbb\xbf") {
                line.drain(..3);
            }
            if line.is_empty() {
                if seen {
                    data.pop(); // Last data-line separator is not part of the event.
                    framing(&mut self.input, false);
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
        framing(&mut self.input, false);
        Ok(None)
    }
    /// One line without its end. `None` at the end of input, which drops an
    /// unended line.
    fn line(
        &mut self,
        in_event: bool,
        framing: &mut dyn FnMut(&mut R, bool),
    ) -> Result<Option<Vec<u8>>> {
        let max = self.limit + 2;
        let mut line = Vec::new();
        loop {
            framing(&mut self.input, in_event || !line.is_empty());
            let available = match self.input.fill_buf() {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            };
            if available.is_empty() {
                return Ok(None);
            }

            let room = max - line.len();
            let mut slice = &available[..available.len().min(room)];
            let before = line.len();
            let take = slice.read_until(b'\n', &mut line)?;
            let ended = take > 0 && line.len() > before && line.last() == Some(&b'\n');
            self.input.consume(take);

            if ended {
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                if line.len() > self.limit {
                    return Err(Error::new("SseLimit"));
                }
                return Ok(Some(line));
            }
            if line.len() >= max {
                return Err(Error::new("SseLimit"));
            }
        }
    }
    /// After a stream's end marker only whitespace may follow.
    pub(crate) fn finish_with(mut self, framing: &mut dyn FnMut(&mut R, bool)) -> Result<()> {
        framing(&mut self.input, true);
        loop {
            let bytes = match self.input.fill_buf() {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            };
            if bytes.is_empty() {
                framing(&mut self.input, false);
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
    use lh_testkit::{Pieces, Rng, fuzz};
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

    /// A random stream and what it holds: each event with the offset its
    /// blank line ends at, and the largest size `limit` must allow.
    struct Stream {
        input: Vec<u8>,
        events: Vec<((String, Vec<u8>), usize)>,
        largest: usize,
    }
    fn stream(rng: &mut Rng) -> Stream {
        let mut input = Vec::new();
        if rng.chance(20) {
            input.extend(b"\xef\xbb\xbf");
        }
        // A byte order mark alone is an unended line, which fails only once
        // it fills the room for a line and its two-byte end.
        let (mut events, mut largest) = (Vec::new(), input.len().saturating_sub(1));
        for _ in 0..rng.below(6) {
            let (mut name, mut data, mut seen) = (String::new(), Vec::new(), false);
            for _ in 0..rng.below(5) {
                let mut text = Vec::new();
                match rng.below(5) {
                    0 => {
                        name = (0..rng.below(4))
                            .map(|_| *rng.pick(&['a', ' ', ':', 'é']))
                            .collect();
                        text.extend(b"event: ");
                        text.extend(name.as_bytes());
                    }
                    1 => text.extend(*rng.pick(&[
                        &b": note"[..],
                        b":",
                        b"id: 1",
                        b"retry: 5",
                        b"other",
                    ])),
                    _ => {
                        let value: Vec<u8> =
                            (0..rng.below(6)).map(|_| *rng.pick(b"a :\xff\0")).collect();
                        let bare = !value.starts_with(b" ") && rng.chance(30);
                        text.extend(if bare { &b"data:"[..] } else { b"data: " });
                        text.extend(&value);
                        data.extend(&value);
                        data.push(b'\n');
                        seen = true;
                    }
                }
                largest = largest.max(line(&mut input, rng, &text));
                largest = largest.max(data.len() + name.len());
            }
            largest = largest.max(line(&mut input, rng, b""));
            if seen {
                data.pop();
                events.push(((name, data), input.len()));
            }
        }
        Stream {
            input,
            events,
            largest,
        }
    }
    /// Writes a line with a random end; its length, with the byte order mark
    /// if it is the first.
    fn line(input: &mut Vec<u8>, rng: &mut Rng, text: &[u8]) -> usize {
        let start = if input == b"\xef\xbb\xbf" {
            0
        } else {
            input.len()
        };
        input.extend(text);
        let length = input.len() - start;
        input.extend(*rng.pick(&[&b"\n"[..], b"\r\n"]));
        length
    }
    fn read(input: &[u8], rng: &mut Rng, limit: usize) -> Result<Vec<(String, Vec<u8>)>> {
        let width = *rng.pick(&[1, 2, 3, 16, 4096]);
        let reader = BufReader::with_capacity(width, Pieces::new(input, rng));
        let mut events = Events::new(reader, limit);
        std::iter::from_fn(|| events.event().transpose())
            .map(|event| event.map(|event| (event.name, event.data)))
            .collect()
    }

    #[test]
    fn random_streams_give_their_events_within_the_limit() {
        fuzz!(1000, |rng| {
            let stream = stream(rng);
            let limit = if rng.chance(50) {
                1 << 16
            } else {
                rng.below(24)
            };
            let got = read(&stream.input, rng, limit);
            if stream.largest > limit {
                assert_eq!(got.unwrap_err().name(), "SseLimit");
            } else {
                let expected: Vec<_> = stream.events.into_iter().map(|(event, _)| event).collect();
                assert_eq!(got.unwrap(), expected);
            }
        });
    }
    #[test]
    fn a_stream_cut_short_gives_the_events_that_ended() {
        fuzz!(1000, |rng| {
            let stream = stream(rng);
            let cut = rng.below(stream.input.len() + 1);
            let expected: Vec<_> = (stream.events.into_iter())
                .filter(|(_, end)| *end <= cut)
                .map(|(event, _)| event)
                .collect();
            assert_eq!(read(&stream.input[..cut], rng, 1 << 16).unwrap(), expected);
        });
    }
}
