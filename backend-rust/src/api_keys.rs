use serde_json::Value;
use tokio_postgres::{Client, Error};

pub(crate) struct NewApiKey {
    pub(crate) key_hash: String,
    pub(crate) key_prefix: String,
    pub(crate) name: String,
    pub(crate) expires_at: Option<String>,
    pub(crate) time_zone: String,
}

/// Stores a key and returns it, or `None` when the account does not exist.
pub(crate) async fn insert_api_key(
    client: &Client,
    user_id: i32,
    input: &NewApiKey,
) -> Result<Option<Value>, Error> {
    let row = client
        .query_opt(
            r#"
        WITH inserted AS (
            INSERT INTO public.api_key ("userId", "keyHash", "keyPrefix", name, "expiresAt")
            SELECT account.id, $2, $3, $4, $5::text::timestamptz AT TIME ZONE $6
            FROM public."user" AS account WHERE account.id = $1
            RETURNING id, "keyPrefix", name, "createdAt", "lastUsedAt", "expiresAt"
        ) SELECT row_to_json(inserted) FROM inserted
    "#,
            &[
                &user_id,
                &input.key_hash,
                &input.key_prefix,
                &input.name,
                &input.expires_at,
                &input.time_zone,
            ],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

/// Deletes a key that belongs to the account.
pub(crate) async fn delete_api_key(
    client: &Client,
    user_id: i32,
    key_id: i32,
) -> Result<bool, Error> {
    let deleted = client
        .execute(
            "DELETE FROM public.api_key WHERE id = $1 AND \"userId\" = $2",
            &[&key_id, &user_id],
        )
        .await?;
    Ok(deleted == 1)
}

/// Lists the keys of an account, newest first. Hashes are never returned.
pub(crate) async fn fetch_api_keys(client: &Client, user_id: i32) -> Result<Value, Error> {
    let row = client
        .query_one(
            r#"
        SELECT COALESCE(json_agg(keys ORDER BY "createdAt" DESC), '[]'::json)
        FROM (
            SELECT id, "keyPrefix", name, "createdAt", "lastUsedAt", "expiresAt"
            FROM public.api_key WHERE "userId" = $1
        ) AS keys
    "#,
            &[&user_id],
        )
        .await?;
    Ok(row.get(0))
}
