//! Text that takes one pointer in the record that holds it.
//!
//! A [`GraphRecord`](crate::GraphRecord) is as wide as its widest node, and
//! a reader of a whole store holds one per record. Most of its fields belong
//! to agent, project or verification records and are absent from every code
//! record and every edge. An absent `Option<String>` takes 24 bytes. An
//! absent `Option<ThinText>` takes 8.
//!
//! Use it for a text field that few records populate. A field that most code
//! records populate stays a `String`, which costs one allocation less.

use std::{borrow::Borrow, fmt, ops::Deref};

use serde::{Deserialize, Serialize};

/// Text behind one pointer. It reads as a `str`, and its JSON is a string.
#[derive(
    schemars::JsonSchema,
    Debug,
    Clone,
    Eq,
    PartialEq,
    Ord,
    PartialOrd,
    Hash,
    Default,
    Serialize,
    Deserialize,
)]
#[serde(transparent)]
#[schemars(inline)]
// The second pointer is the point: a `Box<str>` is as wide as two.
#[allow(clippy::box_collection)]
pub struct ThinText(Box<String>);

impl ThinText {
    /// The text.
    #[must_use]
    pub const fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl Deref for ThinText {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for ThinText {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for ThinText {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ThinText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<String> for ThinText {
    fn from(text: String) -> Self {
        Self(Box::new(text))
    }
}

impl From<&str> for ThinText {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl From<ThinText> for String {
    fn from(text: ThinText) -> Self {
        *text.0
    }
}

impl PartialEq<str> for ThinText {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for ThinText {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for ThinText {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<ThinText> for str {
    fn eq(&self, other: &ThinText) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<ThinText> for &str {
    fn eq(&self, other: &ThinText) -> bool {
        *self == other.as_str()
    }
}

impl PartialEq<ThinText> for String {
    fn eq(&self, other: &ThinText) -> bool {
        self == other.as_str()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absent_text_takes_one_pointer() {
        assert_eq!(
            std::mem::size_of::<Option<ThinText>>(),
            std::mem::size_of::<usize>()
        );
    }

    #[test]
    fn it_reads_and_writes_as_a_string() {
        let text = ThinText::from("caf\u{e9}");
        assert_eq!(text, "caf\u{e9}");
        assert_eq!(text.to_string(), "caf\u{e9}");
        let json = serde_json::to_string(&Some(text.clone())).expect("serializes");
        assert_eq!(json, "\"caf\u{e9}\"");
        assert_eq!(
            serde_json::from_str::<Option<ThinText>>(&json).expect("parses"),
            Some(text)
        );
        assert_eq!(
            serde_json::from_str::<Option<ThinText>>("null").expect("parses"),
            None
        );
    }
}
