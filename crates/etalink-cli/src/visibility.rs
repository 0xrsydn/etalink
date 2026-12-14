//! `make-public` and `make-private`: change the visibility of an artifact.
//!
//! Without `--version`, `make-public` creates the artifact link that always
//! serves the newest version, and `make-private` withdraws every link of the
//! artifact. With `--version`, both act on that version's pinned link only. The
//! server decides authorization (`publish_public`) and namespace; this client
//! only checks the URL it is given before printing it.

use std::net::IpAddr;

use etalink_core::net::is_loopback;
use etalink_core::{
    AccessState, ArtifactId, Error, PublicationRequest, PublicationResponse, Timestamp, VersionId,
    parse_publication_segment,
};
use reqwest::Url;

use crate::cli::{MakePublicArgs, VisibilityArgs};
use crate::client::ApiClient;
use crate::credential;
use crate::diagnostics::Diagnostics;
use crate::failure::{CliError, CliResult};
use crate::report::{Executed, VisibilityReport};
use crate::settings::Settings;

/// Runs `make-public`.
pub async fn make_public(
    args: &MakePublicArgs,
    settings: &Settings,
    diagnostics: Diagnostics,
) -> Executed<VisibilityReport> {
    let (client, artifact_id, version_id) = resolve(&args.target, settings, diagnostics).await?;
    let request = PublicationRequest {
        expires_in_seconds: args.expires_in,
    };
    let publication = if args.target.version.is_some() {
        client.publish_version(&version_id, &request).await?
    } else {
        client.publish_artifact(&artifact_id, &request).await?
    };
    let url = checked_public_url(&publication, &artifact_id, Some(&version_id))?;
    let expires_at = checked_expiry(&publication, &request)?;
    let preview_image_url =
        checked_preview_image_url(&publication, &url, |note| diagnostics.note(note));
    Ok(VisibilityReport {
        artifact_id,
        version_id,
        access_state: AccessState::Public,
        url: Some(url),
        preview_image_url,
        expires_at,
    })
}

/// Runs `make-private`.
pub async fn make_private(
    args: &VisibilityArgs,
    settings: &Settings,
    diagnostics: Diagnostics,
) -> Executed<VisibilityReport> {
    let (client, artifact_id, version_id) = resolve(args, settings, diagnostics).await?;
    if args.version.is_some() {
        client.withdraw_publication(&version_id).await?;
    } else {
        client.withdraw_artifact_publications(&artifact_id).await?;
    }
    Ok(VisibilityReport {
        artifact_id,
        version_id,
        access_state: AccessState::Private,
        url: None,
        preview_image_url: None,
        expires_at: None,
    })
}

/// Parses the identifiers, loads the credential, and picks the version.
async fn resolve(
    args: &VisibilityArgs,
    settings: &Settings,
    diagnostics: Diagnostics,
) -> CliResult<(ApiClient, ArtifactId, VersionId)> {
    let artifact_id = ArtifactId::parse(&args.artifact_id).map_err(CliError::local)?;
    let explicit = args
        .version
        .as_deref()
        .map(VersionId::parse)
        .transpose()
        .map_err(CliError::local)?;
    let credential = credential::load(&settings.credential, diagnostics)?;
    let client = ApiClient::new(settings, credential)?;
    let version_id = match explicit {
        // Reading the version confirms it belongs to this artifact, so a
        // mistyped pair cannot change another artifact's visibility.
        Some(version_id) => {
            client
                .version_detail(&artifact_id, &version_id)
                .await?
                .version_id
        }
        None => client.newest_version(&artifact_id).await?.version_id,
    };
    Ok((client, artifact_id, version_id))
}

/// The expiry of a publication, refusing a response that ignored a requested
/// one.
///
/// A server that does not apply `expiresInSeconds` has still made the link
/// public, without an end. That must not be reported as success.
pub fn checked_expiry(
    publication: &PublicationResponse,
    request: &PublicationRequest,
) -> CliResult<Option<Timestamp>> {
    if request.expires_in_seconds.is_some() && publication.expires_at.is_none() {
        return Err(CliError::local(Error::Unavailable(
            "the server made the link public without the requested expiry; it stays public \
             until `etalink make-private`"
                .to_owned(),
        )));
    }
    Ok(publication.expires_at)
}

/// Parses a server-supplied URL and applies the checks every printed URL
/// passes: `https`, or `http` on a loopback address, and no user information.
///
/// The error is a static reason that names no part of the value.
fn checked_origin(text: &str) -> Result<Url, &'static str> {
    let url = Url::parse(text).map_err(|_| "a malformed URL")?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("a URL with user information");
    }
    let loopback = url
        .host_str()
        .map(|host| host.trim_start_matches('[').trim_end_matches(']'))
        .and_then(|host| host.parse::<IpAddr>().ok())
        .is_some_and(is_loopback);
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        _ => return Err("a URL that is not https"),
    }
    Ok(url)
}

/// The preview image URL of a publication, checked against its public URL.
///
/// `public_url` is the already-checked link URL. Returns `None` when the server
/// sent no preview image URL. The value is kept only when it passes the same
/// scheme, host, and user-information check as `url` and also has the same
/// origin as `public_url`, no query, no fragment, and one of two shapes:
/// exactly `/og/{publicationId}.png` for this publication, or a file under the
/// public URL's own path (`/p/{segment}/`) with a non-empty relative path whose
/// segments are never empty, `.`, or `..` (also when percent-encoded). A value
/// with a control character, whitespace, a backslash, or a non-ASCII character
/// is refused before parsing, the path must survive parsing unchanged, and the
/// URL that is returned is the verified normalized one. Anything
/// else is left out and `note` receives a sanitized reason that never contains
/// the value; it is not an error, because the link itself works without a
/// preview image.
pub fn checked_preview_image_url(
    publication: &PublicationResponse,
    public_url: &str,
    note: impl FnOnce(&str),
) -> Option<String> {
    let text = publication.preview_image_url.as_deref()?;
    match preview_image_url(text, publication, public_url) {
        Ok(url) => Some(url),
        Err(reason) => {
            note(&format!(
                "the server returned previewImageUrl as {reason}; it is not shown"
            ));
            None
        }
    }
}

fn preview_image_url(
    text: &str,
    publication: &PublicationResponse,
    public_url: &str,
) -> Result<String, &'static str> {
    // The `url` parser silently drops ASCII tab, CR and LF, strips C0 controls
    // and spaces at both ends, and rewrites backslashes to slashes, so a value
    // is refused before parsing unless it is plain printable ASCII.
    if text.is_empty() || text.chars().any(|c| !c.is_ascii_graphic() || c == '\\') {
        return Err("a URL with a control, whitespace, backslash, or non-ASCII character");
    }
    let url = checked_origin(text)?;
    let public = Url::parse(public_url).map_err(|_| "a URL that does not match the link")?;
    // Everything below judges the normalized URL, which is also the only value
    // returned: dot segments are already resolved in it.
    if url.origin() != public.origin() {
        return Err("a URL on another origin than the link");
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("a URL with a query or fragment");
    }
    let path = url.path();
    // The parser must not have rewritten the path (resolved dot segments,
    // encoded or not), so the value that was checked is the value that is kept.
    let raw = text
        .split_once("://")
        .and_then(|(_, rest)| rest.find('/').map(|at| &rest[at..]))
        .ok_or("a URL without a path")?;
    if raw != path {
        return Err("a URL with an unsafe path");
    }
    let generated = format!("/og/{}.png", publication.publication_id);
    if path == generated {
        return Ok(url.to_string());
    }
    let relative = path
        .strip_prefix(public.path())
        .filter(|relative| !relative.is_empty())
        .ok_or("a URL outside the link")?;
    if relative.split('/').any(unsafe_segment) {
        return Err("a URL with an unsafe path");
    }
    Ok(url.to_string())
}

/// True for an empty segment, `.` or `..` (also percent-encoded), or one that
/// hides a path separator behind percent-encoding.
fn unsafe_segment(segment: &str) -> bool {
    let mut decoded = Vec::with_capacity(segment.len());
    let bytes = segment.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let hex = |byte: u8| char::from(byte).to_digit(16);
        match (
            bytes[at],
            bytes.get(at + 1).and_then(|b| hex(*b)),
            bytes.get(at + 2).and_then(|b| hex(*b)),
        ) {
            (b'%', Some(high), Some(low)) => {
                decoded.push((high * 16 + low) as u8);
                at += 3;
            }
            (byte, _, _) => {
                decoded.push(byte);
                at += 1;
            }
        }
    }
    decoded.is_empty()
        || decoded == b"."
        || decoded == b".."
        || decoded.iter().any(|byte| matches!(byte, b'/' | b'\\' | 0))
}

/// Checks the publication the server returned before its URL is printed.
///
/// The publication must belong to the requested artifact and, when one is
/// given, the expected version. The URL must be an `https` URL, or
/// `http` on a loopback address for local testing, with no user information.
/// The URL is printed in its parsed form, which percent-encodes any control or
/// space character a broken server could send to a terminal.
pub fn checked_public_url(
    publication: &PublicationResponse,
    artifact_id: &ArtifactId,
    version_id: Option<&VersionId>,
) -> CliResult<String> {
    let invalid = |reason: &str| {
        CliError::local(Error::Unavailable(format!(
            "the server returned {reason}; no URL is shown"
        )))
    };
    if &publication.artifact_id != artifact_id
        || version_id.is_some_and(|expected| &publication.version_id != expected)
    {
        return Err(invalid("a publication for a different version"));
    }
    if publication.access_state != AccessState::Public {
        return Err(invalid("a publication that is not public"));
    }
    let url = checked_origin(&publication.url).map_err(invalid)?;
    let named = url
        .path()
        .strip_prefix("/p/")
        .and_then(|rest| rest.split_once('/'))
        .and_then(|(segment, _)| parse_publication_segment(segment));
    if named.is_none_or(|named| named.publication_id != publication.publication_id) {
        return Err(invalid("a URL that does not name the publication"));
    }
    Ok(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use etalink_core::{PublicationId, Timestamp};

    fn publication(url: &str) -> PublicationResponse {
        PublicationResponse {
            artifact_id: ArtifactId::parse("art_00000000000000000000000000000001").unwrap(),
            version_id: VersionId::parse("ver_00000000000000000000000000000002").unwrap(),
            publication_id: PublicationId::parse("pub_00000000000000000000000000000003").unwrap(),
            access_state: AccessState::Public,
            published_at: Timestamp::from_unix_seconds(1_800_000_000).unwrap(),
            follows_latest: true,
            expires_at: None,
            url: url.to_owned(),
            preview_image_url: None,
        }
    }

    fn check(url: &str) -> CliResult<String> {
        let publication = publication(url);
        let artifact_id = publication.artifact_id.clone();
        let version_id = publication.version_id.clone();
        checked_public_url(&publication, &artifact_id, Some(&version_id))
    }

    #[test]
    fn https_and_loopback_urls_naming_the_publication_are_accepted() {
        for url in [
            "https://share.example.com/p/pub_00000000000000000000000000000003/",
            "https://share.example.com/p/physics-demo-pub_00000000000000000000000000000003/",
            "http://127.0.0.1:8788/p/pub_00000000000000000000000000000003/",
        ] {
            assert_eq!(check(url).unwrap(), url);
        }
    }

    #[test]
    fn other_urls_are_refused() {
        for url in [
            "http://share.example.com/p/pub_00000000000000000000000000000003/",
            "https://user:pw@share.example.com/p/pub_00000000000000000000000000000003/",
            "https://share.example.com/p/other/",
            "https://share.example.com/p/pub_00000000000000000000000000000009/",
            "https://share.example.com/x/pub_00000000000000000000000000000003/",
            "https://share.example.com/p/x/pub_00000000000000000000000000000003/",
            "https://share.example.com/p/Demo-pub_00000000000000000000000000000003/",
            "javascript:alert(1)",
            "not a url",
        ] {
            assert!(check(url).is_err(), "{url}");
        }
    }

    const LINK: &str = "https://share.example.com/p/demo-pub_00000000000000000000000000000003/";

    fn preview(url: Option<&str>) -> (Option<String>, Vec<String>) {
        let mut publication = publication(LINK);
        publication.preview_image_url = url.map(str::to_owned);
        let mut notes = Vec::new();
        let checked =
            checked_preview_image_url(&publication, LINK, |note| notes.push(note.to_owned()));
        (checked, notes)
    }

    #[test]
    fn a_good_preview_image_url_is_kept_and_an_absent_one_is_silent() {
        for url in [
            "https://share.example.com/og/pub_00000000000000000000000000000003.png",
            "https://share.example.com/p/demo-pub_00000000000000000000000000000003/og.png",
            "https://share.example.com/p/demo-pub_00000000000000000000000000000003/img/a%20b.jpg",
        ] {
            assert_eq!(preview(Some(url)), (Some(url.to_owned()), Vec::new()));
        }
        assert_eq!(preview(None), (None, Vec::new()));
        // Loopback http is accepted when the link is on the same origin.
        let local = "http://127.0.0.1:8788/p/pub_00000000000000000000000000000003/";
        let mut publication = publication(local);
        publication.preview_image_url =
            Some("http://127.0.0.1:8788/og/pub_00000000000000000000000000000003.png".to_owned());
        assert!(checked_preview_image_url(&publication, local, |_| ()).is_some());
    }

    #[test]
    fn a_bad_preview_image_url_is_left_out_with_a_note_that_omits_the_value() {
        let id = "pub_00000000000000000000000000000003";
        let other = "pub_00000000000000000000000000000009";
        for url in [
            "http://example.com/x.png".to_owned(),
            "https://user@host.example.com/x.png".to_owned(),
            "javascript:alert(1)".to_owned(),
            "not a url".to_owned(),
            // Another host, port, or scheme.
            format!("https://evil.example.org/og/{id}.png"),
            format!("https://share.example.com:8443/og/{id}.png"),
            format!("http://share.example.com/og/{id}.png"),
            // Query and fragment.
            format!("https://share.example.com/og/{id}.png?x=1"),
            format!("https://share.example.com/og/{id}.png?"),
            format!("https://share.example.com/og/{id}.png#top"),
            format!("https://share.example.com/p/demo-{id}/og.png?x"),
            // Another publication, or trailing junk.
            format!("https://share.example.com/og/{other}.png"),
            format!("https://share.example.com/og/{id}.png/x"),
            format!("https://share.example.com/og/{id}.pngx"),
            format!("https://share.example.com/og/{id}"),
            format!("https://share.example.com/og/x/../{id}.png"),
            // Another /p/ segment, or the link itself.
            format!("https://share.example.com/p/{id}/og.png"),
            format!("https://share.example.com/p/demo-{other}/og.png"),
            format!("https://share.example.com/p/demo-{id}/"),
            format!("https://share.example.com/p/demo-{id}"),
            // Traversal, plain, encoded, and otherwise disguised.
            format!("https://share.example.com/p/demo-{id}/../x.png"),
            format!("https://share.example.com/p/demo-{id}/a/../x.png"),
            format!("https://share.example.com/p/demo-{id}/%2e%2e/x.png"),
            format!("https://share.example.com/p/demo-{id}/%2E%2E/x.png"),
            format!("https://share.example.com/p/demo-{id}/.%2e/x.png"),
            format!("https://share.example.com/p/demo-{id}/./x.png"),
            format!("https://share.example.com/p/demo-{id}/a//x.png"),
            format!("https://share.example.com/p/demo-{id}/a%2f..%2fx.png"),
            format!("https://share.example.com/p/demo-{id}/..\\x.png"),
            // Characters the URL parser would drop or rewrite: tab, CR, LF
            // alone and around dot segments (plain and encoded), spaces,
            // backslashes, NUL, and other controls.
            format!("https://share.example.com/p/demo-{id}/\t..\t/other-{other}/card.png"),
            format!("https://share.example.com/p/demo-{id}/\r..\r/other-{other}/card.png"),
            format!("https://share.example.com/p/demo-{id}/\n..\n/other-{other}/card.png"),
            format!("https://share.example.com/p/demo-{id}/.\t./x.png"),
            format!("https://share.example.com/p/demo-{id}/%2e\t%2e/x.png"),
            format!("https://share.example.com/p/demo-{id}/%2E%2e\n/x.png"),
            format!("https://share.example.com/p/demo-{id}/\t%2E%2e/x.png"),
            format!("https://share.example.com/p/demo-{id}/.\r/x.png"),
            format!("https://share.example.com/p/demo-{id}/og\t.png"),
            format!("https://share.example.com/og/{id}.\tpng"),
            format!("https://share.example.com/o\ng/{id}.png"),
            format!("https://share.exa\tmple.com/og/{id}.png"),
            format!(" https://share.example.com/og/{id}.png"),
            format!("https://share.example.com/og/{id}.png "),
            format!("\thttps://share.example.com/og/{id}.png"),
            format!("https://share.example.com/og/{id}.png\n"),
            format!("https://share.example.com/p/demo-{id}/a b.png"),
            format!("https://share.example.com\\og\\{id}.png"),
            format!("https://share.example.com/p/demo-{id}/..\\..\\x.png"),
            format!("https://share.example.com/p/demo-{id}/%5c..%5cx.png"),
            format!("https://share.example.com/p/demo-{id}/a\0b.png"),
            format!("https://share.example.com/og/{id}.png\0"),
            format!("https://share.example.com/p/demo-{id}/a\u{7f}b.png"),
            format!("https://share.example.com/p/demo-{id}/\u{e9}.png"),
            format!("https://share.example.com/p/demo-{id}/%2E%2e/other-{other}/card.png"),
            format!("https://share.example.com/p/demo-{id}/%2e%2E/other-{other}/card.png"),
            format!("https://share.example.com/p/demo-{id}/x/%2e/y.png"),
            String::new(),
        ] {
            let (checked, notes) = preview(Some(&url));
            assert_eq!(checked, None, "{url}");
            assert_eq!(notes.len(), 1, "{url}");
            for part in ["example", "alert", "pub_", "%2e", ".png"] {
                assert!(!notes[0].contains(part), "{}", notes[0]);
            }
        }
    }

    #[test]
    fn a_publication_for_another_version_is_refused() {
        let publication =
            publication("https://share.example.com/p/pub_00000000000000000000000000000003/");
        let other = VersionId::parse("ver_00000000000000000000000000000009").unwrap();
        assert!(checked_public_url(&publication, &publication.artifact_id, Some(&other)).is_err());
    }
}
