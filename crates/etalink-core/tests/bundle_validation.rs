//! Bundle-validation negative and boundary cases (task B1).
//!
//! Every case asserts the exact error code from `docs/API_CONTRACT.md` section
//! 1.1, because the code is what a client acts on: `invalid_path`,
//! `invalid_manifest`, `invalid_request`, `limit_exceeded`, `unsupported`, and
//! `unavailable` (invalid configuration).
//!
//! The cases exercise the public entry points only:
//! [`validate_upload_request`], [`validate_bundle`], [`validate_manifest_document`],
//! [`validate_inventory`], and [`Limits::from_json`]. Successful validation is
//! not a security proof: it says the declared description is internally
//! consistent and inside the configured limits, nothing about the bytes that
//! arrive later, and nothing about a client's local file selection.

use std::fmt::Debug;

use etalink_core::{
    ArtifactInventory, ArtifactKind, ArtifactManifest, DeclaredFile, Error, ErrorCode, FileId,
    InventoryEntry, Limits, MediaType, Sha256Digest, approve_entrypoint_media_type,
    approve_media_type, parse_kind, validate_bundle, validate_inventory,
    validate_manifest_document, validate_upload_request,
};
use serde_json::json;

fn limits() -> Limits {
    Limits::conservative_defaults()
}

/// A valid, small configuration used to reach limit edges without large bodies.
fn small_limits() -> Limits {
    let limits = Limits {
        max_upload_bytes: 4_096,
        max_file_bytes: 2_048,
        max_files: 2,
        max_path_bytes: 64,
        max_manifest_bytes: 4_096,
        max_title_chars: 16,
        max_entrypoint_bytes: 32,
        max_range_bytes: 1_024,
        ..Limits::conservative_defaults()
    };
    limits.validate().unwrap();
    limits
}

fn manifest(kind: &str, entrypoint: Option<&str>) -> serde_json::Value {
    let mut value = json!({"schemaVersion": 1, "title": "t", "kind": kind});
    if let Some(entrypoint) = entrypoint {
        value["entrypoint"] = json!(entrypoint);
    }
    value
}

fn declared(files: &[(&str, u64)]) -> serde_json::Value {
    files
        .iter()
        .map(|(path, size)| json!({"path": path, "sizeBytes": size}))
        .collect()
}

fn request(manifest: &serde_json::Value, files: &serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(&json!({"manifest": manifest, "files": files})).unwrap()
}

fn web_request(entrypoint: &str, files: &[(&str, u64)]) -> Vec<u8> {
    request(&manifest("web", Some(entrypoint)), &declared(files))
}

fn refused(result: Result<impl Debug, Error>, expected: ErrorCode, label: &str) -> Error {
    match result {
        Ok(value) => panic!("{label}: accepted ({value:?})"),
        Err(error) => {
            assert_eq!(error.code(), expected, "{label}: {error}");
            error
        }
    }
}

fn code_of(body: &[u8], limits: &Limits) -> ErrorCode {
    validate_upload_request(body, limits)
        .expect_err("request was accepted")
        .code()
}

/// Every declared-path rejection asserts `invalid_path`.
fn path_code(path: &str) -> ErrorCode {
    code_of(&web_request("index.html", &[(path, 1)]), &limits())
}

#[test]
fn traversal_is_refused_without_normalization() {
    for path in ["../x", "a/../../x", "..", "a/..", "a/../b", "../"] {
        let error = refused(
            validate_upload_request(&web_request("index.html", &[(path, 1)]), &limits()),
            ErrorCode::InvalidPath,
            path,
        );
        assert!(error.to_string().contains(".."), "{error}");
    }
    // The entrypoint is subject to the same rules.
    refused(
        validate_upload_request(
            &web_request("../index.html", &[("index.html", 1)]),
            &limits(),
        ),
        ErrorCode::InvalidPath,
        "entrypoint traversal",
    );
}

#[test]
fn encoded_and_escaped_forms_are_refused() {
    for path in [
        "..%2fx",
        "%2e%2e%2fx",
        "a%2fb",
        "a%252fb",
        "%2E%2E/x",
        "a%b",
        "a:#b",
    ] {
        assert_eq!(path_code(path), ErrorCode::InvalidPath, "{path}");
    }
    // A JSON escape is decoded by the JSON decoder before the path rules run:
    // "\u002e\u002e/x" is traversal, and it is refused rather than rewritten.
    let body = br#"{"manifest":{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"index.html"},"files":[{"path":"\u002e\u002e/x","sizeBytes":1}]}"#;
    assert_eq!(code_of(body, &limits()), ErrorCode::InvalidPath);
    let escaped_nul = br#"{"manifest":{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"index.html"},"files":[{"path":"index\u0000.html","sizeBytes":1}]}"#;
    assert_eq!(code_of(escaped_nul, &limits()), ErrorCode::InvalidPath);
}

#[test]
fn absolute_and_platform_paths_are_refused() {
    for path in [
        "/etc/x",
        "/",
        "C:\\x",
        "C:/x",
        "c:x",
        "\\\\server\\share",
        "a\\b",
        "//server/share",
    ] {
        assert_eq!(path_code(path), ErrorCode::InvalidPath, "{path}");
    }
    refused(
        validate_upload_request(&web_request("/index.html", &[("index.html", 1)]), &limits()),
        ErrorCode::InvalidPath,
        "absolute entrypoint",
    );
}

#[test]
fn dot_and_empty_segments_are_refused() {
    for path in ["a/./b", "./a", "a/.", "a//b", "a/", "/a", "//a", ""] {
        assert_eq!(path_code(path), ErrorCode::InvalidPath, "{path}");
    }
}

#[test]
fn control_bytes_and_nul_are_refused() {
    for path in [
        "a\u{0}b",
        "a\u{7}b",
        "a\u{1f}b",
        "a\u{7f}b",
        "\u{0}",
        "a\nb",
        "a\tb",
        "caf\u{e9}.html",
        "a b",
        "\u{202e}html.txt",
        "a?b",
        "a#b",
        "a\"b",
        "a'b",
    ] {
        assert_eq!(path_code(path), ErrorCode::InvalidPath, "{path:?}");
    }
    // A raw control byte inside a JSON string is not valid JSON at all.
    let raw = b"{\"manifest\":{\"schemaVersion\":1,\"title\":\"t\",\"kind\":\"web\",\"entrypoint\":\"index.html\"},\"files\":[{\"path\":\"a\x00b\",\"sizeBytes\":1}]}";
    assert_eq!(code_of(raw, &limits()), ErrorCode::InvalidRequest);
    // A lone surrogate escape is not representable as UTF-8, so it is refused
    // during decoding instead of becoming U+FFFD.
    let surrogate = br#"{"manifest":{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"index.html"},"files":[{"path":"\ud800.html","sizeBytes":1}]}"#;
    assert_eq!(code_of(surrogate, &limits()), ErrorCode::InvalidRequest);
}

#[test]
fn duplicate_declared_names_are_refused() {
    for files in [
        &[("index.html", 1u64), ("index.html", 2u64)][..],
        &[("index.html", 1), ("INDEX.HTML", 2)][..],
        &[("a/b.js", 1), ("A/B.JS", 2)][..],
    ] {
        let body = request(&manifest("web", Some("index.html")), &declared(files));
        refused(
            validate_upload_request(&body, &limits()),
            ErrorCode::InvalidManifest,
            &format!("{files:?}"),
        );
    }
}

#[test]
fn over_long_paths_entrypoints_and_titles_exceed_limits() {
    let limits = small_limits();
    let at_path_limit = "p".repeat(limits.max_path_bytes as usize);
    validate_upload_request(
        &web_request(
            "index.html",
            &[("index.html", 1), (at_path_limit.as_str(), 1)],
        ),
        &limits,
    )
    .unwrap();
    let over_path_limit = "p".repeat(limits.max_path_bytes as usize + 1);
    refused(
        validate_upload_request(
            &web_request(
                "index.html",
                &[("index.html", 1), (over_path_limit.as_str(), 1)],
            ),
            &limits,
        ),
        ErrorCode::LimitExceeded,
        "path above maxPathBytes",
    );

    let over_entrypoint = "e".repeat(limits.max_entrypoint_bytes as usize + 1);
    let long_manifest = manifest("web", Some(&over_entrypoint));
    refused(
        validate_upload_request(
            &request(&long_manifest, &declared(&[("index.html", 1)])),
            &limits,
        ),
        ErrorCode::LimitExceeded,
        "entrypoint above maxEntrypointBytes",
    );

    let over_title = manifest("web", Some("index.html"));
    let mut long_title = over_title.clone();
    long_title["title"] = json!("t".repeat(limits.max_title_chars as usize + 1));
    refused(
        validate_upload_request(
            &request(&long_title, &declared(&[("index.html", 1)])),
            &limits,
        ),
        ErrorCode::LimitExceeded,
        "title above maxTitleChars",
    );
    let mut at_title = over_title;
    at_title["title"] = json!("t".repeat(limits.max_title_chars as usize));
    validate_upload_request(
        &request(&at_title, &declared(&[("index.html", 1)])),
        &limits,
    )
    .unwrap();

    let mut at_limit = small_limits();
    at_limit.max_manifest_bytes = 64;
    let ok_manifest = manifest("web", Some("index.html"));
    let document = serde_json::to_vec(&ok_manifest).unwrap();
    refused(
        validate_manifest_document(&document, &at_limit),
        ErrorCode::LimitExceeded,
        "manifest above maxManifestBytes",
    );
    // The bound applies to the manifest member of a request body too.
    let padded = request(
        &json!({"schemaVersion": 1, "title": "t", "kind": "web", "entrypoint": "index.html"}),
        &declared(&[("index.html", 1)]),
    );
    refused(
        validate_upload_request(&padded, &at_limit),
        ErrorCode::LimitExceeded,
        "request manifest member above maxManifestBytes",
    );
    validate_manifest_document(&document, &Limits::conservative_defaults()).unwrap();
}

#[test]
fn entrypoint_must_be_present_and_declared() {
    let files = declared(&[("index.html", 1)]);
    for kind in ["web", "media"] {
        refused(
            validate_upload_request(&request(&manifest(kind, None), &files), &limits()),
            ErrorCode::InvalidManifest,
            &format!("{kind} without entrypoint"),
        );
    }
    refused(
        validate_upload_request(
            &request(&manifest("file", Some("index.html")), &files),
            &limits(),
        ),
        ErrorCode::InvalidManifest,
        "file kind with entrypoint",
    );
    refused(
        validate_upload_request(&web_request("other.html", &[("index.html", 1)]), &limits()),
        ErrorCode::InvalidManifest,
        "entrypoint not declared",
    );
    refused(
        validate_upload_request(&web_request("index.html", &[]), &limits()),
        ErrorCode::InvalidManifest,
        "empty declared file set",
    );
}

#[test]
fn declared_sizes_must_be_positive_and_within_each_ceiling() {
    let limits = small_limits();
    refused(
        validate_upload_request(&web_request("index.html", &[("index.html", 0)]), &limits),
        ErrorCode::InvalidManifest,
        "zero declared size",
    );
    for body in [
        br#"{"manifest":{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"index.html"},"files":[{"path":"index.html","sizeBytes":-1}]}"#.to_vec(),
        br#"{"manifest":{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"index.html"},"files":[{"path":"index.html","sizeBytes":1.5}]}"#.to_vec(),
        br#"{"manifest":{"schemaVersion":1,"title":"t","kind":"web","entrypoint":"index.html"},"files":[{"path":"index.html","sizeBytes":"1"}]}"#.to_vec(),
    ] {
        let error = refused(
            validate_upload_request(&body, &limits),
            ErrorCode::InvalidRequest,
            "malformed declared size",
        );
        assert!(error.to_string().contains("decode"), "{error}");
    }

    let defaults = Limits::conservative_defaults(); // maxFileBytes and maxUploadBytes are 1 GiB
    refused(
        validate_upload_request(
            &web_request("index.html", &[("index.html", defaults.max_file_bytes + 1)]),
            &defaults,
        ),
        ErrorCode::LimitExceeded,
        "file above maxFileBytes",
    );
    validate_upload_request(
        &web_request("index.html", &[("index.html", defaults.max_file_bytes)]),
        &defaults,
    )
    .unwrap();

    let base = small_limits();
    let over_total = Limits {
        max_files: 4,
        max_file_bytes: 2_048,
        max_manifest_bytes: 2_048,
        max_upload_bytes: 2_048,
        ..base
    };
    over_total.validate().unwrap();
    let files = declared(&[("a.bin", 1_000), ("b.bin", 1_000), ("c.bin", 100)]);
    let media = manifest("media", Some("a.bin"));
    refused(
        validate_upload_request(&request(&media, &files), &over_total),
        ErrorCode::LimitExceeded,
        "total above maxUploadBytes",
    );
    let exact = declared(&[("a.bin", 1_000), ("b.bin", 1_000), ("c.bin", 48)]);
    validate_upload_request(&request(&media, &exact), &over_total).unwrap();
}

#[test]
fn file_count_is_bounded() {
    let limits = small_limits();
    let three = declared(&[("a.txt", 1), ("b.txt", 1), ("c.txt", 1)]);
    refused(
        validate_upload_request(&request(&manifest("file", None), &three), &limits),
        ErrorCode::LimitExceeded,
        "three files above maxFiles",
    );
    let two = declared(&[("a.txt", 1), ("b.txt", 1)]);
    validate_upload_request(&request(&manifest("file", None), &two), &limits).unwrap();
}

#[test]
fn unknown_members_are_refused() {
    let files = declared(&[("index.html", 1)]);
    let mut with_policy = manifest("web", Some("index.html"));
    with_policy["access"] = json!("public");
    refused(
        validate_upload_request(&request(&with_policy, &files), &limits()),
        ErrorCode::InvalidManifest,
        "unknown manifest member",
    );
    let mut with_storage = manifest("web", Some("index.html"));
    with_storage["storageUrl"] = json!("s3://elsewhere/bucket");
    refused(
        validate_upload_request(&request(&with_storage, &files), &limits()),
        ErrorCode::InvalidManifest,
        "unknown policy-affecting manifest member",
    );
    refused(
        validate_upload_request(
            &serde_json::to_vec(&json!({
                "manifest": manifest("web", Some("index.html")),
                "files": files,
                "namespace": "other",
            }))
            .unwrap(),
            &limits(),
        ),
        ErrorCode::InvalidRequest,
        "unknown request member",
    );
    refused(
        validate_upload_request(
            &serde_json::to_vec(&json!({
                "manifest": manifest("web", Some("index.html")),
                "files": [{"path": "index.html", "sizeBytes": 1, "mediaType": "text/html"}],
            }))
            .unwrap(),
            &limits(),
        ),
        ErrorCode::InvalidRequest,
        "client-supplied media type",
    );
    refused(
        validate_upload_request(
            &serde_json::to_vec(&json!({"files": files})).unwrap(),
            &limits(),
        ),
        ErrorCode::InvalidRequest,
        "missing manifest",
    );
    refused(
        validate_upload_request(&b"[]"[..], &limits()),
        ErrorCode::InvalidRequest,
        "array body",
    );
}

#[test]
fn unsupported_kinds_are_never_downgraded() {
    for kind in ["wasm", "WEB", "Web", "File", "archive", ""] {
        let body = request(
            &manifest(kind, Some("index.html")),
            &declared(&[("index.html", 1)]),
        );
        let error = refused(
            validate_upload_request(&body, &limits()),
            ErrorCode::Unsupported,
            kind,
        );
        assert!(error.to_string().contains("artifact kind"), "{error}");
    }
    for kind in ["wasm", "WEB"] {
        assert_eq!(parse_kind(kind).unwrap_err().code(), ErrorCode::Unsupported);
    }
    for (text, expected) in [
        ("web", ArtifactKind::Web),
        ("media", ArtifactKind::Media),
        ("file", ArtifactKind::File),
    ] {
        assert_eq!(parse_kind(text).unwrap(), expected);
    }
}

#[test]
fn schema_version_must_be_one() {
    for version in [json!(0), json!(2), json!("1")] {
        let mut document = manifest("file", None);
        document["schemaVersion"] = version.clone();
        refused(
            validate_upload_request(&request(&document, &declared(&[("a.bin", 1)])), &limits()),
            ErrorCode::InvalidManifest,
            &format!("schemaVersion {version}"),
        );
    }
    let mut missing = manifest("file", None);
    missing.as_object_mut().unwrap().remove("schemaVersion");
    refused(
        validate_upload_request(&request(&missing, &declared(&[("a.bin", 1)])), &limits()),
        ErrorCode::InvalidManifest,
        "missing schemaVersion",
    );
    refused(
        validate_manifest_document(b"not json", &limits()),
        ErrorCode::InvalidManifest,
        "non-JSON manifest document",
    );
}

#[test]
fn reserved_namespace_paths_are_refused() {
    for path in [
        "_activate",
        "_activate/index.html",
        "_activate.js",
        "_anything/else",
        ".well-known/security.txt",
        ".hidden",
        ".Activate/x",
    ] {
        assert_eq!(path_code(path), ErrorCode::InvalidPath, "{path}");
    }
    // Only the first segment is reserved.
    validate_upload_request(
        &web_request(
            "index.html",
            &[("index.html", 1), ("assets/_activate.js", 2)],
        ),
        &limits(),
    )
    .unwrap();
}

fn inventory_entry(path: &str, size_bytes: u64, id: char, media_type: &str) -> InventoryEntry {
    InventoryEntry {
        file_id: FileId::parse(&format!("fl_{}", id.to_string().repeat(32))).unwrap(),
        path: path.to_owned(),
        size_bytes,
        sha256: Sha256Digest::from_bytes([0x5a; 32]),
        media_type: MediaType::parse(media_type).unwrap(),
    }
}

#[test]
fn inventory_duplicate_identifiers_and_paths_are_refused() {
    let limits = limits();
    let duplicate_id = ArtifactInventory::new(vec![
        inventory_entry("index.html", 1, 'a', "text/html"),
        inventory_entry("other.html", 1, 'a', "text/html"),
    ]);
    refused(
        validate_inventory(ArtifactKind::Web, &duplicate_id, &limits),
        ErrorCode::InvalidManifest,
        "duplicate fileId",
    );

    let duplicate_path = ArtifactInventory::new(vec![
        inventory_entry("index.html", 1, 'a', "text/html"),
        inventory_entry("index.html", 1, 'b', "text/html"),
    ]);
    refused(
        validate_inventory(ArtifactKind::Web, &duplicate_path, &limits),
        ErrorCode::InvalidManifest,
        "duplicate path",
    );

    let case_folded_path = ArtifactInventory::new(vec![
        inventory_entry("index.html", 1, 'a', "text/html"),
        inventory_entry("INDEX.HTML", 1, 'b', "text/html"),
    ]);
    refused(
        validate_inventory(ArtifactKind::Web, &case_folded_path, &limits),
        ErrorCode::InvalidManifest,
        "case-folded duplicate path",
    );

    let traversal = ArtifactInventory::new(vec![inventory_entry("../a", 1, 'a', "text/html")]);
    refused(
        validate_inventory(ArtifactKind::Web, &traversal, &limits),
        ErrorCode::InvalidPath,
        "inventory traversal path",
    );

    let valid = ArtifactInventory::new(vec![
        inventory_entry("index.html", 1, 'a', "text/html"),
        inventory_entry("assets/app.js", 2, 'b', "text/javascript"),
    ]);
    validate_inventory(ArtifactKind::Web, &valid, &limits).unwrap();
}

#[test]
fn media_types_are_approved_per_kind_without_extension_guessing() {
    for (kind, media_type) in [
        (ArtifactKind::Web, "text/html"),
        (ArtifactKind::Web, "image/png"),
        (ArtifactKind::Web, "application/wasm"),
        (ArtifactKind::Web, "image/svg+xml"),
        (ArtifactKind::Media, "video/mp4"),
        (ArtifactKind::File, "application/octet-stream"),
    ] {
        approve_media_type(kind, &MediaType::parse(media_type).unwrap()).unwrap();
    }
    for (kind, media_type) in [
        (ArtifactKind::Web, "application/octet-stream"),
        (ArtifactKind::Web, "application/xml"),
        (ArtifactKind::Media, "image/svg+xml"),
        (ArtifactKind::Media, "application/wasm"),
        (ArtifactKind::Media, "text/html"),
        (ArtifactKind::File, "text/html"),
    ] {
        refused(
            approve_media_type(kind, &MediaType::parse(media_type).unwrap()),
            ErrorCode::Unsupported,
            &format!("{kind:?} {media_type}"),
        );
    }
    // A path that looks like HTML does not make an unapproved detected type
    // acceptable, and the entrypoint has a stricter rule than its siblings.
    let web_with_octet_stream = ArtifactInventory::new(vec![inventory_entry(
        "index.html",
        1,
        'a',
        "application/octet-stream",
    )]);
    refused(
        validate_inventory(ArtifactKind::Web, &web_with_octet_stream, &limits()),
        ErrorCode::Unsupported,
        "html path with binary media type",
    );
    approve_entrypoint_media_type(ArtifactKind::Web, &MediaType::parse("text/html").unwrap())
        .unwrap();
    refused(
        approve_entrypoint_media_type(
            ArtifactKind::Web,
            &MediaType::parse("image/svg+xml").unwrap(),
        ),
        ErrorCode::Unsupported,
        "an svg web entrypoint",
    );
    refused(
        approve_entrypoint_media_type(ArtifactKind::Web, &MediaType::parse("image/png").unwrap()),
        ErrorCode::Unsupported,
        "web entrypoint that is not html",
    );
}

#[test]
fn limits_configuration_is_typed_and_never_clamped() {
    let defaults = limits();
    assert_eq!(
        Limits::from_json(&serde_json::to_vec(&defaults).unwrap()).unwrap(),
        defaults
    );

    let rejected: Vec<(&str, serde_json::Value)> = vec![
        ("zero", json!(0)),
        ("negative", json!(-1)),
        (
            "above ceiling",
            json!(Limits::ABSOLUTE_CEILING.max_upload_bytes + 1),
        ),
    ];
    for (label, value) in rejected {
        let mut document = serde_json::to_value(defaults).unwrap();
        document["maxUploadBytes"] = value;
        let bytes = serde_json::to_vec(&document).unwrap();
        let error = refused(Limits::from_json(&bytes), ErrorCode::Unavailable, label);
        assert!(
            error.to_string().contains("invalid configuration"),
            "{error}"
        );
    }

    let mut relational = serde_json::to_value(defaults).unwrap();
    relational["maxFileBytes"] = json!(defaults.max_upload_bytes + 1);
    refused(
        Limits::from_json(&serde_json::to_vec(&relational).unwrap()),
        ErrorCode::Unavailable,
        "maxFileBytes above maxUploadBytes",
    );

    let mut unknown = serde_json::to_value(defaults).unwrap();
    unknown["maxEverythingBytes"] = json!(1);
    refused(
        Limits::from_json(&serde_json::to_vec(&unknown).unwrap()),
        ErrorCode::Unavailable,
        "unknown configuration member",
    );

    // Typed violations from the in-process constructor too: a `validate()`
    // failure must be refused, never clamped to a permissive value.
    let zero = Limits {
        max_files: 0,
        ..defaults
    };
    refused(zero.validate(), ErrorCode::Unavailable, "zero maxFiles");
    let permissive = Limits {
        max_path_bytes: Limits::ABSOLUTE_CEILING.max_path_bytes + 1,
        ..defaults
    };
    refused(
        permissive.validate(),
        ErrorCode::Unavailable,
        "maxPathBytes above ceiling",
    );
    let inconsistent = Limits {
        max_entrypoint_bytes: defaults.max_path_bytes + 1,
        ..defaults
    };
    refused(
        inconsistent.validate(),
        ErrorCode::Unavailable,
        "maxEntrypointBytes above maxPathBytes",
    );
}

#[test]
fn canonical_paths_are_accepted_unchanged() {
    for accepted in [
        "index.html",
        "assets/app.js",
        "a.b/c-d_e~f.txt",
        "A/B/C.TXT",
        "0",
    ] {
        let bundle = validate_upload_request(
            &request(&manifest("file", None), &declared(&[(accepted, 1)])),
            &limits(),
        )
        .unwrap_or_else(|error| panic!("{accepted}: {error}"));
        assert_eq!(bundle.files()[0].path().as_str(), accepted);
    }
    // Only the first segment is reserved.
    validate_upload_request(
        &request(&manifest("file", None), &declared(&[("assets/.hidden", 1)])),
        &limits(),
    )
    .unwrap();
}

#[test]
fn valid_bundles_are_accepted_with_their_declared_shape() {
    let limits = limits();

    let web = validate_upload_request(
        &web_request(
            "index.html",
            &[("index.html", 4_096), ("assets/app.js", 8_192)],
        ),
        &limits,
    )
    .unwrap();
    assert_eq!(web.manifest().kind, ArtifactKind::Web);
    assert_eq!(web.manifest().entrypoint.as_deref(), Some("index.html"));
    assert_eq!(web.files().len(), 2);
    assert_eq!(web.files()[0].path().as_str(), "index.html");
    assert_eq!(web.files()[0].size_bytes(), 4_096);
    assert_eq!(web.total_bytes(), 12_288);

    let media = validate_upload_request(
        &request(
            &manifest("media", Some("clip.mp4")),
            &declared(&[("clip.mp4", 1_024)]),
        ),
        &limits,
    )
    .unwrap();
    assert_eq!(media.manifest().kind, ArtifactKind::Media);

    let file = validate_upload_request(
        &request(&manifest("file", None), &declared(&[("report.pdf", 10)])),
        &limits,
    )
    .unwrap();
    assert_eq!(file.manifest().kind, ArtifactKind::File);
    assert_eq!(file.manifest().entrypoint, None);

    // The same request through the typed entry point.
    let decoded = ArtifactManifest {
        schema_version: 1,
        title: "t".to_owned(),
        kind: ArtifactKind::Web,
        entrypoint: Some("index.html".to_owned()),
        description: None,
        preview_image: None,
        presentation_profile: None,
    };
    let declared_files = vec![
        DeclaredFile {
            path: "index.html".to_owned(),
            size_bytes: 4_096,
        },
        DeclaredFile {
            path: "assets/app.js".to_owned(),
            size_bytes: 8_192,
        },
    ];
    let validated = validate_bundle(&decoded, &declared_files, &limits).unwrap();
    assert_eq!(validated.total_bytes(), 12_288);

    // A manifest document on its own, as the CLI would produce it.
    let document = br#"{
        "schemaVersion": 1,
        "title": "Physics demo",
        "kind": "web",
        "entrypoint": "index.html"
    }"#;
    let parsed = validate_manifest_document(document, &limits).unwrap();
    assert_eq!(parsed.schema_version, 1);
    assert_eq!(parsed.kind, ArtifactKind::Web);
}
