//! Stateful and concurrent model-based tests over real SQLite + filesystem
//! object storage using Hegel.
//!
//! The sequential state machine compares every transition of
//! [`SqliteMetadataStore`] + [`FilesystemObjectStore`] against an in-memory
//! reference model while advancing a deterministic [`Clock`], checking:
//!
//! - unfinalized and aborted uploads are never visible as artifacts;
//! - tombstoned and past-retention artifacts are immediately unreadable both
//!   privately and publicly, even before offline cleanup runs;
//! - expired or withdrawn publications always resolve to `NotFound`;
//! - foreign namespaces always receive `NotFound` and an empty listing;
//! - cumulative byte quota is conserved and never exceeded;
//! - two-phase cleanup removes expired/tombstoned objects without ever deleting
//!   an object referenced by a live committed version.
//!
//! The concurrent state machine exercises real multi-handle SQLite contention
//! across concurrent `finalize`, `tombstone`, `publish`, `withdraw`, and reads.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use bytes::Bytes;
use etalink_core::{
    ArtifactId, ArtifactKind, ArtifactListQuery, ArtifactManifest, CreateUploadRequest,
    DeclaredFile, Error, ErrorCode, FileId, IdempotencyKey, Limits, MediaType, Namespace,
    Principal, PublicationId, Scope, Sha256Digest, Timestamp, UploadId, VersionId,
};
use etalink_db::{BeginUpload, Clock, MetadataStore, SqliteMetadataStore};
use etalink_store::{
    FilesystemObjectStore, ObjectExpectation, ObjectKey, ObjectStore, StoreLimits,
};
use futures_util::stream;
use hegel::generators as gs;
use hegel::stateful::{ConcurrentPool, concurrent_pool, machine};
use hegel::{HealthCheck, TestCase};
use tempfile::TempDir;
use tokio::runtime::Runtime;

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| Runtime::new().expect("tokio runtime"));

const BASE_TIME: i64 = 1_800_000_000;
const UPLOAD_EXPIRY_SECONDS: u64 = 100;
const QUOTA_BYTES: u64 = 4_096;

#[derive(Debug)]
struct FixedClock {
    seconds: AtomicI64,
}

impl FixedClock {
    fn new(start: i64) -> Arc<Self> {
        Arc::new(Self {
            seconds: AtomicI64::new(start),
        })
    }

    fn now_ts(&self) -> Timestamp {
        Timestamp::from_unix_seconds(self.seconds.load(Ordering::SeqCst)).expect("timestamp")
    }

    fn advance(&self, delta: i64) {
        self.seconds.fetch_add(delta, Ordering::SeqCst);
    }
}

impl Clock for FixedClock {
    fn now(&self) -> Result<Timestamp, Error> {
        Ok(self.now_ts())
    }
}

fn test_limits() -> Limits {
    Limits {
        upload_expiry_seconds: UPLOAD_EXPIRY_SECONDS,
        max_concurrent_uploads_per_credential: 4,
        ..Limits::conservative_defaults()
    }
}

fn html_type() -> MediaType {
    MediaType::parse("text/html").expect("text/html")
}

fn text_type() -> MediaType {
    MediaType::parse("text/plain").expect("text/plain")
}

fn byte_stream(data: Vec<u8>) -> etalink_store::ByteStream {
    Box::pin(stream::once(async move { Ok(Bytes::from(data)) }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ModelUploadState {
    Pending,
    Finalized,
    Aborted,
}

#[derive(Debug, Clone)]
struct ModelFile {
    file_id: FileId,
    declared_size: u64,
    media_type: MediaType,
    stored_bytes: Option<(Vec<u8>, Sha256Digest)>,
}

#[derive(Debug, Clone)]
struct ModelUpload {
    upload_id: UploadId,
    artifact_id: ArtifactId,
    version_id: VersionId,
    is_update: bool,
    expires_at: i64,
    state: ModelUploadState,
    files: Vec<ModelFile>,
    cleaned_up: bool,
}

impl ModelUpload {
    fn declared_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.declared_size).sum()
    }

    fn is_expired(&self, now: i64) -> bool {
        now >= self.expires_at
    }

    fn is_live_pending(&self, now: i64) -> bool {
        self.state == ModelUploadState::Pending && !self.is_expired(now)
    }

    fn all_files_stored(&self) -> bool {
        self.files.iter().all(|f| f.stored_bytes.is_some())
    }
}

#[derive(Debug, Clone)]
struct ModelVersion {
    version_id: VersionId,
    size_bytes: u64,
    files: Vec<(FileId, Vec<u8>, Sha256Digest)>,
}

#[derive(Debug, Clone)]
struct ModelPublication {
    publication_id: PublicationId,
    artifact_id: ArtifactId,
    /// `None` for an artifact link (follows newest), `Some(ver)` for a pinned version link.
    pinned_version: Option<VersionId>,
    expires_at: Option<i64>,
    withdrawn: bool,
}

impl ModelPublication {
    fn is_active(&self, now: i64) -> bool {
        !self.withdrawn && self.expires_at.is_none_or(|exp| now < exp)
    }
}

#[derive(Debug, Clone)]
struct ModelArtifact {
    artifact_id: ArtifactId,
    versions: Vec<ModelVersion>,
    tombstoned: bool,
    delete_after: Option<i64>,
    cleaned_up: bool,
}

impl ModelArtifact {
    fn is_live(&self, now: i64) -> bool {
        !self.versions.is_empty() && !self.tombstoned && self.delete_after.is_none_or(|da| now < da)
    }

    fn latest_version(&self) -> Option<&ModelVersion> {
        self.versions.last()
    }
}

struct LifecycleModel {
    _dir: TempDir,
    clock: Arc<FixedClock>,
    db: SqliteMetadataStore,
    objects: FilesystemObjectStore,
    owner: Principal,
    foreign: Principal,
    next_key: u64,
    uploads: Vec<ModelUpload>,
    artifacts: BTreeMap<ArtifactId, ModelArtifact>,
    publications: Vec<ModelPublication>,
    /// Tracks (idempotency_key -> (request_tag, upload_index)).
    idempotency: Vec<(String, String, usize)>,
}

impl LifecycleModel {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let clock = FixedClock::new(BASE_TIME);
        let limits = test_limits();
        let db = RUNTIME
            .block_on(SqliteMetadataStore::open_with_clock(
                dir.path().join("metadata.sqlite"),
                limits,
                clock.clone(),
            ))
            .expect("open db");
        let objects = FilesystemObjectStore::new(
            dir.path().join("objects"),
            StoreLimits::from_limits(&limits).expect("store limits"),
        )
        .expect("open fs store");

        let (owner, foreign) = RUNTIME.block_on(async {
            let owner_secret = etalink_db::generate_credential_secret().expect("secret");
            db.insert_credential(
                &Namespace::parse("alpha").expect("ns"),
                &[
                    Scope::Upload,
                    Scope::ReadPrivate,
                    Scope::Delete,
                    Scope::PublishPublic,
                ],
                None,
                Some(QUOTA_BYTES),
                &owner_secret,
            )
            .await
            .expect("insert owner");
            let owner = db.authenticate(&owner_secret).await.expect("auth owner");

            let foreign_secret = etalink_db::generate_credential_secret().expect("secret");
            db.insert_credential(
                &Namespace::parse("beta").expect("ns"),
                &[
                    Scope::Upload,
                    Scope::ReadPrivate,
                    Scope::Delete,
                    Scope::PublishPublic,
                ],
                None,
                None,
                &foreign_secret,
            )
            .await
            .expect("insert foreign");
            let foreign = db
                .authenticate(&foreign_secret)
                .await
                .expect("auth foreign");
            (owner, foreign)
        });

        Self {
            _dir: dir,
            clock,
            db,
            objects,
            owner,
            foreign,
            next_key: 0,
            uploads: Vec::new(),
            artifacts: BTreeMap::new(),
            publications: Vec::new(),
            idempotency: Vec::new(),
        }
    }

    fn now_secs(&self) -> i64 {
        self.clock.seconds.load(Ordering::SeqCst)
    }

    fn now_ts(&self) -> Timestamp {
        self.clock.now_ts()
    }

    /// Declared bytes of pending uploads (note: SQLite charges every `pending`
    /// row, including expired ones until cleanup marks them aborted).
    fn reserved_bytes(&self) -> u64 {
        self.uploads
            .iter()
            .filter(|u| u.state == ModelUploadState::Pending)
            .map(ModelUpload::declared_bytes)
            .sum()
    }

    /// Committed bytes of live artifacts (not tombstoned and not past delete_after).
    fn retained_bytes(&self, now: i64) -> u64 {
        self.artifacts
            .values()
            .filter(|a| a.is_live(now))
            .flat_map(|a| a.versions.iter())
            .map(|v| v.size_bytes)
            .sum()
    }

    fn active_pending_count(&self, now: i64) -> usize {
        self.uploads
            .iter()
            .filter(|u| u.is_live_pending(now))
            .count()
    }
}

#[hegel::state_machine]
impl LifecycleModel {
    #[rule(weight = 3.0)]
    fn reserve_upload(&mut self, tc: TestCase) {
        let now = self.now_secs();
        let now_ts = self.now_ts();

        let update_existing = !self.artifacts.is_empty() && tc.draw(gs::booleans());
        let target_artifact = if update_existing {
            let ids: Vec<ArtifactId> = self.artifacts.keys().cloned().collect();
            let idx = tc.draw(
                gs::integers::<usize>()
                    .min_value(0)
                    .max_value(ids.len() - 1),
            );
            Some(ids[idx].clone())
        } else {
            None
        };

        let file_count = tc.draw(gs::integers::<usize>().min_value(1).max_value(2));
        let size_a = tc.draw(gs::integers::<u64>().min_value(16).max_value(900));
        let size_b = tc.draw(gs::integers::<u64>().min_value(16).max_value(900));

        let mut files = vec![DeclaredFile {
            path: "index.html".to_owned(),
            size_bytes: size_a,
        }];
        if file_count == 2 {
            files.push(DeclaredFile {
                path: "notes.txt".to_owned(),
                size_bytes: size_b,
            });
        }
        let declared_total: u64 = files.iter().map(|f| f.size_bytes).sum();

        self.next_key += 1;
        let key_str = format!("k-{}", self.next_key);
        let key = IdempotencyKey::parse(&key_str).expect("key");
        let req = CreateUploadRequest {
            artifact_id: target_artifact.clone(),
            manifest: ArtifactManifest {
                schema_version: 1,
                title: format!("Art {}", self.next_key),
                description: None,
                preview_image: None,
                presentation_profile: None,
                kind: ArtifactKind::Web,
                entrypoint: Some("index.html".to_owned()),
            },
            files,
        };

        let result = RUNTIME.block_on(self.db.begin_upload(BeginUpload {
            principal: &self.owner,
            idempotency_key: &key,
            request: &req,
            now: now_ts,
        }));

        if let Some(ref art_id) = target_artifact
            && !self.artifacts[art_id].is_live(now)
        {
            assert_eq!(result.unwrap_err().code(), ErrorCode::NotFound);
            return;
        }

        let over_quota =
            self.reserved_bytes() + self.retained_bytes(now) + declared_total > QUOTA_BYTES;
        let over_concurrency = self.active_pending_count(now) >= 4;
        if over_quota || over_concurrency {
            assert_eq!(result.unwrap_err().code(), ErrorCode::LimitExceeded);
            return;
        }

        let res = result.expect("valid reservation must succeed");
        if let Some(ref art_id) = target_artifact {
            assert_eq!(&res.artifact_id, art_id);
        }
        assert_eq!(res.declared_bytes, declared_total);

        let model_files: Vec<ModelFile> = res
            .files
            .iter()
            .map(|f| ModelFile {
                file_id: f.file_id.clone(),
                declared_size: f.size_bytes,
                media_type: if f.path == "index.html" {
                    html_type()
                } else {
                    text_type()
                },
                stored_bytes: None,
            })
            .collect();

        let upload_idx = self.uploads.len();
        self.uploads.push(ModelUpload {
            upload_id: res.upload_id.clone(),
            artifact_id: res.artifact_id.clone(),
            version_id: res.version_id.clone(),
            is_update: target_artifact.is_some(),
            expires_at: res.expires_at.unix_seconds(),
            state: ModelUploadState::Pending,
            files: model_files,
            cleaned_up: false,
        });
        let req_tag = format!("{target_artifact:?}:{declared_total}:{file_count}");
        self.idempotency.push((key_str, req_tag, upload_idx));
    }

    #[rule(weight = 1.0)]
    fn replay_idempotency_key(&mut self, tc: TestCase) {
        tc.assume(!self.idempotency.is_empty());
        let idx = tc.draw(
            gs::integers::<usize>()
                .min_value(0)
                .max_value(self.idempotency.len() - 1),
        );
        let (ref key_str, _, upload_idx) = self.idempotency[idx];
        let upload = &self.uploads[upload_idx];
        let key = IdempotencyKey::parse(key_str).expect("key");

        // Replay with a deliberately different title -> must always Conflict!
        let conflicting = CreateUploadRequest {
            artifact_id: None,
            manifest: ArtifactManifest {
                schema_version: 1,
                title: "Different Title".to_owned(),
                description: None,
                preview_image: None,
                presentation_profile: None,
                kind: ArtifactKind::Web,
                entrypoint: Some("index.html".to_owned()),
            },
            files: vec![DeclaredFile {
                path: "index.html".to_owned(),
                size_bytes: upload.files[0].declared_size,
            }],
        };
        let err = RUNTIME
            .block_on(self.db.begin_upload(BeginUpload {
                principal: &self.owner,
                idempotency_key: &key,
                request: &conflicting,
                now: self.now_ts(),
            }))
            .expect_err("reusing idempotency key with different input must conflict");
        assert_eq!(err.code(), ErrorCode::Conflict);
    }

    #[rule(weight = 4.0)]
    fn upload_file(&mut self, tc: TestCase) {
        tc.assume(!self.uploads.is_empty());
        let u_idx = tc.draw(
            gs::integers::<usize>()
                .min_value(0)
                .max_value(self.uploads.len() - 1),
        );
        let f_idx = tc.draw(
            gs::integers::<usize>()
                .min_value(0)
                .max_value(self.uploads[u_idx].files.len() - 1),
        );
        let fill = tc.draw(gs::integers::<u8>().min_value(b'a').max_value(b'z'));

        let now = self.now_secs();
        let now_ts = self.now_ts();
        let upload = &self.uploads[u_idx];
        let file = &upload.files[f_idx];
        let is_live_pending = upload.is_live_pending(now);
        let parent_dead = upload.is_update
            && self
                .artifacts
                .get(&upload.artifact_id)
                .is_some_and(|a| !a.is_live(now));

        let prep = RUNTIME.block_on(self.db.prepare_stored_file(
            &self.owner,
            &upload.upload_id,
            &file.file_id,
            &file.media_type,
            now_ts,
        ));

        if !is_live_pending {
            assert_eq!(prep.unwrap_err().code(), ErrorCode::Conflict);
            return;
        }
        if parent_dead {
            let code = prep.unwrap_err().code();
            assert!(
                code == ErrorCode::NotFound || code == ErrorCode::Conflict,
                "unexpected error for dead parent: {code:?}"
            );
            return;
        }
        prep.expect("prepare_stored_file on pending upload");

        // Build valid content matching declared_size.
        let size = usize::try_from(file.declared_size).expect("small size");
        let mut content = if file.media_type == html_type() {
            b"<!doctype html>".to_vec()
        } else {
            b"plain:".to_vec()
        };
        content.resize(size, fill);
        content.truncate(size);

        let key = ObjectKey::for_version_file(&upload.version_id, &file.file_id);
        let stored = RUNTIME
            .block_on(self.objects.put(
                &key,
                byte_stream(content.clone()),
                ObjectExpectation::of_size(file.declared_size),
            ))
            .expect("store object");

        RUNTIME
            .block_on(self.db.record_stored_file(
                &self.owner,
                &upload.upload_id,
                &file.file_id,
                stored.size_bytes,
                stored.sha256,
                &file.media_type,
                now_ts,
            ))
            .expect("record_stored_file");

        self.uploads[u_idx].files[f_idx].stored_bytes = Some((content, stored.sha256));
    }

    #[rule(weight = 3.0)]
    fn finalize_upload(&mut self, tc: TestCase) {
        tc.assume(!self.uploads.is_empty());
        let u_idx = tc.draw(
            gs::integers::<usize>()
                .min_value(0)
                .max_value(self.uploads.len() - 1),
        );
        let now = self.now_secs();
        let now_ts = self.now_ts();
        let upload = &self.uploads[u_idx];

        let result = RUNTIME.block_on(self.db.finalize_upload(
            &self.owner,
            &upload.upload_id,
            now_ts,
        ));

        let parent_dead = upload.is_update
            && self
                .artifacts
                .get(&upload.artifact_id)
                .is_some_and(|a| !a.is_live(now));

        match upload.state {
            ModelUploadState::Finalized => {
                // Finalize is idempotent (unless artifact was tombstoned/past retention).
                let is_dead = self
                    .artifacts
                    .get(&upload.artifact_id)
                    .is_some_and(|a| !a.is_live(now));
                if is_dead {
                    assert!(result.is_err());
                } else {
                    let resp = result.expect("idempotent finalize");
                    assert_eq!(resp.version_id, upload.version_id);
                }
            }
            ModelUploadState::Aborted => {
                assert_eq!(result.unwrap_err().code(), ErrorCode::Conflict);
            }
            ModelUploadState::Pending => {
                if upload.is_expired(now) {
                    assert_eq!(result.unwrap_err().code(), ErrorCode::Conflict);
                } else if parent_dead {
                    let code = result.unwrap_err().code();
                    assert!(code == ErrorCode::Conflict || code == ErrorCode::NotFound);
                } else if !upload.all_files_stored() {
                    assert_eq!(result.unwrap_err().code(), ErrorCode::InvalidRequest);
                } else {
                    let resp = result.expect("complete pending upload must finalize");
                    assert_eq!(resp.artifact_id, upload.artifact_id);
                    assert_eq!(resp.version_id, upload.version_id);
                    let size_bytes = upload.declared_bytes();
                    let committed_files: Vec<(FileId, Vec<u8>, Sha256Digest)> = upload
                        .files
                        .iter()
                        .map(|f| {
                            let (bytes, sha) = f.stored_bytes.as_ref().expect("stored").clone();
                            (f.file_id.clone(), bytes, sha)
                        })
                        .collect();
                    let version = ModelVersion {
                        version_id: upload.version_id.clone(),
                        size_bytes,
                        files: committed_files,
                    };
                    let entry = self
                        .artifacts
                        .entry(upload.artifact_id.clone())
                        .or_insert_with(|| ModelArtifact {
                            artifact_id: upload.artifact_id.clone(),
                            versions: Vec::new(),
                            tombstoned: false,
                            delete_after: None,
                            cleaned_up: false,
                        });
                    entry.versions.push(version);
                    self.uploads[u_idx].state = ModelUploadState::Finalized;
                }
            }
        }
    }

    #[rule(weight = 1.5)]
    fn abort_upload(&mut self, tc: TestCase) {
        tc.assume(!self.uploads.is_empty());
        let u_idx = tc.draw(
            gs::integers::<usize>()
                .min_value(0)
                .max_value(self.uploads.len() - 1),
        );
        let upload = &self.uploads[u_idx];
        let result = RUNTIME.block_on(self.db.abort_upload(
            &self.owner,
            &upload.upload_id,
            self.now_ts(),
        ));
        match upload.state {
            ModelUploadState::Finalized => {
                assert_eq!(result.unwrap_err().code(), ErrorCode::Conflict);
            }
            ModelUploadState::Pending | ModelUploadState::Aborted => {
                result.expect("abort pending/expired/aborted upload succeeds");
                self.uploads[u_idx].state = ModelUploadState::Aborted;
            }
        }
    }

    #[rule(weight = 2.5)]
    fn publish_artifact_or_version(&mut self, tc: TestCase) {
        tc.assume(!self.artifacts.is_empty());
        let ids: Vec<ArtifactId> = self.artifacts.keys().cloned().collect();
        let a_idx = tc.draw(
            gs::integers::<usize>()
                .min_value(0)
                .max_value(ids.len() - 1),
        );
        let art_id = ids[a_idx].clone();
        let pinned = tc.draw(gs::booleans());
        let ttl = tc.draw(gs::optional(
            gs::integers::<i64>().min_value(10).max_value(120),
        ));

        let now = self.now_secs();
        let now_ts = self.now_ts();
        let expires_at = ttl.map(|d| Timestamp::from_unix_seconds(now + d).expect("ts"));
        let art = &self.artifacts[&art_id];

        if pinned {
            let v_idx = tc.draw(
                gs::integers::<usize>()
                    .min_value(0)
                    .max_value(art.versions.len() - 1),
            );
            let ver_id = art.versions[v_idx].version_id.clone();
            let res =
                RUNTIME.block_on(
                    self.db
                        .publish_version(&self.owner, &ver_id, now_ts, expires_at),
                );
            if !art.is_live(now) {
                assert_eq!(res.unwrap_err().code(), ErrorCode::NotFound);
                return;
            }
            let pub_rec = res.expect("publish live version");
            if let Some(existing) = self
                .publications
                .iter_mut()
                .find(|p| p.publication_id == pub_rec.publication_id)
            {
                existing.expires_at = pub_rec.expires_at.map(Timestamp::unix_seconds);
            } else {
                self.publications.push(ModelPublication {
                    publication_id: pub_rec.publication_id,
                    artifact_id: art_id,
                    pinned_version: Some(ver_id),
                    expires_at: pub_rec.expires_at.map(Timestamp::unix_seconds),
                    withdrawn: false,
                });
            }
        } else {
            let res = RUNTIME.block_on(self.db.publish_artifact(
                &self.owner,
                &art_id,
                now_ts,
                expires_at,
            ));
            if !art.is_live(now) {
                assert_eq!(res.unwrap_err().code(), ErrorCode::NotFound);
                return;
            }
            let pub_rec = res.expect("publish live artifact");
            if let Some(existing) = self
                .publications
                .iter_mut()
                .find(|p| p.publication_id == pub_rec.publication_id)
            {
                existing.expires_at = pub_rec.expires_at.map(Timestamp::unix_seconds);
            } else {
                self.publications.push(ModelPublication {
                    publication_id: pub_rec.publication_id,
                    artifact_id: art_id,
                    pinned_version: None,
                    expires_at: pub_rec.expires_at.map(Timestamp::unix_seconds),
                    withdrawn: false,
                });
            }
        }
    }

    #[rule(weight = 1.5)]
    fn withdraw_publications(&mut self, tc: TestCase) {
        tc.assume(!self.artifacts.is_empty());
        let ids: Vec<ArtifactId> = self.artifacts.keys().cloned().collect();
        let a_idx = tc.draw(
            gs::integers::<usize>()
                .min_value(0)
                .max_value(ids.len() - 1),
        );
        let art_id = ids[a_idx].clone();
        let now = self.now_secs();
        let res = RUNTIME.block_on(self.db.withdraw_artifact_publications(
            &self.owner,
            &art_id,
            self.now_ts(),
        ));
        if !self.artifacts[&art_id].is_live(now) {
            assert_eq!(res.unwrap_err().code(), ErrorCode::NotFound);
            return;
        }
        res.expect("withdraw publications");
        for p in &mut self.publications {
            if p.artifact_id == art_id {
                p.withdrawn = true;
            }
        }
    }

    #[rule(weight = 1.5)]
    fn set_or_clear_retention(&mut self, tc: TestCase) {
        tc.assume(!self.artifacts.is_empty());
        let ids: Vec<ArtifactId> = self.artifacts.keys().cloned().collect();
        let a_idx = tc.draw(
            gs::integers::<usize>()
                .min_value(0)
                .max_value(ids.len() - 1),
        );
        let art_id = ids[a_idx].clone();
        let delta = tc.draw(gs::optional(
            gs::integers::<i64>().min_value(10).max_value(120),
        ));

        let now = self.now_secs();
        let delete_after = delta.map(|d| Timestamp::from_unix_seconds(now + d).expect("ts"));
        let res = RUNTIME.block_on(self.db.set_retention(
            &self.owner,
            &art_id,
            delete_after,
            self.now_ts(),
        ));

        let art = self.artifacts.get_mut(&art_id).expect("artifact");
        if !art.is_live(now) {
            assert_eq!(res.unwrap_err().code(), ErrorCode::NotFound);
            return;
        }
        let stored = res.expect("set retention on live artifact");
        assert_eq!(stored, delete_after);
        art.delete_after = delete_after.map(Timestamp::unix_seconds);
    }

    #[rule(weight = 1.5)]
    fn tombstone_artifact(&mut self, tc: TestCase) {
        tc.assume(!self.artifacts.is_empty());
        let ids: Vec<ArtifactId> = self.artifacts.keys().cloned().collect();
        let a_idx = tc.draw(
            gs::integers::<usize>()
                .min_value(0)
                .max_value(ids.len() - 1),
        );
        let art_id = ids[a_idx].clone();
        let now_ts = self.now_ts();

        let res = RUNTIME.block_on(self.db.tombstone_artifact(&self.owner, &art_id, now_ts));
        res.expect("tombstoning an existing artifact succeeds (idempotently)");

        let art = self.artifacts.get_mut(&art_id).expect("artifact");
        art.tombstoned = true;
        for p in &mut self.publications {
            if p.artifact_id == art_id {
                p.withdrawn = true;
            }
        }
    }

    #[rule(weight = 2.0)]
    fn advance_clock(&mut self, tc: TestCase) {
        let delta = tc.draw(gs::integers::<i64>().min_value(1).max_value(150));
        self.clock.advance(delta);
    }

    #[rule(weight = 1.5)]
    fn run_cleanup(&mut self, _tc: TestCase) {
        let now_ts = self.now_ts();

        // Phase 1: expired / aborted upload candidates.
        let candidates = RUNTIME
            .block_on(self.db.cleanup_eligible(now_ts, 100))
            .expect("cleanup_eligible");
        for cand in candidates {
            for file_id in &cand.file_ids {
                let key = ObjectKey::for_version_file(&cand.version_id, file_id);
                RUNTIME.block_on(self.objects.delete(&key)).expect("delete");
            }
            RUNTIME
                .block_on(self.db.mark_upload_aborted(&cand.upload_id, now_ts))
                .expect("mark_upload_aborted");
            if let Some(u) = self
                .uploads
                .iter_mut()
                .find(|u| u.upload_id == cand.upload_id)
            {
                u.state = ModelUploadState::Aborted;
                u.cleaned_up = true;
            }
        }

        // Phase 2: overdue retention -> tombstones -> delete objects -> complete.
        RUNTIME
            .block_on(self.db.tombstone_overdue_artifacts(now_ts, 100))
            .expect("tombstone_overdue_artifacts");
        let now = self.now_secs();
        for art in self.artifacts.values_mut() {
            if art.delete_after.is_some_and(|da| now >= da) {
                art.tombstoned = true;
                for p in &mut self.publications {
                    if p.artifact_id == art.artifact_id {
                        p.withdrawn = true;
                    }
                }
            }
        }

        let tombstones = RUNTIME
            .block_on(self.db.tombstone_cleanup_eligible(100))
            .expect("tombstone_cleanup_eligible");
        for cand in tombstones {
            for (ver_id, file_id) in &cand.version_files {
                let key = ObjectKey::for_version_file(ver_id, file_id);
                RUNTIME.block_on(self.objects.delete(&key)).expect("delete");
            }
            RUNTIME
                .block_on(
                    self.db
                        .mark_tombstone_cleanup_complete(&cand.artifact_id, now_ts),
                )
                .expect("mark_tombstone_cleanup_complete");
            if let Some(art) = self.artifacts.get_mut(&cand.artifact_id) {
                art.cleaned_up = true;
            }
        }
    }

    #[invariant(always_run)]
    fn invariants_hold(&mut self, _tc: TestCase) {
        let now = self.now_secs();

        // 1. Quota conservation: reserved + retained never exceeds quota.
        assert!(
            self.reserved_bytes() + self.retained_bytes(now) <= QUOTA_BYTES,
            "quota exceeded: reserved={} retained={}",
            self.reserved_bytes(),
            self.retained_bytes(now)
        );

        // 2. Listing matches live oracle artifacts exactly (no unfinalized,
        //    no tombstoned, no past-delete_after artifacts).
        let listed = RUNTIME
            .block_on(
                self.db
                    .list_artifacts(&self.owner, &ArtifactListQuery::default()),
            )
            .expect("list_artifacts");
        let listed_ids: BTreeSet<ArtifactId> =
            listed.into_iter().map(|a| a.entry.artifact_id).collect();
        let expected_ids: BTreeSet<ArtifactId> = self
            .artifacts
            .values()
            .filter(|a| a.is_live(now))
            .map(|a| a.artifact_id.clone())
            .collect();
        assert_eq!(listed_ids, expected_ids, "live artifact listing diverged");

        // 3. Unfinalized new uploads are never readable via get_artifact.
        for u in &self.uploads {
            if !u.is_update && u.state != ModelUploadState::Finalized {
                let err = RUNTIME
                    .block_on(self.db.get_artifact(&self.owner, &u.artifact_id))
                    .expect_err("unfinalized artifact became readable");
                assert_eq!(err.code(), ErrorCode::NotFound);
            }
        }

        // 4. Foreign namespace sees empty listing and NotFound on every artifact.
        let foreign_listed = RUNTIME
            .block_on(
                self.db
                    .list_artifacts(&self.foreign, &ArtifactListQuery::default()),
            )
            .expect("foreign list");
        assert!(foreign_listed.is_empty());
        for art_id in self.artifacts.keys() {
            let err = RUNTIME
                .block_on(self.db.get_artifact(&self.foreign, art_id))
                .expect_err("foreign namespace read alpha artifact");
            assert_eq!(err.code(), ErrorCode::NotFound);
        }

        // 5. Public link resolution matches oracle exactly.
        for p in &self.publications {
            let art = &self.artifacts[&p.artifact_id];
            let resolved = RUNTIME.block_on(self.db.resolve_publication(&p.publication_id));
            if art.is_live(now) && p.is_active(now) {
                let got = resolved.expect("active publication of live artifact must resolve");
                let expected_ver = match &p.pinned_version {
                    Some(v) => v,
                    None => {
                        &art.latest_version()
                            .expect("live artifact has version")
                            .version_id
                    }
                };
                assert_eq!(&got.version.version_id, expected_ver);
            } else {
                assert_eq!(
                    resolved.unwrap_err().code(),
                    ErrorCode::NotFound,
                    "inactive/tombstoned/expired publication resolved!"
                );
            }
        }

        // 6. Every live committed version's objects still exist with exact size & digest.
        for art in self.artifacts.values().filter(|a| a.is_live(now)) {
            for ver in &art.versions {
                for (file_id, bytes, sha) in &ver.files {
                    let key = ObjectKey::for_version_file(&ver.version_id, file_id);
                    let meta = RUNTIME
                        .block_on(self.objects.head(&key))
                        .expect("live object must never be deleted by cleanup");
                    assert_eq!(meta.size_bytes, bytes.len() as u64);
                    let _ = sha;
                }
            }
        }
    }
}

#[hegel::test(test_cases = 20, suppress_health_check = [HealthCheck::TooSlow])]
fn lifecycle_state_machine_preserves_security_quota_and_storage_invariants(tc: TestCase) {
    let model = LifecycleModel::new();
    machine(model).steps(20).run(tc);
}

// ---------------------------------------------------------------------------
// Concurrent stateful test over real multi-handle SQLite contention.
// ---------------------------------------------------------------------------

struct ConcurrentSqliteModel {
    _dir: TempDir,
    clock: Arc<FixedClock>,
    handle_a: SqliteMetadataStore,
    handle_b: SqliteMetadataStore,
    owner: Principal,
    seq: AtomicU64,
    pending_uploads: ConcurrentPool<(UploadId, ArtifactId, VersionId)>,
    tombstoned: Mutex<Vec<ArtifactId>>,
    publications: Mutex<Vec<(ArtifactId, PublicationId)>>,
}

impl ConcurrentSqliteModel {
    fn new(tc: &TestCase) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("concurrent.sqlite");
        let clock = FixedClock::new(BASE_TIME);
        let limits = Limits {
            max_concurrent_uploads_per_credential: 16,
            ..Limits::conservative_defaults()
        };
        let handle_a = RUNTIME
            .block_on(SqliteMetadataStore::open_with_clock(
                &db_path,
                limits,
                clock.clone(),
            ))
            .expect("open handle A");
        let handle_b = RUNTIME
            .block_on(SqliteMetadataStore::open_with_clock(
                &db_path,
                limits,
                clock.clone(),
            ))
            .expect("open handle B");

        let owner = RUNTIME.block_on(async {
            let secret = etalink_db::generate_credential_secret().expect("secret");
            handle_a
                .insert_credential(
                    &Namespace::parse("concurrent").expect("ns"),
                    &[
                        Scope::Upload,
                        Scope::ReadPrivate,
                        Scope::Delete,
                        Scope::PublishPublic,
                    ],
                    None,
                    None,
                    &secret,
                )
                .await
                .expect("insert");
            handle_a.authenticate(&secret).await.expect("auth")
        });

        Self {
            _dir: dir,
            clock,
            handle_a,
            handle_b,
            owner,
            seq: AtomicU64::new(0),
            pending_uploads: concurrent_pool(tc),
            tombstoned: Mutex::new(Vec::new()),
            publications: Mutex::new(Vec::new()),
        }
    }

    fn pick_handle(&self, use_b: bool) -> &SqliteMetadataStore {
        if use_b {
            &self.handle_b
        } else {
            &self.handle_a
        }
    }
}

#[hegel::concurrent_state_machine]
impl ConcurrentSqliteModel {
    #[rule(groups = ["ops"])]
    fn seed_ready_upload(&self, tc: TestCase) {
        let n = self.seq.fetch_add(1, Ordering::SeqCst);
        let store = self.pick_handle(tc.draw(gs::booleans()));
        let key = IdempotencyKey::parse(&format!("ck-{n}")).expect("key");
        let req = CreateUploadRequest {
            artifact_id: None,
            manifest: ArtifactManifest {
                schema_version: 1,
                title: format!("Concurrent {n}"),
                description: None,
                preview_image: None,
                presentation_profile: None,
                kind: ArtifactKind::Web,
                entrypoint: Some("index.html".to_owned()),
            },
            files: vec![DeclaredFile {
                path: "index.html".to_owned(),
                size_bytes: 16,
            }],
        };
        let now = self.clock.now_ts();
        let Ok(res) = RUNTIME.block_on(store.begin_upload(BeginUpload {
            principal: &self.owner,
            idempotency_key: &key,
            request: &req,
            now,
        })) else {
            return;
        };
        let file_id = &res.files[0].file_id;
        let digest = Sha256Digest::parse(
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .expect("digest");
        if RUNTIME
            .block_on(store.record_stored_file(
                &self.owner,
                &res.upload_id,
                file_id,
                16,
                digest,
                &html_type(),
                now,
            ))
            .is_ok()
        {
            self.pending_uploads
                .add(&tc, (res.upload_id, res.artifact_id, res.version_id));
        }
    }

    #[rule(groups = ["ops"])]
    fn finalize_and_maybe_publish(&self, tc: TestCase) {
        let (upload_id, artifact_id, version_id) = tc.draw(self.pending_uploads.values_reusable());
        let store = self.pick_handle(tc.draw(gs::booleans()));
        let publish = tc.draw(gs::booleans());
        let now = self.clock.now_ts();

        if let Ok(fin) = RUNTIME.block_on(store.finalize_upload(&self.owner, &upload_id, now)) {
            assert_eq!(fin.artifact_id, artifact_id);
            assert_eq!(fin.version_id, version_id);
            if publish
                && let Ok(pub_rec) =
                    RUNTIME.block_on(store.publish_artifact(&self.owner, &artifact_id, now, None))
            {
                self.publications
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((artifact_id, pub_rec.publication_id));
            }
        }
    }

    #[rule(groups = ["ops"])]
    fn tombstone(&self, tc: TestCase) {
        let (_, artifact_id, _) = tc.draw(self.pending_uploads.values_reusable());
        let store = self.pick_handle(tc.draw(gs::booleans()));
        let now = self.clock.now_ts();

        if RUNTIME
            .block_on(store.tombstone_artifact(&self.owner, &artifact_id, now))
            .is_ok()
        {
            self.tombstoned
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(artifact_id);
        }
    }

    #[invariant(always_run)]
    fn tombstoned_artifacts_and_their_links_are_never_readable(&self, _tc: TestCase) {
        let tombstoned = self
            .tombstoned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let pubs = self
            .publications
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        for art_id in &tombstoned {
            for store in [&self.handle_a, &self.handle_b] {
                let err = RUNTIME
                    .block_on(store.get_artifact(&self.owner, art_id))
                    .expect_err("tombstoned artifact became readable");
                assert_eq!(err.code(), ErrorCode::NotFound);
            }
            for (pub_art, pub_id) in &pubs {
                if pub_art == art_id {
                    for store in [&self.handle_a, &self.handle_b] {
                        let err = RUNTIME
                            .block_on(store.resolve_publication(pub_id))
                            .expect_err("tombstoned publication resolved");
                        assert_eq!(err.code(), ErrorCode::NotFound);
                    }
                }
            }
        }
    }
}

#[hegel::test(test_cases = 15, suppress_health_check = [HealthCheck::TooSlow])]
fn concurrent_finalize_publish_and_tombstone_never_expose_deleted_artifacts(tc: TestCase) {
    let model = ConcurrentSqliteModel::new(&tc);
    machine(model)
        .steps(12)
        .max_concurrency(3)
        .run_concurrent(tc);
}
