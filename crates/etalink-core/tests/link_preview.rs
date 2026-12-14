//! Link preview manifest members: `description` and `previewImage`.

use etalink_core::{
    ArtifactKind, ArtifactManifest, ErrorCode, Limits, MAX_DESCRIPTION_CHARS, MediaType,
    approve_preview_image_media_type, validate_description, validate_manifest_document,
    validate_upload_request,
};
use serde_json::json;

fn limits() -> Limits {
    Limits::conservative_defaults()
}

fn document(extra: serde_json::Value, kind: &str) -> Vec<u8> {
    let mut value = json!({"schemaVersion": 1, "title": "t", "kind": kind});
    if kind != "file" {
        value["entrypoint"] = json!("index.html");
    }
    for (key, member) in extra.as_object().unwrap() {
        value[key] = member.clone();
    }
    serde_json::to_vec(&value).unwrap()
}

fn code(result: Result<impl std::fmt::Debug, etalink_core::Error>) -> ErrorCode {
    result.expect_err("accepted").code()
}

#[test]
fn description_bounds_count_characters_not_bytes() {
    validate_description("x").unwrap();
    validate_description(&"é".repeat(MAX_DESCRIPTION_CHARS)).unwrap();
    validate_description(&"日".repeat(MAX_DESCRIPTION_CHARS)).unwrap();
    assert_eq!(MAX_DESCRIPTION_CHARS, 300);
    assert_eq!(
        code(validate_description(&"é".repeat(MAX_DESCRIPTION_CHARS + 1))),
        ErrorCode::LimitExceeded
    );
    assert_eq!(
        code(validate_description(&"a".repeat(301))),
        ErrorCode::LimitExceeded
    );
    for rejected in ["", "a\u{0}b", "a\nb", "a\tb", "a\u{7f}b", "a\u{85}b"] {
        assert_eq!(
            code(validate_description(rejected)),
            ErrorCode::InvalidManifest,
            "{rejected:?}"
        );
    }
    // Never trimmed or rewritten.
    validate_description("  padded  ").unwrap();
}

#[test]
fn the_members_round_trip_and_are_omitted_when_absent() {
    let with = validate_manifest_document(
        &document(
            json!({"description": "About", "previewImage": "card.png"}),
            "web",
        ),
        &limits(),
    )
    .unwrap();
    assert_eq!(with.description.as_deref(), Some("About"));
    assert_eq!(with.preview_image.as_deref(), Some("card.png"));
    let wire = serde_json::to_value(&with).unwrap();
    assert_eq!(wire["description"], "About");
    assert_eq!(wire["previewImage"], "card.png");
    let back: ArtifactManifest = serde_json::from_value(wire).unwrap();
    assert_eq!(back, with);

    let without = validate_manifest_document(&document(json!({}), "web"), &limits()).unwrap();
    assert_eq!(without.description, None);
    assert_eq!(without.preview_image, None);
    let wire = serde_json::to_value(&without).unwrap();
    assert!(wire.get("description").is_none());
    assert!(wire.get("previewImage").is_none());
    assert!(wire.get("preview_image").is_none());
    let back: ArtifactManifest = serde_json::from_value(wire).unwrap();
    assert_eq!(back, without);
}

#[test]
fn unknown_members_and_snake_case_spellings_stay_rejected() {
    for extra in [
        json!({"unknown": 1}),
        json!({"preview_image": "card.png"}),
        json!({"previewImageUrl": "https://x"}),
        json!({"description": 5}),
        json!({"previewImage": 5}),
    ] {
        assert_eq!(
            code(validate_manifest_document(
                &document(extra.clone(), "web"),
                &limits()
            )),
            ErrorCode::InvalidManifest,
            "{extra}"
        );
    }
}

#[test]
fn manifest_validation_applies_the_description_rules() {
    for (description, expected) in [
        ("", ErrorCode::InvalidManifest),
        ("a\u{1b}b", ErrorCode::InvalidManifest),
        (&"é".repeat(301), ErrorCode::LimitExceeded),
    ] {
        assert_eq!(
            code(validate_manifest_document(
                &document(json!({"description": description}), "web"),
                &limits()
            )),
            expected
        );
    }
    validate_manifest_document(
        &document(json!({"description": "é".repeat(300)}), "media"),
        &limits(),
    )
    .unwrap();
}

#[test]
fn a_preview_image_is_refused_for_kind_file() {
    let error = validate_manifest_document(
        &document(json!({"previewImage": "card.png"}), "file"),
        &limits(),
    )
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::InvalidManifest);
    // The description alone is fine for a file.
    let manifest = validate_manifest_document(
        &document(json!({"description": "A report"}), "file"),
        &limits(),
    )
    .unwrap();
    assert_eq!(manifest.kind, ArtifactKind::File);
}

#[test]
fn non_canonical_preview_paths_are_refused_not_normalized() {
    for path in [
        "../x.png",
        "/x.png",
        "a//b.png",
        "",
        "./x.png",
        "a/./b.png",
        "a/",
        "a\\b.png",
        "_activate/x.png",
        ".hidden/x.png",
    ] {
        let result =
            validate_manifest_document(&document(json!({"previewImage": path}), "web"), &limits());
        assert!(result.is_err(), "{path:?} was accepted");
    }
    let error = validate_manifest_document(
        &document(json!({"previewImage": "../x.png"}), "web"),
        &limits(),
    )
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::InvalidPath);
}

fn upload(preview: &str, files: &[&str]) -> Vec<u8> {
    let files: Vec<_> = files
        .iter()
        .map(|path| json!({"path": path, "sizeBytes": 10}))
        .collect();
    serde_json::to_vec(&json!({
        "manifest": {
            "schemaVersion": 1, "title": "t", "kind": "web",
            "entrypoint": "index.html", "previewImage": preview,
        },
        "files": files,
    }))
    .unwrap()
}

#[test]
fn the_preview_image_must_be_one_of_the_declared_files() {
    let bundle =
        validate_upload_request(&upload("card.png", &["index.html", "card.png"]), &limits())
            .unwrap();
    assert_eq!(bundle.manifest().preview_image.as_deref(), Some("card.png"));

    for preview in ["missing.png", "Card.png", "assets/card.png"] {
        let error =
            validate_upload_request(&upload(preview, &["index.html", "card.png"]), &limits())
                .unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidManifest, "{preview}");
    }
}

#[test]
fn the_preview_image_media_type_is_exactly_png_or_jpeg() {
    for accepted in ["image/png", "image/jpeg"] {
        approve_preview_image_media_type(&MediaType::parse(accepted).unwrap()).unwrap();
    }
    for rejected in [
        "image/gif",
        "image/webp",
        "image/avif",
        "image/svg+xml",
        "text/html",
        "application/octet-stream",
        "video/mp4",
    ] {
        assert_eq!(
            code(approve_preview_image_media_type(
                &MediaType::parse(rejected).unwrap()
            )),
            ErrorCode::InvalidManifest,
            "{rejected}"
        );
    }
}
