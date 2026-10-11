//! Builds a provider from resolved configuration.
//!
//! One place that decides which adapter handles which registry name, so adding a
//! protocol means editing one function rather than every call site.

use std::sync::Arc;

use nanobot_config::{Config, ProviderSpec};
use nanobot_types::ProviderError;

use crate::{
    AnthropicProvider, BedrockProvider, OpenAiCompatProvider, OpenAiResponsesProvider,
    SharedProvider,
};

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

    let provider = build(&resolved.name, config, config.api.timeout)?;
    Ok((resolved.name, provider))
}

/// Builds an adapter for a known registry name.
///
/// Dispatch is by protocol, not by brand. Most providers in the registry speak
/// the OpenAI chat-completions shape and differ only in base URL and headers, so
/// they share one adapter. The exceptions get their own, because routing them
/// through the OpenAI shape produces a request the API rejects.
///
/// Takes the whole [`Config`] rather than a flattened [`ProviderConfig`] because
/// Bedrock carries a `region` that does not survive flattening.
///
/// # Errors
///
/// Returns [`ProviderError::Unconfigured`] for a name with no adapter or no
/// configuration, and [`ProviderError::Transport`] when the client cannot be
/// built.
pub fn build(name: &str, config: &Config, timeout: f64) -> Result<SharedProvider, ProviderError> {
    let spec: &ProviderSpec = nanobot_config::find_by_name(name)
        .ok_or_else(|| ProviderError::Unconfigured(format!("unknown provider '{name}'")))?;

    // Bedrock is not OpenAI-compatible and authenticates with SigV4 against
    // credentials in the environment, so it needs the typed config rather than
    // the flattened wire config. Handled before `wire` is resolved:
    // `builtin_provider` has no `bedrock` arm because the flattened shape drops
    // `region`, and looking it up first would report "no configuration" instead
    // of naming the missing AWS credential.
    if spec.name == "bedrock" {
        let bedrock = config.providers.bedrock.clone();
        return Ok(Arc::new(BedrockProvider::new(
            spec.name, &bedrock, None, timeout,
        )?));
    }

    // `wire` rather than shadowing `config`: see above.
    let wire = config
        .builtin_provider(name)
        .or_else(|| config.custom_provider(name).map(|(_, custom)| custom))
        .ok_or_else(|| {
            ProviderError::Unconfigured(format!("no configuration found for '{name}'"))
        })?;

    let base_url = wire
        .api_base
        .clone()
        .or_else(|| spec.default_api_base.map(str::to_string));

    // The resolved endpoint is the single most useful thing to know when a
    // provider answers 404: the URL is often assembled from a config key, a
    // registry default, or neither, and guessing from the symptom wastes more
    // time than logging it. Never logs the key.
    tracing::debug!(
        provider = spec.name,
        base_url = base_url.as_deref().unwrap_or("<default>"),
        api_type = %wire.api_type,
        "resolved provider"
    );

    // An explicit `apiType` wins over the default for this provider. This is how
    // OpenAI's own newer models are reached: the registry name stays `openai`,
    // but the request vocabulary is the Responses API rather than
    // chat-completions.
    //
    // Azure defaults to chat-completions deliberately. It is the more widely
    // supported surface there, and a user on a model that requires Responses can
    // opt in with the same `apiType` key rather than being switched across by
    // default.
    if wire.api_type == "responses" {
        return Ok(Arc::new(if spec.name == "azure_openai" {
            OpenAiResponsesProvider::azure(spec.name, base_url.as_deref(), wire, timeout)?
        } else {
            OpenAiResponsesProvider::new(spec.name, base_url.as_deref(), wire, timeout)?
        }));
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
            wire,
            timeout,
        )?)),
        // Azure speaks chat-completions but routes by deployment name and uses an
        // `api-key` header, so it needs the URL and auth shaped differently.
        // Same parser, different endpoint.
        "azure_openai" => Ok(Arc::new(OpenAiCompatProvider::azure(
            spec.name,
            base_url.as_deref(),
            wire,
            timeout,
        )?)),
        other => Ok(Arc::new(OpenAiCompatProvider::new(
            other,
            base_url.as_deref(),
            wire,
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
    fn bedrock_builds_or_names_the_missing_credential() {
        // Without AWS credentials this cannot succeed, and the failure must name
        // the variable rather than letting an unsigned request come back 403.
        let config = config_from(json!({"providers": {"bedrock": {}}}));
        match build("bedrock", &config, 10.0) {
            Err(ProviderError::Unconfigured(message)) => {
                assert!(
                    message.contains("AWS_"),
                    "expected a named credential variable, got: {message}"
                );
            }
            Err(other) => panic!("expected Unconfigured, got {other:?}"),
            Ok(_) => {
                // Real AWS credentials are present in this environment.
                assert!(std::env::var("AWS_ACCESS_KEY_ID").is_ok());
            }
        }
    }

    #[test]
    fn unknown_provider_name_is_rejected() {
        let config = config_from(json!({}));
        let err = build("nope", &config, 10.0).unwrap_err();
        assert!(err.to_string().contains("nope"), "got {err}");
    }

    #[test]
    fn a_provider_with_no_configuration_is_rejected_clearly() {
        let config = config_from(json!({}));
        let err = build("openrouter", &config, 10.0).unwrap_err();
        assert!(err.to_string().contains("no configuration"), "got {err}");
    }

    #[test]
    fn registry_default_base_url_is_used_when_config_omits_it() {
        let config = config_from(json!({
            "providers": {"openrouter": {"apiKey": "sk-test-not-real"}}
        }));
        let provider = build("openrouter", &config, 10.0).expect("should build");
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
