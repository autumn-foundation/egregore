//! Compares an answer of the new store with one of `eg`.

use std::collections::BTreeSet;

use aletheia_egregore::engine::extract::find;
use aletheia_egregore::engine::store::Store;
use serde_json::Value;

/// Fails with each place where the two differ.
pub fn assert_same(asked: &str, new: &Value, old: &Value) {
    let mut wrong = Vec::new();
    differences("", new, old, &mut wrong);
    assert!(wrong.is_empty(), "{asked}:\n{}", wrong.join("\n"));
}

/// Puts the IDs of the store in place of record IDs.
pub fn translate(store: &Store, answer: &mut Value) {
    match answer {
        Value::String(text) => {
            if text.contains(":v")
                && let Some(node) = find(store, text).unwrap()
            {
                *text = format!("{}:{}", node.label.name(), node.key);
            }
        }
        Value::Array(rows) => rows.iter_mut().for_each(|row| translate(store, row)),
        Value::Object(row) => row.values_mut().for_each(|value| translate(store, value)),
        _ => {}
    }
}

fn differences(at: &str, new: &Value, old: &Value, wrong: &mut Vec<String>) {
    match (new, old) {
        (Value::Object(new), Value::Object(old)) => {
            let names: BTreeSet<&String> = new.keys().chain(old.keys()).collect();
            for name in names {
                let part = |of: &serde_json::Map<String, Value>| of.get(name).cloned();
                let [new, old] = [new, old].map(|of| part(of).unwrap_or_default());
                differences(&format!("{at}/{name}"), &new, &old, wrong);
            }
        }
        (Value::Array(new), Value::Array(old)) if new.len() == old.len() => {
            for (index, (new, old)) in new.iter().zip(old).enumerate() {
                differences(&format!("{at}/{index}"), new, old, wrong);
            }
        }
        _ if new != old => wrong.push(format!("{at}\n  new {new}\n  old {old}")),
        _ => {}
    }
}
