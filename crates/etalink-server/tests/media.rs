//! Media-type policy at the HTTP boundary.
//!
//! The type recorded with a stored file must come from the bytes the server
//! received, and the artifact kind decides whether that type may be committed.
//! These tests exercise the three outcomes through the real router, the real
//! SQLite store, and the real filesystem object store:
//!
//! - a content-proven type that the kind allows is recorded and committed;
//! - a content-proven type the kind refuses (an XML document in a `web` bundle,
//!   text in a `media` bundle) fails the transfer with `501 unsupported` and
//!   leaves nothing readable;
//! - content the server cannot interpret is opaque bytes: a `file` artifact
//!   accepts it, and `web`/`media` refuse it rather than guessing.
//!
//! What is *not* asserted here is that a browser agrees with a recorded type.
//! Nothing in this build serves a private download inline.

mod support;

use axum::http::{StatusCode, header};
use etalink_core::Scope;
use support::{
    DATA_JSON, INDEX_HTML, PNG, Published, TestCredential, TestServer, WASM, upload_body,
};

/// An SVG image that carries a script, a style, and a link.
const SVG: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 1 1\">\
    <title>chart</title><style>rect{fill:red}</style>\
    <script>fetch('/v1/artifacts')</script><a href=\"#x\"><rect width=\"1\" height=\"1\"/></a></svg>";

/// The head of a zip archive (a NumPy `.npz`).
const ZIP: &[u8] = b"PK\x03\x04-\x00\x00\x00\x00\x00\x00\x00!\x00slot.npy";

/// The head of an ONNX model exported by PyTorch.
const ONNX: &[u8] = b"\x08\x08\x12\x07pytorch\x1a\x062.14.1:\x00\x00";

/// The head of a GGUF model.
const GGUF: &[u8] = b"GGUF\x03\x00\x00\x00\x2a\x00\x00\x00\x00\x00\x00\x00";

/// The head of a PMTiles v3 tile archive.
const PMTILES: &[u8] = b"PMTiles\x03\x7f\x00\x00\x00\x00\x00\x00\x00";

/// A server and a credential holding every private scope in `owner-a`.
async fn owner() -> (TestServer, TestCredential) {
    let server = TestServer::start().await;
    let owner = server
        .credential(
            "owner-a",
            &[Scope::Upload, Scope::ReadPrivate, Scope::Delete],
        )
        .await;
    (server, owner)
}

/// One declared file of a reservation, as the reservation reported it.
struct Declared {
    upload_id: String,
    file_id: String,
}

/// Creates one reservation for a manifest of the given kind.
async fn reserve(
    server: &TestServer,
    owner: &TestCredential,
    key: &str,
    kind: &str,
    entrypoint: Option<&str>,
    path: &str,
    size_bytes: u64,
) -> Declared {
    let body = upload_body(
        &support::manifest(kind, "fixture", entrypoint),
        &[(path, size_bytes)],
    );
    let created = server.create_upload(owner, key, &body).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let created = created.json();
    Declared {
        upload_id: created["uploadId"].as_str().unwrap().to_owned(),
        file_id: created["files"][0]["fileId"].as_str().unwrap().to_owned(),
    }
}

/// Uploads one file and requires the store to refuse its media type.
async fn refuse(
    server: &TestServer,
    owner: &TestCredential,
    declared: &Declared,
    content: &[u8],
    label: &str,
) {
    let response = server
        .put_file(owner, &declared.upload_id, &declared.file_id, content)
        .await;
    assert_eq!(
        response.status,
        StatusCode::NOT_IMPLEMENTED,
        "{label}: {}",
        response.text()
    );
    assert_eq!(response.error_code(), "unsupported", "{label}");

    // Nothing was recorded, so the reservation still reports no stored file and
    // the bytes left no readable state behind.
    let status = server
        .get(&format!("/v1/uploads/{}", declared.upload_id), Some(owner))
        .await;
    assert_eq!(status.status, StatusCode::OK);
    assert!(
        status.json()["storedFiles"].as_array().unwrap().is_empty(),
        "{label}: a refused type was recorded anyway: {}",
        status.text()
    );
}

/// Publishes one single-file bundle of the given kind and returns it.
async fn publish_one(
    server: &TestServer,
    owner: &TestCredential,
    key: &str,
    kind: &str,
    path: &str,
    content: &[u8],
) -> Published {
    let declared = reserve(
        server,
        owner,
        key,
        kind,
        (kind != "file").then_some(path),
        path,
        content.len() as u64,
    )
    .await;
    let stored = server
        .put_file(owner, &declared.upload_id, &declared.file_id, content)
        .await;
    assert_eq!(stored.status, StatusCode::OK, "{}", stored.text());
    let finalized = server.finalize(owner, &declared.upload_id).await;
    assert_eq!(finalized.status, StatusCode::OK, "{}", finalized.text());
    let finalized = finalized.json();
    Published {
        upload_id: declared.upload_id,
        artifact_id: finalized["artifactId"].as_str().unwrap().to_owned(),
        version_id: finalized["versionId"].as_str().unwrap().to_owned(),
        file_ids: vec![declared.file_id],
    }
}

/// The `mediaType` the committed inventory recorded for one file.
async fn recorded_media_type(
    server: &TestServer,
    owner: &TestCredential,
    published: &Published,
) -> String {
    let detail = server.get(&published.version_uri(), Some(owner)).await;
    assert_eq!(detail.status, StatusCode::OK, "{}", detail.text());
    detail.json()["inventory"]["entries"][0]["mediaType"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn a_web_bundle_records_the_types_its_bytes_prove() {
    let (server, owner) = owner().await;
    let published = publish_one(&server, &owner, "web-1", "web", "index.html", INDEX_HTML).await;

    assert_eq!(
        recorded_media_type(&server, &owner, &published).await,
        "text/html"
    );

    // The download carries the recorded type, as an attachment, with sniffing
    // disabled: nothing is served inline.
    let response = server.get(&published.file_uri(0), Some(&owner)).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(
        response.required_header(header::CONTENT_TYPE.as_str()),
        "text/html"
    );
    assert_eq!(
        response.required_header(header::CONTENT_DISPOSITION.as_str()),
        "attachment"
    );
    assert_eq!(
        response.required_header(header::X_CONTENT_TYPE_OPTIONS.as_str()),
        "nosniff"
    );
}

#[tokio::test]
async fn a_web_bundle_records_its_assets_by_content() {
    let (server, owner) = owner().await;
    let published = server
        .publish(
            &owner,
            "web",
            &["index.html", "assets/data.json"],
            &[("index.html", INDEX_HTML), ("assets/data.json", DATA_JSON)],
        )
        .await;
    let detail = server.get(&published.version_uri(), Some(&owner)).await;
    assert_eq!(detail.status, StatusCode::OK, "{}", detail.text());
    assert_eq!(
        detail.json()["inventory"]["entries"][0]["mediaType"],
        "text/html"
    );
    assert_eq!(
        detail.json()["inventory"]["entries"][1]["mediaType"],
        "application/json"
    );
}

#[tokio::test]
async fn a_web_bundle_records_an_svg_image_by_content() {
    let (server, owner) = owner().await;
    // The path says nothing: the type comes from the root element.
    let published = server
        .publish(
            &owner,
            "web",
            &["index.html", "img/chart.bin"],
            &[("index.html", INDEX_HTML), ("img/chart.bin", SVG)],
        )
        .await;
    let detail = server.get(&published.version_uri(), Some(&owner)).await;
    assert_eq!(detail.status, StatusCode::OK, "{}", detail.text());
    assert_eq!(
        detail.json()["inventory"]["entries"][1]["mediaType"],
        "image/svg+xml"
    );
    // The private download stays an attachment, like every other type.
    let response = server.get(&published.file_uri(1), Some(&owner)).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(
        response.required_header(header::CONTENT_DISPOSITION.as_str()),
        "attachment"
    );
}

#[tokio::test]
async fn a_web_bundle_records_a_webassembly_module_by_content() {
    let (server, owner) = owner().await;
    // The path says `.bin`: the type comes from the module's leading bytes.
    let published = server
        .publish(
            &owner,
            "web",
            &["index.html", "pkg/game.bin"],
            &[("index.html", INDEX_HTML), ("pkg/game.bin", WASM)],
        )
        .await;
    let detail = server.get(&published.version_uri(), Some(&owner)).await;
    assert_eq!(detail.status, StatusCode::OK, "{}", detail.text());
    assert_eq!(
        detail.json()["inventory"]["entries"][1]["mediaType"],
        "application/wasm"
    );

    // The private download stays an attachment like every other file.
    let response = server.get(&published.file_uri(1), Some(&owner)).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(
        response.required_header(header::CONTENT_TYPE.as_str()),
        "application/wasm"
    );
    assert_eq!(
        response.required_header(header::CONTENT_DISPOSITION.as_str()),
        "attachment"
    );
    assert_eq!(response.body.as_ref(), WASM);
}

#[tokio::test]
async fn a_web_entrypoint_that_is_not_html_never_commits() {
    let (server, owner) = owner().await;
    // Plain text, a WebAssembly module, an SVG image, an archive, and a model
    // are approved types for the `web` kind, so the transfer is recorded; the
    // entrypoint rule is decided when the version commits.
    let cases: &[(&str, &[u8])] = &[
        ("entry-text", b"plain\n"),
        ("entry-wasm", WASM),
        ("entry-svg", SVG),
        ("entry-zip", ZIP),
        ("entry-onnx", ONNX),
    ];
    for (key, content) in cases {
        let declared = reserve(
            &server,
            &owner,
            key,
            "web",
            Some("index.html"),
            "index.html",
            content.len() as u64,
        )
        .await;
        let stored = server
            .put_file(&owner, &declared.upload_id, &declared.file_id, content)
            .await;
        assert_eq!(stored.status, StatusCode::OK, "{key}: {}", stored.text());

        let finalized = server.finalize(&owner, &declared.upload_id).await;
        assert_eq!(finalized.status, StatusCode::NOT_IMPLEMENTED, "{key}");
        assert_eq!(finalized.error_code(), "unsupported", "{key}");

        // No artifact became readable through the failed commit.
        let artifact_id = server
            .get(&format!("/v1/uploads/{}", declared.upload_id), Some(&owner))
            .await
            .json()["reservation"]["artifactId"]
            .as_str()
            .unwrap()
            .to_owned();
        let response = server
            .get(&format!("/v1/artifacts/{artifact_id}"), Some(&owner))
            .await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{key}");
        release(&server, &owner, &declared).await;
    }
}

#[tokio::test]
async fn a_web_bundle_records_models_and_archives_by_content() {
    let (server, owner) = owner().await;
    // The paths name no format: each type comes from the leading bytes.
    let published = server
        .publish(
            &owner,
            "web",
            &["index.html", "m/a.bin", "m/b.bin", "m/c.bin", "m/d.bin"],
            &[
                ("index.html", INDEX_HTML),
                ("m/a.bin", ZIP),
                ("m/b.bin", ONNX),
                ("m/c.bin", GGUF),
                ("m/d.bin", PMTILES),
            ],
        )
        .await;
    let detail = server.get(&published.version_uri(), Some(&owner)).await;
    assert_eq!(detail.status, StatusCode::OK, "{}", detail.text());
    let entries = &detail.json()["inventory"]["entries"];
    assert_eq!(entries[1]["mediaType"], "application/zip");
    assert_eq!(entries[2]["mediaType"], "application/x-onnx");
    assert_eq!(entries[3]["mediaType"], "application/x-gguf");
    assert_eq!(entries[4]["mediaType"], "application/vnd.pmtiles");

    // A `file` artifact still stores an archive as opaque bytes.
    let file = publish_one(&server, &owner, "zip-file", "file", "a.zip", ZIP).await;
    assert_eq!(
        recorded_media_type(&server, &owner, &file).await,
        "application/octet-stream"
    );
}

#[tokio::test]
async fn content_the_server_cannot_interpret_fails_closed_for_web_and_media() {
    let (server, owner) = owner().await;

    // Raw weights without a signature and an XML document are refused for a
    // web bundle: the weights are binary to the server, and no kind's
    // allowlist admits XML other than an SVG image. A WebAssembly module, an
    // archive, and a model are approved web files, but none is ever a `media`
    // file.
    let cases: &[(&str, &str, &[u8], &str)] = &[
        (
            "shard",
            "web",
            b"\x00\x00\x80\x3f\xcd\xcc\x4c\x3e\x00\x00\x00\x00",
            "raw weights",
        ),
        ("wasm-media", "media", WASM, "a module in a media bundle"),
        ("zip-media", "media", ZIP, "an archive in a media bundle"),
        ("onnx-media", "media", ONNX, "a model in a media bundle"),
        (
            "xml",
            "web",
            b"<?xml version=\"1.0\"?><feed xmlns=\"http://www.w3.org/2005/Atom\"/>",
            "an XML document",
        ),
        ("text", "media", b"plain text\n", "text"),
    ];
    refused_and_still_pending(&server, &owner, cases).await;
}

#[tokio::test]
async fn svg_outside_its_rules_fails_closed() {
    let (server, owner) = owner().await;
    let cases: &[(&str, &str, &[u8], &str)] = &[
        (
            "svg-entities",
            "web",
            b"<?xml version=\"1.0\"?><!DOCTYPE svg [<!ENTITY a \"b\">]><svg/>",
            "an SVG document with an internal subset",
        ),
        (
            "svg-stylesheet",
            "web",
            b"<?xml version=\"1.0\"?><?xml-stylesheet href=\"a.xsl\"?><svg/>",
            "an SVG document with a stylesheet instruction",
        ),
        ("svg-media", "media", SVG, "an SVG image in a media bundle"),
    ];
    refused_and_still_pending(&server, &owner, cases).await;
}

/// Each case is one reservation whose only file the server must refuse.
async fn refused_and_still_pending(
    server: &TestServer,
    owner: &TestCredential,
    cases: &[(&str, &str, &[u8], &str)],
) {
    for (key, kind, content, label) in cases {
        let declared = reserve(
            server,
            owner,
            key,
            kind,
            Some("index.html"),
            "index.html",
            content.len() as u64,
        )
        .await;
        refuse(server, owner, &declared, content, label).await;

        // The reservation is untouched by the refusal, so a later transfer of
        // approved content is still possible: nothing was written and no state
        // was half-applied.
        let status = server
            .get(&format!("/v1/uploads/{}", declared.upload_id), Some(owner))
            .await;
        assert_eq!(status.json()["reservation"]["state"], "pending", "{label}");
        release(server, owner, &declared).await;
    }
}

/// Aborts a reservation a case is done with, so the next case has a slot.
async fn release(server: &TestServer, owner: &TestCredential, declared: &Declared) {
    let aborted = server
        .delete(&format!("/v1/uploads/{}", declared.upload_id), Some(owner))
        .await;
    assert_eq!(aborted.status, StatusCode::NO_CONTENT, "{}", aborted.text());
}

#[tokio::test]
async fn a_file_bundle_records_opaque_bytes_whatever_the_content() {
    let (server, owner) = owner().await;
    // Markup in an arbitrary-file artifact must stay an opaque attachment: the
    // server does not record a type the client would have chosen, and it never
    // serves the bytes with a type a browser would render.
    let published = publish_one(&server, &owner, "file-1", "file", "page.html", INDEX_HTML).await;
    assert_eq!(
        recorded_media_type(&server, &owner, &published).await,
        "application/octet-stream"
    );

    let response = server.get(&published.file_uri(0), Some(&owner)).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(
        response.required_header(header::CONTENT_TYPE.as_str()),
        "application/octet-stream"
    );
    assert_eq!(
        response.required_header(header::CONTENT_DISPOSITION.as_str()),
        "attachment"
    );
    assert_eq!(response.body.as_ref(), INDEX_HTML);
}

#[tokio::test]
async fn a_media_bundle_records_a_container_it_can_prove() {
    let (server, owner) = owner().await;
    let published = publish_one(&server, &owner, "media-1", "media", "pixel.png", PNG).await;
    assert_eq!(
        recorded_media_type(&server, &owner, &published).await,
        "image/png"
    );
}
