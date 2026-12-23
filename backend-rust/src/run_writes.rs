use serde_json::json;
use tokio_postgres::{Error, GenericClient};

/// A new run. `start_time` is an ISO time, and `time_zone` is the zone that the
/// timestamp columns of the database are in.
pub struct CreateRun {
    pub(crate) project_id: String,
    pub(crate) name: String,
    pub(crate) uuid: String,
    pub(crate) tags: Vec<String>,
    pub(crate) environment: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) start_time: String,
    pub(crate) time_zone: String,
}

/// Starts a run and returns its id.
pub(crate) async fn insert_run(
    db: &(impl GenericClient + Sync),
    run: &CreateRun,
) -> Result<i32, Error> {
    let tags = json!(run.tags).to_string();
    let row = db
        .query_one(
            r#"
        INSERT INTO test_run (name, status, "startTime", tags, environment, branch, uuid, "projectId")
        VALUES ($1, 'running', $2::text::timestamptz AT TIME ZONE $3, $4::text::json, $5, $6, $7, $8)
        RETURNING id
    "#,
            &[
                &run.name,
                &run.start_time,
                &run.time_zone,
                &tags,
                &run.environment,
                &run.branch,
                &run.uuid,
                &run.project_id,
            ],
        )
        .await?;
    Ok(row.get(0))
}

/// Sets the final status and the end of a run. Returns `false` when the project
/// has no such run.
pub(crate) async fn end_run(
    db: &(impl GenericClient + Sync),
    project: &str,
    id: i32,
    status: &str,
    end_time: &str,
    time_zone: &str,
) -> Result<bool, Error> {
    let changed = db
        .execute(
            r#"
        UPDATE test_run SET status = $1, "endTime" = $2::text::timestamptz AT TIME ZONE $3
        WHERE id = $4 AND ("projectId" = $5 OR ($5 = 'default' AND "projectId" IS NULL))
    "#,
            &[&status, &end_time, &time_zone, &id, &project],
        )
        .await?;
    Ok(changed == 1)
}
