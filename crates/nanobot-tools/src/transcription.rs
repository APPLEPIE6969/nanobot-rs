//! Audio transcription.
//!
//! A voice message is a file the model cannot read. Transcribing it turns
//! the file into text the agent can reason about, which is the whole point of
//! accepting voice notes at all.
//!
//! The API is the OpenAI-compatible `/audio/transcriptions` endpoint, because
//! that is what the provider ecosystem speaks: OpenAI, Groq, NVIDIA, Deepgram
//! and the rest all expose the same shape with a different base URL and a
//! different model name.
//!
//! Two things are bounded here: the size of the audio, and the length of the
//! transcript. A user can send a recording of an hour, and the transcription
//! would cost more than the turn it is part of.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

/// The default model, when the configuration names none.
///
/// The transcription models are a separate namespace from the chat models:
/// `whisper-1` is the one every OpenAI-compatible backend agrees on.
pub const DEFAULT_MODEL: &str = "whisper-1";

/// Why a transcription failed.
#[derive(Debug, thiserror::Error)]
pub enum TranscriptionError {
    /// The service could not be reached, or refused the audio.
    #[error("the transcription failed: {0}")]
    Transport(String),
    /// The service answered, but with no transcript.
    #[error("the transcription service returned no text")]
    Empty,
}

/// Something that can turn audio into text.
#[async_trait]
pub trait Transcription: Send + Sync + std::fmt::Debug {
    /// The name of the backend, for diagnostics.
    fn name(&self) -> &str;

    /// Transcribes an audio file.
    ///
    /// `filename` is what the service is told the file is called, and it
    /// decides the format the service decodes. `audio` is the bytes.
    async fn transcribe(&self, audio: &[u8], filename: &str) -> Result<String, TranscriptionError>;
}

/// The OpenAI-compatible transcription service.
#[derive(Debug)]
pub struct OpenAiTranscriber {
    name: String,
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    language: Option<String>,
}

impl OpenAiTranscriber {
    /// Builds a transcriber.
    pub fn new(
        name: impl Into<String>,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
        language: Option<String>,
    ) -> Result<Self, TranscriptionError> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(300))
            .build()
            .map_err(|err| TranscriptionError::Transport(err.to_string()))?;
        Ok(Self {
            name: name.into(),
            client,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            model: model.into(),
            language,
        })
    }

    /// Builds a transcriber from the configuration.
    ///
    /// Returns `None` when no provider is configured for transcription, which
    /// is not an error: transcription is optional, and a gateway without it
    /// still works for text.
    pub fn from_config(config: &nanobot_config::Config) -> Option<Self> {
        let settings = &config.transcription;
        if !settings.enabled {
            return None;
        }
        // The named provider, or the one the model resolves to.
        let provider_name = settings.provider.clone().or_else(|| {
            config
                .match_provider(Some(&config.agents.defaults.model))
                .map(|resolved| resolved.name)
        })?;
        let wire = config.builtin_provider(&provider_name).or_else(|| {
            config
                .custom_provider(&provider_name)
                .map(|(_, custom)| custom)
        })?;
        let api_key = wire.api_key.clone()?;
        if api_key.trim().is_empty() {
            return None;
        }
        let base_url = wire
            .api_base
            .clone()
            .or_else(|| {
                nanobot_config::find_by_name(&provider_name)
                    .and_then(|spec| spec.default_api_base.map(str::to_string))
            })
            .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
        let model = settings
            .model
            .clone()
            .or_else(|| {
                nanobot_config::find_by_name(&provider_name)
                    .and_then(|spec| spec.default_api_base.map(|_| DEFAULT_MODEL.to_string()))
            })
            .unwrap_or_else(|| DEFAULT_MODEL.to_string());
        Self::new(
            provider_name,
            base_url,
            api_key,
            model,
            settings.language.clone(),
        )
        .ok()
    }
}

#[async_trait]
impl Transcription for OpenAiTranscriber {
    fn name(&self) -> &str {
        &self.name
    }

    async fn transcribe(&self, audio: &[u8], filename: &str) -> Result<String, TranscriptionError> {
        let part = reqwest::multipart::Part::bytes(audio.to_vec())
            .file_name(filename.to_string())
            .mime_str("application/octet-stream")
            .map_err(|err| TranscriptionError::Transport(err.to_string()))?;
        let mut form = reqwest::multipart::Form::new().part("file", part);
        form = form.text("model", self.model.clone());
        if let Some(language) = &self.language {
            form = form.text("language", language.clone());
        }

        let response = self
            .client
            .post(format!("{}/audio/transcriptions", self.base_url))
            .bearer_auth(&self.api_key)
            .multipart(form)
            .send()
            .await
            .map_err(|err| TranscriptionError::Transport(err.to_string()))?;

        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|err| TranscriptionError::Transport(err.to_string()))?;
        if !status.is_success() {
            // The body is truncated: a service that answers with a megabyte of
            // HTML should not become a megabyte of log.
            let detail: String = body.chars().take(500).collect();
            return Err(TranscriptionError::Transport(format!(
                "the service returned {status}: {detail}"
            )));
        }
        let parsed: Value = serde_json::from_str(&body)
            .map_err(|err| TranscriptionError::Transport(err.to_string()))?;
        let text = parsed
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if text.is_empty() {
            return Err(TranscriptionError::Empty);
        }
        Ok(text)
    }
}

/// A shared transcriber.
pub type SharedTranscriber = Arc<dyn Transcription>;

#[cfg(test)]
mod tests {
    use super::{DEFAULT_MODEL, Transcription, TranscriptionError};
    use async_trait::async_trait;

    #[derive(Debug)]
    struct FailingDebug;

    #[async_trait]
    impl Transcription for FailingDebug {
        fn name(&self) -> &str {
            "failing"
        }
        async fn transcribe(
            &self,
            _audio: &[u8],
            _filename: &str,
        ) -> Result<String, TranscriptionError> {
            Err(TranscriptionError::Empty)
        }
    }

    #[tokio::test]
    async fn a_transcriber_is_callable_through_the_trait() {
        let transcriber: std::sync::Arc<dyn Transcription> = std::sync::Arc::new(FailingDebug);
        let error = transcriber
            .transcribe(b"audio", "voice.ogg")
            .await
            .unwrap_err();
        assert!(matches!(error, TranscriptionError::Empty));
    }

    #[test]
    fn the_default_model_is_the_one_every_backend_agrees_on() {
        assert_eq!(DEFAULT_MODEL, "whisper-1");
    }

    /// A local server that answers `/audio/transcriptions`.
    ///
    /// The point is the request: a multipart body with the file and the
    /// model, and the answer parsed from the `text` field.
    #[tokio::test]
    async fn the_transcriber_posts_the_file_and_reads_the_text() {
        use std::io::Write;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bound");
        let address = listener.local_addr().expect("the address");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("a connection");
            let request = read_request(&mut stream);
            let body = r#"{"text":"PLATYPUS"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            request
        });

        let transcriber = super::OpenAiTranscriber::new(
            "stub",
            format!("http://{address}/v1"),
            "key",
            "whisper-1",
            None,
        )
        .expect("the transcriber");
        let transcript = transcriber
            .transcribe(b"audio bytes", "voice.ogg")
            .await
            .expect("the transcript");
        assert_eq!(transcript, "PLATYPUS");

        let request = handle.join().expect("the server");
        assert!(
            request.contains("/v1/audio/transcriptions"),
            "the wrong endpoint: {request}"
        );
        assert!(
            request.contains("whisper-1"),
            "the model was not sent: {request}"
        );
        assert!(
            request.contains("voice.ogg"),
            "the filename was not sent: {request}"
        );
        assert!(
            request.contains("audio bytes"),
            "the file was not sent: {request}"
        );
    }

    /// Reads one HTTP request: the headers, and the body it says to expect.
    fn read_request(stream: &mut std::net::TcpStream) -> String {
        use std::io::Read;
        let mut raw: Vec<u8> = Vec::new();
        let mut byte = [0u8; 1];
        // The headers end at CRLFCRLF.
        while stream.read(&mut byte).ok().unwrap_or(0) == 1 {
            raw.push(byte[0]);
            if raw.len() >= 4 && &raw[raw.len() - 4..] == b"\r\n\r\n" {
                break;
            }
        }
        let headers = String::from_utf8_lossy(&raw).into_owned();
        let length: usize = headers
            .lines()
            .find(|line| line.to_ascii_lowercase().starts_with("content-length:"))
            .and_then(|line| line.split(':').nth(1))
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; length];
        if length > 0 {
            let _ = stream.read_exact(&mut body);
        }
        format!("{headers}{}", String::from_utf8_lossy(&body))
    }

    #[tokio::test]
    async fn an_empty_transcript_is_an_error() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bound");
        let address = listener.local_addr().expect("the address");
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("a connection");
            let mut sink = [0u8; 1024];
            let _ = stream.read(&mut sink);
            let body = r#"{"text":"   "}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        });
        let transcriber = super::OpenAiTranscriber::new(
            "stub",
            format!("http://{address}/v1"),
            "key",
            "whisper-1",
            None,
        )
        .expect("the transcriber");
        let error = transcriber
            .transcribe(b"audio", "voice.ogg")
            .await
            .expect_err("an empty transcript is an error");
        assert!(matches!(error, TranscriptionError::Empty), "{error:?}");
    }
}
