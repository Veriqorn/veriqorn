//! Moves the timestamps of a Bun database to UTC, which this server reads and
//! writes.
//!
//! The columns carry no time zone, and two clocks wrote them. A `Date` of the Bun
//! process is stored in the local time of that process. `now()`, as a default or
//! in a statement, is stored in the time zone of the database session, which is
//! UTC unless the database server has another setting. So each column is moved
//! from the clock that wrote it, and keeps its moment.

use Clock::{Both, Database, Process};
use std::{
    collections::{BTreeMap, HashSet},
    error::Error,
};
use tokio_postgres::Transaction;

/// Who wrote the values of a column.
enum Clock {
    /// The Bun process.
    Process,
    /// The database, with `now()`.
    Database,
    /// Either of them. The condition is true for a value of the process.
    Both(&'static str),
}

/// A `Date` has whole milliseconds. `now()` has them once in a thousand times.
const WHOLE: &str = r#"date_trunc('milliseconds', "updatedAt") = "updatedAt""#;

/// Every column of Bun with a timestamp without a zone.
#[rustfmt::skip]
const COLUMNS: &[(&str, &str, Clock)] = &[
    ("ai_analysis_chat_message", "createdAt", Database),
    ("ai_analysis_result", "generatedAt", Database),
    ("api_key", "createdAt", Database),
    ("api_key", "expiresAt", Process),
    ("api_key", "lastUsedAt", Process),
    ("chat_conversation", "createdAt", Database),
    // The process writes it with a new title or message.
    ("chat_conversation", "updatedAt", Both(WHOLE)),
    ("chat_message", "createdAt", Database),
    ("kb_article", "createdAt", Database),
    // The time of the source index.
    ("kb_article", "generatedAt", Process),
    ("kb_article", "updatedAt", Database),
    ("notification_delivery", "createdAt", Database),
    ("notification_delivery", "deliveredAt", Process),
    ("project", "createdAt", Database),
    ("project", "updatedAt", Database),
    ("project_membership", "createdAt", Database),
    ("project_membership", "updatedAt", Database),
    // The process writes it with a change on the settings page.
    ("settings", "updatedAt", Both(WHOLE)),
    ("test_artifact", "uploadedAt", Process),
    ("test_case_id_registry", "claimedAt", Database),
    ("test_case_id_registry", "createdAt", Database),
    ("test_case_id_registry", "lastConflictAt", Database),
    // The process writes it with a reservation. A report writes the same `now()`
    // into both columns.
    ("test_case_id_registry", "lastSeenAt", Both(r#""lastSeenAt" <> "updatedAt""#)),
    ("test_case_id_registry", "updatedAt", Database),
    ("test_rerun_job", "completedAt", Process),
    ("test_rerun_job", "createdAt", Process),
    ("test_rerun_job", "startedAt", Process),
    ("test_rerun_job", "updatedAt", Process),
    ("test_rerun_job_item", "createdAt", Process),
    ("test_rerun_job_item", "updatedAt", Process),
    ("test_result", "endTime", Process),
    ("test_result", "startTime", Process),
    ("test_run", "endTime", Process),
    ("test_run", "startTime", Process),
    ("test_step", "endTime", Process),
    ("test_step", "startTime", Process),
];

/// `zone` is the time zone of the Bun process. Returns the one of the database.
pub(super) async fn move_to_utc(
    transaction: &Transaction<'_>,
    zone: &str,
) -> Result<String, Box<dyn Error>> {
    // What a session of Bun got. This one was set to UTC after it had started.
    let database: String = transaction
        .query_one(
            "SELECT reset_val FROM pg_settings WHERE name = 'TimeZone'",
            &[],
        )
        .await?
        .get(0);
    // An installation may have changed a column to a type with a zone.
    let without_zone: HashSet<(String, String)> = transaction
        .query(
            "SELECT table_name::text, column_name::text FROM information_schema.columns
             WHERE table_schema = 'public' AND data_type = 'timestamp without time zone'",
            &[],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let mut tables: BTreeMap<&str, (Vec<String>, Vec<String>)> = BTreeMap::new();
    for (table, column, clock) in COLUMNS {
        if !without_zone.contains(&((*table).into(), (*column).into())) {
            continue;
        }
        let zone = match clock {
            Process => "$1::text".to_owned(),
            Database => "$2::text".to_owned(),
            Both(by_process) => {
                format!("(CASE WHEN {by_process} THEN $1::text ELSE $2::text END)")
            }
        };
        let (columns, moved) = tables.entry(table).or_default();
        columns.push(format!(r#""{column}""#));
        moved.push(format!(
            r#""{column}" AT TIME ZONE {zone} AT TIME ZONE 'UTC'"#
        ));
    }
    for (table, (columns, moved)) in tables {
        let (columns, moved) = (columns.join(", "), moved.join(", "));
        // All columns of a row change at once, so a condition reads the old
        // values. Nothing is written when both clocks are UTC. The first
        // condition is always true and gives both parameters a type.
        let sql = format!(
            r#"UPDATE public."{table}" SET ({columns}) = ROW({moved})
               WHERE $1::text || $2::text <> '' AND ROW({columns}) IS DISTINCT FROM ROW({moved})"#
        );
        transaction.execute(&sql, &[&zone, &database]).await?;
    }
    Ok(database)
}
