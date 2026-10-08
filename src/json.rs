//! Serde owns JSON syntax. This visitor adds duplicate-key and depth rejection.
use crate::{
    error::{Error, Fact, Result},
    text,
};
use serde::{
    Serialize,
    de::{self, DeserializeOwned, DeserializeSeed, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Number, Value};
use std::{
    fmt,
    io::{self, Write},
};

pub fn parse<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    Ok(serde_json::from_value(value(bytes)?)?)
}

/// A file the user writes, such as the configuration or a policy: strict
/// JSON, then the typed value with its positions. Its error keeps the
/// parser's reason, which may quote the file: the user's own, without secrets.
pub fn document<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    let parse = || -> serde_json::Result<T> {
        strict(bytes)?;
        serde_json::from_slice(bytes)
    };
    parse().map_err(|error| {
        let reason = error.to_string();
        let position = format!(" at line {} column {}", error.line(), error.column());
        let reason = reason.strip_suffix(&position).unwrap_or(&reason);
        let mut cut = text::prefix(reason, REASON).to_owned();
        if cut.len() < reason.len() {
            cut.push('…');
        }
        Error::from(error).with(Fact::Reason(cut))
    })
}

/// Bytes of a parser's reason: room for the fields it expected.
const REASON: usize = 512;

pub fn value(bytes: &[u8]) -> Result<Value> {
    Ok(strict(bytes)?)
}

/// The parse behind `value`, with serde's error and its position.
pub fn strict(bytes: &[u8]) -> serde_json::Result<Value> {
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let value = Node(64).deserialize(&mut decoder)?;
    decoder.end()?;
    Ok(value)
}

struct Node(u8);

impl<'de> DeserializeSeed<'de> for Node {
    type Value = Value;
    fn deserialize<D: de::Deserializer<'de>>(
        self,
        decoder: D,
    ) -> std::result::Result<Value, D::Error> {
        if self.0 == 0 {
            return Err(de::Error::custom("nesting limit"));
        }
        decoder.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Node {
    type Value = Value;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("bounded JSON without duplicate keys")
    }
    fn visit_unit<E: de::Error>(self) -> std::result::Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E: de::Error>(self, x: bool) -> std::result::Result<Value, E> {
        Ok(Value::Bool(x))
    }
    fn visit_i64<E: de::Error>(self, x: i64) -> std::result::Result<Value, E> {
        Ok(x.into())
    }
    fn visit_u64<E: de::Error>(self, x: u64) -> std::result::Result<Value, E> {
        Ok(x.into())
    }
    fn visit_f64<E: de::Error>(self, x: f64) -> std::result::Result<Value, E> {
        Number::from_f64(x)
            .map(Value::Number)
            .ok_or_else(|| E::custom("invalid number"))
    }
    fn visit_str<E: de::Error>(self, x: &str) -> std::result::Result<Value, E> {
        Ok(x.into())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(value) = seq.next_element_seed(Node(self.0 - 1))? {
            items.push(value);
        }
        Ok(Value::Array(items))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Value, A::Error> {
        let mut fields = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if fields.contains_key(&key) {
                return Err(de::Error::custom("duplicate key"));
            }
            fields.insert(key, map.next_value_seed(Node(self.0 - 1))?);
        }
        Ok(Value::Object(fields))
    }
}

pub fn encode(value: &impl Serialize, limit: usize) -> Result<Vec<u8>> {
    struct Bounded {
        bytes: Vec<u8>,
        limit: usize,
    }
    impl Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > self.limit - self.bytes.len() {
                return Err(io::Error::other("JSON limit"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut out = Bounded {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut out, value).map_err(|_| Error::new("JsonLimit"))?;
    Ok(out.bytes)
}

pub fn field<'a>(value: &'a Value, name: &str) -> Result<&'a Value> {
    value.get(name).ok_or(Error::new("InvalidResponse"))
}
pub fn text<'a>(value: &'a Value, name: &str) -> Result<&'a str> {
    field(value, name)?
        .as_str()
        .ok_or(Error::new("InvalidResponse"))
}
/// A field that is present and not null.
pub fn present<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    value.get(name).filter(|v| !v.is_null())
}
/// A text field that may be absent or null.
pub fn optional<'a>(value: &'a Value, name: &str) -> Result<Option<&'a str>> {
    present(value, name)
        .map(|v| v.as_str().ok_or(Error::new("InvalidResponse")))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_json() {
        for input in [r#"{"a":1,"a":2}"#, r#"{"a":{"b":1,"b":2}}"#, "[] []"] {
            assert!(value(input.as_bytes()).is_err());
        }
        assert!(value(format!("{}0{}", "[".repeat(65), "]".repeat(65)).as_bytes()).is_err());
        assert!(encode(&"hello", 4).is_err());
        assert_eq!(
            value(b"[null,true,1,-1,1.5]")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            5
        );
    }
}
