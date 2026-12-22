//! The storage connections that administrators add. They live in one row of
//! `settings` as JSON. The Bun backend reads and writes the same row.

use super::{
    SETTINGS_KEY, Storage,
    s3::{Credentials, Endpoint, S3, S3Error},
};
use crate::server::{
    auth::{CurrentUser, confirm_admin},
    error::HttpError,
    state::ServerState,
};
use axum::http::StatusCode;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use deadpool_postgres::GenericClient;
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// The id of the MinIO that is installed together with the server.
pub const INSTALLATION_ID: &str = "legacy-minio";
/// Bun takes the same lock before it changes the row.
const LOCK: i64 = 1_763_800_000;

/// What the API shows of a connection.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    pub id: String,
    pub name: String,
    pub provider: Provider,
    pub endpoint: String,
    pub region: String,
    /// `None` only for the MinIO of the installation, which has a bucket for
    /// each category.
    pub bucket: Option<String>,
    pub prefix: String,
    pub legacy: bool,
    pub created_at: Option<String>,
    pub last_checked_at: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Minio,
    S3,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minio => "minio",
            Self::S3 => "s3",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct StoredConnection {
    #[serde(flatten)]
    pub connection: Connection,
    /// Encrypted, see [`seal`].
    pub credentials: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Connections {
    version: u8,
    pub active_connection_id: Option<String>,
    pub connections: Vec<StoredConnection>,
}

impl Connections {
    pub fn find(&self, id: &str) -> Result<&StoredConnection, HttpError> {
        let mut connections = self.connections.iter();
        connections
            .find(|stored| stored.connection.id == id)
            .ok_or_else(not_found)
    }

    pub fn set_checked(&mut self, id: &str, checked_at: &str) -> Result<(), HttpError> {
        let mut connections = self.connections.iter_mut();
        let stored = connections
            .find(|stored| stored.connection.id == id)
            .ok_or_else(not_found)?;
        stored.connection.last_checked_at = Some(checked_at.to_owned());
        Ok(())
    }
}

fn not_found() -> HttpError {
    HttpError::not_found(
        "STORAGE_CONNECTION_NOT_FOUND",
        "Storage connection not found",
    )
}

fn unavailable(code: &'static str, message: &'static str) -> HttpError {
    HttpError::new(StatusCode::SERVICE_UNAVAILABLE, code, message)
}

/// Reads the connections and gives the database connection back at once.
pub async fn load(state: &ServerState) -> Result<Connections, HttpError> {
    let db = state.db().await?;
    read(&db, &state.storage).await
}

async fn read(db: &impl GenericClient, storage: &Storage) -> Result<Connections, HttpError> {
    let row = db
        .query_opt(
            "SELECT value FROM public.settings WHERE key = $1",
            &[&SETTINGS_KEY],
        )
        .await?;
    let Some(row) = row else {
        return Ok(Connections {
            version: 1,
            active_connection_id: storage
                .installation
                .is_some()
                .then(|| INSTALLATION_ID.to_owned()),
            connections: Vec::new(),
        });
    };
    match serde_json::from_str::<Connections>(row.get(0)) {
        Ok(connections) if connections.version == 1 => Ok(connections),
        _ => Err(unavailable(
            "STORAGE_CONFIG_INVALID",
            "Stored object storage settings are invalid",
        )),
    }
}

/// Changes the connections. Concurrent changes, also those of Bun, wait for each
/// other. The transaction checks again that `admin` still is one. An error leaves
/// the row as it was.
pub async fn change<T>(
    state: &ServerState,
    admin: &CurrentUser,
    action: impl FnOnce(&mut Connections) -> Result<T, HttpError>,
) -> Result<T, HttpError> {
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    confirm_admin(&transaction, admin).await?;
    transaction
        .execute("SELECT pg_advisory_xact_lock($1)", &[&LOCK])
        .await?;
    let mut connections = read(&transaction, &state.storage).await?;
    let result = action(&mut connections)?;
    let value = serde_json::to_string(&connections).map_err(HttpError::internal)?;
    transaction
        .execute(
            r#"
        INSERT INTO public.settings (key, value) VALUES ($1, $2)
        ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, "updatedAt" = now()
    "#,
            &[&SETTINGS_KEY, &value],
        )
        .await?;
    transaction.commit().await?;
    Ok(result)
}

/// The encrypted part of a connection, as Bun writes it.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Secrets {
    access_key: String,
    secret_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_token: Option<String>,
}

impl Storage {
    fn encryption_key(&self) -> Result<LessSafeKey, HttpError> {
        self.encryption_key
            .and_then(|key| UnboundKey::new(&AES_256_GCM, &key).ok())
            .map(LessSafeKey::new)
            .ok_or_else(|| {
                unavailable(
                    "STORAGE_ENCRYPTION_KEY_REQUIRED",
                    "Configure VERIQORN_STORAGE_ENCRYPTION_KEY with a 32-byte base64url key on the backend before saving storage credentials",
                )
            })
    }

    pub fn encrypt(&self, id: &str, credentials: Credentials) -> Result<String, HttpError> {
        let key = self.encryption_key()?;
        let secrets = Secrets {
            access_key: credentials.access_key,
            secret_key: credentials.secret_key,
            session_token: credentials.session_token,
        };
        let text = serde_json::to_vec(&secrets).map_err(HttpError::internal)?;
        let mut nonce = [0; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(HttpError::internal)?;
        seal(&key, id, nonce, text).map_err(HttpError::internal)
    }

    /// The client of a connection.
    pub fn client(&self, stored: &StoredConnection) -> Result<S3, HttpError> {
        let key = self.encryption_key()?;
        let connection = &stored.connection;
        let secrets = open(&key, &connection.id, &stored.credentials)
            .and_then(|text| serde_json::from_slice::<Secrets>(&text).ok());
        let (Some(secrets), Ok(endpoint)) = (secrets, Endpoint::parse(&connection.endpoint)) else {
            return Err(unavailable(
                "STORAGE_CREDENTIALS_UNAVAILABLE",
                "Storage credentials cannot be decrypted; check the backend encryption key",
            ));
        };
        Ok(S3 {
            endpoint,
            region: Some(connection.region.clone()),
            credentials: Credentials {
                access_key: secrets.access_key,
                secret_key: secrets.secret_key,
                session_token: secrets.session_token.filter(|token| !token.is_empty()),
            },
            virtual_host: connection.provider == Provider::S3,
            guarded: true,
            network: self.network.clone(),
            learned_region: Arc::default(),
        })
    }
}

/// Encrypts with AES-256-GCM: `v1:<nonce>:<ciphertext>:<tag>` in base64url. The
/// id is authenticated, so credentials cannot move to another connection.
fn seal(
    key: &LessSafeKey,
    id: &str,
    nonce: [u8; NONCE_LEN],
    mut text: Vec<u8>,
) -> Result<String, ring::error::Unspecified> {
    let tag = key.seal_in_place_separate_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(id),
        &mut text,
    )?;
    let [nonce, text, tag] =
        [nonce.as_slice(), &text, tag.as_ref()].map(|part| URL_SAFE_NO_PAD.encode(part));
    Ok(format!("v1:{nonce}:{text}:{tag}"))
}

fn open(key: &LessSafeKey, id: &str, sealed: &str) -> Option<Vec<u8>> {
    let parts: Vec<&str> = sealed.split(':').collect();
    let ["v1", nonce, text, tag] = parts[..] else {
        return None;
    };
    let nonce = URL_SAFE_NO_PAD.decode(nonce).ok()?.try_into().ok()?;
    let mut text = URL_SAFE_NO_PAD.decode(text).ok()?;
    let length = text.len();
    text.extend(URL_SAFE_NO_PAD.decode(tag).ok()?);
    key.open_in_place(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(id),
        &mut text,
    )
    .ok()?;
    text.truncate(length);
    Some(text)
}

/// The failure of a check for the API. The cause goes to the log only.
pub fn check_failed(id: &str, error: &S3Error) -> HttpError {
    let refusal = HttpError::new(
        StatusCode::BAD_GATEWAY,
        "STORAGE_CONNECTION_CHECK_FAILED",
        "Storage check failed. Verify the endpoint, region, bucket, credentials, and object read/write/delete permissions. A test object may need cleanup under .veriqorn-check.",
    );
    eprintln!(
        "[{}] Check of storage connection {id} failed: {error}",
        refusal.correlation_id
    );
    refusal
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::outbound;

    /// A row that the Bun backend wrote with the key `[7; 32]`.
    const BUN_ROW: &str = r#"{"version":1,"activeConnectionId":null,"connections":[
        {"id":"d317109f-91d7-48b9-ba9d-c19de7e4636e","name":"Synthetic","provider":"minio",
         "endpoint":"http://minio.internal:9000","region":"eu-west-1","bucket":"veriqorn-tests",
         "prefix":"evidence","legacy":false,"createdAt":"2026-12-22T04:16:40.761Z",
         "lastCheckedAt":null,"credentials":"v1:T63ONpD-aYE0VEj6:eNSope6q_lAAknlK4UdHQAdA9lOu5JDKYYZSSSUL53vQVPBVXRrjhZXYtSHgdBuy5Q-Y0Zf-qKyS0L9hkissUuQIOyP8Jlu5zmmXFoO1eSYagomzK_93HICDlC68Y8WnJNc:zOpjzs3wi29GQICE4KWg9g"},
        {"id":"04823583-1f1a-4f8f-95f9-f37c3a723092","name":"S3","provider":"s3",
         "endpoint":"https://s3.cn-north-1.amazonaws.com.cn","region":"cn-north-1",
         "bucket":"veriqorn.tests","prefix":"","legacy":false,
         "createdAt":"2026-12-22T04:16:40.767Z","lastCheckedAt":null,
         "credentials":"v1:G6oxyzTTMLj0fpKZ:ggBlc7ggWRTcbRRNrk2_cjWAocfEG44WwUKPGXTJoSCmDGWGAn8-q-PRet86DOlCyMatrsz3MXaHB2DMCA:mGmlLWnCp0VD6VYpe84Ltg"}]}"#;

    fn storage(key: Option<[u8; 32]>) -> Storage {
        let config = super::super::StorageConfig {
            installation: None,
            encryption_key: key,
            inline_max_bytes: 0,
            network: super::super::s3::Network::new(outbound::trust(None).unwrap()),
        };
        Storage::new(&config)
    }

    #[test]
    fn connections_of_bun_open_with_the_same_key() {
        let row: Connections = serde_json::from_str(BUN_ROW).unwrap();
        let bun = storage(Some([7; 32]));
        let minio = bun.client(&row.connections[0]).unwrap();
        assert_eq!(minio.endpoint.origin(), "http://minio.internal:9000");
        assert_eq!(minio.credentials.access_key, "test-access-key");
        assert_eq!(minio.credentials.secret_key, "test-secret-kéy");
        let token = minio.credentials.session_token.as_deref();
        assert_eq!(token, Some("test-session-token"));
        assert!(!minio.virtual_host);
        let s3 = bun.client(&row.connections[1]).unwrap();
        assert!(s3.virtual_host && s3.credentials.session_token.is_none());

        // The row keeps its shape, so Bun can read it again.
        let original: serde_json::Value = serde_json::from_str(BUN_ROW).unwrap();
        assert_eq!(serde_json::to_value(&row).unwrap(), original);

        let refusal = |storage: Storage, stored: &StoredConnection| {
            storage.client(stored).err().map(|error| error.code)
        };
        let unavailable = Some("STORAGE_CREDENTIALS_UNAVAILABLE");
        assert_eq!(
            refusal(storage(Some([8; 32])), &row.connections[0]),
            unavailable
        );
        assert_eq!(
            refusal(storage(None), &row.connections[0]),
            Some("STORAGE_ENCRYPTION_KEY_REQUIRED")
        );
        // Credentials belong to one connection.
        let mut moved = row.connections[0].clone();
        moved.connection.id = row.connections[1].connection.id.clone();
        assert_eq!(refusal(bun, &moved), unavailable);
    }

    #[test]
    fn new_credentials_are_encrypted_with_a_fresh_nonce() {
        let storage = storage(Some([7; 32]));
        let mut stored: StoredConnection = serde_json::from_str::<Connections>(BUN_ROW)
            .unwrap()
            .connections[0]
            .clone();
        let mut encrypt = || {
            let credentials = Credentials {
                access_key: "access".into(),
                secret_key: "synthetic-secret".into(),
                session_token: None,
            };
            stored.credentials = storage.encrypt(&stored.connection.id, credentials).unwrap();
            assert!(!stored.credentials.contains("synthetic"));
            let opened = storage.client(&stored).unwrap().credentials;
            assert_eq!(opened.secret_key, "synthetic-secret");
            stored.credentials.clone()
        };
        assert_ne!(encrypt(), encrypt());
    }
}
