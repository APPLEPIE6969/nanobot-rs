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
            if let Some(minimum) = schema.get("minimum").and_then(Value::as_f64) {
                if value.as_f64().is_some_and(|v| v < minimum) {
                    errors.push(format!("{label} must be >= {}", render_number(minimum)));
                }
            }
            if let Some(maximum) = schema.get("maximum").and_then(Value::as_f64) {
                if value.as_f64().is_some_and(|v| v > maximum) {
                    errors.push(format!("{label} must be <= {}", render_number(maximum)));
                }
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

fn render_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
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
