//! Property values.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use aletheiadb::PropertyValue;

/// The properties of one node or edge, by name.
pub type Properties = BTreeMap<&'static str, Value>;

/// The direction of a text in the space of a model. Each number is finite, and
/// two vectors are equal when all their bits are.
#[derive(Debug, Clone)]
pub struct Vector(Arc<[f32]>);

impl Vector {
    /// `None` for one that points nowhere: it is empty, has only zeros, or has
    /// a number that is not finite.
    #[must_use]
    pub fn new(numbers: &[f32]) -> Option<Self> {
        let points = numbers.iter().any(|number| *number != 0.0);
        let finite = numbers.iter().all(|number| number.is_finite());
        (points && finite).then(|| Self(numbers.into()))
    }

    /// Its numbers.
    #[must_use]
    pub fn numbers(&self) -> &[f32] {
        &self.0
    }

    fn has_bits_of(&self, other: &[f32]) -> bool {
        let bits = |number: &f32| number.to_bits();
        self.0.iter().map(bits).eq(other.iter().map(bits))
    }
}

impl PartialEq for Vector {
    fn eq(&self, other: &Self) -> bool {
        self.has_bits_of(&other.0)
    }
}

impl Eq for Vector {}

impl Hash for Vector {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for number in &*self.0 {
            number.to_bits().hash(state);
        }
    }
}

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
    /// A vector, for the vector index of its property.
    Vector(Vector),
}

impl Value {
    pub(in crate::engine::store) fn to_property(&self) -> PropertyValue {
        match self {
            Self::Text(text) => PropertyValue::from(text.as_str()),
            Self::Integer(number) => PropertyValue::from(*number),
            Self::Flag(flag) => PropertyValue::from(*flag),
            Self::Bytes(bytes) => PropertyValue::from(bytes.as_slice()),
            Self::Vector(vector) => PropertyValue::Vector(Arc::clone(&vector.0)),
        }
    }

    /// `None` for a type that the store never writes.
    pub(in crate::engine::store) fn from_property(value: &PropertyValue) -> Option<Self> {
        match value {
            PropertyValue::String(text) => Some(Self::Text(text.to_string())),
            PropertyValue::Int(number) => Some(Self::Integer(*number)),
            PropertyValue::Bool(flag) => Some(Self::Flag(*flag)),
            PropertyValue::Bytes(bytes) => Some(Self::Bytes(bytes.to_vec())),
            PropertyValue::Vector(vector) => Some(Self::Vector(Vector(Arc::clone(vector)))),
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
            (Self::Vector(new), PropertyValue::Vector(old)) => new.has_bits_of(old),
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
