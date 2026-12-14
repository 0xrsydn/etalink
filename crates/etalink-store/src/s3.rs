//! Garage/S3 adapter with explicit configuration.
//!
//! # Qualification status
//!
//! Qualified against Garage 1.3.1 and Cloudflare R2 (2026-10-01, private
//! Standard bucket in APAC, default jurisdiction, region `auto`) by
//! `tests/s3_live.rs` with `ETALINK_S3_LIVE=1`: single and multipart writes,
//! range reads, listing, overwrite, delete, and multipart continuation/abort.
//! R2 upload identifiers are opaque, and its continuation marker can differ
//! from the last listed identifier; callers must reuse `next_cursor`.
//! Other S3-compatible services and R2 jurisdictions are not qualified.
//! The SDK's default checksums apply only where an operation requires them,
//! because the adapter streams unsized bodies and verifies its own SHA-256.
//!
//! # Configuration rules
//!
//! Every value is supplied explicitly; nothing falls back to a default endpoint,
//! to AWS' public endpoints, to instance metadata, or to anonymous access:
//!
//! - endpoint, region, bucket, and credentials each come from a named
//!   `ETALINK_S3_*` environment variable ([`S3Config::from_env`]) or from the
//!   caller ([`S3Config::new`]),
//! - addressing is always path-style, because Garage and other S3-compatible
//!   endpoints are addressed by bucket path rather than by a `bucket.host` name,
//! - missing or malformed configuration is [`Error::Unavailable`], raised before
//!   any request could be made.
//!
//! The adapter never creates presigned URLs, never makes a bucket or object
//! public, and never reads the AWS SDK's own environment or profile providers.
//!
//! # Multipart staging
//!
//! S3 binds a multipart upload identifier to the key it was created for, so a
//! multipart object cannot be assembled at the destination and verified
//! afterwards. Instead, `create_multipart`, `upload_part`, and
//! `complete_multipart` operate on the staging key `{key}/_staging`, and the
//! assembled staging object is verified (length and, when the caller supplies
//! one, digest) before a server-side copy publishes it at `key`; the copy is
//! conditional on the verified object's entity tag when the service reports one,
//! so bytes that were never verified cannot be published by a concurrent
//! completion. A staging object left behind by a failed or interrupted
//! completion is not readable at `key`; it remains under the `versions/` prefix,
//! where `list` reports it like any other unreferenced object and the
//! caller-driven cleanup pass removes it once it expires.
//! Garage 1.3.1 and Cloudflare R2 accepted this sequence in live qualification.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::{
    BehaviorVersion, Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation,
};
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::primitives::ByteStream as SdkByteStream;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
use bytes::Bytes;
use futures_core::Stream;
use futures_util::TryStreamExt;
use http_body_util::StreamBody;

use etalink_core::{Error, Sha256Digest, Timestamp};

use crate::digest::{DigestWriter, TapState, TappedStream};
use crate::limits::StoreLimits;
use crate::object::{
    ByteRange, ByteStream, MAX_LIST_LIMIT, MAX_PART_NUMBER, MultipartListing, MultipartUploadId,
    MultipartUploadSummary, ObjectExpectation, ObjectKey, ObjectKeyPrefix, ObjectListing,
    ObjectMetadata, ObjectSummary, PartRef, StoredObject,
};
use crate::store::ObjectStore;

/// Suffix component appended to an object key to form its multipart staging key.
const STAGING_SUFFIX: &str = "_staging";

/// [`STAGING_SUFFIX`] as it appears at the end of a full staging key.
const STAGING_KEY_SUFFIX: &str = "/_staging";

/// The staging key a multipart upload for `key` is created and completed under.
///
/// S3 binds an upload identifier to the key it was created for, so parts cannot
/// be assembled at the destination; the assembled bytes are verified here and
/// only then copied to `key`. The suffix stays inside the key's subtree and
/// under the `versions/` prefix, so an abandoned staging object is listed by the
/// cleanup pass and removed once it expires while unreferenced.
fn staging_key(key: &ObjectKey) -> Result<ObjectKey, Error> {
    ObjectKey::parse(&format!("{}/{STAGING_SUFFIX}", key.as_str()))
}

/// Converts a key reported by the storage service into the key callers know.
///
/// Uploads created by this adapter are stored under their staging key, so
/// listings return `{key}/_staging`; callers must keep seeing `{key}` so that
/// cleanup can abort the upload by its destination key. Provider continuation
/// markers remain unchanged. A key without this adapter's staging suffix is
/// returned unchanged.
fn listed_upload_key(key: &ObjectKey) -> ObjectKey {
    match key.as_str().strip_suffix(STAGING_KEY_SUFFIX) {
        Some(parent) => ObjectKey::parse(parent).unwrap_or_else(|_| key.clone()),
        None => key.clone(),
    }
}

/// Credentials for one explicitly configured storage endpoint.
///
/// The `Debug` implementation redacts every field: a credential value must never
/// reach a log, a diagnostic message, or a test failure output.
#[derive(Clone)]
pub struct S3Credentials {
    access_key_id: String,
    secret_access_key: String,
    session_token: Option<String>,
}

impl S3Credentials {
    /// Longest accepted access key identifier.
    pub const MAX_ACCESS_KEY_BYTES: usize = 256;
    /// Longest accepted secret access key.
    pub const MAX_SECRET_KEY_BYTES: usize = 256;
    /// Longest accepted session token.
    pub const MAX_SESSION_TOKEN_BYTES: usize = 4_096;

    /// Builds credentials from explicit values.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unavailable`] naming the field when a value is empty, too
    /// long, or carries control characters or surrounding whitespace. No value is
    /// trimmed, escaped, or otherwise repaired.
    pub fn new(
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
        session_token: Option<String>,
    ) -> Result<Self, Error> {
        let credentials = Self {
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            session_token,
        };
        validate_secret(
            S3Config::ACCESS_KEY_ENV,
            &credentials.access_key_id,
            Self::MAX_ACCESS_KEY_BYTES,
        )?;
        validate_secret(
            S3Config::SECRET_KEY_ENV,
            &credentials.secret_access_key,
            Self::MAX_SECRET_KEY_BYTES,
        )?;
        if let Some(token) = &credentials.session_token {
            validate_secret(
                S3Config::SESSION_TOKEN_ENV,
                token,
                Self::MAX_SESSION_TOKEN_BYTES,
            )?;
        }
        Ok(credentials)
    }

    /// The first characters of the access key identifier, for telling keys
    /// apart in reports. Never the full identifier, never the secret.
    pub fn access_key_id_hint(&self) -> String {
        let prefix: String = self.access_key_id.chars().take(4).collect();
        format!("{prefix}…")
    }

    /// The access key identifier, for building the SDK configuration.
    fn access_key_id(&self) -> &str {
        &self.access_key_id
    }

    /// The secret access key, for building the SDK configuration.
    fn secret_access_key(&self) -> &str {
        &self.secret_access_key
    }

    /// The session token, when one was configured.
    fn session_token(&self) -> Option<&str> {
        self.session_token.as_deref()
    }
}

impl std::fmt::Debug for S3Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Credentials")
            .field("access_key_id", &"<redacted>")
            .field("secret_access_key", &"<redacted>")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Explicit storage endpoint configuration for the S3 adapter.
///
/// There is no `Default` implementation on purpose: an adapter built from
/// ambient defaults would point at a service the operator never chose.
#[derive(Debug, Clone)]
pub struct S3Config {
    endpoint_url: String,
    region: String,
    bucket: String,
    credentials: S3Credentials,
}

impl S3Config {
    /// Environment variable that names the endpoint URL.
    pub const ENDPOINT_ENV: &'static str = "ETALINK_S3_ENDPOINT";
    /// Environment variable that names the region.
    pub const REGION_ENV: &'static str = "ETALINK_S3_REGION";
    /// Environment variable that names the bucket.
    pub const BUCKET_ENV: &'static str = "ETALINK_S3_BUCKET";
    /// Environment variable that carries the access key identifier.
    pub const ACCESS_KEY_ENV: &'static str = "ETALINK_S3_ACCESS_KEY_ID";
    /// Environment variable that carries the secret access key.
    pub const SECRET_KEY_ENV: &'static str = "ETALINK_S3_SECRET_ACCESS_KEY";
    /// Optional environment variable that carries a session token.
    pub const SESSION_TOKEN_ENV: &'static str = "ETALINK_S3_SESSION_TOKEN";

    /// Builds and validates a configuration from explicit values.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unavailable`] naming the offending field when the
    /// endpoint is not an absolute `http://`/`https://` URL, the region or bucket
    /// name is malformed, or a credential value is unusable.
    pub fn new(
        endpoint_url: impl Into<String>,
        region: impl Into<String>,
        bucket: impl Into<String>,
        credentials: S3Credentials,
    ) -> Result<Self, Error> {
        Ok(Self {
            endpoint_url: validate_endpoint(&endpoint_url.into())?,
            region: validate_region(&region.into())?,
            bucket: validate_bucket(&bucket.into())?,
            credentials,
        })
    }

    /// Reads the configuration from the process environment.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unavailable`] naming the first missing or malformed
    /// `ETALINK_S3_*` variable. A missing endpoint fails here rather than
    /// defaulting to any AWS or public endpoint.
    pub fn from_env() -> Result<Self, Error> {
        Self::from_source(&etalink_core::legacy::variable)
    }

    /// Reads the configuration through `lookup`.
    ///
    /// This is the injectable form of [`S3Config::from_env`]; it exists so tests
    /// can exercise configuration failure without modifying process-wide state.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unavailable`] naming the first missing or malformed
    /// variable.
    pub fn from_source(lookup: &dyn Fn(&str) -> Option<String>) -> Result<Self, Error> {
        let endpoint = required(lookup, Self::ENDPOINT_ENV)?;
        let region = required(lookup, Self::REGION_ENV)?;
        let bucket = required(lookup, Self::BUCKET_ENV)?;
        let access_key_id = required(lookup, Self::ACCESS_KEY_ENV)?;
        let secret_access_key = required(lookup, Self::SECRET_KEY_ENV)?;
        let session_token = lookup(Self::SESSION_TOKEN_ENV);
        let credentials = S3Credentials::new(access_key_id, secret_access_key, session_token)?;
        Self::new(endpoint, region, bucket, credentials)
    }

    /// The configured endpoint URL.
    pub fn endpoint_url(&self) -> &str {
        &self.endpoint_url
    }

    /// The configured region.
    pub fn region(&self) -> &str {
        &self.region
    }

    /// The configured bucket.
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// The configured credentials.
    pub fn credentials(&self) -> &S3Credentials {
        &self.credentials
    }
}

/// Object storage backed by an S3-compatible endpoint (Garage, MinIO, S3).
///
/// Construction is offline: it validates configuration and builds a client, and
/// makes no request. See the module documentation for the qualification status.
pub struct S3ObjectStore {
    client: Client,
    bucket: String,
    limits: StoreLimits,
}

impl std::fmt::Debug for S3ObjectStore {
    /// Reports the endpoint-independent parts only.
    ///
    /// The SDK client's own `Debug` output includes the configured access key
    /// identifier, so this adapter prints neither the client nor any credential
    /// material.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3ObjectStore")
            .field("bucket", &self.bucket)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl S3ObjectStore {
    /// Builds the adapter from validated configuration.
    ///
    /// # Errors
    ///
    /// Currently infallible beyond construction of the SDK client; validation
    /// happens in [`S3Config`], before this call.
    pub fn new(config: S3Config, limits: StoreLimits) -> Result<Self, Error> {
        let credentials = Credentials::new(
            config.credentials.access_key_id(),
            config.credentials.secret_access_key(),
            config.credentials.session_token().map(str::to_owned),
            None,
            "etalink-store-explicit-configuration",
        );
        let sdk_config = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(config.region))
            .endpoint_url(config.endpoint_url)
            .credentials_provider(credentials)
            // Garage and comparable endpoints are addressed by bucket path; a
            // virtual-host bucket name would need per-bucket DNS that the
            // prototype does not own.
            .force_path_style(true)
            // The adapter streams bodies of unknown length and computes and
            // verifies its own SHA-256. The SDK's default request checksums
            // need a sized body and use aws-chunked trailers, which Garage and
            // other S3-compatible services do not all accept, so they apply
            // only where an operation requires them.
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
            .build();
        Ok(Self {
            client: Client::from_conf(sdk_config),
            bucket: config.bucket,
            limits,
        })
    }

    /// The configured bucket.
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    fn ensure_within_limits(&self, size: u64) -> Result<(), Error> {
        if size > self.limits.max_object_bytes() {
            return Err(Error::LimitExceeded(format!(
                "declared size {size} exceeds the configured maximum of {} bytes",
                self.limits.max_object_bytes()
            )));
        }
        Ok(())
    }

    /// Reads and hashes a stored object without buffering it.
    ///
    /// Also returns the storage-native entity tag of exactly the bytes that were
    /// read, so a later conditional copy can prove it publishes those bytes.
    async fn digest_of(
        &self,
        key: &ObjectKey,
        expected_size: u64,
    ) -> Result<(Sha256Digest, Option<String>), Error> {
        let output = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            .send()
            .await
            .map_err(|error| s3_error("GetObject", &error))?;
        let e_tag = output.e_tag().map(str::to_owned);
        let mut body = output.body;
        let mut digest = DigestWriter::new();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|_| {
                Error::Unavailable("storage response stream failed during GetObject".to_owned())
            })?;
            let arrived = digest.bytes_written() + chunk.len() as u64;
            if arrived > expected_size {
                return Err(Error::Internal(
                    "stored object is larger than its recorded length".to_owned(),
                ));
            }
            digest.write(&chunk)?;
        }
        let (size_bytes, sha256) = digest.finish();
        if size_bytes != expected_size {
            return Err(Error::Internal(
                "stored object is shorter than its recorded length".to_owned(),
            ));
        }
        Ok((sha256, e_tag))
    }

    /// Verifies an assembled staging object before it is published.
    ///
    /// The length must equal the caller's declared size, and when the caller
    /// supplied a digest the assembled bytes must hash to it. Returns the
    /// adapter-computed digest of the assembled bytes and, when the service
    /// reported one, the entity tag of exactly those bytes.
    async fn verify_staging(
        &self,
        staging: &ObjectKey,
        declared: u64,
        expected: ObjectExpectation,
    ) -> Result<(Sha256Digest, Option<String>), Error> {
        let metadata = self.head(staging).await?;
        if metadata.size_bytes != declared {
            return Err(Error::InvalidRequest(format!(
                "assembled object holds {} bytes but the declared size is {declared}",
                metadata.size_bytes
            )));
        }
        let (sha256, e_tag) = self.digest_of(staging, declared).await?;
        if let Some(want) = expected.sha256()
            && sha256 != want
        {
            return Err(Error::InvalidRequest(
                "assembled object does not match the expected digest".to_owned(),
            ));
        }
        Ok((sha256, e_tag))
    }

    /// Copies a verified staging object onto its final key.
    ///
    /// `CopyObject` publishes atomically: the destination holds either its
    /// previous content or the complete verified object, never a partial write.
    /// The source is `bucket/key`, and staging keys contain only `[a-z0-9/_-]`,
    /// so the copy source needs no escaping beyond the bucket separator.
    ///
    /// When the service reported an entity tag for the verified bytes, the copy
    /// is conditional on it: if a concurrent completion replaced the staging
    /// object between verification and publication, the copy fails instead of
    /// publishing bytes the caller never verified.
    async fn publish_staging(
        &self,
        staging: &ObjectKey,
        key: &ObjectKey,
        e_tag: Option<&str>,
    ) -> Result<(), Error> {
        let mut request = self
            .client
            .copy_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            .copy_source(format!("{}/{}", self.bucket, staging.as_str()));
        if let Some(e_tag) = e_tag {
            request = request.copy_source_if_match(e_tag);
        }
        request
            .send()
            .await
            .map_err(|error| s3_error("CopyObject", &error))?;
        Ok(())
    }

    /// Removes a staging object that will not be published.
    ///
    /// Deletion is best effort by design: a staging object is never the result
    /// of a completed call, and one that survives this call stays under the
    /// `versions/` prefix, so the cleanup pass removes it once it expires and
    /// remains unreferenced. A failed deletion must therefore never replace the
    /// verification or publication result that the caller needs to see.
    async fn discard_staging(&self, staging: &ObjectKey) {
        let _ = self
            .client
            .delete_object()
            .bucket(&self.bucket)
            .key(staging.as_str())
            .send()
            .await;
    }

    /// Aborts one multipart upload at `key`.
    async fn abort_at(&self, key: &ObjectKey, upload: &MultipartUploadId) -> Result<(), Error> {
        match self
            .client
            .abort_multipart_upload()
            .bucket(&self.bucket)
            .key(key.as_str())
            .upload_id(upload.as_str())
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(error) => Err(s3_error("AbortMultipartUpload", &error)),
        }
    }
}

#[async_trait]
impl ObjectStore for S3ObjectStore {
    async fn put(
        &self,
        key: &ObjectKey,
        body: ByteStream,
        expected: ObjectExpectation,
    ) -> Result<StoredObject, Error> {
        let declared = expected.size_bytes();
        self.ensure_within_limits(declared)?;
        let state = Arc::new(TapState::new(
            declared,
            self.limits.max_object_bytes(),
            expected.sha256(),
        ));
        let result = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            .content_length(declared as i64)
            .body(sdk_body(body, state.clone()))
            .send()
            .await;
        match result {
            Ok(_) => {
                let (size_bytes, sha256) = state.finish_acknowledged()?;
                Ok(StoredObject {
                    key: key.clone(),
                    size_bytes,
                    sha256,
                })
            }
            Err(error) => Err(prefer_tap_failure(state.failure(), "PutObject", &error)),
        }
    }

    async fn get_range(&self, key: &ObjectKey, range: ByteRange) -> Result<ByteStream, Error> {
        if !range.is_within(self.limits.max_range_bytes()) {
            return Err(Error::LimitExceeded(format!(
                "range of {} bytes exceeds the configured maximum of {} bytes",
                range.len(),
                self.limits.max_range_bytes()
            )));
        }
        let metadata = self.head(key).await?;
        if range.start() >= metadata.size_bytes || range.end_inclusive() >= metadata.size_bytes {
            return Err(Error::InvalidRequest(format!(
                "byte range {}-{} is outside an object of {} bytes",
                range.start(),
                range.end_inclusive(),
                metadata.size_bytes
            )));
        }
        let output = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            .range(format!("bytes={}-{}", range.start(), range.end_inclusive()))
            .send()
            .await
            .map_err(|error| s3_error("GetObject", &error))?;
        Ok(bounded_body(output.body, range.len(), "GetObject"))
    }

    async fn head(&self, key: &ObjectKey) -> Result<ObjectMetadata, Error> {
        let output = self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            .send()
            .await
            .map_err(|error| s3_error("HeadObject", &error))?;
        let size = output
            .content_length()
            .ok_or_else(|| Error::Internal("HeadObject returned no content length".to_owned()))?;
        let size = u64::try_from(size).map_err(|_| {
            Error::Internal("HeadObject returned a negative content length".to_owned())
        })?;
        Ok(ObjectMetadata { size_bytes: size })
    }

    async fn delete(&self, key: &ObjectKey) -> Result<(), Error> {
        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(key.as_str())
            .send()
            .await
            .map_err(|error| s3_error("DeleteObject", &error))?;
        Ok(())
    }

    async fn create_multipart(&self, key: &ObjectKey) -> Result<MultipartUploadId, Error> {
        // The upload lives at the staging key; see the module documentation.
        let staging = staging_key(key)?;
        let output = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(staging.as_str())
            .send()
            .await
            .map_err(|error| s3_error("CreateMultipartUpload", &error))?;
        let upload_id = output.upload_id().ok_or_else(|| {
            Error::Internal("CreateMultipartUpload returned no upload identifier".to_owned())
        })?;
        MultipartUploadId::new(upload_id.to_owned())
    }

    async fn upload_part(
        &self,
        key: &ObjectKey,
        upload: &MultipartUploadId,
        part_number: u32,
        body: ByteStream,
        expected: ObjectExpectation,
    ) -> Result<PartRef, Error> {
        if part_number == 0 || part_number > MAX_PART_NUMBER {
            return Err(Error::InvalidRequest(format!(
                "part number must be between 1 and {MAX_PART_NUMBER}"
            )));
        }
        let declared = expected.size_bytes();
        self.ensure_within_limits(declared)?;
        // Parts belong to the staging-key upload, never to the destination; an
        // identifier created for another key is not found there.
        let staging = staging_key(key)?;
        let state = Arc::new(TapState::new(
            declared,
            self.limits.max_object_bytes(),
            expected.sha256(),
        ));
        let result = self
            .client
            .upload_part()
            .bucket(&self.bucket)
            .key(staging.as_str())
            .upload_id(upload.as_str())
            .part_number(part_number as i32)
            .content_length(declared as i64)
            .body(sdk_body(body, state.clone()))
            .send()
            .await;
        match result {
            Ok(output) => {
                let (size_bytes, sha256) = state.finish_acknowledged()?;
                let tag = output
                    .e_tag()
                    .ok_or_else(|| Error::Internal("UploadPart returned no part tag".to_owned()))?
                    .to_owned();
                Ok(PartRef {
                    part_number,
                    tag,
                    size_bytes,
                    sha256,
                })
            }
            Err(error) => Err(prefer_tap_failure(state.failure(), "UploadPart", &error)),
        }
    }

    async fn complete_multipart(
        &self,
        key: &ObjectKey,
        upload: &MultipartUploadId,
        parts: &[PartRef],
        expected: ObjectExpectation,
    ) -> Result<StoredObject, Error> {
        if parts.is_empty() {
            return Err(Error::InvalidRequest(
                "a multipart upload needs at least one part".to_owned(),
            ));
        }
        let mut previous = 0;
        for part in parts {
            if part.part_number == 0
                || part.part_number > MAX_PART_NUMBER
                || part.part_number <= previous
            {
                return Err(Error::InvalidRequest(
                    "part numbers must be ascending, distinct, and between 1 and 10,000".to_owned(),
                ));
            }
            previous = part.part_number;
        }
        let declared = expected.size_bytes();
        self.ensure_within_limits(declared)?;
        let supplied: u64 = parts.iter().try_fold(0u64, |total, part| {
            total.checked_add(part.size_bytes).ok_or_else(|| {
                Error::InvalidRequest("part sizes overflow the declared size".to_owned())
            })
        })?;
        if supplied != declared {
            return Err(Error::InvalidRequest(format!(
                "supplied parts hold {supplied} bytes but the declared size is {declared}"
            )));
        }
        let completed = CompletedMultipartUpload::builder()
            .set_parts(Some(
                parts
                    .iter()
                    .map(|part| {
                        CompletedPart::builder()
                            .part_number(part.part_number as i32)
                            .e_tag(&part.tag)
                            .build()
                    })
                    .collect(),
            ))
            .build();
        let staging = staging_key(key)?;
        self.client
            .complete_multipart_upload()
            .bucket(&self.bucket)
            .key(staging.as_str())
            .upload_id(upload.as_str())
            .multipart_upload(completed)
            .send()
            .await
            .map_err(|error| s3_error("CompleteMultipartUpload", &error))?;
        // Verify the assembled bytes under the staging key: the destination is
        // written only after they match, so a failed or interrupted completion
        // can never publish a readable object.
        let (sha256, e_tag) = match self.verify_staging(&staging, declared, expected).await {
            Ok(verified) => verified,
            Err(error) => {
                self.discard_staging(&staging).await;
                return Err(error);
            }
        };
        if let Err(error) = self.publish_staging(&staging, key, e_tag.as_deref()).await {
            // The verified staging object stays under `versions/` for the
            // cleanup pass; the destination still holds only its previous
            // content, never a partial write.
            self.discard_staging(&staging).await;
            return Err(error);
        }
        // Publication succeeded; a staging object that survives this best-effort
        // deletion is cleanup's problem, not a failure of this call.
        self.discard_staging(&staging).await;
        Ok(StoredObject {
            key: key.clone(),
            size_bytes: declared,
            sha256,
        })
    }

    async fn abort_multipart(
        &self,
        key: &ObjectKey,
        upload: &MultipartUploadId,
    ) -> Result<(), Error> {
        // Aborting an upload the service no longer knows about is a success for
        // cleanup, which retries without special cases.
        let Ok(staging) = staging_key(key) else {
            return Ok(());
        };
        match self.abort_at(&staging, upload).await {
            Err(Error::NotFound) => {}
            result => return result,
        }
        // An upload that is not this adapter's staging upload was created at the
        // destination key; abort it there so cleanup can still reclaim it.
        match self.abort_at(key, upload).await {
            Err(Error::NotFound) => Ok(()),
            result => result,
        }
    }

    async fn list(
        &self,
        prefix: &ObjectKeyPrefix,
        start_after: Option<&ObjectKey>,
        limit: u32,
    ) -> Result<ObjectListing, Error> {
        let limit = check_list_limit(limit)?;
        let mut request = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(prefix.as_str())
            .max_keys(limit as i32);
        if let Some(after) = start_after {
            request = request.start_after(after.as_str());
        }
        let output = request
            .send()
            .await
            .map_err(|error| s3_error("ListObjectsV2", &error))?;
        let mut objects = Vec::with_capacity(output.contents().len());
        for object in output.contents() {
            let text = object.key().ok_or_else(|| {
                Error::Internal("ListObjectsV2 returned an object without a key".to_owned())
            })?;
            let key = ObjectKey::parse(text).map_err(|_| {
                Error::Internal("storage contains an object key outside the key space".to_owned())
            })?;
            // The size is only used for cleanup accounting; the authoritative
            // length is the committed inventory in the metadata store.
            let size_bytes = u64::try_from(object.size().unwrap_or(0)).map_err(|_| {
                Error::Internal("ListObjectsV2 returned a negative object size".to_owned())
            })?;
            let created_at = match object.last_modified() {
                Some(modified) => timestamp_from(modified.secs())?,
                None => {
                    return Err(Error::Internal(
                        "ListObjectsV2 returned an object without a timestamp".to_owned(),
                    ));
                }
            };
            objects.push(ObjectSummary {
                key,
                size_bytes,
                created_at,
            });
        }
        let truncated = output.is_truncated().unwrap_or(false) || objects.len() > limit as usize;
        objects.truncate(limit as usize);
        Ok(ObjectListing { objects, truncated })
    }

    async fn list_multipart_uploads(
        &self,
        prefix: &ObjectKeyPrefix,
        start_after: Option<(&ObjectKey, &MultipartUploadId)>,
        limit: u32,
    ) -> Result<MultipartListing, Error> {
        let limit = check_list_limit(limit)?;
        let mut request = self
            .client
            .list_multipart_uploads()
            .bucket(&self.bucket)
            .prefix(prefix.as_str())
            .max_uploads(limit as i32);
        if let Some((key, upload)) = start_after {
            request = request
                .key_marker(key.as_str())
                .upload_id_marker(upload.as_str());
        }
        let output = request
            .send()
            .await
            .map_err(|error| s3_error("ListMultipartUploads", &error))?;
        if output.uploads().len() > limit as usize {
            return Err(Error::Internal(
                "ListMultipartUploads returned more uploads than requested".to_owned(),
            ));
        }
        let next_cursor = if output.is_truncated().unwrap_or(false) {
            let last = output
                .uploads()
                .last()
                .and_then(|upload| Some((upload.key()?, upload.upload_id()?)));
            Some(next_upload_cursor(
                output.next_key_marker(),
                output.next_upload_id_marker(),
                last,
            )?)
        } else {
            None
        };
        let mut uploads = Vec::with_capacity(output.uploads().len());
        for upload in output.uploads() {
            let text = upload.key().ok_or_else(|| {
                Error::Internal("ListMultipartUploads returned an upload without a key".to_owned())
            })?;
            let listed = ObjectKey::parse(text).map_err(|_| {
                Error::Internal("storage contains an upload key outside the key space".to_owned())
            })?;
            // The service lists this adapter's uploads under their staging key;
            // callers must see the destination key the upload would complete to.
            let key = listed_upload_key(&listed);
            if !prefix.contains(&key) {
                continue;
            }
            let upload_id = upload.upload_id().ok_or_else(|| {
                Error::Internal(
                    "ListMultipartUploads returned an upload without an identifier".to_owned(),
                )
            })?;
            let initiated = upload.initiated().ok_or_else(|| {
                Error::Internal(
                    "ListMultipartUploads returned an upload without a start time".to_owned(),
                )
            })?;
            uploads.push(MultipartUploadSummary {
                key,
                upload: MultipartUploadId::new(upload_id.to_owned())?,
                created_at: timestamp_from(initiated.secs())?,
            });
        }
        Ok(MultipartListing {
            uploads,
            next_cursor,
        })
    }
}

/// Wraps a request body so the SDK can consume it while the adapter records
/// bounds and digest.
///
/// The SDK requires the body type to be `Send + Sync`, and this crate's public
/// stream alias only promises `Send`, so the stream sits behind a mutex. A
/// stream is polled by exactly one task, and the critical section never awaits,
/// so the lock is never held across a suspension point.
struct SyncBody {
    inner: Mutex<TappedStream<ByteStream>>,
}

impl std::fmt::Debug for SyncBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncBody").finish_non_exhaustive()
    }
}

impl Stream for SyncBody {
    type Item = Result<Bytes, Error>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let mut guard = match self.get_mut().inner.lock() {
            Ok(guard) => guard,
            Err(_) => {
                return std::task::Poll::Ready(Some(Err(Error::Internal(
                    "storage request body was poisoned".to_owned(),
                ))));
            }
        };
        std::pin::Pin::new(&mut *guard).poll_next(cx)
    }
}

/// Builds the SDK request body for `body`, recording progress in `state`.
fn sdk_body(body: ByteStream, state: Arc<TapState>) -> SdkByteStream {
    let tapped = TappedStream::new(body, state);
    let sync = SyncBody {
        inner: Mutex::new(tapped),
    };
    let framed = sync.map_ok(http_body::Frame::data);
    SdkByteStream::from_body_1_x(StreamBody::new(framed))
}

/// Wraps a response body so it yields exactly `expected` bytes or fails.
///
/// The SDK's `ByteStream` exposes an inherent `next` rather than a
/// `futures_core::Stream` in every build, so the adapter drives it directly.
fn bounded_body(body: SdkByteStream, expected: u64, operation: &'static str) -> ByteStream {
    struct State {
        body: SdkByteStream,
        received: u64,
        finished: bool,
    }
    let state = State {
        body,
        received: 0,
        finished: false,
    };
    Box::pin(futures_util::stream::unfold(
        state,
        move |mut state| async move {
            if state.finished {
                return None;
            }
            match state.body.next().await {
                None => {
                    state.finished = true;
                    if state.received == expected {
                        None
                    } else {
                        Some((
                            Err(Error::Unavailable(format!(
                                "{operation} returned {} of {expected} bytes",
                                state.received
                            ))),
                            state,
                        ))
                    }
                }
                Some(Err(_)) => {
                    state.finished = true;
                    Some((
                        Err(Error::Unavailable(format!(
                            "storage response stream failed during {operation}"
                        ))),
                        state,
                    ))
                }
                Some(Ok(chunk)) => {
                    let arrived = state.received + chunk.len() as u64;
                    if arrived > expected {
                        state.finished = true;
                        return Some((
                            Err(Error::Internal(format!(
                                "{operation} returned more than the requested {expected} bytes"
                            ))),
                            state,
                        ));
                    }
                    state.received = arrived;
                    Some((Ok(chunk), state))
                }
            }
        },
    ))
}

fn prefer_tap_failure<E, R>(
    failure: Option<Error>,
    operation: &'static str,
    error: &SdkError<E, R>,
) -> Error
where
    E: ProvideErrorMetadata,
    R: std::fmt::Debug,
{
    failure.unwrap_or_else(|| s3_error(operation, error))
}

/// Maps an SDK failure onto the workspace error type.
///
/// The message names the operation and, for service errors, the storage service's
/// error code. It never echoes request bodies, credentials, or signed headers.
fn s3_error<E, R>(operation: &'static str, error: &SdkError<E, R>) -> Error
where
    E: ProvideErrorMetadata,
    R: std::fmt::Debug,
{
    if let Some(service) = error.as_service_error() {
        return match service.code() {
            Some("NoSuchKey" | "NoSuchBucket" | "NoSuchUpload" | "NotFound" | "404") => {
                Error::NotFound
            }
            // The caller validates ranges against the stored length before
            // asking, so this only appears when the object changed underneath.
            Some("InvalidRange") => Error::InvalidRequest(
                "storage rejected the byte range for the stored object".to_owned(),
            ),
            Some(code) => {
                Error::Unavailable(format!("storage service rejected {operation} with {code}"))
            }
            None => Error::Unavailable(format!("storage service rejected {operation}")),
        };
    }
    match error {
        SdkError::ConstructionFailure(_) => {
            Error::Internal(format!("{operation} request could not be constructed"))
        }
        SdkError::TimeoutError(_) | SdkError::DispatchFailure(_) | SdkError::ResponseError(_) => {
            Error::Unavailable(format!("storage service did not answer {operation}"))
        }
        _ => Error::Unavailable(format!("storage service did not answer {operation}")),
    }
}

fn required(lookup: &dyn Fn(&str) -> Option<String>, name: &'static str) -> Result<String, Error> {
    lookup(name).ok_or_else(|| config_error(&format!("{name} is required")))
}

fn validate_endpoint(value: &str) -> Result<String, Error> {
    let rest = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
        .ok_or_else(|| {
            config_error(&format!(
                "{} must be an absolute http:// or https:// URL",
                S3Config::ENDPOINT_ENV
            ))
        })?;
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty()
        || authority.contains('@')
        || value.ends_with('/')
        || value.contains('?')
        || value.contains('#')
        || value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(config_error(&format!(
            "{} must be an absolute URL with a host and no user information, path query, or \
             trailing slash",
            S3Config::ENDPOINT_ENV
        )));
    }
    Ok(value.to_owned())
}

fn validate_region(value: &str) -> Result<String, Error> {
    let valid = !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if !valid {
        return Err(config_error(&format!(
            "{} must be 1-64 characters of [a-z0-9-]",
            S3Config::REGION_ENV
        )));
    }
    Ok(value.to_owned())
}

fn validate_bucket(value: &str) -> Result<String, Error> {
    let bytes = value.as_bytes();
    let labelled = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let valid = (3..=63).contains(&bytes.len())
        && labelled(bytes[0])
        && labelled(bytes[bytes.len() - 1])
        && !value.contains("..")
        && bytes
            .iter()
            .all(|byte| labelled(*byte) || matches!(byte, b'-' | b'.'));
    if !valid {
        return Err(config_error(&format!(
            "{} must be a 3-63 character DNS-style bucket name of [a-z0-9.-]",
            S3Config::BUCKET_ENV
        )));
    }
    Ok(value.to_owned())
}

fn validate_secret(name: &'static str, value: &str, max_bytes: usize) -> Result<(), Error> {
    let valid = !value.is_empty()
        && value.len() <= max_bytes
        && value.trim() == value
        && !value.chars().any(char::is_control);
    if !valid {
        return Err(config_error(&format!(
            "{name} must be 1-{max_bytes} characters without control characters or surrounding \
             whitespace"
        )));
    }
    Ok(())
}

fn check_list_limit(limit: u32) -> Result<u32, Error> {
    if limit == 0 || limit > MAX_LIST_LIMIT {
        return Err(Error::InvalidRequest(format!(
            "list limit must be between 1 and {MAX_LIST_LIMIT}"
        )));
    }
    Ok(limit)
}

fn timestamp_from(seconds: i64) -> Result<Timestamp, Error> {
    Timestamp::from_unix_seconds(seconds)
        .map_err(|_| Error::Internal("storage reported a timestamp before the epoch".to_owned()))
}

fn config_error(message: &str) -> Error {
    Error::Unavailable(format!("invalid storage configuration: {message}"))
}

/// The cursor that continues a truncated `ListMultipartUploads` page.
///
/// S3 and R2 return both markers. Garage omits `NextUploadIdMarker` when the
/// page ends on the last upload of its key, and names that key in
/// `NextKeyMarker`. The identifier of that last upload then marks the same
/// position: no upload of the key follows it. Any other page without an upload
/// marker has no position this adapter can prove, so it is refused.
fn next_upload_cursor(
    key_marker: Option<&str>,
    upload_marker: Option<&str>,
    last: Option<(&str, &str)>,
) -> Result<(ObjectKey, MultipartUploadId), Error> {
    let key = key_marker.ok_or_else(|| {
        Error::Internal(
            "ListMultipartUploads returned a truncated page without a key marker".to_owned(),
        )
    })?;
    let upload = match (upload_marker, last) {
        (Some(upload), _) => upload,
        (None, Some((last_key, last_upload))) if last_key == key => last_upload,
        (None, _) => {
            return Err(Error::Internal(
                "ListMultipartUploads returned a truncated page without an upload marker"
                    .to_owned(),
            ));
        }
    };
    let key = ObjectKey::parse(key).map_err(|_| {
        Error::Internal("storage contains an upload marker outside the key space".to_owned())
    })?;
    Ok((key, MultipartUploadId::new(upload.to_owned())?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt as _;

    fn credentials() -> S3Credentials {
        S3Credentials::new("GK0123456789", "secret-value", None).unwrap()
    }

    #[test]
    fn rejects_endpoints_that_are_not_explicit_absolute_urls() {
        for endpoint in [
            "",
            "127.0.0.1:3900",
            "/var/run/garage.sock",
            "garage.internal:3900",
            "ftp://garage.internal",
            "file:///etc/passwd",
            "https:///bucket",
            "https://user:password@garage.internal",
            "https://garage.internal/",
            "https://garage.internal?X=1",
            "https://garage.internal#frag",
            "https://garage internal",
        ] {
            let error = S3Config::new(endpoint, "garage", "artifact-storage", credentials())
                .expect_err("accepted an unusable endpoint");
            assert_eq!(error.code(), etalink_core::ErrorCode::Unavailable);
            assert!(
                !error.to_string().contains("secret-value"),
                "configuration error leaked credential material"
            );
        }
    }

    #[test]
    fn rejects_malformed_regions_and_buckets() {
        for region in ["", "GARAGE", "eu west 1", "eu_west_1", &"a".repeat(65)] {
            assert!(
                S3Config::new(
                    "http://127.0.0.1:3900",
                    region,
                    "artifact-storage",
                    credentials()
                )
                .is_err(),
                "accepted region {region:?}"
            );
        }
        for bucket in [
            "",
            "ab",
            "Bucket",
            "-bucket",
            "bucket-",
            ".bucket",
            "bucket.",
            "bucket..name",
            "bucket_name",
            &"b".repeat(64),
        ] {
            assert!(
                S3Config::new("http://127.0.0.1:3900", "garage", bucket, credentials()).is_err(),
                "accepted bucket {bucket:?}"
            );
        }
    }

    #[test]
    fn rejects_unusable_credentials() {
        assert!(S3Credentials::new("", "secret", None).is_err());
        assert!(S3Credentials::new("key", "", None).is_err());
        assert!(S3Credentials::new("key", " secret", None).is_err());
        assert!(S3Credentials::new("key", "secret\n", None).is_err());
        assert!(S3Credentials::new("key", "s".repeat(257), None).is_err());
        assert!(S3Credentials::new("key", "secret", Some(String::new())).is_err());
        assert!(S3Credentials::new("key", "secret", Some("token".to_owned())).is_ok());
    }

    #[test]
    fn multipart_staging_keys_stay_inside_the_prefix_and_round_trip() {
        let key = ObjectKey::parse(
            "versions/ver_00000000000000000000000000000001/fl_00000000000000000000000000000001",
        )
        .expect("key");
        let staging = staging_key(&key).expect("staging key");
        assert_eq!(
            staging.as_str(),
            "versions/ver_00000000000000000000000000000001/\
             fl_00000000000000000000000000000001/_staging"
        );
        assert!(ObjectKeyPrefix::versions().contains(&staging));
        // Callers must keep seeing the destination key, never the staging key.
        assert_eq!(listed_upload_key(&staging), key);
        assert_eq!(listed_upload_key(&key), key);
        // A key with no room for the suffix is refused rather than truncated.
        let long = ObjectKey::parse(&format!(
            "versions/{}",
            "a".repeat(ObjectKey::MAX_BYTES - "versions/".len())
        ))
        .expect("maximal key");
        assert!(staging_key(&long).is_err());
    }

    #[test]
    fn debug_never_prints_credential_material() {
        let credentials = S3Credentials::new(
            "GK-secret-key",
            "top-secret-value",
            Some("session-token-value".to_owned()),
        )
        .unwrap();
        let rendered = format!("{credentials:?}");
        assert!(!rendered.contains("GK-secret-key"));
        assert!(!rendered.contains("top-secret-value"));
        assert!(!rendered.contains("session-token-value"));
        let config = S3Config::new(
            "http://127.0.0.1:3900",
            "garage",
            "artifact-storage",
            credentials,
        )
        .unwrap();
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("top-secret-value"));
    }

    /// Reads a crate stream fully; these bodies are tiny test values.
    async fn read_all(mut stream: ByteStream) -> Result<Bytes, Error> {
        let mut collected = Vec::new();
        while let Some(item) = stream.next().await {
            collected.extend_from_slice(&item?);
        }
        Ok(Bytes::from(collected))
    }

    #[tokio::test]
    async fn request_bodies_stream_through_the_sdk_body_adapter() {
        // The SDK consumes the request body on its own runtime task. This drives
        // the same wrapper the adapter installs, without any endpoint.
        let data = Bytes::from_static(b"hello world");
        let state = Arc::new(TapState::new(11, 1024, None));
        let body = sdk_body(
            Box::pin(futures_util::stream::once({
                let data = data.clone();
                async move { Ok(data) }
            })),
            state.clone(),
        );
        let mut body = body;
        let mut collected = Vec::new();
        while let Some(chunk) = body.next().await {
            collected.extend_from_slice(&chunk.expect("body chunk"));
        }
        assert_eq!(Bytes::from(collected), data);
        let (size_bytes, sha256) = state.finish().expect("completed transfer");
        assert_eq!(size_bytes, 11);
        assert_eq!(
            sha256.to_string(),
            "sha256:b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }

    #[tokio::test]
    async fn request_bodies_stop_at_the_declared_bound() {
        let state = Arc::new(TapState::new(4, 1024, None));
        let body = sdk_body(
            Box::pin(futures_util::stream::once(async {
                Ok(Bytes::from_static(b"abcdef"))
            })),
            state.clone(),
        );
        let mut body = body;
        let mut aborted = false;
        while let Some(chunk) = body.next().await {
            if chunk.is_err() {
                aborted = true;
                break;
            }
        }
        // The SDK only sees a stream failure; the adapter recovers the typed
        // cause from the shared tap state, which is why it checks it first.
        assert!(aborted, "over-limit request body was not aborted");
        assert_eq!(
            state.failure().map(|error| error.code()),
            Some(etalink_core::ErrorCode::LimitExceeded)
        );
        assert!(state.finish().is_err());
    }

    /// Drives `sdk_body` over `chunks` the way the SDK does and returns the
    /// last stream item, so a short or corrupt body is seen as the error the
    /// SDK would see.
    async fn drain(chunks: Vec<&'static [u8]>, state: &Arc<TapState>) -> Option<Result<(), ()>> {
        let source = futures_util::stream::iter(
            chunks
                .into_iter()
                .map(|chunk| Ok::<Bytes, Error>(Bytes::from_static(chunk)))
                .collect::<Vec<_>>(),
        );
        let mut body = sdk_body(Box::pin(source), state.clone());
        let mut last = None;
        while let Some(item) = body.next().await {
            last = Some(item.map(|_| ()).map_err(|_| ()));
            if matches!(last, Some(Err(()))) {
                break;
            }
        }
        last
    }

    #[tokio::test]
    async fn a_request_body_that_ends_short_is_a_failed_transfer() {
        let state = Arc::new(TapState::new(11, 1024, None));
        let last = drain(vec![b"hello"], &state).await;
        assert_eq!(last, Some(Err(())), "a short body ended without an error");
        assert_eq!(
            state.failure().map(|error| error.code()),
            Some(etalink_core::ErrorCode::InvalidRequest)
        );
        assert!(state.finish().is_err(), "a short transfer completed");

        // A service that acknowledges without reading to the end is checked too.
        let state = Arc::new(TapState::new(11, 1024, None));
        state.record(b"hello").unwrap();
        let error = state.finish_acknowledged().unwrap_err();
        assert_eq!(error.code(), etalink_core::ErrorCode::InvalidRequest);
    }

    #[tokio::test]
    async fn a_request_body_with_the_wrong_digest_is_a_failed_transfer() {
        let expected = Sha256Digest::parse(
            "sha256:b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9",
        )
        .unwrap();

        // Right length, wrong bytes.
        let state = Arc::new(TapState::new(11, 1024, Some(expected)));
        let last = drain(vec![b"HELLO WORLD"], &state).await;
        assert_eq!(last, Some(Err(())), "a corrupt body ended without an error");
        assert_eq!(
            state.failure().map(|error| error.code()),
            Some(etalink_core::ErrorCode::InvalidRequest)
        );
        assert!(state.finish().is_err(), "a corrupt transfer completed");
        let state = Arc::new(TapState::new(11, 1024, Some(expected)));
        state.record(b"HELLO WORLD").unwrap();
        assert!(state.finish_acknowledged().is_err());

        // The matching bytes pass, across chunks.
        let state = Arc::new(TapState::new(11, 1024, Some(expected)));
        let last = drain(vec![b"hello ", b"world"], &state).await;
        assert_eq!(last, Some(Ok(())));
        assert_eq!(state.finish().unwrap().0, 11);
        let state = Arc::new(TapState::new(11, 1024, Some(expected)));
        state.record(b"hello world").unwrap();
        assert_eq!(state.finish_acknowledged().unwrap().0, 11);
    }

    #[tokio::test]
    async fn response_bodies_are_exactly_bounded() {
        let exact = read_all(bounded_body(
            SdkByteStream::from_static(b"abcdef"),
            6,
            "GetObject",
        ))
        .await
        .expect("exact body");
        assert_eq!(exact, Bytes::from_static(b"abcdef"));

        let short = read_all(bounded_body(
            SdkByteStream::from_static(b"abc"),
            6,
            "GetObject",
        ))
        .await
        .expect_err("short body accepted");
        assert_eq!(short.code(), etalink_core::ErrorCode::Unavailable);

        let long = read_all(bounded_body(
            SdkByteStream::from_static(b"abcdef"),
            3,
            "GetObject",
        ))
        .await
        .expect_err("long body accepted");
        assert_eq!(long.code(), etalink_core::ErrorCode::Internal);
    }

    #[test]
    fn undispatchable_requests_are_reported_as_internal_failures() {
        let error: SdkError<
            aws_sdk_s3::operation::get_object::GetObjectError,
            aws_sdk_s3::config::http::HttpResponse,
        > = SdkError::construction_failure("unusable request");
        assert_eq!(
            s3_error("GetObject", &error).code(),
            etalink_core::ErrorCode::Internal
        );
    }

    const STAGING: &str = "versions/ver_00000000000000000000000000000001/\
                           fl_00000000000000000000000000000001/_staging";
    const OTHER: &str = "versions/ver_00000000000000000000000000000001/\
                         fl_00000000000000000000000000000002/_staging";

    #[test]
    fn a_truncated_page_with_both_markers_continues_from_them() {
        let (key, upload) =
            next_upload_cursor(Some(STAGING), Some("marker"), Some((OTHER, "last"))).unwrap();
        assert_eq!(key.as_str(), STAGING);
        assert_eq!(upload.as_str(), "marker");
    }

    #[test]
    fn a_page_that_ends_a_key_without_an_upload_marker_continues_after_its_last_upload() {
        // Garage: the page ends on the last upload of `NextKeyMarker`.
        let (key, upload) =
            next_upload_cursor(Some(STAGING), None, Some((STAGING, "last"))).unwrap();
        assert_eq!(key.as_str(), STAGING);
        assert_eq!(upload.as_str(), "last");
    }

    #[test]
    fn a_truncated_page_with_no_provable_position_is_refused() {
        for (key_marker, upload_marker, last) in [
            // No key marker at all.
            (None, Some("marker"), Some((STAGING, "last"))),
            (None, None, Some((STAGING, "last"))),
            // The key marker names a key the page did not end on.
            (Some(STAGING), None, Some((OTHER, "last"))),
            // An empty page.
            (Some(STAGING), None, None),
        ] {
            let error = next_upload_cursor(key_marker, upload_marker, last)
                .expect_err("accepted a page without a position");
            assert_eq!(error.code(), etalink_core::ErrorCode::Internal);
        }
        // A marker outside the key space is refused, not passed on.
        assert!(next_upload_cursor(Some("../etc"), Some("marker"), None).is_err());
    }
}
