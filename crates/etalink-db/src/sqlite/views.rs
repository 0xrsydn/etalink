//! View counts of public links.
//!
//! The public viewer counts opens in memory and adds them here in batches, one
//! row per publication and UTC day (migration 0009). The rows hold counts and
//! one time only: no address, user agent, or visitor hash is ever stored.

use etalink_core::{
    ArtifactId, ArtifactViews, DailyViews, Error, MAX_VIEW_DAYS, Principal, Scope, Timestamp,
    ViewTotals,
};
use sqlx::{Row, SqliteConnection};

use crate::store::ViewTally;

use super::artifacts::readable_artifact;
use super::{SqliteMetadataStore, error::map_db_error, stored};

/// Seconds in a UTC day.
const DAY_SECONDS: i64 = 86_400;

/// Adds every tally in one transaction.
pub(crate) async fn record_publication_views(
    store: &SqliteMetadataStore,
    tallies: &[ViewTally],
) -> Result<(), Error> {
    if tallies.is_empty() {
        return Ok(());
    }
    for tally in tallies {
        if tally.day.unix_seconds().rem_euclid(DAY_SECONDS) != 0 {
            return Err(Error::Internal(
                "a view tally day is not 00:00 UTC".to_owned(),
            ));
        }
    }
    let mut transaction = store.begin_write().await?;
    for tally in tallies {
        // The SELECT adds the row only while the publication exists and its
        // artifact has no tombstone. `MAX` of two values is NULL when either
        // is, hence the `COALESCE` pair.
        sqlx::query(
            "INSERT INTO publication_views \
                 (publication_id, day, views, visitors, previews, last_viewed_at) \
             SELECT p.publication_id, ?2, ?3, ?4, ?5, ?6 FROM publications p \
             WHERE p.publication_id = ?1 \
               AND NOT EXISTS (SELECT 1 FROM tombstones t WHERE t.artifact_id = p.artifact_id) \
             ON CONFLICT (publication_id, day) DO UPDATE SET \
                 views = views + excluded.views, \
                 visitors = visitors + excluded.visitors, \
                 previews = previews + excluded.previews, \
                 last_viewed_at = MAX(COALESCE(last_viewed_at, excluded.last_viewed_at), \
                                      COALESCE(excluded.last_viewed_at, last_viewed_at))",
        )
        .bind(tally.publication_id.as_str())
        .bind(tally.day.unix_seconds())
        .bind(count(tally.views)?)
        .bind(count(tally.visitors)?)
        .bind(count(tally.previews)?)
        .bind(tally.last_viewed_at.map(Timestamp::unix_seconds))
        .execute(&mut *transaction)
        .await
        .map_err(map_db_error)?;
    }
    transaction.commit().await.map_err(map_db_error)
}

/// Totals per artifact, for the artifacts of the caller's namespace.
pub(crate) async fn artifact_view_totals(
    store: &SqliteMetadataStore,
    principal: &Principal,
    artifact_ids: &[ArtifactId],
) -> Result<Vec<(ArtifactId, ViewTotals)>, Error> {
    let mut connection = store.read().await?;
    let namespace = store
        .authorize(&mut connection, principal, Scope::ReadPrivate)
        .await?;
    if artifact_ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = vec!["?"; artifact_ids.len()].join(", ");
    let sql = format!(
        "SELECT p.artifact_id, SUM(v.views) AS views, SUM(v.visitors) AS visitors, \
                SUM(v.previews) AS previews, MAX(v.last_viewed_at) AS last_viewed_at \
         FROM publication_views v \
         JOIN publications p ON p.publication_id = v.publication_id \
         JOIN artifacts a ON a.artifact_id = p.artifact_id \
         WHERE a.namespace = ? AND p.artifact_id IN ({placeholders}) \
         GROUP BY p.artifact_id"
    );
    let mut query = sqlx::query(&sql).bind(namespace.as_str());
    for artifact_id in artifact_ids {
        query = query.bind(artifact_id.as_str());
    }
    let rows = query
        .fetch_all(&mut *connection)
        .await
        .map_err(map_db_error)?;
    let mut totals = Vec::with_capacity(rows.len());
    for row in &rows {
        let artifact_id: String = row.try_get("artifact_id").map_err(map_db_error)?;
        totals.push((
            stored(ArtifactId::parse(&artifact_id), "artifact identifier")?,
            totals_from(row)?,
        ));
    }
    Ok(totals)
}

/// Totals and the newest days of one readable artifact.
pub(crate) async fn artifact_views(
    store: &SqliteMetadataStore,
    principal: &Principal,
    artifact_id: &ArtifactId,
) -> Result<ArtifactViews, Error> {
    let mut connection = store.read().await?;
    let now = store.clock().now()?;
    let namespace = store
        .authorize(&mut connection, principal, Scope::ReadPrivate)
        .await?;
    readable_artifact(&mut connection, &namespace, artifact_id, now).await?;
    let row = sqlx::query(
        "SELECT COALESCE(SUM(v.views), 0) AS views, COALESCE(SUM(v.visitors), 0) AS visitors, \
                COALESCE(SUM(v.previews), 0) AS previews, MAX(v.last_viewed_at) AS last_viewed_at \
         FROM publication_views v \
         JOIN publications p ON p.publication_id = v.publication_id \
         WHERE p.artifact_id = ?",
    )
    .bind(artifact_id.as_str())
    .fetch_one(&mut *connection)
    .await
    .map_err(map_db_error)?;
    let totals = totals_from(&row)?;
    let days = daily(&mut connection, artifact_id).await?;
    Ok(ArtifactViews {
        artifact_id: artifact_id.clone(),
        totals,
        days,
    })
}

/// The newest [`MAX_VIEW_DAYS`] days with a counted open, newest first.
async fn daily(
    connection: &mut SqliteConnection,
    artifact_id: &ArtifactId,
) -> Result<Vec<DailyViews>, Error> {
    let rows = sqlx::query(
        "SELECT v.day, SUM(v.views) AS views, SUM(v.visitors) AS visitors, \
                SUM(v.previews) AS previews \
         FROM publication_views v \
         JOIN publications p ON p.publication_id = v.publication_id \
         WHERE p.artifact_id = ? \
         GROUP BY v.day ORDER BY v.day DESC LIMIT ?",
    )
    .bind(artifact_id.as_str())
    .bind(i64::from(MAX_VIEW_DAYS))
    .fetch_all(&mut *connection)
    .await
    .map_err(map_db_error)?;
    let mut days = Vec::with_capacity(rows.len());
    for row in &rows {
        let day: i64 = row.try_get("day").map_err(map_db_error)?;
        days.push(DailyViews {
            day: stored(Timestamp::from_unix_seconds(day), "view day")?,
            views: stored_count(row, "views")?,
            visitors: stored_count(row, "visitors")?,
            previews: stored_count(row, "previews")?,
        });
    }
    Ok(days)
}

/// Removes the view rows of every publication of an artifact, inside the
/// transaction that records its tombstone.
pub(crate) async fn delete_artifact_views(
    connection: &mut SqliteConnection,
    artifact_id: &str,
) -> Result<(), Error> {
    sqlx::query(
        "DELETE FROM publication_views WHERE publication_id IN \
         (SELECT publication_id FROM publications WHERE artifact_id = ?)",
    )
    .bind(artifact_id)
    .execute(&mut *connection)
    .await
    .map_err(map_db_error)?;
    Ok(())
}

fn totals_from(row: &sqlx::sqlite::SqliteRow) -> Result<ViewTotals, Error> {
    let last_viewed_at: Option<i64> = row.try_get("last_viewed_at").map_err(map_db_error)?;
    Ok(ViewTotals {
        views: stored_count(row, "views")?,
        visitors: stored_count(row, "visitors")?,
        previews: stored_count(row, "previews")?,
        last_viewed_at: last_viewed_at
            .map(|seconds| stored(Timestamp::from_unix_seconds(seconds), "last view time"))
            .transpose()?,
    })
}

fn stored_count(row: &sqlx::sqlite::SqliteRow, column: &str) -> Result<u64, Error> {
    let value: i64 = row.try_get(column).map_err(map_db_error)?;
    u64::try_from(value).map_err(|_| Error::Internal("a stored view count is negative".to_owned()))
}

fn count(value: u64) -> Result<i64, Error> {
    i64::try_from(value).map_err(|_| Error::Internal("a view count is too large".to_owned()))
}
