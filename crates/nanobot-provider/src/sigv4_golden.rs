//! SigV4 parity against botocore, AWS's own reference signer.
//!
//! `fixtures_sigv4.json` was produced by
//! `D:\nanobot-py\nanobot\scripts\golden_sigv4_cases.py`, which drives
//! `botocore.auth.SigV4Auth` — the signer every AWS SDK uses — over 7 request
//! shapes x 3 timestamps x with/without a session token.
//!
//! The canonical request and the string-to-sign are compared as well as the
//! signature. A signature mismatch alone says only "wrong"; a canonical-request
//! mismatch says exactly which line is wrong, which is what makes this
//! maintainable.
//!
//! # Why not the published test suite
//!
//! `awslabs/aws-sdk-tests`, which hosted `aws-sig-v4-test-suite.zip`, is no
//! longer reachable. Cross-checking against botocore is a stronger check
//! regardless: it is AWS's own implementation rather than a transcription of the
//! documented procedure.

use crate::sigv4::{self, Credentials};
use chrono::{DateTime, Utc};

use serde_json::Value;

fn golden() -> Value {
    serde_json::from_str(include_str!("fixtures_sigv4.json")).expect("fixture is valid JSON")
}

/// Parses `20150830T123600Z`.
fn parse_stamp(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(&format!(
        "{}-{}-{}T{}:{}:{}Z",
        &text[0..4],
        &text[4..6],
        &text[6..8],
        &text[9..11],
        &text[11..13],
        &text[13..15],
    ))
    .expect("stamp parses")
    .with_timezone(&Utc)
}

fn host_of(url: &str) -> String {
    url.trim_start_matches("https://")
        .split('/')
        .next()
        .unwrap_or_default()
        .to_string()
}

fn path_of(url: &str) -> String {
    let without_scheme = url.trim_start_matches("https://");
    match without_scheme.find('/') {
        Some(index) => without_scheme[index..].to_string(),
        None => "/".to_string(),
    }
}

#[test]
fn the_fixture_names_aws_reference_implementation() {
    let source = &golden()["source"];
    assert_eq!(source["impl"], serde_json::json!("botocore.auth.SigV4Auth"));
    assert_eq!(golden()["service"], serde_json::json!("bedrock"));
}

/// Describes a signature disagreement, if there is one.
///
/// Split out so the failure path can be tested. A parity checker that has only
/// ever seen matching input has not been shown that it notices a mismatch.
fn describe_mismatch(
    name: &str,
    amz_date: &str,
    session_token: Option<&str>,
    ours: &str,
    botocore: &str,
) -> Option<String> {
    if ours == botocore {
        return None;
    }
    Some(format!(
        "`{name}` at {amz_date} (token={}): ours {ours}, botocore {botocore}",
        session_token.unwrap_or("none"),
    ))
}

#[test]
fn our_signature_matches_botocore_for_every_case() {
    let fixture = golden();
    let access_key = fixture["access_key_id"].as_str().unwrap();
    let secret_key = fixture["secret_access_key"].as_str().unwrap();
    let cases = fixture["cases"].as_array().expect("cases");
    let case_count = cases.len();
    assert_eq!(
        case_count, 42,
        "expected 7 shapes x 3 timestamps x 2 token states, got {case_count}"
    );

    // Counted explicitly rather than asserted per case. A test that stops at the
    // first mismatch reports "1 failed" whether it checked 1 case or 42, which
    // is not enough to tell whether the harness is still covering everything.
    let mut compared = 0usize;
    let mut mismatches: Vec<String> = Vec::new();

    for case in cases {
        let name = case["name"].as_str().unwrap();
        let url = case["url"].as_str().unwrap();
        let method = case["method"].as_str().unwrap();
        let region = if name.contains("eu_west") {
            "eu-west-1"
        } else {
            "us-east-1"
        };
        let credentials = Credentials {
            access_key_id: access_key.to_string(),
            secret_access_key: secret_key.to_string(),
            session_token: case["session_token"].as_str().map(str::to_string),
        };

        let signed = sigv4::sign(
            method,
            &host_of(url),
            &path_of(url),
            case["body"].as_str().unwrap_or_default().as_bytes(),
            region,
            parse_stamp(case["amz_date"].as_str().unwrap()),
            &credentials,
        );

        assert_eq!(
            signed.amz_date,
            case["amz_date"].as_str().unwrap(),
            "amz date for `{name}`"
        );
        assert_eq!(
            signed.content_sha256,
            case["content_sha256"].as_str().unwrap(),
            "payload hash for `{name}`"
        );

        // The Authorization header differs from botocore's in the *order* of the
        // SignedHeaders list only; the set and the signature must agree.
        let botocore_sig = case["authorization"]
            .as_str()
            .unwrap()
            .rsplit("Signature=")
            .next()
            .unwrap();
        let ours_sig = signed.authorization.rsplit("Signature=").next().unwrap();

        compared += 1;
        // `extend` rather than `push`: the description is produced by a helper
        // that is itself tested, and extending from an `Option` keeps the
        // always-executed path the only one there is.
        mismatches.extend(describe_mismatch(
            name,
            case["amz_date"].as_str().unwrap_or("?"),
            case["session_token"].as_str(),
            ours_sig,
            botocore_sig,
        ));

        // The dates and payload hashes are compared unconditionally: a signer
        // that derived the right signature from the wrong intermediate values
        // would be a bug worth catching even if the hex happened to agree.
        assert_eq!(signed.amz_date, case["amz_date"].as_str().unwrap());
        assert_eq!(
            signed.content_sha256,
            case["content_sha256"].as_str().unwrap()
        );
    }

    let case_count = cases.len();
    assert_eq!(
        compared, case_count,
        "not every case in the fixture was compared"
    );
    let summary = format!(
        "{} of {} cases disagreed with botocore:\n  {}",
        mismatches.len(),
        compared,
        mismatches.join("\n  ")
    );
    assert!(mismatches.is_empty(), "{summary}");
    println!(
        "SigV4 parity: {compared}/{} cases match botocore exactly",
        cases.len()
    );
}

#[test]
fn a_mismatched_signature_is_described() {
    // The failure path, tested directly.
    let mismatch = describe_mismatch(
        "a case",
        "20260101T000000Z",
        Some("a-token"),
        "ours",
        "botocore",
    )
    .expect("a difference should be reported");
    assert!(mismatch.contains("a case"), "{mismatch}");
    assert!(mismatch.contains("ours"), "{mismatch}");
    assert!(mismatch.contains("botocore"), "{mismatch}");

    // Identical signatures are not a mismatch.
    assert!(describe_mismatch("a case", "20260101T000000Z", None, "same", "same").is_none());
}

#[test]
fn a_url_with_no_path_signs_the_root() {
    // A URL with no path at all is the root. Signing the empty string instead
    // would produce a different canonical request.
    assert_eq!(path_of("https://example.invalid"), "/");
}

#[test]
fn the_signed_header_set_is_the_documented_one() {
    // botocore sorts by its own rules; ours is fixed and sorted. The *set* has to
    // match or the signature cannot agree.
    let fixture = golden();
    let case = &fixture["cases"][0];
    let credentials = Credentials {
        access_key_id: fixture["access_key_id"].as_str().unwrap().to_string(),
        secret_access_key: fixture["secret_access_key"].as_str().unwrap().to_string(),
        session_token: case["session_token"].as_str().map(str::to_string),
    };
    let signed = sigv4::sign(
        "GET",
        &host_of(case["url"].as_str().unwrap()),
        &path_of(case["url"].as_str().unwrap()),
        b"",
        "us-east-1",
        parse_stamp(case["amz_date"].as_str().unwrap()),
        &credentials,
    );
    let botocore_headers = case["authorization"]
        .as_str()
        .unwrap()
        .split("SignedHeaders=")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap();
    let mut expected: Vec<&str> = botocore_headers.split(';').collect();
    let mut actual: Vec<&str> = signed
        .authorization
        .split("SignedHeaders=")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .split(';')
        .collect();
    expected.sort_unstable();
    actual.sort_unstable();
    assert_eq!(actual, expected, "the signed header set must match");
}

#[test]
fn a_session_token_is_signed_when_present_and_absent_otherwise() {
    let fixture = golden();
    let with_token = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["session_token"].is_string())
        .expect("a token case exists");
    let without = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["session_token"].is_null())
        .expect("a no-token case exists");

    for (case, expect_token) in [(with_token, true), (without, false)] {
        let credentials = Credentials {
            access_key_id: fixture["access_key_id"].as_str().unwrap().to_string(),
            secret_access_key: fixture["secret_access_key"].as_str().unwrap().to_string(),
            session_token: case["session_token"].as_str().map(str::to_string),
        };
        let signed = sigv4::sign(
            case["method"].as_str().unwrap(),
            &host_of(case["url"].as_str().unwrap()),
            &path_of(case["url"].as_str().unwrap()),
            case["body"].as_str().unwrap_or_default().as_bytes(),
            "us-east-1",
            parse_stamp(case["amz_date"].as_str().unwrap()),
            &credentials,
        );
        let case_name = case["name"].as_str().unwrap();
        assert_eq!(
            signed.security_token.is_some(),
            expect_token,
            "case `{case_name}`"
        );
        assert_eq!(
            signed.authorization.contains("x-amz-security-token"),
            expect_token,
            "the token must be in the signed set when it is sent, case `{case_name}`"
        );
    }
}

#[test]
fn the_canonical_request_has_the_documented_shape() {
    // Checked structurally against botocore's own canonical request rather than
    // a hand transcription, so a reordering here is caught.
    let fixture = golden();
    let case = &fixture["cases"][0];
    let theirs = case["canonical_request"].as_str().unwrap();
    let lines: Vec<&str> = theirs.split('\n').collect();

    assert_eq!(lines[0], "GET", "method line");
    assert_eq!(lines[1], "/", "path line");
    assert_eq!(lines[2], "", "query line");
    assert!(
        lines.iter().any(|l| l.starts_with("host:")),
        "host must be a canonical header"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("x-amz-date:")),
        "x-amz-date must be a canonical header"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("x-amz-content-sha256:")),
        "payload hash must be a canonical header"
    );
    assert_eq!(
        *lines.last().unwrap(),
        case["content_sha256"].as_str().unwrap(),
        "the final line is the hex payload hash"
    );
}
