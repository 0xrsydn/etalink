//! The `presentationProfile` manifest member and the media allowlist it
//! selects, through the public validation entry points.

use etalink_core::{
    ArtifactKind, ArtifactManifest, CapabilitiesResponse, ErrorCode, Limits, MediaType,
    PresentationProfile, approve_media_type, approve_media_type_in_profile,
    validate_manifest_document, validate_upload_request,
};

fn limits() -> Limits {
    Limits::conservative_defaults()
}

fn manifest(kind: &str, profile: Option<&str>) -> String {
    let entrypoint = match kind {
        "file" => String::new(),
        _ => r#","entrypoint":"index.html""#.to_owned(),
    };
    let profile = profile
        .map(|profile| format!(r#","presentationProfile":{}"#, serde_json::json!(profile)))
        .unwrap_or_default();
    format!(r#"{{"schemaVersion":1,"title":"t","kind":"{kind}"{entrypoint}{profile}}}"#)
}

#[test]
fn a_known_profile_is_decoded_for_a_web_bundle() {
    let decoded = validate_manifest_document(
        manifest("web", Some("data-viewer-v1")).as_bytes(),
        &limits(),
    )
    .unwrap();
    assert_eq!(
        decoded.presentation_profile,
        Some(PresentationProfile::DataViewerV1)
    );
    // The committed form carries the member under its wire name.
    let json = serde_json::to_value(&decoded).unwrap();
    assert_eq!(json["presentationProfile"], "data-viewer-v1");
}

#[test]
fn a_manifest_without_the_member_is_unchanged() {
    let decoded = validate_manifest_document(manifest("web", None).as_bytes(), &limits()).unwrap();
    assert_eq!(decoded.presentation_profile, None);
    let json = serde_json::to_value(&decoded).unwrap();
    assert!(
        json.get("presentationProfile").is_none(),
        "an absent profile must not be serialized: {json}"
    );
    // A stored manifest from before profiles decodes to the default profile.
    let stored: ArtifactManifest = serde_json::from_str(
        r#"{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"index.html"}"#,
    )
    .unwrap();
    assert_eq!(stored.presentation_profile, None);
}

#[test]
fn unknown_profiles_are_unsupported_and_never_downgraded() {
    for profile in [
        "data-viewer-v2",
        "Data-Viewer-V1",
        "",
        "default",
        "data-viewer",
    ] {
        let error =
            validate_manifest_document(manifest("web", Some(profile)).as_bytes(), &limits())
                .unwrap_err();
        assert_eq!(error.code(), ErrorCode::Unsupported, "{profile:?}: {error}");
    }
    for document in [
        r#"{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"index.html","presentationProfile":1}"#,
        r#"{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"index.html","presentationProfile":["data-viewer-v1"]}"#,
        r#"{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"index.html","presentation_profile":"data-viewer-v1"}"#,
    ] {
        let error = validate_manifest_document(document.as_bytes(), &limits()).unwrap_err();
        assert_eq!(
            error.code(),
            ErrorCode::InvalidManifest,
            "{document}: {error}"
        );
    }
}

#[test]
fn a_null_profile_is_the_default_profile_like_other_optional_members() {
    // `null` reads as an absent member, as for `description` and
    // `previewImage`; it selects the default profile, never a permissive one.
    let decoded = validate_manifest_document(
        br#"{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"index.html","presentationProfile":null}"#,
        &limits(),
    )
    .unwrap();
    assert_eq!(decoded.presentation_profile, None);
}

#[test]
fn the_profile_is_refused_for_kinds_it_does_not_name() {
    for kind in ["media", "file"] {
        let error = validate_manifest_document(
            manifest(kind, Some("data-viewer-v1")).as_bytes(),
            &limits(),
        )
        .unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidManifest, "{kind}: {error}");
    }
}

#[test]
fn upload_requests_carry_the_profile() {
    let body = format!(
        r#"{{"manifest":{},"files":[{{"path":"index.html","sizeBytes":10}},{{"path":"data/x.parquet","sizeBytes":20}}]}}"#,
        manifest("web", Some("data-viewer-v1"))
    );
    let bundle = validate_upload_request(body.as_bytes(), &limits()).unwrap();
    assert_eq!(
        bundle.manifest().presentation_profile,
        Some(PresentationProfile::DataViewerV1)
    );
}

#[test]
fn parquet_is_approved_only_for_a_web_bundle_in_the_data_viewer_profile() {
    let parquet = MediaType::parse("application/vnd.apache.parquet").unwrap();
    let profile = Some(PresentationProfile::DataViewerV1);
    approve_media_type_in_profile(ArtifactKind::Web, profile, &parquet).unwrap();
    for (kind, profile) in [
        (ArtifactKind::Web, None),
        (ArtifactKind::Media, None),
        (ArtifactKind::Media, profile),
        (ArtifactKind::File, profile),
    ] {
        assert_eq!(
            approve_media_type_in_profile(kind, profile, &parquet)
                .unwrap_err()
                .code(),
            ErrorCode::Unsupported,
            "{kind:?} {profile:?}"
        );
    }
    assert_eq!(
        approve_media_type(ArtifactKind::Web, &parquet)
            .unwrap_err()
            .code(),
        ErrorCode::Unsupported
    );
    // The profile adds a type and removes none.
    for media_type in [
        "text/html",
        "text/javascript",
        "application/json",
        "application/wasm",
        "font/woff2",
    ] {
        approve_media_type_in_profile(
            ArtifactKind::Web,
            profile,
            &MediaType::parse(media_type).unwrap(),
        )
        .unwrap();
    }
    // Opaque bytes and other refused types stay refused.
    for media_type in [
        "application/octet-stream",
        "application/xml",
        "application/pdf",
    ] {
        assert_eq!(
            approve_media_type_in_profile(
                ArtifactKind::Web,
                profile,
                &MediaType::parse(media_type).unwrap()
            )
            .unwrap_err()
            .code(),
            ErrorCode::Unsupported,
            "{media_type}"
        );
    }
}

#[test]
fn a_capability_report_with_unknown_profiles_and_kinds_stays_readable() {
    let text = r#"{"schemaVersion":1,
        "build":{"name":"etalink-server","version":"9.0.0"},
        "wireSchemaVersions":[1],"manifestSchemaVersions":[1],
        "presentationProfiles":[
            {"name":"data-viewer-v2","kinds":["notebook"],"dataMediaTypes":["application/x-future"]},
            {"name":"data-viewer-v1","kinds":["web"],"dataMediaTypes":["application/vnd.apache.parquet"]}],
        "publicViewer":true,
        "limits":{"maxUploadBytes":1,"maxFileBytes":1,"maxFiles":1,"maxPathBytes":1,
            "maxManifestBytes":1,"maxRangeBytes":1,"maxUploadDurationSeconds":1}}"#;
    let report: CapabilitiesResponse = serde_json::from_str(text).unwrap();
    assert!(report.offers(PresentationProfile::DataViewerV1));
    assert_eq!(report.presentation_profiles[0].name, "data-viewer-v2");

    let only_future = text.replace(r#""data-viewer-v1","kinds""#, r#""data-viewer-v3","kinds""#);
    let report: CapabilitiesResponse = serde_json::from_str(&only_future).unwrap();
    assert!(!report.offers(PresentationProfile::DataViewerV1));
}
