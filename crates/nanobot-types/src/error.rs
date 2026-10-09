//! Error taxonomy shared across crates.
//!
//! Provider, tool, and channel errors are deliberately separate types rather
//! than one flat enum: the agent loop treats them differently (fall back to
//! another provider, feed the error back to the model, retry delivery), so
//! keeping them distinct avoids repeated downcasting at each call site.

use serde_json::Value;
use thiserror::Error;

/// A provider request failed.
///
/// Carries enough context for `FallbackProvider` to decide whether trying
/// another model is worthwhile.
#[derive(Debug, Error)]
pub enum ProviderError {
    /// Non-2xx HTTP response.
    #[error("provider returned HTTP {status}: {message}")]
    Http {
        /// HTTP status code.
        status: u16,
        /// Body as reported by the provider.
        message: String,
        /// Raw response body, for provider-specific error parsing.
        body: Option<Value>,
    },
    /// Transport-level failure (DNS, TLS, connection reset).
    #[error("provider transport error: {0}")]
    Transport(String),
    /// Request exceeded its deadline.
    #[error("provider request timed out after {0}s")]
    Timeout(f64),
    /// Caller cancelled the request.
    #[error("provider request cancelled")]
    Cancelled,
    /// Response could not be parsed into the expected shape.
    #[error("malformed provider response: {0}")]
    Malformed(String),
    /// The provider is not configured (no API key, no base URL).
    #[error("provider not configured: {0}")]
    Unconfigured(String),
}

impl ProviderError {
    /// Whether falling back to a different model is likely to help.
    ///
    /// Rate limits and 5xx are transient and provider-specific, so a different
    /// model may succeed. A malformed response indicates a protocol mismatch
    /// that would repeat, and a cancellation is intentional.
    pub fn is_fallback_worthy(&self) -> bool {
        match self {
            Self::Http { status, .. } => *status == 429 || *status >= 500,
            Self::Transport(_) | Self::Timeout(_) => true,
            Self::Cancelled | Self::Malformed(_) | Self::Unconfigured(_) => false,
        }
    }
}

/// A tool invocation failed.
///
/// Distinct from a tool *returning* an error result, which is a normal outcome
/// the model is expected to read and react to.
#[derive(Debug, Error)]
pub enum ToolError {
    /// No tool is registered under this name.
    #[error("unknown tool: {name}")]
    UnknownTool {
        /// Requested name.
        name: String,
        /// Registered tool names, for a suggestion in the message.
        available: Vec<String>,
    },
    /// Arguments failed schema validation.
    #[error("invalid parameters for {name}: {}", errors.join("; "))]
    InvalidParams {
        /// Tool name.
        name: String,
        /// One message per validation failure.
        errors: Vec<String>,
    },
    /// Arguments were not a JSON object.
    #[error("parameters for {name} must be an object")]
    NotAnObject {
        /// Tool name.
        name: String,
    },
    /// The tool body panicked or returned an unexpected type.
    #[error("tool {name} failed: {message}")]
    Execution {
        /// Tool name.
        name: String,
        /// Underlying failure.
        message: String,
    },
    /// The tool exceeded its deadline.
    #[error("tool {name} timed out after {seconds}s")]
    Timeout {
        /// Tool name.
        name: String,
        /// Configured timeout in seconds.
        seconds: f64,
    },
    /// Cancelled before or during execution.
    #[error("tool {name} cancelled")]
    Cancelled {
        /// Tool name.
        name: String,
    },
}

/// A channel failed to start, send, or stop.
#[derive(Debug, Error)]
pub enum ChannelError {
    /// The channel could not connect to its transport.
    #[error("channel {name} failed to start: {message}")]
    Startup {
        /// Channel name.
        name: String,
        /// Underlying failure.
        message: String,
    },
    /// Delivery failed.
    #[error("channel {name} delivery failed: {message}")]
    Delivery {
        /// Channel name.
        name: String,
        /// Underlying failure.
        message: String,
    },
    /// The remote platform rejected the request for a business reason.
    ///
    /// Retrying cannot succeed until external state changes, so the manager
    /// treats these as non-retryable even though transport errors are retryable.
    #[error("channel {name} rejected the request: {message}")]
    Rejected {
        /// Channel name.
        name: String,
        /// Platform-supplied reason.
        message: String,
    },
    /// Authentication is missing or expired.
    #[error("channel {name} is not authenticated: {message}")]
    Unauthenticated {
        /// Channel name.
        name: String,
        /// Underlying failure.
        message: String,
    },
}

impl ChannelError {
    /// Whether the manager should retry delivery.
    ///
    /// Defaults to retrying everything except explicit platform rejections,
    /// which cannot succeed without outside intervention.
    pub fn is_retryable(&self) -> bool {
        !matches!(self, Self::Rejected { .. })
    }
}

/// Configuration is invalid or internally inconsistent.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// The config file could not be parsed.
    #[error("could not parse {path}: {message}")]
    Parse {
        /// File path.
        path: String,
        /// Parser message.
        message: String,
    },
    /// The file is missing.
    #[error("config file not found at {path}")]
    NotFound {
        /// Expected path.
        path: String,
    },
    /// The config file could not be written.
    #[error("could not write {path}: {message}")]
    Write {
        /// File path.
        path: String,
        /// Underlying failure.
        message: String,
    },
    /// A field failed validation.
    #[error("{0}")]
    Invalid(String),
    /// A referenced `${VAR}` was empty or unset.
    #[error("environment reference {reference} in {field} resolved to an empty value")]
    UnresolvedEnv {
        /// The `${VAR}` text as written in the config.
        reference: String,
        /// Dotted path of the config field.
        field: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_and_5xx_are_fallback_worthy() {
        assert!(
            ProviderError::Http {
                status: 429,
                message: "slow down".into(),
                body: None
            }
            .is_fallback_worthy()
        );
        assert!(
            ProviderError::Http {
                status: 503,
                message: "unavailable".into(),
                body: None
            }
            .is_fallback_worthy()
        );
    }

    #[test]
    fn client_errors_and_malformed_are_not_fallback_worthy() {
        assert!(
            !ProviderError::Http {
                status: 401,
                message: "bad key".into(),
                body: None
            }
            .is_fallback_worthy()
        );
        assert!(
            !ProviderError::Http {
                status: 400,
                message: "bad request".into(),
                body: None
            }
            .is_fallback_worthy()
        );
        assert!(!ProviderError::Malformed("missing field".into()).is_fallback_worthy());
        assert!(!ProviderError::Cancelled.is_fallback_worthy());
    }

    #[test]
    fn transport_and_timeout_are_fallback_worthy() {
        assert!(ProviderError::Transport("dns failure".into()).is_fallback_worthy());
        assert!(ProviderError::Timeout(30.0).is_fallback_worthy());
    }

    #[test]
    fn platform_rejection_is_not_retryable_but_delivery_failure_is() {
        assert!(
            !ChannelError::Rejected {
                name: "telegram".into(),
                message: "chat not found".into()
            }
            .is_retryable()
        );
        assert!(
            ChannelError::Delivery {
                name: "telegram".into(),
                message: "timeout".into()
            }
            .is_retryable()
        );
    }

    #[test]
    fn invalid_params_message_lists_all_errors() {
        let err = ToolError::InvalidParams {
            name: "read_file".into(),
            errors: vec!["missing required path".into(), "line must be >= 1".into()],
        };
        let rendered = err.to_string();
        assert!(rendered.contains("read_file"));
        assert!(rendered.contains("missing required path"));
        assert!(rendered.contains("line must be >= 1"));
    }
}
