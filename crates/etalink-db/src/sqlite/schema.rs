//! Schema version and the migration runner.
//!
//! Migrations are embedded with `include_str!` and applied in order inside one
//! transaction each, so a database is either fully migrated or unchanged. The
//! runner refuses to open a database whose recorded version is newer than this
//! build understands: an older binary must not write through a newer schema.

use sqlx::{Connection, SqliteConnection};

use etalink_core::Error;

use super::error::map_db_error;

/// Migrations in application order: `(version, name, SQL)`.
const MIGRATIONS: &[(i64, &str, &str)] = &[
    (
        1,
        "0001_initial",
        include_str!("../../migrations/0001_initial.sql"),
    ),
    (
        2,
        "0002_tombstone_cleanup",
        include_str!("../../migrations/0002_tombstone_cleanup.sql"),
    ),
    (
        3,
        "0003_publications",
        include_str!("../../migrations/0003_publications.sql"),
    ),
    (
        4,
        "0004_artifact_publications",
        include_str!("../../migrations/0004_artifact_publications.sql"),
    ),
    (
        5,
        "0005_publication_expiry",
        include_str!("../../migrations/0005_publication_expiry.sql"),
    ),
    (
        6,
        "0006_artifact_retention",
        include_str!("../../migrations/0006_artifact_retention.sql"),
    ),
    (
        7,
        "0007_link_preview_fields",
        include_str!("../../migrations/0007_link_preview_fields.sql"),
    ),
    (
        8,
        "0008_presentation_profile",
        include_str!("../../migrations/0008_presentation_profile.sql"),
    ),
    (
        9,
        "0009_publication_views",
        include_str!("../../migrations/0009_publication_views.sql"),
    ),
];

/// The schema version this build writes and accepts.
pub const SCHEMA_VERSION: i64 = 9;

/// Applies every migration this database has not recorded yet.
///
/// A database recorded at a newer version than [`SCHEMA_VERSION`] is refused.
pub(crate) async fn apply(connection: &mut SqliteConnection) -> Result<(), Error> {
    let mut transaction = connection.begin().await.map_err(map_db_error)?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS schema_migrations (\
         version INTEGER PRIMARY KEY, \
         name TEXT NOT NULL, \
         applied_at INTEGER NOT NULL)",
    )
    .execute(&mut *transaction)
    .await
    .map_err(map_db_error)?;

    let recorded: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM schema_migrations ORDER BY version")
            .fetch_all(&mut *transaction)
            .await
            .map_err(map_db_error)?;
    if let Some(newest) = recorded.iter().copied().max()
        && newest > SCHEMA_VERSION
    {
        return Err(Error::Unavailable(format!(
            "metadata database schema version {newest} is newer than the supported version {SCHEMA_VERSION}"
        )));
    }

    let now = etalink_core::Timestamp::now()?.unix_seconds();
    for (version, name, sql) in MIGRATIONS {
        if recorded.contains(version) {
            continue;
        }
        sqlx::raw_sql(sql)
            .execute(&mut *transaction)
            .await
            .map_err(map_db_error)?;
        sqlx::query("INSERT INTO schema_migrations (version, name, applied_at) VALUES (?, ?, ?)")
            .bind(version)
            .bind(name)
            .bind(now)
            .execute(&mut *transaction)
            .await
            .map_err(map_db_error)?;
    }

    transaction.commit().await.map_err(map_db_error)
}
