//! Metadata and policy storage for the Etalink prototype.
//!
//! Task B2 implements the [`MetadataStore`] interface from [`store`] with SQLite
//! migrations behind [`SqliteMetadataStore`]: scoped credential checks,
//! namespace boundaries, upload reservations, immutable finalization,
//! idempotency, tombstones, and metadata-selected upload/tombstone cleanup.
//!
//! Rules the interface encodes:
//!
//! - Every method that takes a [`Principal`](etalink_core::Principal) scopes its
//!   reads and writes to the namespace recorded for that credential, and reports
//!   a resource in another namespace as [`etalink_core::Error::NotFound`].
//! - Operations are fail-closed: an unexpected state is an error, never a
//!   half-applied change, and never a permissive default.
//! - A file replacement is ordered so that no committed inventory can describe
//!   bytes that are gone: `prepare_stored_file` approves the type and clears the
//!   previous record before the caller publishes the new object, and
//!   `record_stored_file` records the new length and digest afterwards. A
//!   transfer that never completes leaves the reservation incomplete, so
//!   finalization refuses it instead of committing the replaced digest.
//! - Media types enter the store from the caller — the server's inspection of the
//!   stored bytes, or `application/octet-stream` for a `file` artifact — and are
//!   validated against task B1's per-kind allowlist and entrypoint rule before a
//!   version commits. The store never derives one from a path or an extension.
//! - Reservation admission charges the credential's cumulative byte quota with
//!   the declared bytes of its pending reservations plus the committed bytes of
//!   its live versions, and decides it in the same transaction that records the
//!   reservation.
//! - Publications make one committed version publicly readable through an
//!   unguessable `pub_…` identifier. Creating or withdrawing one requires
//!   `publish_public`; a tombstone withdraws them and denies public reads.
//!   Share Grants are deliberately absent, and no stored credential implies
//!   that authority.
//!
//! Credential provisioning is an out-of-band operator action, not an API route:
//! the operator generates a secret with
//! [`generate_credential_secret`], registers it with
//! [`SqliteMetadataStore::insert_credential`], and hands the plaintext to the
//! client. Only the digest is stored, so a lost secret can be replaced but never
//! recovered. The server never mints credentials over HTTP.
//!
//! The bootstrap adapter [`UnimplementedMetadataStore`] remains available: it
//! fails every call with `Error::Unsupported`. It authenticates nobody and
//! enforces nothing, and must never be described as authorization.

#![forbid(unsafe_code)]

pub mod sqlite;
pub mod store;
pub mod unimplemented;

pub use sqlite::secrets::generate_credential_secret;
pub use sqlite::{Clock, CredentialRecord, MAX_CLEANUP_BATCH, SqliteMetadataStore, SystemClock};
pub use store::{
    BeginUpload, CleanupCandidate, ListedArtifact, ListedPublication, MetadataStore, Publication,
    ResolvedPublication, TombstoneCleanupCandidate, UploadFileTarget, ViewTally,
};
pub use unimplemented::UnimplementedMetadataStore;
