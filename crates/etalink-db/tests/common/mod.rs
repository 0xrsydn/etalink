//! Shared fixtures for the `etalink-db` integration tests.
//!
//! Every test runs against a real SQLite file in a temporary directory with WAL
//! enabled, so the code under test is the same code the service runs. The clock
//! is fixed and advanceable: expiry is exercised by moving time, never by
//! sleeping.

#![allow(dead_code, reason = "each test file uses a subset of these helpers")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use etalink_core::{
    ArtifactKind, ArtifactManifest, CredentialId, CredentialSecret, DeclaredFile, Error, Limits,
    MediaType, Namespace, Principal, Scope, Sha256Digest, Timestamp, UploadId, UploadReservation,
};
use etalink_db::{Clock, MetadataStore, SqliteMetadataStore};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use tempfile::TempDir;

/// Base time for every test: 2027-01-15T08:00:00Z.
pub const NOW: i64 = 1_800_000_000;

/// A clock the test moves explicitly.
#[derive(Debug)]
pub struct FixedClock {
    seconds: AtomicI64,
}

impl FixedClock {
    /// Starts the clock at [`NOW`].
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            seconds: AtomicI64::new(NOW),
        })
    }

    /// Sets the clock.
    pub fn set(&self, seconds: i64) {
        self.seconds.store(seconds, Ordering::SeqCst);
    }

    /// Moves the clock forward.
    pub fn advance(&self, seconds: i64) {
        self.seconds.fetch_add(seconds, Ordering::SeqCst);
    }

    /// The current reading.
    pub fn seconds(&self) -> i64 {
        self.seconds.load(Ordering::SeqCst)
    }
}

impl Clock for FixedClock {
    fn now(&self) -> Result<Timestamp, Error> {
        Ok(timestamp(self.seconds()))
    }
}

/// A store with its temporary directory and clock.
pub struct TestStore {
    pub store: SqliteMetadataStore,
    pub clock: Arc<FixedClock>,
    directory: TempDir,
}

impl TestStore {
    /// Opens a store with conservative default limits.
    pub async fn new() -> Self {
        Self::with_limits(Limits::conservative_defaults()).await
    }

    /// Opens a store with explicit limits.
    pub async fn with_limits(limits: Limits) -> Self {
        let directory = tempfile::tempdir().expect("temporary directory");
        let clock = FixedClock::new();
        let store = SqliteMetadataStore::open_with_clock(
            directory.path().join("metadata.sqlite"),
            limits,
            clock.clone(),
        )
        .await
        .expect("store opens");
        Self {
            store,
            clock,
            directory,
        }
    }

    /// The database file.
    pub fn path(&self) -> PathBuf {
        self.directory.path().join("metadata.sqlite")
    }

    /// The temporary directory, for tests that inspect WAL files.
    pub fn directory(&self) -> &Path {
        self.directory.path()
    }

    /// A second store over the same database file.
    ///
    /// Used where a race must be real: two pools, two SQLite connections.
    pub async fn second_handle(&self) -> SqliteMetadataStore {
        SqliteMetadataStore::open_with_clock(self.path(), self.store.limits(), self.clock.clone())
            .await
            .expect("second store opens")
    }

    /// A timestamp at the fixed clock's current reading.
    pub fn now(&self) -> Timestamp {
        timestamp(self.clock.seconds())
    }

    /// Registers a credential and returns its identifier and secret.
    pub async fn seed(
        &self,
        label: &str,
        scopes: &[Scope],
        expires_at: Option<Timestamp>,
    ) -> (CredentialId, CredentialSecret) {
        self.seed_quota(label, scopes, expires_at, None).await
    }

    /// Registers a credential with an explicit cumulative byte quota.
    pub async fn seed_quota(
        &self,
        label: &str,
        scopes: &[Scope],
        expires_at: Option<Timestamp>,
        max_total_bytes: Option<u64>,
    ) -> (CredentialId, CredentialSecret) {
        let secret = etalink_db::generate_credential_secret().expect("secret");
        let credential_id = self
            .store
            .insert_credential(
                &namespace(label),
                scopes,
                expires_at,
                max_total_bytes,
                &secret,
            )
            .await
            .expect("credential is registered");
        (credential_id, secret)
    }

    /// Registers a credential and authenticates it.
    pub async fn seed_principal(&self, label: &str, scopes: &[Scope]) -> Principal {
        let (_, secret) = self.seed(label, scopes, None).await;
        self.store
            .authenticate(&secret)
            .await
            .expect("authenticates")
    }

    /// Registers a credential with a byte quota and authenticates it.
    pub async fn seed_quota_principal(
        &self,
        label: &str,
        scopes: &[Scope],
        max_total_bytes: u64,
    ) -> Principal {
        let (_, secret) = self
            .seed_quota(label, scopes, None, Some(max_total_bytes))
            .await;
        self.store
            .authenticate(&secret)
            .await
            .expect("authenticates")
    }

    /// Registers `scopes` for `namespace` and returns the secret only.
    pub async fn seed_secret(&self, label: &str, scopes: &[Scope]) -> CredentialSecret {
        self.seed(label, scopes, None).await.1
    }
}

/// An open read-only pool for assertions about stored rows.
pub async fn raw_pool(path: &Path) -> SqlitePool {
    let options = SqliteConnectOptions::new().filename(path).read_only(true);
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("read-only pool")
}

/// An open read/write pool for schema introspection, fault injection, and
/// negative inserts that the store's own API refuses.
pub async fn write_pool(path: &Path) -> SqlitePool {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .busy_timeout(Duration::from_secs(5));
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("read/write pool")
}

/// Limits small enough to exercise every bound without large fixtures.
///
/// Satisfies `Limits::validate`: every value is positive, at or below the
/// absolute ceiling, and the relational constraints hold.
pub fn small_limits() -> Limits {
    Limits {
        max_upload_bytes: 1_000,
        max_file_bytes: 600,
        max_files: 2,
        max_path_bytes: 64,
        max_manifest_bytes: 512,
        max_title_chars: 32,
        max_entrypoint_bytes: 32,
        upload_expiry_seconds: 60,
        max_upload_duration_seconds: 60,
        max_concurrent_uploads_per_credential: 2,
        max_range_bytes: 512,
        max_publication_expiry_seconds: 3_600,
        request_head_timeout_seconds: 30,
        transfer_idle_timeout_seconds: 60,
    }
}

/// A timestamp from Unix seconds.
pub fn timestamp(seconds: i64) -> Timestamp {
    Timestamp::from_unix_seconds(seconds).expect("valid timestamp")
}

/// A namespace from a label.
pub fn namespace(label: &str) -> Namespace {
    Namespace::parse(label).expect("valid namespace")
}

/// An upload identifier from its hexadecimal suffix.
pub fn upload_id(suffix: &str) -> UploadId {
    UploadId::parse(&format!("upl_{suffix:0>32}")).expect("valid upload identifier")
}

/// A declared file.
pub fn declared(path: &str, size_bytes: u64) -> DeclaredFile {
    DeclaredFile {
        path: path.to_owned(),
        size_bytes,
    }
}

/// A reservation request for the given declared files with an explicit kind and
/// entrypoint.
pub fn kind_request(
    kind: ArtifactKind,
    entrypoint: Option<&str>,
    files: Vec<DeclaredFile>,
) -> etalink_core::CreateUploadRequest {
    etalink_core::CreateUploadRequest {
        artifact_id: None,
        manifest: ArtifactManifest {
            schema_version: 1,
            title: "Physics demo".to_owned(),
            kind,
            entrypoint: entrypoint.map(str::to_owned),
            description: None,
            preview_image: None,
            presentation_profile: None,
        },
        files,
    }
}

/// A reservation request for the given declared files, as a `web` bundle whose
/// entrypoint is `index.html`.
pub fn request(files: Vec<DeclaredFile>) -> etalink_core::CreateUploadRequest {
    kind_request(ArtifactKind::Web, Some("index.html"), files)
}

/// A reservation request for the given declared files, as a `file` bundle with
/// no entrypoint.
pub fn file_request(files: Vec<DeclaredFile>) -> etalink_core::CreateUploadRequest {
    kind_request(ArtifactKind::File, None, files)
}

/// The media type a test fixture expects the streaming server to have approved
/// for `path`.
///
/// This is test data, not a production mapping: the store itself never derives a
/// media type from a path, and every `record_stored_file` call states the type
/// explicitly. Web fixtures use `index.html` and `app.js`; `file` fixtures use
/// `.bin` paths, which the server approves as `application/octet-stream`.
pub fn fixture_media_type(path: &str) -> MediaType {
    let text = match path {
        "index.html" => "text/html",
        "app.js" | "assets/app.js" => "text/javascript",
        _ => "application/octet-stream",
    };
    MediaType::parse(text).expect("fixture media type is valid")
}

/// A digest derived from one byte, so tests can tell files apart.
pub fn digest(byte: u8) -> Sha256Digest {
    Sha256Digest::from_bytes([byte; 32])
}

/// Reserves an upload from an explicit request.
pub async fn reserve_request(
    store: &SqliteMetadataStore,
    principal: &Principal,
    idempotency_key: &str,
    request: &etalink_core::CreateUploadRequest,
    now: Timestamp,
) -> Result<UploadReservation, Error> {
    store
        .begin_upload(etalink_db::BeginUpload {
            principal,
            idempotency_key: &etalink_core::IdempotencyKey::parse(idempotency_key).expect("key"),
            request,
            now,
        })
        .await
}

/// Reserves an upload with the given files, as a `web` bundle.
pub async fn reserve(
    store: &SqliteMetadataStore,
    principal: &Principal,
    idempotency_key: &str,
    files: Vec<DeclaredFile>,
    now: Timestamp,
) -> Result<UploadReservation, Error> {
    reserve_request(store, principal, idempotency_key, &request(files), now).await
}

/// Reserves an upload with the given files, as a `file` bundle.
pub async fn reserve_file(
    store: &SqliteMetadataStore,
    principal: &Principal,
    idempotency_key: &str,
    files: Vec<DeclaredFile>,
    now: Timestamp,
) -> Result<UploadReservation, Error> {
    reserve_request(store, principal, idempotency_key, &file_request(files), now).await
}

/// Records every declared file at its declared length, with its fixture media
/// type.
pub async fn store_all_files(
    store: &SqliteMetadataStore,
    principal: &Principal,
    reservation: &UploadReservation,
    now: Timestamp,
) -> Result<(), Error> {
    for (index, file) in reservation.files.iter().enumerate() {
        store
            .record_stored_file(
                principal,
                &reservation.upload_id,
                &file.file_id,
                file.size_bytes,
                digest(u8::try_from(index).expect("small index")),
                &fixture_media_type(&file.path),
                now,
            )
            .await?;
    }
    Ok(())
}

/// Reserves, records every file, and finalizes, for a `file` bundle.
pub async fn publish_file(
    store: &SqliteMetadataStore,
    principal: &Principal,
    idempotency_key: &str,
    files: Vec<DeclaredFile>,
    now: Timestamp,
) -> Result<etalink_core::FinalizeResponse, Error> {
    let reservation = reserve_file(store, principal, idempotency_key, files, now).await?;
    store_all_files(store, principal, &reservation, now).await?;
    store
        .finalize_upload(principal, &reservation.upload_id, now)
        .await
}

/// Reserves, records every file, and finalizes.
pub async fn publish(
    store: &SqliteMetadataStore,
    principal: &Principal,
    idempotency_key: &str,
    files: Vec<DeclaredFile>,
    now: Timestamp,
) -> Result<etalink_core::FinalizeResponse, Error> {
    let reservation = reserve(store, principal, idempotency_key, files, now).await?;
    store_all_files(store, principal, &reservation, now).await?;
    store
        .finalize_upload(principal, &reservation.upload_id, now)
        .await
}
