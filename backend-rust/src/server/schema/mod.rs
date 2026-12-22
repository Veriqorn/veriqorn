//! Database schema: explicit SQL migrations, and the first rows of a new
//! installation.
//!
//! `prepare` runs in one transaction under a lock, so a failed migration leaves
//! the database as it was, and two starting servers do not collide.
//!
//! To change the schema, add `migrations/NNNN_name.sql` and list it in
//! [`MIGRATIONS`]. Never edit a file that was released: its checksum is stored
//! in every database.

mod clocks;
mod expected;

use super::{auth::password, auth::project::DEFAULT_PROJECT_ID, config::Config, hex};
use deadpool_postgres::Pool;
use expected::{EXPECTED_COLUMNS, EXPECTED_STRUCTURE, STRUCTURE_SQL};
use ring::digest;
use std::{collections::HashSet, error::Error, fmt};
use tokio_postgres::Transaction;

struct Migration {
    version: i32,
    name: &'static str,
    sql: &'static str,
}

macro_rules! migration {
    ($version:literal, $name:literal) => {
        Migration {
            version: $version,
            name: $name,
            sql: include_str!(concat!("migrations/", $name, ".sql")),
        }
    };
}

/// Version 1 of an empty database.
const BASELINE: Migration = migration!(1, "0001_baseline");
/// Version 1 of a database that the Bun backend created.
const ADOPT_BUN: Migration = migration!(1, "0001_adopt_bun");
/// Everything after version 1, in order.
const MIGRATIONS: &[Migration] = &[
    migration!(2, "0002_test_data_cascade"),
    migration!(3, "0003_one_default_project"),
    migration!(70, "0070_rerun_dispatch"),
    migration!(90, "0090_kb_generation_job"),
    migration!(100, "0100_result_chat_author"),
    migration!(110, "0110_running_imports"),
    migration!(120, "0120_import_marks"),
    migration!(130, "0130_index_jobs"),
];

/// The oldest and the newest TypeORM migration that `0001_adopt_bun` knows.
const FIRST_BUN_RELEASE: i64 = 1_763_600_000_000;
const LAST_BUN_MIGRATION: i64 = 1_764_200_000_000;

const LOCK: i64 = 7_233_194_620_551_873_024;

impl Migration {
    /// Independent of the line endings that git writes on Windows.
    fn checksum(&self) -> String {
        let sql = self.sql.replace("\r\n", "\n");
        hex(digest::digest(&digest::SHA256, sql.as_bytes()).as_ref())
    }
}

#[derive(Debug)]
struct SchemaError(String);

impl fmt::Display for SchemaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Error for SchemaError {}

fn refuse(message: impl Into<String>) -> Box<dyn Error> {
    Box::new(SchemaError(message.into()))
}

/// What the database is before the server touches it.
#[derive(Debug, PartialEq, Eq)]
enum Origin {
    Empty,
    Bun,
    Managed,
}

/// Brings the database to the current schema, or fails without changing it.
pub(super) async fn prepare(pool: &Pool, config: &Config) -> Result<String, Box<dyn Error>> {
    let mut client = pool.get().await?;
    let transaction = client.transaction().await?;
    transaction
        .execute("SELECT pg_advisory_xact_lock($1)", &[&LOCK])
        .await?;

    let origin = find_origin(&transaction).await?;
    let pending = match origin {
        Origin::Managed => pending_migrations(&transaction).await?,
        Origin::Empty => pending_after(&BASELINE),
        Origin::Bun => pending_after(&ADOPT_BUN),
    };
    if origin == Origin::Empty && !config.bootstrap_empty_database {
        return Err(refuse(
            "The database is empty and BACKEND_BOOTSTRAP_EMPTY_DATABASE is off",
        ));
    }
    if origin != Origin::Empty && !pending.is_empty() && !config.run_migrations {
        let names: Vec<&str> = pending.iter().map(|migration| migration.name).collect();
        return Err(refuse(format!(
            "The database needs migrations ({}). Back it up and set BACKEND_RUN_MIGRATIONS=true",
            names.join(", ")
        )));
    }
    let mut bun_clocks = String::new();
    let bun_time_zone = match origin {
        Origin::Bun => Some(find_bun_time_zone(&transaction, config).await?),
        Origin::Empty | Origin::Managed => None,
    };
    for migration in &pending {
        apply(&transaction, migration).await.map_err(|error| {
            // Without this the text is only "db error".
            let reason = error
                .as_db_error()
                .map_or_else(|| error.to_string(), ToString::to_string);
            refuse(format!(
                "Migration {} failed, the database was not changed. {reason}",
                migration.name
            ))
        })?;
    }
    if let Some(zone) = &bun_time_zone {
        let database = clocks::move_to_utc(&transaction, zone).await?;
        bun_clocks = format!("{zone}, with the database in {database}");
    }
    verify(&transaction, !pending.is_empty()).await?;
    seed(&transaction, config).await?;
    transaction.commit().await?;

    let applied: Vec<&str> = pending.iter().map(|migration| migration.name).collect();
    Ok(match (origin, applied.is_empty()) {
        (Origin::Empty, _) => format!("created ({})", applied.join(", ")),
        (Origin::Bun, _) => format!(
            "adopted from the Bun backend, which ran in the time zone {bun_clocks} ({})",
            applied.join(", ")
        ),
        (Origin::Managed, false) => format!("migrated ({})", applied.join(", ")),
        (Origin::Managed, true) => "up to date".into(),
    })
}

fn pending_after(first: &'static Migration) -> Vec<&'static Migration> {
    std::iter::once(first).chain(MIGRATIONS).collect()
}

async fn find_origin(transaction: &Transaction<'_>) -> Result<Origin, Box<dyn Error>> {
    // Tables that an extension such as TimescaleDB owns do not count.
    let tables: HashSet<String> = transaction
        .query(
            r"
        SELECT class.relname::text FROM pg_class AS class
        WHERE class.relnamespace = 'public'::regnamespace AND class.relkind IN ('r', 'p')
          AND NOT EXISTS (
              SELECT 1 FROM pg_depend AS dependency
              WHERE dependency.classid = 'pg_class'::regclass
                AND dependency.objid = class.oid AND dependency.deptype = 'e')
    ",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    if tables.contains("veriqorn_schema_migration") {
        return Ok(Origin::Managed);
    }
    if tables
        .iter()
        .all(|table| ["migrations", "typeorm_metadata"].contains(&table.as_str()))
    {
        return Ok(Origin::Empty);
    }

    let known = tables.contains("migrations");
    let (first, last): (bool, Option<i64>) = if known {
        let row = transaction
            .query_one(
                r#"SELECT COALESCE(bool_or("timestamp" = $1), false), max("timestamp") FROM public.migrations"#,
                &[&FIRST_BUN_RELEASE],
            )
            .await?;
        (row.get(0), row.get(1))
    } else {
        (false, None)
    };
    if !first {
        return Err(refuse(
            "The database has tables but no Veriqorn schema of version 0.2.10 or newer. \
             It was not changed. Check DATABASE_URL",
        ));
    }
    if last.is_some_and(|last| last > LAST_BUN_MIGRATION) {
        return Err(refuse(
            "The database was migrated by a newer Bun backend than this server knows. \
             It was not changed. Use a newer server",
        ));
    }
    Ok(Origin::Bun)
}

async fn pending_migrations(
    transaction: &Transaction<'_>,
) -> Result<Vec<&'static Migration>, Box<dyn Error>> {
    let rows = transaction
        .query(
            "SELECT version, name, checksum FROM public.veriqorn_schema_migration ORDER BY version",
            &[],
        )
        .await?;
    let mut applied = HashSet::new();
    for row in &rows {
        let (version, name, checksum): (i32, &str, &str) = (row.get(0), row.get(1), row.get(2));
        let known = [&BASELINE, &ADOPT_BUN]
            .into_iter()
            .chain(MIGRATIONS)
            .find(|migration| migration.version == version && migration.name == name)
            .ok_or_else(|| {
                refuse(format!(
                    "The database has the migration {name}, which this server does not know. Use a newer server"
                ))
            })?;
        if known.checksum() != checksum {
            return Err(refuse(format!(
                "The migration {name} differs from the one that was applied to the database"
            )));
        }
        applied.insert(version);
    }
    if !applied.contains(&BASELINE.version) {
        return Err(refuse("The migration journal of the database is damaged"));
    }
    Ok(MIGRATIONS
        .iter()
        .filter(|migration| !applied.contains(&migration.version))
        .collect())
}

async fn apply(
    transaction: &Transaction<'_>,
    migration: &Migration,
) -> Result<(), tokio_postgres::Error> {
    transaction.batch_execute(migration.sql).await?;
    transaction
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS public.veriqorn_schema_migration (
                version integer PRIMARY KEY,
                name text NOT NULL,
                checksum text NOT NULL,
                applied_at timestamptz NOT NULL DEFAULT now()
            )",
        )
        .await?;
    transaction
        .execute(
            "INSERT INTO public.veriqorn_schema_migration (version, name, checksum) VALUES ($1, $2, $3)",
            &[&migration.version, &migration.name, &migration.checksum()],
        )
        .await?;
    Ok(())
}

/// The time zone that the timestamps of a Bun database are in.
///
/// Bun writes the local time of its process into columns without a zone, and
/// nothing in the database tells which zone that was. A wrong guess would make
/// API keys live hours longer, so the operator has to say it.
async fn find_bun_time_zone(
    transaction: &Transaction<'_>,
    config: &Config,
) -> Result<String, Box<dyn Error>> {
    let zone = config.bun_time_zone.as_deref().ok_or_else(|| {
        refuse(
            "Set BACKEND_BUN_TIME_ZONE to the time zone that the Bun backend ran in. \
             It is UTC unless its container or host was given another one, for example with TZ",
        )
    })?;
    // PostgreSQL also accepts forms like UTC+3, but reads the sign the other way
    // round, so only names pass.
    let known = transaction
        .query_opt(
            "SELECT name FROM pg_timezone_names WHERE lower(name) = lower($1) LIMIT 1",
            &[&zone],
        )
        .await?;
    known.map(|row| row.get(0)).ok_or_else(|| {
        refuse(format!(
            "BACKEND_BUN_TIME_ZONE must be a name like UTC or Europe/Berlin, not {zone}"
        ))
    })
}

/// Finds a damaged schema at the start instead of in the middle of a request. It
/// runs before the commit, so migrations on a damaged database are not recorded.
///
/// A missing index that only makes queries faster stops a migration, but not a
/// later start.
async fn verify(transaction: &Transaction<'_>, migrated: bool) -> Result<(), Box<dyn Error>> {
    let columns: HashSet<(String, String)> = transaction
        .query(
            "SELECT table_name::text, column_name::text FROM information_schema.columns
             WHERE table_schema = 'public'",
            &[],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let structure = read_structure(transaction).await?;
    let missing_columns = EXPECTED_COLUMNS
        .iter()
        .flat_map(|(table, columns)| columns.split(' ').map(move |column| (table, column)))
        .filter(|(table, column)| !columns.contains(&((*table).to_string(), (*column).to_string())))
        .map(|(table, column)| format!("{table}.{column}"));
    let missing_structure = EXPECTED_STRUCTURE
        .iter()
        .filter(|object| !structure.contains(**object))
        .map(|object| (*object).to_owned());
    let (slow, missing): (Vec<String>, Vec<String>) = missing_columns
        .chain(missing_structure)
        .partition(|object| !migrated && object.starts_with("INDEX "));
    if !slow.is_empty() {
        eprintln!(
            "The database has no {}. Queries can be slow",
            slow.join(", ")
        );
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(refuse(format!(
            "The database schema is incomplete, missing: {}. Restore or repair it",
            missing.join("; ")
        )))
    }
}

async fn read_structure(
    transaction: &Transaction<'_>,
) -> Result<HashSet<String>, tokio_postgres::Error> {
    let rows = transaction.query(STRUCTURE_SQL, &[]).await?;
    // An index can have no columns that this list can show.
    Ok(rows.iter().filter_map(|row| row.get(0)).collect())
}

/// Makes sure that the system project exists and that a new installation has
/// an administrator.
async fn seed(transaction: &Transaction<'_>, config: &Config) -> Result<(), Box<dyn Error>> {
    transaction
        .execute(
            r#"
        INSERT INTO public.project (id, name, key, description, "isDefault")
        SELECT $1, 'Default Project', 'default', 'System default project for legacy and shared data',
            NOT EXISTS (SELECT 1 FROM public.project WHERE "isDefault")
        ON CONFLICT (id) DO NOTHING
    "#,
            &[&DEFAULT_PROJECT_ID],
        )
        .await?;
    transaction
        .execute(
            r#"UPDATE public.project SET "isArchived" = false WHERE id = $1 AND "isArchived""#,
            &[&DEFAULT_PROJECT_ID],
        )
        .await?;

    let has_users: bool = transaction
        .query_one(r#"SELECT EXISTS (SELECT 1 FROM public."user")"#, &[])
        .await?
        .get(0);
    if has_users {
        return Ok(());
    }
    let Some(admin) = &config.bootstrap_admin else {
        if config.production {
            return Err(refuse(
                "BACKEND_BOOTSTRAP_ADMIN_EMAIL and BACKEND_BOOTSTRAP_ADMIN_PASSWORD are required \
                 for a production database without users",
            ));
        }
        eprintln!(
            "The database has no users. Set BACKEND_BOOTSTRAP_ADMIN_EMAIL and BACKEND_BOOTSTRAP_ADMIN_PASSWORD"
        );
        return Ok(());
    };
    let password = admin.password.clone();
    let hash =
        tokio::task::spawn_blocking(move || bcrypt::hash(password, password::COST)).await??;
    transaction
        .execute(
            r#"
        WITH admin AS (
            INSERT INTO public."user" (name, email, password, role)
            VALUES ('Administrator', $1, $2, 'admin') RETURNING id
        )
        INSERT INTO public.project_membership ("userId", "projectId", "projectRole")
        SELECT id, $3, 'owner' FROM admin
    "#,
            &[&admin.email, &hash, &DEFAULT_PROJECT_ID],
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{
        auth::session::hash_api_key,
        db::Connection,
        testing::{TestDatabase, TestServer},
    };
    use serde_json::Value;
    use tokio_postgres::error::SqlState;

    #[test]
    fn migrations_are_numbered_in_order() {
        let mut last = BASELINE.version;
        for migration in MIGRATIONS {
            assert!(migration.version > last, "{}", migration.name);
            assert!(
                migration
                    .name
                    .starts_with(&format!("{:04}_", migration.version))
            );
            last = migration.version;
        }
    }

    #[test]
    fn checksums_ignore_line_endings() {
        let checksum = |sql| {
            Migration {
                version: 1,
                name: "x",
                sql,
            }
            .checksum()
        };
        assert_eq!(checksum("a\nb"), checksum("a\r\nb"));
        assert_ne!(checksum("a\nb"), checksum("a b"));
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn an_empty_database_gets_the_schema_once() {
        let database = TestDatabase::create().await;
        let refused = database
            .prepare(&[("BACKEND_BOOTSTRAP_EMPTY_DATABASE", "false")])
            .await;
        assert!(refused.unwrap_err().contains("is empty"));
        // Two servers can start at the same time.
        let (first, second) = tokio::join!(database.prepare(&[]), database.prepare(&[]));
        let mut outcomes = [first.unwrap(), second.unwrap()];
        outcomes.sort();
        assert!(outcomes[0].starts_with("created"), "{outcomes:?}");
        assert_eq!(outcomes[1], "up to date");
    }

    /// The database as the current Bun release leaves it.
    async fn bun_database() -> (TestDatabase, Connection) {
        let database = TestDatabase::create().await;
        let db = database.db().await;
        db.batch_execute(BASELINE.sql).await.unwrap();
        (database, db)
    }

    async fn count(db: &Connection, sql: &str) -> i64 {
        db.query_one(sql, &[]).await.unwrap().get(0)
    }

    /// Turns it into the one that the first public Bun release made.
    const FIRST_RELEASE: &str = r#"
        DROP TABLE public.test_case_id_registry,
            public.test_case_id_sequence, public.ai_analysis_result,
            public.ai_analysis_chat_message, public.kb_article,
            public.enterprise_ai_index_job_shadow_state,
            public.enterprise_ai_index_job_catalog_watermark,
            public.enterprise_ai_index_job_terminal_receipt,
            public.enterprise_ai_index_job_queue;
        DROP FUNCTION public.finish_enterprise_ai_index_job;
        DROP INDEX public."IDX_settings_key", public."IDX_test_run_projectId",
            public."IDX_test_run_projectId_startTime", public."IDX_test_result_runId_status";
        ALTER TABLE public.test_attachment DROP COLUMN "storageConnectionId";
        DELETE FROM public.migrations WHERE "timestamp" > 1763600000000;
    "#;

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_bun_database_is_adopted_with_its_data() {
        let (database, db) = bun_database().await;
        db.batch_execute(FIRST_RELEASE).await.unwrap();
        db.batch_execute(
            r#"
            INSERT INTO public."user" (name, email, password) VALUES ('kept', 'kept@example.test', 'x');
            INSERT INTO public.test_run (name, "projectId") VALUES ('kept', 'default');
            INSERT INTO public.test_result (name, "startTime", "endTime", "testRunId")
                SELECT 'kept', now(), now(), id FROM public.test_run;
        "#,
        )
        .await
        .unwrap();

        let refused = database
            .prepare(&[("BACKEND_RUN_MIGRATIONS", "false")])
            .await;
        assert!(refused.unwrap_err().contains("BACKEND_RUN_MIGRATIONS"));
        let outcome = database.prepare(&[]).await.unwrap();
        assert!(outcome.starts_with("adopted"), "{outcome}");
        let outcome = database
            .prepare(&[("BACKEND_RUN_MIGRATIONS", "false")])
            .await;
        assert_eq!(outcome.unwrap(), "up to date");

        assert_eq!(
            count(&db, "SELECT count(*) FROM public.test_result").await,
            1
        );
        assert_eq!(count(&db, r#"SELECT count(*) FROM public."user""#).await, 1);
        assert_eq!(
            count(&db, "SELECT count(*) FROM public.migrations").await,
            37
        );
        db.batch_execute("DELETE FROM public.test_run")
            .await
            .unwrap();
        assert_eq!(
            count(&db, "SELECT count(*) FROM public.test_result").await,
            0
        );
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn the_expected_structure_is_complete() {
        let database = TestDatabase::create().await;
        database.prepare(&[]).await.unwrap();
        let mut db = database.db().await;
        let mut present = read_structure(&db.transaction().await.unwrap())
            .await
            .unwrap();
        // The extension and the journals are not part of the list.
        present.retain(|object| {
            !object.starts_with("FUNCTION uuid_")
                && !object.starts_with("PRIMARY KEY migrations ")
                && !object.starts_with("PRIMARY KEY veriqorn_schema_migration ")
        });
        let expected: HashSet<String> = EXPECTED_STRUCTURE
            .iter()
            .map(|object| (*object).into())
            .collect();
        assert_eq!(expected.len(), EXPECTED_STRUCTURE.len());
        let unlisted: Vec<_> = present.difference(&expected).collect();
        let missing: Vec<_> = expected.difference(&present).collect();
        assert!(
            unlisted.is_empty() && missing.is_empty(),
            "{unlisted:?} {missing:?}"
        );
    }

    /// Each damage must stop the adoption and leave no journal behind.
    async fn assert_refused(damages: &[(&str, &str)]) {
        for (damage, message) in damages {
            let (database, db) = bun_database().await;
            db.batch_execute(damage).await.unwrap();
            let refused = database.prepare(&[]).await.expect_err(damage);
            assert!(refused.contains(message), "{damage}: {refused}");
            let journal =
                "SELECT count(*) FROM pg_class WHERE relname = 'veriqorn_schema_migration'";
            assert_eq!(count(&db, journal).await, 0, "{damage}");
        }
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_damaged_bun_database_is_refused() {
        assert_refused(&[
            (
                "DROP FUNCTION public.finish_enterprise_ai_index_job",
                "missing: FUNCTION finish_enterprise_ai_index_job(",
            ),
            (
                // The right name with other arguments.
                "DROP FUNCTION public.finish_enterprise_ai_index_job;
                 CREATE FUNCTION public.finish_enterprise_ai_index_job(text) RETURNS jsonb
                    LANGUAGE sql AS 'SELECT NULL::jsonb'",
                "missing: FUNCTION finish_enterprise_ai_index_job(",
            ),
            (
                "ALTER TABLE public.notification_delivery DROP CONSTRAINT \"PK_109dea88c25343da49d86de6bfd\"",
                "missing: PRIMARY KEY notification_delivery (id)",
            ),
            (
                "ALTER TABLE public.project DROP CONSTRAINT \"UQ_2db22c052f9ffdd51a6c113b37b\"",
                "missing: UNIQUE project (key)",
            ),
        ])
        .await;
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_bun_database_without_keys_checks_or_indexes_is_refused() {
        assert_refused(&[
            (
                "ALTER TABLE public.project_membership DROP CONSTRAINT \"FK_1d39ce9fa517b1123d11a87d24f\"",
                "missing: FOREIGN KEY project_membership (userId) TO user (id) CASCADE",
            ),
            (
                "ALTER TABLE public.enterprise_ai_index_job_queue
                    DROP CONSTRAINT \"CHK_enterprise_ai_index_job_queue_lease\"",
                "missing: CHECK enterprise_ai_index_job_queue CHK_enterprise_ai_index_job_queue_lease",
            ),
            (
                "DROP INDEX public.\"IDX_notification_delivery_dedupe\"",
                "missing: INDEX notification_delivery (dedupeKey)",
            ),
        ])
        .await;
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_managed_database_starts_without_an_index_but_not_without_a_key() {
        let database = TestDatabase::create().await;
        database.prepare(&[]).await.unwrap();
        let db = database.db().await;
        db.batch_execute("DROP INDEX public.\"IDX_notification_delivery_dedupe\"")
            .await
            .unwrap();
        assert_eq!(database.prepare(&[]).await.unwrap(), "up to date");
        db.batch_execute("DROP TRIGGER veriqorn_one_default_project ON public.project")
            .await
            .unwrap();
        let refused = database.prepare(&[]).await.unwrap_err();
        assert!(refused.contains("missing: TRIGGER project"), "{refused}");
    }

    /// Two projects with a run, a result and a step each. The ids end in the
    /// number of the project.
    const TWO_PROJECTS: &str = r#"
        INSERT INTO public.project (id, name, key) VALUES ('p1', 'One', 'one'), ('p2', 'Two', 'two');
        INSERT INTO public.test_run (id, name, "projectId") VALUES (1, 'run', 'p1'), (2, 'run', 'p2');
        INSERT INTO public.test_result (id, name, "startTime", "endTime", "testRunId") VALUES
            ('00000000-0000-0000-0000-0000000000a1', 'case', now(), now(), 1),
            ('00000000-0000-0000-0000-0000000000a2', 'case', now(), now(), 2);
        INSERT INTO public.test_step (id, name, status, stage, "startTime", "endTime", "testResultId") VALUES
            ('00000000-0000-0000-0000-0000000000b1', 's', 'passed', 'finished', now(), now(),
                '00000000-0000-0000-0000-0000000000a1'),
            ('00000000-0000-0000-0000-0000000000b2', 's', 'passed', 'finished', now(), now(),
                '00000000-0000-0000-0000-0000000000a2');
    "#;
    /// An attachment of the second project at a step of the first one.
    const STRAY_ATTACHMENT: &str = r#"
        INSERT INTO public.test_attachment (name, type, source, "testResultId", "stepId") VALUES
            ('log', 'text/plain', 'log.txt', '00000000-0000-0000-0000-0000000000a2',
                '00000000-0000-0000-0000-0000000000b1');
    "#;
    const STRAY_STEP: &str = r#"
        INSERT INTO public.test_step
            (name, status, stage, "startTime", "endTime", "testResultId", "parentStepId") VALUES
            ('s', 'passed', 'finished', now(), now(), '00000000-0000-0000-0000-0000000000a2',
                '00000000-0000-0000-0000-0000000000b1');
    "#;

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn rows_between_two_projects_stop_the_adoption() {
        for (stray, message) in [
            (STRAY_ATTACHMENT, "test_attachment has 1 rows"),
            (STRAY_STEP, "test_step has 1 rows"),
        ] {
            let (database, db) = bun_database().await;
            db.batch_execute(TWO_PROJECTS).await.unwrap();
            db.batch_execute(stray).await.unwrap();
            let refused = database.prepare(&[]).await.unwrap_err();
            assert!(refused.contains(message), "{refused}");
            assert!(
                refused.contains("1 of them in different projects"),
                "{refused}"
            );
            let rules =
                "SELECT count(*) FROM pg_constraint WHERE conrelid::regclass::text LIKE 'test_%'
                AND confdeltype = 'c' AND conrelid <> 'public.test_rerun_job_item'::regclass";
            assert_eq!(count(&db, rules).await, 0);
        }
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn nobody_can_link_rows_of_two_results() {
        let (database, db) = bun_database().await;
        db.batch_execute(TWO_PROJECTS).await.unwrap();
        database.prepare(&[]).await.unwrap();
        for stray in [STRAY_ATTACHMENT, STRAY_STEP] {
            let refused = db.batch_execute(stray).await.unwrap_err();
            assert_eq!(refused.code(), Some(&SqlState::FOREIGN_KEY_VIOLATION));
        }
        // What Bun writes still passes, and one project goes without the other.
        db.batch_execute(&STRAY_ATTACHMENT.replace("a2", "a1"))
            .await
            .unwrap();
        db.batch_execute(&STRAY_STEP.replace("b1", "b2"))
            .await
            .unwrap();
        db.batch_execute("DELETE FROM public.test_run WHERE id = 1")
            .await
            .unwrap();
        assert_eq!(
            count(&db, "SELECT count(*) FROM public.test_attachment").await,
            0
        );
        assert_eq!(count(&db, "SELECT count(*) FROM public.test_step").await, 2);
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn the_keys_of_an_installation_keep_their_rules() {
        let (database, db) = bun_database().await;
        db.batch_execute(TWO_PROJECTS).await.unwrap();
        db.batch_execute(
            r#"
            ALTER TABLE public.test_result ADD COLUMN "previousRunId" integer
                CONSTRAINT own_previous_run REFERENCES public.test_run (id) ON DELETE SET NULL;
            UPDATE public.test_result SET "previousRunId" = 1 WHERE "testRunId" = 2;
            CREATE TABLE public.own_report (
                "runId" integer CONSTRAINT own_report_run REFERENCES public.test_run (id));
        "#,
        )
        .await
        .unwrap();
        database.prepare(&[]).await.unwrap();
        db.batch_execute("DELETE FROM public.test_run WHERE id = 1")
            .await
            .unwrap();
        let kept = r#"SELECT count(*) FROM public.test_result
            WHERE "testRunId" = 2 AND "previousRunId" IS NULL"#;
        assert_eq!(count(&db, kept).await, 1);
        let rules = "SELECT count(*) FROM pg_constraint WHERE (conname, confdeltype)
            IN (('own_previous_run', 'n'), ('own_report_run', 'a'))";
        assert_eq!(count(&db, rules).await, 2);
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn an_ambiguous_key_stops_the_adoption() {
        assert_refused(&[
            (
                "ALTER TABLE public.test_attachment ADD CONSTRAINT own_step
                    FOREIGN KEY (\"stepId\") REFERENCES public.test_step (id) ON DELETE SET NULL",
                "test_attachment.stepId must have exactly one foreign key, found: \"FK_2344ee3b43883447abd614927aa\", own_step",
            ),
            (
                "ALTER TABLE public.test_step DROP CONSTRAINT \"FK_c1995ece1b1fdcaff159ef4cc6c\"",
                "test_step.testResultId must have exactly one foreign key, found: none",
            ),
            (
                "ALTER TABLE public.test_artifact DROP CONSTRAINT \"FK_593700addd6468122841d8e88de\";
                 ALTER TABLE public.test_artifact ADD CONSTRAINT changed
                    FOREIGN KEY (\"testResultId\") REFERENCES public.test_result (id) ON DELETE SET NULL",
                "The foreign key changed of test_artifact is not the one",
            ),
        ])
        .await;
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn the_time_zone_of_bun_must_be_known() {
        let (database, _db) = bun_database().await;
        for (zone, message) in [
            ("", "Set BACKEND_BUN_TIME_ZONE"),
            ("Mars/Base", "must be a name"),
            ("UTC+3", "must be a name"),
        ] {
            let refused = database.prepare(&[("BACKEND_BUN_TIME_ZONE", zone)]).await;
            let refused = refused.expect_err(zone);
            assert!(refused.contains(message), "{refused}");
        }
        let adopted = database
            .prepare(&[("BACKEND_BUN_TIME_ZONE", "etc/utc")])
            .await
            .unwrap();
        assert!(adopted.contains("Etc/UTC"), "{adopted}");
        // The variable matters once.
        let started = database.prepare(&[("BACKEND_BUN_TIME_ZONE", "")]).await;
        assert_eq!(started.unwrap(), "up to date");
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn timestamps_of_bun_keep_their_moment() {
        for (zone, january, july) in [
            ("UTC", "12:00", "12:00"),
            ("Europe/Moscow", "09:00", "09:00"),
            ("America/New_York", "17:00", "16:00"),
        ] {
            let (database, db) = bun_database().await;
            db.batch_execute(
                r#"
                INSERT INTO public.test_run (name, "startTime", "endTime")
                    VALUES ('run', '2026-01-15 12:00', '2026-07-15 12:00'), ('open', '2026-01-15 12:00', NULL);
            "#,
            )
            .await
            .unwrap();
            database
                .prepare(&[("BACKEND_BUN_TIME_ZONE", zone)])
                .await
                .unwrap();
            let row = db
                .query_one(
                    r#"SELECT to_char("startTime", 'HH24:MI'), to_char("endTime", 'HH24:MI')
                       FROM public.test_run WHERE name = 'run'"#,
                    &[],
                )
                .await
                .unwrap();
            assert_eq!((row.get(0), row.get(1)), (january, july), "{zone}");
            let open = r#"SELECT count(*) FROM public.test_run WHERE "endTime" IS NULL"#;
            assert_eq!(count(&db, open).await, 1);
        }
    }

    /// Every table with timestamps as Bun leaves it, once in winter and once in
    /// summer. `bun(…)` is what the process writes, `db(…)` what `DEFAULT now()`
    /// does: both are local times, but not of the same clock.
    const BUN_ROWS: &str = r#"
        CREATE TEMP TABLE moment AS SELECT * FROM (VALUES
            (1, timestamptz '2025-01-15 11:00:00.123Z', timestamptz '2025-01-15 11:00:01.123456Z'),
            (2, timestamptz '2025-07-15 23:30:00.456Z', timestamptz '2025-07-15 23:30:01.456789Z')
        ) AS moment (n, bun, db);
        CREATE FUNCTION pg_temp.bun(n int) RETURNS timestamp LANGUAGE sql AS
            $$ SELECT bun AT TIME ZONE '{bun}' FROM moment WHERE moment.n = $1 $$;
        CREATE FUNCTION pg_temp.db(n int) RETURNS timestamp LANGUAGE sql AS
            $$ SELECT db AT TIME ZONE '{db}' FROM moment WHERE moment.n = $1 $$;

        INSERT INTO public."user" (id, name, email, password)
            SELECT n, 'u', n || '@example.test', 'x' FROM moment;
        INSERT INTO public.api_key ("userId", "keyHash", "keyPrefix", name, "lastUsedAt", "createdAt", "expiresAt")
            SELECT n, n, 'qarp_', 'k', pg_temp.bun(n), pg_temp.db(n), pg_temp.bun(n) FROM moment;
        INSERT INTO public.project (id, name, key, "createdAt", "updatedAt")
            SELECT 'p' || n, 'p' || n, 'p' || n, pg_temp.db(n), pg_temp.db(n) FROM moment;
        INSERT INTO public.project_membership ("userId", "projectId", "projectRole", "createdAt", "updatedAt")
            SELECT n, 'p1', 'viewer', pg_temp.db(n), pg_temp.db(n) FROM moment;
        -- Created and never changed, and changed by the process.
        INSERT INTO public.settings (key, value, "updatedAt")
            SELECT 'new' || n, 'x', pg_temp.db(n) FROM moment UNION ALL
            SELECT 'changed' || n, 'x', pg_temp.bun(n) FROM moment;
        INSERT INTO public.test_run (id, name, "projectId", "startTime", "endTime")
            SELECT n, 'run', 'p1', pg_temp.bun(n), pg_temp.bun(n) FROM moment;
        INSERT INTO public.test_result (name, "startTime", "endTime", "testRunId")
            SELECT 'result', pg_temp.bun(n), pg_temp.bun(n), n FROM moment;
        INSERT INTO public.test_step (name, status, stage, "startTime", "endTime")
            SELECT 'step', 'passed', 'finished', pg_temp.bun(n), pg_temp.bun(n) FROM moment;
        INSERT INTO public.test_artifact (name, type, path, "uploadedAt")
            SELECT 'file', 'x', 'x', pg_temp.bun(n) FROM moment;
        INSERT INTO public.test_rerun_job (id, "parentRunId", "projectId", "requestedByUserId", framework,
                "executionMode", "selectionMode", "startedAt", "completedAt", "createdAt", "updatedAt")
            SELECT uuid_generate_v5(uuid_nil(), n::text), n, 'p1', '1', 'junit', 'agent', 'single',
                pg_temp.bun(n), pg_temp.bun(n), pg_temp.bun(n), pg_temp.bun(n) FROM moment;
        INSERT INTO public.test_rerun_job_item ("rerunJobId", "selectorKind", "selectorValue", "createdAt", "updatedAt")
            SELECT uuid_generate_v5(uuid_nil(), n::text), 'testName', 'x', pg_temp.bun(n), pg_temp.bun(n) FROM moment;
        -- Reserved by the process, and seen in a report.
        INSERT INTO public.test_case_id_registry ("projectId", "testCaseId", "testIdentity", status, "lastSeenAt",
                "createdAt", "updatedAt")
            SELECT 'p1', n, 'reserved' || n, 'reserved', pg_temp.bun(n), pg_temp.db(n), pg_temp.db(n) FROM moment;
        INSERT INTO public.test_case_id_registry ("projectId", "testCaseId", "testIdentity", status, "lastSeenAt",
                "claimedAt", "lastConflictAt", "createdAt", "updatedAt")
            SELECT 'p1', 10 + n, 'seen' || n, 'claimed', pg_temp.db(n), pg_temp.db(n), pg_temp.db(n),
                pg_temp.db(n), pg_temp.db(n) FROM moment;
        INSERT INTO public.notification_delivery ("projectId", event, "destinationId", "destinationType", status,
                attempt, "dedupeKey", "requestPayload", "deliveredAt", "createdAt")
            SELECT 'p1', 'e', 'd', 'slack', 'sent', 1, n, '{}', pg_temp.bun(n), pg_temp.db(n) FROM moment;
        INSERT INTO public.chat_conversation (id, "userId", title, "createdAt", "updatedAt")
            SELECT n, 1, 'new', pg_temp.db(n), pg_temp.db(n) FROM moment UNION ALL
            SELECT 10 + n, 1, 'changed', pg_temp.db(n), pg_temp.bun(n) FROM moment;
        INSERT INTO public.chat_message ("conversationId", role, content, "createdAt")
            SELECT n, 'user', 'x', pg_temp.db(n) FROM moment;
        INSERT INTO public.ai_analysis_result ("testResultId", "testRunId", summary, "likelyRootCauses",
                confidence, evidence, model, "generatedAt")
            SELECT 'r', n, 'x', '[]', 1, '[]', 'x', pg_temp.db(n) FROM moment;
        INSERT INTO public.ai_analysis_chat_message ("testResultId", "testRunId", role, content, "createdAt")
            SELECT 'r', n, 'user', 'x', pg_temp.db(n) FROM moment;
        INSERT INTO public.kb_article ("projectId", slug, title, content, category, "generatedAt",
                "createdAt", "updatedAt")
            SELECT 'p1', 's' || n, 'x', 'x', 'x', pg_temp.bun(n), pg_temp.db(n), pg_temp.db(n) FROM moment;
    "#;

    /// The columns with a value of [`BUN_ROWS`] that is not the right moment in
    /// UTC. A column that the rows leave out counts too.
    async fn wrong_timestamps(db: &Connection) -> Vec<String> {
        let columns = db
            .query(
                "SELECT table_name::text, column_name::text FROM information_schema.columns
                 WHERE table_schema = 'public' AND data_type = 'timestamp without time zone'
                   -- Only this server has them.
                   AND table_name NOT IN ('kb_generation_job', 'running_import', 'index_job')
                   AND (table_name, column_name) <> ('test_rerun_job', 'dispatchClaimedAt')
                 ORDER BY 1, 2",
                &[],
            )
            .await
            .unwrap();
        let mut wrong = Vec::new();
        for column in columns {
            let (table, column): (String, String) = (column.get(0), column.get(1));
            // The server adds rows of its own, with the time of today.
            let sql = format!(
                r#"SELECT count(*) FILTER (WHERE NOT right_moment), count(*) FROM (
                       SELECT EXISTS (SELECT 1 FROM moment WHERE "{column}" AT TIME ZONE 'UTC' IN (bun, db))
                           AS right_moment
                       FROM public."{table}" WHERE "{column}" < '2026-01-01') AS value"#
            );
            let row = db.query_one(&sql, &[]).await.unwrap();
            if row.get::<_, i64>(0) > 0 || row.get::<_, i64>(1) < 2 {
                wrong.push(format!("{table}.{column}"));
            }
        }
        wrong
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn each_timestamp_is_moved_from_the_clock_that_wrote_it() {
        for (bun, clock) in [
            ("Europe/Berlin", "UTC"),
            ("America/New_York", "UTC"),
            ("UTC", "Europe/Berlin"),
            ("Europe/Berlin", "Europe/Berlin"),
            ("Asia/Kolkata", "America/New_York"),
        ] {
            let (database, db) = bun_database().await;
            // The clock of `now()` in the sessions of Bun.
            let sql = format!(
                "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET TimeZone TO %L',
                     current_database(), '{clock}'); END $$"
            );
            db.batch_execute(&sql).await.unwrap();
            let rows = BUN_ROWS.replace("{bun}", bun).replace("{db}", clock);
            db.batch_execute(&rows).await.unwrap();

            let zone = [("BACKEND_BUN_TIME_ZONE", bun)];
            let adopted = database.prepare(&zone).await.unwrap();
            assert!(adopted.starts_with("adopted"), "{adopted}");
            assert_eq!(wrong_timestamps(&db).await, [""; 0], "{bun}, {clock}");

            // The variable stays set. Later starts move nothing, also after Bun
            // has worked with the database in UTC.
            assert_eq!(database.prepare(&zone).await.unwrap(), "up to date");
            db.batch_execute(
                r#"UPDATE public.test_run SET "endTime" = bun AT TIME ZONE 'UTC' FROM moment WHERE n = id;
                   UPDATE public.settings SET "updatedAt" = bun AT TIME ZONE 'UTC' FROM moment WHERE n = 1"#,
            )
            .await
            .unwrap();
            assert_eq!(database.prepare(&zone).await.unwrap(), "up to date");
            assert_eq!(wrong_timestamps(&db).await, [""; 0], "{bun}, {clock}");
        }
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn api_keys_of_bun_expire_on_time() {
        let (database, db) = bun_database().await;
        db.batch_execute(
            r#"INSERT INTO public."user" (name, email, password) VALUES ('ci', 'ci@example.test', 'x')"#,
        )
        .await
        .unwrap();
        // Bun ran three hours ahead of UTC and wrote its local time.
        for (key, expires) in [("qarp_ended", "-1 hour"), ("qarp_valid", "1 hour")] {
            db.execute(
                r#"
                INSERT INTO public.api_key ("userId", "keyHash", "keyPrefix", name, "expiresAt")
                SELECT id, $1, 'qarp_', 'ci', (now() + $2::text::interval) AT TIME ZONE 'Europe/Moscow'
                FROM public."user"
            "#,
                &[&hash_api_key(key), &expires],
            )
            .await
            .unwrap();
        }
        database
            .prepare(&[("BACKEND_BUN_TIME_ZONE", "Europe/Moscow")])
            .await
            .unwrap();
        let server = TestServer::over(database);
        let refused = server
            .refusal("GET", "/api/v1/me", "qarp_ended", Value::Null)
            .await;
        assert_eq!(refused, "401 AUTH_INVALID");
        let me = server
            .data("GET", "/api/v1/me", "qarp_valid", Value::Null)
            .await;
        assert_eq!(me["email"], "ci@example.test");
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn the_database_accepts_one_default_project() {
        let (database, db) = bun_database().await;
        db.batch_execute(
            r#"INSERT INTO public.project (id, name, key, "isDefault")
               VALUES ('default', 'D', 'default', true), ('p1', 'One', 'one', true)"#,
        )
        .await
        .unwrap();
        let refused = database.prepare(&[]).await.unwrap_err();
        assert!(
            refused.contains("marked as default: default, p1"),
            "{refused}"
        );
        db.batch_execute(r#"UPDATE public.project SET "isDefault" = false WHERE id = 'default'"#)
            .await
            .unwrap();
        database.prepare(&[]).await.unwrap();

        // The order of the Bun backend: mark first, clear the others after that.
        let defaults = r#"SELECT count(*) FROM public.project WHERE "isDefault""#;
        for mark in [
            r#"UPDATE public.project SET "isDefault" = true WHERE id = 'default'"#,
            r#"INSERT INTO public.project (id, name, key, "isDefault") VALUES ('p2', 'Two', 'two', true)"#,
        ] {
            db.batch_execute(mark).await.unwrap();
            assert_eq!(count(&db, defaults).await, 1, "{mark}");
        }
        // The index holds even without the trigger.
        db.batch_execute("ALTER TABLE public.project DISABLE TRIGGER veriqorn_one_default_project")
            .await
            .unwrap();
        let refused = db
            .batch_execute(r#"UPDATE public.project SET "isDefault" = true WHERE id = 'p1'"#)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), Some(&SqlState::UNIQUE_VIOLATION));
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn an_unexpected_database_is_refused() {
        let database = TestDatabase::create().await;
        let db = database.db().await;
        db.batch_execute("CREATE TABLE customer (id integer)")
            .await
            .unwrap();
        let refused = database.prepare(&[]).await.unwrap_err();
        assert!(refused.contains("no Veriqorn schema"), "{refused}");
        db.batch_execute("DROP TABLE customer").await.unwrap();

        database.prepare(&[]).await.unwrap();
        for (damage, message) in [
            (
                "ALTER TABLE public.kb_article DROP COLUMN category",
                "kb_article.category",
            ),
            (
                "INSERT INTO public.veriqorn_schema_migration VALUES (9999, '9999_future', 'x')",
                "Use a newer server",
            ),
        ] {
            db.batch_execute(damage).await.unwrap();
            let refused = database.prepare(&[]).await.unwrap_err();
            assert!(refused.contains(message), "{refused}");
        }
    }
}
