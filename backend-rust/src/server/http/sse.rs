//! A response of server-sent events that a task writes through a channel.

use axum::{
    body::{Body, Bytes},
    http::{HeaderName, HeaderValue, header},
    response::Response,
};
use hyper::body::Frame;
use serde_json::Value;
use std::{
    convert::Infallible,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::mpsc;

/// Events that may wait for a slow client.
const BUFFERED_EVENTS: usize = 32;
/// A client that takes no event for this long is gone.
const SEND_TIMEOUT: Duration = Duration::from_secs(60);

/// The writing end. The response ends when every clone is dropped.
#[derive(Clone)]
pub struct EventSender(mpsc::Sender<Bytes>);

struct Events(mpsc::Receiver<Bytes>);

impl hyper::body::Body for Events {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.0
            .poll_recv(context)
            .map(|event| event.map(|bytes| Ok(Frame::data(bytes))))
    }
}

pub fn event_stream() -> (EventSender, Response) {
    let (sender, receiver) = mpsc::channel(BUFFERED_EVENTS);
    let mut response = Response::new(Body::new(Events(receiver)));
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_TYPE, "text/event-stream"),
        (header::CACHE_CONTROL, "no-cache"),
        // Nginx would otherwise hold the events back.
        (HeaderName::from_static("x-accel-buffering"), "no"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    (EventSender(sender), response)
}

/// An event with a name, or only with data. The data must be a single line.
pub fn event(name: Option<&str>, data: &str) -> String {
    match name {
        Some(name) => format!("event: {name}\ndata: {data}\n\n"),
        None => format!("data: {data}\n\n"),
    }
}

impl EventSender {
    /// Waits for room. `false` means that the client is gone.
    pub async fn send(&self, event: String) -> bool {
        self.0
            .send_timeout(Bytes::from(event), SEND_TIMEOUT)
            .await
            .is_ok()
    }

    /// Sends JSON as the data of an unnamed event.
    pub async fn data(&self, value: &Value) -> bool {
        self.send(event(None, &value.to_string())).await
    }

    /// Does not wait. `false` means that the client is gone or reads too slowly.
    pub fn try_send(&self, event: String) -> bool {
        self.0.try_send(Bytes::from(event)).is_ok()
    }

    /// Returns when the client is gone.
    pub async fn closed(&self) {
        self.0.closed().await;
    }
}
