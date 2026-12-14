//! S3 adapter: configuration validation and construction.
//!
//! **These tests never contact an S3 or Garage endpoint.** They prove only that
//! the adapter refuses to exist without explicit configuration and that
//! construction is offline. SigV4 signing, path-style addressing, multipart
//! behaviour, and every other interaction with a real service are unqualified.

use std::collections::BTreeMap;

use etalink_core::ErrorCode;
use etalink_store::{S3Config, S3Credentials, S3ObjectStore, StoreLimits};

fn complete_environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            S3Config::ENDPOINT_ENV.to_owned(),
            "http://127.0.0.1:3900".to_owned(),
        ),
        (S3Config::REGION_ENV.to_owned(), "garage".to_owned()),
        (
            S3Config::BUCKET_ENV.to_owned(),
            "artifact-storage".to_owned(),
        ),
        (
            S3Config::ACCESS_KEY_ENV.to_owned(),
            "GK0123456789abcdef".to_owned(),
        ),
        (
            S3Config::SECRET_KEY_ENV.to_owned(),
            "0123456789abcdef0123456789abcdef".to_owned(),
        ),
    ])
}

fn lookup(environment: &BTreeMap<String, String>) -> impl Fn(&str) -> Option<String> + '_ {
    move |name: &str| environment.get(name).cloned()
}

#[test]
fn construction_fails_without_explicit_configuration() {
    let error = S3Config::from_source(&|_| None).expect_err("empty configuration accepted");
    assert_eq!(error.code(), ErrorCode::Unavailable);
    let message = error.to_string();
    assert!(
        message.contains(S3Config::ENDPOINT_ENV),
        "error does not name the missing endpoint variable: {message}"
    );
    // No default endpoint, region, bucket, or anonymous access may be inferred.
    assert!(!message.contains("amazonaws.com"));
    assert!(!message.contains("http://"));
}

#[test]
fn every_field_is_required() {
    for missing in [
        S3Config::ENDPOINT_ENV,
        S3Config::REGION_ENV,
        S3Config::BUCKET_ENV,
        S3Config::ACCESS_KEY_ENV,
        S3Config::SECRET_KEY_ENV,
    ] {
        let mut environment = complete_environment();
        environment.remove(missing);
        let error = S3Config::from_source(&lookup(&environment))
            .expect_err("incomplete configuration accepted");
        assert_eq!(error.code(), ErrorCode::Unavailable);
        assert!(
            error.to_string().contains(missing),
            "error for a missing {missing} does not name it: {error}"
        );
    }
}

#[test]
fn aws_environment_variables_are_not_a_fallback() {
    let environment = BTreeMap::from([
        (
            "AWS_ENDPOINT_URL".to_owned(),
            "https://s3.amazonaws.com".to_owned(),
        ),
        ("AWS_REGION".to_owned(), "eu-central-1".to_owned()),
        (
            "AWS_ACCESS_KEY_ID".to_owned(),
            "AKIAIOSFODNN7EXAMPLE".to_owned(),
        ),
        (
            "AWS_SECRET_ACCESS_KEY".to_owned(),
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_owned(),
        ),
        ("AWS_BUCKET".to_owned(), "some-other-bucket".to_owned()),
    ]);
    let error = S3Config::from_source(&lookup(&environment))
        .expect_err("AWS environment used as a default");
    assert_eq!(error.code(), ErrorCode::Unavailable);
    assert!(error.to_string().contains(S3Config::ENDPOINT_ENV));
}

#[test]
fn reusable_configuration_is_accepted_and_exposes_only_what_was_configured() {
    let environment = complete_environment();
    let config = S3Config::from_source(&lookup(&environment)).expect("configuration");
    assert_eq!(config.endpoint_url(), "http://127.0.0.1:3900");
    assert_eq!(config.region(), "garage");
    assert_eq!(config.bucket(), "artifact-storage");
    // Credential material is reachable only through the redacting type.
    let rendered = format!("{config:?}");
    assert!(!rendered.contains("0123456789abcdef0123456789abcdef"));
    assert!(!rendered.contains("GK0123456789abcdef"));
}

#[test]
fn malformed_values_are_rejected_without_echoing_secrets() {
    let secret = "0123456789abcdef0123456789abcdef";
    let cases = [
        (S3Config::ENDPOINT_ENV, "garage.internal:3900"),
        (S3Config::ENDPOINT_ENV, "ftp://garage.internal"),
        (S3Config::ENDPOINT_ENV, "https://garage.internal/"),
        (S3Config::REGION_ENV, "GARAGE"),
        (S3Config::BUCKET_ENV, "Artifact_Storage"),
        (S3Config::SECRET_KEY_ENV, ""),
    ];
    for (field, value) in cases {
        let mut environment = complete_environment();
        environment.insert(field.to_owned(), value.to_owned());
        let error = S3Config::from_source(&lookup(&environment))
            .expect_err("malformed configuration accepted");
        assert_eq!(error.code(), ErrorCode::Unavailable);
        assert!(
            !error.to_string().contains(secret),
            "configuration error leaked the secret: {error}"
        );
    }
}

#[test]
fn an_optional_session_token_is_accepted() {
    let mut environment = complete_environment();
    environment.insert(
        S3Config::SESSION_TOKEN_ENV.to_owned(),
        "session-token".to_owned(),
    );
    S3Config::from_source(&lookup(&environment)).expect("configuration with session token");
    environment.insert(S3Config::SESSION_TOKEN_ENV.to_owned(), String::new());
    assert!(
        S3Config::from_source(&lookup(&environment)).is_err(),
        "empty session token accepted"
    );
}

#[test]
fn building_the_adapter_performs_no_request() {
    let config = S3Config::new(
        // A port that is not listening: construction must not try to reach it.
        "http://127.0.0.1:9",
        "garage",
        "artifact-storage",
        S3Credentials::new(
            "GK0123456789abcdef",
            "0123456789abcdef0123456789abcdef",
            None,
        )
        .expect("credentials"),
    )
    .expect("configuration");
    let limits = StoreLimits::new(1 << 20, 1 << 10).expect("limits");
    let store = S3ObjectStore::new(config, limits).expect("adapter");
    assert_eq!(store.bucket(), "artifact-storage");
    let rendered = format!("{store:?}");
    assert!(
        !rendered.contains("0123456789abcdef0123456789abcdef"),
        "adapter debug output leaked the secret"
    );
    assert!(
        !rendered.contains("GK0123456789abcdef"),
        "adapter debug output leaked the access key identifier"
    );
}

#[test]
fn from_env_reports_missing_configuration_in_a_clean_environment() {
    let names = [
        S3Config::ENDPOINT_ENV,
        S3Config::REGION_ENV,
        S3Config::BUCKET_ENV,
        S3Config::ACCESS_KEY_ENV,
        S3Config::SECRET_KEY_ENV,
    ];
    if names.iter().any(|name| std::env::var(name).is_ok()) {
        // The assertions below describe a clean environment; the injectable
        // `from_source` tests cover configuration in every case.
        return;
    }
    let error = S3Config::from_env().expect_err("from_env succeeded without configuration");
    assert_eq!(error.code(), ErrorCode::Unavailable);
}
