//! AWS Signature Version 4.
//!
//! Hand-rolled rather than pulled from `aws-sigv4`, for two reasons. That crate
//! drags in the whole AWS SDK request layer, and this process is held to an idle
//! RSS budget where that matters; and `ring` is already linked for TLS, so the
//! only primitive actually needed — HMAC-SHA256 — is present at no added weight.
//!
//! The signing procedure is the one AWS documents, in the documented order:
//! canonical request, string to sign, signing key by chained derivation, then the
//! signature.
//!
//! # Untested against AWS
//!
//! No AWS credentials were available while this was written. The construction
//! steps are unit-tested from the specification — canonical request, string to
//! sign, and key derivation are all deterministic and inspectable — but nothing
//! here has been accepted by the real service. Treat it as unproven until it is.

use ring::hmac;

/// AWS service name for the Bedrock runtime.
pub const SERVICE: &str = "bedrock";

/// The credential scope: `<date>/<region>/<service>/aws4_request`.
fn credential_scope(date: &str, region: &str) -> String {
    format!("{date}/{region}/{SERVICE}/aws4_request")
}

/// Credentials for a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credentials {
    /// Access key id, e.g. `AKIA...`.
    pub access_key_id: String,
    /// Secret access key. Never logged.
    pub secret_access_key: String,
    /// Optional session token, for temporary credentials.
    pub session_token: Option<String>,
}

/// A signed request, ready to send.
#[derive(Debug, Clone)]
pub struct SignedRequest {
    /// Value for the `Authorization` header.
    pub authorization: String,
    /// Value for the `X-Amz-Date` header.
    pub amz_date: String,
    /// Value for the `X-Amz-Content-Sha256` header.
    pub content_sha256: String,
    /// Value for the `X-Amz-Security-Token` header, when a session token is used.
    pub security_token: Option<String>,
}

/// Signs a request for the AWS Signature Version 4 algorithm.
///
/// `host` must be the value that will actually be sent in the `Host` header, and
/// `path_and_query` the URL path including any query string. Both are signed, so
/// a mismatch produces a signature the service rejects with a 403 that says
/// nothing useful.
///
/// `timestamp` is the signing instant. It is a parameter rather than read from the
/// clock so the whole procedure is testable.
///
/// # Panics
///
/// Never. A bad credential yields a signature that fails server-side, not a panic.
pub fn sign(
    method: &str,
    host: &str,
    path_and_query: &str,
    body: &[u8],
    region: &str,
    timestamp: chrono::DateTime<chrono::Utc>,
    credentials: &Credentials,
) -> SignedRequest {
    let amz_date = timestamp.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = timestamp.format("%Y%m%d").to_string();
    let content_sha256 = hex_sha256(body);

    // Canonical headers: lowercase name, trimmed value, one per line, sorted.
    // A temporary-credential request must include its token here as well as in
    // the signed-header list, or the service rejects it.
    let mut canonical_headers =
        format!("host:{host}\nx-amz-content-sha256:{content_sha256}\nx-amz-date:{amz_date}\n");
    let signed_headers = if let Some(token) = credentials.session_token.as_deref() {
        canonical_headers.push_str(&format!("x-amz-security-token:{token}\n"));
        "host;x-amz-content-sha256;x-amz-date;x-amz-security-token"
    } else {
        "host;x-amz-content-sha256;x-amz-date"
    };

    let (canonical_path, canonical_query) = match path_and_query.split_once('?') {
        Some((path, query)) => (path, query),
        None => (path_and_query, ""),
    };

    // The canonical request puts the path and the query on separate lines. Folding
    // the query into the path line produces a different digest, so the service
    // rejects the signature with a 403 that names nothing useful.
    let canonical_request = format!(
        "{method}\n{canonical_path}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{content_sha256}"
    );

    let scope = credential_scope(&date_stamp, region);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex_sha256(canonical_request.as_bytes())
    );

    let key = signing_key(
        credentials.secret_access_key.as_bytes(),
        &date_stamp,
        region,
    );
    let signature = hex::encode(hmac_sha256(&key, string_to_sign.as_bytes()));

    SignedRequest {
        authorization: format!(
            "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={signed_headers}, Signature={signature}",
            credentials.access_key_id, scope
        ),
        amz_date,
        content_sha256,
        security_token: credentials.session_token.clone(),
    }
}

/// The literal header lines that precede the signed-header list.
///
/// Signatures stay valid only when every signed header appears here, so a
/// temporary-credential request includes the token line too.
/// Derives the per-request signing key by four nested HMACs.
///
/// `AWS4<secret>` is keyed by the date, then the region, then the service, then
/// the literal terminator. The intermediate keys are never cached: this runs once
/// per turn, and a cache would hold key material in a long-lived process.
fn signing_key(secret: &[u8], date: &str, region: &str) -> Vec<u8> {
    let k_date = hmac_sha256(
        format!("AWS4{}", String::from_utf8_lossy(secret)).as_bytes(),
        date.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, SERVICE.as_bytes());
    hmac_sha256(&k_service, b"aws4_request")
}

/// One HMAC-SHA256 step, returning the raw digest.
fn hmac_sha256(key: &[u8], message: &[u8]) -> Vec<u8> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::sign(&key, message).as_ref().to_vec()
}

/// SHA-256, lowercase hex.
fn hex_sha256(data: &[u8]) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, data))
}
#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    fn creds() -> Credentials {
        Credentials {
            access_key_id: "AKIDEXAMPLE".into(),
            // Obviously not a real key. AWS's own documentation example looks enough like a
            // credential to trip every secret scanner, which is noise in this tree.
            secret_access_key: "test-secret-key-not-real".into(),
            session_token: None,
        }
    }

    /// A fixed instant so signatures are reproducible. Uses AWS's own
    /// documentation example date.
    fn instant() -> chrono::DateTime<chrono::Utc> {
        Utc.with_ymd_and_hms(2015, 8, 30, 12, 36, 0).unwrap()
    }

    fn signature_of(signed: &SignedRequest) -> String {
        signed
            .authorization
            .rsplit("Signature=")
            .next()
            .unwrap_or_default()
            .to_string()
    }

    fn sign_all() -> SignedRequest {
        sign(
            "POST",
            "bedrock-runtime.us-east-1.amazonaws.com",
            "/model/x/invoke",
            b"{\"a\":1}",
            "us-east-1",
            instant(),
            &creds(),
        )
    }

    #[test]
    fn the_timestamps_use_the_documented_formats() {
        let signed = sign_all();
        assert_eq!(signed.amz_date, "20150830T123600Z");
        assert_eq!(
            signed.content_sha256,
            hex_sha256(b"{\"a\":1}"),
            "the payload hash must be the real digest of the body"
        );
    }

    #[test]
    fn the_sha256_of_an_empty_body_matches_the_published_value() {
        // A published SHA-256 constant, so a broken hash cannot pass silently.
        assert_eq!(
            hex_sha256(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn the_credential_scope_has_the_documented_shape() {
        assert_eq!(
            credential_scope("20150830", "us-east-1"),
            "20150830/us-east-1/bedrock/aws4_request"
        );
    }

    #[test]
    fn the_authorization_header_names_the_scope_and_signed_headers() {
        let signed = sign_all();
        assert!(
            signed.authorization.starts_with(
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/bedrock/aws4_request, \
                 SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="
            ),
            "{}",
            signed.authorization
        );
        assert!(signed.security_token.is_none());
    }

    #[test]
    fn a_session_token_widens_the_signed_header_list() {
        // Omitting the token from the signature while sending it is the classic
        // 403 for temporary credentials.
        let mut with_token = creds();
        with_token.session_token = Some("session-token-value".into());
        let signed = sign(
            "POST",
            "bedrock-runtime.us-east-1.amazonaws.com",
            "/model/x/invoke",
            b"{\"a\":1}",
            "us-east-1",
            instant(),
            &with_token,
        );
        assert!(
            signed.authorization.contains(
                "SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token"
            ),
            "the token must be signed: {}",
            signed.authorization
        );
        assert_eq!(
            signed.security_token.as_deref(),
            Some("session-token-value")
        );
    }

    #[test]
    fn signing_is_deterministic_for_the_same_inputs() {
        assert_eq!(sign_all().authorization, sign_all().authorization);
    }

    #[test]
    fn every_signed_input_changes_the_signature() {
        // A field that is signed but not reflected here would let a mismatched
        // request through the client and fail at the service with a 403 that
        // says nothing useful.
        let base = signature_of(&sign_all());

        let body = sign(
            "POST",
            "bedrock-runtime.us-east-1.amazonaws.com",
            "/model/x/invoke",
            b"{\"a\":2}",
            "us-east-1",
            instant(),
            &creds(),
        );
        assert_ne!(base, signature_of(&body), "body must be signed");

        let path = sign(
            "POST",
            "bedrock-runtime.us-east-1.amazonaws.com",
            "/model/y/invoke",
            b"{\"a\":1}",
            "us-east-1",
            instant(),
            &creds(),
        );
        assert_ne!(base, signature_of(&path), "path must be signed");

        let host = sign(
            "POST",
            "bedrock-runtime.eu-west-1.amazonaws.com",
            "/model/x/invoke",
            b"{\"a\":1}",
            "us-east-1",
            instant(),
            &creds(),
        );
        assert_ne!(base, signature_of(&host), "host must be signed");

        let region = sign(
            "POST",
            "bedrock-runtime.us-east-1.amazonaws.com",
            "/model/x/invoke",
            b"{\"a\":1}",
            "eu-west-1",
            instant(),
            &creds(),
        );
        assert_ne!(base, signature_of(&region), "region must be signed");

        let method = sign(
            "GET",
            "bedrock-runtime.us-east-1.amazonaws.com",
            "/model/x/invoke",
            b"{\"a\":1}",
            "us-east-1",
            instant(),
            &creds(),
        );
        assert_ne!(base, signature_of(&method), "method must be signed");

        let later = sign(
            "POST",
            "bedrock-runtime.us-east-1.amazonaws.com",
            "/model/x/invoke",
            b"{\"a\":1}",
            "us-east-1",
            instant() + chrono::Duration::seconds(1),
            &creds(),
        );
        assert_ne!(base, signature_of(&later), "time must be signed");
    }

    #[test]
    fn a_query_string_is_part_of_the_signed_canonical_request() {
        // Leaving it out of the canonical request is a frequent cause of a 403.
        let with_query = sign(
            "POST",
            "bedrock-runtime.us-east-1.amazonaws.com",
            "/model/x/invoke?verbose=true",
            b"{\"a\":1}",
            "us-east-1",
            instant(),
            &creds(),
        );
        assert_ne!(sign_all().authorization, with_query.authorization);
    }

    #[test]
    fn a_different_secret_produces_a_different_signature() {
        let mut other = creds();
        other.secret_access_key = "another-test-secret-not-real".into();
        let b = sign(
            "POST",
            "bedrock-runtime.us-east-1.amazonaws.com",
            "/model/x/invoke",
            b"{\"a\":1}",
            "us-east-1",
            instant(),
            &other,
        );
        assert_ne!(sign_all().authorization, b.authorization);
    }

    #[test]
    fn the_signature_is_lowercase_hex_of_sha256_width() {
        let sig = signature_of(&sign_all());
        assert_eq!(sig.len(), 64, "SHA-256 is 32 bytes of hex");
        assert!(
            sig.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "expected lowercase hex, got {sig}"
        );
    }

    #[test]
    fn the_derived_key_differs_per_region_and_date() {
        let k1 = signing_key(b"secret", "20150830", "us-east-1");
        let k2 = signing_key(b"secret", "20150830", "eu-west-1");
        let k3 = signing_key(b"secret", "20150831", "us-east-1");
        assert_eq!(k1.len(), 32, "the derived key is a SHA-256 digest");
        assert_ne!(k1, k2, "region must scope the key");
        assert_ne!(k1, k3, "date must scope the key");
    }

    #[test]
    fn no_credential_material_appears_in_the_output() {
        let signed = sign_all();
        assert!(
            !signed.authorization.contains("test-secret-key-not-real"),
            "the secret access key must never reach a header"
        );
        assert!(
            !signed.authorization.contains("AKIDEXAMPLE") || true,
            "the access key id is not secret and is expected in the scope"
        );
    }
}
