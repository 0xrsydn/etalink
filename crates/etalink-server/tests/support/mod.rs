//! Shared harness for the private-API tests.
//!
//! Every test runs against the real adapters: a SQLite metadata store in a
//! disposable directory and the filesystem object store. Nothing is mocked, so a
//! test that passes here passes through the same authorization, reservation,
//! idempotency, and storage code the binary uses.
//!
//! The metadata store's clock is a [`ManualClock`], so credential expiry and
//! reservation expiry are exercised by moving time instead of by sleeping. The
//! server itself reads the system clock for the timestamps it passes in, which is
//! the same relationship the binary has: the store decides expiry.
//!
//! `#![allow(dead_code)]` is deliberate: each test binary compiles this module
//! separately and uses a different subset of it.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, Method, Request, StatusCode, header};
use bytes::Bytes;
use http_body_util::BodyExt;
use tempfile::TempDir;
use tower::ServiceExt;

use etalink_core::{CredentialId, Error, Limits, Namespace, PresentationProfile, Scope, Timestamp};
use etalink_db::{Clock, MetadataStore, SqliteMetadataStore, generate_credential_secret};
use etalink_server::card::CardStyle;
use etalink_server::{AppState, Authority, SiteBase, ViewCountConfig, app, public_app};
use etalink_store::{FilesystemObjectStore, ObjectStore, StoreLimits};

/// Public origin every test server is configured with.
pub const PUBLIC_BASE: &str = "https://share.example.com";

/// The site base of a server started with [`TestServer::with_site_base`].
pub const SITE_BASE: &str = "https://example.page";

/// The authority the private router under test answers to. Requests without a
/// `Host` header get this one (see [`TestServer::send_raw`]).
pub const PRIVATE_AUTHORITY: &str = "127.0.0.1:8787";

/// `sha256` of [`HELLO`], so tests can assert the digest the server committed
/// without re-implementing the hash.
pub const HELLO_SHA256: &str =
    "sha256:b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9";

/// Payload of the single-file fixtures.
pub const HELLO: &[u8] = b"hello world";

/// A minimal HTML document: content inspection recognizes `text/html`.
pub const INDEX_HTML: &[u8] =
    b"<!doctype html>\n<html><head><title>fixture</title></head><body></body></html>\n";

/// `sha256` of [`INDEX_HTML`].
pub const INDEX_HTML_SHA256: &str =
    "sha256:0efc43c0b3bba8c378cc711364fb15a9ed4679f60be8c438abfa06e35b532fe9";

/// A JSON asset: content inspection recognizes `application/json`.
pub const DATA_JSON: &[u8] = b"{\"answer\":42}";

/// `sha256` of [`DATA_JSON`].
pub const DATA_JSON_SHA256: &str =
    "sha256:ecf59a2696ca44a417e20e2a7eabb1b26e82c779f8546bea354a2cc80e8e1eed";

/// The start of a PNG file: enough for content inspection to recognize
/// `image/png`, and not a decodable image beyond that.
pub const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR";

/// `sha256` of [`PNG`].
pub const PNG_SHA256: &str =
    "sha256:02a3e298f1533f62558c58e4c70edcab9af5a50d62d925fd5390942020fb0fb8";

/// The smallest WebAssembly module: the magic, version 1, and no sections. A
/// browser compiles and instantiates it.
pub const WASM: &[u8] = b"\x00asm\x01\x00\x00\x00";

/// Well-formed identifiers used by negative tests. The server never has a
/// resource under them, so they exercise the "unknown identifier" path.
pub const UNKNOWN_ARTIFACT: &str = "art_00000000000000000000000000000001";
pub const UNKNOWN_VERSION: &str = "ver_00000000000000000000000000000002";
pub const UNKNOWN_UPLOAD: &str = "upl_00000000000000000000000000000003";
pub const UNKNOWN_FILE: &str = "fl_00000000000000000000000000000004";
pub const UNKNOWN_SHARE: &str = "shr_00000000000000000000000000000005";

/// A clock the test moves by hand.
#[derive(Debug)]
pub struct ManualClock {
    seconds: AtomicI64,
}

impl ManualClock {
    /// A clock reading `seconds` since the Unix epoch.
    pub fn at(seconds: i64) -> Arc<Self> {
        Arc::new(Self {
            seconds: AtomicI64::new(seconds),
        })
    }

    /// The current reading.
    pub fn now(&self) -> i64 {
        self.seconds.load(Ordering::SeqCst)
    }

    /// Moves the clock forward.
    pub fn advance(&self, seconds: i64) {
        self.seconds.fetch_add(seconds, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Result<Timestamp, Error> {
        Timestamp::from_unix_seconds(self.now())
    }
}

/// Disposable directory holding one test's database and storage root.
pub struct Layout {
    dir: TempDir,
}

impl Layout {
    /// Creates a fresh disposable layout.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            dir: TempDir::new().expect("a disposable directory"),
        })
    }

    /// Path of the metadata database.
    pub fn metadata_path(&self) -> PathBuf {
        self.dir.path().join("metadata.sqlite")
    }

    /// Path of the object storage root.
    pub fn storage_root(&self) -> PathBuf {
        self.dir.path().join("storage")
    }

    /// Root of the disposable directory.
    pub fn root(&self) -> &Path {
        self.dir.path()
    }
}

/// A registered credential and the secret handed to the client.
#[derive(Clone)]
pub struct TestCredential {
    /// Credential identifier.
    pub id: CredentialId,
    /// Namespace the credential acts in.
    pub namespace: Namespace,
    /// Scopes the credential was registered with.
    pub scopes: Vec<Scope>,
    /// Plaintext secret, as an operator would hand it to a client.
    pub secret: String,
}

impl TestCredential {
    /// The `Authorization` header value for this credential.
    pub fn authorization(&self) -> String {
        format!("Bearer {}", self.secret)
    }

    /// True when this credential holds `scope`.
    pub fn has_scope(&self, scope: Scope) -> bool {
        self.scopes.contains(&scope)
    }
}

/// One captured response.
pub struct TestResponse {
    /// Status code.
    pub status: StatusCode,
    /// Response headers.
    pub headers: HeaderMap,
    /// Response body.
    pub body: Bytes,
}

impl TestResponse {
    /// The body decoded as JSON. Panics when the body is not JSON, which is
    /// itself a contract violation.
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|error| {
            panic!(
                "response body is not JSON ({error}): {}",
                String::from_utf8_lossy(&self.body)
            )
        })
    }

    /// The stable error code of an error envelope.
    pub fn error_code(&self) -> String {
        self.json()["error"]["code"]
            .as_str()
            .unwrap_or_else(|| panic!("response carries no error code: {}", self.json()))
            .to_owned()
    }

    /// The error envelope's message.
    pub fn error_message(&self) -> String {
        self.json()["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// One header value, when present.
    pub fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    }

    /// One header value that must be present.
    pub fn required_header(&self, name: &str) -> String {
        self.header(name)
            .unwrap_or_else(|| panic!("response has no {name} header"))
    }

    /// The body as text.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// A server under test, its disposable layout, and its adapters.
pub struct TestServer {
    layout: Arc<Layout>,
    /// Limits this instance was built with.
    pub limits: Limits,
    /// The metadata store's hand-moved clock.
    pub clock: Arc<ManualClock>,
    /// The real SQLite metadata store, for out-of-band provisioning.
    pub metadata: Arc<SqliteMetadataStore>,
    /// Counter behind the idempotency key of [`TestServer::publish`], so a test
    /// that publishes more than once does not reuse one key for two requests.
    publish_keys: AtomicU64,
    /// The router under test.
    pub router: Router,
    /// The public read-only router over the same state.
    pub public_router: Router,
    /// The shared state, for flushing view counts.
    pub state: AppState,
}

impl TestServer {
    /// Starts a server with the conservative default limits and the filesystem
    /// object store.
    pub async fn start() -> Self {
        Self::with_limits(Limits::conservative_defaults()).await
    }

    /// Starts a server with explicit limits.
    pub async fn with_limits(limits: Limits) -> Self {
        let layout = Layout::new();
        let objects = FilesystemObjectStore::new(
            layout.storage_root(),
            StoreLimits::from_limits(&limits).expect("valid storage limits"),
        )
        .expect("a filesystem object store");
        Self::with_store(layout, limits, Arc::new(objects)).await
    }

    /// Starts a server with link previews on, drawn in `style`.
    pub async fn with_link_preview(style: CardStyle) -> Self {
        let limits = Limits::conservative_defaults();
        let layout = Layout::new();
        let objects = FilesystemObjectStore::new(
            layout.storage_root(),
            StoreLimits::from_limits(&limits).expect("valid storage limits"),
        )
        .expect("a filesystem object store");
        Self::build_server(
            layout,
            limits,
            Arc::new(objects),
            Some(PUBLIC_BASE),
            Some(style),
            &[],
        )
        .await
    }

    /// Starts a server with a public listener, optional link previews, and the
    /// given Presentation Profiles enabled, over `layout` (a fresh one when
    /// `None`). Opening an existing layout reuses its database and objects, as
    /// a restart with another configuration would.
    pub async fn with_profiles(
        layout: Option<Arc<Layout>>,
        limits: Limits,
        link_preview: Option<CardStyle>,
        profiles: &[PresentationProfile],
    ) -> Self {
        let layout = layout.unwrap_or_else(Layout::new);
        let objects = FilesystemObjectStore::new(
            layout.storage_root(),
            StoreLimits::from_limits(&limits).expect("valid storage limits"),
        )
        .expect("a filesystem object store");
        Self::build_server(
            layout,
            limits,
            Arc::new(objects),
            Some(PUBLIC_BASE),
            link_preview,
            profiles,
        )
        .await
    }

    /// Starts a server that counts views, over `layout` (a fresh one when
    /// `None`).
    pub async fn with_view_counts(layout: Option<Arc<Layout>>, config: ViewCountConfig) -> Self {
        let limits = Limits::conservative_defaults();
        let layout = layout.unwrap_or_else(Layout::new);
        let objects = FilesystemObjectStore::new(
            layout.storage_root(),
            StoreLimits::from_limits(&limits).expect("valid storage limits"),
        )
        .expect("a filesystem object store");
        Self::build_with_view_counts(
            layout,
            limits,
            Arc::new(objects),
            Some(PUBLIC_BASE),
            None,
            &[],
            Some(&config),
            None,
        )
        .await
    }

    /// Starts a server with a public listener, the site base [`SITE_BASE`],
    /// the given Presentation Profiles, and optional link previews and view
    /// counts, over `layout` (a fresh one when `None`).
    pub async fn with_site_base(
        layout: Option<Arc<Layout>>,
        link_preview: Option<CardStyle>,
        profiles: &[PresentationProfile],
        view_counts: Option<&ViewCountConfig>,
    ) -> Self {
        let limits = Limits::conservative_defaults();
        let layout = layout.unwrap_or_else(Layout::new);
        let objects = FilesystemObjectStore::new(
            layout.storage_root(),
            StoreLimits::from_limits(&limits).expect("valid storage limits"),
        )
        .expect("a filesystem object store");
        Self::build_with_view_counts(
            layout,
            limits,
            Arc::new(objects),
            Some(PUBLIC_BASE),
            link_preview,
            profiles,
            view_counts,
            Some(SITE_BASE),
        )
        .await
    }

    /// Starts a server whose public listener is not configured, so publishing
    /// must be refused.
    pub async fn without_public_listener() -> Self {
        let limits = Limits::conservative_defaults();
        let layout = Layout::new();
        let objects = FilesystemObjectStore::new(
            layout.storage_root(),
            StoreLimits::from_limits(&limits).expect("valid storage limits"),
        )
        .expect("a filesystem object store");
        Self::with_store_and_public(layout, limits, Arc::new(objects), None).await
    }

    /// Starts a server with a caller-supplied object store.
    pub async fn with_store(
        layout: Arc<Layout>,
        limits: Limits,
        objects: Arc<dyn ObjectStore>,
    ) -> Self {
        Self::with_store_and_public(layout, limits, objects, Some(PUBLIC_BASE)).await
    }

    /// Starts a server with a caller-supplied object store and public origin.
    pub async fn with_store_and_public(
        layout: Arc<Layout>,
        limits: Limits,
        objects: Arc<dyn ObjectStore>,
        public_base: Option<&str>,
    ) -> Self {
        Self::build_server(layout, limits, objects, public_base, None, &[]).await
    }

    async fn build_server(
        layout: Arc<Layout>,
        limits: Limits,
        objects: Arc<dyn ObjectStore>,
        public_base: Option<&str>,
        link_preview: Option<CardStyle>,
        profiles: &[PresentationProfile],
    ) -> Self {
        Self::build_with_view_counts(
            layout,
            limits,
            objects,
            public_base,
            link_preview,
            profiles,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_with_view_counts(
        layout: Arc<Layout>,
        limits: Limits,
        objects: Arc<dyn ObjectStore>,
        public_base: Option<&str>,
        link_preview: Option<CardStyle>,
        profiles: &[PresentationProfile],
        view_counts: Option<&ViewCountConfig>,
        site_base: Option<&str>,
    ) -> Self {
        let clock = ManualClock::at(Timestamp::now().expect("a system clock").unix_seconds());
        let metadata = Arc::new(
            SqliteMetadataStore::open_with_clock(
                layout.metadata_path(),
                limits,
                Arc::clone(&clock) as Arc<dyn Clock>,
            )
            .await
            .expect("a metadata database"),
        );
        let metadata_store: Arc<dyn MetadataStore> =
            Arc::clone(&metadata) as Arc<dyn MetadataStore>;
        // The handlers and the metadata store share one clock, so moving time by
        // hand moves it for both: the store decides expiry, and a handler that
        // stamped requests from a different clock could not reproduce that
        // decision.
        let state = AppState::with_clock(
            metadata_store,
            objects,
            limits,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .expect("valid application state");
        let state = match public_base {
            Some(base) => state.with_public_base(base.to_owned()),
            None => state,
        };
        let state = match link_preview {
            Some(style) => state.with_link_preview(style),
            None => state,
        };
        let state = state.with_presentation_profiles(profiles);
        let state = match (public_base, site_base) {
            (Some(public_base), Some(site_base)) => {
                let site_base = SiteBase::parse(site_base).expect("a valid site base");
                site_base
                    .check_separate_from(public_base)
                    .expect("a separate site base");
                state.with_site_base(site_base)
            }
            _ => state,
        };
        let state = match view_counts {
            Some(config) => state.with_view_counts(config),
            None => state,
        };
        Self {
            layout,
            limits,
            clock,
            metadata,
            publish_keys: AtomicU64::new(0),
            router: app(state.clone().with_allowed_authorities(vec![
                Authority::parse_configured(PRIVATE_AUTHORITY).expect("a valid authority"),
            ])),
            public_router: public_app(state.clone()),
            state,
        }
    }

    /// The disposable directory this server writes to.
    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// A shared handle to the disposable directory, to reopen it.
    pub fn shared_layout(&self) -> Arc<Layout> {
        Arc::clone(&self.layout)
    }

    /// Sends one request to the public router and returns the response
    /// untouched, so a test can drop the body unread.
    pub async fn send_public_raw(&self, request: Request<Body>) -> axum::response::Response {
        self.public_router
            .clone()
            .oneshot(request)
            .await
            .expect("a response")
    }

    /// Registers a credential with no expiry.
    pub async fn credential(&self, namespace: &str, scopes: &[Scope]) -> TestCredential {
        self.credential_expiring(namespace, scopes, None).await
    }

    /// Registers a credential that expires `after_seconds` from the store clock.
    pub async fn credential_expiring(
        &self,
        namespace: &str,
        scopes: &[Scope],
        after_seconds: Option<i64>,
    ) -> TestCredential {
        let secret = generate_credential_secret().expect("a generated secret");
        let namespace = Namespace::parse(namespace).expect("a valid namespace");
        let expires_at = after_seconds.map(|seconds| {
            Timestamp::from_unix_seconds(self.clock.now() + seconds).expect("a valid expiry")
        });
        let id = self
            .metadata
            .insert_credential(&namespace, scopes, expires_at, None, &secret)
            .await
            .expect("a provisioned credential");
        TestCredential {
            id,
            namespace,
            scopes: scopes.to_vec(),
            secret: secret.expose_secret().to_owned(),
        }
    }

    /// Revokes a credential.
    pub async fn revoke(&self, credential: &TestCredential) {
        let now = Timestamp::from_unix_seconds(self.clock.now()).expect("a valid time");
        self.metadata
            .revoke_credential(&credential.id, now)
            .await
            .expect("a revoked credential");
    }

    /// Sends one request.
    pub async fn send(&self, request: Request<Body>) -> TestResponse {
        let response = self.send_raw(request).await;
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("a complete body")
            .to_bytes();
        TestResponse {
            status,
            headers,
            body,
        }
    }

    /// Sends one request to the public router.
    pub async fn send_public(&self, request: Request<Body>) -> TestResponse {
        let response = self
            .public_router
            .clone()
            .oneshot(request)
            .await
            .expect("a response");
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("a complete body")
            .to_bytes();
        TestResponse {
            status,
            headers,
            body,
        }
    }

    /// `GET` on the public router, with optional extra headers.
    pub async fn get_public(&self, uri: &str, extra: &[(&str, &str)]) -> TestResponse {
        let request = self.build(Method::GET, uri, None, extra, Body::empty());
        self.send_public(request).await
    }

    /// Sends one request and returns the response untouched.
    ///
    /// Used by the cancellation test, which drops the body instead of reading it.
    /// A request without a `Host` header is sent with [`PRIVATE_AUTHORITY`], as
    /// an HTTP/1.1 client would; one with any `Host` is sent unchanged.
    pub async fn send_raw(&self, mut request: Request<Body>) -> axum::response::Response {
        if !request.headers().contains_key(header::HOST) {
            request.headers_mut().insert(
                header::HOST,
                header::HeaderValue::from_static(PRIVATE_AUTHORITY),
            );
        }
        self.router
            .clone()
            .oneshot(request)
            .await
            .expect("a response")
    }

    /// Builds and sends a request.
    pub async fn request(
        &self,
        method: Method,
        uri: &str,
        credential: Option<&TestCredential>,
        extra: &[(&str, &str)],
        body: Body,
    ) -> TestResponse {
        let request = self.build(method, uri, credential, extra, body);
        self.send(request).await
    }

    /// Builds a request without sending it.
    ///
    /// Used by a test that has to hold the request future itself — to cancel it
    /// mid-transfer, for example — instead of awaiting a complete response.
    pub fn build(
        &self,
        method: Method,
        uri: &str,
        credential: Option<&TestCredential>,
        extra: &[(&str, &str)],
        body: Body,
    ) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(uri);
        // An HTTP/1.1 client always names the server; a test that sets its own
        // `Host` in `extra` replaces this one.
        if !extra
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("host"))
        {
            builder = builder.header(header::HOST, PRIVATE_AUTHORITY);
        }
        if let Some(credential) = credential {
            builder = builder.header(header::AUTHORIZATION, credential.authorization());
        }
        for (name, value) in extra {
            builder = builder.header(
                HeaderName::from_bytes(name.as_bytes()).expect("a valid header name"),
                *value,
            );
        }
        builder.body(body).expect("a valid request")
    }

    /// `GET` without a body.
    pub async fn get(&self, uri: &str, credential: Option<&TestCredential>) -> TestResponse {
        self.request(Method::GET, uri, credential, &[], Body::empty())
            .await
    }

    /// `HEAD`.
    pub async fn head(&self, uri: &str, credential: Option<&TestCredential>) -> TestResponse {
        self.request(Method::HEAD, uri, credential, &[], Body::empty())
            .await
    }

    /// `DELETE`.
    pub async fn delete(&self, uri: &str, credential: Option<&TestCredential>) -> TestResponse {
        self.request(Method::DELETE, uri, credential, &[], Body::empty())
            .await
    }

    /// `POST` with a JSON body.
    pub async fn post_json(
        &self,
        uri: &str,
        credential: Option<&TestCredential>,
        extra: &[(&str, &str)],
        body: &str,
    ) -> TestResponse {
        let mut headers = vec![("content-type", "application/json")];
        headers.extend_from_slice(extra);
        self.request(
            Method::POST,
            uri,
            credential,
            &headers,
            Body::from(body.to_owned()),
        )
        .await
    }

    /// `PUT` with a raw body.
    pub async fn put(
        &self,
        uri: &str,
        credential: Option<&TestCredential>,
        extra: &[(&str, &str)],
        body: Body,
    ) -> TestResponse {
        self.request(Method::PUT, uri, credential, extra, body)
            .await
    }

    /// `GET` with extra headers.
    pub async fn get_with(
        &self,
        uri: &str,
        credential: Option<&TestCredential>,
        extra: &[(&str, &str)],
    ) -> TestResponse {
        self.request(Method::GET, uri, credential, extra, Body::empty())
            .await
    }

    /// `HEAD` with extra headers.
    pub async fn head_with(
        &self,
        uri: &str,
        credential: Option<&TestCredential>,
        extra: &[(&str, &str)],
    ) -> TestResponse {
        self.request(Method::HEAD, uri, credential, extra, Body::empty())
            .await
    }

    /// `POST /v1/uploads` with an idempotency key.
    pub async fn create_upload(
        &self,
        credential: &TestCredential,
        key: &str,
        body: &str,
    ) -> TestResponse {
        self.post_json(
            "/v1/uploads",
            Some(credential),
            &[("idempotency-key", key)],
            body,
        )
        .await
    }

    /// `PUT` one declared file.
    pub async fn put_file(
        &self,
        credential: &TestCredential,
        upload_id: &str,
        file_id: &str,
        content: &[u8],
    ) -> TestResponse {
        self.put(
            &format!("/v1/uploads/{upload_id}/files/{file_id}"),
            Some(credential),
            &[],
            Body::from(content.to_vec()),
        )
        .await
    }

    /// `POST /v1/uploads/{uploadId}/finalize`.
    pub async fn finalize(&self, credential: &TestCredential, upload_id: &str) -> TestResponse {
        self.post_json(
            &format!("/v1/uploads/{upload_id}/finalize"),
            Some(credential),
            &[],
            "",
        )
        .await
    }

    /// Publishes a single `file`-kind artifact and returns its identifiers.
    pub async fn publish_file(
        &self,
        credential: &TestCredential,
        path: &str,
        content: &[u8],
    ) -> Published {
        self.publish(credential, "file", &[path], &[(path, content)])
            .await
    }

    /// Publishes a bundle and returns its identifiers.
    ///
    /// `declared_paths` lists the paths in declaration order; `content` supplies
    /// the bytes for each of them.
    pub async fn publish(
        &self,
        credential: &TestCredential,
        kind: &str,
        declared_paths: &[&str],
        content: &[(&str, &[u8])],
    ) -> Published {
        let manifest = manifest_for(kind, declared_paths);
        self.publish_manifest(credential, &manifest, None, content)
            .await
    }

    /// Publishes `content` under an explicit manifest document, as a new
    /// artifact or as the next version of `artifact_id`.
    pub async fn publish_manifest(
        &self,
        credential: &TestCredential,
        manifest: &str,
        artifact_id: Option<&str>,
        content: &[(&str, &[u8])],
    ) -> Published {
        let files: Vec<(&str, u64)> = content
            .iter()
            .map(|(path, bytes)| (*path, bytes.len() as u64))
            .collect();
        let mut body = upload_body(manifest, &files);
        if let Some(artifact_id) = artifact_id {
            body = format!(
                r#"{{"artifactId":{},{}"#,
                json_text(artifact_id),
                &body[1..]
            );
        }
        let key = format!(
            "publish-{}",
            self.publish_keys.fetch_add(1, Ordering::Relaxed)
        );
        let created = self.create_upload(credential, &key, &body).await;
        assert_eq!(
            created.status,
            StatusCode::CREATED,
            "create upload failed: {}",
            created.text()
        );
        let json = created.json();
        let upload_id = json["uploadId"].as_str().unwrap().to_owned();
        let artifact_id = json["artifactId"].as_str().unwrap().to_owned();
        let version_id = json["versionId"].as_str().unwrap().to_owned();
        let file_ids: Vec<String> = json["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| file["fileId"].as_str().unwrap().to_owned())
            .collect();

        for ((path, bytes), file_id) in content.iter().zip(&file_ids) {
            let stored = self.put_file(credential, &upload_id, file_id, bytes).await;
            assert_eq!(
                stored.status,
                StatusCode::OK,
                "storing {path} failed: {}",
                stored.text()
            );
        }
        let finalized = self.finalize(credential, &upload_id).await;
        assert_eq!(
            finalized.status,
            StatusCode::OK,
            "finalize failed: {}",
            finalized.text()
        );
        Published {
            upload_id,
            artifact_id,
            version_id,
            file_ids,
        }
    }
}

/// Identifiers of one published version.
pub struct Published {
    /// Reservation that produced it.
    pub upload_id: String,
    /// Artifact identifier.
    pub artifact_id: String,
    /// Committed version identifier.
    pub version_id: String,
    /// Committed file identifiers, in declaration order.
    pub file_ids: Vec<String>,
}

impl Published {
    /// URI of one committed file.
    pub fn file_uri(&self, index: usize) -> String {
        format!(
            "/v1/artifacts/{}/versions/{}/files/{}",
            self.artifact_id, self.version_id, self.file_ids[index]
        )
    }

    /// URI of the artifact.
    pub fn artifact_uri(&self) -> String {
        format!("/v1/artifacts/{}", self.artifact_id)
    }

    /// URI of the version.
    pub fn version_uri(&self) -> String {
        format!(
            "/v1/artifacts/{}/versions/{}",
            self.artifact_id, self.version_id
        )
    }
}

/// JSON text of a manifest document.
pub fn manifest(kind: &str, title: &str, entrypoint: Option<&str>) -> String {
    let entrypoint = match entrypoint {
        Some(path) => format!(r#","entrypoint":{}"#, json_text(path)),
        None => String::new(),
    };
    format!(
        r#"{{"schemaVersion":1,"title":{},"kind":{}{entrypoint}}}"#,
        json_text(title),
        json_text(kind)
    )
}

/// Manifest for [`TestServer::publish`]: the first declared path is the
/// entrypoint of a `web` or `media` bundle.
pub fn manifest_for(kind: &str, declared_paths: &[&str]) -> String {
    let entrypoint = match kind {
        "web" | "media" => declared_paths.first().copied(),
        _ => None,
    };
    manifest(kind, "fixture", entrypoint)
}

/// JSON text of a `POST /v1/uploads` body.
pub fn upload_body(manifest: &str, files: &[(&str, u64)]) -> String {
    let files: Vec<String> = files
        .iter()
        .map(|(path, size)| format!(r#"{{"path":{},"sizeBytes":{size}}}"#, json_text(path)))
        .collect();
    format!(r#"{{"manifest":{manifest},"files":[{}]}}"#, files.join(","))
}

/// A JSON string literal.
pub fn json_text(text: &str) -> String {
    serde_json::to_string(text).expect("a JSON string")
}
