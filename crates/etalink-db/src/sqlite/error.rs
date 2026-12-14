//! Mapping from `sqlx` failures to the shared error type.

use std::borrow::Cow;

use etalink_core::Error;

/// Message for a unique-constraint violation. It names no table, column, or
/// index: those are schema internals.
const CONFLICT_MESSAGE: &str = "request conflicts with current state";

/// Message for every other unclassified database failure.
const INTERNAL_MESSAGE: &str = "metadata database error";

/// Message when another writer held the database past the wait allowance.
const BUSY_MESSAGE: &str = "metadata database is busy";

/// Message when the database file could not be read or written.
const STORAGE_MESSAGE: &str = "metadata database storage is unavailable";

/// Logs the failure with structured fields only.
///
/// The contract restricts logs to identifiers, codes, and byte counts: an
/// `sqlx` `Display` string may embed a local path, so it is never logged. The
/// fields carry the machine-readable code and constraint name — schema
/// identifiers, which the contract allows.
pub(crate) fn log_database_error(error: &sqlx::Error) {
    let diagnostic = Diagnostic::from(error);
    let constraint = diagnostic.constraint.as_deref().unwrap_or("none");
    // A busy database is the caller's cue to try again, not a fault.
    if diagnostic.class == Class::Busy {
        tracing::warn!(
            kind = diagnostic.kind,
            code = diagnostic.code,
            name = diagnostic.name,
            constraint,
            "metadata database error"
        );
    } else {
        tracing::error!(
            kind = diagnostic.kind,
            code = diagnostic.code,
            name = diagnostic.name,
            constraint,
            "metadata database error"
        );
    }
}

/// What a database failure means for the request that met it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    /// Another writer held the database past the wait allowance.
    Busy,
    /// The database file could not be read or written.
    Storage,
    /// Anything else.
    Other,
}

/// The name and class of an SQLite result code.
///
/// SQLite reports an extended code; its low byte is the primary code, which is
/// what the name and the class follow.
fn sqlite_code(code: &str) -> (&'static str, Class) {
    let Ok(code) = code.parse::<u32>() else {
        return ("none", Class::Other);
    };
    match code & 0xff {
        1 => ("SQLITE_ERROR", Class::Other),
        2 => ("SQLITE_INTERNAL", Class::Other),
        3 => ("SQLITE_PERM", Class::Storage),
        4 => ("SQLITE_ABORT", Class::Other),
        5 => ("SQLITE_BUSY", Class::Busy),
        6 => ("SQLITE_LOCKED", Class::Busy),
        7 => ("SQLITE_NOMEM", Class::Other),
        8 => ("SQLITE_READONLY", Class::Storage),
        9 => ("SQLITE_INTERRUPT", Class::Other),
        10 => ("SQLITE_IOERR", Class::Storage),
        11 => ("SQLITE_CORRUPT", Class::Other),
        13 => ("SQLITE_FULL", Class::Storage),
        14 => ("SQLITE_CANTOPEN", Class::Storage),
        15 => ("SQLITE_PROTOCOL", Class::Busy),
        17 => ("SQLITE_SCHEMA", Class::Other),
        18 => ("SQLITE_TOOBIG", Class::Other),
        19 => ("SQLITE_CONSTRAINT", Class::Other),
        20 => ("SQLITE_MISMATCH", Class::Other),
        21 => ("SQLITE_MISUSE", Class::Other),
        25 => ("SQLITE_RANGE", Class::Other),
        26 => ("SQLITE_NOTADB", Class::Other),
        _ => ("unnamed", Class::Other),
    }
}

/// The log fields a database failure may carry.
///
/// These are identifiers and codes only, per the contract; the `sqlx` `Display`
/// text is deliberately excluded. [`Diagnostic::from`] never reads a message
/// body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Diagnostic {
    kind: &'static str,
    code: String,
    /// The name of the code, so a reader need not look the number up.
    name: &'static str,
    class: Class,
    constraint: Option<String>,
}

impl From<&sqlx::Error> for Diagnostic {
    fn from(error: &sqlx::Error) -> Self {
        let kind = match error {
            sqlx::Error::Database(_) => "database",
            sqlx::Error::PoolClosed => "pool_closed",
            sqlx::Error::PoolTimedOut => "pool_timed_out",
            sqlx::Error::RowNotFound => "row_not_found",
            sqlx::Error::ColumnNotFound(_) => "column_not_found",
            sqlx::Error::ColumnDecode { .. } => "column_decode",
            sqlx::Error::ColumnIndexOutOfBounds { .. } => "column_index_out_of_range",
            sqlx::Error::Io(_) => "io",
            sqlx::Error::Protocol(_) => "protocol",
            sqlx::Error::Decode(_) => "decode",
            sqlx::Error::Configuration(_) => "configuration",
            sqlx::Error::Migrate(_) => "migrate",
            sqlx::Error::WorkerCrashed => "worker_crashed",
            sqlx::Error::InvalidSavePointStatement => "begin_inside_transaction",
            sqlx::Error::BeginFailed => "begin_failed",
            _ => "other",
        };
        let (code, constraint) = match error.as_database_error() {
            Some(database) => (
                database
                    .code()
                    .unwrap_or(Cow::Borrowed("unknown"))
                    .to_string(),
                database.constraint().map(str::to_owned),
            ),
            None => ("none".to_owned(), None),
        };
        let (name, class) = sqlite_code(&code);
        Self {
            kind,
            code,
            name,
            class,
            constraint,
        }
    }
}

/// Maps a failure that happened while handling a request.
///
/// The error returned here reaches API clients, so it carries a fixed generic
/// message and never the database's own description: that text names tables,
/// columns, and constraints (for example `UNIQUE constraint failed:
/// uploads.version_id`) and may embed a local path, and logs are restricted to
/// identifiers and codes ([`log_database_error`]).
///
/// * a closed or exhausted pool → [`Error::Unavailable`]
/// * a requested row that vanished inside a transaction is an invariant
///   failure → [`Error::Internal`], not a client error
/// * a unique-constraint violation → [`Error::Conflict`]. The write paths check
///   for the competing row inside the same `BEGIN IMMEDIATE` transaction before
///   inserting, so a violation that still reaches this function is a state
///   collision (a duplicate generated identifier, or a row another writer
///   committed first) rather than an invalid request, and retrying is the right
///   client reaction. Credential registration classifies its own duplicate
///   secret before falling back here.
/// * a database that stayed busy or locked past the wait allowance →
///   [`Error::Unavailable`]: the request had no effect and may be sent again
/// * a database file that could not be read or written (I/O failure, full or
///   read-only disk) → [`Error::Unavailable`]
/// * anything else (other constraint kinds, protocol, decoding errors) →
///   [`Error::Internal`]
pub(crate) fn map_db_error(error: sqlx::Error) -> Error {
    log_database_error(&error);
    match Diagnostic::from(&error).class {
        Class::Busy => return Error::Unavailable(BUSY_MESSAGE.to_owned()),
        Class::Storage => return Error::Unavailable(STORAGE_MESSAGE.to_owned()),
        Class::Other => {}
    }
    match &error {
        sqlx::Error::PoolClosed | sqlx::Error::PoolTimedOut => {
            Error::Unavailable("metadata database is unavailable".to_owned())
        }
        sqlx::Error::RowNotFound => {
            Error::Internal("metadata row disappeared during a transaction".to_owned())
        }
        sqlx::Error::Database(database) if database.is_unique_violation() => {
            Error::Conflict(CONFLICT_MESSAGE.to_owned())
        }
        _ => Error::Internal(INTERNAL_MESSAGE.to_owned()),
    }
}

/// Maps a connection or migration failure at startup.
///
/// This error is operator-facing: it is logged when the service starts and is
/// not produced by a request handler.
pub(crate) fn map_open_error(error: sqlx::Error) -> Error {
    Error::Unavailable(format!("metadata database could not be opened: {error}"))
}

#[cfg(test)]
mod tests {
    use etalink_core::ErrorCode;
    use sqlx::{Connection, SqliteConnection};

    use super::*;

    async fn failure(statements: &[&str]) -> sqlx::Error {
        let mut connection = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        let (last, setup) = statements.split_last().unwrap();
        for statement in setup {
            sqlx::query(statement)
                .execute(&mut connection)
                .await
                .unwrap();
        }
        sqlx::query(last)
            .execute(&mut connection)
            .await
            .unwrap_err()
    }

    const SCHEMA: &str = "CREATE TABLE secret_table (secret_column TEXT NOT NULL UNIQUE)";

    /// A unique violation whose `Display` text names a table and column. The
    /// sentinel phrases below are only in the message body, never in schema
    /// identifiers, so a diagnostic carrying them means raw text leaked.
    #[tokio::test]
    async fn a_diagnostic_carries_codes_and_identifiers_only() {
        for statements in [
            &[
                "CREATE TABLE sentinel_table (sentinel_column TEXT NOT NULL UNIQUE)",
                "INSERT INTO sentinel_table VALUES ('a')",
                "INSERT INTO sentinel_table VALUES ('a')",
            ][..],
            &[
                "CREATE TABLE sentinel_table (sentinel_column TEXT NOT NULL)",
                "INSERT INTO sentinel_table VALUES (NULL)",
            ][..],
            &["SELECT * FROM missing_table"][..],
        ] {
            let error = failure(statements).await;
            let diagnostic = Diagnostic::from(&error);
            let logged = format!("{diagnostic:?}");
            // A path in the raw text must not reach the diagnostic.
            assert!(
                !logged.contains('/'),
                "diagnostic carried a path-like segment: {logged}"
            );
            assert!(
                !logged.contains("constraint failed"),
                "diagnostic carried raw message text: {logged}"
            );
            assert_ne!(
                logged,
                format!("{error}"),
                "diagnostic repeated the raw database text"
            );
            match &diagnostic.constraint {
                Some(constraint) => assert!(
                    !constraint.contains("failed"),
                    "constraint field carried message text: {constraint}"
                ),
                // A SQLITE constraint code without a parsed name, e.g. a NOT
                // NULL failure: the code stays numeric, message text stays out.
                None => assert!(
                    diagnostic.code.chars().all(|c| c.is_ascii_alphanumeric()),
                    "code field carried message text: {logged}"
                ),
            }
        }
    }

    #[tokio::test]
    async fn a_unique_violation_is_a_generic_conflict() {
        let error = failure(&[
            SCHEMA,
            "INSERT INTO secret_table VALUES ('a')",
            "INSERT INTO secret_table VALUES ('a')",
        ])
        .await;
        assert!(
            error.to_string().contains("secret_table.secret_column"),
            "the fixture must produce a descriptive database error: {error}"
        );

        let mapped = map_db_error(error);
        assert_eq!(mapped.code(), ErrorCode::Conflict);
        assert_eq!(
            mapped.to_string(),
            "conflict: request conflicts with current state"
        );
    }

    #[tokio::test]
    async fn other_database_failures_are_a_generic_internal_error() {
        for statements in [
            &[SCHEMA, "INSERT INTO secret_table VALUES (NULL)"][..],
            &["SELECT * FROM secret_table"][..],
        ] {
            let error = failure(statements).await;
            let mapped = map_db_error(error);
            assert_eq!(mapped.code(), ErrorCode::Internal);
            assert_eq!(
                mapped.to_string(),
                "internal error: metadata database error"
            );
        }
    }

    #[test]
    fn result_codes_are_named_and_classed_by_their_primary_code() {
        assert_eq!(sqlite_code("5"), ("SQLITE_BUSY", Class::Busy));
        // Extended codes: SQLITE_BUSY_SNAPSHOT, SQLITE_IOERR_FSYNC,
        // SQLITE_CONSTRAINT_UNIQUE.
        assert_eq!(sqlite_code("517"), ("SQLITE_BUSY", Class::Busy));
        assert_eq!(sqlite_code("1034"), ("SQLITE_IOERR", Class::Storage));
        assert_eq!(sqlite_code("2067"), ("SQLITE_CONSTRAINT", Class::Other));
        assert_eq!(sqlite_code("13"), ("SQLITE_FULL", Class::Storage));
        assert_eq!(sqlite_code("11"), ("SQLITE_CORRUPT", Class::Other));
        for unknown in ["none", "unknown", "", "-5", "99"] {
            assert_eq!(sqlite_code(unknown).1, Class::Other, "{unknown}");
        }
    }

    /// A writer that meets a held write lock is told to try again, with a
    /// message that names no file.
    #[tokio::test]
    async fn a_busy_database_is_unavailable_not_an_internal_error() {
        let directory = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("b.db").display()
        );
        let mut holder = SqliteConnection::connect(&url).await.unwrap();
        let mut waiter = SqliteConnection::connect(&url).await.unwrap();
        sqlx::query("PRAGMA busy_timeout = 0")
            .execute(&mut waiter)
            .await
            .unwrap();
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut holder)
            .await
            .unwrap();
        let error = sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut waiter)
            .await
            .unwrap_err();

        let diagnostic = Diagnostic::from(&error);
        assert_eq!(
            (diagnostic.name, diagnostic.class),
            ("SQLITE_BUSY", Class::Busy)
        );
        let mapped = map_db_error(error);
        assert_eq!(mapped.code(), ErrorCode::Unavailable);
        assert_eq!(mapped.to_string(), "unavailable: metadata database is busy");
    }

    #[test]
    fn pool_and_row_failures_keep_their_codes() {
        assert_eq!(
            map_db_error(sqlx::Error::PoolTimedOut).code(),
            ErrorCode::Unavailable
        );
        assert_eq!(
            map_db_error(sqlx::Error::PoolClosed).code(),
            ErrorCode::Unavailable
        );
        assert_eq!(
            map_db_error(sqlx::Error::RowNotFound).code(),
            ErrorCode::Internal
        );
    }
}
