//! A value that many records in a row carry unchanged.
//!
//! Every record a scan writes names the same producer, and every record of
//! one replayed commit carries the same commit block. Each record held its
//! own copy: over a store of 760,000 records the producers alone took
//! hundreds of megabytes. A [`Shared`] value is one allocation that those
//! records point to.

use std::{
    cell::RefCell,
    ops::{Deref, DerefMut},
    sync::{Arc, Weak},
    thread::LocalKey,
};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A value that records decoded one after the other share when it is equal.
pub trait Repeated: Clone + Eq + 'static {
    /// The value decoded last on this thread. It is weak, so it keeps no
    /// value that no record holds.
    fn last_decoded() -> &'static LocalKey<RefCell<Weak<Self>>>;
}

/// A shared value. It reads as a `T`, and its JSON is that of `T`. A change
/// to one record's value leaves the others alone.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Shared<T>(Arc<T>);

impl<T: Repeated> Shared<T> {
    /// `value`, or the value decoded last on this thread when it is equal.
    fn decoded(value: T) -> Self {
        T::last_decoded().with_borrow_mut(|last| {
            if let Some(last) = last.upgrade()
                && *last == value
            {
                return Self(last);
            }
            let value = Arc::new(value);
            *last = Arc::downgrade(&value);
            Self(value)
        })
    }
}

impl<T> Deref for Shared<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Clone> DerefMut for Shared<T> {
    fn deref_mut(&mut self) -> &mut T {
        Arc::make_mut(&mut self.0)
    }
}

impl<T> From<T> for Shared<T> {
    fn from(value: T) -> Self {
        Self(Arc::new(value))
    }
}

impl<T: Serialize> Serialize for Shared<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (**self).serialize(serializer)
    }
}

impl<'de, T: Repeated + Deserialize<'de>> Deserialize<'de> for Shared<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Self::decoded)
    }
}

impl<T: schemars::JsonSchema> schemars::JsonSchema for Shared<T> {
    fn inline_schema() -> bool {
        T::inline_schema()
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        T::schema_name()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        T::schema_id()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        T::json_schema(generator)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
    struct Name(String);

    impl Repeated for Name {
        fn last_decoded() -> &'static LocalKey<RefCell<Weak<Self>>> {
            thread_local!(static LAST: RefCell<Weak<Name>> = const { RefCell::new(Weak::new()) });
            &LAST
        }
    }

    fn decode(json: &str) -> Vec<Shared<Name>> {
        serde_json::from_str(json).expect("parses")
    }

    #[test]
    fn equal_values_in_a_row_are_one_value() {
        let names = decode(r#"["a","a","b","b","a"]"#);
        assert!(Arc::ptr_eq(&names[0].0, &names[1].0));
        assert!(Arc::ptr_eq(&names[2].0, &names[3].0));
        assert_eq!(names[0], names[4]);
        assert_ne!(names[0], names[2]);
        let json = serde_json::to_string(&names).expect("serializes");
        assert_eq!(json, r#"["a","a","b","b","a"]"#);
    }

    #[test]
    fn a_change_to_one_leaves_the_others_alone() {
        let mut names = decode(r#"["a","a"]"#);
        *names[0] = Name("changed".to_owned());
        assert_eq!(names[0].0.0, "changed");
        assert_eq!(names[1].0.0, "a");
    }

    #[test]
    fn the_last_value_is_not_kept_alive() {
        let names = decode(r#"["a"]"#);
        let weak = Arc::downgrade(&names[0].0);
        drop(names);
        assert!(weak.upgrade().is_none());
    }
}
