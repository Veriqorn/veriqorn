use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde_json::{Value, json};

const MAX_BRANDING_LOGO_BYTES: i32 = 8 * 1024 * 1024;

pub(super) async fn get_branding_logo(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;

    let row = state
        .db
        .query_opt(
            "SELECT CASE WHEN octet_length(value) <= $1::integer THEN value ELSE NULL END, COALESCE(octet_length(value) > $1::integer, false) FROM public.settings WHERE key = $2 LIMIT 1",
            &[&MAX_BRANDING_LOGO_BYTES, &"logo"],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "SETTING_READ_FAILED",
                "Unable to read branding setting".into(),
            )
        })?;

    let (value, too_large) = match row {
        Some(row) => {
            let value = row.try_get::<_, Option<String>>(0).map_err(|_| {
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "SETTING_READ_FAILED",
                    "Unable to read branding setting".into(),
                )
            })?;
            let too_large = row.try_get::<_, bool>(1).map_err(|_| {
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "SETTING_READ_FAILED",
                    "Unable to read branding setting".into(),
                )
            })?;
            (value, too_large)
        }
        None => (None, false),
    };

    Ok(Json(json!({ "value": value, "tooLarge": too_large })))
}
