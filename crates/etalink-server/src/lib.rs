//! Private Etalink server.
//!
//! The binary listener, provisioning command, and offline cleanup command all
//! take a non-blocking exclusive advisory lock on the data directory before
//! opening SQLite or storage. Cleanup is bounded, filesystem-only, and uses
//! authoritative metadata candidates; it does not drain the database or scan
//! delete keys from an incomplete reference snapshot.
//!
//! This crate implements the private API described by `docs/API_CONTRACT.md`
//! behind the `etalink-db` and `etalink-store` interfaces, and an optional
//! public read-only viewer for published versions. The private listener binds
//! loopback or a tailnet address. The public listener binds loopback behind a
//! TLS reverse proxy and serves every file inside a sandboxing content security
//! policy. There is no browser authentication and no share grant.
//!
//! What this crate is responsible for:
//!
//! - **Authorization before every read.** Each route authenticates the presented
//!   credential, requires the route's scope, and only then parses a parameter,
//!   reads metadata, or touches bytes — including `HEAD`, range, and conditional
//!   requests. Namespace scoping and existence hiding come from the metadata
//!   store, so there is exactly one layer that decides what a resource is.
//! - **Transport bounds.** Body length, declared file length, transfer duration,
//!   and byte ranges are enforced while bytes arrive; `Content-Length` is never
//!   the limit. Whole files and bundles are never buffered.
//! - **Server-approved media types.** The type recorded with a stored file comes
//!   from inspecting the bytes the server received, never from the declared path,
//!   its extension, or a client-supplied value. The metadata store is the single
//!   policy layer that decides whether a type may be recorded for the
//!   reservation's artifact kind.
//! - **Replacements fail closed.** A `PUT` that replaces a file approves the
//!   media type and has the store clear the previous record before it publishes
//!   the new object, and records the new length and digest after the publication.
//!   A refused or incomplete replacement therefore leaves the reservation
//!   incomplete and finalization refuses it, rather than committing the replaced
//!   digest and type against bytes that are no longer there.
//! - **Explicit failure.** Routes this build does not implement answer
//!   `501 unsupported` with the shared envelope. The share-grant routes never
//!   return a URL, and publishing fails with `unsupported` when no public
//!   listener is configured, so a URL is returned only when it can be served.
//!
//! Passing this crate's tests is not evidence that the service is secure.

#![forbid(unsafe_code)]

mod auth;
pub mod authority;
mod body;
pub mod card;
pub mod data_lock;
mod download;
mod parquet_body;
mod preview;
mod public;
mod request_log;
mod routes;
pub mod serve;
pub mod settings;
pub mod transfer;
mod umami;
mod views;

pub mod config;
pub mod error;
pub mod site_origin;

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use etalink_core::{
    BuildIdentity, Error, FileId, Limits, PresentationProfile, Timestamp, UploadId,
};
use etalink_db::{Clock, MetadataStore, SystemClock};
use etalink_store::ObjectStore;
use tokio::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

pub use authority::Authority;
pub use config::{DEFAULT_BIND_ADDR, PublicConfig, ServerConfig, StorageBackend};
pub use error::{ApiError, ApiResult, status_for};
pub use site_origin::SiteBase;
pub use umami::UmamiConfig;
pub use views::ViewCountConfig;

/// Fixed reservation lock stripes: file transfers of one upload share a stripe,
/// and finalization takes it exclusively.
///
/// A bounded stripe table avoids a lock-map allocation and cleanup path per
/// upload. Unrelated uploads can collide; a finalization then briefly waits for,
/// or holds back, transfers of another upload, but the table never grows with
/// untrusted identifiers.
const UPLOAD_MUTATION_LOCKS: usize = 64;

/// Fixed file lock stripes: one transfer per (upload, file) pair at a time.
///
/// Larger than the reservation table because a client sends several files of
/// one upload at once, and two of its files that share a stripe are
/// transferred one after the other. With eight transfers in flight, two of
/// them share a stripe with a chance of about 3%; the cost is a short wait,
/// never a wrong result.
const UPLOAD_FILE_LOCKS: usize = 1024;

/// What a file transfer holds from its pending-state check until its record.
///
/// The fields are only held, never read: dropping the guard releases the file
/// stripe and then the reservation stripe.
pub(crate) struct FileTransferGuard<'a> {
    _file: MutexGuard<'a, ()>,
    _reservation: RwLockReadGuard<'a, ()>,
}

/// Shared state for every request handler.
///
/// The state owns the two ports, validated limits, the request clock, and a
/// single-process mutation barrier. The barrier keeps finalization of an upload
/// from running while any of its file transfers is in flight, so finalization
/// cannot commit metadata for bytes that an in-flight replacement later
/// overwrites, and it keeps two transfers of the same file from interleaving.
/// Transfers of different files of one upload run concurrently. It holds no
/// authorization result: nothing here may be reused across requests as evidence
/// that a credential is still valid.
#[derive(Clone)]
pub struct AppState {
    metadata: Arc<dyn MetadataStore>,
    objects: Arc<dyn ObjectStore>,
    limits: Limits,
    clock: Arc<dyn Clock>,
    upload_mutations: Arc<[RwLock<()>; UPLOAD_MUTATION_LOCKS]>,
    file_mutations: Arc<[Mutex<()>; UPLOAD_FILE_LOCKS]>,
    /// Normalized public origin, when publications are enabled.
    public_base: Option<Arc<str>>,
    /// The site base, when `[public] site_base_url` is configured: the domain
    /// `direct-v1` publications are served under.
    site_base: Option<Arc<SiteBase>>,
    /// Link-preview cards, when `[public.link_preview]` is configured.
    link_preview: Option<Arc<preview::LinkPreview>>,
    /// Presentation Profiles the configuration enables. Empty: only the
    /// default profile is admitted and served.
    presentation_profiles: Arc<[PresentationProfile]>,
    /// The `Host` values the private router answers. Empty, as in a new state:
    /// it answers none.
    allowed_authorities: Arc<[Authority]>,
    /// View counting, when `[public.view_counts]` is configured.
    view_counter: Option<Arc<views::ViewCounter>>,
}

impl AppState {
    /// Builds state from the given ports and validates the limits.
    ///
    /// Invalid configuration must prevent startup: this returns an error instead
    /// of clamping or defaulting any limit.
    pub fn new(
        metadata: Arc<dyn MetadataStore>,
        objects: Arc<dyn ObjectStore>,
        limits: Limits,
    ) -> Result<Self, Error> {
        Self::with_clock(metadata, objects, limits, Arc::new(SystemClock))
    }

    /// Builds state with an explicit time source.
    ///
    /// The binary uses the system clock. A caller that supplies another clock —
    /// a test that moves time by hand — must give the metadata store the same
    /// one, because reservation and credential expiry are decided by the store:
    /// a handler that stamped requests from a second, disagreeing clock would
    /// make a reservation the store calls expired look pending, or the reverse.
    pub fn with_clock(
        metadata: Arc<dyn MetadataStore>,
        objects: Arc<dyn ObjectStore>,
        limits: Limits,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, Error> {
        limits.validate()?;
        Ok(Self {
            metadata,
            objects,
            limits,
            clock,
            upload_mutations: Arc::new(std::array::from_fn(|_| RwLock::new(()))),
            file_mutations: Arc::new(std::array::from_fn(|_| Mutex::new(()))),
            public_base: None,
            site_base: None,
            link_preview: None,
            presentation_profiles: Arc::from([]),
            allowed_authorities: Arc::from([]),
            view_counter: None,
        })
    }

    /// Enables publications, served under `base_url` (a normalized origin
    /// without a trailing `/`, see [`config::parse_base_url`]).
    #[must_use]
    pub fn with_public_base(mut self, base_url: String) -> Self {
        self.public_base = Some(Arc::from(base_url));
        self
    }

    /// Sets the site base: the public viewer then answers hosts inside that
    /// domain as site origins, and serves a `direct-v1` version only there.
    /// The caller has checked it against the public base
    /// ([`SiteBase::check_separate_from`]). It has an effect only with
    /// [`Self::with_public_base`].
    #[must_use]
    pub fn with_site_base(mut self, site_base: SiteBase) -> Self {
        self.site_base = Some(Arc::new(site_base));
        self
    }

    /// The site base, when one is configured.
    pub fn site_base(&self) -> Option<&Arc<SiteBase>> {
        self.site_base.as_ref()
    }

    /// Turns link previews on: crawlers receive Open Graph tags on the root of
    /// a public link, and `/og/{publicationId}.png` serves a generated card
    /// drawn in `style`. It has an effect only with [`Self::with_public_base`].
    #[must_use]
    pub fn with_link_preview(mut self, style: card::CardStyle) -> Self {
        self.link_preview = Some(Arc::new(preview::LinkPreview::new(style)));
        self
    }

    /// Turns view counts on: the public viewer counts opens of a link's root,
    /// and the private API reports them. It starts a background task, so it
    /// needs a Tokio runtime, and it has an effect only with
    /// [`Self::with_public_base`].
    #[must_use]
    pub fn with_view_counts(mut self, config: &ViewCountConfig) -> Self {
        // Umami files page views under the public host. Without a public base
        // nothing is served, so nothing is counted or forwarded either.
        let hostname = self
            .public_base
            .as_deref()
            .and_then(|base| base.split_once("://"))
            .map_or("", |(_, host)| host)
            .to_owned();
        self.view_counter = Some(Arc::new(views::ViewCounter::start(
            config,
            self.metadata.clone(),
            &hostname,
        )));
        self
    }

    /// True when the server counts views.
    pub fn counts_views(&self) -> bool {
        self.view_counter.is_some()
    }

    /// Writes every view count not yet written and waits for it. Call it at
    /// shutdown; it does nothing when view counts are off.
    pub async fn flush_view_counts(&self) {
        if let Some(counter) = &self.view_counter {
            counter.flush().await;
        }
    }

    pub(crate) fn view_counter(&self) -> Option<&Arc<views::ViewCounter>> {
        self.view_counter.as_ref()
    }

    /// Enables Presentation Profiles. Admission refuses every other profile, and
    /// the public viewer answers `503` for a version whose profile is not here.
    #[must_use]
    pub fn with_presentation_profiles(mut self, profiles: &[PresentationProfile]) -> Self {
        let mut enabled = profiles.to_vec();
        enabled.sort_unstable();
        enabled.dedup();
        self.presentation_profiles = Arc::from(enabled);
        self
    }

    /// Sets the authorities the private router answers: the listener's own
    /// address plus `[server] allowed_authorities`. A state without any
    /// refuses every private request with `403`.
    #[must_use]
    pub fn with_allowed_authorities(mut self, authorities: Vec<Authority>) -> Self {
        let mut allowed = authorities;
        allowed.dedup();
        self.allowed_authorities = Arc::from(allowed);
        self
    }

    /// True when the private router answers requests for `authority`.
    pub(crate) fn authority_allowed(&self, authority: &Authority) -> bool {
        self.allowed_authorities.contains(authority)
    }

    /// The enabled Presentation Profiles, sorted.
    pub fn presentation_profiles(&self) -> &[PresentationProfile] {
        &self.presentation_profiles
    }

    /// True when `profile` is enabled.
    pub fn profile_enabled(&self, profile: PresentationProfile) -> bool {
        self.presentation_profiles.contains(&profile)
    }

    pub(crate) fn link_preview(&self) -> Option<&Arc<preview::LinkPreview>> {
        self.link_preview.as_ref()
    }

    /// The public origin, when publications are enabled.
    pub fn public_base(&self) -> Option<&str> {
        self.public_base.as_deref()
    }

    /// The configured limits.
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// The metadata and policy port.
    pub fn metadata(&self) -> &Arc<dyn MetadataStore> {
        &self.metadata
    }

    /// The object-storage port.
    pub fn objects(&self) -> &Arc<dyn ObjectStore> {
        &self.objects
    }

    /// The current time, for the timestamps a handler passes to the store.
    pub fn now(&self) -> Result<Timestamp, Error> {
        self.clock.now()
    }

    /// Admits one file transfer: the shared side of the upload's reservation
    /// stripe, then the file's own stripe.
    ///
    /// Two invariants follow, and `put_upload_file` relies on both:
    ///
    /// - Finalization takes the reservation stripe exclusively
    ///   ([`Self::lock_upload_commit`]), so it waits until no transfer of the
    ///   upload is between its pending-state check and its record, and no
    ///   transfer starts its check until finalization has committed or failed.
    ///   A transfer admitted after a commit sees a finalized reservation and
    ///   publishes nothing.
    /// - Two transfers of the same file never overlap. Each clears the file's
    ///   record, publishes its object at the same key, and records its digest;
    ///   interleaved, the record of one could describe the bytes of the other.
    ///
    /// Locks are always taken in this order (reservation, then file), and a
    /// holder of a file stripe waits for no other lock, so a file stripe shared
    /// by two uploads cannot deadlock with a finalization. Tokio's locks are
    /// fair: a finalization that waits holds back transfers that arrive after
    /// it, so a steady stream of transfers cannot starve it.
    pub(crate) async fn lock_file_transfer(
        &self,
        upload_id: &UploadId,
        file_id: &FileId,
    ) -> FileTransferGuard<'_> {
        let reservation = self.upload_mutations[stripe(upload_id, UPLOAD_MUTATION_LOCKS)]
            .read()
            .await;
        let file = self.file_mutations[stripe(&(upload_id, file_id), UPLOAD_FILE_LOCKS)]
            .lock()
            .await;
        FileTransferGuard {
            _file: file,
            _reservation: reservation,
        }
    }

    /// Excludes every file transfer of one upload, for finalization.
    pub(crate) async fn lock_upload_commit(
        &self,
        upload_id: &UploadId,
    ) -> RwLockWriteGuard<'_, ()> {
        self.upload_mutations[stripe(upload_id, UPLOAD_MUTATION_LOCKS)]
            .write()
            .await
    }
}

/// The stripe of a lock table of `stripes` entries that `key` maps to.
fn stripe(key: &impl Hash, stripes: usize) -> usize {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    (hasher.finish() % stripes as u64) as usize
}

/// The identity of this server build.
///
/// `revision` is the value of `ETALINK_BUILD_REVISION` at compile time, when
/// it was set and is 7 to 64 lowercase hexadecimal characters, optionally
/// followed by `-dirty`. The Nix package sets it from the flake revision; a
/// plain `cargo build` has none. The version alone is shared by every build.
pub fn build_identity() -> BuildIdentity {
    BuildIdentity {
        name: env!("CARGO_PKG_NAME").to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        revision: option_env!("ETALINK_BUILD_REVISION")
            .filter(|revision| is_revision(revision))
            .map(str::to_owned),
    }
}

/// A source revision: 7 to 64 lowercase hexadecimal characters, optionally
/// followed by `-dirty`.
fn is_revision(text: &str) -> bool {
    let hex = text.strip_suffix("-dirty").unwrap_or(text);
    (7..=64).contains(&hex.len())
        && hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Builds the private router.
///
/// Route shapes follow `docs/API_CONTRACT.md`.
pub fn app(state: AppState) -> axum::Router {
    routes::router(state)
}

/// Builds the public read-only router.
///
/// It serves only versions with an active publication, needs no credential, and
/// shares no route with the private router.
pub fn public_app(state: AppState) -> axum::Router {
    public::router(state)
}

/// The canonical public path of a publication whose link was created with a
/// version titled `title`, relative to the public origin: `/p/{slug}-{publicationId}/`, or
/// `/p/{publicationId}/` when the title has no slug.
pub fn publication_path(title: &str, publication_id: &etalink_core::PublicationId) -> String {
    format!(
        "/p/{}/",
        etalink_core::publication_segment(title, publication_id)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use etalink_db::UnimplementedMetadataStore;
    use etalink_store::UnimplementedObjectStore;

    fn unimplemented_ports() -> (Arc<dyn MetadataStore>, Arc<dyn ObjectStore>) {
        (
            Arc::new(UnimplementedMetadataStore::new()),
            Arc::new(UnimplementedObjectStore::new()),
        )
    }

    #[test]
    fn only_revision_text_is_reported_as_a_revision() {
        for accepted in [
            "d27e00a",
            "d27e00a6071ffbb891e317253a9497fff4f58fa5",
            "d27e00a6071ffbb891e317253a9497fff4f58fa5-dirty",
        ] {
            assert!(is_revision(accepted), "{accepted}");
        }
        for refused in [
            "",
            "d27e00",
            "-dirty",
            "D27E00A6",
            "d27e00a6 ",
            "d27e00a6-clean",
            "main",
            "/home/user/src",
        ] {
            assert!(!is_revision(refused), "{refused}");
        }
    }

    #[test]
    fn invalid_limits_prevent_state_construction() {
        let (metadata, objects) = unimplemented_ports();
        let invalid = Limits {
            max_upload_bytes: 0,
            ..Limits::conservative_defaults()
        };
        let error = AppState::new(metadata, objects, invalid)
            .err()
            .expect("invalid limits were accepted");
        assert_eq!(error.code(), etalink_core::ErrorCode::Unavailable);
    }
}
