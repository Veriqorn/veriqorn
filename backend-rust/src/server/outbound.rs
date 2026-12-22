//! Outbound HTTP: the one client of the server, and the policy for the
//! destinations that users name.

use super::{db, error::HttpError};
use crate::postgres_transport::verified_connector;
use axum::{
    body::Bytes,
    http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, header},
};
use http_body_util::{BodyExt, Full};
use hyper::{
    body::{Body, Incoming},
    client::conn::http1,
};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::Path,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpStream, ToSocketAddrs},
    task::JoinHandle,
};
use tokio_rustls::{TlsConnector, client::TlsStream, rustls::pki_types::ServerName};
use url::{Host, Origin, Position, Url};

const TIMEOUT: Duration = Duration::from_secs(5);
const INVALID_ORIGIN: &str = "OUTBOUND_PRIVATE_ALLOWED_ORIGINS must contain exact HTTP(S) origins without paths or credentials";

/// The TLS client of all outbound connections. It verifies the peer against the
/// public roots and those of `ca_file`.
pub fn trust(ca_file: Option<&Path>) -> Result<TlsConnector, Box<dyn std::error::Error>> {
    Ok(verified_connector(db::trusted_roots(ca_file)?)?)
}

/// Starts TLS. The certificate must be valid for `host`.
pub async fn secure<S>(trust: &TlsConnector, host: &str, stream: S) -> io::Result<TlsStream<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // An IPv6 address is in brackets in a URL.
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let name = ServerName::try_from(host.to_owned()).map_err(io::Error::other)?;
    trust.connect(name, stream).await
}

/// Starts HTTP/1 on an open stream. The task drives the connection and ends when
/// the sender and the response are dropped, unless it is aborted before.
pub async fn handshake<S, B>(stream: S) -> io::Result<(http1::SendRequest<B>, JoinHandle<()>)>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let (sender, connection) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(io::Error::other)?;
    let task = tokio::spawn(async move {
        // The request reports the failure.
        let _ = connection.await;
    });
    Ok((sender, task))
}

/// Sends one request on a new connection to the first of `addresses` that
/// answers. With `tls_host`, the connection uses TLS and the certificate must be
/// valid for that name. There is no proxy, no redirect and no retry, so the
/// request goes only where the caller says and at most once. The caller limits
/// the time.
pub async fn send(
    addresses: impl ToSocketAddrs,
    tls_host: Option<&str>,
    trust: &TlsConnector,
    request: Request<Full<Bytes>>,
) -> io::Result<Response<Incoming>> {
    let stream = TcpStream::connect(addresses).await?;
    let Some(host) = tls_host else {
        return exchange(stream, request).await;
    };
    exchange(secure(trust, host, stream).await?, request).await
}

async fn exchange<S>(stream: S, request: Request<Full<Bytes>>) -> io::Result<Response<Incoming>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, _connection) = handshake(stream).await?;
    sender.send_request(request).await.map_err(io::Error::other)
}

/// A request to a destination that [`OutboundPolicy`] checks.
pub struct OutboundRequest {
    pub method: Method,
    pub headers: Vec<(HeaderName, HeaderValue)>,
    pub body: Bytes,
    /// Limits the time until the headers of the response arrive. The body has
    /// limits of its own.
    pub timeout: Duration,
}

/// The destination sends the body, so its size and its pace are not trusted.
#[derive(Debug)]
pub struct OutboundResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    body: Incoming,
}

impl OutboundResponse {
    /// The next part of the body, or `None` at its end. A body that breaks off
    /// is an error.
    pub async fn chunk(&mut self, timeout: Duration) -> Result<Option<Bytes>, HttpError> {
        loop {
            let frame = tokio::time::timeout(timeout, self.body.frame())
                .await
                .map_err(|_| failed("Outbound response timed out"))?;
            match frame {
                None => return Ok(None),
                Some(Err(_)) => return Err(failed("Outbound response is incomplete")),
                // Trailers are of no interest.
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        return Ok(Some(data));
                    }
                }
            }
        }
    }

    /// The whole body. More than `limit` bytes are an error.
    pub async fn bytes(mut self, limit: usize, timeout: Duration) -> Result<Vec<u8>, HttpError> {
        let read = async {
            let mut body = Vec::new();
            while let Some(chunk) = self.chunk(timeout).await? {
                if body.len() + chunk.len() > limit {
                    return Err(failed("Outbound response is too large"));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(body)
        };
        tokio::time::timeout(timeout, read)
            .await
            .map_err(|_| failed("Outbound response timed out"))?
    }
}

fn failed(message: &'static str) -> HttpError {
    HttpError::new(StatusCode::BAD_GATEWAY, "OUTBOUND_REQUEST_FAILED", message)
}

pub struct OutboundPolicy {
    hosts: Vec<String>,
    private_origins: Vec<Origin>,
}

impl OutboundPolicy {
    pub fn parse(hosts: &str, private_origins: &str) -> Result<Self, &'static str> {
        let hosts = entries(hosts).map(normalize_host).collect();
        let private_origins = entries(private_origins)
            .map(|entry| {
                let url = http_url(entry).map_err(|_| INVALID_ORIGIN)?;
                if url.path() != "/"
                    || url.query().is_some()
                    || url.fragment().is_some()
                    || url.host_str().is_some_and(|host| host.contains('*'))
                {
                    return Err(INVALID_ORIGIN);
                }
                Ok(url.origin())
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            hosts,
            private_origins,
        })
    }

    pub async fn post(
        &self,
        raw_url: &str,
        payload: &Value,
        trust: &TlsConnector,
    ) -> Result<StatusCode, HttpError> {
        let headers = HeaderMap::new();
        let response = self.open(raw_url, headers, payload, trust, TIMEOUT).await?;
        Ok(response.status())
    }

    /// [`Self::post`] with more request headers, for a response whose body
    /// the caller reads. `headers` replace the content type, but not the host
    /// and the framing of the body. `timeout` limits the wait for the response
    /// headers, the caller limits the body. Dropping the body closes the
    /// connection.
    pub async fn open(
        &self,
        raw_url: &str,
        headers: HeaderMap,
        payload: &Value,
        trust: &TlsConnector,
        timeout: Duration,
    ) -> Result<Response<Incoming>, HttpError> {
        let mut request = Request::post("/")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(payload.to_string())))
            .map_err(|_| failed("Outbound request failed"))?;
        request.headers_mut().extend(headers);
        self.dispatch(raw_url, request, trust, timeout).await
    }

    /// Like [`Self::open`] for any method and body. The response reads its body
    /// within limits.
    pub async fn request(
        &self,
        raw_url: &str,
        request: OutboundRequest,
        trust: &TlsConnector,
    ) -> Result<OutboundResponse, HttpError> {
        let mut message = Request::new(Full::new(request.body));
        *message.method_mut() = request.method;
        message.headers_mut().extend(request.headers);
        let response = self
            .dispatch(raw_url, message, trust, request.timeout)
            .await?;
        let (head, body) = response.into_parts();
        Ok(OutboundResponse {
            status: head.status,
            headers: head.headers,
            body,
        })
    }

    /// Checks the destination and sends the request there. The address and the
    /// framing of the body are set here. A redirect is a response like any other.
    async fn dispatch(
        &self,
        raw_url: &str,
        mut request: Request<Full<Bytes>>,
        trust: &TlsConnector,
        timeout: Duration,
    ) -> Result<Response<Incoming>, HttpError> {
        let url = http_url(raw_url)?;
        let host = normalize_host(url.host_str().expect("HTTP URLs have a host"));
        if !self.allows_host(&host) {
            return Err(HttpError::forbidden(
                "OUTBOUND_HOST_NOT_ALLOWED",
                "Outbound host is not allowlisted",
            ));
        }
        let port = url.port_or_known_default().expect("HTTP URLs have a port");
        let addresses = match url.host().expect("HTTP URLs have a host") {
            Host::Domain(host) => {
                tokio::time::timeout(TIMEOUT, tokio::net::lookup_host((host, port)))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .ok_or_else(|| {
                        HttpError::bad_request(
                            "OUTBOUND_HOST_UNRESOLVABLE",
                            "Outbound host cannot be resolved",
                        )
                    })?
                    .collect::<Vec<_>>()
            }
            Host::Ipv4(ip) => vec![SocketAddr::new(ip.into(), port)],
            Host::Ipv6(ip) => vec![SocketAddr::new(ip.into(), port)],
        };
        self.check_addresses(&url.origin(), &addresses)?;

        // Keep the URL hostname for HTTP Host and TLS verification. The
        // connection goes only to the addresses checked above.
        let invalid = || failed("Outbound request failed");
        *request.uri_mut() = url[Position::BeforePath..Position::AfterQuery]
            .parse()
            .map_err(|_| invalid())?;
        let host_value = HeaderValue::from_str(&url[Position::BeforeHost..Position::AfterPort])
            .map_err(|_| invalid())?;
        let headers = request.headers_mut();
        for name in [
            header::CONTENT_LENGTH,
            header::TRANSFER_ENCODING,
            header::CONNECTION,
        ] {
            headers.remove(name);
        }
        headers.insert(header::HOST, host_value);
        let tls_host = (url.scheme() == "https").then_some(host.as_str());
        tokio::time::timeout(
            timeout,
            send(addresses.as_slice(), tls_host, trust, request),
        )
        .await
        .map_err(|_| failed("Outbound request timed out"))?
        .map_err(|_| failed("Outbound request failed"))
    }

    fn allows_host(&self, host: &str) -> bool {
        self.hosts.iter().any(|candidate| {
            candidate == host
                || candidate
                    .strip_prefix('*')
                    .filter(|suffix| suffix.starts_with('.'))
                    .is_some_and(|suffix| host.ends_with(suffix))
        })
    }

    fn check_addresses(&self, origin: &Origin, addresses: &[SocketAddr]) -> Result<(), HttpError> {
        if addresses.is_empty()
            || (!self.private_origins.contains(origin)
                && addresses.iter().any(|address| !is_public(address.ip())))
        {
            return Err(HttpError::forbidden(
                "OUTBOUND_ADDRESS_NOT_ALLOWED",
                "Outbound host resolves to a private or reserved address",
            ));
        }
        Ok(())
    }
}

fn entries(input: &str) -> impl Iterator<Item = &str> {
    input
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

fn http_url(raw_url: &str) -> Result<Url, HttpError> {
    let url = Url::parse(raw_url).map_err(|_| {
        HttpError::bad_request(
            "OUTBOUND_URL_INVALID",
            "Outbound URL must be a valid HTTP(S) URL",
        )
    })?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(HttpError::bad_request(
            "OUTBOUND_URL_INVALID",
            "Outbound URL must use HTTP(S) without embedded credentials",
        ));
    }
    Ok(url)
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return is_public_v4(mapped);
            }
            let [a, b, ..] = ip.segments();
            // Global unicast, excluding special-purpose blocks such as the
            // documentation, Teredo and 6to4 prefixes.
            a & 0xe000 == 0x2000
                && !(a == 0x2001 && (b < 0x0200 || b == 0x0db8))
                && a != 0x2002
                && !(a == 0x3fff && b < 0x1000)
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    !matches!(
        ip.octets(),
        [0 | 10 | 127 | 224..=255, ..]
            | [100, 64..=127, ..]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 0, 0 | 2, _]
            | [192, 88, 99, _]
            | [192, 168, ..]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    #[test]
    fn exact_origins_and_wildcard_hosts_are_independent() {
        let policy = OutboundPolicy::parse(
            " *.example.test, [::1] ",
            "https://hooks.example.test:443,http://[::1]:8000",
        )
        .unwrap();
        assert!(policy.allows_host("hooks.example.test"));
        assert!(!policy.allows_host("example.test"));
        assert!(!policy.allows_host("notexample.test"));
        assert!(policy.allows_host("::1"));
        let mixed = [
            "8.8.8.8:443".parse().unwrap(),
            "127.0.0.1:443".parse().unwrap(),
        ];
        let origin = |url| http_url(url).unwrap().origin();
        assert!(
            policy
                .check_addresses(&origin("https://hooks.example.test/path"), &mixed)
                .is_ok()
        );
        assert!(
            policy
                .check_addresses(&origin("https://hooks.example.test:444"), &mixed)
                .is_err()
        );
        assert!(
            policy
                .check_addresses(&origin("http://hooks.example.test"), &mixed)
                .is_err()
        );
        assert!(OutboundPolicy::parse("", "https://*.example.test").is_err());
        assert!(OutboundPolicy::parse("", "https://example.test/path").is_err());
        assert!(http_url("https://user@example.test").is_err());
    }

    #[tokio::test]
    async fn sends_to_an_approved_private_origin_without_following_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let receiver = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 1024];
            while !request.ends_with(br#"{"ok":true}"#) {
                let read = stream.read(&mut chunk).unwrap();
                assert!(read > 0, "incomplete request");
                request.extend_from_slice(&chunk[..read]);
            }
            let reply = "HTTP/1.1 302 Found\r\nLocation: http://192.0.2.1/\r\n\
                         Content-Length: 0\r\nConnection: close\r\n\r\n";
            stream.write_all(reply.as_bytes()).unwrap();
            String::from_utf8(request).unwrap()
        });
        let trust = trust(None).unwrap();
        let url = format!("http://localhost:{port}/hook");
        let payload = serde_json::json!({"ok": true});

        let public_only = OutboundPolicy::parse("localhost", "").unwrap();
        let refused = public_only.post(&url, &payload, &trust).await.unwrap_err();
        assert_eq!(refused.code, "OUTBOUND_ADDRESS_NOT_ALLOWED");
        let approved = format!("http://localhost:{port}");
        let policy = OutboundPolicy::parse("localhost", &approved).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "other.example.test".parse().unwrap());
        headers.insert(header::CONTENT_LENGTH, "1".parse().unwrap());
        headers.insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
        let response = policy
            .open(&url, headers, &payload, &trust, TIMEOUT)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FOUND);
        let request = receiver.join().unwrap();
        assert!(!request.contains("other.example.test"), "{request}");
        assert!(request.contains("content-length: 11\r\n"), "{request}");
        assert!(
            request.contains("content-type: text/plain\r\n") && !request.contains("json\r\n"),
            "{request}"
        );
        assert!(request.starts_with("POST /hook HTTP/1.1\r\n"), "{request}");
        assert!(
            request.contains(&format!("host: localhost:{port}\r\n")),
            "{request}"
        );
    }

    #[test]
    fn rejects_private_and_reserved_address_ranges() {
        for ip in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.0.1",
            "172.31.0.1",
            "192.168.0.1",
            "198.18.0.1",
            "224.0.0.1",
            "::1",
            "::ffff:7f00:1",
            "fd00::1",
            "febf::1",
            "ff02::1",
            "2001:db8::1",
            "64:ff9b::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "::ffff:8.8.8.8", "2606:4700::1111"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    /// Answers each connection with the same text and closes it.
    fn answering(reply: &'static str) -> (OutboundPolicy, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://localhost:{}", listener.local_addr().unwrap().port());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let _ = stream.read(&mut [0; 1024]);
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        (OutboundPolicy::parse("localhost", &origin).unwrap(), origin)
    }

    async fn open(reply: &'static str) -> OutboundResponse {
        let (policy, origin) = answering(reply);
        let trust = trust(None).unwrap();
        let request = OutboundRequest {
            method: Method::GET,
            headers: vec![(header::ACCEPT, HeaderValue::from_static("text/plain"))],
            body: Bytes::new(),
            timeout: TIMEOUT,
        };
        policy.request(&origin, request, &trust).await.unwrap()
    }

    #[tokio::test]
    async fn a_body_has_limits_and_must_be_complete() {
        const WHOLE: &str = "HTTP/1.1 200 OK\r\nX-Kind: a\r\nContent-Length: 5\r\n\r\nhello";
        const CUT: &str = "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nhello";
        let response = open(WHOLE).await;
        assert_eq!(response.headers["x-kind"], "a");
        assert_eq!(response.bytes(5, TIMEOUT).await.unwrap(), b"hello");
        for (reply, limit, message) in [
            (WHOLE, 4, "Outbound response is too large"),
            (CUT, 100, "Outbound response is incomplete"),
        ] {
            let error = open(reply).await.bytes(limit, TIMEOUT).await.unwrap_err();
            assert_eq!(error.message, message);
        }
        let mut response = open(CUT).await;
        assert_eq!(response.chunk(TIMEOUT).await.unwrap().unwrap(), "hello");
        assert!(response.chunk(TIMEOUT).await.is_err());
    }
}
