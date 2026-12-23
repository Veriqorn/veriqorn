use serde_json::Value;
use tokio_postgres::{Client, Error};

/// Lists the projects an account can open. Archived projects are returned only
/// to platform administrators.
pub(crate) async fn fetch_projects(
    client: &Client,
    user_id: i32,
    include_archived: bool,
) -> Result<Value, Error> {
    let row = client
        .query_one(
            r#"
        SELECT COALESCE(json_agg(projects ORDER BY "isDefault" DESC, name ASC), '[]'::json)
        FROM (
            SELECT project.id, project.name, project.key, project.description,
                project."isDefault", project."isArchived", project."createdAt", project."updatedAt"
            FROM public.project AS project
            CROSS JOIN public."user" AS account
            WHERE account.id = $1
              AND (NOT project."isArchived" OR ($2 AND account.role = 'admin'))
              AND (account.role = 'admin' OR EXISTS (
                  SELECT 1 FROM public.project_membership AS membership
                  WHERE membership."projectId" = project.id AND membership."userId" = account.id
                    AND membership."projectRole" IN ('viewer', 'maintainer', 'owner')
              ))
        ) AS projects
    "#,
            &[&user_id, &include_archived],
        )
        .await?;
    Ok(row.get(0))
}
