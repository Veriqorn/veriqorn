//! Administration of the object storage connections.

use crate::server::{
    auth::{AdminUser, SessionOnly},
    error::HttpError,
    http::{JsonBody, Reply, ok},
    routes::Routes,
    state::ServerState,
    storage::{
        self, Connection, Credentials, Endpoint, EndpointError, INSTALLATION_ID, Provider,
        StoredConnection,
    },
    timestamps,
    validation::{Fields, check as validate},
};
use axum::extract::{Path, State};
use serde_json::{Value, json};
use uuid::Uuid;

const STORAGE: &str = "/api/v1/system/storage";
const CONNECTIONS: &str = "/api/v1/system/storage/connections";
const CHECK: &str = "/api/v1/system/storage/connections/{id}/check";
const ACTIVATE: &str = "/api/v1/system/storage/connections/{id}/activate";

const MAX_CONNECTIONS: usize = 100;

pub fn routes() -> Routes {
    Routes::default()
        .get(STORAGE, settings)
        .post(CONNECTIONS, add)
        .post(CHECK, check)
        .post(ACTIVATE, activate)
}

async fn settings(
    State(state): State<ServerState>,
    AdminUser(_): AdminUser,
) -> Result<Reply, HttpError> {
    let stored = storage::load(&state).await?;
    let added = stored.connections.into_iter().map(|entry| entry.connection);
    let connections: Vec<Connection> = state
        .storage
        .installation()
        .into_iter()
        .chain(added)
        .collect();
    Ok(ok(json!({
        "activeConnectionId": stored.active_connection_id,
        "credentialsEncryptionConfigured": state.storage.encrypts_credentials(),
        "connections": connections,
    })))
}

async fn add(
    State(state): State<ServerState>,
    AdminUser(admin): AdminUser,
    _: SessionOnly,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let input = Input::read(&body)?;
    let connection = Connection {
        id: Uuid::new_v4().to_string(),
        name: input.name,
        provider: input.provider,
        endpoint: input.endpoint.origin(),
        region: input.region,
        bucket: Some(input.bucket),
        prefix: input.prefix,
        legacy: false,
        created_at: Some(timestamps::now()),
        last_checked_at: None,
    };
    let stored = StoredConnection {
        credentials: state.storage.encrypt(&connection.id, input.credentials)?,
        connection: connection.clone(),
    };
    storage::change(&state, &admin, |connections| {
        if connections.connections.len() >= MAX_CONNECTIONS {
            return Err(HttpError::conflict(
                "STORAGE_CONNECTION_LIMIT",
                "The installation already has 100 storage connections",
            ));
        }
        connections.connections.push(stored);
        Ok(())
    })
    .await?;
    Ok(ok(connection))
}

async fn check(
    State(state): State<ServerState>,
    AdminUser(admin): AdminUser,
    Path(id): Path<String>,
) -> Result<Reply, HttpError> {
    let checked_at = storage::check(&state, &id).await?;
    if id != INSTALLATION_ID {
        storage::change(&state, &admin, |connections| {
            connections.set_checked(&id, &checked_at)
        })
        .await?;
    }
    Ok(ok(json!({"checkedAt": checked_at})))
}

/// Only a storage that has just passed the check becomes active. From then on it
/// gets the files of all projects.
async fn activate(
    State(state): State<ServerState>,
    AdminUser(admin): AdminUser,
    _: SessionOnly,
    Path(id): Path<String>,
) -> Result<Reply, HttpError> {
    let checked_at = storage::check(&state, &id).await?;
    storage::change(&state, &admin, |connections| {
        if id != INSTALLATION_ID {
            connections.set_checked(&id, &checked_at)?;
        }
        connections.active_connection_id = Some(id.clone());
        Ok(())
    })
    .await?;
    Ok(ok(json!({"activeConnectionId": id})))
}

/// A connection request, see `packages/contracts/src/storage.ts`.
struct Input {
    provider: Provider,
    endpoint: Endpoint,
    name: String,
    region: String,
    bucket: String,
    prefix: String,
    credentials: Credentials,
}

impl Input {
    fn read(body: &Value) -> Result<Self, HttpError> {
        const FIELDS: [&str; 8] = [
            "name",
            "region",
            "bucket",
            "prefix",
            "accessKey",
            "secretKey",
            "sessionToken",
            "provider",
        ];
        const CODE: &str = "VALIDATION_ERROR";
        const MESSAGE: &str = "Request validation failed";

        let provider = validate(body, CODE, MESSAGE, |fields| {
            match body.get("provider").and_then(Value::as_str) {
                Some("s3") => Provider::S3,
                Some("minio") => Provider::Minio,
                _ => {
                    fields.push(
                        "provider",
                        "invalid_union",
                        "Invalid discriminator value. Expected 's3' | 'minio'",
                    );
                    Provider::S3
                }
            }
        })?;
        let mut address = None;
        let mut input = validate(body, CODE, MESSAGE, |fields| {
            let name = fields.text("name").trim().min(1).max(120).required();
            let region = fields
                .text("region")
                .trim()
                .test(is_region, "invalid_format", pattern("^[a-z0-9-]+$"))
                .max(63)
                .required();
            let bucket = fields
                .text("bucket")
                .trim()
                .min(3)
                .max(63)
                .test(
                    is_bucket,
                    "invalid_format",
                    pattern("^[a-z0-9][a-z0-9.-]+[a-z0-9]$"),
                )
                .required();
            let prefix = fields
                .text("prefix")
                .trim()
                .max(300)
                .test(is_prefix, "custom", "Invalid object prefix")
                .optional()
                .unwrap_or_default();
            let access_key = fields.text("accessKey").trim().min(1).max(256).required();
            let secret_key = fields.text("secretKey").min(1).max(4096).required();
            let session_token = fields.text("sessionToken").max(16384).optional();
            let mut known = FIELDS.to_vec();
            if provider == Provider::Minio {
                known.push("endpoint");
                let given = fields.text("endpoint").max(2048).required();
                match Endpoint::parse(&given) {
                    Err(EndpointError::Malformed) if body["endpoint"].is_string() => {
                        fields.push("endpoint", "invalid_format", "Invalid URL");
                    }
                    parsed => address = Some(parsed),
                }
            }
            refuse_unknown(fields, body, &known);
            Self {
                provider,
                endpoint: aws_endpoint(&region),
                name,
                region,
                bucket,
                prefix: prefix.trim_matches('/').to_owned(),
                credentials: Credentials {
                    access_key,
                    secret_key,
                    session_token,
                },
            }
        })?;
        if let Some(address) = address {
            input.endpoint = address.map_err(|_| {
                HttpError::bad_request(
                    "STORAGE_ENDPOINT_INVALID",
                    "MinIO endpoint must be an HTTP(S) server URL without a path or embedded credentials",
                )
            })?;
        }
        Ok(input)
    }
}

fn aws_endpoint(region: &str) -> Endpoint {
    let suffix = if region.starts_with("cn-") { ".cn" } else { "" };
    Endpoint {
        tls: true,
        host: format!("s3.{region}.amazonaws.com{suffix}"),
        port: 443,
    }
}

fn pattern(expression: &str) -> String {
    format!("Invalid string: must match pattern /{expression}/")
}

fn is_region(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn is_bucket(value: &str) -> bool {
    let edge = |byte: Option<&u8>| {
        byte.is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    };
    let bytes = value.as_bytes();
    bytes.len() >= 3
        && edge(bytes.first())
        && edge(bytes.last())
        && bytes
            .iter()
            .all(|byte| edge(Some(byte)) || *byte == b'.' || *byte == b'-')
}

fn is_prefix(value: &str) -> bool {
    !value.split('/').any(|part| part == "." || part == "..")
        && !value.contains(|c: char| c == '\\' || c.is_control())
}

fn refuse_unknown(fields: &mut Fields<'_>, body: &Value, known: &[&str]) {
    let unknown: Vec<String> = body
        .as_object()
        .into_iter()
        .flat_map(|object| object.keys())
        .filter(|key| !known.contains(&key.as_str()))
        .map(|key| format!("\"{key}\""))
        .collect();
    if !unknown.is_empty() {
        let noun = if unknown.len() == 1 { "key" } else { "keys" };
        let message = format!("Unrecognized {noun}: {}", unknown.join(", "));
        fields.push("", "unrecognized_keys", message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::testing::TestServer;

    fn request() -> Value {
        json!({
            "name": " AWS ", "provider": "s3", "region": "eu-west-1", "bucket": "veriqorn-tests",
            "prefix": "/evidence/", "accessKey": "test-access-key", "secretKey": "test-secret-key"
        })
    }

    /// The problems of a request with some fields changed. `<none>` removes one.
    fn problems(changes: Value) -> Vec<String> {
        let mut body = request();
        for (key, value) in changes.as_object().unwrap() {
            if value == "<none>" {
                body.as_object_mut().unwrap().remove(key);
            } else {
                body[key] = value.clone();
            }
        }
        match Input::read(&body) {
            Ok(_) => Vec::new(),
            Err(error) => match error.details {
                None => vec![error.code.to_owned()],
                Some(details) => details
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|issue| {
                        let text = |key: &str| issue[key].as_str().unwrap();
                        format!("{} {}: {}", text("code"), text("path"), text("message"))
                    })
                    .collect(),
            },
        }
    }

    #[test]
    fn requests_are_cleaned_up() {
        let input = Input::read(&request()).unwrap();
        assert_eq!(
            (input.name.as_str(), input.prefix.as_str()),
            ("AWS", "evidence")
        );
        assert_eq!(
            input.endpoint.origin(),
            "https://s3.eu-west-1.amazonaws.com"
        );
        let china = aws_endpoint("cn-north-1").origin();
        assert_eq!(china, "https://s3.cn-north-1.amazonaws.com.cn");
        let mut minio = request();
        minio["provider"] = "minio".into();
        minio["endpoint"] = "http://MinIO.internal:9000/".into();
        let input = Input::read(&minio).unwrap();
        assert_eq!(input.endpoint.origin(), "http://minio.internal:9000");
    }

    /// The expected texts come from the zod contract.
    #[test]
    fn problems_are_reported_in_contract_words() {
        assert!(problems(json!({"prefix": "<none>", "sessionToken": ""})).is_empty());
        for (changes, expected) in [
            (
                json!({"provider": "gcs", "name": 1}),
                vec![
                    "invalid_union provider: Invalid discriminator value. Expected 's3' | 'minio'",
                ],
            ),
            (
                json!({"region": "EU west"}),
                vec!["invalid_format region: Invalid string: must match pattern /^[a-z0-9-]+$/"],
            ),
            (
                json!({"bucket": "A"}),
                vec![
                    "too_small bucket: Too small: expected string to have >=3 characters",
                    "invalid_format bucket: Invalid string: must match pattern /^[a-z0-9][a-z0-9.-]+[a-z0-9]$/",
                ],
            ),
            (
                json!({"prefix": "a/../b"}),
                vec!["custom prefix: Invalid object prefix"],
            ),
            (
                json!({"prefix": "a\\b", "sessionToken": null}),
                vec![
                    "custom prefix: Invalid object prefix",
                    "invalid_type sessionToken: Invalid input: expected string, received null",
                ],
            ),
            (
                json!({"name": "  ", "accessKey": "<none>"}),
                vec![
                    "too_small name: Too small: expected string to have >=1 characters",
                    "invalid_type accessKey: Invalid input: expected string, received undefined",
                ],
            ),
            (
                json!({"zed": 1}),
                vec!["unrecognized_keys : Unrecognized key: \"zed\""],
            ),
            (
                json!({"endpoint": "http://x", "zed": 1}),
                vec!["unrecognized_keys : Unrecognized keys: \"endpoint\", \"zed\""],
            ),
            (
                json!({"provider": "minio"}),
                vec!["invalid_type endpoint: Invalid input: expected string, received undefined"],
            ),
            (
                json!({"provider": "minio", "endpoint": "not a url"}),
                vec!["invalid_format endpoint: Invalid URL"],
            ),
            (
                json!({"provider": "minio", "endpoint": "http://user:password@example.com/"}),
                vec!["STORAGE_ENDPOINT_INVALID"],
            ),
            (
                json!({"provider": "minio", "endpoint": "https://example.com/path"}),
                vec!["STORAGE_ENDPOINT_INVALID"],
            ),
        ] {
            assert_eq!(problems(changes.clone()), expected, "{changes}");
        }
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn connections_need_an_administrator_and_an_encryption_key() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (_, user) = server.user(&admin, "user@example.test").await;
        for (method, path) in [
            ("GET", "/api/v1/system/storage/"),
            ("POST", CONNECTIONS),
            ("POST", &CHECK.replace("{id}", "x")),
            ("POST", &ACTIVATE.replace("{id}", "x")),
        ] {
            let refused = server.refusal(method, path, &user, request()).await;
            assert_eq!(refused, "403 ADMIN_REQUIRED", "{method} {path}");
        }
        let settings = server.data("GET", STORAGE, &admin, Value::Null).await;
        let empty = json!({
            "activeConnectionId": null, "credentialsEncryptionConfigured": false, "connections": []
        });
        assert_eq!(settings, empty);
        let refused = server.refusal("POST", CONNECTIONS, &admin, request()).await;
        assert_eq!(refused, "503 STORAGE_ENCRYPTION_KEY_REQUIRED");
        for id in [INSTALLATION_ID, "x"] {
            for path in [CHECK, ACTIVATE] {
                let path = path.replace("{id}", id);
                let refused = server.refusal("POST", &path, &admin, Value::Null).await;
                assert_eq!(refused, "404 STORAGE_CONNECTION_NOT_FOUND");
            }
        }
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_withdrawn_role_stops_a_started_write() {
        let key = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc";
        let server = TestServer::start_with(&[("VERIQORN_STORAGE_ENCRYPTION_KEY", key)]).await;
        let admin = server.admin().await;
        let (id, user) = server.user(&admin, "user@example.test").await;
        let role =
            |role: &str| format!(r#"UPDATE public."user" SET role = '{role}' WHERE id = {id}"#);
        let db = server.database.db().await;
        db.batch_execute(&role("admin")).await.unwrap();
        let refused = server
            .refusal_after(&role("user"), "POST", CONNECTIONS, &user, request())
            .await;
        assert_eq!(refused, "403 ADMIN_REQUIRED");
        let settings = server.data("GET", STORAGE, &admin, Value::Null).await;
        assert_eq!(settings["connections"], json!([]));
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn concurrent_additions_are_all_kept_up_to_the_limit() {
        let key = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc";
        let server = TestServer::start_with(&[("VERIQORN_STORAGE_ENCRYPTION_KEY", key)]).await;
        let admin = server.admin().await;
        let add = async || server.call("POST", CONNECTIONS, &admin, request()).await;
        for _ in 0..24 {
            let (a, b, c, d) = tokio::join!(add(), add(), add(), add());
            for (status, reply) in [a, b, c, d] {
                assert!(status.is_success(), "{reply}");
            }
        }
        let results = tokio::join!(add(), add(), add(), add(), add());
        let statuses = [results.0, results.1, results.2, results.3, results.4];
        let refused = statuses.iter().filter(|(status, reply)| {
            status.as_u16() == 409 && reply["error"]["code"] == "STORAGE_CONNECTION_LIMIT"
        });
        assert_eq!(refused.count(), 1);
        let settings = server.data("GET", STORAGE, &admin, Value::Null).await;
        assert_eq!(settings["connections"].as_array().unwrap().len(), 100);

        let broken = "UPDATE public.settings SET value = '{}' WHERE key = 'objectStorageConfig'";
        server
            .database
            .db()
            .await
            .batch_execute(broken)
            .await
            .unwrap();
        let refused = server.refusal("GET", STORAGE, &admin, Value::Null).await;
        assert_eq!(refused, "503 STORAGE_CONFIG_INVALID");
    }
}
