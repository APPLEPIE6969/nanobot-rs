//! Provider routing tests.
//!
//! These lock in the precedence rules from upstream `Config._match_provider`.
//! Routing bugs are silent and expensive — the wrong provider means a wrong API
//! shape, a wrong auth header, or a request to an endpoint that does not exist —
//! so the ordering is asserted explicitly rather than inferred from behaviour.

use serde_json::json;

use super::*;
use crate::{ConfigError, Paths};

fn cfg(value: serde_json::Value) -> Config {
    serde_json::from_value(value).expect("config should deserialize")
}

fn resolved(config: &Config, model: &str) -> Option<String> {
    config.match_provider(Some(model)).map(|r| r.name)
}

#[test]
fn explicit_provider_beats_model_keywords() {
    // Model says anthropic, but the user forced groq. Forced wins.
    let config = cfg(json!({
        "agents": {"defaults": {"model": "claude-opus-4-5", "provider": "groq"}},
        "providers": {
            "groq": {"apiKey": "placeholder"},
            "anthropic": {"apiKey": "placeholder"}
        }
    }));
    assert_eq!(
        resolved(&config, "claude-opus-4-5").as_deref(),
        Some("groq")
    );
}

#[test]
fn explicit_unknown_provider_returns_none() {
    let config = cfg(json!({
        "agents": {"defaults": {"provider": "nonexistent"}}
    }));
    assert_eq!(resolved(&config, "gpt-4o"), None);
}

#[test]
fn explicit_custom_provider_name_is_accepted() {
    let config = cfg(json!({
        "agents": {"defaults": {"provider": "company-proxy"}},
        "providers": {
            "company-proxy": {"apiKey": "placeholder", "apiBase": "https://proxy.example/v1"}
        }
    }));
    assert_eq!(
        resolved(&config, "gpt-4o").as_deref(),
        Some("company-proxy")
    );
}

#[test]
fn keyword_match_selects_builtin() {
    let config = cfg(json!({
        "providers": {
            "anthropic": {"apiKey": "placeholder"},
            "openai": {"apiKey": "placeholder"}
        }
    }));
    assert_eq!(
        resolved(&config, "claude-sonnet-4-5").as_deref(),
        Some("anthropic")
    );
    assert_eq!(resolved(&config, "gpt-4o").as_deref(), Some("openai"));
}

#[test]
fn keyword_match_requires_the_provider_to_be_configured() {
    // With only OpenAI configured, a Claude model must not resolve to Anthropic:
    // keyword matching only considers providers that are present and usable.
    // It does fall through to the gateway fallback, which is upstream behaviour.
    let config = cfg(json!({
        "providers": {"openai": {"apiKey": "placeholder"}}
    }));
    assert_eq!(
        resolved(&config, "claude-opus-4-5").as_deref(),
        Some("openai")
    );
}

#[test]
fn unconfigured_providers_are_never_returned() {
    // The gateway fallback must not invent a provider the user never configured.
    let config = cfg(json!({
        "providers": {"groq": {"apiKey": "placeholder"}}
    }));
    let matched = config.match_provider(Some("claude-opus-4-5")).unwrap();
    assert_eq!(matched.name, "groq");
    assert!(
        matched.config.has_api_key(),
        "fallback must return a usable provider"
    );
    assert!(
        config
            .builtin_provider("anthropic")
            .is_none_or(|c| !c.is_usable()),
        "anthropic must remain unconfigured"
    );
}

#[test]
fn explicit_prefix_overrides_keyword_collision() {
    // `github-copilot/...codex` must not be captured by openai_codex's `codex`
    // keyword. This is the exact case called out in upstream's comment.
    let config = cfg(json!({
        "providers": {
            "github_copilot": {"apiKey": "placeholder"},
            "openai_codex": {"apiKey": "placeholder"}
        }
    }));
    assert_eq!(
        resolved(&config, "github-copilot/gpt-5-codex").as_deref(),
        Some("github_copilot")
    );
}

#[test]
fn explicit_prefix_selects_configured_builtin() {
    let config = cfg(json!({
        "providers": {
            "deepseek": {"apiKey": "placeholder"},
            "openai": {"apiKey": "placeholder"}
        }
    }));
    assert_eq!(
        resolved(&config, "deepseek/v3").as_deref(),
        Some("deepseek")
    );
}

#[test]
fn explicit_custom_prefix_is_returned_even_without_api_base() {
    // A malformed explicit prefix should fail loudly rather than silently
    // reroute to some other provider that happens to be configured.
    let config = cfg(json!({
        "providers": {
            "acme": {"apiKey": "placeholder"},
            "openai": {"apiKey": "placeholder"}
        }
    }));
    assert_eq!(
        resolved(&config, "acme/some-model").as_deref(),
        Some("acme")
    );
}

#[test]
fn unconfigured_local_provider_does_not_steal_model_family_keywords() {
    // Ollama keeps `llama` as a keyword, which collides with hosted Llama
    // models. With Ollama unconfigured it must not be chosen for a Llama model;
    // the gateway fallback may still pick something, but never Ollama.
    let config = cfg(json!({
        "providers": {"openai": {"apiKey": "placeholder"}}
    }));
    assert_ne!(
        resolved(&config, "llama-3.3-70b").as_deref(),
        Some("ollama")
    );
}

#[test]
fn configured_local_provider_does_match_bare_model() {
    let config = cfg(json!({
        "providers": {
            "ollama": {"apiBase": "http://localhost:11434/v1"}
        }
    }));
    assert_eq!(resolved(&config, "llama3.2").as_deref(), Some("ollama"));
}

#[test]
fn qualified_model_never_routes_to_a_foreign_local_provider() {
    // `nvidia/nemotron-...` shares `nemotron` with Ollama's keyword list.
    // Ollama being configured must not capture it.
    let config = cfg(json!({
        "providers": {
            "ollama": {"apiBase": "http://localhost:11434/v1"},
            "nvidia": {"apiKey": "placeholder"}
        }
    }));
    assert_eq!(
        resolved(&config, "nvidia/nemotron-4").as_deref(),
        Some("nvidia")
    );
}

#[test]
fn local_fallback_prefers_base_url_keyword_over_registry_order() {
    // Both vLLM (8000) and Ollama (11434) configured. The model matches neither
    // keyword, so api_base detection decides: 11434 means Ollama.
    let config = cfg(json!({
        "providers": {
            "ollama": {"apiBase": "http://localhost:11434/v1"},
            "vllm": {"apiBase": "http://localhost:8000/v1"}
        }
    }));
    assert_eq!(
        resolved(&config, "some-unknown-model").as_deref(),
        Some("ollama")
    );
}

#[test]
fn bare_model_routes_to_configured_local_via_base_url_hint() {
    let config = cfg(json!({
        "providers": {"vllm": {"apiBase": "http://localhost:8000/v1"}}
    }));
    assert_eq!(resolved(&config, "my-tuned-llama").as_deref(), Some("vllm"));
}

#[test]
fn gateway_fallback_picks_configured_provider_with_a_key() {
    // No keyword match anywhere, but openai has a key.
    let config = cfg(json!({
        "providers": {
            "openai": {"apiKey": "placeholder"},
            "anthropic": {"apiKey": "placeholder"}
        }
    }));
    // Registry order puts anthropic first, so it wins the fallback.
    assert_eq!(
        resolved(&config, "totally-unknown-model").as_deref(),
        Some("anthropic")
    );
}

#[test]
fn fallback_skips_oauth_providers() {
    // Only an OAuth provider is configured. OAuth requires an explicit model
    // choice, so it must not be selected as a fallback.
    let config = cfg(json!({
        "providers": {"xai_grok": {"apiKey": "placeholder"}}
    }));
    assert_eq!(resolved(&config, "totally-unknown-model"), None);
}

#[test]
fn fallback_reaches_configured_custom_provider_with_base_url() {
    let config = cfg(json!({
        "providers": {
            "acme": {"apiBase": "https://api.acme.test/v1"}
        }
    }));
    assert_eq!(resolved(&config, "unknown-model").as_deref(), Some("acme"));
}

#[test]
fn transcription_only_provider_is_never_matched_for_chat() {
    let config = cfg(json!({
        "providers": {"assemblyai": {"apiKey": "placeholder"}}
    }));
    assert_eq!(resolved(&config, "assemblyai-model"), None);
}

#[test]
fn match_provider_without_model_uses_preset_model() {
    let config = cfg(json!({
        "agents": {"defaults": {"model": "claude-opus-4-5"}},
        "providers": {"anthropic": {"apiKey": "placeholder"}}
    }));
    assert_eq!(
        config.match_provider(None).map(|r| r.name).as_deref(),
        Some("anthropic")
    );
}

#[test]
fn match_provider_respects_selected_preset() {
    let config = cfg(json!({
        "agents": {"defaults": {"modelPreset": "fast"}},
        "modelPresets": {
            "fast": {"model": "gpt-4o-mini", "provider": "auto"},
            "smart": {"model": "claude-opus-4-5", "provider": "auto"}
        },
        "providers": {
            "openai": {"apiKey": "placeholder"},
            "anthropic": {"apiKey": "placeholder"}
        }
    }));
    let preset = config.resolve_preset(Some("smart")).unwrap();
    assert_eq!(
        config
            .match_provider_with(None, &preset)
            .map(|r| r.name)
            .as_deref(),
        Some("anthropic")
    );
}

#[test]
fn custom_and_openai_are_separate_slots() {
    // A user may hold a company gateway in `custom` *and* a first-party OpenAI
    // key. These must not shadow each other.
    let config = cfg(json!({
        "providers": {
            "custom": {"apiKey": "gw", "apiBase": "https://gateway.acme/v1"},
            "openai": {"apiKey": "oa"}
        }
    }));
    let custom = config.builtin_provider("custom").unwrap();
    let openai = config.builtin_provider("openai").unwrap();
    assert_eq!(custom.api_base.as_deref(), Some("https://gateway.acme/v1"));
    assert_eq!(
        openai.api_base.as_deref(),
        None,
        "openai must not inherit custom's base URL"
    );
}

#[test]
fn unset_typed_slots_report_absent_rather_than_unknown() {
    let config = cfg(json!({"providers": {"anthropic": {"apiKey": "placeholder"}}}));
    let openai = config.builtin_provider("openai").unwrap();
    assert!(
        !openai.is_usable(),
        "an unset openai slot must read as unusable, not missing"
    );
}

#[test]
fn api_base_falls_back_to_registry_default() {
    let config = cfg(json!({
        "providers": {"anthropic": {"apiKey": "placeholder"}}
    }));
    assert_eq!(
        config.api_base_for(Some("claude-opus-4-5")).as_deref(),
        Some("https://api.anthropic.com")
    );
}

#[test]
fn api_base_config_override_wins_over_registry_default() {
    let config = cfg(json!({
        "providers": {
            "anthropic": {"apiKey": "placeholder", "apiBase": "https://proxy.acme/anthropic"}
        }
    }));
    assert_eq!(
        config.api_base_for(Some("claude-opus-4-5")).as_deref(),
        Some("https://proxy.acme/anthropic")
    );
}

#[test]
fn builtin_providers_load_into_the_builtins_map_not_custom() {
    // A user's own Anthropic key must be readable as the built-in Anthropic
    // provider, never mistaken for a custom provider that shadows it.
    let config = cfg(json!({
        "providers": {"anthropic": {"apiKey": "placeholder"}}
    }));
    assert!(config.providers.builtins.contains_key("anthropic"));
    assert!(
        config.providers.custom_providers.is_empty(),
        "got {:?}",
        config.providers.custom_providers
    );
    assert!(config.builtin_provider("anthropic").unwrap().has_api_key());
    assert!(config.custom_provider("anthropic").is_none());
    assert!(
        config.validate().is_ok(),
        "a normal Anthropic key must validate"
    );
}

#[test]
fn dash_and_underscore_spellings_resolve_to_one_builtin() {
    let config = cfg(json!({
        "providers": {
            "azure-openai": {"apiKey": "placeholder"},
            "lm-studio": {"apiBase": "http://localhost:1234/v1"}
        }
    }));
    assert!(
        config
            .builtin_provider("azure_openai")
            .unwrap()
            .has_api_key()
    );
    assert!(config.builtin_provider("lm_studio").unwrap().is_usable());
}

#[test]
fn api_key_is_never_serialized() {
    let config = cfg(json!({
        "providers": {"anthropic": {"apiKey": "sk-ant-placeholder"}},
        "api": {"apiKey": "placeholder-api-key"}
    }));
    let text = serde_json::to_string(&config).unwrap();
    assert!(
        !text.contains("sk-ant-placeholder"),
        "provider api_key leaked into output"
    );
    assert!(
        !text.contains("placeholder-api-key"),
        "api.api_key leaked into output"
    );
}

#[test]
fn extra_provider_keys_do_not_leak_secrets_on_save() {
    // Built-in providers live in `providers.extra` as raw JSON, so their
    // `apiKey` would survive a save untouched. Saving would rewrite a user's
    // key file, and — worse — a config written by the CLI would carry the key
    // into whatever the file is later copied to. Redact on the way out.
    let config = cfg(json!({
        "providers": {
            "anthropic": {"apiKey": "sk-ant-placeholder", "apiBase": "https://proxy.acme"},
            "customgw": {"apiKey": "custom-placeholder", "apiBase": "https://x.acme"}
        }
    }));
    // The key is readable in memory, which is what routing needs.
    assert!(config.builtin_provider("anthropic").unwrap().has_api_key());

    let text = serde_json::to_string(&config).unwrap();
    assert!(
        !text.contains("sk-ant-placeholder"),
        "built-in provider key leaked"
    );
    assert!(
        !text.contains("custom-placeholder"),
        "custom provider key leaked"
    );
    // Non-secret fields must survive so routing still works after a save.
    assert!(text.contains("proxy.acme"));
    assert!(text.contains("apiBase"));
}

#[test]
fn invalid_config_fails_validation_with_field_named() {
    let config = cfg(json!({
        "agents": {"defaults": {"modelPreset": "missing"}}
    }));
    match config.validate() {
        Err(ConfigError::Invalid(msg)) => assert!(msg.contains("missing"), "got {msg}"),
        other => panic!("expected Invalid, got {other:?}"),
    }
}

#[test]
fn thinking_style_typo_is_rejected() {
    let config = cfg(json!({
        "providers": {
            "mygateway": {"apiKey": "placeholder", "thinkingStyle": "thinkingType"}
        }
    }));
    assert!(
        config.validate().is_err(),
        "camelCase thinkingStyle should be rejected"
    );
}

#[test]
fn valid_thinking_style_is_accepted() {
    let config = cfg(json!({
        "providers": {
            "mygateway": {"apiKey": "placeholder", "thinkingStyle": "reasoning_split"}
        }
    }));
    assert!(config.validate().is_ok());
}

#[test]
fn paths_from_builds_instance_layout() {
    let mut config = Config::default();
    config.agents.defaults.workspace = "~/ws".into();
    let paths: Paths =
        crate::paths::paths_from(&config, Some(std::path::Path::new("/tmp/inst/config.json")));
    assert_eq!(paths.data_dir(), std::path::PathBuf::from("/tmp/inst"));
    assert_eq!(
        paths.sessions(),
        std::path::PathBuf::from("/tmp/inst/sessions")
    );
    assert!(paths.workspace.ends_with("ws"));
    assert!(paths.cron().ends_with("jobs.json"));
}

/// A `:free` model must route to OpenRouter even when another provider is
/// configured first.
///
/// The suffix is OpenRouter's own convention. With nvidia configured ahead of
/// it, the old fallthrough returned the first provider holding a key, so
/// `vendor/model:free` was sent to NVIDIA -- which answered 404 for a model it
/// had never heard of. The vendor segment names the upstream lab, not the
/// gateway, so no keyword rule can match it.
#[test]
fn a_free_model_routes_to_openrouter_even_when_another_provider_is_configured() {
    let config = cfg(json!({
        "agents": {"defaults": {"model": "apodex/apodex-1.1-mini:free"}},
        "providers": {
            "nvidia": {"apiKey": "nv-test", "apiBase": "https://integrate.api.nvidia.com/v1"},
            "openrouter": {"apiKey": "sk-or-test", "apiBase": "https://openrouter.ai/api/v1"}
        }
    }));
    assert_eq!(
        resolved(&config, "apodex/apodex-1.1-mini:free").as_deref(),
        Some("openrouter"),
        "a :free model must not fall through to an unrelated provider"
    );
}

/// The rule must not capture ordinary models.
#[test]
fn a_model_without_the_free_suffix_is_unaffected() {
    let config = cfg(json!({
        "providers": {
            "nvidia": {"apiKey": "nv-test", "apiBase": "https://integrate.api.nvidia.com/v1"},
            "openrouter": {"apiKey": "sk-or-test"}
        }
    }));
    assert_eq!(
        resolved(&config, "nvidia/nemotron-3-nano").as_deref(),
        Some("nvidia")
    );
}

/// Without OpenRouter configured, a `:free` model must not be routed to a
/// provider that lacks a credential. Falling through produces an actionable
/// error; a fabricated route produces a 404.
#[test]
fn a_free_model_without_openrouter_configured_does_not_invent_it() {
    let config = cfg(json!({
        "providers": {"nvidia": {"apiKey": "nv-test"}}
    }));
    let name = resolved(&config, "someone/model:free").unwrap_or_default();
    assert_ne!(name, "openrouter", "must not report a provider with no key");
}

/// The production entry point passes `None` and reads the model from the
/// resolved preset. A rule that only works when the model is passed
/// explicitly is not a rule the product uses.
#[test]
fn the_default_path_resolves_the_preset_model() {
    let config = cfg(json!({
        "agents": {"defaults": {"model": "apodex/apodex-1.1-mini:free"}},
        "providers": {
            "nvidia": {"apiKey": "nv-test", "apiBase": "https://integrate.api.nvidia.com/v1"},
            "openrouter": {"apiKey": "sk-or-test", "apiBase": "https://openrouter.ai/api/v1"}
        }
    }));
    let name = config
        .match_provider(None)
        .map(|r| r.name)
        .unwrap_or_else(|| "<none>".into());
    assert_eq!(
        name, "openrouter",
        "match_provider(None) must see the model"
    );
}
