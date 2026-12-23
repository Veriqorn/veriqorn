use serde_json::Value;
use std::collections::HashSet;
use tokio_postgres::{Error, GenericClient, Transaction};

/// `project.key` is `varchar(120)`.
const KEY_LENGTH: usize = 120;

pub(crate) struct CreateProject {
    pub(crate) id: String,
    pub(crate) key: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) is_default: bool,
}

/// Serializes the choice of project keys and of the default project.
///
/// The lock is a statement of its own on purpose. A statement reads the data as
/// of its start, so one that takes the lock itself does not see what the
/// previous holder wrote. Take the lock before any row lock.
pub(crate) async fn lock_projects(transaction: &Transaction<'_>) -> Result<(), Error> {
    transaction
        .execute(
            "SELECT pg_advisory_xact_lock(6924751820119534001::bigint)",
            &[],
        )
        .await?;
    Ok(())
}

/// The first unused key: `base`, `base-1`, `base-2`, … `None` when it does not
/// fit into the column. Keys of the project `id` itself count as unused.
pub(crate) async fn free_key(
    client: &impl GenericClient,
    id: &str,
    base: &str,
) -> Result<Option<String>, Error> {
    let taken: HashSet<String> = client
        .query(
            r#"
        SELECT key FROM public.project
        WHERE id <> $2 AND (key = $1 OR starts_with(key, $1 || '-'))
    "#,
            &[&base, &id],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let mut key = base.to_owned();
    let mut suffix = 1;
    while taken.contains(&key) {
        key = format!("{base}-{suffix}");
        suffix += 1;
    }
    // A slug is ASCII, so bytes are characters.
    Ok((key.len() <= KEY_LENGTH).then_some(key))
}

/// Moves the default flag to the project. The order matters: the database
/// accepts one default project at a time.
pub(crate) async fn move_default(transaction: &Transaction<'_>, id: &str) -> Result<(), Error> {
    transaction
        .execute(
            r#"
        UPDATE public.project SET "isDefault" = false, "updatedAt" = now()
        WHERE "isDefault" AND id <> $1
    "#,
            &[&id],
        )
        .await?;
    transaction
        .execute(
            r#"
        UPDATE public.project SET "isDefault" = true, "updatedAt" = now()
        WHERE id = $1 AND NOT "isDefault"
    "#,
            &[&id],
        )
        .await?;
    Ok(())
}

/// Creates a project under the first free key derived from the requested one.
/// Returns `false` when there is no such key. The caller checks the rights and
/// holds the lock of [`lock_projects`].
pub(crate) async fn insert_project(
    transaction: &Transaction<'_>,
    request: &CreateProject,
) -> Result<bool, Error> {
    let base_key = slugify_project_key(&request.key);
    // A writer that does not take the lock can still take the key between the
    // two statements.
    for _ in 0..8 {
        let Some(key) = free_key(transaction, &request.id, &base_key).await? else {
            return Ok(false);
        };
        let inserted = transaction
            .execute(
                r#"
            INSERT INTO public.project (id, key, name, description, "isDefault", "isArchived")
            VALUES ($1, $2, $3, $4, false, false)
            ON CONFLICT (key) DO NOTHING
        "#,
                &[&request.id, &key, &request.name, &request.description],
            )
            .await?;
        if inserted == 1 {
            if request.is_default {
                move_default(transaction, &request.id).await?;
            }
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn slugify_project_key(value: &str) -> String {
    let mut key = String::new();
    let mut separator_pending = false;
    for character in value.trim().to_lowercase().chars() {
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            if separator_pending && !key.is_empty() {
                key.push('-');
            }
            key.push(character);
            separator_pending = false;
        } else if !key.is_empty() {
            separator_pending = true;
        }
    }
    if key.is_empty() {
        "project".into()
    } else {
        key
    }
}

pub(crate) enum ArchiveOutcome {
    Archived(Value),
    NotFound,
    Forbidden,
    IsDefault,
    AlreadyArchived,
    Unchanged,
}

/// Archives a project as its owner or a platform administrator.
pub(crate) async fn archive(
    writer: &impl GenericClient,
    project: &str,
    actor_id: i32,
) -> Result<ArchiveOutcome, Error> {
    let row = writer
        .query_one(
            r#"
        WITH allowed AS MATERIALIZED (
            SELECT target.id, target."isDefault", target."isArchived"
            FROM public.project AS target
            CROSS JOIN public."user" AS account
            WHERE target.id = $1 AND account.id = $2
              AND (account.role = 'admin' OR EXISTS (
                  SELECT 1 FROM public.project_membership AS member
                  WHERE member."projectId" = target.id AND member."userId" = account.id
                    AND member."projectRole" = 'owner'
              ))
            FOR UPDATE OF target
        ), changed AS (
            UPDATE public.project AS target
            SET "isArchived" = TRUE, "isDefault" = FALSE, "updatedAt" = now()
            FROM allowed
            WHERE target.id = allowed.id AND NOT allowed."isDefault" AND NOT allowed."isArchived"
            RETURNING target.id, target.name, target.key, target.description,
                target."isDefault", target."isArchived", target."createdAt", target."updatedAt"
        )
        SELECT EXISTS (SELECT 1 FROM public.project WHERE id = $1),
            EXISTS (SELECT 1 FROM allowed),
            COALESCE((SELECT "isDefault" FROM public.project WHERE id = $1), FALSE),
            COALESCE((SELECT "isArchived" FROM public.project WHERE id = $1), FALSE),
            (SELECT json_build_object(
                'id', changed.id, 'name', changed.name, 'key', changed.key,
                'description', changed.description, 'isDefault', changed."isDefault",
                'isArchived', changed."isArchived", 'createdAt', changed."createdAt",
                'updatedAt', changed."updatedAt"
            ) FROM changed) AS project
    "#,
            &[&project, &actor_id],
        )
        .await?;
    Ok(if !row.get::<_, bool>(0) {
        ArchiveOutcome::NotFound
    } else if !row.get::<_, bool>(1) {
        ArchiveOutcome::Forbidden
    } else if row.get::<_, bool>(2) {
        ArchiveOutcome::IsDefault
    } else if row.get::<_, bool>(3) {
        ArchiveOutcome::AlreadyArchived
    } else {
        row.get::<_, Option<Value>>(4)
            .map_or(ArchiveOutcome::Unchanged, ArchiveOutcome::Archived)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::testing::TestDatabase;
    use deadpool_postgres::Object;

    fn project(id: &str, name: &str) -> CreateProject {
        CreateProject {
            id: id.into(),
            key: name.into(),
            name: name.into(),
            description: None,
            is_default: true,
        }
    }

    /// One write as the server does it: under the lock, in a transaction.
    async fn create(db: &mut Object, request: CreateProject) -> bool {
        let transaction = db.transaction().await.unwrap();
        lock_projects(&transaction).await.unwrap();
        let created = insert_project(&transaction, &request).await.unwrap();
        transaction.commit().await.unwrap();
        created
    }

    async fn mark(db: &mut Object, id: &str) {
        let transaction = db.transaction().await.unwrap();
        lock_projects(&transaction).await.unwrap();
        move_default(&transaction, id).await.unwrap();
        transaction.commit().await.unwrap();
    }

    /// The lock alone keeps one default, also while the database does not.
    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn writes_at_once_keep_one_default_project() {
        // Once without the constraints of the server, once with them.
        for constrained in [false, true] {
            let database = TestDatabase::create().await;
            database.prepare(&[]).await.unwrap();
            let mut db = database.db().await;
            if !constrained {
                db.batch_execute(
                    r#"
                    DROP TRIGGER veriqorn_one_default_project ON public.project;
                    DROP INDEX public."UQ_project_isDefault";
                "#,
                )
                .await
                .unwrap();
            }
            let (mut one, mut two) = (database.db().await, database.db().await);
            let marked = r#"SELECT string_agg(id, ',') FROM public.project WHERE "isDefault""#;

            let open = db.transaction().await.unwrap();
            lock_projects(&open).await.unwrap();
            let (a, b, ()) = tokio::join!(
                create(&mut one, project("a", "Shop")),
                create(&mut two, project("b", "Shop")),
                async {
                    database.wait_for_blocked(2).await;
                    open.commit().await.unwrap();
                }
            );
            assert!(a && b);
            let holder: String = db.query_one(marked, &[]).await.unwrap().get(0);
            assert!(holder == "a" || holder == "b", "{holder}");

            let open = db.transaction().await.unwrap();
            lock_projects(&open).await.unwrap();
            tokio::join!(mark(&mut one, "a"), mark(&mut two, "default"), async {
                database.wait_for_blocked(2).await;
                open.commit().await.unwrap();
            });
            let holder: String = db.query_one(marked, &[]).await.unwrap().get(0);
            assert!(holder == "a" || holder == "default", "{holder}");
        }
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_key_without_room_for_a_suffix_is_refused() {
        let database = TestDatabase::create().await;
        database.prepare(&[]).await.unwrap();
        let mut db = database.db().await;
        let longest = "n".repeat(KEY_LENGTH);
        assert!(create(&mut db, project("a", &longest)).await);
        assert!(!create(&mut db, project("b", &longest)).await);
        // The key stays free for its own project, and for no other one.
        assert_eq!(
            free_key(&**db, "a", &longest).await.unwrap(),
            Some(longest.clone())
        );
        assert_eq!(free_key(&**db, "default", &longest).await.unwrap(), None);
    }
}
