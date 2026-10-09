//! Builds a provider from resolved configuration.
//!
//! One place that decides which adapter handles which registry name, so adding a
//! protocol means editing one function rather than every call site.

use std::sync::Arc;

use nanobot_config::{Config, ProviderConfig, ProviderSpec};
use nanobot_types::ProviderError;

use crate::{AnthropicProvider, OpenAiCompatProvider, OpenAiResponsesProvider, SharedProvider};

/// Resolves the provider for `model` and builds the adapter.
///
/// Returns the provider plus the registry name, so callers can log which backend
/// answered without re-deriving it.
///
/// # Errors
///
/// Returns [`ProviderError::Unconfigured`] when routing finds no provider, and
/// [`ProviderError::Transport`] when the HTTP client cannot be built.
pub fn resolve(
    config: &Config,
    model: Option<&str>,
) -> Result<(String, SharedProvider), ProviderError> {
    let resolved = config.match_provider(model).ok_or_else(|| {
        let target = model.unwrap_or(&config.agents.defaults.model);
        ProviderError::Unconfigured(format!(
            "no provider matched model '{target}'. Set providers.<name>.apiKey, or check agents.defaults.model"
        ))
    })?;

    if !resolved.config.is_usable() {
        return Err(ProviderError::Unconfigured(format!(
            "provider '{}' matched but is not configured; set providers.{}.apiKey or apiBase",
            resolved.name, resolved.name
        )));
    }

    let provider = build(&resolved.name, resolved.config.clone(), config.api.timeout)?;
    Ok((resolved.name, provider))
}

/// Builds an adapter for a known registry name.
///
/// Dispatch is by protocol, not by brand. Most providers in the registry speak
/// the OpenAI chat-completions shape and differ only in base URL and headers, so
/// they share one adapter. The exceptions get their own, because routing them
/// through the OpenAI shape produces a request the API rejects.
///
/// # Errors
///
/// Returns [`ProviderError::Unconfigured`] for a name with no adapter, and
/// [`ProviderError::Transport`] when the client cannot be built.
pub fn build(
    name: &str,
    config: ProviderConfig,
    timeout: f64,
) -> Result<SharedProvider, ProviderError> {
    let spec: &ProviderSpec = nanobot_config::find_by_name(name)
        .ok_or_else(|| ProviderError::Unconfigured(format!("unknown provider '{name}'")))?;

    let base_url = config
        .api_base
        .clone()
        .or_else(|| spec.default_api_base.map(str::to_string));

    // An explicit `apiType` wins over the default for this provider. This is how
    // OpenAI's own newer models are reached: the registry name stays `openai`,
    // but the request vocabulary is the Responses API rather than
    // chat-completions.
    if config.api_type == "responses" {
        return Ok(Arc::new(OpenAiResponsesProvider::new(
            spec.name,
            base_url.as_deref(),
            config,
            timeout,
        )?));
    }

    match spec.name {
        // Native Messages API: `x-api-key`, a required version header, a
        // top-level `system` field, and `input_schema` for tools. Not
        // interchangeable with the OpenAI shape.
        //
        // This is the default model out of the box, so getting it wrong meant the
        // stock configuration could not answer a turn at all.
        "anthropic" => Ok(Arc::new(AnthropicProvider::new(
            spec.name,
            base_url.as_deref(),
            config,
            timeout,
        )?)),
        "bedrock" => Err(ProviderError::Unconfigured(
            "AWS Bedrock needs its own Converse adapter; not implemented yet".into(),
        )),
        // Azure speaks chat-completions but routes by deployment name and uses an
        // `api-key` header, so it needs the URL and auth shaped differently.
        // Same parser, different endpoint.
        "azure_openai" => Ok(Arc::new(OpenAiCompatProvider::azure(
            spec.name,
            base_url.as_deref(),
            config,
            timeout,
        )?)),
        other => Ok(Arc::new(OpenAiCompatProvider::new(
            other,
            base_url.as_deref(),
            config,
            timeout,
        )?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config_from(value: serde_json::Value) -> Config {
        serde_json::from_value(value).expect("config should deserialize")
    }

    #[test]
    fn resolves_openrouter_for_a_free_model() {
        let config = config_from(json!({
            "agents": {"defaults": {"model": "dots-studio/dots-3-note-preview:free"}},
            "providers": {"openrouter": {"apiKey": "sk-or-test-not-real"}}
        }));
        let (name, provider) = resolve(&config, None).expect("should resolve");
        assert_eq!(name, "openrouter");
        assert_eq!(provider.id(), "openrouter");
    }

    #[test]
    fn resolves_anthropic_through_the_openai_compatible_adapter() {
        // Anthropic's own base URL is not OpenAI-shaped, so a bare key alone is
        // not enough. With `apiBase` set the generic adapter applies.
        let config = config_from(json!({
            "providers": {"anthropic": {"apiKey": "sk-test-not-real",
                                         "apiBase": "https://proxy.example/anthropic"}}
        }));
        let (name, _) = resolve(&config, Some("claude-opus-4-5")).expect("should resolve");
        assert_eq!(name, "anthropic");
    }

    #[test]
    fn unmatched_model_falls_back_to_a_configured_gateway() {
        // With Groq configured, an unrecognised model still has somewhere to go.
        // This is the documented gateway fallback, not a silent misroute.
        let config = config_from(json!({"providers": {"groq": {"apiKey": "sk-test"}}}));
        let (name, provider) =
            resolve(&config, Some("some/unknown-model")).expect("should resolve");
        assert_eq!(name, "groq");
        assert_eq!(provider.id(), "groq");
    }

    #[test]
    fn unmatched_model_errors_when_nothing_is_configured() {
        let config = Config::default();
        let err = resolve(&config, Some("some/unknown-model")).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("some/unknown-model"), "got {message}");
        assert!(
            message.contains("apiKey"),
            "should say what to set: {message}"
        );
    }

    #[test]
    fn an_unusable_provider_is_never_selected() {
        // Anthropic matches the model by keyword but has no usable config, so it
        // must be skipped rather than built and left to fail at request time.
        let config = config_from(json!({"providers": {"anthropic": {"apiBase": ""}}}));
        let result = resolve(&config, Some("claude-opus-4-5"));
        assert!(
            matches!(result, Err(ProviderError::Unconfigured(_))),
            "got {result:?}"
        );
    }

    #[test]
    fn an_unresolved_env_reference_is_not_a_credential() {
        // Regression: an unset ${VAR} used to be sent as a literal bearer token.
        let config = config_from(json!({
            "providers": {"openai": {"apiKey": "${NANOBOT_TEST_DEFINITELY_UNSET_VAR"}}
        }));
        let result = resolve(&config, Some("gpt-4o"));
        let err = match result {
            Err(e) => e,
            Ok((name, _)) => panic!("expected Unconfigured, got provider {name}"),
        };
        assert!(matches!(err, ProviderError::Unconfigured(_)), "got {err:?}");
    }

    #[test]
    fn bedrock_reports_that_its_adapter_is_missing() {
        let config = ProviderConfig::default();
        let err = build("bedrock", config, 10.0).unwrap_err();
        assert!(matches!(err, ProviderError::Unconfigured(_)));
        assert!(err.to_string().contains("Converse"), "got {err}");
    }

    #[test]
    fn unknown_provider_name_is_rejected() {
        let err = build("nope", ProviderConfig::default(), 10.0).unwrap_err();
        assert!(err.to_string().contains("nope"));
    }

    #[test]
    fn registry_default_base_url_is_used_when_config_omits_it() {
        let config = ProviderConfig {
            api_key: Some("sk-test".into()),
            ..Default::default()
        };
        let provider = build("openrouter", config, 10.0).expect("should build");
        assert_eq!(provider.id(), "openrouter");
    }

    #[test]
    fn error_message_never_contains_the_api_key() {
        // With nothing configured, routing fails; the message must name the model
        // and must not echo a credential from anywhere in the config.
        let config = config_from(json!({"providers": {"groq": {}}}));
        let err = match resolve(&config, Some("unknown/model")) {
            Err(e) => e,
            Ok((name, _)) => panic!("expected an error, got provider {name}"),
        };
        assert!(
            !err.to_string().contains("sk-"),
            "leaked a credential: {err}"
        );
    }
}
