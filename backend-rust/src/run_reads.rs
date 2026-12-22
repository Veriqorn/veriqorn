//! Reads of test runs together with their statistics.

use serde_json::{Value, json};
use tokio_postgres::{Error, GenericClient, ToStatement};

/// One run of a project. Runs without a project belong to `default`.
pub(crate) const RUN_SQL: &str = r#"
SELECT json_build_object(
    'id', r.id,
    'uuid', r.uuid,
    'name', r.name,
    'status', r.status,
    'tags', r.tags,
    'environment', r.environment,
    'branch', r.branch,
    'projectId', r."projectId",
    'startTime', r."startTime",
    'endTime', r."endTime"
) AS run
FROM test_run AS r
WHERE r.id = $1
  AND (r."projectId" = $2 OR ($2 = 'default' AND r."projectId" IS NULL))
"#;

pub(crate) const RUN_STATS_SQL: &str = r#"
SELECT status::text AS status, COUNT(*)::BIGINT AS count
FROM test_result
WHERE "testRunId" = $1
GROUP BY "testRunId", status
"#;

// The tags are `json`, which can hold text that `jsonb` refuses. So the rows are
// built as `json` too: one such run must not break the whole list.
const RUN_LIST_SQL: &str = r#"
WITH filtered AS (
    SELECT r.id
    FROM test_run AS r
    WHERE (r."projectId" = $1 OR ($1 = 'default' AND r."projectId" IS NULL))
      AND ($2::text = '' OR r.status = $2)
      AND ($3::text = '' OR r.name ILIKE '%' || $3::text || '%')
      AND (NULLIF($4::text, '') IS NULL OR r."startTime" >= $4::timestamp)
      AND (NULLIF($5::text, '') IS NULL OR r."startTime" <= $5::timestamp)
      AND ($9::text = '' OR r.branch = $9)
), paged AS (
    SELECT r.*, row_number() OVER (ORDER BY __SORT_COLUMN__ __SORT_ORDER__, r.id __SORT_ORDER__) AS ordinal
    FROM test_run AS r
    INNER JOIN filtered AS f ON f.id = r.id
    ORDER BY __SORT_COLUMN__ __SORT_ORDER__, r.id __SORT_ORDER__
    LIMIT $6 OFFSET $7
), stats AS (
    SELECT tr."testRunId",
      COUNT(*)::bigint AS total,
      COUNT(*) FILTER (WHERE tr.status::text = 'passed')::bigint AS passed,
      COUNT(*) FILTER (WHERE tr.status::text = 'failed')::bigint AS failed,
      COUNT(*) FILTER (WHERE tr.status::text = 'skipped')::bigint AS skipped
    FROM test_result AS tr
    INNER JOIN paged AS p ON p.id = tr."testRunId"
    GROUP BY tr."testRunId"
)
SELECT json_build_object(
    'items', COALESCE(json_agg(json_build_object(
      'id', p.id, 'uuid', p.uuid, 'name', p.name, 'status', p.status,
      'tags', p.tags, 'environment', p.environment, 'branch', p.branch,
      'projectId', p."projectId", 'startTime', p."startTime", 'endTime', p."endTime",
      'stats', json_build_object(
        'total', COALESCE(s.total, 0), 'passed', COALESCE(s.passed, 0),
        'failed', COALESCE(s.failed, 0), 'skipped', COALESCE(s.skipped, 0),
        'broken', COALESCE(s.total, 0) - COALESCE(s.passed, 0) - COALESCE(s.failed, 0) - COALESCE(s.skipped, 0),
        'passRate', CASE WHEN COALESCE(s.total, 0) > 0
          THEN FLOOR((COALESCE(s.passed, 0)::double precision / s.total) * 100.0 + 0.5)::bigint ELSE 0 END
      )
    ) ORDER BY p.ordinal), '[]'::json),
    'total', (SELECT COUNT(*) FROM filtered), 'page', $8::bigint, 'limit', $6
) AS payload
FROM paged AS p
LEFT JOIN stats AS s ON s."testRunId" = p.id
"#;

pub(crate) const SORT_FIELDS: [&str; 3] = ["startTime", "name", "status"];

/// The list in the order of one of [`SORT_FIELDS`].
pub(crate) fn run_list_sql(sort_by: &str, ascending: bool) -> String {
    let column = match sort_by {
        "name" => "r.name",
        "status" => "r.status",
        _ => r#"r."startTime""#,
    };
    RUN_LIST_SQL
        .replace("__SORT_COLUMN__", column)
        .replace("__SORT_ORDER__", if ascending { "ASC" } else { "DESC" })
}

/// An empty text means no filter.
pub(crate) struct RunFilter<'a> {
    pub(crate) status: &'a str,
    /// A part of the name, as a pattern of `ILIKE`.
    pub(crate) search: &'a str,
    pub(crate) branch: &'a str,
    pub(crate) date_from: &'a str,
    pub(crate) date_to: &'a str,
    pub(crate) page: i64,
    pub(crate) limit: i64,
    pub(crate) offset: i64,
}

/// `statement` is [`run_list_sql`], as text or prepared. Returns `items`,
/// `total`, `page` and `limit`.
pub(crate) async fn fetch_runs(
    db: &(impl GenericClient + Sync),
    statement: &(impl ToStatement + ?Sized + Sync + Send),
    project: &str,
    filter: &RunFilter<'_>,
) -> Result<Value, Error> {
    let row = db
        .query_one(
            statement,
            &[
                &project,
                &filter.status,
                &filter.search,
                &filter.date_from,
                &filter.date_to,
                &filter.limit,
                &filter.offset,
                &filter.page,
                &filter.branch,
            ],
        )
        .await?;
    Ok(row.get("payload"))
}

/// `run_statement` is [`RUN_SQL`] and `stats_statement` is [`RUN_STATS_SQL`], as
/// text or prepared.
pub(crate) async fn fetch_run<S>(
    db: &(impl GenericClient + Sync),
    run_statement: &S,
    stats_statement: &S,
    project: &str,
    id: i32,
) -> Result<Option<Value>, Error>
where
    S: ToStatement + ?Sized + Sync + Send,
{
    let Some(row) = db.query_opt(run_statement, &[&id, &project]).await? else {
        return Ok(None);
    };
    let mut run: Value = row.get("run");
    let (mut total, mut passed, mut failed, mut skipped) = (0_i64, 0_i64, 0_i64, 0_i64);
    for row in db.query(stats_statement, &[&id]).await? {
        let count: i64 = row.get("count");
        total += count;
        match row.get::<_, &str>("status") {
            "passed" => passed += count,
            "failed" => failed += count,
            "skipped" => skipped += count,
            _ => {}
        }
    }
    let pass_rate = if total > 0 {
        ((passed as f64 / total as f64) * 100.0).round() as i64
    } else {
        0
    };
    run["stats"] = json!({
        "total": total,
        "passed": passed,
        "failed": failed,
        "skipped": skipped,
        "broken": total - passed - failed - skipped,
        "passRate": pass_rate,
    });
    Ok(Some(run))
}
