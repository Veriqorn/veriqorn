use crate::{ApiError, AppState, require_internal_token, session_users::read_session_user};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::hmac;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

const ISSUE_DOMAIN: &[u8] = b"veriqorn-rust-jwt-issue-v1\0";

pub(crate) struct SessionPolicy {
    key: hmac::Key,
    issuer: String,
    audience: String,
    proof_input: Vec<u8>,
}

impl SessionPolicy {
    pub(crate) fn new(secret: &str, issuer: String, audience: String) -> Self {
        let proof_input = json!(["veriqorn-rust-jwt-policy-v1", issuer, audience])
            .to_string()
            .into_bytes();
        Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes()),
            issuer,
            audience,
            proof_input,
        }
    }

    /// Signs an encoded claims object as a compact HS256 token.
    pub(crate) fn sign(&self, claims: &str) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256"}"#);
        let payload = URL_SAFE_NO_PAD.encode(claims);
        let signed = format!("{header}.{payload}");
        let signature = URL_SAFE_NO_PAD.encode(hmac::sign(&self.key, signed.as_bytes()).as_ref());
        format!("{signed}.{signature}")
    }

    /// Returns the account and its session version. `Ok(None)` is a rejected
    /// token; an error is a token this verifier does not understand.
    pub(crate) fn verify(&self, token: &str, now: u64) -> Result<Option<(i32, i32)>, ApiError> {
        let unsupported = || {
            ApiError(
                StatusCode::UNPROCESSABLE_ENTITY,
                "UNSUPPORTED_JWT",
                "JWT requires the compatibility verifier".into(),
            )
        };
        let (signed, signature) = token.rsplit_once('.').ok_or_else(unsupported)?;
        let (header, payload) = signed.split_once('.').ok_or_else(unsupported)?;
        let header = URL_SAFE_NO_PAD.decode(header).map_err(|_| unsupported())?;
        let header: JwtHeader = serde_json::from_slice(&header).map_err(|_| unsupported())?;
        if header.alg != "HS256" {
            return Err(unsupported());
        }
        let signature = URL_SAFE_NO_PAD
            .decode(signature)
            .map_err(|_| unsupported())?;
        if hmac::verify(&self.key, signed.as_bytes(), &signature).is_err() {
            return Ok(None);
        }

        let payload = URL_SAFE_NO_PAD.decode(payload).map_err(|_| unsupported())?;
        let claims: JwtClaims = serde_json::from_slice(&payload).map_err(|_| unsupported())?;
        let audience_matches = match &claims.aud {
            Audience::Single(audience) => audience == &self.audience,
            Audience::Multiple(audiences) => {
                audiences.iter().any(|audience| audience == &self.audience)
            }
        };
        if claims.iss != self.issuer || !audience_matches || claims.exp <= now {
            return Ok(None);
        }
        if claims.nbf.is_some_and(|not_before| not_before > now) {
            return Ok(None);
        }
        // Core-issued subjects are canonical integers. Older signed claims use the Bun verifier.
        let account = claims.sub.parse::<i32>().map_err(|_| unsupported())?;
        if account <= 0 || account.to_string() != claims.sub {
            return Err(unsupported());
        }
        Ok(Some((account, claims.sv.unwrap_or(0))))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JwtHeader {
    alg: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    Single(String),
    Multiple(Vec<String>),
}

#[derive(Deserialize)]
struct JwtClaims {
    sub: String,
    iss: String,
    aud: Audience,
    exp: u64,
    #[serde(rename = "iat")]
    _issued_at: u64,
    #[serde(default, deserialize_with = "not_before")]
    nbf: Option<u64>,
    sv: Option<i32>,
}

fn not_before<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(input).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct JwtSession {
    token: String,
    policy_proof: String,
}

#[derive(Deserialize)]
pub(super) struct SessionIssue {
    claims: String,
    proof: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionIssueClaims {
    sub: String,
    email: String,
    name: String,
    role: String,
    sv: i32,
    iss: String,
    aud: String,
    iat: u64,
    exp: u64,
}

pub(super) async fn issue_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<SessionIssue>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let policy = state
        .session_policy
        .as_ref()
        .filter(|_| state.session_signing_enabled)
        .ok_or_else(|| {
            ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "JWT_ISSUER_DISABLED",
                "Rust JWT issuance is disabled".into(),
            )
        })?;
    let bad_claims = || {
        ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "JWT_ISSUE_CLAIMS",
            "Invalid session claims".into(),
        )
    };
    if input.claims.len() > 4096 || input.proof.len() != 43 {
        return Err(bad_claims());
    }
    let proof = URL_SAFE_NO_PAD
        .decode(input.proof)
        .map_err(|_| bad_claims())?;
    let proof_input = [ISSUE_DOMAIN, input.claims.as_bytes()].concat();
    if hmac::verify(&policy.key, &proof_input, &proof).is_err() {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "JWT_POLICY_MISMATCH",
            "Rust JWT proof does not match the gateway".into(),
        ));
    }
    let claims: SessionIssueClaims =
        serde_json::from_str(&input.claims).map_err(|_| bad_claims())?;
    let now = now_seconds()?;
    let user_id: i32 = claims.sub.parse().map_err(|_| bad_claims())?;
    if user_id <= 0
        || user_id.to_string() != claims.sub
        || claims.sv < 0
        || claims.iss != policy.issuer
        || claims.aud != policy.audience
        || claims.iat.abs_diff(now) > 5
        || claims.iat.checked_add(86_400) != Some(claims.exp)
    {
        return Err(bad_claims());
    }
    let account = read_session_user(&state, user_id, claims.sv).await?;
    if account.get("email").and_then(Value::as_str) != Some(claims.email.as_str())
        || account.get("name").and_then(Value::as_str) != Some(claims.name.as_str())
        || account.get("role").and_then(Value::as_str) != Some(claims.role.as_str())
    {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "JWT_SESSION_CHANGED",
            "Session account changed".into(),
        ));
    }
    Ok(Json(json!({"token": policy.sign(&input.claims)})))
}

fn now_seconds() -> Result<u64, ApiError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| {
            ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "JWT_CLOCK_UNAVAILABLE",
                "Unable to read session clock".into(),
            )
        })
}

pub(super) async fn verify_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<JwtSession>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let policy = state.session_policy.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "JWT_VERIFIER_DISABLED",
            "Rust JWT verification is disabled".into(),
        )
    })?;
    let proof_matches = URL_SAFE_NO_PAD
        .decode(&input.policy_proof)
        .ok()
        .is_some_and(|proof| hmac::verify(&policy.key, &policy.proof_input, &proof).is_ok());
    if !proof_matches {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "JWT_POLICY_MISMATCH",
            "Rust JWT policy does not match the gateway".into(),
        ));
    }
    let now = now_seconds()?;
    let user = match policy.verify(&input.token, now)? {
        Some((id, version)) => read_session_user(&state, id, version).await?,
        None => Value::Null,
    };
    Ok(Json(json!({"user": user})))
}
