//! A value of the tree read as the type a field asks for. A scalar is text
//! until then: a string field takes `no`, `1.0` and `true` as written, a
//! number field parses its digits, and only a field that takes any JSON
//! reads an unquoted `true`, `false`, `null` or number as that. A map keeps
//! its written order, and a scalar that is exactly an input's name is the
//! value its file was given.
use crate::tree::{At, Tree, scalar};
use lh_core::error::Result;
use lh_yaml::{Node, Value};
use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, IntoDeserializer, MapAccess, SeqAccess,
    Visitor, value::MapAccessDeserializer,
};
use std::{cell::Cell, fmt};

impl Tree {
    /// `at` as a `T`. A mistake names the innermost value it was found in.
    pub fn typed<'a, T: DeserializeOwned>(&'a self, at: At<'a>) -> Result<T> {
        let last = Cell::new(at);
        let typed = Typed {
            tree: self,
            at,
            last: &last,
        };

        T::deserialize(typed)
            .map_err(|Failure(reason)| self.fail(last.get(), "InvalidConfig", &reason))
    }
}

#[derive(Clone, Copy)]
struct Typed<'a, 'l> {
    tree: &'a Tree,
    at: At<'a>,
    last: &'l Cell<At<'a>>,
}

#[derive(Debug)]
struct Failure(String);

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Failure {}

impl de::Error for Failure {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self(message.to_string())
    }
}

/// What an unquoted scalar is where any JSON is taken.
enum Literal<'a> {
    Null,
    Bool(bool),
    Whole(i64),
    Real(f64),
    Text(&'a str),
}

fn literal(text: &str) -> Literal<'_> {
    let digit = text
        .trim_start_matches(['-', '+'])
        .starts_with(|c: char| c.is_ascii_digit());
    let real = || text.parse::<f64>().ok().filter(|real| real.is_finite());

    match text {
        "null" | "~" | "" => Literal::Null,
        "true" => Literal::Bool(true),
        "false" => Literal::Bool(false),
        _ if !digit => Literal::Text(text),
        _ => match (text.parse::<i64>(), real()) {
            (Ok(whole), _) => Literal::Whole(whole),
            (_, Some(real)) => Literal::Real(real),
            _ => Literal::Text(text),
        },
    }
}

impl<'a> Typed<'a, '_> {
    /// The value to read: what the file was given, when this names an input.
    fn enter(mut self) -> std::result::Result<Self, Failure> {
        self.last.set(self.at);
        let given = self.tree.input(self.at);
        self.at = given.map_err(|error| Failure(error.report(false)))?;

        Ok(self)
    }

    fn child(self, node: &'a Node) -> Self {
        Self {
            at: self.at.inside(node),
            ..self
        }
    }
}

impl<'de> Deserializer<'de> for Typed<'_, '_> {
    type Error = Failure;

    fn deserialize_any<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Failure> {
        let this = self.enter()?;

        match &this.at.node.value {
            Value::Scalar { text, plain: true } => match literal(text) {
                Literal::Null => visitor.visit_unit(),
                Literal::Bool(value) => visitor.visit_bool(value),
                Literal::Whole(value) => visitor.visit_i64(value),
                Literal::Real(value) => visitor.visit_f64(value),
                Literal::Text(value) => visitor.visit_str(value),
            },
            Value::Scalar { text, .. } => visitor.visit_str(text),
            Value::List(items) => visitor.visit_seq(Items {
                of: this,
                items: items.iter(),
            }),
            Value::Map(members) => visitor.visit_map(Members {
                of: this,
                members: members.iter(),
                value: None,
            }),
        }
    }

    fn deserialize_u64<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Failure> {
        let this = self.enter()?;
        if let Value::Scalar { text, plain: true } = &this.at.node.value
            && let Ok(value) = text.parse::<u64>()
        {
            return visitor.visit_u64(value);
        }

        this.deserialize_any(visitor)
    }

    fn deserialize_string<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Failure> {
        let this = self.enter()?;

        match scalar(this.at.node) {
            Some(text) => visitor.visit_str(text),
            None => this.deserialize_any(visitor),
        }
    }

    fn deserialize_str<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Failure> {
        self.deserialize_string(visitor)
    }

    fn deserialize_identifier<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Failure> {
        self.deserialize_string(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Failure> {
        let this = self.enter()?;
        let null = |text: &str| matches!(literal(text), Literal::Null);

        match &this.at.node.value {
            Value::Scalar { text, plain: true } if null(text) => visitor.visit_none(),
            _ => visitor.visit_some(this),
        }
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> std::result::Result<V::Value, Failure> {
        let this = self.enter()?;

        match &this.at.node.value {
            Value::Scalar { text, .. } => visitor.visit_enum(text.as_str().into_deserializer()),
            Value::Map(members) => visitor.visit_enum(MapAccessDeserializer::new(Members {
                of: this,
                members: members.iter(),
                value: None,
            })),
            Value::List(_) => Err(de::Error::custom("a list where one of a set of names goes")),
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        visitor: V,
    ) -> std::result::Result<V::Value, Failure> {
        visitor.visit_newtype_struct(self)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 f32 f64 char bytes byte_buf unit
        unit_struct seq tuple tuple_struct map struct ignored_any
    }
}

struct Items<'a, 'l> {
    of: Typed<'a, 'l>,
    items: std::slice::Iter<'a, Node>,
}

impl<'de> SeqAccess<'de> for Items<'_, '_> {
    type Error = Failure;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> std::result::Result<Option<T::Value>, Failure> {
        let item = self
            .items
            .next()
            .map(|node| seed.deserialize(self.of.child(node)));

        item.transpose()
    }
}

struct Members<'a, 'l> {
    of: Typed<'a, 'l>,
    members: std::slice::Iter<'a, (Node, Node)>,
    value: Option<&'a Node>,
}

impl<'de> MapAccess<'de> for Members<'_, '_> {
    type Error = Failure;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> std::result::Result<Option<K::Value>, Failure> {
        let Some((key, value)) = self.members.next() else {
            return Ok(None);
        };
        self.value = Some(value);
        self.of.last.set(self.of.at.inside(key));

        // A key is its text: never an input's name, never a number.
        let text = scalar(key).unwrap_or_default();
        seed.deserialize(text.into_deserializer()).map(Some)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> std::result::Result<V::Value, Failure> {
        let value = self.value.take().expect("a key came first");

        seed.deserialize(self.of.child(value))
    }
}
