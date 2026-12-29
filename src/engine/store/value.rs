//! Property values.

use std::collections::BTreeMap;

use aletheiadb::PropertyValue;

/// The properties of one node or edge, by name.
pub type Properties = BTreeMap<&'static str, Value>;

/// The value of one property.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Value {
    /// Text.
    Text(String),
    /// A whole number.
    Integer(i64),
    /// Yes or no.
    Flag(bool),
    /// Packed data that no query filters on.
    Bytes(Vec<u8>),
}

impl Value {
    pub(in crate::engine::store) fn to_property(&self) -> PropertyValue {
        match self {
            Self::Text(text) => PropertyValue::from(text.as_str()),
            Self::Integer(number) => PropertyValue::from(*number),
            Self::Flag(flag) => PropertyValue::from(*flag),
            Self::Bytes(bytes) => PropertyValue::from(bytes.as_slice()),
        }
    }

    /// `None` for a type that the store never writes.
    pub(in crate::engine::store) fn from_property(value: &PropertyValue) -> Option<Self> {
        match value {
            PropertyValue::String(text) => Some(Self::Text(text.to_string())),
            PropertyValue::Int(number) => Some(Self::Integer(*number)),
            PropertyValue::Bool(flag) => Some(Self::Flag(*flag)),
            PropertyValue::Bytes(bytes) => Some(Self::Bytes(bytes.to_vec())),
            _ => None,
        }
    }

    /// Whether the store holds exactly this value. It copies nothing.
    pub(in crate::engine::store) fn is(&self, stored: &PropertyValue) -> bool {
        match (self, stored) {
            (Self::Text(new), PropertyValue::String(old)) => **new == **old,
            (Self::Integer(new), PropertyValue::Int(old)) => new == old,
            (Self::Flag(new), PropertyValue::Bool(old)) => new == old,
            (Self::Bytes(new), PropertyValue::Bytes(old)) => **new == **old,
            _ => false,
        }
    }
}

impl From<&str> for Value {
    fn from(text: &str) -> Self {
        Self::Text(text.to_owned())
    }
}

impl From<String> for Value {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<i64> for Value {
    fn from(number: i64) -> Self {
        Self::Integer(number)
    }
}

impl From<bool> for Value {
    fn from(flag: bool) -> Self {
        Self::Flag(flag)
    }
}

impl From<Vec<u8>> for Value {
    fn from(bytes: Vec<u8>) -> Self {
        Self::Bytes(bytes)
    }
}
