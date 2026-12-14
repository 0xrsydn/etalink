//! The routes of a site origin: one `direct-v1` publication, served from the
//! root of its own host.
//!
//! URL shape: `https://<32 hex>.<site domain>/{path}`. The label is the
//! publication identifier without its prefix, so the host is the capability,
//! as the path segment is on the share origin. Every failure answers the same
//! plain `404`: a host that names no publication, an unknown or withdrawn
//! publication, a version of another Presentation Profile, an unknown path,
//! and any method but `GET` and `HEAD`. A version whose profile the
//! configuration no longer enables is the plain `503`.
//!
//! Only a version committed with `direct-v1` is served here. A publication of
//! any other profile has no site origin, so content that was admitted for the
//! sandbox is never given an origin with storage.
//!
//! There is no canonical redirect, no link preview stub, and no version
//! route. A response carries the direct policy (see
//! [`PublicView::content_security_policy`]) and the isolation headers.
//!
//! Nothing here logs a host: it names the publication.

use axum::Extension;

use super::{
    ApiResult, AppState, Error, HeaderMap, Method, Path, PathRejection, Peer, PresentationProfile,
    PublicView, PublicationId, Response, Router, State, Target, Uri, any, download, find_path,
    index_page, root_target, served_profile, site_error, site_not_found,
};
use etalink_core::publication_segment;

/// The publication a site request names, set by the host dispatch. `None`: a
/// host inside the site domain that names none.
#[derive(Debug, Clone)]
pub(super) struct Requested(pub(super) Option<PublicationId>);

/// Builds the site router. Every path is a file path: nothing is reserved.
pub(super) fn router(state: AppState) -> Router {
    Router::new()
        .route("/", any(serve_root))
        .route("/{*path}", any(serve_path))
        .fallback(site_not_found)
        .layer(axum::middleware::from_fn(crate::request_log::record_route))
        .with_state(state)
}

/// `/`: the entrypoint, the only file, or a generated file index.
async fn serve_root(
    State(state): State<AppState>,
    Extension(requested): Extension<Requested>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
    peer: Peer,
) -> Response {
    match try_serve(&state, &requested, &method, &headers, &uri, None, peer).await {
        Ok(response) => response,
        Err(error) => site_error(&error),
    }
}

/// `/{path}`: one file of the published inventory.
async fn serve_path(
    State(state): State<AppState>,
    Extension(requested): Extension<Requested>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<String>, PathRejection>,
) -> Response {
    // A path that does not decode names no file.
    let Ok(Path(path)) = path else {
        return site_not_found().await;
    };
    match try_serve(
        &state,
        &requested,
        &method,
        &headers,
        &uri,
        Some(&path),
        Peer(None),
    )
    .await
    {
        Ok(response) => response,
        Err(error) => site_error(&error),
    }
}

/// Serves one request of a site origin.
///
/// Order: the method is `GET` or `HEAD` (else `404`); the host names a
/// publication that resolves (else `404`); the version it serves now was
/// committed with `direct-v1` (else `404`) and that profile is enabled (else
/// `503`); the path names a committed file (else `404`).
async fn try_serve(
    state: &AppState,
    requested: &Requested,
    method: &Method,
    headers: &HeaderMap,
    uri: &Uri,
    path: Option<&str>,
    peer: Peer,
) -> ApiResult<Response> {
    let (Some(_), Some(site_base)) = (state.public_base(), state.site_base()) else {
        return Err(Error::NotFound.into());
    };
    if *method != Method::GET && *method != Method::HEAD {
        return Err(Error::NotFound.into());
    }
    let publication_id = requested.0.as_ref().ok_or(Error::NotFound)?;
    let resolved = state.metadata().resolve_publication(publication_id).await?;
    let version = &resolved.version;
    if version.presentation_profile != Some(PresentationProfile::DirectV1) {
        return Err(Error::NotFound.into());
    }
    let profile = served_profile(state, version)?;
    let target = match path {
        None => root_target(version),
        Some(path) => Target::File(find_path(version, path).ok_or(Error::NotFound)?),
    };
    let view = PublicView {
        scope: site_base.origin(publication_id),
        profile,
    };
    let include_body = *method != Method::HEAD;
    let response = match target {
        Target::File(entry) => {
            download::respond(state, headers, version, entry, include_body, &view).await?
        }
        Target::Index => index_page(version, &view, include_body),
    };
    if path.is_none()
        && let Some(counter) = state.view_counter()
        && let Ok(now) = state.now()
    {
        // Filed under the share path, where every other view of the
        // publication is filed.
        let canonical = publication_segment(&resolved.title, publication_id);
        let page = crate::umami::Page {
            canonical: &canonical,
            title: &resolved.title,
            uri,
        };
        counter.observe(
            method,
            headers,
            peer,
            publication_id,
            &page,
            response.status(),
            now,
        );
    }
    Ok(response)
}
