//! A storage in memory that misbehaves on request. Its connections are pipes, so
//! no port is open and the tests can use the paused clock of tokio.

use super::super::{config::Config, db, state::ServerState};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

pub struct Request {
    /// `PUT /bucket/key`
    pub line: String,
    /// The region of the signature.
    pub region: String,
}

pub enum Reply {
    /// A whole response.
    Answer(String),
    /// The head of a response, then the same bytes after each pause, forever.
    Drip(String, &'static [u8], Duration),
    /// Takes the request and says nothing.
    Silence,
    /// Takes the request and closes the connection.
    Hangup,
}

pub fn answer(status: u16, body: &str) -> Reply {
    let length = body.len();
    Reply::Answer(format!(
        "HTTP/1.1 {status} X\r\ncontent-length: {length}\r\n\r\n{body}"
    ))
}

type Accept = dyn Fn(usize) -> bool + Send + Sync;
type Handle = dyn Fn(&Request) -> Reply + Send + Sync;

pub struct Fake {
    requests: Mutex<Vec<String>>,
    dials: AtomicUsize,
    open: AtomicUsize,
    /// The largest number of connections at the same time.
    peak: AtomicUsize,
    accept: Box<Accept>,
    handle: Box<Handle>,
}

impl Fake {
    /// `accept` gets the number of the connection, from 1. Its `false` is an
    /// outage.
    pub fn new(
        accept: impl Fn(usize) -> bool + Send + Sync + 'static,
        handle: impl Fn(&Request) -> Reply + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::default(),
            dials: AtomicUsize::default(),
            open: AtomicUsize::default(),
            peak: AtomicUsize::default(),
            accept: Box::new(accept),
            handle: Box::new(handle),
        })
    }

    /// A server that has this storage as the MinIO of the installation. It has no
    /// database.
    pub fn state(self: &Arc<Self>) -> ServerState {
        let mut config = Config::from_lookup(|name| {
            let value = match name {
                "DATABASE_URL" => "postgresql://nobody@127.0.0.1:1/none",
                "JWT_SECRET" | "MINIO_ACCESS_KEY" | "MINIO_SECRET_KEY" => "synthetic",
                "NODE_ENV" => "test",
                _ => return None,
            };
            Some(value.to_owned())
        })
        .unwrap();
        let fake = self.clone();
        config.storage.network.fake = Some(Arc::new(move || fake.clone().dial()));
        let pool = db::create_pool(&config.database).unwrap();
        ServerState::new(config, pool)
    }

    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    pub fn count(&self, method: &str) -> usize {
        let requests = self.requests();
        requests
            .iter()
            .filter(|line| line.starts_with(method))
            .count()
    }

    pub fn dials(&self) -> usize {
        self.dials.load(Ordering::SeqCst)
    }

    pub fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }

    fn dial(self: Arc<Self>) -> Option<DuplexStream> {
        let number = self.dials.fetch_add(1, Ordering::SeqCst) + 1;
        if !(self.accept)(number) {
            return None;
        }
        let (client, server) = duplex(16 * 1024);
        tokio::spawn(async move {
            let open = self.open.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(open, Ordering::SeqCst);
            // Ends with an error when the client goes away.
            let _ = self.serve(server).await;
            self.open.fetch_sub(1, Ordering::SeqCst);
        });
        Some(client)
    }

    async fn serve(&self, mut stream: DuplexStream) -> std::io::Result<()> {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await?);
        }
        let head = String::from_utf8(head).unwrap();
        let after = |name: &str, end: char| {
            let rest = head.split_once(name).map(|(_, rest)| rest);
            rest.and_then(|rest| rest.split(end).next())
                .unwrap_or_default()
        };
        let length = after("content-length: ", '\r').parse().unwrap_or(0);
        let mut content = vec![0; length];
        stream.read_exact(&mut content).await?;
        let request = Request {
            line: head.split(" HTTP/").next().unwrap().to_owned(),
            // Credential=<key>/<day>/<region>/s3/aws4_request
            region: after("Credential=", ',').split('/').nth(2).unwrap().into(),
        };
        self.requests.lock().unwrap().push(request.line.clone());
        // Long enough for the tests of parallel requests.
        tokio::time::sleep(Duration::from_millis(10)).await;
        match (self.handle)(&request) {
            Reply::Answer(response) => stream.write_all(response.as_bytes()).await,
            Reply::Hangup => Ok(()),
            Reply::Silence => stream.read_u8().await.map(drop),
            Reply::Drip(head, chunk, pause) => {
                stream.write_all(head.as_bytes()).await?;
                loop {
                    tokio::time::sleep(pause).await;
                    stream.write_all(chunk).await?;
                }
            }
        }
    }
}
