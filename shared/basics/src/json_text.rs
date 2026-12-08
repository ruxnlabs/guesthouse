//! JSON as text with every object's keys in order of name, whichever way serde_json was built.
//!
//! serde_json keeps an object's keys sorted, unless its `preserve_order` feature is on, and then
//! they stay in the order they were put in. A crate that turns it on (GPUI does) turns it on for every
//! crate built with it, so the same code would write other bytes in the app than in a helper built
//! on its own. Every `Value` this repo writes goes through here, sorted first, so the bytes are the
//! ones the goldens hold either way. A struct is written in the order of its fields, as before, and
//! needs nothing from here.

use serde_json::{Map, Value};
use std::any::Any;

/// A copy with the keys of every object, at any depth, in order of name.
pub fn sorted(value: &Value) -> Value {
    let mut value = value.clone();
    value.sort_all_objects();
    value
}

/// One line of JSON, as `serde_json::to_string` writes it, with the keys in order of name.
pub fn compact(value: &Value) -> String {
    sorted(value).to_string()
}

/// Pretty JSON, as `serde_json::to_string_pretty` writes it, with the keys in order of name.
pub fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(&sorted(value)).expect("a JSON value always serialises")
}

/// A `Value` or a `Map` among what a writer was given, sorted, so the writers in `json_file` and
/// `json_lines` sort what is loose and leave a struct's own order alone.
pub fn loose(fields: &dyn Any) -> Option<Value> {
    if let Some(value) = fields.downcast_ref::<Value>() {
        return Some(sorted(value));
    }
    fields.downcast_ref::<Map<String, Value>>().map(|map| sorted(&Value::Object(map.clone())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keys_put_in_out_of_order_come_out_in_order_of_name_at_any_depth() {
        let value =
            json!({"t": "scale", "n": 4, "percent": 125, "inner": {"z": [{"b": 1, "a": 2}], "a": null}});
        assert_eq!(
            compact(&value),
            r#"{"inner":{"a":null,"z":[{"a":2,"b":1}]},"n":4,"percent":125,"t":"scale"}"#
        );
        assert_eq!(pretty(&json!({"b": 1, "a": []})), "{\n  \"a\": [],\n  \"b\": 1\n}");
    }

    #[test]
    fn only_a_value_or_a_map_is_loose() {
        let mut map = Map::new();
        map.insert("b".into(), 1.into());
        map.insert("a".into(), 2.into());
        assert_eq!(loose(&map).map(|value| compact(&value)).as_deref(), Some(r#"{"a":2,"b":1}"#));
        assert!(loose(&json!({"b": 1})).is_some());
        assert!(loose(&vec![1, 2]).is_none());
        assert!(loose(&"text").is_none());
    }
}
