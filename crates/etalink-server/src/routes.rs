//! The private router and its handlers.
//!
//! Route shapes follow `docs/API_CONTRACT.md`. Two rules hold for every handler
//! in this module:
//!
//! - [`authorize`] is the first statement. Path parameters are parsed, metadata
//!   is read, and bytes are touched only after a credential, a scope, and (in the
//!   store) a namespace have been checked. This holds for `HEAD`, range, and
//!   conditional requests, which share one handler with their `GET` counterpart.
//! - Nothing is fabricated. A route that this build does not implement answers
//!   `501 unsupported` through the shared envelope instead of a placeholder
//!   success. The share-grant routes never produce a URL, and publishing
//!   produces one only when the public listener is configured to serve it.
//!
//! The upload lifecycle checks that express policy (manifest, paths, quotas,
//! concurrency, idempotency) live in `etalink-core` and `etalink-db`; this
//! module adds only the transport-level bounds a handler can enforce while bytes
//! arrive: a counted body bound, the declared length of one file, the transfer
//! deadline, and the range bound.

use axum::body::Body;
use axum::extract::rejection::QueryRejection;
use axum::extract::rejection::RawPathParamsRejection;
use axum::extract::{Query, RawPathParams, State};
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::response::Response;
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};

use etalink_core::{
    AccessState, ArtifactDetail, ArtifactId, ArtifactList, ArtifactListQuery, ArtifactViews,
    CapabilitiesResponse, CreateUploadRequest, DeclaredFile, DeleteResponse, Error, FileId,
    FinalizeResponse, HealthResponse, IdempotencyKey, Limits, MAX_PUBLICATION_REQUEST_BYTES,
    MAX_RETENTION_REQUEST_BYTES, MediaType, PresentationProfile, Principal, PublicationRequest,
    PublicationResponse, RetentionRequest, RetentionResponse, Scope, StoredFile, Timestamp,
    UploadId, UploadReservation, UploadState, UploadStatus, VersionDetail, VersionId, VersionList,
    validate_upload_request,
};
use etalink_db::{BeginUpload, Publication};
use etalink_store::{ObjectExpectation, ObjectKey};

use crate::AppState;
use crate::auth::{authenticate, authorize};
use crate::authority::Authority;
use crate::body::{deadline_body, declared_body_bytes, ensure_empty, peek_prefix, read_bounded};
use crate::download;
use crate::error::{ApiResult, restricted_headers};
use crate::parquet_body;
use etalink_core::{media, parquet};

/// The contract's idempotency header; `http` has no constant for it.
const IDEMPOTENCY_KEY: HeaderName = HeaderName::from_static("idempotency-key");

/// Builds the private router, behind [`refuse_foreign_requests`].
pub(crate) fn router(state: AppState) -> Router {
    // The guard wraps an outer router whose only route is the fallback, so it
    // runs before routing: unknown paths and wrong methods are refused too.
    Router::new()
        .fallback_service(private_routes(state.clone()))
        .layer(axum::middleware::from_fn_with_state(
            state,
            refuse_foreign_requests,
        ))
        // Outermost, so a refused request is inside a span too.
        .layer(axum::middleware::from_fn(crate::request_log::private))
}

/// Refuses, before routing, authentication, or reading the body, a request
/// that is not addressed to this listener or that a browser marked as its own
/// (`docs/API_CONTRACT.md` section 2.1). The answer is the same empty `403`
/// for every path, method, and credential.
///
/// - Its `Host` must be exactly one allowed authority (see
///   [`crate::authority`]), and an absolute-form target must name the same
///   one. A DNS-rebinding page reaches this listener under the attacker's
///   name, so its `Host` is not allowed.
/// - It must carry neither `Origin` nor `Sec-Fetch-Site`, whatever their
///   values. The private API has no browser client (the CLI and other HTTP
///   clients send neither), and a public page in an engine that skips its
///   policy (`docs/DATA_VIEWER.md` section 7) can still reach this listener.
///
/// A request that passes is not trusted for passing; it continues to
/// authentication.
async fn refuse_foreign_requests(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let headers = request.headers();
    let browser = headers.contains_key(header::ORIGIN) || headers.contains_key(SEC_FETCH_SITE);
    if browser || !addressed_here(&state, &request) {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::FORBIDDEN;
        restricted_headers(response.headers_mut());
        return response;
    }
    next.run(request).await
}

/// True when the request names exactly one allowed authority.
fn addressed_here(state: &AppState, request: &axum::extract::Request) -> bool {
    let mut hosts = request.headers().get_all(header::HOST).iter();
    let (Some(host), None) = (hosts.next(), hosts.next()) else {
        return false;
    };
    let Some(authority) = host.to_str().ok().and_then(Authority::parse_request) else {
        return false;
    };
    // An absolute-form target (`GET http://host/path`) must agree with `Host`.
    if let Some(target) = request.uri().authority()
        && Authority::parse_request(target.as_str()).as_ref() != Some(&authority)
    {
        return false;
    }
    state.authority_allowed(&authority)
}

/// Fetch Metadata's site header; `http` has no constant for it.
const SEC_FETCH_SITE: HeaderName = HeaderName::from_static("sec-fetch-site");

fn private_routes(state: AppState) -> Router {
    Router::new()
        // Liveness only. Contains no configuration, limits, or version detail
        // beyond the wire schema version.
        .route("/healthz", get(health))
        // What this server accepts, for any valid credential.
        .route("/v1/capabilities", get(capabilities))
        // Private upload lifecycle.
        .route("/v1/uploads", post(create_upload))
        .route(
            "/v1/uploads/{upload_id}",
            get(get_upload).delete(abort_upload),
        )
        .route(
            "/v1/uploads/{upload_id}/files/{file_id}",
            put(put_upload_file),
        )
        .route("/v1/uploads/{upload_id}/finalize", post(finalize_upload))
        // Private inspection and download.
        .route("/v1/artifacts", get(list_artifacts))
        .route(
            "/v1/artifacts/{artifact_id}",
            get(get_artifact).delete(delete_artifact),
        )
        .route("/v1/artifacts/{artifact_id}/versions", get(list_versions))
        // View counts of the artifact's public links.
        .route("/v1/artifacts/{artifact_id}/views", get(artifact_views))
        .route(
            "/v1/artifacts/{artifact_id}/versions/{version_id}",
            get(get_version),
        )
        .route(
            "/v1/artifacts/{artifact_id}/versions/{version_id}/files/{file_id}",
            get(download_file).head(head_file),
        )
        // Scheduled deletion of an artifact.
        .route(
            "/v1/artifacts/{artifact_id}/retention",
            put(set_retention).delete(clear_retention),
        )
        // Public link that follows the newest version of an artifact.
        .route(
            "/v1/artifacts/{artifact_id}/publication",
            post(publish_artifact).delete(withdraw_artifact_publications),
        )
        // Public publication of one committed version.
        .route(
            "/v1/versions/{version_id}/publication",
            post(publish_version).delete(withdraw_publication),
        )
        // Explicitly unsupported in this build: no share grant.
        .route("/v1/versions/{version_id}/shares", post(unsupported_share))
        .route("/v1/shares/{share_id}", delete(unsupported_revoke_share))
        .fallback(not_found)
        // Applied last so that it also covers the fallback: every response of
        // this service is a restricted response.
        .layer(axum::middleware::map_response(restricted_response))
        .layer(axum::middleware::from_fn(crate::request_log::record_route))
        .with_state(state)
}

/// Marks a response as restricted.
///
/// `Cache-Control: private, no-store` keeps it out of shared caches and
/// `X-Content-Type-Options: nosniff` keeps a browser from reinterpreting a body.
async fn restricted_response(mut response: Response) -> Response {
    restricted_headers(response.headers_mut());
    response
}

/// Liveness probe.
async fn health() -> Json<HealthResponse> {
    Json(HealthResponse::ok())
}

/// `GET /v1/capabilities`
///
/// Any valid credential may read it; no scope is required, because a client
/// with only `upload` must be able to check a bundle before it reserves
/// anything. The report names no credential, namespace, quota, storage, path,
/// or configuration source. It is advisory: admission enforces every rule.
async fn capabilities(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<CapabilitiesResponse>> {
    authenticate(&state, &headers).await?;
    Ok(Json(CapabilitiesResponse::new(
        crate::build_identity(),
        state.presentation_profiles(),
        state.public_base().is_some(),
        &state.limits(),
    )))
}

/// The refusal of a profile this server knows but does not enable.
const fn profile_disabled(profile: PresentationProfile) -> Error {
    Error::unsupported(match profile {
        PresentationProfile::DataViewerV1 => {
            "presentation profile \"data-viewer-v1\" (not enabled by this server's configuration)"
        }
        PresentationProfile::DirectV1 => {
            "presentation profile \"direct-v1\" (not enabled by this server's configuration)"
        }
    })
}

/// `POST /v1/uploads`
async fn create_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<(StatusCode, Json<UploadReservation>)> {
    let principal = authorize(&state, &headers, Scope::Upload).await?;
    let idempotency_key = idempotency_key(&headers)?;
    let body = read_bounded(
        &headers,
        body,
        create_upload_body_limit(&state.limits()),
        &state.limits(),
    )
    .await?;
    // `validate_upload_request` is the single entry point for bundle
    // validation; it reports the documented codes for a malformed envelope,
    // manifest, path, kind, and every configured limit.
    let bundle = validate_upload_request(&body, &state.limits())?;
    // Server policy approves a requested profile, before anything is reserved.
    // A replay of an earlier reservation is refused too once the profile is
    // disabled: nothing new may be uploaded under it.
    if let Some(profile) = bundle.manifest().presentation_profile
        && !state.profile_enabled(profile)
    {
        return Err(profile_disabled(profile).into());
    }
    let request = CreateUploadRequest {
        artifact_id: bundle.target_artifact().cloned(),
        manifest: bundle.manifest().clone(),
        files: bundle
            .files()
            .iter()
            .map(|file| DeclaredFile {
                path: file.path().as_str().to_owned(),
                size_bytes: file.size_bytes(),
            })
            .collect(),
    };
    let reservation = state
        .metadata()
        .begin_upload(BeginUpload {
            principal: &principal,
            idempotency_key: &idempotency_key,
            request: &request,
            now: state.now()?,
        })
        .await?;
    // `201 Created` is the status the contract pins for a new reservation, even
    // when the call was an idempotent replay of an earlier one.
    Ok((StatusCode::CREATED, Json(reservation)))
}

/// `GET /v1/uploads/{uploadId}`
async fn get_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
) -> ApiResult<Json<UploadStatus>> {
    let principal = authorize(&state, &headers, Scope::Upload).await?;
    let params = path_params(params)?;
    let upload_id = UploadId::parse(param(&params, "upload_id")?)?;
    let status = state.metadata().get_upload(&principal, &upload_id).await?;
    Ok(Json(status))
}

/// `DELETE /v1/uploads/{uploadId}`
///
/// Abandons a reservation and frees its upload slot at once. It does not wait
/// for transfers in flight: the store refuses to record a file of an aborted
/// reservation, and cleanup deletes the objects after the reservation's expiry.
async fn abort_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
) -> ApiResult<StatusCode> {
    let principal = authorize(&state, &headers, Scope::Upload).await?;
    let params = path_params(params)?;
    let upload_id = UploadId::parse(param(&params, "upload_id")?)?;
    state
        .metadata()
        .abort_upload(&principal, &upload_id, state.now()?)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /v1/uploads/{uploadId}/files/{fileId}`
///
/// Streams exactly the declared number of bytes. The adapter counts what
/// arrives, so `Content-Length` is never the limit, and the transfer stops at
/// `maxUploadDurationSeconds` even if the client stalls.
///
/// The leading bytes are inspected before the body reaches storage, because the
/// media type recorded with the file must come from the content and the store
/// decides whether the reservation's artifact kind admits that type. A file the
/// server can prove nothing about is stored as opaque bytes only if the kind
/// accepts an opaque file; otherwise the transfer fails with `unsupported` and
/// nothing is published.
///
/// Replacing a file is ordered so that no successful-looking state can describe
/// bytes that are not there. The store clears the file's recorded progress — after
/// the same checks and the same media approval — *before* this handler publishes
/// the new object, and the record of the new length, digest, and type follows the
/// publication. A rejected, failed, cancelled, or lost transfer therefore leaves
/// the reservation without a stored file for that identifier, so finalization
/// refuses it instead of committing the previous digest and type against the new
/// bytes.
///
/// Transfers of different files of one reservation may run at the same time;
/// two transfers of the same file, and a transfer and finalization, may not
/// (see `AppState::lock_file_transfer`).
async fn put_upload_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
    body: Body,
) -> ApiResult<Json<StoredFile>> {
    let principal = authorize(&state, &headers, Scope::Upload).await?;
    let params = path_params(params)?;
    let upload_id = UploadId::parse(param(&params, "upload_id")?)?;
    let file_id = FileId::parse(param(&params, "file_id")?)?;
    // Hold the transfer guard through the pending-state check, object
    // publication, and metadata record. Finalize takes the upload's stripe
    // exclusively, so it cannot commit the old inventory while this PUT later
    // replaces its bytes; another transfer of the same file waits for this one.
    // Transfers of other files of the upload proceed meanwhile: each has its own
    // object key and its own file row.
    let _transfer = state.lock_file_transfer(&upload_id, &file_id).await;

    // One reservation row and one file row: a transfer costs the same whether
    // the reservation declares one file or thousands.
    let target = state
        .metadata()
        .get_upload_file(&principal, &upload_id, &file_id)
        .await?;
    if target.state != UploadState::Pending {
        // Finalized, expired, and aborted reservations all answer the same way:
        // a re-sent file may only replace the content of a pending reservation.
        return Err(
            Error::Conflict("the upload reservation is no longer pending".to_owned()).into(),
        );
    }
    let declared = target.file.as_ref().ok_or(Error::NotFound)?;
    if declared_body_bytes(&headers)?
        .is_some_and(|declared_body| declared_body > declared.size_bytes)
    {
        return Err(Error::LimitExceeded(format!(
            "the transfer exceeds the declared {} bytes",
            declared.size_bytes
        ))
        .into());
    }

    let key = ObjectKey::for_version_file(&target.version_id, &file_id);
    let stream = deadline_body(body, &state.limits());
    // The type recorded with the file must come from its content: the request
    // carries a path and a length, and a type derived from either would be a
    // client-supplied claim that never reaches the inventory. The leading bytes
    // are inspected before anything is written, so a file the server cannot
    // interpret is refused by the store without leaving an object behind.
    let (prefix, stream) =
        peek_prefix(stream, media::inspection_bound(declared.size_bytes)).await?;
    let inspected = media::inspect(&prefix);
    // Approve the type and clear this file's previous progress before the object
    // is published: an unapproved replacement must leave the old object and its
    // record untouched, and an approved one must not leave the old digest or type
    // available for finalization while its own record is still missing.
    let approved = approve_media_type(&state, &principal, &upload_id, &file_id, &inspected)
        .await
        .map_err(|error| {
            // An encrypted-footer Parquet file inspects as opaque bytes; name it
            // where the kind refuses those.
            if error.is_unsupported() && parquet::is_encrypted_footer_head(&prefix) {
                parquet::encrypted_footer_unsupported()
            } else {
                error
            }
        })?;
    // The head proved only the `PAR1` magic: an approved Parquet file must also
    // end in a valid footer, checked while the bytes pass to storage.
    let stream = if approved.as_str() == parquet::MEDIA_TYPE {
        parquet_body::check_footer(stream, declared.size_bytes)
    } else {
        stream
    };
    let stored = state
        .objects()
        .put(
            &key,
            stream,
            ObjectExpectation::of_size(declared.size_bytes),
        )
        .await?;
    let stored_at = state.now()?;
    state
        .metadata()
        .record_stored_file(
            &principal,
            &upload_id,
            &file_id,
            stored.size_bytes,
            stored.sha256,
            &approved,
            stored_at,
        )
        .await?;
    tracing::debug!(
        upload = %upload_id,
        file = %file_id,
        bytes = stored.size_bytes,
        "file stored"
    );
    Ok(Json(StoredFile {
        file_id,
        path: declared.path.clone(),
        size_bytes: stored.size_bytes,
        sha256: stored.sha256,
        stored_at,
    }))
}

/// Approves the media type of these bytes and clears the progress recorded for
/// the file they replace.
///
/// The metadata interface does not expose the artifact kind of a pending
/// reservation, so this handler cannot pick the kind's type for the bytes
/// directly. It offers the store the type content inspection proved and, only
/// when the store refuses *that* type, retries once with
/// `application/octet-stream`, the type that means "opaque bytes". The type that
/// was accepted is returned, so the record that follows publication states
/// exactly the approved type.
///
/// The retry cannot widen policy: the store validates both calls against the same
/// per-kind allowlist of task B1, so the accepted set is exactly the kind's
/// allowlist. A `file` artifact takes any inspected type as opaque bytes; a `web`
/// or `media` artifact takes the types it allows and refuses the rest, so a file
/// the server cannot interpret still fails closed. A refused call clears nothing
/// — the store rejects an unapproved type before it writes anything — so the
/// previous progress and the previous object are untouched, and an error that is
/// not a media-type refusal (a state error) is returned unchanged.
async fn approve_media_type(
    state: &AppState,
    principal: &Principal,
    upload_id: &UploadId,
    file_id: &FileId,
    inspected: &MediaType,
) -> Result<MediaType, Error> {
    let opaque = media::opaque();
    let prepared_at = state.now()?;
    match state
        .metadata()
        .prepare_stored_file(principal, upload_id, file_id, inspected, prepared_at)
        .await
    {
        Ok(()) => Ok(inspected.clone()),
        Err(error) if error.is_unsupported() && *inspected != opaque => {
            state
                .metadata()
                .prepare_stored_file(principal, upload_id, file_id, &opaque, prepared_at)
                .await?;
            Ok(opaque)
        }
        Err(error) => Err(error),
    }
}

/// `POST /v1/uploads/{uploadId}/finalize`
async fn finalize_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
    body: Body,
) -> ApiResult<Json<FinalizeResponse>> {
    let principal = authorize(&state, &headers, Scope::Upload).await?;
    let params = path_params(params)?;
    let upload_id = UploadId::parse(param(&params, "upload_id")?)?;
    ensure_empty(&headers, body, &state.limits()).await?;
    // Every concurrent PUT of this upload holds the shared side of this stripe
    // from its state check until both its object and metadata are recorded.
    // Waiting for the exclusive side preserves the invariant that finalized
    // inventory describes the bytes at the committed object key.
    let _commit = state.lock_upload_commit(&upload_id).await;
    let response = state
        .metadata()
        .finalize_upload(&principal, &upload_id, state.now()?)
        .await?;
    Ok(Json(response))
}

/// `GET /v1/artifacts`
///
/// Lists live artifacts in the caller's namespace, optionally narrowed by
/// `kind`, `access`, a title fragment `q`, and `limit`. A public artifact carries
/// the URL of its most recent active publication, built only when the public
/// listener is configured.
async fn list_artifacts(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<ArtifactListQuery>, QueryRejection>,
) -> ApiResult<Json<ArtifactList>> {
    let principal = authorize(&state, &headers, Scope::ReadPrivate).await?;
    let Query(query) = query.map_err(|_| {
        Error::InvalidRequest(
            "the query string is invalid: use kind, access (public|private), q, and limit"
                .to_owned(),
        )
    })?;
    query.validate()?;
    let listed = state.metadata().list_artifacts(&principal, &query).await?;
    // With view counts on, every entry reports its totals, zero when nothing
    // was counted, so a client can tell "no views" from "not counted".
    let mut totals = std::collections::HashMap::new();
    if state.counts_views() && !listed.is_empty() {
        let ids: Vec<ArtifactId> = listed
            .iter()
            .map(|item| item.entry.artifact_id.clone())
            .collect();
        totals.extend(
            state
                .metadata()
                .artifact_view_totals(&principal, &ids)
                .await?,
        );
    }
    let base = state.public_base();
    let artifacts = listed
        .into_iter()
        .map(|item| {
            let mut entry = item.entry;
            entry.url = match (base, item.publication) {
                (Some(base), Some(publication)) => Some(format!(
                    "{base}{}",
                    crate::publication_path(&publication.title, &publication.publication_id)
                )),
                _ => None,
            };
            if state.counts_views() {
                entry.views = Some(totals.get(&entry.artifact_id).copied().unwrap_or_default());
            }
            entry
        })
        .collect();
    Ok(Json(ArtifactList { artifacts }))
}

/// `GET /v1/artifacts/{artifactId}/views`
///
/// Requires `read_private`. `501 unsupported` after authorization when the
/// server does not count views.
async fn artifact_views(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
) -> ApiResult<Json<ArtifactViews>> {
    let principal = authorize(&state, &headers, Scope::ReadPrivate).await?;
    if !state.counts_views() {
        return Err(
            Error::unsupported("view counts (not enabled by this server's configuration)").into(),
        );
    }
    let params = path_params(params)?;
    let artifact_id = ArtifactId::parse(param(&params, "artifact_id")?)?;
    let views = state
        .metadata()
        .artifact_views(&principal, &artifact_id)
        .await?;
    Ok(Json(views))
}

/// `GET /v1/artifacts/{artifactId}`
async fn get_artifact(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
) -> ApiResult<Json<ArtifactDetail>> {
    let principal = authorize(&state, &headers, Scope::ReadPrivate).await?;
    let params = path_params(params)?;
    let artifact_id = ArtifactId::parse(param(&params, "artifact_id")?)?;
    let detail = state
        .metadata()
        .get_artifact(&principal, &artifact_id)
        .await?;
    Ok(Json(detail))
}

/// `GET /v1/artifacts/{artifactId}/versions`
async fn list_versions(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
) -> ApiResult<Json<VersionList>> {
    let principal = authorize(&state, &headers, Scope::ReadPrivate).await?;
    let params = path_params(params)?;
    let artifact_id = ArtifactId::parse(param(&params, "artifact_id")?)?;
    let versions = state
        .metadata()
        .list_versions(&principal, &artifact_id)
        .await?;
    Ok(Json(versions))
}

/// `GET /v1/artifacts/{artifactId}/versions/{versionId}`
async fn get_version(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
) -> ApiResult<Json<VersionDetail>> {
    let principal = authorize(&state, &headers, Scope::ReadPrivate).await?;
    let params = path_params(params)?;
    let artifact_id = ArtifactId::parse(param(&params, "artifact_id")?)?;
    let version_id = VersionId::parse(param(&params, "version_id")?)?;
    let detail = state
        .metadata()
        .get_version(&principal, &artifact_id, &version_id)
        .await?;
    Ok(Json(detail))
}

/// `GET /v1/artifacts/{artifactId}/versions/{versionId}/files/{fileId}`
async fn download_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
) -> ApiResult<Response> {
    serve_file(state, headers, params, true).await
}

/// `HEAD` of the download route: identical status and headers, no body.
///
/// Answered from the committed inventory, so a `HEAD` reads no object and still
/// requires the same authorization as a download.
async fn head_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
) -> ApiResult<Response> {
    serve_file(state, headers, params, false).await
}

/// Shared body of the download and `HEAD` handlers.
async fn serve_file(
    state: AppState,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
    include_body: bool,
) -> ApiResult<Response> {
    let principal = authorize(&state, &headers, Scope::ReadPrivate).await?;
    let params = path_params(params)?;
    let artifact_id = ArtifactId::parse(param(&params, "artifact_id")?)?;
    let version_id = VersionId::parse(param(&params, "version_id")?)?;
    let file_id = FileId::parse(param(&params, "file_id")?)?;
    let version = state
        .metadata()
        .get_version(&principal, &artifact_id, &version_id)
        .await?;
    let entry = version.inventory.find_file(&file_id)?;
    download::respond(
        &state,
        &headers,
        &version,
        entry,
        include_body,
        &download::PrivateAttachment,
    )
    .await
}

/// `DELETE /v1/artifacts/{artifactId}`
async fn delete_artifact(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
) -> ApiResult<Json<DeleteResponse>> {
    let principal = authorize(&state, &headers, Scope::Delete).await?;
    let params = path_params(params)?;
    let artifact_id = ArtifactId::parse(param(&params, "artifact_id")?)?;
    let response = state
        .metadata()
        .tombstone_artifact(&principal, &artifact_id, state.now()?)
        .await?;
    Ok(Json(response))
}

/// `PUT /v1/artifacts/{artifactId}/retention`
///
/// Requires `delete`. The body is a [`RetentionRequest`]; the deletion time is
/// counted from the server's clock and replaces any earlier schedule.
async fn set_retention(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
    body: Body,
) -> ApiResult<Json<RetentionResponse>> {
    let principal = authorize(&state, &headers, Scope::Delete).await?;
    let params = path_params(params)?;
    let artifact_id = ArtifactId::parse(param(&params, "artifact_id")?)?;
    let body = read_bounded(&headers, body, MAX_RETENTION_REQUEST_BYTES, &state.limits()).await?;
    let request = RetentionRequest::from_json(&body)?;
    let now = state.now()?;
    let delete_after = request.delete_after(now)?;
    let delete_after = state
        .metadata()
        .set_retention(&principal, &artifact_id, Some(delete_after), now)
        .await?;
    Ok(Json(RetentionResponse {
        artifact_id,
        delete_after,
    }))
}

/// `DELETE /v1/artifacts/{artifactId}/retention`
///
/// Requires `delete`. No request body. Cancels a scheduled deletion that has
/// not yet passed; idempotent when none is scheduled.
async fn clear_retention(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
    body: Body,
) -> ApiResult<Json<RetentionResponse>> {
    let principal = authorize(&state, &headers, Scope::Delete).await?;
    let params = path_params(params)?;
    let artifact_id = ArtifactId::parse(param(&params, "artifact_id")?)?;
    ensure_empty(&headers, body, &state.limits()).await?;
    let delete_after = state
        .metadata()
        .set_retention(&principal, &artifact_id, None, state.now()?)
        .await?;
    Ok(Json(RetentionResponse {
        artifact_id,
        delete_after,
    }))
}

/// `POST /v1/versions/{versionId}/shares`
///
/// Sharing is not implemented in this wave. The route exists so a client gets an
/// explicit failure instead of a fabricated share URL.
async fn unsupported_share() -> ApiResult<StatusCode> {
    Err(Error::unsupported("share grant creation").into())
}

/// `DELETE /v1/shares/{shareId}`
async fn unsupported_revoke_share() -> ApiResult<StatusCode> {
    Err(Error::unsupported("share grant revocation").into())
}

/// `POST /v1/versions/{versionId}/publication`
///
/// Requires `publish_public`. The optional body is a [`PublicationRequest`].
/// Without a configured public listener the route fails with `unsupported`
/// after authorization and creates nothing, so a client never receives a URL
/// that nothing serves.
async fn publish_version(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
    body: Body,
) -> ApiResult<(StatusCode, Json<PublicationResponse>)> {
    let principal = authorize(&state, &headers, Scope::PublishPublic).await?;
    let params = path_params(params)?;
    let version_id = VersionId::parse(param(&params, "version_id")?)?;
    let (now, expires_at) = publication_expiry(&state, &headers, body).await?;
    let Some(base) = state.public_base() else {
        return Err(Error::unsupported("publication without a configured public listener").into());
    };
    let base = base.to_owned();
    let publication = state
        .metadata()
        .publish_version(&principal, &version_id, now, expires_at)
        .await?;
    Ok((
        StatusCode::OK,
        Json(publication_response(&state, &base, publication).await),
    ))
}

/// Reads the optional [`PublicationRequest`] of a publication route and returns
/// the current time and the absolute expiry it asks for.
async fn publication_expiry(
    state: &AppState,
    headers: &HeaderMap,
    body: Body,
) -> ApiResult<(Timestamp, Option<Timestamp>)> {
    let body = read_bounded(
        headers,
        body,
        MAX_PUBLICATION_REQUEST_BYTES,
        &state.limits(),
    )
    .await?;
    let request = PublicationRequest::from_json(&body)?;
    let now = state.now()?;
    let expires_at = request.expires_at(now, &state.limits())?;
    Ok((now, expires_at))
}

/// The response for a created or existing publication.
///
/// With link previews configured it also names the image the public stub would
/// show for the publication now, through the same function the stub uses.
async fn publication_response(
    state: &AppState,
    base: &str,
    publication: Publication,
) -> PublicationResponse {
    let url = format!(
        "{base}{}",
        crate::publication_path(&publication.title, &publication.publication_id)
    );
    // `None` when link previews are off, and also when the publication no
    // longer resolves: the stub would then answer `404` and the server cannot
    // say which image it would name, so it names none rather than guess.
    let preview_image_url = if state.link_preview().is_some() {
        match state
            .metadata()
            .resolve_publication(&publication.publication_id)
            .await
        {
            Ok(resolved) => Some(crate::preview::image_url(
                base,
                &etalink_core::publication_segment(&resolved.title, &publication.publication_id),
                &publication.publication_id,
                &resolved.version,
            )),
            Err(_) => None,
        }
    } else {
        None
    };
    PublicationResponse {
        artifact_id: publication.artifact_id,
        version_id: publication.version_id,
        publication_id: publication.publication_id,
        access_state: AccessState::Public,
        published_at: publication.published_at,
        follows_latest: publication.follows_latest,
        expires_at: publication.expires_at,
        url,
        preview_image_url,
    }
}

/// `POST /v1/artifacts/{artifactId}/publication`
///
/// Requires `publish_public`. The optional body is a [`PublicationRequest`].
/// Creates (or returns) the link that always serves the newest committed
/// version, so uploading a new version keeps the URL. Refused like the version
/// route when no public listener is configured.
async fn publish_artifact(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
    body: Body,
) -> ApiResult<(StatusCode, Json<PublicationResponse>)> {
    let principal = authorize(&state, &headers, Scope::PublishPublic).await?;
    let params = path_params(params)?;
    let artifact_id = ArtifactId::parse(param(&params, "artifact_id")?)?;
    let (now, expires_at) = publication_expiry(&state, &headers, body).await?;
    let Some(base) = state.public_base() else {
        return Err(Error::unsupported("publication without a configured public listener").into());
    };
    let base = base.to_owned();
    let publication = state
        .metadata()
        .publish_artifact(&principal, &artifact_id, now, expires_at)
        .await?;
    Ok((
        StatusCode::OK,
        Json(publication_response(&state, &base, publication).await),
    ))
}

/// `DELETE /v1/artifacts/{artifactId}/publication`
///
/// Requires `publish_public`. Withdraws every active link of the artifact:
/// the artifact link and all pinned version links. Idempotent `204`.
async fn withdraw_artifact_publications(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
) -> ApiResult<StatusCode> {
    let principal = authorize(&state, &headers, Scope::PublishPublic).await?;
    let params = path_params(params)?;
    let artifact_id = ArtifactId::parse(param(&params, "artifact_id")?)?;
    state
        .metadata()
        .withdraw_artifact_publications(&principal, &artifact_id, state.now()?)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /v1/versions/{versionId}/publication`
///
/// Requires `publish_public`. Idempotent: `204` whether or not a publication
/// was active. After it returns, the public listener denies the old URL.
async fn withdraw_publication(
    State(state): State<AppState>,
    headers: HeaderMap,
    params: Result<RawPathParams, RawPathParamsRejection>,
) -> ApiResult<StatusCode> {
    let principal = authorize(&state, &headers, Scope::PublishPublic).await?;
    let params = path_params(params)?;
    let version_id = VersionId::parse(param(&params, "version_id")?)?;
    state
        .metadata()
        .withdraw_publication(&principal, &version_id, state.now()?)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Unknown route.
async fn not_found() -> ApiResult<StatusCode> {
    Err(Error::NotFound.into())
}

/// Bound for a `POST /v1/uploads` body.
///
/// The body carries the manifest document plus one `{"path":…,"sizeBytes":…}`
/// member per declared file, so the bound is derived from the configured
/// manifest, path, and file-count limits. It exists to bound memory; the bundle
/// checks themselves belong to `etalink_core::validate_upload_request`, and the
/// manifest document keeps its own `maxManifestBytes` bound there.
fn create_upload_body_limit(limits: &Limits) -> u64 {
    // `{"path":"","sizeBytes":18446744073709551615},` is 46 bytes; the rest is
    // headroom for whitespace and the envelope members.
    let per_file = u64::from(limits.max_path_bytes).saturating_add(64);
    limits
        .max_manifest_bytes
        .saturating_add(per_file.saturating_mul(u64::from(limits.max_files)))
        .saturating_add(1024)
}

/// Reads the required `Idempotency-Key` header.
fn idempotency_key(headers: &HeaderMap) -> Result<IdempotencyKey, Error> {
    let mut values = headers.get_all(&IDEMPOTENCY_KEY).iter();
    let Some(value) = values.next() else {
        return Err(Error::InvalidRequest(
            "Idempotency-Key is required on this route".to_owned(),
        ));
    };
    if values.next().is_some() {
        return Err(Error::InvalidRequest(
            "a request may carry at most one Idempotency-Key header".to_owned(),
        ));
    }
    let text = value.to_str().map_err(|_| {
        Error::InvalidRequest("Idempotency-Key must be visible ASCII text".to_owned())
    })?;
    IdempotencyKey::parse(text)
}

/// Maps a path-extractor rejection to the shared envelope.
fn path_params(
    params: Result<RawPathParams, RawPathParamsRejection>,
) -> Result<RawPathParams, Error> {
    params.map_err(|_| Error::InvalidRequest("the request path could not be decoded".to_owned()))
}

/// Reads one path parameter.
///
/// A parameter the route template declares but the match does not carry is a
/// router defect, not a client error, so it is reported as `internal`.
fn param<'a>(params: &'a RawPathParams, name: &'static str) -> Result<&'a str, Error> {
    params
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
        .ok_or_else(|| Error::Internal(format!("route parameter {name} is missing")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_upload_body_bound_grows_with_the_configured_limits() {
        let limits = Limits::conservative_defaults();
        let bound = create_upload_body_limit(&limits);

        // The manifest bound and one member per declared file both contribute.
        assert!(bound > limits.max_manifest_bytes);
        assert!(bound > u64::from(limits.max_files) * u64::from(limits.max_path_bytes));

        // Shrinking either limit shrinks the bound.
        let fewer_files = Limits {
            max_files: 1,
            ..limits
        };
        assert!(create_upload_body_limit(&fewer_files) < bound);
        let shorter_paths = Limits {
            max_path_bytes: 16,
            ..limits
        };
        assert!(create_upload_body_limit(&shorter_paths) < bound);
    }

    #[test]
    fn a_request_may_carry_only_one_idempotency_key() {
        let request = axum::http::Request::builder()
            .header(IDEMPOTENCY_KEY, "retry-1")
            .body(())
            .unwrap();
        let headers = request.into_parts().0.headers;
        assert_eq!(idempotency_key(&headers).unwrap().as_str(), "retry-1");

        let missing = axum::http::Request::builder()
            .body(())
            .unwrap()
            .into_parts()
            .0
            .headers;
        assert_eq!(
            idempotency_key(&missing).unwrap_err().code(),
            etalink_core::ErrorCode::InvalidRequest
        );

        let repeated = axum::http::Request::builder()
            .header(IDEMPOTENCY_KEY, "one")
            .header(IDEMPOTENCY_KEY, "two")
            .body(())
            .unwrap()
            .into_parts()
            .0
            .headers;
        assert_eq!(
            idempotency_key(&repeated).unwrap_err().code(),
            etalink_core::ErrorCode::InvalidRequest
        );

        let malformed = axum::http::Request::builder()
            .header(IDEMPOTENCY_KEY, "has space")
            .body(())
            .unwrap()
            .into_parts()
            .0
            .headers;
        assert_eq!(
            idempotency_key(&malformed).unwrap_err().code(),
            etalink_core::ErrorCode::InvalidRequest
        );
    }
}
