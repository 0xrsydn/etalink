//! `list`: the caller's live artifacts, newest first.
//!
//! A URL from the server is printed only after the same checks `make-public`
//! applies; an entry whose URL fails them is listed without it, with a note.

use reqwest::Url;

use etalink_core::net::is_loopback;

use etalink_core::{AccessState, ArtifactListQuery, parse_kind, parse_publication_segment};

use crate::cli::ListArgs;
use crate::client::ApiClient;
use crate::credential;
use crate::diagnostics::Diagnostics;
use crate::failure::{CliError, CliResult};
use crate::report::{Executed, ListReport};
use crate::settings::Settings;

/// Runs `list`.
pub async fn execute(
    args: &ListArgs,
    settings: &Settings,
    diagnostics: Diagnostics,
) -> Executed<ListReport> {
    let query = query_from(args)?;
    let credential = credential::load(&settings.credential, diagnostics)?;
    let client = ApiClient::new(settings, credential)?;
    let mut listing = client.list_artifacts(&query).await?;
    for entry in &mut listing.artifacts {
        if let Some(url) = entry.url.take() {
            match checked_url(&url) {
                Some(url) => entry.url = Some(url),
                None => {
                    diagnostics.note("the server returned an invalid public URL; it is not shown")
                }
            }
        }
    }
    Ok(ListReport {
        artifacts: listing.artifacts,
    })
}

/// Maps and validates the filters before any request is made.
fn query_from(args: &ListArgs) -> CliResult<ArtifactListQuery> {
    let query = ArtifactListQuery {
        kind: args
            .kind
            .as_deref()
            .map(parse_kind)
            .transpose()
            .map_err(CliError::local)?,
        access: match (args.public, args.private) {
            (true, _) => Some(AccessState::Public),
            (_, true) => Some(AccessState::Private),
            _ => None,
        },
        q: args.title.clone(),
        limit: args.limit,
    };
    query.validate().map_err(CliError::local)?;
    Ok(query)
}

/// An `https` URL (or `http` on loopback) under `/p/{slug}-pub_…/` or
/// `/p/pub_…/`, in parsed form.
pub fn checked_url(text: &str) -> Option<String> {
    let url = Url::parse(text).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let loopback = url
        .host_str()
        .map(|host| host.trim_start_matches('[').trim_end_matches(']'))
        .and_then(|host| host.parse().ok())
        .is_some_and(is_loopback);
    let scheme_ok = url.scheme() == "https" || (url.scheme() == "http" && loopback);
    let names_publication = url
        .path()
        .strip_prefix("/p/")
        .and_then(|rest| rest.split_once('/'))
        .and_then(|(segment, _)| parse_publication_segment(segment))
        .is_some();
    (scheme_ok && names_publication).then(|| url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_publication_urls_on_https_are_kept() {
        for kept in [
            "https://share.example.com/p/pub_00000000000000000000000000000003/",
            "https://share.example.com/p/physics-demo-pub_00000000000000000000000000000003/",
            "http://127.0.0.1:8788/p/pub_00000000000000000000000000000003/",
        ] {
            assert_eq!(checked_url(kept).as_deref(), Some(kept), "{kept}");
        }
        for refused in [
            "http://share.example.com/p/pub_00000000000000000000000000000003/",
            "https://share.example.com/p/pub_0/",
            "https://share.example.com/p/Bad--slug-pub_00000000000000000000000000000003/",
            "https://share.example.com/p/pub_00000000000000000000000000000003",
            "https://share.example.com/other/",
            "https://u:p@share.example.com/p/pub_0/",
            "javascript:alert(1)",
        ] {
            assert!(checked_url(refused).is_none(), "{refused}");
        }
    }
}
