//! The loop that accepts connections. `axum::serve` accepts any number of them
//! and waits forever for a client that stops halfway, so this one has limits.

use axum::{
    BoxError, Router,
    body::{Body, Bytes, HttpBody},
    extract::ConnectInfo,
};
use hyper::{
    Request,
    body::{Frame, Incoming, SizeHint},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{
    io::{self, ErrorKind, IoSlice},
    net::SocketAddr,
    pin::{Pin, pin},
    sync::Arc,
    task::{Context, Poll, ready},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore, watch},
    task::JoinSet,
    time::{Sleep, sleep},
};
use tower::ServiceExt;

/// What one connection may hold of a request that is not read yet. Longer
/// headers are answered with `431`.
const BUFFER: usize = 64 * 1024;

#[derive(Clone, Copy)]
pub struct Limits {
    /// Open connections. More of them wait until one ends.
    pub connections: usize,
    /// How long the headers of a request may take. The time starts when the
    /// connection is ready for it, so an idle connection ends too.
    pub headers: Duration,
    /// How long a client may send nothing of a body, or take nothing of an
    /// answer.
    pub stall: Duration,
}

/// Live pages and MCP clients take up to 2000 connections. A proxy often keeps
/// an idle connection for 60 seconds and must be the one that closes it.
pub const LIMITS: Limits = Limits {
    connections: 4096,
    headers: Duration::from_secs(75),
    stall: Duration::from_secs(120),
};

/// Serves until `stopping` becomes true and the open requests have ended.
pub async fn serve(
    listener: TcpListener,
    app: Router,
    limits: Limits,
    mut stopping: watch::Receiver<bool>,
) {
    let places = Arc::new(Semaphore::new(limits.connections));
    let mut connections = JoinSet::new();
    loop {
        let next = async {
            let place = places.clone().acquire_owned().await;
            let (stream, peer) = accept(&listener).await;
            (stream, peer, place.expect("the semaphore is never closed"))
        };
        let (stream, peer, place) = tokio::select! {
            next = next => next,
            () = stopped(&mut stopping) => break,
        };
        while connections.try_join_next().is_some() {}
        limit_kernel(&stream, limits.stall);
        let client = Client {
            stream,
            patience: Patience::new(limits.stall),
            _place: place,
        };
        let app = app.clone();
        connections.spawn(connection(client, peer, app, limits, stopping.clone()));
    }
    drop(listener);
    while connections.join_next().await.is_some() {}
}

async fn accept(listener: &TcpListener) -> (TcpStream, SocketAddr) {
    loop {
        match listener.accept().await {
            Ok(accepted) => return accepted,
            // This client has left already.
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
                ) => {}
            // Out of file handles, as a rule. Others must end first.
            Err(error) => {
                eprintln!("Cannot accept a connection: {error}");
                sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

/// Limits how long an answer waits for the client in the buffers of the system.
/// A short answer fits there whole, and then the server has nothing left to
/// write and to measure. Only Linux has such a limit; it resets the connection.
fn limit_kernel(stream: &TcpStream, stall: Duration) {
    #[cfg(target_os = "linux")]
    {
        let stall = u32::try_from(stall.as_millis()).unwrap_or(u32::MAX);
        if let Err(error) = rustix::net::sockopt::set_tcp_user_timeout(stream, stall) {
            eprintln!("Cannot limit a connection: {error}");
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (stream, stall);
}

async fn connection(
    client: Client,
    peer: SocketAddr,
    app: Router,
    limits: Limits,
    mut stopping: watch::Receiver<bool>,
) {
    let service = service_fn(move |mut request: Request<Incoming>| {
        request.extensions_mut().insert(ConnectInfo(peer));
        let request = request.map(|body| {
            Body::new(Upload {
                body,
                patience: Patience::new(limits.stall),
            })
        });
        app.clone().oneshot(request)
    });
    let mut connection = pin!(
        http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(limits.headers)
            .max_buf_size(BUFFER)
            .max_header_size(BUFFER)
            .serve_connection(TokioIo::new(client), service)
            .with_upgrades()
    );
    // An error means that the client broke the connection or a limit.
    tokio::select! {
        _ = connection.as_mut() => return,
        () = stopped(&mut stopping) => connection.as_mut().graceful_shutdown(),
    }
    let _ = connection.await;
}

async fn stopped(stopping: &mut watch::Receiver<bool>) {
    let _ = stopping.wait_for(|stop| *stop).await;
}

/// Measures how long a client keeps the server waiting.
struct Patience {
    limit: Duration,
    waiting: Option<Pin<Box<Sleep>>>,
}

impl Patience {
    fn new(limit: Duration) -> Self {
        Self {
            limit,
            waiting: None,
        }
    }

    /// Passes a result on, and turns a wait over the limit into an error.
    fn check<T>(&mut self, cx: &mut Context<'_>, result: Poll<T>) -> Poll<Result<T, io::Error>> {
        if let Poll::Ready(value) = result {
            self.waiting = None;
            return Poll::Ready(Ok(value));
        }
        let limit = self.limit;
        let waiting = self.waiting.get_or_insert_with(|| Box::pin(sleep(limit)));
        ready!(waiting.as_mut().poll(cx));
        Poll::Ready(Err(ErrorKind::TimedOut.into()))
    }
}

/// The body of a request.
struct Upload {
    body: Incoming,
    patience: Patience,
}

impl HttpBody for Upload {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let frame = Pin::new(&mut self.body).poll_frame(cx);
        Poll::Ready(match ready!(self.patience.check(cx, frame)) {
            Ok(frame) => frame.map(|frame| frame.map_err(Into::into)),
            Err(error) => Some(Err(error.into())),
        })
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// A connection. It gives its place back when it is closed, which for a web
/// socket is long after its request.
struct Client {
    stream: TcpStream,
    patience: Patience,
    _place: OwnedSemaphorePermit,
}

impl Client {
    /// Ends the connection of a client that takes nothing. A usual close would
    /// leave it to the system, which offers the unsent bytes to the client for
    /// as long as that one answers. A reset drops them.
    fn check(
        &mut self,
        cx: &mut Context<'_>,
        written: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        let checked = ready!(self.patience.check(cx, written));
        if checked.is_err() {
            let _ = self.stream.set_zero_linger();
        }
        Poll::Ready(checked.flatten())
    }
}

impl AsyncRead for Client {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buffer)
    }
}

impl AsyncWrite for Client {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write(cx, bytes);
        self.check(cx, written)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        slices: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write_vectored(cx, slices);
        self.check(cx, written)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::ws::{Message, WebSocketUpgrade},
        routing::{any, get, post},
    };
    use futures_util::{SinkExt, StreamExt, stream};
    use std::convert::Infallible;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpSocket, TcpStream},
        time::{sleep, timeout},
    };

    const SHORT: Duration = Duration::from_millis(200);
    const LONG: Duration = Duration::from_secs(10);

    struct Server {
        address: SocketAddr,
        stop: watch::Sender<bool>,
        serving: tokio::task::JoinHandle<()>,
    }

    impl Server {
        async fn start(connections: usize, headers: Duration, stall: Duration) -> Self {
            let app = Router::new()
                .route("/", get(async || "hello"))
                .route("/body", post(async |body: Bytes| body))
                .route(
                    "/large",
                    get(async || {
                        // In parts: Windows takes one buffer of any size at once.
                        let part = Bytes::from(vec![b'x'; 1 << 16]);
                        let parts = stream::repeat(Ok::<_, Infallible>(part));
                        Body::from_stream(parts.take(1024))
                    }),
                )
                .route("/small", get(async || Bytes::from(vec![b'x'; 200_000])))
                .route(
                    "/slow",
                    get(async || {
                        sleep(SHORT * 4).await;
                        "slow"
                    }),
                )
                .route(
                    "/echo",
                    any(async |upgrade: WebSocketUpgrade| {
                        upgrade.on_upgrade(async |mut socket| {
                            while let Some(Ok(Message::Text(text))) = socket.recv().await {
                                let _ = socket.send(Message::Text(text)).await;
                            }
                        })
                    }),
                );
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let limits = Limits {
                connections,
                headers,
                stall,
            };
            let (stop, stopping) = watch::channel(false);
            let serving = tokio::spawn(serve(listener, app, limits, stopping));
            Self {
                address,
                stop,
                serving,
            }
        }

        async fn send(&self, bytes: &str) -> TcpStream {
            let mut client = TcpStream::connect(self.address).await.unwrap();
            client.write_all(bytes.as_bytes()).await.unwrap();
            client
        }
    }

    fn request(path: &str) -> String {
        format!("GET {path} HTTP/1.1\r\nHost: qa.example.test\r\n\r\n")
    }

    /// Everything that arrives before the server closes the connection.
    async fn rest(client: &mut TcpStream) -> String {
        let mut answer = Vec::new();
        timeout(LONG, client.read_to_end(&mut answer))
            .await
            .expect("the connection stays open")
            .unwrap();
        String::from_utf8(answer).unwrap()
    }

    #[tokio::test]
    async fn a_silent_client_is_dropped() {
        let server = Server::start(100, SHORT, SHORT).await;
        for bytes in ["", "GET / HTTP/1.1\r\nHost: qa.exam"] {
            assert_eq!(rest(&mut server.send(bytes).await).await, "", "{bytes}");
        }
        let answer = rest(&mut server.send(&request("/")).await).await;
        assert!(answer.starts_with("HTTP/1.1 200") && answer.ends_with("hello"));

        let body = "POST /body HTTP/1.1\r\nHost: qa.example.test\r\nContent-Length: 9\r\n\r\nabc";
        let answer = rest(&mut server.send(body).await).await;
        assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
    }

    #[tokio::test]
    async fn headers_have_a_size_limit() {
        let server = Server::start(100, LONG, LONG).await;
        for (size, expected) in [(BUFFER - 200, true), (BUFFER, false), (BUFFER * 4, false)] {
            let header = "a".repeat(size);
            let request = format!("GET / HTTP/1.1\r\nHost: qa.example.test\r\nX: {header}\r\n\r\n");
            let mut client = TcpStream::connect(server.address).await.unwrap();
            // A refusal can arrive as 431 or, when the server has not read
            // everything, as a broken connection.
            let _ = client.write_all(request.as_bytes()).await;
            let mut answer = [0; 12];
            let _ = timeout(LONG, client.read_exact(&mut answer)).await.unwrap();
            assert_eq!(answer == *b"HTTP/1.1 200", expected, "{size}");
        }
    }

    #[tokio::test]
    async fn connections_over_the_limit_wait_for_a_free_place() {
        let server = Server::start(2, LONG, SHORT).await;
        // This one never reads its answer. It loses its place.
        let _stuck = server.send(&request("/large")).await;
        let silent = server.send("").await;
        let mut third = server.send(&request("/")).await;
        let mut byte = [0];
        timeout(LONG, third.read_exact(&mut byte))
            .await
            .expect("the client that reads nothing keeps its place")
            .unwrap();

        let mut fourth = server.send(&request("/")).await;
        assert!(timeout(SHORT, fourth.read_exact(&mut byte)).await.is_err());
        drop(silent);
        let answered = timeout(LONG, fourth.read_exact(&mut byte)).await;
        answered.expect("the free place is not used").unwrap();
    }

    /// A client that takes nothing: its receive buffer is small and stays full.
    async fn stuck(server: &Server, request: &str) -> TcpStream {
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        let mut client = socket.connect(server.address).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        client
    }

    /// Reads what is left. A closed connection still gives everything that the
    /// system holds for it, one that was reset ends with an error.
    async fn is_reset(mut client: TcpStream) -> bool {
        let mut left = Vec::new();
        let reading = timeout(LONG, client.read_to_end(&mut left)).await;
        reading.expect("still open").is_err()
    }

    #[tokio::test]
    async fn the_connection_of_a_client_that_takes_nothing_is_reset() {
        let server = Server::start(100, LONG, SHORT).await;
        let client = stuck(&server, &request("/large")).await;
        sleep(SHORT * 8).await;
        assert!(is_reset(client).await, "the system keeps the connection");
    }

    /// Such an answer leaves the server at once and waits in the system.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_answer_that_waits_in_the_system_has_the_limit_too() {
        let server = Server::start(100, LONG, Duration::from_secs(1)).await;
        let last = "GET /small HTTP/1.1\r\nHost: qa.example.test\r\nConnection: close\r\n\r\n";
        for request in [request("/small"), last.to_owned()] {
            let slow = stuck(&server, &request).await;
            let client = stuck(&server, &request).await;
            // Whoever reads in time gets everything.
            sleep(Duration::from_millis(500)).await;
            let mut slow = slow;
            let mut answer = vec![0; 200_000];
            timeout(LONG, slow.read_exact(&mut answer))
                .await
                .unwrap()
                .unwrap();
            sleep(Duration::from_secs(4)).await;
            assert!(is_reset(client).await, "the system keeps {request}");
        }
    }

    #[tokio::test]
    async fn a_slow_answer_is_not_cut() {
        let server = Server::start(100, SHORT, SHORT).await;
        let answer = rest(&mut server.send(&request("/slow")).await).await;
        assert!(answer.ends_with("slow"), "{answer}");
    }

    #[tokio::test]
    async fn a_web_socket_stays_open_and_keeps_its_place() {
        let server = Server::start(1, SHORT, SHORT).await;
        let url = format!("ws://{}/echo", server.address);
        let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let mut second = server.send(&request("/")).await;
        sleep(SHORT * 3).await;
        socket.send("still here".into()).await.unwrap();
        let echo = socket.next().await.unwrap().unwrap();
        assert_eq!(echo.to_text().unwrap(), "still here");
        let mut byte = [0];
        assert!(timeout(SHORT, second.read_exact(&mut byte)).await.is_err());

        // It does not hold up a stop.
        server.stop.send(true).unwrap();
        timeout(LONG, server.serving).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_stop_waits_for_open_requests_only() {
        let server = Server::start(100, LONG, LONG).await;
        let mut idle = server.send(&request("/")).await;
        let mut slow = server.send(&request("/slow")).await;
        sleep(SHORT).await;
        server.stop.send(true).unwrap();
        assert!(rest(&mut idle).await.ends_with("hello"));
        assert!(!server.serving.is_finished());
        assert!(rest(&mut slow).await.ends_with("slow"));
        timeout(LONG, server.serving).await.unwrap().unwrap();
        assert!(TcpStream::connect(server.address).await.is_err());
    }
}
