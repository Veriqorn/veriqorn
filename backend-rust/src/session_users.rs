use serde_json::Value;
use tokio_postgres::{Client, Error};

/// Reads the account behind a session, or `None` when the session was revoked.
pub(crate) async fn fetch_session_user(
    client: &Client,
    user_id: i32,
    version: i32,
) -> Result<Option<Value>, Error> {
    let row = client
        .query_opt(
            r#"
        SELECT json_build_object('sub', id::text, 'email', email, 'name', name, 'role', role::text)
        FROM public."user" WHERE id = $1 AND COALESCE("sessionVersion", 0) = $2
    "#,
            &[&user_id, &version],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

/// Reads an API key and its account by the SHA-256 hash of the raw key.
pub(crate) async fn fetch_api_key(client: &Client, key_hash: &str) -> Result<Option<Value>, Error> {
    let row = client.query_opt(r#"
        SELECT json_build_object('id', key.id, 'expiresAt', key."expiresAt",
            'user', json_build_object('sub', account.id::text, 'email', account.email, 'name', account.name, 'role', account.role::text))
        FROM public.api_key AS key JOIN public."user" AS account ON account.id = key."userId"
        WHERE key."keyHash" = $1
    "#, &[&key_hash]).await?;
    Ok(row.map(|row| row.get(0)))
}

/// Stores the last use of a key. Returns `false` when the key no longer exists,
/// so a revoked key is never written back.
pub(crate) async fn record_api_key_use(
    client: &Client,
    id: i32,
    key_hash: &str,
    used_at: &str,
    time_zone: &str,
) -> Result<bool, Error> {
    let changed = client
        .execute(
            r#"
        UPDATE public.api_key SET "lastUsedAt" = $3::text::timestamptz AT TIME ZONE $4
        WHERE id = $1 AND "keyHash" = $2
    "#,
            &[&id, &key_hash, &used_at, &time_zone],
        )
        .await?;
    Ok(changed == 1)
}
