//! A small S3 client: signed `PUT`, `GET` and `DELETE` of whole objects.
//!
//! Every request has its own connection, as in the Bun backend. Requests are
//! signed with Signature Version 4, and the signature covers the content.

use crate::server::{hex, outbound};
use axum::body::{Body, Bytes};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use hyper::{
    Method, Request, StatusCode,
    body::{Body as HttpBody, Frame, Incoming, SizeHint},
    client::conn::http1,
    header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderValue, USER_AGENT},
};
use ring::{digest, hmac};
use std::{
    fmt,
    future::poll_fn,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::{Arc, PoisonError, RwLock},
    task::{Context, Poll, ready},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    task::JoinHandle,
    time::{Instant, Sleep, sleep, timeout},
};
use tokio_rustls::TlsConnector;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the storage may stay silent.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// A transfer gets extra time for its size. This is the slowest accepted rate.
const MIN_RATE: u64 = 256 * 1024;
const ATTEMPTS: u32 = 2;
const RETRY_DELAY: Duration = Duration::from_millis(200);
const MAX_ERROR_BODY: u64 = 64 * 1024;
const DEFAULT_REGION: &str = "us-east-1";

/// The address of a storage server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub tls: bool,
    /// A lowercase name or an address, IPv6 without brackets.
    pub host: String,
    pub port: u16,
}

#[derive(Debug, PartialEq, Eq)]
pub enum EndpointError {
    /// Not a URL at all.
    Malformed,
    /// A URL, but not one of a storage server.
    Refused,
}

impl Endpoint {
    /// Reads `http(s)://host[:port]`. An internationalized name must be given in
    /// its ASCII form.
    pub fn parse(value: &str) -> Result<Self, EndpointError> {
        let value = value.trim();
        let (scheme, rest) = value.split_once(':').ok_or(EndpointError::Malformed)?;
        let scheme = scheme.to_ascii_lowercase();
        let tls = match scheme.as_str() {
            "http" => false,
            "https" => true,
            _ if scheme.starts_with(|c: char| c.is_ascii_lowercase())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) =>
            {
                return Err(EndpointError::Refused);
            }
            _ => return Err(EndpointError::Malformed),
        };
        let rest = rest.strip_prefix("//").ok_or(EndpointError::Malformed)?;
        let authority = rest.strip_suffix('/').unwrap_or(rest);
        if authority.contains(['/', '\\', '?', '#', '@']) {
            return Err(EndpointError::Refused);
        }
        // The colons of an IPv6 address are inside of brackets.
        let split = match authority.rfind(':') {
            Some(colon) if !authority[colon..].contains(']') => colon,
            _ => authority.len(),
        };
        let (host, port) = authority.split_at(split);
        let host = Self::parse_host(host).ok_or(EndpointError::Malformed)?;
        let port = match port {
            "" | ":" => default_port(tls),
            port => port[1..]
                .parse()
                .ok()
                .filter(|port| *port != 0)
                .ok_or(EndpointError::Malformed)?,
        };
        let metadata_name = host.trim_end_matches('.') == "metadata.google.internal";
        if metadata_name || host.parse().is_ok_and(is_metadata_service) {
            return Err(EndpointError::Refused);
        }
        Ok(Self { tls, host, port })
    }

    /// Reads a host name, an IPv4 address or an IPv6 address in brackets.
    pub fn parse_host(value: &str) -> Option<String> {
        match value.strip_prefix('[') {
            Some(address) => {
                let address: Ipv6Addr = address.strip_suffix(']')?.parse().ok()?;
                Some(address.to_string())
            }
            None => Some(value.to_ascii_lowercase()).filter(|host| is_host(host)),
        }
    }

    /// The form that `new URL(…).origin` has, which Bun stores.
    pub fn origin(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://{}", self.authority(&self.host))
    }

    fn authority(&self, host: &str) -> String {
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
        if self.port == default_port(self.tls) {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

fn default_port(tls: bool) -> u16 {
    if tls { 443 } else { 80 }
}

/// A name, or an IPv4 address in its usual form. Resolvers also understand
/// forms such as `2852039166`, which hide the address.
fn is_host(host: &str) -> bool {
    let name = host.strip_suffix('.').unwrap_or(host);
    let last = name.rsplit('.').next().unwrap_or_default();
    let numeric = last.starts_with(|c: char| c.is_ascii_digit())
        && (last.bytes().all(|byte| byte.is_ascii_digit()) || last.starts_with("0x"));
    !name.is_empty()
        && name.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        })
        && (!numeric || host.parse::<Ipv4Addr>().is_ok())
}

/// Addresses where clouds serve the credentials and settings of the machine.
fn is_metadata_service(address: IpAddr) -> bool {
    /// Alibaba Cloud and Azure. The others use the link-local network.
    const V4: [Ipv4Addr; 2] = [
        Ipv4Addr::new(100, 100, 100, 200),
        Ipv4Addr::new(168, 63, 129, 16),
    ];
    /// AWS, AWS EKS and Google Cloud.
    const V6: [Ipv6Addr; 3] = [
        Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254),
        Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x23),
        Ipv6Addr::new(0xfd20, 0xce, 0, 0, 0, 0, 0, 0x254),
    ];
    match address.to_canonical() {
        IpAddr::V4(address) => address.is_link_local() || V4.contains(&address),
        IpAddr::V6(address) => address.is_unicast_link_local() || V6.contains(&address),
    }
}

#[derive(Clone)]
pub struct Credentials {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

#[derive(Debug)]
pub enum S3Error {
    /// No connection, so the storage has not seen the request.
    Unreachable(String),
    /// The connection failed or timed out later.
    Interrupted(String),
    /// The storage answered with an error.
    Rejected {
        status: StatusCode,
        code: String,
        region: Option<String>,
    },
    /// The storage answered with something that cannot be right.
    Unexpected(&'static str),
}

impl std::error::Error for S3Error {}

impl S3Error {
    pub fn is_missing(&self) -> bool {
        match self {
            Self::Rejected { status, code, .. } => match code.as_str() {
                "NoSuchKey" | "NoSuchBucket" | "NotFound" => true,
                "" => *status == StatusCode::NOT_FOUND,
                _ => false,
            },
            _ => false,
        }
    }

    /// The next request would only wait for the same storage again.
    pub fn is_outage(&self) -> bool {
        matches!(self, Self::Unreachable(_) | Self::Interrupted(_))
    }

    /// The storage may have carried out the request all the same.
    pub fn may_be_done(&self) -> bool {
        match self {
            Self::Unreachable(_) | Self::Unexpected(_) => false,
            Self::Interrupted(_) => true,
            Self::Rejected { status, .. } => {
                status.is_server_error() || matches!(status.as_u16(), 408 | 499)
            }
        }
    }

    fn code(&self) -> &str {
        match self {
            Self::Rejected { code, .. } => code,
            _ => "",
        }
    }

    fn is_temporary(&self) -> bool {
        match self {
            Self::Unreachable(_) | Self::Interrupted(_) => true,
            Self::Rejected { status, .. } => {
                matches!(
                    status.as_u16(),
                    408 | 429 | 499 | 500 | 502 | 503 | 504 | 520
                )
            }
            Self::Unexpected(_) => false,
        }
    }
}

/// Goes to the log, so it holds no credentials and no object names.
impl fmt::Display for S3Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable(cause) => write!(formatter, "no connection: {cause}"),
            Self::Interrupted(cause) => write!(formatter, "connection lost: {cause}"),
            Self::Rejected { status, code, .. } => {
                write!(formatter, "HTTP {} {code}", status.as_u16())
            }
            Self::Unexpected(cause) => formatter.write_str(cause),
        }
    }
}

/// How connections are opened.
#[derive(Clone)]
pub struct Network {
    tls: TlsConnector,
    /// Tests put a storage in memory here. `None` as its answer is an outage.
    #[cfg(test)]
    pub fake: Option<Arc<dyn Fn() -> Option<tokio::io::DuplexStream> + Send + Sync>>,
}

impl Network {
    /// `tls` comes from [`outbound::trust`].
    pub fn new(tls: TlsConnector) -> Self {
        Self {
            tls,
            #[cfg(test)]
            fake: None,
        }
    }
}

/// One storage with the credentials for it.
#[derive(Clone)]
pub struct S3 {
    pub endpoint: Endpoint,
    /// `None` starts with the default region and follows the storage.
    pub region: Option<String>,
    pub credentials: Credentials,
    /// `bucket.host/key` instead of `host/bucket/key`.
    pub virtual_host: bool,
    /// Refuses names that resolve to a cloud metadata service.
    pub guarded: bool,
    pub network: Network,
    /// The region that the storage has asked for, shared by all clones.
    pub learned_region: Arc<RwLock<Option<String>>>,
}

/// Content with its SHA-256 digest, which the signature needs.
#[derive(Clone)]
pub struct Payload {
    pub bytes: Bytes,
    digest: digest::Digest,
}

impl Payload {
    pub async fn new(bytes: Bytes) -> Self {
        const INLINE: usize = 1024 * 1024;
        let sha256 = |bytes: &Bytes| digest::digest(&digest::SHA256, bytes);
        if bytes.len() > INLINE {
            // Hashing a large file would block the other requests.
            let content = bytes.clone();
            if let Ok(digest) = tokio::task::spawn_blocking(move || sha256(&content)).await {
                return Self { bytes, digest };
            }
        }
        let digest = sha256(&bytes);
        Self { bytes, digest }
    }

    fn empty() -> Self {
        Self {
            bytes: Bytes::new(),
            digest: digest::digest(&digest::SHA256, b""),
        }
    }

    pub fn checksum(&self) -> String {
        hex(self.digest.as_ref())
    }
}

impl S3 {
    pub async fn put(
        &self,
        bucket: &str,
        key: &str,
        content: &Payload,
        content_type: &str,
    ) -> Result<(), S3Error> {
        let content_type = HeaderValue::from_str(content_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
        self.send(Method::PUT, bucket, key, content, Some(content_type), 0)
            .await
            .map(drop)
    }

    /// Opens an object of at most `limit` bytes. A download that breaks off later
    /// is not repeated.
    pub async fn get(&self, bucket: &str, key: &str, limit: u64) -> Result<Download, S3Error> {
        self.send(Method::GET, bucket, key, &Payload::empty(), None, limit)
            .await
    }

    /// Succeeds also when there is no such object.
    pub async fn delete(&self, bucket: &str, key: &str) -> Result<(), S3Error> {
        self.send(Method::DELETE, bucket, key, &Payload::empty(), None, 0)
            .await
            .map(drop)
    }

    pub async fn create_bucket(&self, bucket: &str) -> Result<(), S3Error> {
        let created = self
            .send(Method::PUT, bucket, "", &Payload::empty(), None, 0)
            .await;
        match created {
            // Another upload was faster.
            Err(error) if error.code() == "BucketAlreadyOwnedByYou" => Ok(()),
            created => created.map(drop),
        }
    }

    /// The region for the next signature.
    pub fn region(&self) -> String {
        let learned = || {
            let region = self.learned_region.read();
            region.unwrap_or_else(PoisonError::into_inner).clone()
        };
        let region = self.region.clone().or_else(learned);
        region.unwrap_or_else(|| DEFAULT_REGION.into())
    }

    /// Returns when the storage has accepted the request. The content of the
    /// answer is still to be read.
    async fn send(
        &self,
        method: Method,
        bucket: &str,
        key: &str,
        content: &Payload,
        content_type: Option<HeaderValue>,
        limit: u64,
    ) -> Result<Download, S3Error> {
        let mut attempt = 1;
        let mut region_followed = false;
        let mut doubt = None;
        loop {
            let region = self.region();
            let request =
                self.request(&region, &method, bucket, key, content, content_type.clone())?;
            let (host, _) = self.address(bucket);
            let upload = content.bytes.len() as u64;
            let error = match self.exchange(&host, request, upload, limit).await {
                Ok(download) => return Ok(download),
                Err(error) => error,
            };
            if let S3Error::Rejected {
                region: Some(expected),
                ..
            } = &error
                && self.region.is_none()
                && !region_followed
                && *expected != region
            {
                // Compared with the region of this very request: another one may
                // have changed the shared region meanwhile.
                let learned = self.learned_region.write();
                *learned.unwrap_or_else(PoisonError::into_inner) = Some(expected.clone());
                region_followed = true;
                continue;
            }
            if attempt == ATTEMPTS || !error.is_temporary() {
                return Err(match doubt {
                    // A failed second upload does not undo the first one.
                    Some(doubt) if method == Method::PUT && !error.may_be_done() => doubt,
                    _ => error,
                });
            }
            if error.may_be_done() {
                doubt = Some(error);
            }
            attempt += 1;
            sleep(RETRY_DELAY).await;
        }
    }

    /// The host of a bucket and the path to it.
    fn address(&self, bucket: &str) -> (String, String) {
        // The certificate of S3 does not cover a bucket name with a dot.
        if self.virtual_host && !bucket.contains('.') {
            (format!("{bucket}.{}", self.endpoint.host), String::new())
        } else {
            (self.endpoint.host.clone(), format!("/{bucket}"))
        }
    }

    fn request(
        &self,
        region: &str,
        method: &Method,
        bucket: &str,
        key: &str,
        content: &Payload,
        content_type: Option<HeaderValue>,
    ) -> Result<Request<Body>, S3Error> {
        let (host, mut path) = self.address(bucket);
        if !key.is_empty() || path.is_empty() {
            path.push('/');
            path.push_str(&encode_key(key));
        }
        let mut signed = vec![
            ("host", self.endpoint.authority(&host)),
            ("x-amz-content-sha256", content.checksum()),
        ];
        if *method == Method::PUT && !key.is_empty() {
            // A bucket with Object Lock refuses an upload without a checksum.
            let checksum = STANDARD.encode(content.digest.as_ref());
            signed.push(("x-amz-checksum-sha256", checksum));
        }
        if let Some(token) = &self.credentials.session_token {
            signed.push(("x-amz-security-token", token.clone()));
        }
        let authorization = sign(
            &self.credentials,
            region,
            method.as_str(),
            &path,
            &mut signed,
            &content.checksum(),
            Utc::now(),
        );

        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(AUTHORIZATION, authorization)
            .header(USER_AGENT, "veriqorn-server");
        for (name, value) in signed {
            request = request.header(if name == "host" { HOST.as_str() } else { name }, value);
        }
        if let Some(content_type) = content_type {
            request = request.header(CONTENT_TYPE, content_type);
        }
        if *method == Method::PUT {
            request = request.header(CONTENT_LENGTH, content.bytes.len());
        }
        request
            .body(Body::from(content.bytes.clone()))
            // Credentials with a line break, for example.
            .map_err(|_| S3Error::Unreachable("the request cannot be written".into()))
    }

    async fn exchange(
        &self,
        host: &str,
        request: Request<Body>,
        upload: u64,
        limit: u64,
    ) -> Result<Download, S3Error> {
        let mut connection = match timeout(CONNECT_TIMEOUT, self.open(host)).await {
            Ok(Ok(connection)) => connection,
            Ok(Err(error)) => return Err(S3Error::Unreachable(error.to_string())),
            Err(_) => return Err(S3Error::Unreachable("timed out".into())),
        };
        let response = timeout(time_for(upload), connection.sender.send_request(request))
            .await
            .map_err(|_| S3Error::Interrupted("timed out".into()))?
            .map_err(|error| S3Error::Interrupted(error.to_string()))?;
        let status = response.status();
        if status.is_success() {
            return Download::new(response.into_body(), connection, limit);
        }
        let document = match Download::new(response.into_body(), connection, MAX_ERROR_BODY) {
            Ok(document) => document.bytes().await.unwrap_or_default(),
            Err(_) => Bytes::new(),
        };
        let document = String::from_utf8_lossy(&document);
        Err(S3Error::Rejected {
            status,
            code: xml_text(&document, "Code").unwrap_or_default(),
            region: xml_text(&document, "Region"),
        })
    }

    async fn open(&self, host: &str) -> io::Result<Connection> {
        #[cfg(test)]
        if let Some(fake) = &self.network.fake {
            let outage = || io::Error::other("the fake storage is offline");
            return Connection::new(fake().ok_or_else(outage)?).await;
        }
        let stream = self.connect(host).await?;
        if !self.endpoint.tls {
            return Connection::new(stream).await;
        }
        Connection::new(outbound::secure(&self.network.tls, host, stream).await?).await
    }

    async fn connect(&self, host: &str) -> io::Result<TcpStream> {
        let mut failure = io::Error::other("the host name has no address");
        for address in tokio::net::lookup_host((host, self.endpoint.port)).await? {
            if self.guarded && is_metadata_service(address.ip()) {
                failure = io::Error::other("the host name leads to a cloud metadata service");
                continue;
            }
            match TcpStream::connect::<SocketAddr>(address).await {
                Ok(stream) => {
                    stream.set_nodelay(true)?;
                    return Ok(stream);
                }
                Err(error) => failure = error,
            }
        }
        Err(failure)
    }
}

/// The longest time for a transfer. It includes the first silence.
fn time_for(size: u64) -> Duration {
    IDLE_TIMEOUT + Duration::from_secs(size / MIN_RATE)
}

/// Closes when it is dropped, also in the middle of a transfer.
struct Connection {
    sender: http1::SendRequest<Body>,
    task: JoinHandle<()>,
}

impl Connection {
    async fn new<S>(stream: S) -> io::Result<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (sender, task) = outbound::handshake(stream).await?;
        Ok(Self { sender, task })
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The content of an answer, which arrives as it is read. It ends with an error
/// when the storage sends more than allowed or takes too long.
pub struct Download {
    body: Incoming,
    _connection: Connection,
    /// From `Content-Length`.
    size: Option<u64>,
    remaining: u64,
    /// The time that is left for the storage. A slow reader does not use it up.
    time: Duration,
    waiting_since: Option<Instant>,
    timer: Pin<Box<Sleep>>,
    log_failure: bool,
}

impl Download {
    fn new(body: Incoming, connection: Connection, limit: u64) -> Result<Self, S3Error> {
        let size = body.size_hint().exact();
        // An upload or a deletion has the limit 0, and nobody reads the answer.
        if limit > 0 && size.is_some_and(|size| size > limit) {
            return Err(S3Error::Unexpected("the object is larger than expected"));
        }
        Ok(Self {
            body,
            _connection: connection,
            size,
            remaining: limit,
            time: time_for(size.unwrap_or(limit)),
            waiting_since: None,
            timer: Box::pin(sleep(Duration::ZERO)),
            log_failure: false,
        })
    }

    pub fn size(&self) -> Option<u64> {
        self.size
    }

    /// For a response, where nobody else would report a failure.
    pub fn logged(mut self) -> Self {
        self.log_failure = true;
        self
    }

    pub async fn bytes(mut self) -> Result<Bytes, S3Error> {
        let mut content = Vec::new();
        while let Some(frame) = poll_fn(|context| Pin::new(&mut self).poll_frame(context)).await {
            if let Some(data) = frame?.data_ref() {
                content.extend_from_slice(data);
            }
        }
        Ok(content.into())
    }
}

impl Download {
    fn poll_next(
        &mut self,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, S3Error>>> {
        let Poll::Ready(frame) = Pin::new(&mut self.body).poll_frame(context) else {
            if self.waiting_since.is_none() {
                let now = Instant::now();
                self.waiting_since = Some(now);
                let patience = IDLE_TIMEOUT.min(self.time);
                self.timer.as_mut().reset(now + patience);
            }
            ready!(self.timer.as_mut().poll(context));
            return Poll::Ready(Some(Err(S3Error::Interrupted("timed out".into()))));
        };
        if let Some(since) = self.waiting_since.take() {
            self.time = self.time.saturating_sub(since.elapsed());
        }
        Poll::Ready(frame.map(|frame| {
            let frame = frame.map_err(|error| S3Error::Interrupted(error.to_string()))?;
            let length = frame.data_ref().map_or(0, Bytes::len) as u64;
            self.remaining = self
                .remaining
                .checked_sub(length)
                .ok_or(S3Error::Unexpected("the object is larger than expected"))?;
            Ok(frame)
        }))
    }
}

impl HttpBody for Download {
    type Data = Bytes;
    type Error = S3Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, S3Error>>> {
        let frame = ready!(self.poll_next(context));
        if let Some(Err(error)) = &frame
            && self.log_failure
        {
            eprintln!("Reading from the object storage stopped: {error}");
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// The text of an element in an error document, which is flat.
fn xml_text(document: &str, element: &str) -> Option<String> {
    let (_, rest) = document.split_once(&format!("<{element}>"))?;
    let (text, _) = rest.split_once('<')?;
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    (!text.is_empty() && text.len() <= 128 && text.chars().all(plain)).then(|| text.to_owned())
}

/// Percent-encodes everything but unreserved characters and `/`.
fn encode_key(key: &str) -> String {
    use fmt::Write;
    key.bytes().fold(String::new(), |mut path, byte| {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            path.push(byte.into());
        } else {
            let _ = write!(path, "%{byte:02X}");
        }
        path
    })
}

/// Adds `x-amz-date` to the headers and returns the `Authorization` header.
/// `path` is already encoded; there is no query.
fn sign(
    credentials: &Credentials,
    region: &str,
    method: &str,
    path: &str,
    headers: &mut Vec<(&'static str, String)>,
    payload: &str,
    now: DateTime<Utc>,
) -> String {
    let time = now.format("%Y%m%dT%H%M%SZ").to_string();
    let day = &time[..8];
    headers.push(("x-amz-date", time.clone()));
    headers.sort_unstable_by_key(|(name, _)| *name);
    let names: Vec<&str> = headers.iter().map(|(name, _)| *name).collect();
    let names = names.join(";");
    let lines: String = headers
        .iter()
        .map(|(name, value)| format!("{name}:{}\n", value.trim()))
        .collect();
    let request = format!("{method}\n{path}\n\n{lines}\n{names}\n{payload}");
    let request = hex(digest::digest(&digest::SHA256, request.as_bytes()).as_ref());

    let scope = format!("{day}/{region}/s3/aws4_request");
    let text = format!("AWS4-HMAC-SHA256\n{time}\n{scope}\n{request}");
    let secret = format!("AWS4{}", credentials.secret_key);
    let key =
        [day, region, "s3", "aws4_request", &text]
            .iter()
            .fold(secret.into_bytes(), |key, part| {
                let key = hmac::Key::new(hmac::HMAC_SHA256, &key);
                hmac::sign(&key, part.as_bytes()).as_ref().to_vec()
            });
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={}",
        credentials.access_key,
        hex(&key)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example requests of the AWS documentation, "Signature Calculations
    /// for the Authorization Header".
    #[test]
    fn signatures_match_the_published_examples() {
        let credentials = Credentials {
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        };
        let now = "2013-05-24T00:00:00Z".parse().unwrap();
        let signature = |method, path: &str, extra: &[(&'static str, &str)], payload: &[u8]| {
            let payload = hex(digest::digest(&digest::SHA256, payload).as_ref());
            let mut headers = vec![
                ("host", "examplebucket.s3.amazonaws.com".to_owned()),
                ("x-amz-content-sha256", payload.clone()),
            ];
            headers.extend(
                extra
                    .iter()
                    .map(|(name, value)| (*name, (*value).to_owned())),
            );
            let header = sign(
                &credentials,
                DEFAULT_REGION,
                method,
                path,
                &mut headers,
                &payload,
                now,
            );
            header.rsplit_once("Signature=").unwrap().1.to_owned()
        };
        assert_eq!(
            signature("GET", "/test.txt", &[("range", "bytes=0-9")], b""),
            "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
        assert_eq!(
            signature(
                "PUT",
                &format!("/{}", encode_key("test$file.text")),
                &[
                    ("date", "Fri, 24 May 2013 00:00:00 GMT"),
                    ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
                ],
                b"Welcome to Amazon S3.",
            ),
            "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
        );
    }

    #[test]
    fn keys_are_encoded_for_the_path() {
        assert_eq!(
            encode_key("42/a b+(я)~.zip"),
            "42/a%20b%2B%28%D1%8F%29~.zip"
        );
    }

    #[tokio::test]
    async fn requests_address_the_bucket_and_carry_the_signed_headers() {
        let mut s3 = S3 {
            endpoint: Endpoint::parse("https://s3.eu-west-1.amazonaws.com").unwrap(),
            region: Some("eu-west-1".into()),
            credentials: Credentials {
                access_key: "synthetic".into(),
                secret_key: "synthetic".into(),
                session_token: Some("synthetic-token".into()),
            },
            virtual_host: true,
            guarded: true,
            network: Network::new(outbound::trust(None).unwrap()),
            learned_region: Arc::default(),
        };
        let content = Payload::new(Bytes::from_static(b"abc")).await;
        let place = |s3: &S3, bucket: &str| {
            let request = s3
                .request(&s3.region(), &Method::PUT, bucket, "a b", &content, None)
                .unwrap();
            let header = |name: &str| request.headers()[name].to_str().unwrap().to_owned();
            assert_eq!(header("content-length"), "3");
            assert_eq!(header("x-amz-security-token"), "synthetic-token");
            assert!(header("authorization").contains(
                "/eu-west-1/s3/aws4_request, SignedHeaders=host;x-amz-checksum-sha256;\
                 x-amz-content-sha256;x-amz-date;x-amz-security-token, "
            ));
            format!("{}{}", header("host"), request.uri())
        };
        let host = "s3.eu-west-1.amazonaws.com";
        assert_eq!(place(&s3, "tests"), format!("tests.{host}/a%20b"));
        assert_eq!(place(&s3, "my.tests"), format!("{host}/my.tests/a%20b"));
        s3.endpoint = Endpoint::parse("http://[::1]:9000").unwrap();
        s3.virtual_host = false;
        assert_eq!(place(&s3, "tests"), "[::1]:9000/tests/a%20b");
    }

    #[test]
    fn endpoints_are_read_like_urls() {
        for (value, origin) in [
            ("HTTP://MinIO.Internal:80/", "http://minio.internal"),
            (" https://x:443 ", "https://x"),
            ("http://[::1]:9000", "http://[::1]:9000"),
            ("http://a_b:9000/", "http://a_b:9000"),
            ("https://10.0.0.7:9000", "https://10.0.0.7:9000"),
            ("http://127.0.0.1:9000", "http://127.0.0.1:9000"),
            ("http://[fd00:ec2::1]", "http://[fd00:ec2::1]"),
            (
                "http://xn--e1afmkfd.xn--p1ai",
                "http://xn--e1afmkfd.xn--p1ai",
            ),
        ] {
            let endpoint = Endpoint::parse(value).unwrap();
            assert_eq!(endpoint.origin(), origin, "{value}");
            assert_eq!(Endpoint::parse(origin), Ok(endpoint));
        }
        for value in [
            "minio:9000",
            "ftp://x",
            "http://x/path",
            "http://user:password@example.com/",
            "http://x?a=b",
            "http://169.254.169.254",
            "http://[fe80::1]",
            "http://[::ffff:169.254.169.254]",
            "http://100.100.100.200",
            "http://168.63.129.16:80",
            "http://[fd00:ec2::254]",
            "http://[fd00:ec2::23]",
            "http://[fd20:ce::254]",
            "http://metadata.google.internal.",
        ] {
            assert_eq!(
                Endpoint::parse(value),
                Err(EndpointError::Refused),
                "{value}"
            );
        }
        for value in [
            "",
            "not a url",
            "http://",
            "http://x:99999",
            "http://x:0",
            "http://2852039166/",
            "http://0xa9.254.169.254",
            "http://169.254.0251.0376",
            "http://foo.0x1",
            "http://a..b",
            "http://[::1",
            "http://a b",
        ] {
            let parsed = Endpoint::parse(value);
            assert_eq!(parsed, Err(EndpointError::Malformed), "{value}");
        }
    }

    #[test]
    fn error_documents_give_their_code() {
        let document = "<?xml version=\"1.0\"?><Error><Code>NoSuchKey</Code>\
            <Message>secret</Message><Region>eu-west-1</Region></Error>";
        assert_eq!(xml_text(document, "Code").as_deref(), Some("NoSuchKey"));
        assert_eq!(xml_text(document, "Region").as_deref(), Some("eu-west-1"));
        assert_eq!(xml_text("<html><Code>a b</Code>", "Code"), None);
        assert_eq!(xml_text("", "Code"), None);
        let rejected = |code: &str| S3Error::Rejected {
            status: StatusCode::NOT_FOUND,
            code: code.into(),
            region: None,
        };
        assert!(rejected("NoSuchKey").is_missing() && rejected("").is_missing());
        assert!(!rejected("AccessDenied").is_missing());
    }
}
