//! JSON Schema casting and validation, ported from upstream nanobot v0.3.5.
//!
//! # Why this is ported line for line
//!
//! Models emit `"5"` for an integer parameter, `"true"` for a boolean, and a
//! float for an int. Without coercion every affected tool call fails at
//! execution time. The upstream implementation is small, well specified, and
//! has been hardened against real model behaviour, so it is reproduced here
//! closely enough that behaviour matches rather than merely resembles it.
//!
//! Source: `nanobot/agent/tools/base.py`, `Schema.validate_json_schema_value`,
//! `Tool._cast_value`, `Tool._cast_object`, `Tool.cast_params`.
//!
//! Two rules govern this file:
//!
//! 1. **No new coercions.** A cast this port invents would accept something the
//!    Python original rejects, which is worse than failing.
//! 2. **Error strings are contracts.** They surface to the model as the tool
//!    result, so wording is part of the observable behaviour.

use serde_json::{Map, Value};

/// Strings accepted as boolean true. Upstream: `frozenset(("true", "1", "yes"))`.
const BOOL_TRUE: &[&str] = &["true", "1", "yes"];
/// Strings accepted as boolean false. Upstream: `frozenset(("false", "0", "no"))`.
const BOOL_FALSE: &[&str] = &["false", "0", "no"];

/// Resolves the non-null type name from a JSON Schema `type`.
///
/// `["string", "null"]` resolves to `string`. Mirrors
/// `Schema.resolve_json_schema_type`.
pub fn resolve_json_schema_type(value_type: Option<&Value>) -> Option<String> {
    match value_type? {
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .find(|t| *t != "null")
            .map(str::to_string),
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// Joins a path segment. Mirrors `Schema.subpath`.
fn subpath(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

/// Validates `value` against a JSON Schema fragment.
///
/// Returns error messages; an empty vector means valid. Mirrors
/// `Schema.validate_json_schema_value`.
pub fn validate_json_schema_value(
    value: &Value,
    schema: &Map<String, Value>,
    path: &str,
) -> Vec<String> {
    let raw_type = schema.get("type");
    let nullable = raw_type
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(|t| t == "null"))
        || schema
            .get("nullable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let resolved = resolve_json_schema_type(raw_type);
    let label = if path.is_empty() { "parameter" } else { path };

    if nullable && value.is_null() {
        return Vec::new();
    }

    // Type checks. Booleans are rejected for numeric types in Python because
    // `bool` subclasses `int` there; JSON has no such relationship, but the
    // intent carries over: a boolean is not a number here either.
    match resolved.as_deref() {
        Some("integer") if !value.is_i64() && !value.is_u64() => {
            return vec![format!("{label} should be integer")];
        }
        Some("integer") if value.is_boolean() => {
            return vec![format!("{label} should be integer")];
        }
        Some("number") if !(value.is_number() || value.is_boolean() && false) => {
            return vec![format!("{label} should be number")];
        }
        Some("string") if !value.is_string() => {
            return vec![format!("{label} should be string")];
        }
        Some("boolean") if !value.is_boolean() => {
            return vec![format!("{label} should be boolean")];
        }
        Some("object") if !value.is_object() => {
            return vec![format!("{label} should be object")];
        }
        Some("array") if !value.is_array() => {
            return vec![format!("{label} should be array")];
        }
        _ => {}
    }

    let mut errors = Vec::new();

    if let Some(allowed) = schema.get("enum") {
        let permitted = allowed
            .as_array()
            .is_some_and(|items| items.contains(value));
        if !permitted {
            errors.push(format!(
                "{label} must be one of {}",
                render_python_list(allowed)
            ));
        }
    }

    match resolved.as_deref() {
        Some("integer") | Some("number") => {
            if let Some(minimum) = schema.get("minimum")
                && let Some(bound) = minimum.as_f64()
                && value.as_f64().is_some_and(|v| v < bound)
            {
                // The bound is rendered from the original JSON value, not from
                // the float it was compared as. Python renders the raw parsed
                // value, so an integer bound reads `1` and a float bound reads
                // `1.0`; going through `f64` would print both as `1`, and the
                // error text is a contract.
                errors.push(format!("{label} must be >= {}", render_number(minimum)));
            }
            if let Some(maximum) = schema.get("maximum")
                && let Some(bound) = maximum.as_f64()
                && value.as_f64().is_some_and(|v| v > bound)
            {
                errors.push(format!("{label} must be <= {}", render_number(maximum)));
            }
        }
        Some("string") => {
            let text = value.as_str().unwrap_or_default().chars().count();
            // Python's `len` counts code points, and Rust's `chars` does too, so
            // an emoji counts as 1 in both.
            if let Some(min_length) = schema.get("minLength").and_then(Value::as_u64) {
                if (text as u64) < min_length {
                    errors.push(format!("{label} must be at least {min_length} chars"));
                }
            }
            if let Some(max_length) = schema.get("maxLength").and_then(Value::as_u64) {
                if (text as u64) > max_length {
                    errors.push(format!("{label} must be at most {max_length} chars"));
                }
            }
        }
        Some("object") => {
            let object = value.as_object().expect("checked above");
            let properties = schema.get("properties").and_then(Value::as_object);
            if let Some(required) = schema.get("required").and_then(Value::as_array) {
                for key in required.iter().filter_map(Value::as_str) {
                    if !object.contains_key(key) {
                        errors.push(format!("missing required {}", subpath(path, key)));
                    }
                }
            }
            // Upstream defaults `additionalProperties` to True, so an unset
            // keyword permits extra keys.
            let additional = schema.get("additionalProperties");
            for (key, child) in object {
                if let Some(properties) = properties {
                    if let Some(child_schema) = properties.get(key).and_then(Value::as_object) {
                        errors.extend(validate_json_schema_value(
                            child,
                            child_schema,
                            &subpath(path, key),
                        ));
                        continue;
                    }
                }
                match additional {
                    Some(Value::Bool(false)) => {
                        errors.push(format!("unexpected parameter {}", subpath(path, key)));
                    }
                    Some(Value::Object(extra)) => {
                        errors.extend(validate_json_schema_value(
                            child,
                            extra,
                            &subpath(path, key),
                        ));
                    }
                    _ => {}
                }
            }
        }
        Some("array") => {
            let items = value.as_array().expect("checked above");
            if let Some(min_items) = schema.get("minItems").and_then(Value::as_u64) {
                if (items.len() as u64) < min_items {
                    errors.push(format!("{label} must have at least {min_items} items"));
                }
            }
            if let Some(max_items) = schema.get("maxItems").and_then(Value::as_u64) {
                if (items.len() as u64) > max_items {
                    errors.push(format!("{label} must be at most {max_items} items"));
                }
            }
            if let Some(item_schema) = schema.get("items").and_then(Value::as_object) {
                let prefix = if path.is_empty() {
                    "[{}]".to_string()
                } else {
                    format!("{path}[{{}}]")
                };
                for (index, item) in items.iter().enumerate() {
                    errors.extend(validate_json_schema_value(
                        item,
                        item_schema,
                        &prefix.replace("{}", &index.to_string()),
                    ));
                }
            }
        }
        _ => {}
    }

    errors
}

/// Renders a value the way Python's `f"{list}"` would, so error text matches.
///
/// `["a", "b"]` in Python becomes `['a', 'b']`, not `["a","b"]`. These strings are
/// fed back to the model as a tool result, so the difference is observable.
fn render_python_list(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let rendered: Vec<String> = items.iter().map(render_python_value).collect();
            format!("[{}]", rendered.join(", "))
        }
        other => render_python_value(other),
    }
}

fn render_python_value(value: &Value) -> String {
    match value {
        Value::String(s) => format!("'{s}'"),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Null => "None".to_string(),
        Value::Array(items) => {
            let rendered: Vec<String> = items.iter().map(render_python_value).collect();
            format!("[{}]", rendered.join(", "))
        }
        Value::Object(map) => {
            // Python's `str()` on a dict: `{'a': 1}`, with repr'd keys and values
            // and a comma-space separator.
            let rendered: Vec<String> = map
                .iter()
                .map(|(key, value)| {
                    format!(
                        "{}: {}",
                        render_python_value(&Value::String(key.clone())),
                        render_python_value(value)
                    )
                })
                .collect();
            format!("{{{}}}", rendered.join(", "))
        }
        other => other.to_string(),
    }
}

/// Renders a numeric bound the way Python renders the parsed JSON value.
///
/// Python keeps the distinction between an integer and a float: `str(1)` is
/// `1` and `str(1.0)` is `1.0`. Rust's `f64` does not -- `format!("{}", 1.0)`
/// is `1` -- so a float bound would lose its point and read as an integer.
///
/// `serde_json` keeps the distinction the JSON text had, and its own `Display`
/// renders a float the way Python does, so the value is rendered from the JSON
/// rather than from the float it was compared as.
fn render_number(value: &Value) -> String {
    match value {
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
}

/// Applies safe schema-driven casts to tool parameters.
///
/// Mirrors `Tool.cast_params` and `Tool._cast_object`. Coercions are deliberately
/// conservative: a string becomes a number only when it parses cleanly, and
/// anything else is passed through untouched for the validator to reject.
pub fn cast_params(params: &Value, schema: &Map<String, Value>) -> Value {
    let declared = schema
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("object");
    if declared != "object" {
        return params.clone();
    }
    cast_object(params, schema)
}

fn cast_object(value: &Value, schema: &Map<String, Value>) -> Value {
    let Some(object) = value.as_object() else {
        return value.clone();
    };
    let properties = schema.get("properties").and_then(Value::as_object);
    let additional = schema.get("additionalProperties");
    let mut casted = Map::new();
    for (key, child) in object {
        let cast = match properties
            .and_then(|p| p.get(key))
            .and_then(Value::as_object)
        {
            Some(child_schema) => cast_value(child, child_schema),
            None => match additional {
                Some(Value::Object(extra)) => cast_value(child, extra),
                // Anything else is passed through: upstream keeps unknown keys
                // rather than dropping them, and validation reports them.
                _ => child.clone(),
            },
        };
        casted.insert(key.clone(), cast);
    }
    Value::Object(casted)
}

/// Applies one cast. Mirrors `Tool._cast_value`.
fn cast_value(value: &Value, schema: &Map<String, Value>) -> Value {
    let resolved = resolve_json_schema_type(schema.get("type"));
    let Some(kind) = resolved.as_deref() else {
        return value.clone();
    };

    match kind {
        "boolean" if value.is_boolean() => return value.clone(),
        "integer" if value.is_i64() || value.is_u64() => return value.clone(),
        "string" if value.is_string() => return value.clone(),
        // Already the right primitive type for the scalar cases above; anything
        // else falls through to the coercions below.
        _ => {}
    }

    // `"5"` for an integer parameter, and the float case. Unparseable strings are
    // returned unchanged so validation reports them rather than this silently
    // swallowing them.
    if let Some(text) = value.as_str() {
        if kind == "integer" {
            if let Ok(parsed) = text.trim().parse::<i64>() {
                return Value::from(parsed);
            }
            return value.clone();
        }
        if kind == "number" {
            if let Ok(parsed) = text.trim().parse::<f64>() {
                return serde_json::Number::from_f64(parsed)
                    .map(Value::Number)
                    .unwrap_or_else(|| value.clone());
            }
            return value.clone();
        }
    }

    if kind == "string" {
        // Anything non-null becomes its string form; null stays null so a
        // nullable string is not turned into the literal "None".
        return if value.is_null() {
            value.clone()
        } else {
            Value::String(match value {
                Value::String(s) => s.clone(),
                other => render_python_value(other),
            })
        };
    }

    if kind == "boolean" {
        if let Some(text) = value.as_str() {
            let lowered = text.to_ascii_lowercase();
            if BOOL_TRUE.contains(&lowered.as_str()) {
                return Value::Bool(true);
            }
            if BOOL_FALSE.contains(&lowered.as_str()) {
                return Value::Bool(false);
            }
            return value.clone();
        }
        return value.clone();
    }

    if kind == "array" {
        if let (Some(items), Some(item_schema)) = (
            value.as_array(),
            schema.get("items").and_then(Value::as_object),
        ) {
            return Value::Array(
                items
                    .iter()
                    .map(|item| cast_value(item, item_schema))
                    .collect(),
            );
        }
        return value.clone();
    }

    if kind == "object" {
        return cast_object(value, schema);
    }

    value.clone()
}

/// Validates tool parameters against a tool's schema.
///
/// Mirrors `Tool.validate_params`. `Err` means the schema itself is unusable,
/// which is a programming error rather than a model error.
pub fn validate_params(params: &Value, schema: &Map<String, Value>) -> Result<Vec<String>, String> {
    let Some(object) = params.as_object() else {
        return Ok(vec![format!(
            "parameters must be an object, got {}",
            python_type_name(params)
        )]);
    };
    let declared = schema
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("object");
    if declared != "object" {
        return Err(format!("Schema must be object type, got '{declared}'"));
    }
    let mut with_type = schema.clone();
    with_type.insert("type".to_string(), Value::String("object".into()));
    let _ = object;
    Ok(validate_json_schema_value(params, &with_type, ""))
}

/// Python's `type(x).__name__`, for an error message that matches.
fn python_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "int"
            } else {
                "float"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn schema(json: serde_json::Value) -> Map<String, Value> {
        json.as_object().expect("an object").clone()
    }

    #[test]
    fn a_type_that_is_neither_a_string_nor_an_array_resolves_to_nothing() {
        // An unresolvable type means no type check at all, rather than a wrong
        // one.
        assert_eq!(resolve_json_schema_type(Some(&json!(7))), None);
        assert_eq!(resolve_json_schema_type(None), None);
    }

    #[test]
    fn a_boolean_is_not_an_integer() {
        // Booleans are rejected for numeric types because `bool` subclasses
        // `int` in Python. JSON has no such relationship, but the intent
        // carries over: a boolean is not a number here either.
        let errors =
            validate_json_schema_value(&json!(true), &schema(json!({"type": "integer"})), "");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("should be integer"), "{errors:?}");
    }

    #[test]
    fn a_non_number_is_not_a_number() {
        let errors =
            validate_json_schema_value(&json!("x"), &schema(json!({"type": "number"})), "");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("should be number"), "{errors:?}");
    }

    #[test]
    fn a_non_boolean_is_not_a_boolean() {
        let errors = validate_json_schema_value(&json!(1), &schema(json!({"type": "boolean"})), "");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("should be boolean"), "{errors:?}");
    }

    #[test]
    fn a_non_array_is_not_an_array() {
        let errors = validate_json_schema_value(&json!("x"), &schema(json!({"type": "array"})), "");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("should be array"), "{errors:?}");
    }

    #[test]
    fn an_unexpected_parameter_is_reported_when_additional_properties_is_false() {
        let errors = validate_json_schema_value(
            &json!({ "known": 1, "surprise": 2 }),
            &schema(json!({
                "type": "object",
                "properties": { "known": { "type": "integer" } },
                "additionalProperties": false
            })),
            "",
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("unexpected parameter"), "{errors:?}");
        assert!(errors[0].contains("surprise"), "{errors:?}");
    }

    #[test]
    fn an_extra_parameter_is_validated_against_the_additional_properties_schema() {
        let errors = validate_json_schema_value(
            &json!({ "extra": "not a number" }),
            &schema(json!({
                "type": "object",
                "additionalProperties": { "type": "number" }
            })),
            "",
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("should be number"), "{errors:?}");
    }

    #[test]
    fn an_extra_parameter_is_allowed_when_additional_properties_is_unset() {
        let errors = validate_json_schema_value(
            &json!({ "anything": 1 }),
            &schema(json!({ "type": "object" })),
            "",
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn an_array_shorter_than_min_items_is_reported() {
        let errors = validate_json_schema_value(
            &json!([1]),
            &schema(json!({ "type": "array", "minItems": 2 })),
            "",
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("at least 2 items"), "{errors:?}");
    }

    #[test]
    fn an_array_longer_than_max_items_is_reported() {
        let errors = validate_json_schema_value(
            &json!([1, 2, 3]),
            &schema(json!({ "type": "array", "maxItems": 2 })),
            "",
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("at most 2 items"), "{errors:?}");
    }

    #[test]
    fn an_item_error_names_the_index() {
        // The model has to know which element to fix.
        let errors = validate_json_schema_value(
            &json!([1, "two"]),
            &schema(json!({ "type": "array", "items": { "type": "integer" } })),
            "",
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("[1]"), "{errors:?}");
    }

    #[test]
    fn an_item_error_under_a_path_names_both() {
        let errors = validate_json_schema_value(
            &json!({ "list": [1, "two"] }),
            &schema(json!({
                "type": "object",
                "properties": {
                    "list": { "type": "array", "items": { "type": "integer" } }
                }
            })),
            "",
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("list[1]"), "{errors:?}");
    }

    #[test]
    fn a_list_is_rendered_the_way_python_renders_it() {
        // These strings are fed back to the model as a tool result, so the
        // difference between `['a', 'b']` and `["a","b"]` is observable.
        let rendered = render_python_value(&json!(["a", "b"]));
        assert_eq!(rendered, "['a', 'b']");
    }

    #[test]
    fn a_nested_list_is_rendered_the_same_way() {
        let rendered = render_python_value(&json!([[1, 2], [3]]));
        assert_eq!(rendered, "[[1, 2], [3]]");
    }

    #[test]
    fn a_number_keeps_the_form_python_gives_it() {
        // Python renders 1.0 as `1.0` and 1 as `1`, and a float that is whole
        // keeps its point. Rust's `f64` does not -- `format!("{}", 1.0)` is
        // `1` -- so the bound is rendered from the JSON value, which keeps the
        // distinction.
        assert_eq!(render_number(&json!(1.0)), "1.0");
        assert_eq!(render_number(&json!(1.5)), "1.5");
        assert_eq!(render_number(&json!(1)), "1");
    }

    #[test]
    fn a_float_bound_reads_as_a_float_in_the_error() {
        // The error text is a contract: it is fed back to the model, and
        // upstream renders the raw parsed value.
        let errors = validate_json_schema_value(
            &json!(0.5),
            &schema(json!({ "type": "number", "minimum": 1.0 })),
            "",
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains(">= 1.0"), "{errors:?}");

        let errors = validate_json_schema_value(
            &json!(0.5),
            &schema(json!({ "type": "number", "minimum": 1 })),
            "",
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains(">= 1"), "{errors:?}");
    }

    #[test]
    fn casting_leaves_a_value_that_already_fits_alone() {
        let params = json!({ "path": "a.txt", "count": 3 });
        let cast = cast_params(
            &params,
            &schema(json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "count": { "type": "integer" }
                }
            })),
        );
        assert_eq!(cast, params);
    }

    #[test]
    fn casting_coerces_a_numeric_string_to_an_integer() {
        // Models emit `"5"` for an integer. Without this every such call fails.
        let cast = cast_params(
            &json!({ "count": "5" }),
            &schema(json!({
                "type": "object",
                "properties": { "count": { "type": "integer" } }
            })),
        );
        assert_eq!(cast["count"], json!(5));
    }

    #[test]
    fn casting_coerces_a_string_to_a_boolean() {
        for (text, want) in [
            ("true", true),
            ("1", true),
            ("yes", true),
            ("false", false),
            ("0", false),
        ] {
            let cast = cast_params(
                &json!({ "flag": text }),
                &schema(json!({
                    "type": "object",
                    "properties": { "flag": { "type": "boolean" } }
                })),
            );
            assert_eq!(cast["flag"], json!(want), "input {text:?}");
        }
    }

    #[test]
    fn casting_coerces_a_numeric_string_to_a_number() {
        let cast = cast_params(
            &json!({ "ratio": "1.5" }),
            &schema(json!({
                "type": "object",
                "properties": { "ratio": { "type": "number" } }
            })),
        );
        assert_eq!(cast["ratio"], json!(1.5));
    }

    #[test]
    fn casting_recurses_into_nested_objects() {
        let cast = cast_params(
            &json!({ "outer": { "count": "7" } }),
            &schema(json!({
                "type": "object",
                "properties": {
                    "outer": {
                        "type": "object",
                        "properties": { "count": { "type": "integer" } }
                    }
                }
            })),
        );
        assert_eq!(cast["outer"]["count"], json!(7));
    }

    #[test]
    fn casting_recurses_into_array_items() {
        let cast = cast_params(
            &json!({ "items": ["1", "2"] }),
            &schema(json!({
                "type": "object",
                "properties": {
                    "items": { "type": "array", "items": { "type": "integer" } }
                }
            })),
        );
        assert_eq!(cast["items"], json!([1, 2]));
    }

    #[test]
    fn casting_leaves_a_value_that_cannot_be_coerced_alone() {
        // The validator reports the mismatch; the caster must not invent a value.
        let params = json!({ "count": "not a number" });
        let cast = cast_params(
            &params,
            &schema(json!({
                "type": "object",
                "properties": { "count": { "type": "integer" } }
            })),
        );
        assert_eq!(cast, params);
    }

    #[test]
    fn validating_reports_the_python_type_of_a_value() {
        // The type names in the error text are Python's, because the model has
        // seen Python's.
        assert_eq!(python_type_name(&json!(1)), "int");
        assert_eq!(python_type_name(&json!(1.5)), "float");
        assert_eq!(python_type_name(&json!("x")), "str");
        assert_eq!(python_type_name(&json!(true)), "bool");
        assert_eq!(python_type_name(&json!(null)), "NoneType");
        assert_eq!(python_type_name(&json!([])), "list");
        assert_eq!(python_type_name(&json!({})), "dict");
    }

    #[test]
    fn validating_returns_the_error_messages() {
        // A validation failure is `Ok` carrying the messages, not `Err`: the
        // errors are fed back to the model so it can correct the call. `Err` is
        // reserved for the tool's own schema being wrong.
        let errors = validate_params(
            &json!({ "count": "x" }),
            &schema(json!({
                "type": "object",
                "properties": { "count": { "type": "integer" } },
                "required": ["count"]
            })),
        )
        .expect("validation errors are not a failure");
        assert!(!errors.is_empty(), "an invalid value was accepted");
    }

    #[test]
    fn validating_a_non_object_reports_the_python_type() {
        let errors = validate_params(
            &json!("not an object"),
            &schema(json!({ "type": "object" })),
        )
        .expect("validation errors are not a failure");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("str"), "{errors:?}");
    }

    #[test]
    fn a_schema_that_is_not_an_object_type_is_a_programming_error() {
        // This one is an `Err`: the tool's own schema is wrong, which is a bug
        // in the tool rather than a mistake the model can fix.
        let err = validate_params(&json!({}), &schema(json!({ "type": "string" })))
            .expect_err("must fail");
        assert!(err.contains("must be object type"), "{err}");
    }
}
