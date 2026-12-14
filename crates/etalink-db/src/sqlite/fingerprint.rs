//! Deterministic request fingerprints for idempotent upload reservations.
//!
//! `POST /v1/uploads` is idempotent per credential and `Idempotency-Key`. The
//! stored fingerprint is the SHA-256 digest of a length-prefixed, version-tagged
//! encoding of the decoded request. It contains no secret: only the manifest
//! fields and the declared file paths and lengths the client supplied.

use etalink_core::{ArtifactKind, CreateUploadRequest};
use sha2::{Digest, Sha256};

/// Version of the fingerprint encoding.
///
/// A record written with another version never matches, so an encoding change
/// turns a replay into `409 conflict` instead of returning a stale reservation.
pub(crate) const FINGERPRINT_FORMAT_VERSION: i64 = 1;

/// Domain separator, so a fingerprint can never collide with another digest of
/// this workspace.
const DOMAIN: &[u8] = b"etalink-db.reservation-fingerprint.v1";

/// Fingerprints a decoded reservation request as lowercase hexadecimal SHA-256.
///
/// Length prefixes make the encoding unambiguous: no reordering, no separator
/// guessing, and no way for two different requests to produce the same bytes.
pub(crate) fn fingerprint(request: &CreateUploadRequest) -> String {
    let mut hasher = Sha256::new();
    hasher.update(DOMAIN);
    hasher.update(
        u32::try_from(FINGERPRINT_FORMAT_VERSION)
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    hasher.update(request.manifest.schema_version.to_le_bytes());
    update_text(&mut hasher, &request.manifest.title);
    update_text(&mut hasher, kind_tag(request.manifest.kind));
    match &request.manifest.entrypoint {
        Some(entrypoint) => {
            hasher.update([1u8]);
            update_text(&mut hasher, entrypoint);
        }
        None => hasher.update([0u8]),
    }
    // Written only when a member is present, so every request recorded before
    // link previews existed keeps its fingerprint and a replay still matches.
    // The eight-byte tag has no zero byte, so it can never read as the file
    // count that follows in a request without members. Inside the block,
    // presence markers and length-prefixed text keep the two members apart.
    if request.manifest.description.is_some() || request.manifest.preview_image.is_some() {
        hasher.update(b"previews");
        for member in [
            &request.manifest.description,
            &request.manifest.preview_image,
        ] {
            match member {
                Some(text) => {
                    hasher.update([1u8]);
                    update_text(&mut hasher, text);
                }
                None => hasher.update([0u8]),
            }
        }
    }
    // Written only when present, like the preview members, so every request
    // recorded before Presentation Profiles existed keeps its fingerprint. The
    // eight-byte tag has no zero byte and differs from `previews`, so it can be
    // read neither as the file count nor as the preview block.
    if let Some(profile) = request.manifest.presentation_profile {
        hasher.update(b"profiles");
        update_text(&mut hasher, profile.as_str());
    }
    hasher.update(
        u64::try_from(request.files.len())
            .unwrap_or(u64::MAX)
            .to_le_bytes(),
    );
    for file in &request.files {
        update_text(&mut hasher, &file.path);
        hasher.update(file.size_bytes.to_le_bytes());
    }
    // Appended only when present, so every request recorded before target
    // artifacts existed keeps its fingerprint. The file list is length-prefixed,
    // so a request with a target can never encode like one without.
    if let Some(artifact_id) = &request.artifact_id {
        hasher.update(b"artifact");
        update_text(&mut hasher, artifact_id.as_str());
    }
    hex::encode(hasher.finalize().as_slice())
}

fn update_text(hasher: &mut Sha256, value: &str) {
    hasher.update(u64::try_from(value.len()).unwrap_or(u64::MAX).to_le_bytes());
    hasher.update(value.as_bytes());
}

/// The stable tag of an artifact kind.
///
/// A unit test keeps this in step with the wire representation, so a change to
/// the serde spelling cannot silently change recorded fingerprints.
fn kind_tag(kind: ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Web => "web",
        ArtifactKind::Media => "media",
        ArtifactKind::File => "file",
    }
}

#[cfg(test)]
mod tests {
    use etalink_core::DeclaredFile;

    use super::*;

    fn request() -> CreateUploadRequest {
        CreateUploadRequest {
            artifact_id: None,
            manifest: etalink_core::ArtifactManifest {
                schema_version: 1,
                title: "Physics demo".to_owned(),
                kind: ArtifactKind::Web,
                entrypoint: Some("index.html".to_owned()),
                description: None,
                preview_image: None,
                presentation_profile: None,
            },
            files: vec![
                DeclaredFile {
                    path: "index.html".to_owned(),
                    size_bytes: 4096,
                },
                DeclaredFile {
                    path: "assets/app.js".to_owned(),
                    size_bytes: 512,
                },
            ],
        }
    }

    /// The encoding on `main` before link previews, reproduced verbatim.
    fn legacy_fingerprint(request: &CreateUploadRequest) -> String {
        let mut hasher = Sha256::new();
        hasher.update(DOMAIN);
        hasher.update(1u32.to_le_bytes());
        hasher.update(request.manifest.schema_version.to_le_bytes());
        update_text(&mut hasher, &request.manifest.title);
        update_text(&mut hasher, kind_tag(request.manifest.kind));
        match &request.manifest.entrypoint {
            Some(entrypoint) => {
                hasher.update([1u8]);
                update_text(&mut hasher, entrypoint);
            }
            None => hasher.update([0u8]),
        }
        hasher.update((request.files.len() as u64).to_le_bytes());
        for file in &request.files {
            update_text(&mut hasher, &file.path);
            hasher.update(file.size_bytes.to_le_bytes());
        }
        if let Some(artifact_id) = &request.artifact_id {
            hasher.update(b"artifact");
            update_text(&mut hasher, artifact_id.as_str());
        }
        hex::encode(hasher.finalize().as_slice())
    }

    #[test]
    fn a_request_without_preview_members_keeps_its_older_fingerprint() {
        let plain = request();
        assert_eq!(fingerprint(&plain), legacy_fingerprint(&plain));
        let mut no_entrypoint = request();
        no_entrypoint.manifest.entrypoint = None;
        assert_eq!(
            fingerprint(&no_entrypoint),
            legacy_fingerprint(&no_entrypoint)
        );
        // Members change it, in either position, and never to the old value.
        let mut both = request();
        both.manifest.description = Some("a".to_owned());
        both.manifest.preview_image = Some("b".to_owned());
        assert_ne!(fingerprint(&both), legacy_fingerprint(&both));
        let mut preview_only = request();
        preview_only.manifest.preview_image = Some("a".to_owned());
        let mut description_only = request();
        description_only.manifest.description = Some("a".to_owned());
        assert_ne!(fingerprint(&preview_only), fingerprint(&description_only));
    }

    #[test]
    fn every_field_participates() {
        let base = fingerprint(&request());

        let mut other_title = request();
        other_title.manifest.title.push('!');
        assert_ne!(base, fingerprint(&other_title));

        let mut other_kind = request();
        other_kind.manifest.kind = ArtifactKind::File;
        assert_ne!(base, fingerprint(&other_kind));

        let mut other_entrypoint = request();
        other_entrypoint.manifest.entrypoint = None;
        assert_ne!(base, fingerprint(&other_entrypoint));

        let mut other_description = request();
        other_description.manifest.description = Some("About".to_owned());
        assert_ne!(base, fingerprint(&other_description));
        let mut empty_description = request();
        empty_description.manifest.description = Some(String::new());
        assert_ne!(base, fingerprint(&empty_description));

        let mut other_preview = request();
        other_preview.manifest.preview_image = Some("assets/app.js".to_owned());
        assert_ne!(base, fingerprint(&other_preview));

        let mut with_profile = request();
        with_profile.manifest.presentation_profile =
            Some(etalink_core::PresentationProfile::DataViewerV1);
        assert_ne!(base, fingerprint(&with_profile));
        assert_ne!(
            fingerprint(&with_profile),
            legacy_fingerprint(&with_profile)
        );
        // The profile name as a preview member must not collide with it.
        let mut profile_text_as_preview = request();
        profile_text_as_preview.manifest.description = Some("data-viewer-v1".to_owned());
        assert_ne!(
            fingerprint(&with_profile),
            fingerprint(&profile_text_as_preview)
        );
        let mut both = with_profile.clone();
        both.manifest.description = Some("About".to_owned());
        assert_ne!(fingerprint(&both), fingerprint(&with_profile));
        assert_ne!(fingerprint(&both), fingerprint(&other_description));

        // The same text in the other member must not collide.
        let mut swapped = request();
        swapped.manifest.preview_image = Some("About".to_owned());
        assert_ne!(fingerprint(&other_description), fingerprint(&swapped));

        let mut other_schema = request();
        other_schema.manifest.schema_version = 2;
        assert_ne!(base, fingerprint(&other_schema));

        let mut other_size = request();
        other_size.files[0].size_bytes += 1;
        assert_ne!(base, fingerprint(&other_size));

        let mut other_path = request();
        other_path.files[1].path = "assets/app.jsx".to_owned();
        assert_ne!(base, fingerprint(&other_path));

        let mut reordered = request();
        reordered.files.swap(0, 1);
        assert_ne!(base, fingerprint(&reordered));

        let mut dropped = request();
        dropped.files.pop();
        assert_ne!(base, fingerprint(&dropped));
    }

    #[test]
    fn the_encoding_is_unambiguous_across_field_boundaries() {
        // "a" + "bc" and "ab" + "c" must not collide: length prefixes prevent it.
        let mut left = request();
        left.files = vec![
            DeclaredFile {
                path: "a".to_owned(),
                size_bytes: 0,
            },
            DeclaredFile {
                path: "bc".to_owned(),
                size_bytes: 0,
            },
        ];
        let mut right = request();
        right.files = vec![
            DeclaredFile {
                path: "ab".to_owned(),
                size_bytes: 0,
            },
            DeclaredFile {
                path: "c".to_owned(),
                size_bytes: 0,
            },
        ];
        right.manifest.title = "Physics demo".to_owned();
        assert_ne!(fingerprint(&left), fingerprint(&right));
    }
}
