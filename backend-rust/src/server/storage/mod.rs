//! Where the content of attachments lives: in PostgreSQL, or in MinIO or S3.
//!
//! To store content, take a [`writer`], open a [`Writer::batch`] and call
//! [`Batch::save`]. Put what it returns into the columns of `test_attachment`,
//! then finish with [`Batch::commit`]. A batch that is dropped before that
//! deletes its objects, so a failed import leaves nothing behind.
//!
//! To get content back, build an [`ObjectLocation`] from the row and call
//! [`read`].
//!
//! An object is never overwritten: each save writes a new key. After the commit
//! of a new version, [`discard`] the old object.

mod config;
mod connections;
mod delete;
#[cfg(test)]
mod fake;
mod rows;
mod s3;
#[cfg(test)]
mod tests;

pub use config::StorageConfig;
pub use connections::{
    Connection, INSTALLATION_ID, Provider, StoredConnection, change, check_failed, load,
};
pub use delete::discard;
pub use rows::{objects_of_results, objects_of_runs};
pub use s3::{Credentials, Endpoint, EndpointError};

use super::{error::HttpError, state::ServerState, timestamps};
use crate::result_writes::AttachmentContent;
use axum::{
    body::{Body, Bytes},
    http::StatusCode,
};
use deadpool_postgres::Transaction;
use delete::Unclaimed;
use ring::rand::{SecureRandom, SystemRandom};
use s3::{Download, Network, Payload, S3, S3Error};
use std::{
    fmt,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::sync::Semaphore;
use tokio_postgres::{
    Row,
    error::{DbError, Severity},
};
use uuid::Uuid;

/// The row of `settings` with the connections. The settings API must refuse it.
pub const SETTINGS_KEY: &str = "objectStorageConfig";
/// The limit of the column `objectKey`, and of S3 itself, in bytes.
const MAX_KEY: usize = 1024;
const MAX_FILE_NAME: usize = 200;
/// The limit of the column `size`, for a row that has none.
const MAX_SIZE: u64 = i32::MAX as u64;

/// The storages that the environment configures, and how to open the others.
pub struct Storage {
    installation: Option<S3>,
    encryption_key: Option<[u8; 32]>,
    inline_max_bytes: usize,
    network: Network,
    /// Bounds the deletions of the whole server.
    deletions: Semaphore,
}

impl Storage {
    pub fn new(config: &StorageConfig) -> Self {
        let installation = config.installation.as_ref().map(|minio| S3 {
            endpoint: minio.endpoint.clone(),
            region: None,
            credentials: Credentials {
                access_key: minio.access_key.clone(),
                secret_key: minio.secret_key.clone(),
                session_token: None,
            },
            virtual_host: false,
            guarded: false,
            network: config.network.clone(),
            learned_region: Arc::default(),
        });
        Self {
            installation,
            encryption_key: config.encryption_key,
            inline_max_bytes: config.inline_max_bytes,
            network: config.network.clone(),
            deletions: Semaphore::new(delete::PARALLEL),
        }
    }

    pub fn encrypts_credentials(&self) -> bool {
        self.encryption_key.is_some()
    }

    /// The MinIO of the installation as the API shows it.
    pub fn installation(&self) -> Option<Connection> {
        self.installation.as_ref().map(|minio| Connection {
            id: INSTALLATION_ID.into(),
            name: "Installation MinIO".into(),
            provider: Provider::Minio,
            endpoint: minio.endpoint.origin(),
            region: "us-east-1".into(),
            bucket: None,
            prefix: String::new(),
            legacy: true,
            created_at: None,
            last_checked_at: None,
        })
    }
}

/// The kind of content. It is the bucket in the MinIO of the installation, and a
/// folder in every other storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Artifacts,
    Traces,
    Screenshots,
}

impl Category {
    const ALL: [Self; 3] = [Self::Artifacts, Self::Traces, Self::Screenshots];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Artifacts => "artifacts",
            Self::Traces => "traces",
            Self::Screenshots => "screenshots",
        }
    }
}

/// Where an object is: the storage columns of `test_attachment`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectLocation {
    pub provider: Provider,
    /// `None` is the MinIO of the installation, not the active connection.
    pub connection_id: Option<String>,
    pub bucket: String,
    pub key: String,
    /// In bytes. A read accepts no more than this.
    pub size: Option<u64>,
}

impl ObjectLocation {
    /// Reads `storageType`, `storageConnectionId`, `storageBucket`, `objectKey`
    /// and `size`. `None` means that the row has its content itself.
    pub fn from_row(row: &Row) -> Result<Option<Self>, HttpError> {
        let text = |name| row.try_get::<_, Option<String>>(name);
        let provider = match text("storageType")?.as_deref() {
            Some("minio") => Provider::Minio,
            Some("s3") => Provider::S3,
            _ => return Ok(None),
        };
        let (Some(bucket), Some(key)) = (text("storageBucket")?, text("objectKey")?) else {
            return Ok(None);
        };
        let size: Option<i32> = row.try_get("size")?;
        Ok(Some(Self {
            provider,
            connection_id: text("storageConnectionId")?,
            bucket,
            key,
            size: size.and_then(|size| size.try_into().ok()),
        }))
    }

    /// `None` is the MinIO of the installation.
    fn connection(&self) -> Option<&str> {
        let id = self.connection_id.as_deref();
        id.filter(|id| !id.is_empty() && *id != INSTALLATION_ID)
    }
}

/// Goes to the log, so it leaves out the file name, which may say too much. The
/// rest is enough to find the object.
impl fmt::Display for ObjectLocation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (folder, name) = self.key.rsplit_once('/').unwrap_or(("", &self.key));
        let id = name.get(..36).filter(|id| Uuid::try_parse(id).is_ok());
        write!(
            formatter,
            "connection {}, bucket {}, key {folder}/{}…",
            self.connection().unwrap_or(INSTALLATION_ID),
            self.bucket,
            id.unwrap_or_default()
        )
    }
}

/// Content to store.
pub struct NewContent<'a> {
    pub category: Category,
    /// Leads the object key, for example `<run id>/<attachment id>`.
    pub folder: &'a str,
    pub file_name: &'a str,
    pub content_type: &'a str,
    pub bytes: Bytes,
}

/// The result of a save: the content columns of `test_attachment`.
#[derive(Debug)]
pub struct Saved {
    /// For the column `content` when there is no `location`.
    pub content: Option<Bytes>,
    pub location: Option<ObjectLocation>,
    pub size: usize,
    /// SHA-256 in hex.
    pub checksum: String,
}

impl Saved {
    /// The value of the column `storageType`.
    pub fn storage_type(&self) -> &'static str {
        self.location
            .as_ref()
            .map_or("database", |location| location.provider.as_str())
    }
}

/// The content columns of the row that [`crate::result_writes::insert_attachment_with`]
/// writes.
impl<'a> From<&'a Saved> for AttachmentContent<'a> {
    fn from(saved: &'a Saved) -> Self {
        let location = saved.location.as_ref();
        Self {
            bytes: saved.content.as_deref(),
            storage_type: saved.storage_type(),
            connection_id: location.and_then(|location| location.connection_id.as_deref()),
            bucket: location.map(|location| location.bucket.as_str()),
            object_key: location.map(|location| location.key.as_str()),
            size: saved.size.try_into().ok(),
            checksum: Some(&saved.checksum),
        }
    }
}

/// The storage that was active when the writer was made. Use one writer for all
/// attachments of an import.
#[derive(Clone)]
pub struct Writer(Arc<Shared>);

struct Shared {
    state: ServerState,
    target: Option<Target>,
    /// How many uploads in a row have failed without an answer.
    failures: AtomicUsize,
}

/// With so many failures an import does not try the storage again.
const OFFLINE: usize = 2;

struct Target {
    client: S3,
    /// `None` for the MinIO of the installation.
    connection: Option<Connection>,
}

/// Files whose rows are written in one transaction. The objects belong to the
/// batch until [`Batch::commit`] or [`Batch::keep`]; dropping it deletes them.
pub struct Batch {
    writer: Writer,
    objects: Mutex<Unclaimed>,
}

/// Opens the active storage. Without a usable one, the writer keeps all content
/// in PostgreSQL.
pub async fn writer(state: &ServerState) -> Result<Writer, HttpError> {
    let storage = &state.storage;
    let connections = load(state).await?;
    let target = match connections.active_connection_id.as_deref() {
        None => Ok(None),
        Some(INSTALLATION_ID) => storage
            .installation
            .clone()
            .map(|client| {
                Some(Target {
                    client,
                    connection: None,
                })
            })
            .ok_or_else(installation_is_off),
        Some(id) => connections.find(id).and_then(|stored| {
            Ok(Some(Target {
                client: storage.client(stored)?,
                connection: Some(stored.connection.clone()),
            }))
        }),
    };
    let target = target.unwrap_or_else(|error| {
        eprintln!("The active object storage is not usable, content stays in PostgreSQL: {error}");
        None
    });
    Ok(Writer(Arc::new(Shared {
        state: state.clone(),
        target,
        failures: AtomicUsize::new(0),
    })))
}

impl Writer {
    pub fn batch(&self) -> Batch {
        Batch {
            writer: self.clone(),
            objects: Mutex::new(Unclaimed::new(&self.0.state, Vec::new())),
        }
    }

    /// The storage for new content, unless it is offline.
    fn target(&self) -> Option<&Target> {
        let online = self.0.failures.load(Ordering::Relaxed) < OFFLINE;
        self.0.target.as_ref().filter(|_| online)
    }

    fn note(&self, result: &Result<(), S3Error>) {
        let failures = &self.0.failures;
        match result {
            Err(S3Error::Unreachable(_)) => failures.store(OFFLINE, Ordering::Relaxed),
            Err(S3Error::Interrupted(_)) => {
                failures.fetch_add(1, Ordering::Relaxed);
            }
            // An answer, but it does not bring back a storage that was given up.
            _ => {
                let _ = failures.compare_exchange(1, 0, Ordering::Relaxed, Ordering::Relaxed);
            }
        }
    }
}

impl Batch {
    /// Stores the content under a new key. When the storage fails, the content
    /// comes back for PostgreSQL.
    pub async fn save(&self, new: NewContent<'_>) -> Saved {
        let payload = Payload::new(new.bytes.clone()).await;
        let size = payload.bytes.len();
        let limit = self.writer.0.state.storage.inline_max_bytes;
        let location = match self.writer.target() {
            Some(target) if !stays_inline(new.content_type, size, limit) => {
                self.upload(target, &new, &payload).await
            }
            _ => None,
        };
        Saved {
            size,
            checksum: payload.checksum(),
            content: location.is_none().then_some(payload.bytes),
            location,
        }
    }

    async fn upload(
        &self,
        target: &Target,
        new: &NewContent<'_>,
        payload: &Payload,
    ) -> Option<ObjectLocation> {
        let location = target.new_location(new, payload.bytes.len());
        // Deletes the object also when the request ends in the middle of this.
        let mut unclaimed = Unclaimed::new(&self.writer.0.state, vec![location.clone()]);
        let result = put(
            &target.client,
            target.connection.is_none(),
            &location,
            payload,
            new.content_type,
        )
        .await;
        self.writer.note(&result);
        let locations = match &result {
            Err(error) if error.may_be_done() => Vec::new(),
            _ => unclaimed.keep(),
        };
        if let Err(error) = result {
            eprintln!(
                "Upload to the object storage failed, content stays in PostgreSQL: {error} ({location})"
            );
            return None;
        }
        self.lock().add(locations);
        Some(location)
    }

    /// Commits the transaction that has written the rows.
    pub async fn commit(self, transaction: Transaction<'_>) -> Result<(), HttpError> {
        // From here on only a refusal of the database gives the objects up. When
        // the answer is lost, the rows may exist, and a lost file is worse than
        // an unused object.
        let locations = self.lock().keep();
        let Err(error) = transaction.commit().await else {
            return Ok(());
        };
        let severity = error.as_db_error().and_then(DbError::parsed_severity);
        if severity == Some(Severity::Error) {
            discard(&self.writer.0.state, locations);
        } else {
            for location in locations {
                eprintln!("The commit has no answer, an object is perhaps unused: {location}");
            }
        }
        Err(error.into())
    }

    /// Leaves the objects in the storage, because rows name them now. Prefer
    /// [`Batch::commit`], which also handles a lost connection.
    #[cfg_attr(not(test), expect(dead_code, reason = "for the import"))]
    pub fn keep(self) {
        self.lock().keep();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Unclaimed> {
        self.objects.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Target {
    fn new_location(&self, new: &NewContent<'_>, size: usize) -> ObjectLocation {
        let category = new.category.as_str();
        let size = Some(size as u64);
        match &self.connection {
            Some(connection) => {
                let folder = join(&[&connection.prefix, category, new.folder]);
                ObjectLocation {
                    provider: connection.provider,
                    connection_id: Some(connection.id.clone()),
                    bucket: connection.bucket.clone().unwrap_or_else(|| category.into()),
                    key: new_key(&folder, new.file_name),
                    size,
                }
            }
            None => ObjectLocation {
                provider: Provider::Minio,
                connection_id: None,
                bucket: category.into(),
                key: new_key(new.folder, new.file_name),
                size,
            },
        }
    }
}

/// The buckets of the installation appear with their first object, so the server
/// starts also without its MinIO.
async fn put(
    client: &S3,
    may_create_bucket: bool,
    location: &ObjectLocation,
    payload: &Payload,
    content_type: &str,
) -> Result<(), S3Error> {
    let ObjectLocation { bucket, key, .. } = location;
    match client.put(bucket, key, payload, content_type).await {
        Err(S3Error::Rejected { code, .. }) if may_create_bucket && code == "NoSuchBucket" => {
            client.create_bucket(bucket).await?;
            client.put(bucket, key, payload, content_type).await
        }
        result => result,
    }
}

/// Small text stays in PostgreSQL, where it needs no second request.
fn stays_inline(content_type: &str, size: usize, limit: usize) -> bool {
    let content_type = content_type.to_lowercase();
    size <= limit
        && (content_type.starts_with("text/")
            || content_type == "application/json"
            || content_type == "application/xml")
}

fn join(parts: &[&str]) -> String {
    let parts: Vec<&str> = parts
        .iter()
        .copied()
        .filter(|part| !part.is_empty())
        .collect();
    parts.join("/")
}

/// A key that no other object has: `<folder>/<uuid>-<file name>`.
fn new_key(folder: &str, file_name: &str) -> String {
    let key = join(&[folder, &format!("{}-", Uuid::new_v4())]);
    let mut name = String::new();
    for c in file_name.trim().chars() {
        if !(c.is_whitespace() || c.is_control() || "\\/:*?\"<>|".contains(c)) {
            name.push(c);
        } else if !name.ends_with('-') {
            name.push('-');
        }
    }
    // The end of a long name has the extension.
    let room = MAX_KEY.saturating_sub(key.len()).min(MAX_FILE_NAME);
    let mut start = name.len().saturating_sub(room);
    while !name.is_char_boundary(start) {
        start += 1;
    }
    key + &name[start..]
}

/// An object that is open for reading.
pub struct Object(Download);

impl Object {
    /// In bytes, when the storage has told it.
    #[cfg_attr(not(test), expect(dead_code, reason = "for the attachments"))]
    pub fn size(&self) -> Option<u64> {
        self.0.size()
    }

    /// The content for a response. It goes to the client as it arrives, and the
    /// response has its `Content-Length`.
    pub fn into_body(self) -> Body {
        Body::new(self.0.logged())
    }

    /// The whole content in memory.
    #[cfg_attr(not(test), expect(dead_code, reason = "for the attachments"))]
    pub async fn bytes(self) -> Result<Bytes, HttpError> {
        self.0.bytes().await.map_err(read_failed)
    }
}

/// Opens an object, also one that Bun has written. `None` means that the storage
/// does not have it.
pub async fn read(
    state: &ServerState,
    location: &ObjectLocation,
) -> Result<Option<Object>, HttpError> {
    let storage = &state.storage;
    let client = match (location.connection(), &storage.installation) {
        (Some(id), _) => storage.client(load(state).await?.find(id)?)?,
        (None, Some(installation)) => installation.clone(),
        (None, None) => return Ok(None),
    };
    let limit = location.size.unwrap_or(MAX_SIZE);
    match client.get(&location.bucket, &location.key, limit).await {
        Ok(download) => Ok(Some(Object(download))),
        Err(error) if error.is_missing() => Ok(None),
        Err(error) => Err(read_failed(error)),
    }
}

fn read_failed(error: S3Error) -> HttpError {
    let refusal = HttpError::new(
        StatusCode::BAD_GATEWAY,
        "STORAGE_READ_FAILED",
        "Cannot read the attachment from its storage connection",
    );
    eprintln!(
        "[{}] Reading from the object storage failed: {error}",
        refusal.correlation_id
    );
    refusal
}

fn installation_is_off() -> HttpError {
    HttpError::not_found(
        "STORAGE_CONNECTION_NOT_FOUND",
        "Installation MinIO is disabled",
    )
}

/// Writes, reads and deletes a test object. Returns the time of the check.
pub async fn check(state: &ServerState, id: &str) -> Result<String, HttpError> {
    let place = |provider, bucket: String, prefix: &str| ObjectLocation {
        provider,
        connection_id: Some(id.to_owned()),
        bucket,
        key: join(&[prefix, ".veriqorn-check", &Uuid::new_v4().to_string()]),
        size: None,
    };
    let installation = id == INSTALLATION_ID;
    let (client, places) = if installation {
        let client = state.storage.installation.clone();
        let places =
            Category::ALL.map(|category| place(Provider::Minio, category.as_str().into(), ""));
        (client.ok_or_else(installation_is_off)?, places.to_vec())
    } else {
        let connections = load(state).await?;
        let stored = connections.find(id)?;
        let connection = &stored.connection;
        let bucket = connection.bucket.clone().unwrap_or_default();
        let place = place(connection.provider, bucket, &connection.prefix);
        (state.storage.client(stored)?, vec![place])
    };
    for place in &places {
        probe(&client, installation, place)
            .await
            .map_err(|error| check_failed(id, &error))?;
    }
    Ok(timestamps::now())
}

async fn probe(
    client: &S3,
    may_create_bucket: bool,
    place: &ObjectLocation,
) -> Result<(), S3Error> {
    let mut content = [0; 32];
    SystemRandom::new()
        .fill(&mut content)
        .map_err(|_| S3Error::Unexpected("no random content"))?;
    let payload = Payload::new(Bytes::copy_from_slice(&content)).await;
    let content_type = "application/octet-stream";
    let written = put(client, may_create_bucket, place, &payload, content_type).await;
    if let Err(error @ S3Error::Unreachable(_)) = written {
        return Err(error);
    }
    let ObjectLocation { bucket, key, .. } = place;
    let checked = async {
        written?;
        let found = client.get(bucket, key, content.len() as u64).await?;
        if found.bytes().await? == payload.bytes {
            Ok(())
        } else {
            Err(S3Error::Unexpected("different content came back"))
        }
    }
    .await;
    // The right to delete is a part of the check.
    let deleted = client.delete(bucket, key).await;
    checked.and(deleted)
}
