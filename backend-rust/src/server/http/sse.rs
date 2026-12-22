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
    task::{Context, Poll, ready},
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{Instant, Sleep, sleep},
};

/// Events that may wait for a slow client.
const BUFFERED_EVENTS: usize = 32;
/// A client that takes no event for this long is gone.
const SEND_TIMEOUT: Duration = Duration::from_secs(60);
/// The longest silence of a stream. A model can think for longer than a proxy or
/// a client waits for the next byte.
const KEEP_ALIVE: Duration = Duration::from_secs(10);
/// A comment, which readers of server-sent events skip.
const COMMENT: &str = ": keep-alive\n\n";

/// The writing end. The response ends when every clone is dropped.
#[derive(Clone)]
pub struct EventSender(mpsc::Sender<Bytes>);

struct Events {
    events: mpsc::Receiver<Bytes>,
    /// Ends when a comment is due.
    silence: Pin<Box<Sleep>>,
}

impl hyper::body::Body for Events {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let bytes = match self.events.poll_recv(context) {
            Poll::Ready(Some(bytes)) => bytes,
            Poll::Ready(None) => return Poll::Ready(None),
            Poll::Pending => {
                ready!(self.silence.as_mut().poll(context));
                Bytes::from_static(COMMENT.as_bytes())
            }
        };
        self.silence.as_mut().reset(Instant::now() + KEEP_ALIVE);
        Poll::Ready(Some(Ok(Frame::data(bytes))))
    }
}

pub fn event_stream() -> (EventSender, Response) {
    let (sender, receiver) = mpsc::channel(BUFFERED_EVENTS);
    let events = Events {
        events: receiver,
        silence: Box::pin(sleep(KEEP_ALIVE)),
    };
    let mut response = Response::new(Body::new(events));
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

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    async fn frame(body: &mut Body) -> Option<String> {
        let data = body.frame().await?.unwrap().into_data().unwrap();
        Some(String::from_utf8(data.to_vec()).unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_stream_sends_comments() {
        let (events, response) = event_stream();
        let mut body = response.into_body();
        let started = Instant::now();
        for turn in 1..=2 {
            assert_eq!(frame(&mut body).await.as_deref(), Some(COMMENT));
            assert_eq!(started.elapsed(), KEEP_ALIVE * turn);
        }
        // An event starts the silence anew.
        sleep(KEEP_ALIVE / 2).await;
        assert!(events.try_send(event(None, "x")));
        assert_eq!(frame(&mut body).await.as_deref(), Some("data: x\n\n"));
        let sent = Instant::now();
        assert_eq!(frame(&mut body).await.as_deref(), Some(COMMENT));
        assert_eq!(sent.elapsed(), KEEP_ALIVE);
        drop(events);
        assert_eq!(frame(&mut body).await, None);
    }
}
