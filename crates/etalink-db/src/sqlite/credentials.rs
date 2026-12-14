//! Credential provisioning and authentication.
//!
//! Provisioning is an out-of-band operator action: it is a method on
//! [`SqliteMetadataStore`], not an API route, and the server never exposes it
//! over HTTP. Nothing in this module can mint a credential for a client.
//!
//! Only the SHA-256 digest of a secret is stored. Verification computes the
//! digest of the presented secret, looks the row up by that digest, and compares
//! the two digests without an early exit. `expires_at` and `revoked_at` are
//! enforced on every call to `authenticate` and on every scoped operation, so a
//! credential revoked after a previous request is rejected by the next one.

use std::sync::Mutex;

use etalink_core::{CredentialId, CredentialSecret, Error, Namespace, Principal, Scope, Timestamp};
use sqlx::{Row, SqliteConnection};

use super::secrets::{MIN_SECRET_BYTES, constant_time_eq, hash_secret};
use super::{
    AuditEvent, SqliteMetadataStore, as_byte_count, as_sql_integer, audit, error::map_db_error,
    parse_scope, stored,
};

/// One registered credential as an operator lists it. It holds neither the
/// secret nor its digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialRecord {
    /// The credential's identifier.
    pub credential_id: CredentialId,
    /// The namespace it acts in.
    pub namespace: Namespace,
    /// Its scopes, in their stored order.
    pub scopes: Vec<Scope>,
    /// When it was registered.
    pub created_at: Timestamp,
    /// When it stops authenticating, if it was given an expiry.
    pub expires_at: Option<Timestamp>,
    /// When it was revoked, if it was.
    pub revoked_at: Option<Timestamp>,
    /// Its cumulative byte quota, if it has one.
    pub max_total_bytes: Option<u64>,
}

/// Verifies a presented secret and returns the principal it belongs to.
///
/// An unknown, expired, and revoked credential are indistinguishable: all three
/// return [`Error::Unauthorized`] with no message and no detail.
pub(crate) async fn authenticate(
    store: &SqliteMetadataStore,
    secret: &CredentialSecret,
) -> Result<Principal, Error> {
    let now = store.clock().now()?;
    let digest = hash_secret(secret);
    let mut connection = store.read().await?;

    let row = sqlx::query(
        "SELECT credential_id, namespace, secret_hash, expires_at, revoked_at \
         FROM credentials WHERE secret_hash = ?",
    )
    .bind(&digest)
    .fetch_optional(&mut *connection)
    .await
    .map_err(map_db_error)?;

    let Some(row) = row else {
        reject_authentication(store, &mut connection, now).await;
        return Err(Error::Unauthorized);
    };
    let stored_hash: String = row.try_get("secret_hash").map_err(map_db_error)?;
    let revoked: Option<i64> = row.try_get("revoked_at").map_err(map_db_error)?;
    let expires: Option<i64> = row.try_get("expires_at").map_err(map_db_error)?;
    let expired = expires.is_some_and(|expires| expires <= now.unix_seconds());
    if !constant_time_eq(&stored_hash, &digest) || revoked.is_some() || expired {
        reject_authentication(store, &mut connection, now).await;
        return Err(Error::Unauthorized);
    }

    let credential_id: String = row.try_get("credential_id").map_err(map_db_error)?;
    let credential_id = stored(CredentialId::parse(&credential_id), "credential identifier")?;
    let namespace: String = row.try_get("namespace").map_err(map_db_error)?;
    let namespace = stored(Namespace::parse(&namespace), "credential namespace")?;
    let scopes = load_scopes(&mut connection, &credential_id).await?;
    Ok(Principal {
        credential_id,
        namespace,
        scopes,
    })
}

/// The cumulative byte quota of one credential and the bytes it currently holds.
///
/// `reserved` is the declared byte total of the credential's pending
/// reservations; `retained` is the committed byte total of its versions whose
/// artifact is not tombstoned. Tombstoning an artifact releases its bytes, which
/// mirrors deletion; object deletion itself remains the cleanup worker's
/// business, so a tombstoned artifact's bytes are no longer charged to the
/// credential before its objects have been removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CredentialBytes {
    quota: Option<u64>,
    reserved: u64,
    retained: u64,
}

impl CredentialBytes {
    /// The configured quota, when the credential has one.
    pub(crate) fn quota(&self) -> Option<u64> {
        self.quota
    }

    /// Declared bytes of the pending reservations.
    pub(crate) fn reserved(&self) -> u64 {
        self.reserved
    }

    /// Committed bytes of the live versions.
    pub(crate) fn retained(&self) -> u64 {
        self.retained
    }
}

/// Reads the credential's byte quota and current `reserved`/`retained` bytes.
///
/// `retained` counts committed versions of artifacts that are not deleted at
/// `now`: an artifact past its scheduled deletion releases its bytes on the
/// scheduled second, as an explicit deletion does, not when `cleanup` runs.
///
/// All three values are read in the caller's transaction, so an admission
/// decision cannot race a concurrent reservation or finalization. A stored quota
/// or sum that is negative or does not fit is an internal state error, never a
/// permissive default.
pub(crate) async fn credential_bytes(
    connection: &mut SqliteConnection,
    credential_id: &CredentialId,
    now: Timestamp,
) -> Result<CredentialBytes, Error> {
    let row = sqlx::query(
        "SELECT \
           (SELECT max_total_bytes FROM credentials WHERE credential_id = ?) AS quota, \
           (SELECT COALESCE(SUM(f.declared_size_bytes), 0) \
              FROM upload_files f JOIN uploads u1 ON u1.upload_id = f.upload_id \
             WHERE u1.credential_id = ? AND u1.state = 'pending') AS reserved, \
           (SELECT COALESCE(SUM(vf.size_bytes), 0) \
              FROM version_files vf \
              JOIN versions v ON v.version_id = vf.version_id \
              JOIN uploads u2 ON u2.upload_id = v.upload_id \
             WHERE u2.credential_id = ? \
               AND NOT EXISTS (SELECT 1 FROM tombstones t WHERE t.artifact_id = v.artifact_id) \
               AND NOT EXISTS (SELECT 1 FROM artifacts a WHERE a.artifact_id = v.artifact_id \
                               AND a.delete_after IS NOT NULL AND a.delete_after <= ?)) \
             AS retained",
    )
    .bind(credential_id.as_str())
    .bind(credential_id.as_str())
    .bind(credential_id.as_str())
    .bind(now.unix_seconds())
    .fetch_one(&mut *connection)
    .await
    .map_err(map_db_error)?;

    let quota: Option<i64> = row.try_get("quota").map_err(map_db_error)?;
    let reserved: i64 = row.try_get("reserved").map_err(map_db_error)?;
    let retained: i64 = row.try_get("retained").map_err(map_db_error)?;
    Ok(CredentialBytes {
        quota: quota
            .map(|value| as_byte_count(value, "credential byte quota"))
            .transpose()?,
        reserved: as_byte_count(reserved, "reserved bytes")?,
        retained: as_byte_count(retained, "retained bytes")?,
    })
}

/// Failed-authentication audit rows allowed per [`AUTH_FAILURE_WINDOW_SECONDS`].
///
/// A rejected token is the one request an unauthenticated caller can repeat
/// without limit, and each one would otherwise append a row. The cap keeps the
/// audit table growing by at most this many rows per window however many bad
/// tokens arrive; a fixed window can admit up to twice the cap across a window
/// boundary.
pub(crate) const AUTH_FAILURE_AUDIT_CAP: u32 = 512;

/// Length of the window the failed-authentication audit cap applies to.
pub(crate) const AUTH_FAILURE_WINDOW_SECONDS: i64 = 60;

/// Fixed-window budget for failed-authentication audit rows.
///
/// Its state is one window start and one counter, whatever the number of
/// attempts, so it cannot grow with attacker input. It never looks at the
/// presented secret and its decision is invisible to the caller: a row that is
/// dropped changes nothing in the response.
#[derive(Debug)]
pub(crate) struct AuthFailureAuditBudget {
    window: Mutex<AuthFailureWindow>,
}

#[derive(Debug, Clone, Copy)]
struct AuthFailureWindow {
    started_at: i64,
    recorded: u32,
}

impl AuthFailureAuditBudget {
    pub(crate) const fn new() -> Self {
        Self {
            window: Mutex::new(AuthFailureWindow {
                started_at: i64::MIN,
                recorded: 0,
            }),
        }
    }

    /// Claims one row for the window containing `now`; false when it is spent.
    ///
    /// A clock that moves backwards stays in the current window rather than
    /// opening a new one, so it cannot refill the budget.
    pub(crate) fn try_claim(&self, now: Timestamp) -> bool {
        let now = now.unix_seconds();
        // The guarded section is a few integer operations and never panics, but a
        // poisoned lock must still not turn a failed login into a different
        // response, so the state is used as it was left.
        let mut window = self
            .window
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if now.saturating_sub(window.started_at) >= AUTH_FAILURE_WINDOW_SECONDS {
            *window = AuthFailureWindow {
                started_at: now,
                recorded: 0,
            };
        }
        if window.recorded >= AUTH_FAILURE_AUDIT_CAP {
            return false;
        }
        window.recorded += 1;
        true
    }
}

/// Records a failed authentication attempt.
///
/// The row never identifies the presented value, not even by digest: an unknown
/// secret must not leave material behind that an attacker could use. Failing to
/// append the row, or skipping it because the window's budget is spent, must not
/// change the response — the credential is still rejected, silently.
async fn reject_authentication(
    store: &SqliteMetadataStore,
    connection: &mut SqliteConnection,
    now: Timestamp,
) {
    if !store.auth_failure_audit.try_claim(now) {
        return;
    }
    let _ = audit(
        connection,
        AuditEvent {
            at: now,
            action: "authentication",
            outcome: "denied",
            actor_credential_id: None,
            namespace: None,
            subject: None,
            detail: None,
        },
    )
    .await;
}

/// The scopes recorded for a credential, in a stable order.
pub(crate) async fn load_scopes(
    connection: &mut SqliteConnection,
    credential_id: &CredentialId,
) -> Result<Vec<Scope>, Error> {
    let stored_scopes: Vec<String> = sqlx::query_scalar(
        "SELECT scope FROM credential_scopes WHERE credential_id = ? ORDER BY scope",
    )
    .bind(credential_id.as_str())
    .fetch_all(&mut *connection)
    .await
    .map_err(map_db_error)?;
    stored_scopes
        .iter()
        .map(|scope| super::parse_scope(scope))
        .collect()
}

impl SqliteMetadataStore {
    /// Every registered credential, oldest first, revoked and expired ones
    /// included. An operator action, like [`Self::insert_credential`]; it is
    /// never exposed over HTTP.
    pub async fn list_credentials(&self) -> Result<Vec<CredentialRecord>, Error> {
        let mut connection = self.read().await?;
        let rows = sqlx::query(
            "SELECT credential_id, namespace, created_at, expires_at, revoked_at, \
             max_total_bytes FROM credentials ORDER BY created_at, credential_id",
        )
        .fetch_all(&mut *connection)
        .await
        .map_err(map_db_error)?;
        let scope_rows = sqlx::query(
            "SELECT credential_id, scope FROM credential_scopes ORDER BY credential_id, scope",
        )
        .fetch_all(&mut *connection)
        .await
        .map_err(map_db_error)?;
        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            let id: String = row.try_get("credential_id").map_err(map_db_error)?;
            let namespace: String = row.try_get("namespace").map_err(map_db_error)?;
            let timestamp =
                |seconds: i64| stored(Timestamp::from_unix_seconds(seconds), "timestamp");
            let optional = |seconds: Option<i64>| seconds.map(timestamp).transpose();
            let mut scopes = Vec::new();
            for scope_row in &scope_rows {
                let owner: String = scope_row.try_get("credential_id").map_err(map_db_error)?;
                if owner == id {
                    let text: String = scope_row.try_get("scope").map_err(map_db_error)?;
                    scopes.push(parse_scope(&text)?);
                }
            }
            records.push(CredentialRecord {
                credential_id: stored(CredentialId::parse(&id), "credential identifier")?,
                namespace: stored(Namespace::parse(&namespace), "credential namespace")?,
                scopes,
                created_at: timestamp(row.try_get("created_at").map_err(map_db_error)?)?,
                expires_at: optional(row.try_get("expires_at").map_err(map_db_error)?)?,
                revoked_at: optional(row.try_get("revoked_at").map_err(map_db_error)?)?,
                max_total_bytes: row
                    .try_get::<Option<i64>, _>("max_total_bytes")
                    .map_err(map_db_error)?
                    .map(|quota| as_byte_count(quota, "credential byte quota"))
                    .transpose()?,
            });
        }
        Ok(records)
    }

    /// The identifier of the credential registered with `secret`, revoked or
    /// expired ones included; `None` when no credential holds it.
    pub async fn credential_for_secret(
        &self,
        secret: &CredentialSecret,
    ) -> Result<Option<CredentialId>, Error> {
        let mut connection = self.read().await?;
        let id: Option<String> =
            sqlx::query_scalar("SELECT credential_id FROM credentials WHERE secret_hash = ?")
                .bind(hash_secret(secret))
                .fetch_optional(&mut *connection)
                .await
                .map_err(map_db_error)?;
        id.map(|id| stored(CredentialId::parse(&id), "credential identifier"))
            .transpose()
    }

    /// Registers a publisher credential and returns its identifier.
    ///
    /// The caller keeps the plaintext secret; only its SHA-256 digest is stored,
    /// so a lost secret can only be replaced, never recovered. The secret must
    /// carry at least 256 bits of material (32 bytes), which
    /// [`generate_credential_secret`](super::secrets::generate_credential_secret)
    /// satisfies; a shorter value is refused so provisioning cannot register a
    /// guessable secret. Registering a secret that is already registered fails
    /// with [`Error::Conflict`]; a credential secret is never silently shared.
    ///
    /// `scopes` must not be empty and must not repeat a scope. `share`,
    /// `publish_public`, and `revoke` are reserved: they may be recorded for a
    /// later wave, and no operation in this build consults them. `expires_at` is
    /// enforced on every authentication, so an expiry at or before the current
    /// time is refused here.
    ///
    /// `max_total_bytes` records this credential's cumulative byte quota: the
    /// declared bytes of its pending reservations plus the committed bytes of its
    /// live versions must stay within it, or a new reservation fails with
    /// [`Error::LimitExceeded`]. `None` records no cumulative quota, so
    /// provisioning a credential without one is a deliberate choice; zero is
    /// refused as contradictory.
    ///
    /// This is an operator action performed on the metadata store itself. It is
    /// never exposed over HTTP, and no route may mint credentials.
    pub async fn insert_credential(
        &self,
        namespace: &Namespace,
        scopes: &[Scope],
        expires_at: Option<Timestamp>,
        max_total_bytes: Option<u64>,
        secret: &CredentialSecret,
    ) -> Result<CredentialId, Error> {
        if scopes.is_empty() {
            return Err(Error::InvalidRequest(
                "a credential must hold at least one scope".to_owned(),
            ));
        }
        if secret.expose_secret().len() < MIN_SECRET_BYTES {
            return Err(Error::InvalidRequest(format!(
                "a credential secret must carry at least {MIN_SECRET_BYTES} bytes of material"
            )));
        }
        let mut unique: Vec<Scope> = scopes.to_vec();
        unique.sort_unstable();
        unique.dedup();
        if unique.len() != scopes.len() {
            return Err(Error::InvalidRequest(
                "a credential scope must not be repeated".to_owned(),
            ));
        }

        let now = self.clock().now()?;
        if expires_at.is_some_and(|expires_at| expires_at <= now) {
            return Err(Error::InvalidRequest(
                "credential expiry must be after the current time".to_owned(),
            ));
        }
        if max_total_bytes == Some(0) {
            return Err(Error::InvalidRequest(
                "a credential byte quota must be greater than zero".to_owned(),
            ));
        }

        let mut transaction = self.begin_write().await?;
        let credential_id = CredentialId::generate()?;
        let digest = hash_secret(secret);
        let inserted = sqlx::query(
            "INSERT INTO credentials \
             (credential_id, namespace, secret_hash, created_at, expires_at, revoked_at, \
              max_total_bytes) \
             VALUES (?, ?, ?, ?, ?, NULL, ?)",
        )
        .bind(credential_id.as_str())
        .bind(namespace.as_str())
        .bind(&digest)
        .bind(now.unix_seconds())
        .bind(expires_at.map(Timestamp::unix_seconds))
        .bind(
            max_total_bytes
                .map(|quota| as_sql_integer(quota, "credential byte quota"))
                .transpose()?,
        )
        .execute(&mut *transaction)
        .await;
        match inserted {
            Ok(result) if result.rows_affected() == 1 => {}
            Ok(_) => {
                return Err(Error::Internal(
                    "credential registration did not commit".to_owned(),
                ));
            }
            Err(error) if is_unique_violation(&error) => {
                let existing: Option<String> = sqlx::query_scalar(
                    "SELECT credential_id FROM credentials WHERE secret_hash = ?",
                )
                .bind(&digest)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(map_db_error)?;
                return Err(if existing.is_some() {
                    Error::Conflict(
                        "a credential with this secret is already registered".to_owned(),
                    )
                } else {
                    Error::Internal("credential identifier collision".to_owned())
                });
            }
            Err(error) => return Err(map_db_error(error)),
        }

        for scope in &unique {
            sqlx::query("INSERT INTO credential_scopes (credential_id, scope) VALUES (?, ?)")
                .bind(credential_id.as_str())
                .bind(scope.as_str())
                .execute(&mut *transaction)
                .await
                .map_err(map_db_error)?;
        }
        audit(
            &mut transaction,
            AuditEvent {
                at: now,
                action: "credential_created",
                outcome: "allowed",
                actor_credential_id: Some(&credential_id),
                namespace: Some(namespace),
                subject: None,
                detail: None,
            },
        )
        .await?;
        transaction.commit().await.map_err(map_db_error)?;
        Ok(credential_id)
    }

    /// Revokes a credential. Idempotent: the first revocation time is kept.
    ///
    /// The next authentication and every scoped operation reject the credential;
    /// no authorization result is cached anywhere.
    pub async fn revoke_credential(
        &self,
        credential_id: &CredentialId,
        revoked_at: Timestamp,
    ) -> Result<(), Error> {
        let mut transaction = self.begin_write().await?;
        let updated = sqlx::query(
            "UPDATE credentials SET revoked_at = COALESCE(revoked_at, ?) WHERE credential_id = ?",
        )
        .bind(revoked_at.unix_seconds())
        .bind(credential_id.as_str())
        .execute(&mut *transaction)
        .await
        .map_err(map_db_error)?;
        if updated.rows_affected() == 0 {
            return Err(Error::NotFound);
        }
        let namespace: String =
            sqlx::query_scalar("SELECT namespace FROM credentials WHERE credential_id = ?")
                .bind(credential_id.as_str())
                .fetch_one(&mut *transaction)
                .await
                .map_err(map_db_error)?;
        let namespace = stored(Namespace::parse(&namespace), "credential namespace")?;
        audit(
            &mut transaction,
            AuditEvent {
                at: revoked_at,
                action: "credential_revoked",
                outcome: "allowed",
                actor_credential_id: Some(credential_id),
                namespace: Some(&namespace),
                subject: None,
                detail: None,
            },
        )
        .await?;
        transaction.commit().await.map_err(map_db_error)
    }
}

/// True when SQLite rejected a statement because of a unique constraint.
fn is_unique_violation(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::from_unix_seconds(seconds).unwrap()
    }

    #[test]
    fn the_budget_allows_the_cap_per_window_and_then_refills() {
        let budget = AuthFailureAuditBudget::new();
        for _ in 0..AUTH_FAILURE_AUDIT_CAP {
            assert!(budget.try_claim(at(1_000)));
        }
        assert!(!budget.try_claim(at(1_000)));
        assert!(!budget.try_claim(at(1_000 + AUTH_FAILURE_WINDOW_SECONDS - 1)));
        assert!(budget.try_claim(at(1_000 + AUTH_FAILURE_WINDOW_SECONDS)));
    }

    #[test]
    fn a_clock_that_moves_backwards_does_not_refill_the_budget() {
        let budget = AuthFailureAuditBudget::new();
        for _ in 0..AUTH_FAILURE_AUDIT_CAP {
            assert!(budget.try_claim(at(1_000)));
        }
        assert!(!budget.try_claim(at(10)));
    }
}
