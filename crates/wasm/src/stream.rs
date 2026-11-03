//! Incremental JSON encoding: one bounded chunk, no encoded whole-document cache.
//! The stack owns the pending packet's values; strings and containers resume at
//! their exact byte/item seam. No command is re-folded to get the next chunk.
use serde_json::Value;
const CHUNK: usize = 64 * 1024;
enum Frame {
    Value(Value),
    Array(std::vec::IntoIter<Value>, bool),
    Object(serde_json::map::IntoIter, bool),
    String(String, usize, bool),
    Bytes(Vec<u8>),
}
pub(super) struct Stream {
    stack: Vec<Frame>,
}
impl Stream {
    pub(super) fn new(value: Value) -> Self {
        Self {
            stack: vec![Frame::Value(value)],
        }
    }
    pub(super) fn chunk(&mut self) -> (Vec<u8>, bool) {
        let mut out = Vec::with_capacity(CHUNK);
        while out.len() + 6 <= CHUNK {
            let Some(frame) = self.stack.pop() else {
                break;
            };
            match frame {
                Frame::Bytes(bytes) => {
                    if bytes.len() > CHUNK - out.len() {
                        self.stack.push(Frame::Bytes(bytes));
                        break;
                    }
                    out.extend(bytes);
                }
                Frame::Value(value) => match value {
                    Value::Null => self.stack.push(Frame::Bytes(b"null".to_vec())),
                    Value::Bool(b) => self.stack.push(Frame::Bytes(if b {
                        b"true".to_vec()
                    } else {
                        b"false".to_vec()
                    })),
                    Value::Number(n) => self.stack.push(Frame::Bytes(n.to_string().into_bytes())),
                    Value::String(s) => self.stack.push(Frame::String(s, 0, false)),
                    Value::Array(a) => {
                        out.push(b'[');
                        self.stack.push(Frame::Array(a.into_iter(), true));
                    }
                    Value::Object(o) => {
                        out.push(b'{');
                        self.stack.push(Frame::Object(o.into_iter(), true));
                    }
                },
                Frame::Array(mut items, first) => {
                    if let Some(value) = items.next() {
                        self.stack.push(Frame::Array(items, false));
                        self.stack.push(Frame::Value(value));
                        if !first {
                            out.push(b',');
                        }
                    } else {
                        out.push(b']');
                    }
                }
                Frame::Object(mut items, first) => {
                    if let Some((key, value)) = items.next() {
                        self.stack.push(Frame::Object(items, false));
                        self.stack.push(Frame::Value(value));
                        self.stack.push(Frame::Bytes(vec![b':']));
                        self.stack.push(Frame::String(key, 0, false));
                        if !first {
                            out.push(b',');
                        }
                    } else {
                        out.push(b'}');
                    }
                }
                Frame::String(text, mut at, started) => {
                    if !started {
                        out.push(b'"');
                    }
                    while out.len() + 6 <= CHUNK && at < text.len() {
                        let ch = text[at..].chars().next().expect("character boundary");
                        at += ch.len_utf8();
                        match ch {
                            '"' => out.extend_from_slice(b"\\\""),
                            '\\' => out.extend_from_slice(b"\\\\"),
                            '\n' => out.extend_from_slice(b"\\n"),
                            '\r' => out.extend_from_slice(b"\\r"),
                            '\t' => out.extend_from_slice(b"\\t"),
                            '\u{08}' => out.extend_from_slice(b"\\b"),
                            '\u{0c}' => out.extend_from_slice(b"\\f"),
                            ch if ch < ' ' => out
                                .extend_from_slice(format!("\\u{:04x}", u32::from(ch)).as_bytes()),
                            ch => out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes()),
                        }
                    }
                    if at == text.len() && out.len() < CHUNK {
                        out.push(b'"');
                    } else {
                        self.stack.push(Frame::String(text, at, true));
                    }
                }
            }
        }
        (out, !self.stack.is_empty())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn valid_large_escaped_packet_resumes_without_truncation_or_reexecution() {
        let value = serde_json::json!({"commands":[{"id":19,"text":"original"}],"doc":{"rows":[{"runs":[{"t":"\0é中\\\"".repeat(100_000)}]}]}});
        let expected = serde_json::to_vec(&value).unwrap();
        let mut stream = Stream::new(value);
        let mut actual = Vec::new();
        let mut count = 0;
        loop {
            let (chunk, more) = stream.chunk();
            assert!(!chunk.is_empty());
            assert!(chunk.len() <= 64 * 1024);
            actual.extend(chunk);
            count += 1;
            if !more {
                break;
            }
        }
        assert!(count > 10);
        assert_eq!(actual, expected);
    }
}
