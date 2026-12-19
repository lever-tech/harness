//! Serde owns JSON syntax. Visitors reject duplicate keys, excessive depth,
//! and out-of-range whole numbers; encoding is bounded.
use crate::error::{Error, Result};
use serde::{
    Deserialize, Serialize,
    de::{self, DeserializeOwned, DeserializeSeed, MapAccess, SeqAccess, Unexpected, Visitor},
};
use serde_json::{Map, Number, Value};
use std::{
    fmt,
    io::{self, Write},
};

/// A whole number in `MIN..=MAX`: one outside it is never made. Out of range
/// fails the parse, so the error quotes the line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Int<const MIN: u32, const MAX: u32>(u32);
impl<const MIN: u32, const MAX: u32> Int<MIN, MAX> {
    pub const fn new(n: u32) -> Option<Self> {
        if MIN <= n && n <= MAX {
            Some(Self(n))
        } else {
            None
        }
    }
    /// A constant, checked when the program is compiled.
    pub const fn of<const N: u32>() -> Self {
        const { assert!(MIN <= N && N <= MAX, "the constant is outside the range") };
        Self(N)
    }
    /// The number in the range nearest to `n`.
    pub const fn nearest(n: u32) -> Self {
        const { assert!(MIN <= MAX, "the range is empty") };
        Self(if n < MIN {
            MIN
        } else if n > MAX {
            MAX
        } else {
            n
        })
    }
    pub const fn get(self) -> u32 {
        self.0
    }
}
impl<'de, const MIN: u32, const MAX: u32> Deserialize<'de> for Int<MIN, MAX> {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> std::result::Result<Self, D::Error> {
        decoder.deserialize_u64(Self(MIN))
    }
}
/// Its own visitor: the error comes from inside the number, at its position.
impl<const MIN: u32, const MAX: u32> Visitor<'_> for Int<MIN, MAX> {
    type Value = Self;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "a whole number in {MIN}..={MAX}")
    }
    fn visit_u64<E: de::Error>(self, n: u64) -> std::result::Result<Self, E> {
        let fits = u32::try_from(n).ok().and_then(Self::new);
        fits.ok_or_else(|| E::invalid_value(Unexpected::Unsigned(n), &self))
    }
}

pub fn parse<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    Ok(serde_json::from_value(value(bytes)?)?)
}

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
    // The writer fails only at the limit; any other failure is a value that
    // is not JSON, and is named so.
    serde_json::to_writer(&mut out, value).map_err(|error| match error.is_io() {
        true => Error::new("JsonLimit"),
        false => Error::from(error),
    })?;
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
pub fn present<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    value.get(name).filter(|v| !v.is_null())
}
pub fn optional<'a>(value: &'a Value, name: &str) -> Result<Option<&'a str>> {
    present(value, name)
        .map(|v| v.as_str().ok_or(Error::new("InvalidResponse")))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_whole_number_outside_its_range_is_never_made() {
        for (good, n) in [("1", 1), ("2", 2), ("3", 3)] {
            let number: Int<1, 3> = parse(good.as_bytes()).unwrap();
            assert_eq!(Some(number), Int::new(n));
            assert_eq!(number.get(), n);
            assert_eq!(serde_json::to_string(&number).unwrap(), good);
        }
        for bad in ["0", "4", "-1", "1.5", "4294967296", "\"2\"", "null"] {
            assert!(parse::<Int<1, 3>>(bad.as_bytes()).is_err(), "{bad}");
        }
        assert_eq!(Int::<1, 3>::new(0), None);
        assert_eq!(Int::<1, 3>::new(4), None);
        assert_eq!(Int::<1, 3>::of::<2>().get(), 2);
        for (n, nearest) in [(0, 1), (1, 1), (3, 3), (4, 3), (u32::MAX, 3)] {
            assert_eq!(Int::<1, 3>::nearest(n).get(), nearest);
        }
    }

    #[test]
    fn strict_json() {
        for input in [r#"{"a":1,"a":2}"#, r#"{"a":{"b":1,"b":2}}"#, "[] []"] {
            assert!(value(input.as_bytes()).is_err());
        }
        assert!(value(format!("{}0{}", "[".repeat(65), "]".repeat(65)).as_bytes()).is_err());
        assert_eq!(encode(&"hello", 4).unwrap_err().name(), "JsonLimit");
        // What cannot be written as JSON at all is not a text too long.
        let keyed = std::collections::BTreeMap::from([(vec![1u8], 1u8)]);
        assert_eq!(encode(&keyed, 64).unwrap_err().name(), "InvalidJson");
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
