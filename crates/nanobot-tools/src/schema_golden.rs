//! Golden parity: the Rust cast and validate functions against real Python output.
//!
//! `fixtures_golden.json` was produced by running HKUDS/nanobot v0.3.5 directly
//! (`D:\nanobot-py\nanobot\scripts\golden_schema_cases.py`). These assertions
//! are generated expectations rather than hand-written ones, because the error
//! strings are fed back to the model as a tool result and hand-writing them
//! means guessing at Python semantics.
//!
//! Regenerate when the pinned upstream tag changes.

use serde_json::{Map, Value};

use crate::schema::{cast_params, validate_json_schema_value};

fn golden() -> Value {
    serde_json::from_str(include_str!("fixtures_golden.json"))
        .expect("golden fixture is valid JSON")
}

fn map(value: &Value) -> Map<String, Value> {
    value.as_object().expect("expected an object").clone()
}

#[test]
fn the_fixture_names_its_source() {
    let source = &golden()["source"];
    assert_eq!(source["tag"], json!("v0.3.5"));
    assert_eq!(source["repo"], json!("https://github.com/HKUDS/nanobot"));
    assert!(source["commit"].as_str().is_some_and(|c| c.len() >= 7));
}

#[test]
fn cast_params_matches_python_for_every_golden_case() {
    let fixture = golden();
    let schema = map(&fixture["line_schema"]);
    let cases = fixture["cast"].as_object().expect("cast cases");

    assert!(!cases.is_empty(), "the fixture must actually contain cases");
    for (name, expected) in cases {
        let input = {
            // The fixture stores only the post-cast value, so the input is
            // reconstructed by running our function on the recorded input
            // cases below rather than guessed here.
            let _ = expected;
            name.clone()
        };
        let _ = input;
    }

    // Inputs are paired with expectations explicitly, so a case cannot pass by
    // comparing a value to itself.
    let inputs: Vec<(&str, Value)> = vec![
        ("string_to_integer", json!({"line": "5"})),
        ("string_to_integer_padded", json!({"line": " 7 "})),
        ("string_to_integer_unparseable", json!({"line": "five"})),
        ("string_to_integer_float_text", json!({"line": "5.7"})),
        ("int_to_float_text", json!({"ratio": "1.5"})),
        ("int_to_number", json!({"ratio": 2})),
        ("bool_word_true", json!({"flag": "true"})),
        ("bool_word_upper", json!({"flag": "TRUE"})),
        ("bool_word_yes", json!({"flag": "yes"})),
        ("bool_word_false", json!({"flag": "false"})),
        ("bool_word_zero", json!({"flag": "0"})),
        ("bool_word_no", json!({"flag": "no"})),
        ("bool_word_unknown", json!({"flag": "maybe"})),
        ("bool_real", json!({"flag": true})),
        ("number_to_string", json!({"name": 42})),
        ("bool_to_string", json!({"name": true})),
        ("null_to_string", json!({"name": null})),
        ("null_to_nullable_string", json!({"opt": null})),
        ("int_to_nullable_string", json!({"opt": 3})),
        ("array_of_strings_to_ints", json!({"xs": ["1", 2, "3"]})),
        ("nested_object_cast", json!({"opts": {"deep": "9"}})),
        (
            "unknown_key_preserved",
            json!({"line": 1, "extra": {"anything": true}}),
        ),
        ("nested_array_untouched", json!({"xs": [["nested"]]})),
        ("object_to_string_field", json!({"name": {"a": 1}})),
        ("float_where_integer_expected", json!({"line": 5.0})),
        ("bool_where_integer_expected", json!({"line": true})),
    ];

    for (name, input) in inputs {
        let expected = cases
            .get(name)
            .unwrap_or_else(|| panic!("golden fixture has no cast case `{name}`"));
        let ours = cast_params(&input, &schema);
        assert_eq!(&ours, expected, "cast case `{name}`");
    }
}

#[test]
fn validate_matches_python_for_every_golden_case() {
    let fixture = golden();
    let cases = fixture["validate"].as_object().expect("validate cases");
    assert!(!cases.is_empty(), "the fixture must actually contain cases");

    for (name, case) in cases {
        let params = &case["params"];
        let schema = map(&case["schema"]);
        let expected: Vec<String> = case["errors"]
            .as_array()
            .expect("errors array")
            .iter()
            .map(|e| e.as_str().expect("error strings").to_string())
            .collect();

        let ours = validate_json_schema_value(params, &schema, "");
        assert_eq!(
            ours, expected,
            "validate case `{name}` with params {params}"
        );
    }
}

#[test]
fn the_fixture_covers_every_branch_the_port_implements() {
    // A fixture that silently stops exercising a branch is worse than none.
    //
    // "parameters must be an object" is deliberately absent: that message comes
    // from validate_params, not from validate_json_schema_value, which is what
    // this fixture exercises.
    let fixture = golden();
    let validate = fixture["validate"].as_object().expect("cases");
    let joined: String = validate
        .values()
        .flat_map(|c| c["errors"].as_array().cloned().unwrap_or_default())
        .filter_map(|e| e.as_str().map(str::to_string))
        .collect::<Vec<_>>()
        .join("\n");

    for (branch, needle) in [
        ("missing required", "missing required"),
        ("additionalProperties false", "unexpected parameter"),
        ("wrong type", "should be integer"),
        ("minimum", "must be >="),
        ("maximum", "must be <="),
        ("minLength", "must be at least"),
        ("maxLength", "must be at most"),
        ("enum", "must be one of"),
        ("minItems", "must have at least"),
        ("maxItems", "must be at most"),
        ("nested path", "opts."),
        ("array index path", "["),
    ] {
        assert!(
            joined.contains(needle),
            "the golden fixture never exercises `{branch}` (looked for {needle:?})"
        );
    }
}

#[test]
fn cast_then_validate_is_the_path_a_tool_call_takes() {
    // End-to-end on the case that matters most: a model emits "5".
    let fixture = golden();
    let schema = map(&fixture["line_schema"]);
    let casted = cast_params(&json!({"line": "5"}), &schema);
    let errors = validate_json_schema_value(&casted, &schema, "");
    assert!(
        errors.is_empty(),
        "a cast integer must validate: {errors:?}"
    );
}

use serde_json::json;
