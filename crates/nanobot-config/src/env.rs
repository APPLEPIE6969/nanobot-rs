//! Environment-variable references inside config values.
//!
//! A config file that hard-codes an API key is a config file that leaks. Upstream
//! supports `${VAR}` and `{{VAR}}` placeholders resolved at load; this module
//! ports that behaviour so a credential can live in the environment instead of
//! on disk.
//!
//! Supported forms:
//!
//! | Form | Behaviour when unset |
//! |---|---|
//! | `${VAR}` | Left literal, so the field's own validator reports it |
//! | `{{VAR}}` | Left literal |
//! | `${VAR:-fallback}` | `fallback` is used, including when `VAR` is empty |
//! | any other text | Passed through untouched |
//!
//! Expansion is pass-bounded rather than recursive so a self-referential
//! variable (`A=${B}`, `B=${A}`) is reported instead of spinning.

use serde_json::Value;

use crate::ConfigError;

/// Maximum number of substitution rounds.
///
/// Real reference chains are two deep at most; anything longer is a cycle.
const MAX_PASSES: usize = 8;

/// Resolves references in raw JSON text before it is parsed.
///
/// Doing this before parsing rather than after means a reference is never
/// validated as literal text, and unknown fields — preserved verbatim for
/// channels and MCP servers — get the same treatment as typed ones.
///
/// # Errors
///
/// Returns [`ConfigError::Invalid`] when the text still changes after
/// [`MAX_PASSES`] rounds, which can only happen for a reference cycle.
pub fn resolve_in_text(text: &str) -> Result<String, ConfigError> {
    let mut current = text.to_string();
    for _ in 0..MAX_PASSES {
        let (next, changed) = expand(&current);
        if !changed {
            return Ok(next);
        }
        current = next;
    }
    Err(ConfigError::Invalid(
        "config contains a cyclic environment reference (e.g. A=${B}, B=${A})".to_string(),
    ))
}

/// Resolves references throughout an already-parsed config tree, in place.
///
/// Used when a [`Config`] was built programmatically rather than read from a
/// file, and by tests.
pub fn resolve_in_tree(value: &mut Value) -> Result<(), ConfigError> {
    for _ in 0..MAX_PASSES {
        let mut changed = false;
        expand_once(value, &mut changed);
        if !changed {
            return Ok(());
        }
    }
    Err(ConfigError::Invalid(
        "config contains a cyclic environment reference (e.g. A=${B}, B=${A})".to_string(),
    ))
}

fn expand_once(value: &mut Value, changed: &mut bool) {
    match value {
        Value::String(text) => {
            let (next, dirty) = expand(text);
            if dirty {
                *text = next;
                *changed = true;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| expand_once(v, changed)),
        Value::Object(map) => map.values_mut().for_each(|v| expand_once(v, changed)),
        _ => {}
    }
}

/// Expands every reference in `text`.
///
/// The boolean reports whether a reference was **actually substituted**. A
/// reference to an unset variable with no default is rewritten to itself, which
/// is not a substitution: treating it as one would make every unset variable look
/// like an infinite loop and produce a misleading "cyclic reference" error.
fn expand(text: &str) -> (String, bool) {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut substituted = false;
    let mut i = 0;

    while i < chars.len() {
        let is_braced = chars[i] == '$' && chars.get(i + 1) == Some(&'{');
        let is_double_brace = chars[i] == '{' && chars.get(i + 1) == Some(&'{');

        if is_braced || is_double_brace {
            if let Some(end) = find_close(&chars, i + 2, '}') {
                let body: String = chars[i + 2..end].iter().collect();
                let (value, did_substitute) = expand_one(&body);
                substituted |= did_substitute;
                out.push_str(&value);
                // `${...}` consumes one closing brace; `{{...}}` consumes both.
                i = end + if is_braced { 1 } else { 2 };
                continue;
            }
        }

        out.push(chars[i]);
        i += 1;
    }

    (out, substituted)
}

/// Resolves one reference body, honouring a `:-default` suffix.
///
/// Returns the replacement and whether anything was really substituted. An unset
/// variable with no default yields the original literal and `false`, so the
/// reference survives to the field validator, which reports it by name.
fn expand_one(body: &str) -> (String, bool) {
    let (name, fallback) = match body.split_once(":-") {
        Some((n, f)) => (n.trim(), Some(f.trim())),
        None => (body.trim(), None),
    };

    if let Ok(value) = std::env::var(name) {
        if !value.is_empty() {
            return (value, true);
        }
    }
    if let Some(fallback) = fallback {
        return (fallback.to_string(), true);
    }
    (format!("${{{body}}}"), false)
}

/// Index of the brace closing the group that opens before `start`.
fn find_close(chars: &[char], start: usize, close: char) -> Option<usize> {
    let mut depth = 1usize;
    let mut i = start;
    while i < chars.len() {
        match chars[i] {
            '{' => depth += 1,
            c if c == close => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// Env vars are process-wide, so tests that mutate them must not run
    /// concurrently or they will see each other's values.
    fn env_lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Sets several variables for the duration of `f`, then restores them.
    ///
    /// Takes all the variables at once on purpose. `std::sync::Mutex` is not
    /// reentrant, so a helper that took one variable and allowed nesting would
    /// self-deadlock on the second acquisition.
    fn with_vars(vars: &[(&str, Option<&str>)], f: impl FnOnce()) {
        let _guard = env_lock();
        let previous: Vec<(String, Option<String>)> = vars
            .iter()
            .map(|(name, _)| ((*name).to_string(), std::env::var(name).ok()))
            .collect();

        // SAFETY: the mutex above guarantees no other test in this module is
        // reading or writing process environment at the same time.
        unsafe {
            for (name, value) in vars {
                match value {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
        }

        f();

        unsafe {
            for (name, value) in &previous {
                match value {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    /// Sets one variable for the duration of `f`.
    fn with_var(name: &str, value: Option<&str>, f: impl FnOnce()) {
        with_vars(&[(name, value)], f);
    }

    #[test]
    fn expands_braced_reference() {
        with_var("NANOBOT_TEST_A", Some("secret-value"), || {
            let (out, changed) = expand("${NANOBOT_TEST_A}");
            assert_eq!(out, "secret-value");
            assert!(changed);
        });
    }

    #[test]
    fn expands_double_brace_reference() {
        with_var("NANOBOT_TEST_B", Some("v2"), || {
            assert_eq!(expand("{{NANOBOT_TEST_B}}").0, "v2");
        });
    }

    #[test]
    fn expands_reference_embedded_in_a_string() {
        with_var("NANOBOT_TEST_C", Some("key123"), || {
            assert_eq!(expand("Bearer ${NANOBOT_TEST_C}").0, "Bearer key123");
        });
    }

    #[test]
    fn unset_reference_is_left_literal_and_is_not_a_substitution() {
        with_var("NANOBOT_TEST_D", None, || {
            let (out, substituted) = expand("${NANOBOT_TEST_D}");
            assert_eq!(
                out, "${NANOBOT_TEST_D}",
                "must not silently become an empty key"
            );
            assert!(
                !substituted,
                "an unset variable must not count as a change, or it looks like a cycle"
            );
        });
    }

    #[test]
    fn unresolved_reference_is_not_treated_as_a_credential() {
        // The user-facing symptom this guards: an unset ${VAR} used to be sent to the
        // provider as a literal bearer token, producing an opaque 401.
        with_var("NANOBOT_TEST_UNSET_KEY", None, || {
            let text = r#"{"providers":{"openai":{"apiKey":"${NANOBOT_TEST_UNSET_KEY}"}}}"#;
            let resolved = resolve_in_text(text).unwrap();
            let cfg: crate::schema::Config = serde_json::from_str(&resolved).unwrap();
            let openai = cfg.builtin_provider("openai").unwrap();
            assert!(
                !openai.has_api_key(),
                "an unresolved reference must not count as a key"
            );
            assert_eq!(
                openai.unresolved_key_reference(),
                Some("${NANOBOT_TEST_UNSET_KEY}"),
                "the variable should be nameable so the CLI can point at it"
            );
        });
    }

    #[test]
    fn resolved_reference_is_treated_as_a_credential() {
        with_var("NANOBOT_TEST_SET_KEY", Some("sk-real"), || {
            let text = r#"{"providers":{"openai":{"apiKey":"${NANOBOT_TEST_SET_KEY}"}}}"#;
            let cfg: crate::schema::Config =
                serde_json::from_str(&resolve_in_text(text).unwrap()).unwrap();
            let openai = cfg.builtin_provider("openai").unwrap();
            assert!(openai.has_api_key());
            assert_eq!(openai.unresolved_key_reference(), None);
        });
    }

    #[test]
    fn unterminated_reference_is_not_a_credential_either() {
        // A typo such as "${VAR" with no closing brace passes through expansion
        // untouched. It must still be refused as a credential rather than sent to
        // the provider as a bearer token.
        with_var("NANOBOT_TEST_TRUNC", None, || {
            let text = r#"{"providers":{"openai":{"apiKey":"${NANOBOT_TEST_TRUNC"}}}"#;
            let cfg: crate::schema::Config =
                serde_json::from_str(&resolve_in_text(text).unwrap()).unwrap();
            let openai = cfg.builtin_provider("openai").unwrap();
            assert!(!openai.has_api_key(), "a truncated reference is not a key");
        });
    }

    #[test]
    fn a_real_key_never_starts_with_a_brace() {
        // Guards against the check becoming so loose it rejects legitimate keys.
        for key in ["sk-ant-123", "sk-or-v1-abc", "gsk_xyz", "abc.def"] {
            let cfg = crate::schema::ProviderConfig {
                api_key: Some(key.into()),
                ..Default::default()
            };
            assert!(cfg.has_api_key(), "{key} should be accepted");
        }
    }

    #[test]
    fn unset_reference_does_not_report_a_cycle() {
        // The user-facing symptom this guards: an unset var used to produce
        // "config contains a cyclic environment reference".
        with_var("NANOBOT_TEST_UNSET", None, || {
            let text = r#"{"apiKey":"${NANOBOT_TEST_UNSET}"}"#;
            let resolved = resolve_in_text(text).expect("an unset var is not a cycle");
            assert!(
                resolved.contains("NANOBOT_TEST_UNSET"),
                "the reference should survive: {resolved}"
            );
        });
    }

    #[test]
    fn default_is_used_when_unset() {
        with_var("NANOBOT_TEST_E", None, || {
            assert_eq!(expand("${NANOBOT_TEST_E:-fallback}").0, "fallback");
        });
    }

    #[test]
    fn default_is_used_when_set_but_empty() {
        // An env var set to "" is how CI typically clears a secret.
        with_var("NANOBOT_TEST_F", Some(""), || {
            assert_eq!(expand("${NANOBOT_TEST_F:-fallback}").0, "fallback");
        });
    }

    #[test]
    fn literal_without_reference_is_unchanged() {
        let (out, changed) = expand("https://api.example.com/v1");
        assert_eq!(out, "https://api.example.com/v1");
        assert!(!changed);
    }

    #[test]
    fn unterminated_brace_is_left_alone() {
        let (out, changed) = expand("prefix ${NANOBOT_TEST_G");
        assert_eq!(out, "prefix ${NANOBOT_TEST_G");
        assert!(!changed);
    }

    #[test]
    fn url_with_path_and_braces_does_not_corrupt() {
        let (out, changed) = expand("https://api.example.com/v1/chat");
        assert_eq!(out, "https://api.example.com/v1/chat");
        assert!(!changed);
    }

    #[test]
    fn tree_expansion_covers_nested_objects_and_arrays() {
        with_var("NANOBOT_TEST_I", Some("k9"), || {
            let mut tree = json!({
                "providers": {"x": {"apiKey": "${NANOBOT_TEST_I}"}},
                "list": ["${NANOBOT_TEST_I}", "plain"],
                "n": 1
            });
            resolve_in_tree(&mut tree).unwrap();
            assert_eq!(tree["providers"]["x"]["apiKey"], "k9");
            assert_eq!(tree["list"][0], "k9");
            assert_eq!(tree["list"][1], "plain");
            assert_eq!(tree["n"], 1);
        });
    }

    #[test]
    fn text_expansion_is_idempotent() {
        with_var("NANOBOT_TEST_J", Some("v"), || {
            let once = resolve_in_text("{\"apiKey\": \"${NANOBOT_TEST_J}\"}").unwrap();
            let twice = resolve_in_text(&once).unwrap();
            assert_eq!(once, twice);
            assert!(once.contains("\"v\""));
        });
    }

    #[test]
    fn cycle_is_reported_rather_than_looping() {
        // Both variables set at once: nesting `with_var` would deadlock, since
        // the guard mutex is not reentrant.
        with_vars(
            &[
                ("NANOBOT_TEST_K", Some("${NANOBOT_TEST_L}")),
                ("NANOBOT_TEST_L", Some("${NANOBOT_TEST_K}")),
            ],
            || {
                let err = resolve_in_text("${NANOBOT_TEST_K}").unwrap_err();
                assert!(err.to_string().contains("cyclic"), "got {err}");
            },
        );
    }

    #[test]
    fn chain_of_three_resolves_in_a_single_pass() {
        with_vars(
            &[
                ("NANOBOT_TEST_P", Some("v3")),
                ("NANOBOT_TEST_O", Some("${NANOBOT_TEST_P}")),
                ("NANOBOT_TEST_N", Some("${NANOBOT_TEST_O}")),
            ],
            || {
                assert_eq!(resolve_in_text("${NANOBOT_TEST_N}").unwrap(), "v3");
            },
        );
    }

    #[test]
    fn tree_without_references_is_untouched() {
        let mut tree = json!({"a": 1, "b": {"c": "no refs here"}});
        resolve_in_tree(&mut tree).unwrap();
        assert_eq!(tree, json!({"a": 1, "b": {"c": "no refs here"}}));
    }

    #[test]
    fn api_key_field_resolves_from_env_not_literal() {
        // The behaviour that matters: a config referencing an env var must not
        // end up sending the reference text to the provider.
        with_var("NANOBOT_TEST_KEY", Some("sk-real-looking-value"), || {
            let text = r#"{"providers":{"openai":{"apiKey":"${NANOBOT_TEST_KEY}"}}}"#;
            let resolved = resolve_in_text(text).unwrap();
            let cfg: crate::schema::Config = serde_json::from_str(&resolved).unwrap();
            assert_eq!(
                cfg.builtin_provider("openai").unwrap().api_key.as_deref(),
                Some("sk-real-looking-value")
            );
            assert!(
                !resolved.contains("${"),
                "no reference should survive: {resolved}"
            );
        });
    }
    #[test]
    fn a_nested_reference_is_expanded() {
        // The scanner counts brace depth, so a default that is itself a
        // reference does not end the outer one early.
        //
        // One call, not two: the helper holds a global lock, so nesting it
        // deadlocks.
        with_vars(
            &[
                ("NANOBOT_TEST_INNER", Some("inner")),
                ("NANOBOT_TEST_OUTER", None),
            ],
            || {
                let (out, substituted) = expand("${NANOBOT_TEST_OUTER:-${NANOBOT_TEST_INNER}}");
                assert!(substituted, "{out}");
                // One pass expands the outer reference; the inner one is
                // expanded by the next round.
                assert_eq!(out, "${NANOBOT_TEST_INNER}");
            },
        );
    }

    #[test]
    fn a_nested_reference_resolves_over_several_rounds() {
        with_vars(
            &[
                ("NANOBOT_TEST_INNER", Some("inner")),
                ("NANOBOT_TEST_OUTER", None),
            ],
            || {
                let resolved = resolve_in_text("${NANOBOT_TEST_OUTER:-${NANOBOT_TEST_INNER}}")
                    .expect("should resolve");
                assert_eq!(resolved, "inner");
            },
        );
    }

    #[test]
    fn a_default_is_used_when_the_variable_is_unset() {
        with_var("NANOBOT_TEST_ABSENT", None, || {
            let (out, substituted) = expand("${NANOBOT_TEST_ABSENT:-fallback}");
            assert!(substituted, "{out}");
            assert_eq!(out, "fallback");
        });
    }

    #[test]
    fn a_double_brace_reference_consumes_both_braces() {
        with_var("NANOBOT_TEST_DOUBLE", Some("value"), || {
            let (out, substituted) = expand("{{NANOBOT_TEST_DOUBLE}}");
            assert!(substituted, "{out}");
            assert_eq!(out, "value");
        });
    }
}
