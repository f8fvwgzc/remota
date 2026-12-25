//! Strict readers for JSON request bodies: booleans are never numbers, and an optional field that
//! is present with the wrong type is an error, not `None`.

use serde_json::{Map, Value};

use crate::{PlatformError, Result};

pub type Object = Map<String, Value>;

pub fn decode(data: &[u8]) -> Result<Object> {
    match serde_json::from_slice(data) {
        Ok(Value::Object(object)) => Ok(object),
        _ => Err(PlatformError::new("Invalid JSON object.", 400)),
    }
}

pub fn bool(object: &Object, key: &str) -> Option<bool> {
    object.get(key)?.as_bool()
}

/// Accepts integers and floats with no fractional part (`30` and `30.0`).
pub fn int(object: &Object, key: &str) -> Option<i64> {
    let number = object.get(key)?.as_number()?;
    if let Some(value) = number.as_i64() {
        return Some(value);
    }
    let value = number.as_f64()?;
    // 2^63 itself is not representable as i64, so the upper bound is exclusive.
    let in_range = value >= i64::MIN as f64 && value < i64::MAX as f64;
    (in_range && value.fract() == 0.0).then_some(value as i64)
}

pub fn double(object: &Object, key: &str) -> Option<f64> {
    object.get(key)?.as_number()?.as_f64()
}

pub fn string<'a>(object: &'a Object, key: &str) -> Option<&'a str> {
    object.get(key)?.as_str()
}

fn optional<T>(
    object: &Object,
    key: &str,
    read: impl Fn(&Object, &str) -> Option<T>,
) -> Result<Option<T>> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => read(object, key)
            .map(Some)
            .ok_or_else(|| PlatformError::new(format!("Invalid {key}."), 400)),
    }
}

pub fn opt_bool(object: &Object, key: &str) -> Result<Option<bool>> {
    optional(object, key, bool)
}

pub fn opt_int(object: &Object, key: &str) -> Result<Option<i64>> {
    optional(object, key, int)
}

pub fn opt_double(object: &Object, key: &str) -> Result<Option<f64>> {
    optional(object, key, |o, k| double(o, k).filter(|v| v.is_finite()))
}

pub fn opt_string(object: &Object, key: &str) -> Result<Option<String>> {
    optional(object, key, |o, k| string(o, k).map(str::to_owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(text: &str) -> Object {
        decode(text.as_bytes()).unwrap()
    }

    #[test]
    fn numbers_and_booleans_do_not_mix() {
        let o = object(r#"{"a":true,"b":1,"c":30.0,"d":30.5,"e":"1","n":null}"#);
        assert_eq!(
            (bool(&o, "a"), int(&o, "a"), double(&o, "a")),
            (Some(true), None, None)
        );
        assert_eq!((bool(&o, "b"), int(&o, "b")), (None, Some(1)));
        assert_eq!(
            (int(&o, "c"), int(&o, "d"), double(&o, "d")),
            (Some(30), None, Some(30.5))
        );
        assert_eq!(int(&o, "e"), None);
    }

    #[test]
    fn optional_fields_reject_wrong_types_but_accept_null() {
        let o = object(r#"{"fps":"60","n":null}"#);
        assert_eq!(opt_int(&o, "fps").unwrap_err().message, "Invalid fps.");
        assert_eq!(opt_int(&o, "n").unwrap(), None);
        assert_eq!(opt_int(&o, "missing").unwrap(), None);
    }

    #[test]
    fn integers_outside_i64_are_refused() {
        let o = object(r#"{"big":9223372036854775808,"huge":1e30}"#);
        assert_eq!((int(&o, "big"), int(&o, "huge")), (None, None));
    }

    #[test]
    fn only_objects_decode() {
        for bad in ["[]", "1", "", "{"] {
            assert_eq!(decode(bad.as_bytes()).unwrap_err().status, 400);
        }
    }
}
