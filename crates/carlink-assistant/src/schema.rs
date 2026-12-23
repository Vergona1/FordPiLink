//! Argument validation for tool calls.
//!
//! The model's arguments are untrusted input. Tool schemas are JSON Schema
//! objects; this validator implements the subset the tools use: `type`
//! (object, array, string, number, integer, boolean), `properties`,
//! `required`, `additionalProperties: false`, `items`, `enum`, `minimum`,
//! `maximum`, `maxLength` and `minLength`. Anything outside that subset in a
//! schema is ignored, so a schema can only be stricter than the code, never
//! looser than the check it names.

use serde_json::Value;

/// Validates `value` against `schema`. The error text names the offending path
/// and is short enough to speak or to return to the model.
pub fn validate(schema: &Value, value: &Value) -> Result<(), String> {
    check(schema, value, "arguments")
}

fn check(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    let Some(obj) = schema.as_object() else {
        return Ok(());
    };
    if let Some(ty) = obj.get("type").and_then(Value::as_str)
        && !type_matches(ty, value)
    {
        return Err(format!("{path} must be {}", article(ty)));
    }
    if let Some(options) = obj.get("enum").and_then(Value::as_array)
        && !options.iter().any(|o| o == value)
    {
        return Err(format!("{path} must be one of the listed values"));
    }
    if let Some(n) = value.as_f64() {
        if let Some(min) = obj.get("minimum").and_then(Value::as_f64)
            && n < min
        {
            return Err(format!("{path} must be at least {min}"));
        }
        if let Some(max) = obj.get("maximum").and_then(Value::as_f64)
            && n > max
        {
            return Err(format!("{path} must be at most {max}"));
        }
    }
    if let Some(s) = value.as_str() {
        let len = s.chars().count();
        if let Some(max) = obj.get("maxLength").and_then(Value::as_u64)
            && len as u64 > max
        {
            return Err(format!("{path} is longer than {max} characters"));
        }
        if let Some(min) = obj.get("minLength").and_then(Value::as_u64)
            && (len as u64) < min
        {
            return Err(format!("{path} is shorter than {min} characters"));
        }
    }
    if let Some(map) = value.as_object() {
        let props = obj.get("properties").and_then(Value::as_object);
        if let Some(required) = obj.get("required").and_then(Value::as_array) {
            for name in required.iter().filter_map(Value::as_str) {
                if !map.contains_key(name) {
                    return Err(format!("{path}.{name} is required"));
                }
            }
        }
        for (key, item) in map {
            match props.and_then(|p| p.get(key)) {
                Some(sub) => check(sub, item, &format!("{path}.{key}"))?,
                None => {
                    if obj.get("additionalProperties") == Some(&Value::Bool(false)) {
                        return Err(format!("{path}.{key} is not an allowed argument"));
                    }
                }
            }
        }
    }
    if let (Some(items), Some(arr)) = (obj.get("items"), value.as_array()) {
        for (i, item) in arr.iter().enumerate() {
            check(items, item, &format!("{path}[{i}]"))?;
        }
    }
    Ok(())
}

fn type_matches(ty: &str, value: &Value) -> bool {
    match ty {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "number" => value.is_number(),
        "integer" => {
            value.is_i64()
                || value.is_u64()
                || value
                    .as_f64()
                    .is_some_and(|f| f.fract() == 0.0 && f.is_finite())
        }
        "null" => value.is_null(),
        _ => true,
    }
}

fn article(ty: &str) -> &'static str {
    match ty {
        "object" => "an object",
        "array" => "a list",
        "string" => "text",
        "boolean" => "true or false",
        "number" => "a number",
        "integer" => "a whole number",
        _ => "a valid value",
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "maxLength": 5},
                "lat": {"type": "number", "minimum": -90, "maximum": 90},
                "limit": {"type": "integer", "minimum": 1, "maximum": 5},
                "app": {"type": "string", "enum": ["waze", "google_maps"]},
                "ids": {"type": "array", "items": {"type": "string"}}
            },
            "required": ["query"],
            "additionalProperties": false
        })
    }

    #[test]
    fn accepts_valid_arguments() {
        let v = json!({"query": "tacos", "lat": 30.2, "limit": 3, "app": "waze", "ids": ["a"]});
        // "tacos" is 5 characters: exactly at the limit.
        assert!(validate(&schema(), &v).is_ok());
    }

    #[test]
    fn rejects_missing_required() {
        let err = validate(&schema(), &json!({})).unwrap_err();
        assert!(err.contains("query is required"), "{err}");
    }

    #[test]
    fn rejects_unknown_keys() {
        let err = validate(&schema(), &json!({"query": "a", "rm": true})).unwrap_err();
        assert!(err.contains("not an allowed argument"), "{err}");
    }

    #[test]
    fn rejects_wrong_types_and_ranges() {
        assert!(validate(&schema(), &json!({"query": 5})).is_err());
        assert!(validate(&schema(), &json!({"query": "a", "lat": 91})).is_err());
        assert!(validate(&schema(), &json!({"query": "a", "limit": 2.5})).is_err());
        assert!(validate(&schema(), &json!({"query": "a", "limit": 9})).is_err());
        assert!(validate(&schema(), &json!({"query": "toolong"})).is_err());
        assert!(validate(&schema(), &json!({"query": "a", "app": "tetris"})).is_err());
        assert!(validate(&schema(), &json!({"query": "a", "ids": [1]})).is_err());
    }

    #[test]
    fn whole_floats_count_as_integers() {
        assert!(validate(&schema(), &json!({"query": "a", "limit": 3.0})).is_ok());
    }

    #[test]
    fn non_object_arguments_are_refused() {
        assert!(validate(&schema(), &json!("text")).is_err());
    }
}
