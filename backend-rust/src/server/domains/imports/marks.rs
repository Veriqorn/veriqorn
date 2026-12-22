//! The marks of imports that are not done.
//!
//! Every import has a row in `running_import` from its start to its end, and
//! renews it. The row of an import whose server was stopped grows old, and
//! [`abandoned`] finds it. One in a run that was there before is then
//! *interrupted*: the run is failed, and the row stays until the same tests are
//! imported again or the run is completed by hand.
//!
//! Who changes a mark has the lock of its run, except to renew it.

use super::identity::Tests;
use crate::server::error::HttpError;
use tokio_postgres::{GenericClient, Transaction};
use uuid::Uuid;

/// The import is not interrupted.
const ALIVE: &str = r#""statusBefore" IS NULL"#;
/// The age of a mark whose server is gone.
const OLD: &str = r#""seenAt" < clock_timestamp() AT TIME ZONE 'UTC' - interval '2 minutes'"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The import has started the run.
    New,
    Add,
    Replace,
}

impl Kind {
    const ALL: [Self; 3] = [Self::New, Self::Add, Self::Replace];

    fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Add => "add",
            Self::Replace => "replace",
        }
    }
}

pub struct Mark {
    id: String,
    pub run_id: i32,
    pub kind: Kind,
    /// See [`Tests::encode`].
    tests: String,
}

impl Mark {
    pub fn new(run_id: i32, kind: Kind, tests: &Tests) -> Self {
        let id = Uuid::new_v4().to_string();
        Self {
            id,
            run_id,
            kind,
            tests: tests.encode(),
        }
    }

    pub async fn insert(&self, transaction: &Transaction<'_>) -> Result<(), HttpError> {
        let insert = r#"
            INSERT INTO public.running_import ("importId", "runId", kind, tests, "seenAt")
            VALUES ($1::text::uuid, $2, $3, $4, clock_timestamp() AT TIME ZONE 'UTC')
        "#;
        let kind = self.kind.as_str();
        transaction
            .execute(insert, &[&self.id, &self.run_id, &kind, &self.tests])
            .await?;
        Ok(())
    }

    /// Says that the import goes on. `false` when it was given up.
    pub async fn renew(&self, db: &(impl GenericClient + Sync)) -> Result<bool, HttpError> {
        let renew = format!(
            r#"UPDATE public.running_import SET "seenAt" = clock_timestamp() AT TIME ZONE 'UTC'
               WHERE "importId" = $1::text::uuid AND {ALIVE}"#
        );
        Ok(db.execute(&renew, &[&self.id]).await? > 0)
    }

    /// Remembers the results that a part has added to a run that was there.
    pub async fn wrote(
        &self,
        transaction: &Transaction<'_>,
        results: &[String],
    ) -> Result<(), HttpError> {
        if self.kind != Kind::New {
            let insert = r#"
                INSERT INTO public.running_import_result
                SELECT $1::text::uuid, unnest($2::text[]::uuid[])
            "#;
            transaction.execute(insert, &[&self.id, &results]).await?;
        }
        Ok(())
    }

    /// The results of [`Mark::wrote`].
    pub async fn written(&self, transaction: &Transaction<'_>) -> Result<Vec<String>, HttpError> {
        let find = r#"
            SELECT "resultId"::text FROM public.running_import_result
            WHERE "importId" = $1::text::uuid
        "#;
        let rows = transaction.query(find, &[&self.id]).await?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    }

    pub async fn remove(&self, transaction: &Transaction<'_>) -> Result<(), HttpError> {
        let remove = r#"DELETE FROM public.running_import WHERE "importId" = $1::text::uuid"#;
        transaction.execute(remove, &[&self.id]).await?;
        Ok(())
    }

    /// The import is done. It makes good for one other import of the same tests
    /// that was interrupted, or may turn out to be. Returns the status that the
    /// run had before that one.
    pub async fn done(&self, transaction: &Transaction<'_>) -> Result<Option<String>, HttpError> {
        self.remove(transaction).await?;
        if self.kind == Kind::New {
            return Ok(None);
        }
        let find = r#"
            SELECT "importId"::text, tests, "statusBefore" FROM public.running_import
            WHERE "runId" = $1 AND kind = $2 AND NOT repeated
            ORDER BY "statusBefore" IS NULL, "seenAt"
        "#;
        let kind = self.kind.as_str();
        let others = transaction.query(find, &[&self.run_id, &kind]).await?;
        let own = Tests::decode(&self.tests).unwrap_or_default();
        // To replace more results than the other one is as good. To add more is
        // another import, whose results do not take the place of the lost ones.
        let only = self.kind == Kind::Add;
        let repeated = others
            .into_iter()
            .find(|row| Tests::decode(row.get(1)).is_some_and(|lost| own.make_good(&lost, only)));
        let Some(repeated) = repeated else {
            return Ok(None);
        };
        let repeat = r#"
            UPDATE public.running_import SET repeated = true WHERE "importId" = $1::text::uuid
        "#;
        let id: &str = repeated.get(0);
        transaction.execute(repeat, &[&id]).await?;
        let before: Option<String> = repeated.get(2);
        if before.is_some() {
            let forget = format!(
                r#"DELETE FROM public.running_import WHERE "runId" = $1 AND repeated AND NOT {ALIVE}"#
            );
            transaction.execute(&forget, &[&self.run_id]).await?;
        }
        Ok(before)
    }

    /// The import has left only a part of its results in the run. The caller
    /// ends the run as failed after this.
    pub async fn interrupt(&self, transaction: &Transaction<'_>) -> Result<(), HttpError> {
        // The run can be failed because of another one already.
        let interrupt = r#"
            UPDATE public.running_import AS import SET "statusBefore" = COALESCE(
                (SELECT max(other."statusBefore") FROM public.running_import AS other
                 WHERE other."runId" = run.id), run.status, 'running')
            FROM public.test_run AS run
            WHERE run.id = import."runId" AND import."importId" = $1::text::uuid
        "#;
        transaction.execute(interrupt, &[&self.id]).await?;
        let forget =
            r#"DELETE FROM public.running_import_result WHERE "importId" = $1::text::uuid"#;
        transaction.execute(forget, &[&self.id]).await?;
        Ok(())
    }
}

/// The run has an import that was interrupted and not repeated.
pub async fn has_interrupted(
    db: &(impl GenericClient + Sync),
    run_id: i32,
) -> Result<bool, HttpError> {
    let find = format!(
        r#"SELECT EXISTS (SELECT 1 FROM public.running_import WHERE "runId" = $1 AND NOT {ALIVE})"#
    );
    Ok(db.query_one(&find, &[&run_id]).await?.get(0))
}

/// Somebody says that the run is good as it is.
pub async fn forget_interrupted(
    db: &(impl GenericClient + Sync),
    run_id: i32,
) -> Result<(), HttpError> {
    let forget = format!(r#"DELETE FROM public.running_import WHERE "runId" = $1 AND NOT {ALIVE}"#);
    db.execute(&forget, &[&run_id]).await?;
    Ok(())
}

/// Locks the first run after this one that has the mark of an import whose server
/// is gone, and returns it with its project.
pub async fn next_abandoned(
    transaction: &Transaction<'_>,
    after: i32,
) -> Result<Option<(i32, String)>, HttpError> {
    let find = format!(
        r#"
        SELECT id, COALESCE("projectId", 'default') FROM public.test_run
        WHERE id > $1 AND id IN (SELECT "runId" FROM public.running_import WHERE {ALIVE} AND {OLD})
        ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED
    "#
    );
    let row = transaction.query_opt(&find, &[&after]).await?;
    Ok(row.map(|row| (row.get(0), row.get(1))))
}

/// Locks the marks of a run whose servers are gone, and says which of the imports
/// were repeated.
pub async fn abandoned(
    transaction: &Transaction<'_>,
    run_id: i32,
) -> Result<Vec<(Mark, bool)>, HttpError> {
    let find = format!(
        r#"
        SELECT "importId"::text, kind, tests, repeated FROM public.running_import
        WHERE "runId" = $1 AND {ALIVE} AND {OLD} FOR UPDATE
    "#
    );
    let rows = transaction.query(&find, &[&run_id]).await?;
    let marks = rows.iter().map(|row| {
        let kind: &str = row.get(1);
        let kind = Kind::ALL.into_iter().find(|known| known.as_str() == kind);
        let mark = Mark {
            id: row.get(0),
            run_id,
            kind: kind.expect("the table checks the kind"),
            tests: row.get(2),
        };
        (mark, row.get(3))
    });
    Ok(marks.collect())
}
