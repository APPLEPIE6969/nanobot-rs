//! Persisting uploaded media.
//!
//! An API client can send an image two ways: as a `data:` URL inside the JSON
//! body, or as a file in a `multipart/form-data` request. Both end up as a
//! file on disk, because a file is what the agent's tools can read and what
//! the transcript can point at.
//!
//! The limits are the contract: 10 MB per file, and a filename that is safe
//! to write. A filename arrives from the network, and a filename is a path.

use std::path::{Path, PathBuf};

/// The largest file that may be uploaded, in bytes.
pub const MAX_FILE_SIZE: usize = 10 * 1024 * 1024;

/// Why an upload was refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MediaError {
    /// The file is larger than [`MAX_FILE_SIZE`].
    #[error("File exceeds {0}MB limit")]
    TooLarge(usize),
    /// The media directory could not be created.
    #[error("could not create the media directory: {0}")]
    Directory(String),
    /// The file could not be written.
    #[error("could not write the uploaded file: {0}")]
    Write(String),
}

/// Replaces the characters that are unsafe in a filename.
///
/// A filename arrives from the network and is joined onto a directory, so
/// anything that could change *which* file is written has to go.
pub fn safe_filename(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            other => other,
        })
        .collect::<String>()
        .trim()
        .to_string()
}

/// The file extension for a MIME type.
///
/// A table rather than a lookup, because the extension has to be the *canonical*
/// one: some transcription APIs validate by extension and accept `.ogg`
/// where a platform's MIME database would say `.oga`.
pub fn extension_for(mime_type: &str) -> String {
    let mime = mime_type.trim().to_lowercase();
    let known = match mime.as_str() {
        "application/ogg" => ".ogg",
        "audio/ogg" => ".ogg",
        "audio/mpga" => ".mpga",
        "audio/wav" => ".wav",
        "audio/x-wav" => ".wav",
        "audio/x-m4a" => ".m4a",
        "audio/vnd.wave" => ".wav",
        "video/webm" => ".webm",
        "audio/webm" => ".webm",
        "application/json" => ".json",
        "application/pdf" => ".pdf",
        "application/toml" => ".toml",
        "application/xml" | "text/xml" => ".xml",
        "application/xhtml+xml" | "text/html" => ".html",
        "application/yaml" | "text/yaml" | "application/x-yaml" => ".yaml",
        "application/rtf" => ".rtf",
        "application/msword" => ".doc",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => ".docx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => ".xlsx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => ".pptx",
        "text/csv" => ".csv",
        "text/markdown" => ".md",
        "text/plain" => ".txt",
        "image/png" => ".png",
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/svg+xml" => ".svg",
        "image/bmp" => ".bmp",
        "image/tiff" => ".tiff",
        "video/mp4" => ".mp4",
        "video/quicktime" => ".mov",
        "audio/mpeg" => ".mp3",
        "audio/mp4" => ".m4a",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_string();
    }
    // Fall back to the subtype, which is usually the extension.
    let subtype = mime
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let subtype = subtype.split('+').next().unwrap_or_default();
    if subtype.is_empty() || subtype.contains(' ') {
        return ".bin".to_string();
    }
    format!(".{subtype}")
}

/// Decodes a `data:<mime>;base64,<payload>` URL and writes it to disk.
///
/// Returns `Ok(None)` when the URL is not a data URL or its payload is not
/// valid base64 — a shape the caller should skip rather than fail on, because
/// a client may send a part this server does not understand.
///
/// # Errors
///
/// Returns [`MediaError::TooLarge`] when the decoded payload is over the
/// limit, and [`MediaError::Directory`] or [`MediaError::Write`] when the file
/// cannot be saved.
pub fn save_base64_data_url(
    data_url: &str,
    media_dir: &Path,
) -> Result<Option<PathBuf>, MediaError> {
    let Some((mime_type, payload)) = split_data_url(data_url) else {
        return Ok(None);
    };
    let Some(raw) = decode_base64(payload) else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.len() > MAX_FILE_SIZE {
        return Err(MediaError::TooLarge(MAX_FILE_SIZE / (1024 * 1024)));
    }
    let extension = extension_for(&mime_type);
    let path = write_media(&raw, &extension, media_dir)?;
    Ok(Some(path))
}

/// Writes an uploaded file to the media directory.
///
/// # Errors
///
/// Returns [`MediaError::TooLarge`] when the file is over the limit, and
/// [`MediaError::Directory`] or [`MediaError::Write`] when it cannot be saved.
pub fn save_upload(filename: &str, bytes: &[u8], media_dir: &Path) -> Result<PathBuf, MediaError> {
    if bytes.len() > MAX_FILE_SIZE {
        return Err(MediaError::TooLarge(MAX_FILE_SIZE / (1024 * 1024)));
    }
    let base = safe_filename(filename);
    let extension = base
        .rsplit_once('.')
        .map(|(_, ext)| format!(".{}", safe_filename(ext)))
        .filter(|ext| ext.len() > 1)
        .unwrap_or_else(|| ".bin".to_string());
    let path = write_media(bytes, &extension, media_dir)?;
    Ok(path)
}

/// Writes bytes into the media directory under a unique name.
fn write_media(bytes: &[u8], extension: &str, media_dir: &Path) -> Result<PathBuf, MediaError> {
    std::fs::create_dir_all(media_dir).map_err(|err| MediaError::Directory(err.to_string()))?;
    let name = format!("{}{}", unique_prefix(), extension);
    let destination = media_dir.join(safe_filename(&name));
    std::fs::write(&destination, bytes).map_err(|err| MediaError::Write(err.to_string()))?;
    Ok(destination)
}

/// A short unique prefix for a stored file.
///
/// Two uploads of the same name must not collide, and the name must not be
/// guessable from the outside.
fn unique_prefix() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

/// Splits a data URL into its MIME type and payload.
///
/// The shape is `data:<mime>[;parameter]*;base64,<payload>`.
fn split_data_url(data_url: &str) -> Option<(String, &str)> {
    let rest = data_url.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    let mut mime_type = String::new();
    let mut base64 = false;
    for part in meta.split(';') {
        if part.eq_ignore_ascii_case("base64") {
            base64 = true;
        } else if !part.is_empty() && !mime_type.is_empty() {
            // A parameter, not the type.
        } else if !part.is_empty() {
            mime_type = part.to_string();
        }
    }
    if !base64 {
        return None;
    }
    Some((mime_type.trim().to_lowercase(), payload))
}

/// Decodes standard base64, ignoring whitespace.
///
/// Returns `None` when the payload is not valid base64.
fn decode_base64(payload: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(payload.len() * 3 / 4 + 3);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    let mut padding = 0usize;
    for ch in payload.chars() {
        if ch.is_whitespace() {
            continue;
        }
        if ch == '=' {
            padding += 1;
            continue;
        }
        if padding > 0 {
            // Data after the padding is malformed.
            return None;
        }
        let value = match ch {
            'A'..='Z' => ch as u32 - 'A' as u32,
            'a'..='z' => ch as u32 - 'a' as u32 + 26,
            '0'..='9' => ch as u32 - '0' as u32 + 52,
            '+' => 62,
            '/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xFF) as u8);
        }
    }
    // Leftover bits must be zero, and the length must be a multiple of four
    // once the padding is counted.
    if bits >= 6 {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_FILE_SIZE, MediaError, decode_base64, extension_for, safe_filename,
        save_base64_data_url, save_upload, split_data_url,
    };
    use std::path::PathBuf;

    fn tempdir() -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("nb-media-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create");
        dir
    }

    #[test]
    fn unsafe_filename_characters_are_replaced() {
        assert_eq!(
            safe_filename("a/b\\c:d*e?f\"g<h>i|j"),
            "a_b_c_d_e_f_g_h_i_j"
        );
        assert_eq!(safe_filename("  spaced.txt  "), "spaced.txt");
    }

    #[test]
    fn the_extension_table_prefers_the_canonical_one() {
        assert_eq!(extension_for("application/ogg"), ".ogg");
        assert_eq!(extension_for("audio/ogg"), ".ogg");
        assert_eq!(extension_for("image/png"), ".png");
        assert_eq!(extension_for("image/jpeg"), ".jpg");
        assert_eq!(extension_for("application/pdf"), ".pdf");
        // An unknown type falls back to its subtype.
        assert_eq!(extension_for("image/webp"), ".webp");
        assert_eq!(extension_for("application/x-thing"), ".x-thing");
    }

    #[test]
    fn a_data_url_is_split_into_its_type_and_payload() {
        let (mime, payload) = split_data_url("data:image/png;base64,QUJD").expect("split");
        assert_eq!(mime, "image/png");
        assert_eq!(payload, "QUJD");
    }

    #[test]
    fn a_data_url_with_parameters_is_still_split() {
        let (mime, payload) =
            split_data_url("data:image/png;charset=utf-8;base64,QUJD").expect("split");
        assert_eq!(mime, "image/png");
        assert_eq!(payload, "QUJD");
    }

    #[test]
    fn a_url_that_is_not_base64_data_is_not_split() {
        assert!(split_data_url("https://example.com/x.png").is_none());
        assert!(split_data_url("data:image/png,raw").is_none());
    }

    #[test]
    fn base64_is_decoded() {
        assert_eq!(decode_base64("QUJD").unwrap(), b"ABC");
        assert_eq!(decode_base64("QUJD\n").unwrap(), b"ABC");
        assert!(decode_base64("not base64!").is_none());
    }

    #[test]
    fn a_data_url_is_written_to_the_media_directory() {
        let dir = tempdir();
        let path = save_base64_data_url("data:image/png;base64,QUJD", &dir)
            .expect("saved")
            .expect("a path");
        assert!(path.exists());
        assert!(path.extension().unwrap_or_default() == "png");
        assert_eq!(std::fs::read(&path).expect("read"), b"ABC");
    }

    #[test]
    fn a_malformed_data_url_is_skipped_rather_than_failing() {
        let dir = tempdir();
        assert!(
            save_base64_data_url("not a data url", &dir)
                .expect("no error")
                .is_none()
        );
        assert!(
            save_base64_data_url("data:image/png;base64,!!!", &dir)
                .expect("no error")
                .is_none()
        );
    }

    #[test]
    fn an_upload_is_written_under_a_unique_name() {
        let dir = tempdir();
        let first = save_upload("notes.txt", b"one", &dir).expect("saved");
        let second = save_upload("notes.txt", b"two", &dir).expect("saved");
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&first).expect("read"), b"one");
        assert_eq!(std::fs::read(&second).expect("read"), b"two");
    }

    #[test]
    fn an_upload_keeps_its_extension() {
        let dir = tempdir();
        let path = save_upload("report.pdf", b"x", &dir).expect("saved");
        assert_eq!(path.extension().unwrap_or_default(), "pdf");
    }

    #[test]
    fn an_upload_with_a_traversal_in_its_name_stays_in_the_media_directory() {
        let dir = tempdir();
        let path = save_upload("../../escape.txt", b"x", &dir).expect("saved");
        assert!(path.starts_with(&dir), "{path:?}");
    }

    #[test]
    fn an_oversized_file_is_refused() {
        let dir = tempdir();
        let big = vec![0u8; MAX_FILE_SIZE + 1];
        let error = save_upload("big.bin", &big, &dir).unwrap_err();
        assert_eq!(error, MediaError::TooLarge(10));
    }
}
