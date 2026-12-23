use serde_json::Value;
use tokio_postgres::{Client, Error, Transaction};

/// Whether the account is an administrator now. Its row stays locked, so nobody
/// can withdraw the role before the transaction ends.
pub(crate) async fn lock_admin(transaction: &Transaction<'_>, id: i32) -> Result<bool, Error> {
    let admin = transaction
        .query_opt(
            r#"SELECT id FROM public."user" WHERE id = $1 AND role = 'admin' FOR SHARE"#,
            &[&id],
        )
        .await?;
    Ok(admin.is_some())
}

/// Ends every session of the account.
pub(crate) async fn end_sessions(client: &Client, user_id: i32) -> Result<(), Error> {
    client
        .execute(
            r#"
        UPDATE public."user" SET "sessionVersion" = "sessionVersion" + 1 WHERE id = $1
    "#,
            &[&user_id],
        )
        .await?;
    Ok(())
}

/// Replaces the password and ends every session. Returns `false` when the
/// session version changed since it was read.
pub(crate) async fn replace_password(
    client: &Client,
    user_id: i32,
    expected_session_version: i32,
    password_hash: &str,
) -> Result<bool, Error> {
    let changed = client
        .execute(
            r#"
        UPDATE public."user" SET password = $3, "sessionVersion" = $2 + 1
        WHERE id = $1 AND COALESCE("sessionVersion", 0) = $2
    "#,
            &[&user_id, &expected_session_version, &password_hash],
        )
        .await?;
    Ok(changed == 1)
}

/// Changes the display name and returns the saved account.
pub(crate) async fn rename_account(
    client: &Client,
    user_id: i32,
    name: &str,
) -> Result<Option<Value>, Error> {
    let row = client.query_opt(r#"
        UPDATE public."user" SET name = $2 WHERE id = $1
        RETURNING json_build_object('sub', id::text, 'name', name, 'email', email, 'role', role::text)
    "#, &[&user_id, &name]).await?;
    Ok(row.map(|row| row.get(0)))
}
