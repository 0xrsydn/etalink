//! The public read-only viewer for published versions.
//!
//! URL shape: `{base}/p/{slug}-{publicationId}/{path}`. The `pub_…` identifier
//! is the only capability a viewer needs, so every failure — malformed
//! identifier, unknown or withdrawn publication, tombstoned artifact, unknown
//! path — answers the same plain `404`.
//!
//! Slugs. The slug is derived from the title of the version the link was
//! created with (see [`etalink_core::slug`]), so a link's URL never changes,
//! even when a later version of an artifact link has another title. The slug
//! selects nothing. A request whose segment is not the canonical one — a bare
//! identifier or any other well-formed slug — is answered with a `308` to the
//! canonical segment,
//! keeping the rest of the path and the query. The redirect happens only after
//! the identifier resolves, so it discloses nothing to a viewer without the
//! capability. Pages are therefore always served under their canonical prefix,
//! which is also the scope of their content security policy.
//!
//! Browser isolation. Every response carries a `Content-Security-Policy` with
//! the `sandbox` directive and without `allow-same-origin`. The browser then
//! runs a published page in an opaque origin: it cannot read or set cookies,
//! use storage, or read responses from any other origin, including other
//! services on the same registrable domain, and it is not same-origin with any
//! other publication. The fetch directives confine loads and connections to the
//! publication's own path, so a page cannot load another publication's files
//! or contact a third-party host. The policy comes from the server, not from the
//! uploaded bytes, so a page cannot remove it.
//!
//! Served types. The committed media type comes from content inspection, which
//! cannot tell a script or a plain stylesheet from text, so both are recorded
//! as `text/plain`. With `nosniff`, a browser would refuse to run or apply them.
//! This viewer therefore serves a `text/plain` file whose path ends in `.js`,
//! `.mjs`, or `.css` as `text/javascript` or `text/css`. No other type is ever
//! derived from a path. The change grants nothing the sandbox does not already
//! allow — an HTML page may run inline scripts — and it never turns text into
//! HTML. The committed inventory is unchanged.
//!
//! SVG. An `image/svg+xml` file is an image for a page to show. SVG can carry
//! script, and a viewer can open the file's URL directly, where it is a
//! document. Its response therefore carries its own policy, stricter than a
//! page's: `sandbox` without `allow-scripts`, no script source, and no network
//! source, so it runs nothing and requests no subresource in any profile. A
//! viewer can still follow a link out of it, as out of any page.
//!
//! Range reads. A sandboxed page's fetches of its own files are cross-origin,
//! so a range reader (a PMTiles map, DuckDB-WASM) needs CORS for them: every
//! file response exposes the range headers to scripts, `OPTIONS` on a file
//! answers a narrow preflight for `Range` (see [`preflight`]), and `If-Range`
//! is evaluated, after the same authorization as a `GET`.
//!
//! Freshness. Responses are `Cache-Control: no-cache` with the content digest as
//! the entity tag, so a browser revalidates each use and a withdrawal or a
//! tombstone takes effect on the next request.
//!
//! Presentation Profiles. A version committed with the `data-viewer-v1`
//! profile (see `docs/DATA_VIEWER.md`) is served differently, and only while
//! the configuration enables that profile; otherwise every path of its
//! publication is the plain `503` and the default policy is never substituted:
//!
//! - Its files are served under a version route,
//!   `/p/{canonical}/_v/{versionId}/{path}`, which answers only while the
//!   publication serves that version now. The stable paths answer a `307` to
//!   the version route with `Cache-Control: no-store`, after the link preview
//!   stub has had its turn at the root. A page, its runtime, and its data
//!   therefore come from one version, and a page left open after an update gets
//!   the uniform `404` instead of the next version's bytes.
//! - Its policy permits WebAssembly compilation (`'wasm-unsafe-eval'`, not
//!   `'unsafe-eval'`) and `blob:` workers, with the version route as scope.
//! - Its stable paths answer no preflight; the version route answers it.
//!
//! A version of the default profile has no version route (`404`) and is served
//! from its stable paths.
//!
//! Site origins. A version committed with the `direct-v1` profile (see
//! `docs/DIRECT_SITES.md`) is never served from this origin. Its bytes are
//! served only from the publication's own host inside the site domain
//! (`[public] site_base_url`), by the [`site`] module, without the sandbox.
//! Here, every stable path of its publication answers a `307` to the same path
//! on that host, after the link preview stub has had its turn at the root, and
//! it has no version route (`404`).
//!
//! The `Host` header decides which of the two a request reaches, before any
//! route is matched ([`router`]): a host inside the site domain gets the site
//! routes only, so `/p/…`, `/og/…`, and `/healthz` do not exist there, and any
//! other host gets the routes of this module only. A page of one site
//! therefore cannot load another publication into its own origin.
//!
//! Nothing in this module logs a publication identifier: it is a bearer
//! capability, and logs outlive a withdrawal.

use axum::Router;
use axum::body::Body;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use tower::ServiceExt;

use etalink_core::{
    Error, ErrorCode, InventoryEntry, PresentationProfile, PublicationId, VersionDetail, VersionId,
    media, parse_publication_segment, publication_segment,
};

use crate::AppState;
use crate::download::{self, Presentation};
use crate::error::{ApiError, ApiResult};
use crate::preview;
use crate::site_origin::HostClass;
use crate::views::Peer;

mod site;

/// Builds the public router.
///
/// Without a site base it is the share router alone. With one, the `Host`
/// header selects the router ([`crate::SiteBase::classify`]): the site routes
/// for a host inside the site domain, the share routes for any other.
pub(crate) fn router(state: AppState) -> Router {
    routed(state).layer(axum::middleware::from_fn(crate::request_log::public))
}

fn routed(state: AppState) -> Router {
    let share = share_router(state.clone());
    let Some(site_base) = state.site_base().cloned() else {
        return share;
    };
    let sites = site::router(state);
    Router::new().fallback(move |mut request: Request| {
        let share = share.clone();
        let sites = sites.clone();
        let site_base = site_base.clone();
        async move {
            let class = site_base.classify(request.headers().get_all(header::HOST));
            let answered = match class {
                HostClass::Other => share.oneshot(request).await,
                HostClass::Site(publication) => {
                    request
                        .extensions_mut()
                        .insert(site::Requested(publication));
                    sites.oneshot(request).await
                }
            };
            answered.unwrap_or_else(|never| match never {})
        }
    })
}

/// The routes of the share origin.
fn share_router(state: AppState) -> Router {
    Router::new()
        // Like every other route here, any method but GET and HEAD is the
        // uniform 404, never a method router's `405` with an `Allow` header.
        .route("/healthz", any(health))
        // Every method reaches these handlers: `OPTIONS` on a file is the range
        // preflight, and any other method but GET and HEAD is the uniform 404
        // (a method router would answer `405` with an `Allow` header).
        .route("/p/{segment}", any(redirect_to_root))
        .route("/p/{segment}/", any(serve_root))
        .route("/p/{segment}/{*path}", any(serve_path))
        // Version routes of a data-viewer publication. The static `_v` segment
        // wins over the catch-all above, and no bundle path can start with `_`.
        // Every method reaches the handler: `OPTIONS` is the range preflight,
        // and anything but GET, HEAD, and OPTIONS is the uniform 404.
        .route(
            &format!("/p/{{segment}}/{VERSION_SEGMENT}/{{version}}/"),
            any(serve_version_root),
        )
        .route(
            &format!("/p/{{segment}}/{VERSION_SEGMENT}/{{version}}/{{*path}}"),
            any(serve_version_path),
        )
        // Every method reaches the handler, which answers all but GET and HEAD with
        // the uniform 404 (a method-router fallback would add an `Allow` header).
        .route("/og/{file}", any(serve_card))
        .fallback(not_found)
        .layer(axum::middleware::from_fn(crate::request_log::record_route))
        .with_state(state)
}

/// The reserved first segment of a version route.
const VERSION_SEGMENT: &str = "_v";

/// Response headers a range reader must be able to read from script.
const EXPOSED_HEADERS: &str = "Accept-Ranges, Content-Range, Content-Length, ETag";

/// How long a browser may reuse a preflight answer. A cached preflight grants
/// nothing by itself: every actual request is authorized again.
const PREFLIGHT_MAX_AGE_SECONDS: &str = "600";

/// Liveness probe for the reverse proxy.
async fn health(method: Method) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return not_found().await;
    }
    plain(StatusCode::OK, "ok")
}

/// `/p/{segment}` → `/p/{canonical}/`, so relative links inside a page resolve
/// under the publication.
async fn redirect_to_root(State(state): State<AppState>, method: Method, uri: Uri) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return not_found().await;
    }
    let redirected = async {
        let resolved = resolve(&state, &uri).await?;
        served_profile(&state, &resolved.version)?;
        Ok::<_, ApiError>(redirect(&uri, &resolved.canonical))
    };
    match redirected.await {
        Ok(response) => response,
        Err(error) => public_error(&error),
    }
}

/// `/p/{segment}/`: the entrypoint, the only file, or a generated file index.
async fn serve_root(
    State(state): State<AppState>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
    peer: Peer,
) -> Response {
    respond(&state, &method, &headers, &uri, None, peer).await
}

/// `/p/{segment}/{path}`: one file of the published inventory.
async fn serve_path(
    State(state): State<AppState>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Response {
    // A path that does not decode (for example `%FF`) names no file: the
    // uniform 404, never the extractor's own 400.
    let Ok(Path((_, path))) = path else {
        return not_found().await;
    };
    respond(&state, &method, &headers, &uri, Some(&path), Peer(None)).await
}

/// `/p/{segment}/_v/{versionId}/`: the entrypoint of that version.
async fn serve_version_root(
    State(state): State<AppState>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    match try_version(&state, &method, &headers, &uri, None).await {
        Ok(response) => response,
        Err(error) => public_error(&error),
    }
}

/// `/p/{segment}/_v/{versionId}/{path}`: one file of that version.
async fn serve_version_path(
    State(state): State<AppState>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<(String, String, String)>, PathRejection>,
) -> Response {
    let Ok(Path((_, _, path))) = path else {
        return not_found().await;
    };
    match try_version(&state, &method, &headers, &uri, Some(&path)).await {
        Ok(response) => response,
        Err(error) => public_error(&error),
    }
}

/// Serves a version route.
///
/// Order: the publication resolves (else `404`); the version named by the URL,
/// parsed as sent, is the one it serves now (else `404`); that version has an
/// enabled data-viewer profile (default profile or `direct-v1`: `404`;
/// disabled: `503`); the
/// method is `GET`, `HEAD`, or `OPTIONS` (else `404`); the segment is canonical
/// (else a `308` to the same version route); the path names
/// a committed file (else `404`). Only then is the method considered, so a
/// preflight, a `HEAD`, a range, and a conditional request are authorized
/// exactly like a `GET`, and a `304` is never produced for another version.
async fn try_version(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
    uri: &Uri,
    path: Option<&str>,
) -> ApiResult<Response> {
    let Some(base) = state.public_base() else {
        return Err(Error::NotFound.into());
    };
    let Resolved {
        canonical, version, ..
    } = resolve(state, uri).await?;
    let requested = raw_version(uri).ok_or(Error::NotFound)?;
    if requested != version.version_id {
        return Err(Error::NotFound.into());
    }
    // Only a data-viewer version has a version route.
    let Some(profile @ PresentationProfile::DataViewerV1) = served_profile(state, &version)? else {
        return Err(Error::NotFound.into());
    };
    // A method the route never answers is the uniform 404 here, before a
    // canonical redirect could answer it.
    if !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return Err(Error::NotFound.into());
    }
    if raw_segment(uri) != Some(canonical.as_str()) {
        return Ok(redirect(uri, &canonical));
    }
    let target = match path {
        None => root_target(&version),
        Some(path) => Target::File(find_path(&version, path).ok_or(Error::NotFound)?),
    };
    if *method == Method::OPTIONS {
        return preflight(headers);
    }
    if *method != Method::GET && *method != Method::HEAD {
        return Err(Error::NotFound.into());
    }
    let view = PublicView {
        scope: format!(
            "{base}/p/{canonical}/{VERSION_SEGMENT}/{}/",
            version.version_id
        ),
        profile: Some(profile),
    };
    let include_body = *method != Method::HEAD;
    match target {
        Target::File(entry) => {
            download::respond(state, headers, &version, entry, include_body, &view).await
        }
        Target::Index => Ok(index_page(&version, &view, include_body)),
    }
}

/// The version identifier of a version route, parsed as sent.
fn raw_version(uri: &Uri) -> Option<VersionId> {
    let mut segments = uri.path().strip_prefix("/p/")?.split('/');
    let _publication = segments.next()?;
    if segments.next()? != VERSION_SEGMENT {
        return None;
    }
    VersionId::parse(segments.next()?).ok()
}

/// The Presentation Profile a version is served with.
///
/// `None` is the default profile. A profile the configuration does not enable
/// is `unavailable`: the public viewer answers its plain `503`, and never
/// serves the version under another profile.
fn served_profile(
    state: &AppState,
    version: &VersionDetail,
) -> Result<Option<PresentationProfile>, Error> {
    match version.presentation_profile {
        None => Ok(None),
        Some(profile) if state.profile_enabled(profile) => Ok(Some(profile)),
        Some(_) => Err(Error::Unavailable(
            "the version's presentation profile is not enabled".to_owned(),
        )),
    }
}

/// Answers a CORS preflight for a range read, or refuses it.
///
/// Only `GET` and `HEAD` with no request header other than `Range` are
/// allowed. Anything else is the uniform `404`, which a browser treats as a
/// failed preflight.
fn preflight(headers: &HeaderMap) -> ApiResult<Response> {
    let method = headers
        .get(header::ACCESS_CONTROL_REQUEST_METHOD)
        .and_then(|value| value.to_str().ok());
    if !matches!(method, Some("GET" | "HEAD")) {
        return Err(Error::NotFound.into());
    }
    let mut asks_for_range = false;
    for value in headers.get_all(header::ACCESS_CONTROL_REQUEST_HEADERS) {
        let text = value.to_str().map_err(|_| Error::NotFound)?;
        for name in text
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if !name.eq_ignore_ascii_case("range") {
                return Err(Error::NotFound.into());
            }
            asks_for_range = true;
        }
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    let response_headers = response.headers_mut();
    base_headers(response_headers);
    cross_origin_headers(response_headers);
    response_headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, HEAD"),
    );
    if asks_for_range {
        response_headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("range"),
        );
    }
    response_headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static(PREFLIGHT_MAX_AGE_SECONDS),
    );
    Ok(response)
}

/// A `307` from a stable path to the same path under the version route.
///
/// Temporary and `no-store`, so every visit resolves the publication again
/// and an update moves the next visit to the new version. The rest of the path
/// and the query are copied as sent, like the canonical redirect.
fn version_redirect(uri: &Uri, canonical: &str, version_id: &VersionId) -> Response {
    let rest = uri
        .path()
        .strip_prefix("/p/")
        .and_then(|rest| rest.find('/').map(|at| &rest[at..]))
        .unwrap_or("/");
    let mut location = format!("/p/{canonical}/{VERSION_SEGMENT}/{version_id}{rest}");
    if let Some(query) = uri.query() {
        location.push('?');
        location.push_str(query);
    }
    let mut response = StatusCode::TEMPORARY_REDIRECT.into_response();
    let headers = response.headers_mut();
    if let Ok(location) = HeaderValue::from_str(&location) {
        headers.insert(header::LOCATION, location);
    }
    base_headers(headers);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    cross_origin_headers(headers);
    response
}

/// The site origin of a publication, without a trailing `/`.
///
/// A state that enables `direct-v1` without a site base cannot serve the
/// version anywhere: `unavailable`, never another origin.
fn site_origin(state: &AppState, publication_id: &PublicationId) -> Result<String, Error> {
    state
        .site_base()
        .map(|site_base| site_base.origin(publication_id))
        .ok_or_else(|| Error::Unavailable("no site base is configured".to_owned()))
}

/// A `307` from a stable path to the same path on the publication's site
/// origin.
///
/// Temporary and `no-store`, like [`version_redirect`]: every visit resolves
/// the publication again, so an update to a version of another profile, a
/// withdrawal, or a disabled profile takes effect on the next visit. The rest
/// of the path and the query are copied as sent.
fn site_redirect(uri: &Uri, origin: &str) -> Response {
    let rest = uri
        .path()
        .strip_prefix("/p/")
        .and_then(|rest| rest.find('/').map(|at| &rest[at..]))
        .unwrap_or("/");
    let mut location = format!("{origin}{rest}");
    if let Some(query) = uri.query() {
        location.push('?');
        location.push_str(query);
    }
    let mut response = StatusCode::TEMPORARY_REDIRECT.into_response();
    let headers = response.headers_mut();
    if let Ok(location) = HeaderValue::from_str(&location) {
        headers.insert(header::LOCATION, location);
    }
    base_headers(headers);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    cross_origin_headers(headers);
    response
}

/// `/og/{publicationId}.png`: the generated card of the version a publication
/// serves now. Without link previews it is a `404`, like any unknown path.
async fn serve_card(
    State(state): State<AppState>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return not_found().await;
    }
    match try_card(&state, &method, &headers, &uri).await {
        Ok(response) => response,
        Err(error) => public_error(&error),
    }
}

async fn try_card(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
    uri: &Uri,
) -> ApiResult<Response> {
    if state.public_base().is_none() {
        return Err(Error::NotFound.into());
    }
    let Some(preview) = state.link_preview() else {
        return Err(Error::NotFound.into());
    };
    // Parsed as sent. Nothing is answered before the identifier resolves.
    let publication_id = preview::og_identifier(uri.path()).ok_or(Error::NotFound)?;
    let resolved = state
        .metadata()
        .resolve_publication(&publication_id)
        .await?;
    // A version whose profile is disabled discloses nothing, its card included.
    served_profile(state, &resolved.version)?;
    preview::card_response(preview, headers, &resolved.version, method != Method::HEAD).await
}

/// Any other path.
async fn not_found() -> Response {
    public_error(&ApiError::new(Error::NotFound))
}

async fn respond(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
    uri: &Uri,
    path: Option<&str>,
    peer: Peer,
) -> Response {
    match try_respond(state, method, headers, uri, path, peer).await {
        Ok(response) => response,
        Err(error) => public_error(&error),
    }
}

async fn try_respond(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
    uri: &Uri,
    path: Option<&str>,
    peer: Peer,
) -> ApiResult<Response> {
    let Some(base) = state.public_base() else {
        return Err(Error::NotFound.into());
    };
    // A method these routes never answer is the uniform 404 before anything
    // is resolved, so it discloses nothing.
    if !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return Err(Error::NotFound.into());
    }
    let Resolved {
        canonical,
        publication_id,
        title,
        version,
    } = resolve(state, uri).await?;
    let profile = served_profile(state, &version)?;
    if raw_segment(uri) != Some(canonical.as_str()) {
        return Ok(redirect(uri, &canonical));
    }
    // Everything after this point answers the canonical segment; an open of
    // the root that succeeds is offered to the view counter below.
    let served = async {
        let include_body = method != Method::HEAD;
        let target = match path {
            None => root_target(&version),
            Some(path) => Target::File(find_path(&version, path).ok_or(Error::NotFound)?),
        };
        // The range preflight, authorized like a GET of the same file. Only
        // the default profile answers it here: a data-viewer page reads its
        // files under its version route, and a direct page is same-origin
        // with its files on its site origin. A preflight is never counted.
        if *method == Method::OPTIONS {
            if profile.is_some() {
                return Err(Error::NotFound.into());
            }
            return Ok((preflight(headers)?, false));
        }
        // The root answers a preview fetch with the preview page, and only when
        // link previews are configured.
        let preview = state.link_preview().filter(|_| path.is_none());
        if let Some(preview) = preview
            && preview::wants_stub(headers, root_is_html(&target))
        {
            // The paths under the root that always answer the files a browser
            // finds at the root: the one file, or every file of the generated
            // index. The stub links to them for a person who gets it by mistake.
            // For a direct version they are on its site origin.
            let files_under = match profile {
                Some(PresentationProfile::DirectV1) => site_origin(state, &publication_id)?,
                _ => format!("{base}/p/{canonical}"),
            };
            let file_url = |entry: &InventoryEntry| {
                format!("{files_under}/{}", percent_encode(&entry.path, true))
            };
            let artifact_urls: Vec<String> = match &target {
                Target::File(entry) => vec![file_url(entry)],
                Target::Index => version.inventory.entries().iter().map(file_url).collect(),
            };
            return Ok((
                preview::stub_response(
                    preview,
                    base,
                    &canonical,
                    &publication_id,
                    &version,
                    &artifact_urls,
                    include_body,
                ),
                true,
            ));
        }
        if let Some(profile) = profile {
            let (mut response, counted) = match profile {
                // A data-viewer version is served only from its version route.
                PresentationProfile::DataViewerV1 => {
                    (version_redirect(uri, &canonical, &version.version_id), true)
                }
                // A direct version is served only from its site origin, which
                // counts the open when the browser arrives there.
                PresentationProfile::DirectV1 => (
                    site_redirect(uri, &site_origin(state, &publication_id)?),
                    false,
                ),
            };
            if preview.is_some() {
                preview::add_vary(&mut response);
            }
            return Ok((response, counted));
        }
        let view = PublicView {
            scope: format!("{base}/p/{canonical}/"),
            profile: None,
        };
        let mut response = match target {
            Target::File(entry) => {
                download::respond(state, headers, &version, entry, include_body, &view).await?
            }
            Target::Index => index_page(&version, &view, include_body),
        };
        if preview.is_some() {
            preview::add_vary(&mut response);
        }
        Ok::<_, ApiError>((response, true))
    };
    let (response, counted) = served.await?;
    if path.is_none()
        && counted
        && let Some(counter) = state.view_counter()
        && let Ok(now) = state.now()
    {
        let page = crate::umami::Page {
            canonical: &canonical,
            title: &title,
            uri,
        };
        counter.observe(
            method,
            headers,
            peer,
            &publication_id,
            &page,
            response.status(),
            now,
        );
    }
    Ok(response)
}

/// The publication segment of a `/p/…` request exactly as sent, before any
/// percent-decoding.
fn raw_segment(uri: &Uri) -> Option<&str> {
    uri.path().strip_prefix("/p/")?.split('/').next()
}

/// Resolves the request's publication segment to its canonical segment and
/// the version it serves now.
///
/// The segment is parsed as sent: a percent-encoded spelling is malformed, not
/// decoded into a valid one. A malformed segment, an unknown or withdrawn
/// publication, a tombstoned artifact, and a server without a public origin
/// are all `NotFound`.
async fn resolve(state: &AppState, uri: &Uri) -> ApiResult<Resolved> {
    if state.public_base().is_none() {
        return Err(Error::NotFound.into());
    }
    let segment = raw_segment(uri).ok_or(Error::NotFound)?;
    let parsed = parse_publication_segment(segment).ok_or(Error::NotFound)?;
    let resolved = state
        .metadata()
        .resolve_publication(&parsed.publication_id)
        .await?;
    // The segment a publication is served under: the slug of the title the
    // link was created with, then the identifier.
    let canonical = publication_segment(&resolved.title, &parsed.publication_id);
    Ok(Resolved {
        canonical,
        publication_id: parsed.publication_id,
        title: resolved.title,
        version: resolved.version,
    })
}

/// A resolved public link.
struct Resolved {
    /// The canonical `{slug}-{publicationId}` segment.
    canonical: String,
    /// The identifier the request presented.
    publication_id: PublicationId,
    /// Title the link was created with.
    title: String,
    /// The version served now.
    version: VersionDetail,
}

/// A `308` from `uri` to the same location under the canonical segment.
///
/// The remainder of the path and the query are copied from the request in
/// their original, still percent-encoded form, so nothing is decoded,
/// normalized, or reinterpreted on the way. A bare `/p/{segment}` gains the
/// trailing slash.
fn redirect(uri: &Uri, canonical: &str) -> Response {
    let rest = uri
        .path()
        .strip_prefix("/p/")
        .and_then(|rest| rest.find('/').map(|at| &rest[at..]))
        .unwrap_or("/");
    let mut location = format!("/p/{canonical}{rest}");
    if let Some(query) = uri.query() {
        location.push('?');
        location.push_str(query);
    }
    let mut response = StatusCode::PERMANENT_REDIRECT.into_response();
    if let Ok(location) = HeaderValue::from_str(&location) {
        response.headers_mut().insert(header::LOCATION, location);
    }
    base_headers(response.headers_mut());
    // Sent only after the identifier resolved, like the redirect itself.
    cross_origin_headers(response.headers_mut());
    response
}

/// What the root of a publication serves.
enum Target<'a> {
    File(&'a InventoryEntry),
    Index,
}

/// Whether the root answers a browser with an HTML page: an HTML file, or the
/// generated index.
fn root_is_html(target: &Target<'_>) -> bool {
    match target {
        Target::File(entry) => served_type(entry).starts_with("text/html"),
        Target::Index => true,
    }
}

/// The committed entrypoint, else the only file, else `index.html`, else a
/// generated index of the inventory.
fn root_target(version: &VersionDetail) -> Target<'_> {
    let entries = version.inventory.entries();
    if let Some(entrypoint) = &version.entrypoint
        && let Some(entry) = entries.iter().find(|entry| &entry.path == entrypoint)
    {
        return Target::File(entry);
    }
    if let [only] = entries {
        return Target::File(only);
    }
    match find_path(version, "index.html") {
        Some(entry) => Target::File(entry),
        None => Target::Index,
    }
}

/// Finds a file by its exact committed path. A path that ends in `/` names the
/// `index.html` inside that directory. Nothing is normalized: the committed
/// paths are canonical, so any other spelling simply does not match.
fn find_path<'a>(version: &'a VersionDetail, path: &str) -> Option<&'a InventoryEntry> {
    let wanted = if path.ends_with('/') {
        format!("{path}index.html")
    } else {
        path.to_owned()
    };
    version
        .inventory
        .entries()
        .iter()
        .find(|entry| entry.path == wanted)
}

/// Presentation of a published file.
struct PublicView {
    /// `{base}/p/{segment}/`, the version route of a data-viewer version, or
    /// the site origin of a direct version: the only source a page may load
    /// from.
    scope: String,
    /// The version's enabled Presentation Profile; `None` is the default.
    profile: Option<PresentationProfile>,
}

/// The policy of an SVG image opened as a document of its own.
///
/// A page shows an SVG file through `<img>` or CSS, where a browser runs no
/// script and loads nothing for it. Opened directly, the file is a document,
/// so it gets a policy stricter than a page's: `sandbox` without
/// `allow-scripts`, no script source, and no network source at all. Inline
/// styles and `data:` images and fonts still draw. It names no scope, so it is
/// the same for every publication and profile.
const SVG_POLICY: &str = "sandbox; \
     default-src 'none'; \
     style-src 'unsafe-inline'; \
     img-src data:; \
     font-src data:; \
     form-action 'none'; base-uri 'none'; frame-ancestors 'none'";

impl PublicView {
    /// The policy a response for `entry` carries; `None` is the generated
    /// index.
    fn policy_for(&self, entry: Option<&InventoryEntry>) -> String {
        if entry.is_some_and(|entry| entry.media_type.as_str() == media::SVG_MEDIA_TYPE) {
            return SVG_POLICY.to_owned();
        }
        self.content_security_policy()
    }

    fn content_security_policy(&self) -> String {
        let own = &self.scope;
        if self.profile == Some(PresentationProfile::DirectV1) {
            // No `sandbox`: the page runs in its site origin, which belongs to
            // this publication alone, so it may keep storage and register
            // workers there. Loads and connections stay inside that origin,
            // as in the default policy; a form may submit to it.
            return format!(
                "default-src 'none'; \
                 script-src {own} 'unsafe-inline' 'unsafe-eval' blob: data:; \
                 style-src {own} 'unsafe-inline' blob: data:; \
                 img-src {own} blob: data:; \
                 media-src {own} blob: data:; \
                 font-src {own} data:; \
                 connect-src {own} blob: data:; \
                 worker-src {own} blob:; manifest-src {own}; \
                 frame-src 'none'; object-src 'none'; \
                 form-action {own}; base-uri 'none'; frame-ancestors 'none'"
            );
        }
        if self.profile == Some(PresentationProfile::DataViewerV1) {
            // The default policy with three changes: WebAssembly compilation
            // without JavaScript string evaluation, no `blob:` or `data:`
            // scripts, and `blob:` workers. A worker inherits this policy, so
            // its loads stay inside the same scope.
            return format!(
                "sandbox allow-scripts allow-downloads; \
                 default-src 'none'; \
                 script-src {own} 'unsafe-inline' 'wasm-unsafe-eval'; \
                 style-src {own} 'unsafe-inline' blob: data:; \
                 img-src {own} blob: data:; \
                 media-src {own} blob: data:; \
                 font-src {own} data:; \
                 connect-src {own} blob: data:; \
                 worker-src blob:; frame-src 'none'; object-src 'none'; \
                 form-action 'none'; base-uri 'none'; frame-ancestors 'none'"
            );
        }
        format!(
            "sandbox allow-scripts allow-downloads; \
             default-src 'none'; \
             script-src {own} 'unsafe-inline' 'unsafe-eval' blob: data:; \
             style-src {own} 'unsafe-inline' blob: data:; \
             img-src {own} blob: data:; \
             media-src {own} blob: data:; \
             font-src {own} data:; \
             connect-src {own} blob: data:; \
             worker-src 'none'; frame-src 'none'; object-src 'none'; \
             form-action 'none'; base-uri 'none'; frame-ancestors 'none'"
        )
    }
}

impl Presentation for PublicView {
    fn content_type(&self, entry: &InventoryEntry) -> String {
        served_type(entry)
    }

    /// Chromium's HTTP cache adds `If-Range` with the entity tag to a range
    /// request when it already holds part of the file, which a range reader
    /// (DuckDB-WASM, a PMTiles map) does on every read after the first. Every
    /// public profile evaluates it; the private download route refuses it.
    fn accepts_if_range(&self) -> bool {
        true
    }

    /// The same reader opens a file with `HEAD` and `Range: bytes=0-`, so a
    /// file larger than `maxRangeBytes` could not be opened at all otherwise.
    fn head_ranges_unbounded(&self) -> bool {
        self.profile.is_some()
    }

    fn apply(&self, entry: &InventoryEntry, headers: &mut HeaderMap) {
        // Bytes no browser interprets are offered as a download when someone
        // opens them; a page's own script still reads them with `fetch`.
        let disposition = if entry.media_type.as_str() == "application/octet-stream"
            || etalink_core::is_model_or_archive(&entry.media_type)
        {
            attachment(&entry.path)
        } else {
            "inline".to_owned()
        };
        if let Ok(value) = HeaderValue::from_str(&disposition) {
            headers.insert(header::CONTENT_DISPOSITION, value);
        }
        self.security_headers(Some(entry), headers);
    }
}

impl PublicView {
    fn security_headers(&self, entry: Option<&InventoryEntry>, headers: &mut HeaderMap) {
        base_headers(headers);
        if let Ok(policy) = HeaderValue::from_str(&self.policy_for(entry)) {
            headers.insert(header::CONTENT_SECURITY_POLICY, policy);
        }
        match self.profile {
            Some(PresentationProfile::DirectV1) => site_isolation_headers(headers),
            // A range reader in the opaque-origin page needs to read the range
            // headers; they disclose nothing the bytes do not.
            Some(PresentationProfile::DataViewerV1) | None => {
                cross_origin_headers(headers);
                headers.insert(
                    header::ACCESS_CONTROL_EXPOSE_HEADERS,
                    HeaderValue::from_static(EXPOSED_HEADERS),
                );
            }
        }
        headers.insert(
            header::HeaderName::from_static("permissions-policy"),
            HeaderValue::from_static(
                "camera=(), microphone=(), geolocation=(), usb=(), serial=(), \
                 payment=(), display-capture=()",
            ),
        );
    }
}

/// Headers that let a sandboxed page read its own publication.
///
/// A sandboxed page has an opaque origin, so its module scripts and fetches of
/// its own files are cross-origin requests. The content is public and the
/// requests carry no credentials, so any origin may read it. Canonical
/// redirects carry these too: the browser checks CORS on every hop, so a page
/// opened under an earlier slug could not follow the redirect without them.
fn cross_origin_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("cross-origin"),
    );
}

/// Headers that keep a site origin to itself.
///
/// A direct page is same-origin with its own files, so it needs no CORS grant
/// and gets none: no other origin may read its responses from script or embed
/// its files. `Cross-Origin-Opener-Policy` cuts the page off from a window
/// that opened it, and with `Cross-Origin-Embedder-Policy` the page is
/// cross-origin isolated, which a WebAssembly program with threads needs
/// (`SharedArrayBuffer`). Every file a page may load is same-origin, so the
/// embedder policy blocks nothing the content security policy allows.
fn site_isolation_headers(headers: &mut HeaderMap) {
    for (name, value) in [
        ("cross-origin-resource-policy", "same-origin"),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-embedder-policy", "require-corp"),
    ] {
        headers.insert(
            header::HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    }
}

/// Headers every public response carries, including errors and redirects.
pub(crate) fn base_headers(headers: &mut HeaderMap) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // The URL is the capability: a page must not leak it to the sites it links.
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::HeaderName::from_static("x-robots-tag"),
        HeaderValue::from_static("noindex, nofollow, noarchive"),
    );
}

/// The `Content-Type` a published file is served with. See the module
/// documentation for the one path-based correction.
fn served_type(entry: &InventoryEntry) -> String {
    let effective = media::served_media_type(&entry.media_type, &entry.path);
    if effective.starts_with("text/") || effective == "application/json" {
        format!("{effective}; charset=utf-8")
    } else {
        effective.to_owned()
    }
}

/// An attachment disposition naming the file, encoded per RFC 6266 / 8187.
fn attachment(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    format!(
        "attachment; filename*=UTF-8''{}",
        percent_encode(name, false)
    )
}

/// A generated listing of the inventory, for a publication with several files
/// and no entrypoint. The page is static HTML under the same sandbox policy.
fn index_page(version: &VersionDetail, view: &PublicView, include_body: bool) -> Response {
    let mut items = String::new();
    for entry in version.inventory.entries() {
        items.push_str(&format!(
            "<li><a href=\"./{}\">{}</a> <small>{} bytes</small></li>\n",
            percent_encode(&entry.path, true),
            escape_html(&entry.path),
            entry.size_bytes
        ));
    }
    let title = escape_html(&version.title);
    let page = format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{title}</title>\
         <style>body{{font:16px/1.5 system-ui,sans-serif;max-width:48rem;margin:2rem auto;\
         padding:0 1rem}}small{{color:#666}}</style></head>\
         <body><h1>{title}</h1><p><small>Shared artifact. Its content was not \
         written by this site's operator.</small></p><ul>\n{items}</ul></body></html>\n"
    );
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CONTENT_LENGTH, page.len())
        .body(if include_body {
            Body::from(page)
        } else {
            Body::empty()
        })
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    view.security_headers(None, response.headers_mut());
    response
}

/// A plain-text failure that says nothing about the publication.
fn public_error(error: &ApiError) -> Response {
    error_response(error, true)
}

/// A plain-text failure for a `direct-v1` site origin: same-origin CORP, no
/// `Access-Control-Allow-Origin`.
fn site_error(error: &ApiError) -> Response {
    error_response(error, false)
}

/// Plain-text `404` for a `direct-v1` site origin.
async fn site_not_found() -> Response {
    plain_response(StatusCode::NOT_FOUND, "Not found", false)
}

fn error_response(error: &ApiError, cross_origin: bool) -> Response {
    let (status, text) = match error.error().code() {
        ErrorCode::NotFound => (StatusCode::NOT_FOUND, "Not found"),
        ErrorCode::InvalidRequest => (error.status(), "Invalid request"),
        ErrorCode::LimitExceeded => (error.status(), "Request too large"),
        code => {
            tracing::warn!(%code, "public request failed");
            (StatusCode::SERVICE_UNAVAILABLE, "Unavailable")
        }
    };
    plain_response(status, text, cross_origin)
}

fn plain(status: StatusCode, text: &'static str) -> Response {
    plain_response(status, text, true)
}

fn plain_response(status: StatusCode, text: &'static str, cross_origin: bool) -> Response {
    let mut response = (status, text).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    base_headers(headers);
    if cross_origin {
        // A sandboxed page reads its own files cross-origin, so without these a
        // failure would reach its script as a network error instead of the status:
        // a data viewer left open after an update could not tell the uniform 404
        // (reload) from a broken connection. The answer is the same for every
        // failure and every caller, and a readable 200 already tells any origin
        // that a public URL exists, so this discloses nothing.
        cross_origin_headers(headers);
    } else {
        // A direct site runs in its own origin; its failures must not be
        // readable cross-origin.
        headers.insert(
            HeaderName::from_static("cross-origin-resource-policy"),
            HeaderValue::from_static("same-origin"),
        );
    }
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    response
}

/// Escapes text for an HTML element or a double-quoted attribute.
pub(crate) fn escape_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Percent-encodes every byte outside the RFC 3986 unreserved set, keeping `/`
/// when `keep_slash` is set.
pub(crate) fn percent_encode(text: &str, keep_slash: bool) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'.' | b'_' | b'~')
            || (keep_slash && byte == b'/')
        {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use etalink_core::{FileId, MediaType, Sha256Digest};

    fn entry(path: &str, media_type: &str) -> InventoryEntry {
        InventoryEntry {
            file_id: FileId::generate().unwrap(),
            path: path.to_owned(),
            size_bytes: 1,
            sha256: Sha256Digest::parse(&format!("sha256:{}", "0".repeat(64))).unwrap(),
            media_type: MediaType::parse(media_type).unwrap(),
        }
    }

    #[test]
    fn an_svg_file_gets_a_policy_without_scripts_or_network_sources() {
        for profile in [None, Some(PresentationProfile::DataViewerV1)] {
            let view = PublicView {
                scope: "https://share.example.com/p/demo-pub_1/".to_owned(),
                profile,
            };
            let svg = entry("icons/logo.svg", "image/svg+xml");
            let mut headers = HeaderMap::new();
            view.apply(&svg, &mut headers);
            let policy = headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
            let directives: Vec<&str> = policy.split(';').map(str::trim).collect();
            assert_eq!(directives[0], "sandbox", "{policy}");
            assert!(directives.contains(&"default-src 'none'"), "{policy}");
            for absent in [
                "allow-scripts",
                "allow-same-origin",
                "script-src",
                "connect-src",
                "unsafe-eval",
                "https:",
                "http:",
                "blob:",
                "*",
            ] {
                assert!(!policy.contains(absent), "{absent} in {policy}");
            }
            assert_eq!(view.content_type(&svg), "image/svg+xml");
            assert_eq!(headers["x-content-type-options"], "nosniff");
            assert_eq!(headers[header::CONTENT_DISPOSITION], "inline");

            // Every other file, and the generated index, keep the page policy.
            let mut page = HeaderMap::new();
            view.apply(&entry("index.html", "text/html"), &mut page);
            let mut index = HeaderMap::new();
            view.security_headers(None, &mut index);
            for headers in [&page, &index] {
                let policy = headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
                assert!(policy.starts_with("sandbox allow-scripts"), "{policy}");
            }
        }
    }

    #[test]
    fn only_scripts_and_stylesheets_are_corrected_from_text() {
        for (path, recorded, served) in [
            ("app.js", "text/plain", "text/javascript; charset=utf-8"),
            (
                "lib/mod.MJS",
                "text/plain",
                "text/javascript; charset=utf-8",
            ),
            ("site.css", "text/plain", "text/css; charset=utf-8"),
            ("notes.txt", "text/plain", "text/plain; charset=utf-8"),
            // Never HTML from a path.
            ("page.html", "text/plain", "text/plain; charset=utf-8"),
            ("page.js", "text/html", "text/html; charset=utf-8"),
            (
                "data.json",
                "application/json",
                "application/json; charset=utf-8",
            ),
            ("image.js", "image/png", "image/png"),
            (
                "archive.css",
                "application/octet-stream",
                "application/octet-stream",
            ),
        ] {
            assert_eq!(served_type(&entry(path, recorded)), served, "{path}");
        }
    }

    #[test]
    fn opaque_files_are_attachments_with_an_encoded_name() {
        assert_eq!(
            attachment("dir/report \"final\".zip"),
            "attachment; filename*=UTF-8''report%20%22final%22.zip"
        );
    }

    #[test]
    fn index_text_is_escaped_and_links_are_encoded() {
        assert_eq!(
            escape_html("<a href=\"x\">'&'</a>"),
            "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;"
        );
        assert_eq!(percent_encode("a b/c?.html", true), "a%20b/c%3F.html");
        assert_eq!(percent_encode("a/b", false), "a%2Fb");
    }
}
