use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde_json::{Value, json};
use tokio_postgres::{Client, Error};

pub(crate) const MAX_BRANDING_LOGO_BYTES: i32 = 8 * 1024 * 1024;
pub(crate) const BRANDING_LOGO_KEY: &str = "logo";

pub(super) async fn get_branding_logo(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;

    let (value, too_large) = read_branding_logo(&state.db).await.map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "SETTING_READ_FAILED",
            "Unable to read branding setting".into(),
        )
    })?;
    Ok(Json(json!({ "value": value, "tooLarge": too_large })))
}

pub(crate) async fn read_branding_logo(client: &Client) -> Result<(Option<String>, bool), Error> {
    let row = client
        .query_opt(
            "SELECT CASE WHEN octet_length(value) <= $1::integer THEN value ELSE NULL END, COALESCE(octet_length(value) > $1::integer, false) FROM public.settings WHERE key = $2 LIMIT 1",
            &[&MAX_BRANDING_LOGO_BYTES, &BRANDING_LOGO_KEY],
        )
        .await?;
    match row {
        Some(row) => Ok((row.try_get(0)?, row.try_get(1)?)),
        None => Ok((None, false)),
    }
}
