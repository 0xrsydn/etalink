//! The private API client.
//!
//! Behaviour this module keeps:
//!
//! - The bearer secret is attached to each request through
//!   [`reqwest::RequestBuilder::bearer_auth`] and never appears in a message, a
//!   diagnostic, or an error: response headers are never read, logged, or
//!   printed, so a capability carried in a header cannot leak through this
//!   client, and a credential that a broken or hostile server echoes back in an
//!   error message is removed before that message is reported.
//! - Redirects are not followed. A redirect would be a contract violation, and
//!   following one could forward a credential, so a `3xx` is an error.
//! - No proxy is used. The endpoint is a literal loopback address, so the
//!   environment's `HTTP_PROXY`/`ALL_PROXY` configuration (which reqwest would
//!   otherwise honour) must never see the request or the bearer secret; the
//!   client disables both explicit and environment/system proxies.
//! - Response bodies are read with an explicit bound; a JSON body is capped at
//!   [`JSON_BODY_LIMIT`] ([`INVENTORY_BODY_LIMIT`] for the two responses that
//!   list every file of a bundle) and an error body at [`ERROR_BODY_LIMIT`]. A body that
//!   exceeds its bound is refused rather than buffered.
//! - Request bodies are streamed from the selected file in bounded chunks, with
//!   the declared length sent as `Content-Length`. The reader stops after
//!   exactly the declared number of bytes and hashes them, so the caller can
//!   compare the digest the server reports against the bytes that were sent. A
//!   file that shrank, grew, or changed identity since selection fails the
//!   transfer instead of publishing truncated or different content.
//! - A failed response is reported with the server's own code and message when
//!   the body is a valid v1 envelope; otherwise the status alone is reported,
//!   never the body.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use etalink_core::{
    AccessState, ArtifactDetail, ArtifactId, ArtifactList, ArtifactListQuery, ArtifactViews,
    CapabilitiesResponse, CreateUploadRequest, CredentialSecret, DeleteResponse, Error, ErrorBody,
    ErrorCode, ErrorEnvelope, FileId, FinalizeResponse, IdempotencyKey, PublicationRequest,
    PublicationResponse, RetentionRequest, RetentionResponse, Sha256Digest, StoredFile, UploadId,
    UploadReservation, VersionDetail, VersionId, VersionList, VersionSummary, WIRE_SCHEMA_VERSION,
};
use futures_core::Stream;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::{Body, Method, Response, Url};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;

use crate::diagnostics::{Diagnostics, sanitize_text};
use crate::failure::{CliError, CliResult};
use crate::safe_fs::TemporaryDownload;
use crate::settings::Settings;

/// Largest JSON response body accepted, in bytes.
///
/// The largest documented response is a version listing of
/// `MAX_VERSIONS_PER_LISTING` entries; this bound leaves an order of magnitude
/// of headroom and still refuses an unbounded body.
pub const JSON_BODY_LIMIT: usize = 1 << 20;

/// Most files of one bundle this client publishes, checks, or downloads.
///
/// A server may allow more (`maxFiles` up to 65536), but two responses carry
/// one entry per file, the upload reservation and the version detail, and
/// this client buffers a response before decoding it. The bound keeps that
/// buffer at [`INVENTORY_BODY_LIMIT`].
pub const MAX_CLIENT_FILES: u32 = 8192;

/// Bytes one inventory entry can take in a JSON response: a path of the
/// default `maxPathBytes` (1024) with every byte escaped as two, plus
/// identifiers, digest, media type, size, and member names.
const INVENTORY_ENTRY_BOUND: usize = 2 * 1024 + 512;

/// Largest JSON body accepted for a response that lists one entry per file
/// (about 21 MiB): room for [`MAX_CLIENT_FILES`] entries of the largest
/// default path, so a bundle the client accepted cannot fail on this bound.
pub const INVENTORY_BODY_LIMIT: usize =
    JSON_BODY_LIMIT + MAX_CLIENT_FILES as usize * INVENTORY_ENTRY_BOUND;

/// Largest error body accepted, in bytes.
const ERROR_BODY_LIMIT: usize = 8 << 10;

/// Bytes read from the file and handed to the request body per chunk.
const CHUNK_BYTES: usize = 64 << 10;

/// How long a connection attempt may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a request that abandons an upload may take in total.
pub const ABORT_TIMEOUT: Duration = Duration::from_secs(5);

/// Buffered chunks between the reader task and the request body.
const CHUNK_BUFFER: usize = 2;

/// The private API client.
pub struct ApiClient {
    http: reqwest::Client,
    endpoint: Url,
    credential: CredentialSecret,
}

impl ApiClient {
    /// Builds a client for one endpoint and one credential.
    pub fn new(settings: &Settings, credential: CredentialSecret) -> CliResult<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("artifact/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(CONNECT_TIMEOUT)
            // A redirect could forward the credential or change the host; this
            // build's server never redirects, so none is followed.
            .redirect(reqwest::redirect::Policy::none())
            // An ambient `HTTP_PROXY`/`ALL_PROXY` must not receive the request
            // or the bearer secret. The endpoint is already a literal loopback
            // address, so no proxy is ever correct here: disabling both the
            // explicit proxy list and the environment/system proxy lookup keeps
            // the request on this machine.
            .no_proxy()
            .build()
            .map_err(|error| {
                CliError::local(Error::Internal(format!(
                    "the HTTP client could not be built: {}",
                    sanitize_text(&error.to_string())
                )))
            })?;
        Ok(Self {
            http,
            endpoint: settings.endpoint.clone(),
            credential,
        })
    }

    /// `POST /v1/uploads`.
    pub async fn create_upload(
        &self,
        request: &CreateUploadRequest,
        key: &IdempotencyKey,
    ) -> CliResult<UploadReservation> {
        let body = encode(request)?;
        let response = self
            .send(
                self.request(Method::POST, "v1/uploads")?
                    .header("Idempotency-Key", key.as_str())
                    .header(CONTENT_TYPE, "application/json")
                    .body(body),
            )
            .await?;
        // The reservation lists every declared file.
        decode_bounded(response, INVENTORY_BODY_LIMIT).await
    }

    /// `PUT /v1/uploads/{uploadId}/files/{fileId}`.
    ///
    /// Returns the file as the server stored it, together with the digest of
    /// the bytes this client sent.
    pub async fn upload_file(
        &self,
        upload_id: &UploadId,
        file_id: &FileId,
        file: tokio::fs::File,
        declared_bytes: u64,
    ) -> CliResult<(StoredFile, Sha256Digest)> {
        let (body, reader) = file_body(file, declared_bytes);
        let sent = self
            .request(
                Method::PUT,
                &format!("v1/uploads/{upload_id}/files/{file_id}"),
            )?
            .header(CONTENT_LENGTH, declared_bytes)
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(body)
            .send()
            .await;
        let response = match sent {
            Ok(response) if response.status().is_success() => response,
            // A server that refuses a file answers once it has inspected the
            // leading bytes, before the rest of the body has been sent.
            Ok(response) => {
                let answer = self.server_failure(response).await;
                return Err(reader.reason_for(answer, true).await);
            }
            Err(error) => return Err(reader.reason_for(transport_failure(error), false).await),
        };
        let stored: StoredFile = match decode_response(response).await {
            Ok(stored) => stored,
            Err(error) => {
                reader.abort();
                return Err(error);
            }
        };
        let digest = reader.finish().await?;
        Ok((stored, digest))
    }

    /// `POST /v1/uploads/{uploadId}/finalize`.
    pub async fn finalize_upload(&self, upload_id: &UploadId) -> CliResult<FinalizeResponse> {
        let response = self
            .send(
                self.request(Method::POST, &format!("v1/uploads/{upload_id}/finalize"))?
                    .body(Vec::new()),
            )
            .await?;
        decode_response(response).await
    }

    /// `DELETE /v1/uploads/{uploadId}`: abandons a reservation.
    ///
    /// The whole request is bounded by [`ABORT_TIMEOUT`], because it runs
    /// while the command is already failing or was interrupted.
    pub async fn abort_upload(&self, upload_id: &UploadId) -> CliResult<()> {
        self.send(
            self.request(Method::DELETE, &format!("v1/uploads/{upload_id}"))?
                .timeout(ABORT_TIMEOUT),
        )
        .await
        .map(drop)
    }

    /// `GET /v1/artifacts` with optional filters.
    pub async fn list_artifacts(&self, query: &ArtifactListQuery) -> CliResult<ArtifactList> {
        let mut url = self.endpoint.join("v1/artifacts").map_err(|_| {
            CliError::local(Error::Internal(
                "the request path could not be resolved".to_owned(),
            ))
        })?;
        {
            let mut pairs = url.query_pairs_mut();
            if let Some(kind) = query.kind {
                pairs.append_pair("kind", kind.as_str());
            }
            match query.access {
                Some(AccessState::Public) => {
                    pairs.append_pair("access", "public");
                }
                Some(AccessState::Private) => {
                    pairs.append_pair("access", "private");
                }
                _ => {}
            }
            if let Some(q) = &query.q {
                pairs.append_pair("q", q);
            }
            if let Some(limit) = query.limit {
                pairs.append_pair("limit", &limit.to_string());
            }
        }
        let response = self
            .send(
                self.http
                    .get(url)
                    .bearer_auth(self.credential.expose_secret()),
            )
            .await?;
        decode_response(response).await
    }

    /// `GET /v1/artifacts/{artifactId}`.
    pub async fn artifact(&self, artifact_id: &ArtifactId) -> CliResult<ArtifactDetail> {
        let response = self
            .send(self.request(Method::GET, &format!("v1/artifacts/{artifact_id}"))?)
            .await?;
        decode_response(response).await
    }

    /// View counts of an artifact's public links.
    pub async fn views(&self, artifact_id: &ArtifactId) -> CliResult<ArtifactViews> {
        self.get_json(&format!("v1/artifacts/{artifact_id}/views"))
            .await
    }

    /// The newest version of an artifact.
    pub async fn newest_version(&self, artifact_id: &ArtifactId) -> CliResult<VersionSummary> {
        let listing: VersionList = self
            .get_json(&format!("v1/artifacts/{artifact_id}/versions"))
            .await?;
        listing
            .versions
            .into_iter()
            .next()
            .ok_or_else(|| CliError::local(Error::NotFound))
    }

    /// `GET /v1/artifacts/{artifactId}/versions/{versionId}`.
    pub async fn version_detail(
        &self,
        artifact_id: &ArtifactId,
        version_id: &VersionId,
    ) -> CliResult<VersionDetail> {
        // The detail carries the whole inventory.
        let path = format!("v1/artifacts/{artifact_id}/versions/{version_id}");
        let response = self.send(self.request(Method::GET, &path)?).await?;
        decode_bounded(response, INVENTORY_BODY_LIMIT).await
    }

    /// `DELETE /v1/artifacts/{artifactId}`.
    pub async fn delete_artifact(&self, artifact_id: &ArtifactId) -> CliResult<DeleteResponse> {
        let response = self
            .send(self.request(Method::DELETE, &format!("v1/artifacts/{artifact_id}"))?)
            .await?;
        decode_response(response).await
    }

    /// `POST /v1/versions/{versionId}/publication`.
    pub async fn publish_version(
        &self,
        version_id: &VersionId,
        request: &PublicationRequest,
    ) -> CliResult<PublicationResponse> {
        self.publish(&format!("v1/versions/{version_id}/publication"), request)
            .await
    }

    /// `POST /v1/artifacts/{artifactId}/publication`.
    pub async fn publish_artifact(
        &self,
        artifact_id: &ArtifactId,
        request: &PublicationRequest,
    ) -> CliResult<PublicationResponse> {
        self.publish(&format!("v1/artifacts/{artifact_id}/publication"), request)
            .await
    }

    /// `PUT /v1/artifacts/{artifactId}/retention`.
    pub async fn set_retention(
        &self,
        artifact_id: &ArtifactId,
        delete_in_seconds: u64,
    ) -> CliResult<RetentionResponse> {
        let body = encode(&RetentionRequest { delete_in_seconds })?;
        let response = self
            .send(
                self.request(
                    Method::PUT,
                    &format!("v1/artifacts/{artifact_id}/retention"),
                )?
                .header(CONTENT_TYPE, "application/json")
                .body(body),
            )
            .await?;
        decode_response(response).await
    }

    /// `DELETE /v1/artifacts/{artifactId}/retention`.
    pub async fn clear_retention(&self, artifact_id: &ArtifactId) -> CliResult<RetentionResponse> {
        let response = self
            .send(self.request(
                Method::DELETE,
                &format!("v1/artifacts/{artifact_id}/retention"),
            )?)
            .await?;
        decode_response(response).await
    }

    /// Sends a publication request. A request without options is an empty
    /// body, which every server accepts.
    async fn publish(
        &self,
        path: &str,
        request: &PublicationRequest,
    ) -> CliResult<PublicationResponse> {
        let builder = self.request(Method::POST, path)?;
        let builder = if *request == PublicationRequest::default() {
            builder.body(Vec::new())
        } else {
            builder
                .header(CONTENT_TYPE, "application/json")
                .body(encode(request)?)
        };
        let response = self.send(builder).await?;
        decode_response(response).await
    }

    /// `DELETE /v1/artifacts/{artifactId}/publication`.
    pub async fn withdraw_artifact_publications(&self, artifact_id: &ArtifactId) -> CliResult<()> {
        self.send(self.request(
            Method::DELETE,
            &format!("v1/artifacts/{artifact_id}/publication"),
        )?)
        .await?;
        Ok(())
    }

    /// `DELETE /v1/versions/{versionId}/publication`.
    pub async fn withdraw_publication(&self, version_id: &VersionId) -> CliResult<()> {
        self.send(self.request(
            Method::DELETE,
            &format!("v1/versions/{version_id}/publication"),
        )?)
        .await?;
        Ok(())
    }

    /// Opens `GET /v1/artifacts/{artifactId}/versions/{versionId}/files/{fileId}`.
    pub async fn open_file_download(
        &self,
        artifact_id: &ArtifactId,
        version_id: &VersionId,
        file_id: &FileId,
    ) -> CliResult<DownloadStream> {
        let response = self
            .send(self.request(
                Method::GET,
                &format!("v1/artifacts/{artifact_id}/versions/{version_id}/files/{file_id}"),
            )?)
            .await?;
        Ok(DownloadStream {
            response,
            hasher: Sha256::new(),
        })
    }

    /// `GET /v1/capabilities`.
    ///
    /// `None` when the server predates the route: it answers an unknown route
    /// with its uniform `404 not_found`. A report with another schema version is
    /// refused rather than guessed at. Any other failure is returned unchanged.
    pub async fn capabilities(&self) -> CliResult<Option<CapabilitiesResponse>> {
        let response = self
            .request(Method::GET, "/v1/capabilities")?
            .send()
            .await
            .map_err(transport_failure)?;
        let status = response.status();
        if !status.is_success() {
            let error = self.server_failure(response).await;
            // Only the answer of a server without the route means "older
            // server": status 404 with the v1 `not_found` envelope. Any other
            // status, even with that code, is a failure.
            return if status == reqwest::StatusCode::NOT_FOUND
                && matches!(&error, CliError::Remote(_))
                && error.code() == ErrorCode::NotFound
            {
                Ok(None)
            } else {
                Err(error)
            };
        }
        let report: CapabilitiesResponse = decode_response(response).await?;
        if report.schema_version != WIRE_SCHEMA_VERSION {
            return Err(CliError::local(Error::Unavailable(format!(
                "the server's capability report has schemaVersion {}; this client understands \
                 only {WIRE_SCHEMA_VERSION}",
                report.schema_version
            ))));
        }
        Ok(Some(self.redact_report(report)))
    }

    /// Removes the credential from every server-supplied string of a capability
    /// report, which `capabilities` prints, for the reason given at
    /// [`Self::server_failure`].
    fn redact_report(&self, mut report: CapabilitiesResponse) -> CapabilitiesResponse {
        let secret = self.credential.expose_secret();
        let redact = |text: &mut String| *text = redact_secret(text, secret);
        redact(&mut report.build.name);
        redact(&mut report.build.version);
        if let Some(revision) = report.build.revision.as_mut() {
            redact(revision);
        }
        for profile in &mut report.presentation_profiles {
            redact(&mut profile.name);
            profile.kinds.iter_mut().for_each(redact);
            profile.data_media_types.iter_mut().for_each(redact);
        }
        report
    }

    /// Sends a GET for a JSON body.
    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> CliResult<T> {
        let response = self.send(self.request(Method::GET, path)?).await?;
        decode_response(response).await
    }

    /// Builds an authenticated request for a path on the configured endpoint.
    fn request(&self, method: Method, path: &str) -> CliResult<reqwest::RequestBuilder> {
        let url = self.endpoint.join(path).map_err(|_| {
            CliError::local(Error::Internal(
                "the request path could not be resolved".to_owned(),
            ))
        })?;
        Ok(self
            .http
            .request(method, url)
            .bearer_auth(self.credential.expose_secret()))
    }

    /// Sends a request, mapping transport failures and error statuses.
    async fn send(&self, request: reqwest::RequestBuilder) -> CliResult<Response> {
        let response = request.send().await.map_err(transport_failure)?;
        if response.status().is_success() {
            return Ok(response);
        }
        Err(self.server_failure(response).await)
    }

    /// Maps a failed status onto the server's envelope, or onto the status alone.
    ///
    /// The body is never echoed: only a valid v1 envelope is read, and an
    /// unrecognized body is reported by status. A message in that envelope has
    /// the credential removed, because the server is given the secret in the
    /// `Authorization` header and a broken or hostile server could echo it back
    /// into the text this process prints, logs, or the operator pastes.
    async fn server_failure(&self, response: Response) -> CliError {
        let status = response.status();
        let body = match read_bounded(response, ERROR_BODY_LIMIT).await {
            Ok(body) => body,
            Err(error) => return error,
        };
        match serde_json::from_slice::<ErrorEnvelope>(&body) {
            Ok(envelope) if envelope.schema_version == WIRE_SCHEMA_VERSION => {
                CliError::remote(ErrorBody {
                    code: envelope.error.code,
                    message: redact_secret(
                        &envelope.error.message,
                        self.credential.expose_secret(),
                    ),
                })
            }
            Ok(envelope) => CliError::local(Error::Unavailable(format!(
                "the server answered status {status} with schemaVersion {}; this client understands \
                 only {WIRE_SCHEMA_VERSION}",
                envelope.schema_version
            ))),
            Err(_) => CliError::local(Error::Unavailable(format!(
                "the server answered status {status} without a v1 error envelope"
            ))),
        }
    }
}

/// Replacement for a credential that a server echoed back.
const REDACTED_SECRET: &str = "[redacted]";

/// Removes the bearer secret from server-supplied text.
fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() || !text.contains(secret) {
        return text.to_owned();
    }
    text.replace(secret, REDACTED_SECRET)
}

/// An in-flight download body.
///
/// Chunks are written straight to the destination file and hashed on the way,
/// so a whole file is never held in memory.
pub struct DownloadStream {
    response: Response,
    hasher: Sha256,
}

impl DownloadStream {
    /// The length the response announces, when it announces one.
    pub fn content_length(&self) -> Option<u64> {
        self.response.content_length()
    }

    /// Writes the next chunk of the body, returning how many bytes it held.
    ///
    /// `Ok(None)` means the body is complete. The caller compares the total to
    /// the length the server committed in the inventory.
    pub async fn write_next(
        &mut self,
        destination: &mut TemporaryDownload,
        diagnostics: Diagnostics,
    ) -> CliResult<Option<usize>> {
        match self.response.chunk().await.map_err(transport_failure)? {
            Some(chunk) => {
                self.hasher.update(&chunk);
                destination.write_all(&chunk, diagnostics).await?;
                Ok(Some(chunk.len()))
            }
            None => Ok(None),
        }
    }

    /// The digest of the bytes received so far.
    pub fn digest(&self) -> Sha256Digest {
        let digest: [u8; 32] = self.hasher.clone().finalize().into();
        Sha256Digest::from_bytes(digest)
    }
}

/// Generates the idempotency key for one create-upload attempt.
///
/// The key is random per attempt rather than derived from the content: a
/// derived key would make a later, deliberate re-publish replay the earlier
/// reservation, and this build has no request retry that needs to share a key.
pub fn new_idempotency_key() -> CliResult<IdempotencyKey> {
    const HEX: &[u8; 16] = b"0123456789abcdef";

    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| {
        CliError::local(Error::Internal(format!(
            "operating-system randomness unavailable: {error}"
        )))
    })?;
    let mut text = String::with_capacity(5 + bytes.len() * 2);
    text.push_str("cli1-");
    for byte in bytes {
        text.push(HEX[(byte >> 4) as usize] as char);
        text.push(HEX[(byte & 0x0f) as usize] as char);
    }
    IdempotencyKey::parse(&text).map_err(CliError::local)
}

/// Splits a file into a request body and its reader task.
fn file_body(file: tokio::fs::File, declared_bytes: u64) -> (Body, Reader) {
    let (sender, receiver) = mpsc::channel(CHUNK_BUFFER);
    let task = tokio::spawn(stream_file(file, declared_bytes, sender));
    (Body::wrap_stream(ChunkStream { receiver }), Reader { task })
}

/// Streams exactly `declared_bytes` from the file, hashing them.
async fn stream_file(
    mut file: tokio::fs::File,
    declared_bytes: u64,
    sender: mpsc::Sender<Result<Vec<u8>, io::Error>>,
) -> io::Result<Sha256Digest> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; CHUNK_BYTES];
    let mut remaining = declared_bytes;
    while remaining > 0 {
        let wanted = remaining.min(CHUNK_BYTES as u64) as usize;
        let read = file.read(&mut buffer[..wanted]).await?;
        if read == 0 {
            return Err(fail_stream(
                &sender,
                io::ErrorKind::UnexpectedEof,
                format!(
                    "the selected file is shorter than the {declared_bytes} bytes declared at \
                     selection"
                ),
            ));
        }
        hasher.update(&buffer[..read]);
        remaining -= read as u64;
        if sender.send(Ok(buffer[..read].to_vec())).await.is_err() {
            // The request ended before the body was complete; the caller
            // reports that failure, so the reason here is only internal.
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the request ended before the file was fully sent",
            ));
        }
    }
    // The declared length came from the opened handle. Extra bytes mean the file
    // grew after selection, and sending only the declared prefix would publish
    // truncated content, so the transfer fails instead.
    let mut probe = [0u8; 1];
    if file.read(&mut probe).await? > 0 {
        return Err(fail_stream(
            &sender,
            io::ErrorKind::InvalidData,
            format!(
                "the selected file grew after selection; the {declared_bytes}-byte declared length \
                 is no longer exact"
            ),
        ));
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok(Sha256Digest::from_bytes(digest))
}

/// Reports a body failure to the transport and returns the error to the caller.
///
/// The notification is best-effort and non-blocking: the transport may already
/// have stopped reading the body, and a reader task must never wait on it.
fn fail_stream(
    sender: &mpsc::Sender<Result<Vec<u8>, io::Error>>,
    kind: io::ErrorKind,
    message: String,
) -> io::Error {
    let _ = sender.try_send(Err(io::Error::new(kind, message.clone())));
    io::Error::new(kind, message)
}

/// The request body fed by the reader task.
struct ChunkStream {
    receiver: mpsc::Receiver<Result<Vec<u8>, io::Error>>,
}

impl Stream for ChunkStream {
    type Item = Result<Vec<u8>, io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.receiver.poll_recv(context)
    }
}

/// The reader task behind a streaming request body.
struct Reader {
    task: tokio::task::JoinHandle<io::Result<Sha256Digest>>,
}

impl Reader {
    /// Stops the reader task; the transport no longer needs the body.
    fn abort(&self) {
        self.task.abort();
    }

    /// The error to report when the transfer request failed.
    ///
    /// A failure of the local file (it shrank, grew, or could not be read) is
    /// the most specific reason. A reader that stopped only because the request
    /// stopped taking the body (`BrokenPipe`) is a symptom, not a cause: a
    /// server that refuses a file answers as soon as it has inspected the
    /// leading bytes, before the rest arrives. Its answer is then the reason;
    /// without one, the connection failure is reported, naming the likely
    /// refusal.
    async fn reason_for(self, request: CliError, answered: bool) -> CliError {
        match self.task.await {
            Ok(Err(error)) if error.kind() == io::ErrorKind::BrokenPipe => {
                if answered {
                    request
                } else {
                    // The hint comes first: messages are cut at a fixed length,
                    // and the transport detail (it names the whole URL) is the
                    // part worth losing.
                    CliError::reason(
                        request.code(),
                        format!(
                            "the server may have refused the file: the connection closed before \
                             it was fully sent (run `etalink check --server`); {}",
                            request.detail()
                        ),
                    )
                }
            }
            Ok(Err(error)) => CliError::local(Error::Unavailable(format!(
                "the file could not be streamed: {}",
                sanitize_text(&error.to_string())
            ))),
            Ok(Ok(_)) => request,
            Err(join) => CliError::local(Error::Internal(format!(
                "the file reader stopped unexpectedly: {}",
                sanitize_text(&join.to_string())
            ))),
        }
    }

    /// Waits for the digest of the bytes that were sent.
    async fn finish(self) -> CliResult<Sha256Digest> {
        match self.task.await {
            Ok(Ok(digest)) => Ok(digest),
            Ok(Err(error)) => Err(CliError::local(Error::Unavailable(format!(
                "the file could not be streamed: {}",
                sanitize_text(&error.to_string())
            )))),
            Err(join) => Err(CliError::local(Error::Internal(format!(
                "the file reader stopped unexpectedly: {}",
                sanitize_text(&join.to_string())
            )))),
        }
    }
}

/// Serializes a request body.
fn encode<T: Serialize>(value: &T) -> CliResult<Vec<u8>> {
    serde_json::to_vec(value).map_err(|error| {
        CliError::local(Error::Internal(format!(
            "the request could not be serialized: {error}"
        )))
    })
}

/// Reads a body bounded by [`JSON_BODY_LIMIT`] and decodes it.
async fn decode_response<T: DeserializeOwned>(response: Response) -> CliResult<T> {
    decode_bounded(response, JSON_BODY_LIMIT).await
}

/// Reads a body of at most `limit` bytes and decodes it.
async fn decode_bounded<T: DeserializeOwned>(response: Response, limit: usize) -> CliResult<T> {
    let bytes = read_bounded(response, limit).await?;
    serde_json::from_slice(&bytes).map_err(|_| {
        CliError::local(Error::Unavailable(
            "the server returned a response this client cannot decode".to_owned(),
        ))
    })
}

/// Reads at most `limit` bytes of a response body.
async fn read_bounded(mut response: Response, limit: usize) -> CliResult<Vec<u8>> {
    let mut collected: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport_failure)? {
        if collected.len() + chunk.len() > limit {
            return Err(CliError::local(Error::Unavailable(format!(
                "the server response exceeds the {limit}-byte limit for this route"
            ))));
        }
        collected.extend_from_slice(&chunk);
    }
    Ok(collected)
}

/// Maps a transport failure.
fn transport_failure(error: reqwest::Error) -> CliError {
    if error.is_decode() {
        return CliError::local(Error::Unavailable(
            "the server response ended before it was complete".to_owned(),
        ));
    }
    CliError::local(Error::Unavailable(format!(
        "the request to the configured endpoint failed: {}",
        sanitize_text(&error.to_string())
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// A reader task that stopped because the request stopped taking the body.
    fn closed_reader() -> Reader {
        Reader {
            task: tokio::spawn(async {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "the request ended before the file was fully sent",
                ))
            }),
        }
    }

    #[tokio::test]
    async fn a_closed_connection_names_the_likely_refusal_even_with_a_long_transport_error() {
        // A transport error as long as a real one, which names the whole URL.
        let transport = CliError::local(Error::Unavailable(format!(
            "the request to the configured endpoint failed: error sending request for url \
             (http://127.0.0.1:41103/v1/uploads/upl_{}/files/fl_{})",
            "1".repeat(32),
            "2".repeat(32)
        )));
        let reported = closed_reader().reason_for(transport, false).await;
        assert_eq!(reported.code(), ErrorCode::Unavailable);
        let message = reported.envelope().error.message;
        assert!(message.contains("may have refused the file"), "{message}");
        assert!(message.contains("etalink check --server"), "{message}");
        assert!(
            !message.contains("fully sent\"") && !message.contains("ended before"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn a_server_answer_is_reported_unchanged_when_the_body_was_cut_off() {
        let answer = CliError::remote(ErrorBody {
            code: ErrorCode::Unsupported,
            message: "unsupported: media type outside the web-kind allowlist is not implemented \
                      in this build"
                .to_owned(),
        });
        let reported = closed_reader().reason_for(answer, true).await;
        assert_eq!(reported.code(), ErrorCode::Unsupported);
        assert!(reported.detail().contains("web-kind allowlist"));
        assert!(!reported.detail().contains("may have refused"));
    }

    /// Streams one file through the reader task and drains the body channel.
    async fn run_stream(
        path: &Path,
        declared: u64,
    ) -> (
        Vec<u8>,
        mpsc::Receiver<Result<Vec<u8>, io::Error>>,
        Option<String>,
        bool,
    ) {
        let file = tokio::fs::File::open(path).await.unwrap();
        let (sender, receiver) = mpsc::channel(4);
        let task = tokio::spawn(stream_file(file, declared, sender));
        let mut collected = Vec::new();
        let mut failure = None;
        let mut receiver = receiver;
        while let Some(item) = receiver.recv().await {
            match item {
                Ok(chunk) => collected.extend_from_slice(&chunk),
                Err(error) => {
                    failure = Some(error.to_string());
                    break;
                }
            }
        }
        let succeeded = task.await.unwrap().is_ok();
        (collected, receiver, failure, succeeded)
    }

    #[tokio::test]
    async fn a_file_shorter_than_the_declared_length_fails_the_transfer() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("short.bin");
        std::fs::write(&path, b"abc").unwrap();

        let (collected, _receiver, failure, succeeded) = run_stream(&path, 10).await;
        assert_eq!(collected, b"abc");
        assert!(!succeeded);
        assert!(
            failure
                .as_deref()
                .is_some_and(|text| text.contains("shorter than")),
            "{failure:?}"
        );
    }

    #[tokio::test]
    async fn a_file_that_grew_after_selection_fails_the_transfer() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("grown.bin");
        std::fs::write(&path, b"0123456789").unwrap();

        // The declared length is the length the file had at selection.
        let (collected, _receiver, failure, succeeded) = run_stream(&path, 5).await;
        assert_eq!(collected, b"01234");
        assert!(!succeeded);
        assert!(
            failure
                .as_deref()
                .is_some_and(|text| text.contains("grew after selection")),
            "{failure:?}"
        );
    }
}
