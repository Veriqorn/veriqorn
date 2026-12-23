//! Live updates over a WebSocket: what happens to the runs of the projects that
//! the caller may see.
//!
//! The server sends one text message per event, see [`RunEvent::message`], and
//! expects none. A connection watches every project of its user, so it has
//! nothing to subscribe to. The `subscribeToTestRun` messages that the Bun
//! backend accepted never filtered anything, so they are ignored.
//!
//! The session cookie comes with the handshake of every page, so the handshake
//! is refused to pages of other sites. Access is read from the database again
//! for every event and every heartbeat.
//!
//! A connection holds no queue of its own: a slow one misses the oldest events
//! of [`RunEvents`](crate::server::events::RunEvents) and is closed when it
//! takes no message at all.

use crate::server::{
    auth::{
        CurrentUser,
        project::{self, ProjectRole},
        session,
    },
    config::Config,
    error::HttpError,
    events::RunEvent,
    http::cookies,
    routes::Routes,
    state::ServerState,
};
use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket, close_code},
    },
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard},
    time::Duration,
};
use tokio::{
    sync::{Semaphore, broadcast},
    time::{Instant, MissedTickBehavior, interval_at, timeout},
};

#[cfg(test)]
mod tests;

/// One per open page. A further one is refused: closing another one instead
/// would make its page connect again and close the next.
const PER_ACCOUNT: usize = 32;
const CONNECTIONS: usize = 1000;
/// Access checks that may use the database at once. The pool has to serve the
/// requests too.
const CHECKS: usize = 4;
const MAX_MESSAGE: usize = 4 * 1024;
/// Clients send next to nothing: answers to pings.
const MESSAGES_PER_MINUTE: u32 = 120;
/// How often the server pings and checks the session.
const HEARTBEAT: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(30)
};
/// A client that sends nothing for this long, not even a pong, is gone.
const SILENCE: Duration = if cfg!(test) {
    Duration::from_secs(10)
} else {
    Duration::from_secs(75)
};
/// A client that takes no message for this long is gone.
const SEND_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(10)
};

pub fn routes() -> Routes {
    Routes::default().websocket("/ws", connect)
}

/// The open connections of this process.
pub struct LiveState {
    open: Mutex<Open>,
    checks: Semaphore,
}

#[derive(Default)]
struct Open {
    total: usize,
    accounts: HashMap<i32, usize>,
}

impl Default for LiveState {
    fn default() -> Self {
        Self {
            open: Mutex::default(),
            checks: Semaphore::new(CHECKS),
        }
    }
}

impl LiveState {
    fn open(&self) -> MutexGuard<'_, Open> {
        self.open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn take(&self, account: i32) -> Result<(), HttpError> {
        let refuse =
            |status, message| Err(HttpError::new(status, "LIVE_CONNECTION_LIMIT", message));
        let mut open = self.open();
        if open.accounts.get(&account).copied().unwrap_or(0) >= PER_ACCOUNT {
            let status = StatusCode::TOO_MANY_REQUESTS;
            return refuse(status, "Too many live connections of this account");
        }
        if open.total >= CONNECTIONS {
            let status = StatusCode::SERVICE_UNAVAILABLE;
            return refuse(status, "Too many live connections");
        }
        open.total += 1;
        *open.accounts.entry(account).or_default() += 1;
        Ok(())
    }

    fn release(&self, account: i32) {
        let mut open = self.open();
        open.total -= 1;
        if let Some(count) = open.accounts.get_mut(&account) {
            *count -= 1;
            if *count == 0 {
                open.accounts.remove(&account);
            }
        }
    }
}

/// The place of one connection among [`LiveState`], free again when dropped.
struct Slot {
    state: ServerState,
    account: i32,
}

impl Slot {
    fn take(state: &ServerState, account: i32) -> Result<Self, HttpError> {
        state.live.take(account)?;
        Ok(Self {
            state: state.clone(),
            account,
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.state.live.release(self.account);
    }
}

/// Browsers name the page that opens a WebSocket, and CORS does not apply to it.
/// Other clients send no `Origin`, and have no cookie that a page could use.
fn check_origin(config: &Config, headers: &HeaderMap) -> Result<(), HttpError> {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return Ok(());
    };
    let listed = config
        .cors_origins
        .iter()
        .any(|allowed| allowed.as_bytes() == origin.as_bytes());
    // The page that this server, or the proxy in front of both, has served.
    let own = || {
        let origin = origin.to_str().ok()?;
        let authority = origin
            .strip_prefix("https://")
            .or_else(|| origin.strip_prefix("http://"))?;
        let host = headers.get(header::HOST)?.to_str().ok()?;
        Some(authority.eq_ignore_ascii_case(host))
    };
    if listed || own() == Some(true) {
        Ok(())
    } else {
        Err(HttpError::forbidden(
            "ORIGIN_FORBIDDEN",
            "This origin may not open a live connection",
        ))
    }
}

async fn connect(
    State(state): State<ServerState>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response, HttpError> {
    check_origin(&state.config, &headers)?;
    let token = cookies::read_token(&headers)
        .ok_or_else(|| HttpError::unauthorized("AUTH_REQUIRED", "Authentication is required"))?
        .to_owned();
    let user = session::authenticate(&state, &token).await?;
    let slot = Slot::take(&state, user.id)?;
    // Before the answer, so the client misses nothing that happens after it.
    let events = state.events.subscribe();
    let client = Client { state, token, slot };
    Ok(upgrade
        .read_buffer_size(MAX_MESSAGE)
        .max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .on_upgrade(move |socket| client.serve(socket, events)))
}

/// What a connection may get now.
#[derive(Debug, PartialEq, Eq)]
enum Access {
    Granted,
    Denied,
    /// The session or the key does not work any more.
    SignedOut,
}

struct Client {
    state: ServerState,
    /// The credential of the handshake. It must stay valid.
    token: String,
    slot: Slot,
}

impl Client {
    async fn user(&self) -> Result<CurrentUser, Access> {
        match session::authenticate(&self.state, &self.token).await {
            Ok(user) if user.id == self.slot.account => Ok(user),
            // The database may be away for a moment. Nothing is sent without
            // this check, so the connection can stay.
            Err(error) if !error.status.is_client_error() => Err(Access::Denied),
            _ => Err(Access::SignedOut),
        }
    }

    /// Signs in again and, for an event, reads the role in its project.
    async fn access(&self, project_id: Option<&str>) -> Access {
        let _permit = self.state.live.checks.acquire().await;
        let user = match self.user().await {
            Ok(user) => user,
            Err(access) => return access,
        };
        let Some(project_id) = project_id else {
            return Access::Granted;
        };
        match project::grant(&self.state, &user, project_id).await {
            Ok(grant) if !grant.archived && grant.allows(ProjectRole::Viewer) => Access::Granted,
            _ => Access::Denied,
        }
    }

    async fn serve(self, mut socket: WebSocket, mut events: broadcast::Receiver<RunEvent>) {
        let mut heartbeat = interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut heard = Instant::now();
        let (mut minute, mut received) = (Instant::now(), 0);
        loop {
            tokio::select! {
                message = socket.recv() => {
                    // An error is also a message above the size limit.
                    let Some(Ok(_)) = message else { break };
                    heard = Instant::now();
                    if heard - minute >= Duration::from_secs(60) {
                        (minute, received) = (heard, 0);
                    }
                    received += 1;
                    if received > MESSAGES_PER_MINUTE {
                        close(&mut socket, "Too many messages").await;
                        break;
                    }
                }
                event = events.recv() => {
                    let event = match event {
                        Ok(event) => event,
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    };
                    match self.access(Some(&event.project_id)).await {
                        Access::Granted => {
                            let text = event.message().to_string();
                            if !send(&mut socket, Message::text(text)).await {
                                break;
                            }
                        }
                        Access::Denied => {}
                        Access::SignedOut => {
                            close(&mut socket, "Authentication failed").await;
                            break;
                        }
                    }
                }
                _ = heartbeat.tick() => {
                    if heard.elapsed() >= SILENCE {
                        break;
                    }
                    if self.access(None).await == Access::SignedOut {
                        close(&mut socket, "Authentication failed").await;
                        break;
                    }
                    if !send(&mut socket, Message::Ping(Default::default())).await {
                        break;
                    }
                }
            }
        }
    }
}

/// `false` means that the client is gone or reads too slowly.
async fn send(socket: &mut WebSocket, message: Message) -> bool {
    matches!(
        timeout(SEND_TIMEOUT, socket.send(message)).await,
        Ok(Ok(()))
    )
}

async fn close(socket: &mut WebSocket, reason: &'static str) {
    let frame = CloseFrame {
        code: close_code::POLICY,
        reason: reason.into(),
    };
    send(socket, Message::Close(Some(frame))).await;
}
