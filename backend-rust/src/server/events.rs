//! What happens to test runs, for clients that watch a project.
//!
//! Publish after the commit of the change, so that a client that reads the run at
//! once sees it. The live route (`domains/live.rs`) subscribes. It passes on only
//! the events of projects that its user may see, and checks that again for every
//! event.

use serde_json::{Value, json};
use tokio::sync::broadcast;

/// How many events a slow subscriber may be behind. It then gets
/// `RecvError::Lagged` and goes on with the oldest event that is left.
const BACKLOG: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunEventKind {
    Started,
    /// Results were added to a run that has ended.
    Updated,
    Finished,
    NewResults,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunEvent {
    pub kind: RunEventKind,
    pub project_id: String,
    pub run_id: i32,
}

impl RunEvent {
    /// The message that the clients know.
    pub fn message(&self) -> Value {
        let run = json!({"id": self.run_id, "projectId": self.project_id});
        let mut data = run.clone();
        let event = match self.kind {
            RunEventKind::Started => "testRunStarted",
            RunEventKind::Updated => "testRunUpdated",
            RunEventKind::Finished => "testRunFinished",
            RunEventKind::NewResults => {
                data["testRun"] = run;
                "newTestResult"
            }
        };
        json!({"event": event, "data": data})
    }
}

pub struct RunEvents(broadcast::Sender<RunEvent>);

impl Default for RunEvents {
    fn default() -> Self {
        Self(broadcast::Sender::new(BACKLOG))
    }
}

impl RunEvents {
    pub fn publish(&self, kind: RunEventKind, project_id: &str, run_id: i32) {
        // An error only means that nobody watches.
        let _ = self.0.send(RunEvent {
            kind,
            project_id: project_id.to_owned(),
            run_id,
        });
    }

    /// Gets the events from now on, of all projects.
    pub fn subscribe(&self) -> broadcast::Receiver<RunEvent> {
        self.0.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn subscribers_get_the_messages_of_the_bun_backend() {
        let events = RunEvents::default();
        events.publish(RunEventKind::Started, "p", 1);
        let mut subscriber = events.subscribe();
        events.publish(RunEventKind::Finished, "p", 2);
        events.publish(RunEventKind::NewResults, "p", 3);
        assert_eq!(
            subscriber.recv().await.unwrap().message(),
            json!({"event": "testRunFinished", "data": {"id": 2, "projectId": "p"}})
        );
        assert_eq!(
            subscriber.recv().await.unwrap().message(),
            json!({"event": "newTestResult", "data": {
                "id": 3, "projectId": "p", "testRun": {"id": 3, "projectId": "p"}
            }})
        );
        assert!(subscriber.try_recv().is_err());
    }
}
