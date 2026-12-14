//! Property-based tests for untrusted-input parsers and security boundaries.
//!
//! Covers the untrusted surfaces across `etalink-core` and `etalink-server`:
//! canonical bundle paths, content-based media inspection, strict identifiers
//! and publication segments, site-origin `Host` classification, private
//! listener `Authority` and address-class checks, upload/manifest decoding,
//! and link-preview card rendering.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use axum::http::HeaderValue;
use etalink_core::media;
use etalink_core::net;
use etalink_core::{
    ArtifactId, ArtifactKind, BundlePath, CredentialId, ErrorCode, FileId, IdempotencyKey, Limits,
    Namespace, PresentationProfile, PublicationId, RESERVED_FIRST_SEGMENT_PREFIXES, UploadId,
    VersionId, approve_entrypoint_media_type, approve_preview_image_media_type,
    parse_publication_segment, publication_segment, validate_manifest_document,
    validate_upload_request,
};
use etalink_server::Authority;
use etalink_server::card::{self, CardStyle};
use etalink_server::site_origin::{HostClass, SiteBase};
use hegel::TestCase;
use hegel::generators as gs;

fn valid_segment(tc: &TestCase, first: bool) -> String {
    // Canonical alphabet: A-Z, a-z, 0-9, '.', '_', '-', '~'.
    // First segment must not start with '_' or '.'; later segments may start with '_'.
    let regex = if first {
        "[A-Za-z0-9~-][A-Za-z0-9._~-]{0,15}"
    } else {
        "[A-Za-z0-9_~-][A-Za-z0-9._~-]{0,15}"
    };
    tc.draw(gs::from_regex(regex).fullmatch(true))
}

fn valid_bundle_path(tc: &TestCase) -> String {
    let depth = tc.draw(gs::integers::<usize>().min_value(1).max_value(5));
    let mut parts = Vec::with_capacity(depth);
    for idx in 0..depth {
        parts.push(valid_segment(tc, idx == 0));
    }
    parts.join("/")
}

#[hegel::test(test_cases = 250)]
fn bundle_path_never_panics_never_normalizes_and_holds_invariants(tc: TestCase) {
    let limits = Limits::conservative_defaults();
    let candidate = tc.draw(gs::text().max_size(1200));

    if let Ok(validated) = BundlePath::validate(&candidate, &limits) {
        // Validation must never rewrite input into a permitted path.
        assert_eq!(validated.as_str(), candidate);
        assert!(!candidate.is_empty());
        assert!(candidate.len() <= limits.max_path_bytes as usize);
        assert!(candidate.is_ascii());
        assert!(!candidate.starts_with('/'));
        assert!(!candidate.ends_with('/'));
        assert!(!candidate.contains("//"));
        assert!(!candidate.contains('\\'));
        assert!(!candidate.contains(':'));
        assert!(!candidate.contains('%'));
        assert!(!candidate.contains('?'));
        assert!(!candidate.contains('#'));
        assert!(candidate.bytes().all(|b| b >= 0x20 && b != 0x7f));
        for segment in candidate.split('/') {
            assert!(!segment.is_empty());
            assert_ne!(segment, ".");
            assert_ne!(segment, "..");
        }
        let first = candidate.split('/').next().expect("at least one segment");
        assert!(!first.starts_with(RESERVED_FIRST_SEGMENT_PREFIXES));
    }

    // Entrypoint validation enforces the tighter entrypoint bound.
    let _ = BundlePath::validate_entrypoint(&candidate, &limits);
}

#[hegel::test(test_cases = 200)]
fn bundle_path_accepts_canonical_and_rejects_every_unsafe_mutation(tc: TestCase) {
    let limits = Limits::conservative_defaults();
    let valid = valid_bundle_path(&tc);
    let parsed = BundlePath::validate(&valid, &limits).expect("canonical path must validate");
    assert_eq!(parsed.as_str(), valid);

    // Every unsafe mutation must be refused, never normalized.
    let mutations = [
        format!("/{valid}"),
        format!("{valid}/"),
        format!("../{valid}"),
        format!("{valid}/.."),
        format!("./{valid}"),
        format!("_{valid}"),
        format!(".{valid}"),
        format!("a//b/{valid}"),
        format!("a\\{valid}"),
        format!("C:{valid}"),
        format!("{valid}%2e"),
        format!("{valid}\0"),
        format!("{valid} "),
        format!("{valid}?q=1"),
        format!("{valid}#frag"),
        format!("{valid}\u{00e9}"),
    ];
    for bad in mutations {
        let err = BundlePath::validate(&bad, &limits)
            .expect_err(&format!("unsafe mutation accepted: {bad:?}"));
        assert_eq!(err.code(), ErrorCode::InvalidPath, "{bad:?}");
    }
}

#[hegel::test(test_cases = 250)]
fn media_inspection_never_panics_and_served_type_never_elevates_to_html(tc: TestCase) {
    let bytes = tc.draw(gs::binary().max_size(5120));
    let recorded = media::inspect(&bytes);

    // Arbitrary paths: served_media_type only rewrites text/plain .js/.mjs/.css.
    let path = tc.draw(gs::text().max_size(128));
    let served = media::served_media_type(&recorded, &path);

    if recorded.as_str() != "text/html" {
        assert_ne!(
            served, "text/html",
            "path {path:?} must never elevate {recorded} to text/html"
        );
    }
    if recorded.as_str() != "text/plain" {
        assert_eq!(served, recorded.as_str());
    } else {
        assert!(matches!(
            served,
            "text/plain" | "text/javascript" | "text/css"
        ));
    }

    // SVG must never be approved as an entrypoint or preview image.
    if recorded.as_str() == media::SVG_MEDIA_TYPE {
        for kind in [ArtifactKind::Web, ArtifactKind::Media, ArtifactKind::File] {
            assert!(approve_entrypoint_media_type(kind, &recorded).is_err());
        }
        assert!(approve_preview_image_media_type(&recorded).is_err());
    }
}

#[hegel::test(test_cases = 200)]
fn media_inspection_handles_crafted_xml_svg_and_html_prologues(tc: TestCase) {
    let prefix = tc.draw(gs::sampled_from(vec![
        "",
        " ",
        "\n\t",
        "\u{feff}",
        "<?xml version=\"1.0\"?>",
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><!-- c -->",
        "<!DOCTYPE svg>",
        "<!DOCTYPE html>",
        "<!-- comment -->",
        "PAR1",
        "PARE",
        "\x00asm\x01\x00\x00\x00",
        "%PDF-1.7\n",
    ]));
    let body = tc.draw(gs::text().max_size(256));
    let payload = format!("{prefix}{body}");
    let media_type = media::inspect(payload.as_bytes());

    // Any XML/SVG text must never crash or classify as a disallowed preview image.
    if media_type.as_str() == media::SVG_MEDIA_TYPE {
        assert!(approve_preview_image_media_type(&media_type).is_err());
        assert!(approve_entrypoint_media_type(ArtifactKind::Web, &media_type).is_err());
    }
}

#[hegel::test(test_cases = 200)]
fn identifiers_and_publication_segments_are_strict_and_round_trip(tc: TestCase) {
    let raw = tc.draw(gs::text().max_size(256));
    let _ = ArtifactId::parse(&raw);
    let _ = VersionId::parse(&raw);
    let _ = UploadId::parse(&raw);
    let _ = FileId::parse(&raw);
    let _ = CredentialId::parse(&raw);
    let _ = PublicationId::parse(&raw);
    let _ = IdempotencyKey::parse(&raw);
    let _ = Namespace::parse(&raw);
    let _ = parse_publication_segment(&raw);

    // Every generated title + publication ID must round-trip cleanly.
    let hex = tc.draw(gs::from_regex("[0-9a-f]{32}").fullmatch(true));
    let pub_id = PublicationId::parse(&format!("pub_{hex}")).expect("valid publication id");
    let title = tc.draw(gs::text().max_size(300));
    let segment = publication_segment(&title, &pub_id);
    let parsed = parse_publication_segment(&segment)
        .expect("canonical publication_segment must always parse back");
    assert_eq!(parsed.publication_id, pub_id);

    // Uppercasing the hex portion must fail (no normalization).
    if hex.bytes().any(|b| b.is_ascii_lowercase()) {
        let upper = format!("pub_{}", hex.to_ascii_uppercase());
        assert!(PublicationId::parse(&upper).is_err());
    }
}

#[hegel::test(test_cases = 250)]
fn site_origin_never_classifies_site_domain_spellings_as_other(tc: TestCase) {
    let site = SiteBase::parse("https://example.page").expect("valid site base");

    // Arbitrary label prefixes, case variations, trailing dots, and ports inside
    // example.page must ALWAYS classify as HostClass::Site(_), never Other.
    let prefix = tc.draw(gs::from_regex("([A-Za-z0-9_-]{0,20}\\.){0,3}").fullmatch(true));
    let domain_case = tc.draw(gs::sampled_from(vec![
        "example.page",
        "EXAMPLE.PAGE",
        "Example.Page",
        "eXaMpLe.PaGe",
    ]));
    let dot = if tc.draw(gs::booleans()) { "." } else { "" };
    let port = tc.draw(gs::sampled_from(vec!["", ":80", ":443", ":8788", ":"]));
    let host = format!("{prefix}{domain_case}{dot}{port}");

    if let Ok(value) = HeaderValue::from_str(&host) {
        assert!(
            matches!(site.classify([&value]), HostClass::Site(_)),
            "host {host:?} inside site domain leaked to HostClass::Other"
        );
    }

    // Valid publication origin always classifies back to Some(pub_id).
    let hex = tc.draw(gs::from_regex("[0-9a-f]{32}").fullmatch(true));
    let pub_id = PublicationId::parse(&format!("pub_{hex}")).expect("valid pub_id");
    let origin = site.origin(&pub_id);
    let host_part = origin.strip_prefix("https://").expect("https origin");
    let hv = HeaderValue::from_str(host_part).expect("header value");
    assert_eq!(site.classify([&hv]), HostClass::Site(Some(pub_id)));

    // Two Host headers must always classify as Site(None).
    let other = HeaderValue::from_static("share.example.com");
    assert_eq!(site.classify([&hv, &other]), HostClass::Site(None));
    assert_eq!(site.classify([&other, &hv]), HostClass::Site(None));
}

#[hegel::test(test_cases = 250)]
fn site_base_and_authority_parsers_never_panic_and_round_trip(tc: TestCase) {
    let raw = tc.draw(gs::text().max_size(300));
    let _ = SiteBase::parse(&raw);
    let _ = Authority::parse_request(&raw);

    if let Ok(auth) = Authority::parse_configured(&raw) {
        let rendered = auth.to_string();
        assert_eq!(
            Authority::parse_request(&rendered),
            Some(auth.clone()),
            "configured authority must round-trip through parse_request"
        );
        assert_eq!(Authority::parse_configured(&rendered), Ok(auth));
    }

    // Also probe structured URLs and domains.
    let url = tc.draw(gs::urls());
    if let Ok(site) = SiteBase::parse(&url) {
        assert!(
            site.check_separate_from(&url).is_err(),
            "a site base must never be separate from itself"
        );
    }
}

#[hegel::test(test_cases = 250)]
fn private_transport_classification_matches_exact_address_ranges(tc: TestCase) {
    if tc.draw(gs::booleans()) {
        let octets = [
            tc.draw(gs::integers::<u8>()),
            tc.draw(gs::integers::<u8>()),
            tc.draw(gs::integers::<u8>()),
            tc.draw(gs::integers::<u8>()),
        ];
        let v4 = Ipv4Addr::from(octets);
        let ip = IpAddr::V4(v4);
        let expected_loopback = octets[0] == 127;
        let expected_tailnet = octets[0] == 100 && (64..=127).contains(&octets[1]);
        assert_eq!(net::is_loopback(ip), expected_loopback);
        assert_eq!(net::is_tailnet(ip), expected_tailnet);
        assert_eq!(
            net::is_private_transport(ip),
            expected_loopback || expected_tailnet
        );
        // Wildcard, RFC1918, and link-local must never be private transport.
        if v4.is_unspecified() || v4.is_private() || v4.is_link_local() || v4.is_broadcast() {
            assert!(!net::is_private_transport(ip));
        }
    } else {
        let segments = [
            tc.draw(gs::integers::<u16>()),
            tc.draw(gs::integers::<u16>()),
            tc.draw(gs::integers::<u16>()),
            tc.draw(gs::integers::<u16>()),
            tc.draw(gs::integers::<u16>()),
            tc.draw(gs::integers::<u16>()),
            tc.draw(gs::integers::<u16>()),
            tc.draw(gs::integers::<u16>()),
        ];
        let v6 = Ipv6Addr::from(segments);
        let ip = IpAddr::V6(v6);
        if v6.is_unspecified() {
            assert!(!net::is_private_transport(ip));
        }
        if segments[0] == 0xfd7a && segments[1] == 0x115c && segments[2] == 0xa1e0 {
            assert!(net::is_tailnet(ip));
            assert!(net::is_private_transport(ip));
        }
    }
}

#[hegel::test(test_cases = 200)]
fn upload_and_manifest_validation_never_panic_and_reject_unknown_fields(tc: TestCase) {
    let limits = Limits::conservative_defaults();

    // Arbitrary bytes must never panic decoders.
    let raw = tc.draw(gs::binary().max_size(4096));
    let _ = validate_upload_request(&raw, &limits);
    let _ = validate_manifest_document(&raw, &limits);

    // Valid upload request with an extra unknown field must always be rejected.
    let path = valid_bundle_path(&tc);
    let size = tc.draw(gs::integers::<u64>().min_value(1).max_value(10_000));
    let extra_key = tc.draw(gs::from_regex("x_[a-z]{1,12}").fullmatch(true));

    // Zero-byte declared files must always be rejected.
    let zero_json = serde_json::json!({
        "manifest": {
            "schemaVersion": 1,
            "title": "Zero File",
            "kind": "web",
            "entrypoint": path,
        },
        "files": [{"path": path, "sizeBytes": 0}],
    });
    assert_eq!(
        validate_upload_request(&serde_json::to_vec(&zero_json).expect("ser"), &limits)
            .unwrap_err()
            .code(),
        ErrorCode::InvalidManifest
    );

    let valid_json = serde_json::json!({
        "manifest": {
            "schemaVersion": 1,
            "title": "Test Artifact",
            "kind": "web",
            "entrypoint": path,
        },
        "files": [{"path": path, "sizeBytes": size}],
    });
    let valid_bytes = serde_json::to_vec(&valid_json).expect("serialize");
    validate_upload_request(&valid_bytes, &limits).expect("valid upload request");

    let mut bad_top = valid_json.clone();
    bad_top
        .as_object_mut()
        .expect("object")
        .insert(extra_key.clone(), serde_json::json!(true));
    assert!(validate_upload_request(&serde_json::to_vec(&bad_top).expect("ser"), &limits).is_err());

    let mut bad_manifest = valid_json;
    bad_manifest["manifest"]
        .as_object_mut()
        .expect("manifest object")
        .insert(extra_key, serde_json::json!("unexpected"));
    assert!(
        validate_upload_request(&serde_json::to_vec(&bad_manifest).expect("ser"), &limits).is_err()
    );

    // Kind `file` must never accept presentationProfile or previewImage.
    for profile in [
        PresentationProfile::DataViewerV1.as_str(),
        PresentationProfile::DirectV1.as_str(),
    ] {
        let file_with_profile = serde_json::json!({
            "manifest": {
                "schemaVersion": 1,
                "title": "Archive",
                "kind": "file",
                "presentationProfile": profile,
            },
            "files": [{"path": path, "sizeBytes": size}],
        });
        assert!(
            validate_upload_request(
                &serde_json::to_vec(&file_with_profile).expect("ser"),
                &limits
            )
            .is_err()
        );
    }
}

#[hegel::test(test_cases = 20)]
fn card_renderer_handles_arbitrary_untrusted_text_without_panicking(tc: TestCase) {
    let style = CardStyle::default();
    let title = tc.draw(gs::text().max_size(1500));
    let description = tc.draw(gs::optional(gs::text().max_size(1500)));

    let png = card::render(&style, &title, description.as_deref())
        .expect("default style must render any untrusted text");
    assert!(
        png.starts_with(b"\x89PNG\r\n\x1a\n"),
        "card output must be a valid PNG signature"
    );
}
