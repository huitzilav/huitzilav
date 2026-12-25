// SPDX-License-Identifier: MPL-2.0
//! Minimal JSON object writer for one-line benchmark records.

use std::fmt::Write as _;

/// A JSON value as used in benchmark records.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Objects(Vec<Object>),
    Nested(Object),
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<u64> for Value {
    fn from(v: u64) -> Self {
        Self::Int(i64::try_from(v).unwrap_or(i64::MAX))
    }
}

impl From<usize> for Value {
    fn from(v: usize) -> Self {
        Self::from(v as u64)
    }
}

impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Self::Int(v)
    }
}

impl From<i32> for Value {
    fn from(v: i32) -> Self {
        Self::Int(i64::from(v))
    }
}

impl From<f64> for Value {
    fn from(v: f64) -> Self {
        Self::Float(v)
    }
}

impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Self::Str(v.to_string())
    }
}

impl From<String> for Value {
    fn from(v: String) -> Self {
        Self::Str(v)
    }
}

impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(v: Option<T>) -> Self {
        v.map_or(Self::Null, Into::into)
    }
}

/// An ordered JSON object, written on one line.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Object {
    fields: Vec<(String, Value)>,
}

impl Object {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a field (keys keep insertion order; a repeated key replaces the old value).
    pub fn set(&mut self, key: &str, value: impl Into<Value>) -> &mut Self {
        let value = value.into();
        if let Some(slot) = self.fields.iter_mut().find(|(k, _)| k == key) {
            slot.1 = value;
        } else {
            self.fields.push((key.to_string(), value));
        }
        self
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.fields.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// Serialises the object as a single line of JSON.
    #[must_use]
    pub fn to_line(&self) -> String {
        let mut out = String::from("{");
        for (i, (k, v)) in self.fields.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_str(&mut out, k);
            out.push(':');
            write_value(&mut out, v);
        }
        out.push('}');
        out
    }
}

fn write_value(out: &mut String, v: &Value) {
    match v {
        Value::Nested(o) => out.push_str(&o.to_line()),
        Value::Objects(v) => {
            out.push('[');
            for (i, o) in v.iter().enumerate() {
                if i > 0 {
                    out.push(',')
                }
                out.push_str(&o.to_line())
            }
            out.push(']')
        }
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Int(i) => {
            let _ = write!(out, "{i}");
        }
        Value::Float(f) => {
            if f.is_finite() {
                let _ = write!(out, "{f:.3}");
            } else {
                out.push_str("null");
            }
        }
        Value::Str(s) => write_str(out, s),
    }
}

fn write_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_all_value_kinds_in_order() {
        let mut o = Object::new();
        o.set("tool", "engine")
            .set("n", 42u64)
            .set("neg", -3i64)
            .set("ms", 1.5f64)
            .set("ok", true)
            .set("none", Option::<u64>::None);
        assert_eq!(
            o.to_line(),
            r#"{"tool":"engine","n":42,"neg":-3,"ms":1.500,"ok":true,"none":null}"#
        );
    }

    #[test]
    fn escapes_strings() {
        let mut o = Object::new();
        o.set("s", "a\"b\\c\nd\u{1}é");
        assert_eq!(o.to_line(), r#"{"s":"a\"b\\c\nd\u0001é"}"#);
    }

    #[test]
    fn repeated_key_replaces_and_nan_is_null() {
        let mut o = Object::new();
        o.set("a", 1u64).set("a", f64::NAN);
        assert_eq!(o.to_line(), r#"{"a":null}"#);
    }
}
