//! Indexes the system project again when its sources change: at an interval,
//! after a change of a local directory, or when a webhook arrives.
//!
//! Every server on a database does this. The table of the jobs tells them whether
//! another one was first.

use super::{
    jobs::{self, Change, Job},
    read_setting, repositories,
};
use crate::server::{auth::project::DEFAULT_PROJECT_ID, error::HttpError, state::ServerState};
use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

pub const CONFIG: &str = "autoIndexConfig";
const TICK: Duration = Duration::from_secs(30);
const MAX_MINUTES: f64 = 7.0 * 24.0 * 60.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    enabled: bool,
    mode: &'static str,
    poll_minutes: u32,
    main_branch: String,
    watch: bool,
    watch_minutes: u32,
}

impl Config {
    /// Takes what is valid and the defaults for the rest.
    pub fn parse(value: &Value) -> Self {
        let minutes = |name: &str, default: u32| {
            let minutes = value[name].as_f64().map(|n| n.clamp(1.0, MAX_MINUTES));
            minutes.map_or(default, |minutes| minutes as u32)
        };
        let mut modes = ["poll", "both"].into_iter();
        Self {
            enabled: value["enabled"] == true,
            mode: modes
                .find(|mode| value["mode"] == *mode)
                .unwrap_or("webhook"),
            poll_minutes: minutes("pollIntervalMinutes", 5),
            main_branch: value["mainBranch"].as_str().unwrap_or("main").to_owned(),
            watch: value["watchLocalSources"] != false,
            watch_minutes: minutes("watchIntervalMinutes", 1),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "mode": self.mode,
            "pollIntervalMinutes": self.poll_minutes,
            "mainBranch": self.main_branch,
            "watchLocalSources": self.watch,
            "watchIntervalMinutes": self.watch_minutes,
        })
    }

    fn polls(&self) -> bool {
        self.enabled && self.mode != "webhook"
    }

    fn poll_interval(&self) -> Duration {
        Duration::from_secs(u64::from(self.poll_minutes) * 60)
    }

    fn watches(&self) -> bool {
        self.enabled && self.watch
    }
}

/// The stored configuration, or `None` when nobody has saved one.
pub async fn stored(state: &ServerState) -> Result<Option<Config>, HttpError> {
    let raw = read_setting(state, CONFIG).await?;
    let value: Option<Value> = raw.and_then(|raw| serde_json::from_str(&raw).ok());
    Ok(value
        .filter(Value::is_object)
        .map(|value| Config::parse(&value)))
}

/// What automatic indexing does in this process.
#[derive(Default)]
pub struct Runtime {
    status: Mutex<Status>,
    turn: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Status {
    config: Option<Config>,
    last_run: Option<(String, String)>,
    next_poll: Option<(Instant, String)>,
    next_watch: Option<Instant>,
    /// The fingerprints of the local repositories, up to the last change that was
    /// dealt with.
    watched: BTreeMap<String, String>,
    errors: Vec<String>,
    note: Option<String>,
}

impl Status {
    /// Plans the next poll. `age` is the time since the last one.
    fn plan_poll(&mut self, now: Instant, age: Duration) {
        let config = self.config.as_ref().filter(|config| config.polls());
        self.next_poll = config.map(|config| {
            let pause = config.poll_interval().saturating_sub(age).max(TICK);
            let at = Utc::now() + pause;
            (now + pause, at.to_rfc3339_opts(SecondsFormat::Millis, true))
        });
    }

    fn started(&mut self, job: &Job, source: &str) {
        self.last_run = Some((crate::server::timestamps::now(), job.id.clone()));
        self.note = Some(format!("Last auto-index run was triggered by {source}."));
    }
}

impl Runtime {
    fn status(&self) -> MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn to_json(&self) -> Value {
        let status = self.status();
        let config = status.config.as_ref();
        let enabled = config.is_some_and(|config| config.enabled);
        let webhook = config.is_some_and(|config| config.mode == "webhook");
        let watched = status.watched.len();
        let mut value = json!({
            "active": enabled && (webhook || status.next_poll.is_some() || watched > 0),
            "mode": config.map_or("webhook", |config| config.mode),
            "lastRunAt": status.last_run.as_ref().map(|(at, _)| at),
            "lastRunJobId": status.last_run.as_ref().map(|(_, id)| id),
            "nextRunAt": status.next_poll.as_ref().map(|(_, at)| at),
            "watchedRepositories": watched,
            "watcherErrors": status.errors,
        });
        if let Some(note) = &status.note {
            value["note"] = note.as_str().into();
        }
        value
    }
}

pub async fn run(state: ServerState) {
    loop {
        // The reason of a failure is in the log. The next turn tries again.
        let _ = tick(&state, Instant::now()).await;
        tokio::time::sleep(TICK).await;
    }
}

/// Indexes the system project now.
pub async fn trigger(state: &ServerState, source: &str) -> Result<Job, HttpError> {
    let project = super::active_project(state, None).await?;
    let job = jobs::enqueue(state, project, Vec::new()).await?;
    state.ai.auto_index.status().started(&job, source);
    Ok(job)
}

/// Follows the stored configuration and starts what is due.
pub async fn tick(state: &ServerState, now: Instant) -> Result<(), HttpError> {
    let runtime = &state.ai.auto_index;
    let _turn = runtime.turn.lock().await;
    let config = stored(state).await?;
    let (poll, watch) = {
        let mut status = runtime.status();
        if status.config != config {
            status.note = config.as_ref().map(|config| {
                let note = match (config.enabled, config.polls()) {
                    (false, _) => "Auto-index is disabled.",
                    (_, true) => "Polling auto-index is active.",
                    _ => "Webhook auto-index is active; polling is disabled by mode.",
                };
                note.to_owned()
            });
            status.config = config.clone();
            status.next_watch = None;
            status.watched.clear();
            status.errors.clear();
            status.plan_poll(now, Duration::ZERO);
        }
        let due = |at: Option<Instant>| at.is_none_or(|at| now >= at);
        let poll = status.next_poll.as_ref().is_some_and(|(at, _)| now >= *at);
        (poll, due(status.next_watch))
    };
    let mut started = false;
    if let Some(config) = config.as_ref().filter(|config| config.watches() && watch) {
        started = look(state, config, now).await?;
    }
    if started {
        runtime.status().plan_poll(now, Duration::ZERO);
    } else if let Some(config) = config.filter(|_| poll) {
        runtime.status().plan_poll(now, Duration::ZERO);
        // The clocks of the servers and their turns are not the same.
        let pause = config.poll_interval() - TICK;
        let project = super::active_project(state, None).await?;
        match jobs::enqueue_after(state, project, pause).await? {
            Ok(job) => runtime.status().started(&job, "the poller"),
            Err(age) => runtime.status().plan_poll(now, age),
        }
    }
    Ok(())
}

/// Looks for changes of the local repositories. `true` when it has started a job.
async fn look(state: &ServerState, config: &Config, now: Instant) -> Result<bool, HttpError> {
    let runtime = &state.ai.auto_index;
    let (mut watched, errors) = scan(state).await?;
    let old = runtime.status().watched.clone();
    let mut changed = watched.clone();
    // Also what this server sees for the first time: it can have changed while no
    // server was looking. The index tells whether it has.
    changed.retain(|id, new| old.get(id) != Some(new));
    let mut pause = Duration::from_secs(u64::from(config.watch_minutes) * 60);
    let mut added = None;
    if !changed.is_empty() {
        let project = super::active_project(state, None).await?;
        match jobs::enqueue_change(state, project, &changed, &old).await? {
            Change::Job(job) => added = Some(job),
            Change::Indexed => {}
            Change::Later => {
                // The next look finds the same change.
                for id in changed.keys() {
                    match old.get(id) {
                        Some(old) => watched.insert(id.clone(), old.clone()),
                        None => watched.remove(id),
                    };
                }
                pause = pause.min(TICK);
            }
        }
    }
    let mut status = runtime.status();
    status.watched = watched;
    status.errors = errors;
    status.next_watch = Some(now + pause);
    if let Some(job) = &added {
        status.started(job, "the watcher");
    }
    Ok(added.is_some())
}

/// Looks at the local repositories of the system project.
async fn scan(state: &ServerState) -> Result<(BTreeMap<String, String>, Vec<String>), HttpError> {
    let repositories = repositories::known(state, DEFAULT_PROJECT_ID).await?;
    let roots = state.config.ai.repository_roots.clone();
    let watched = tokio::task::spawn_blocking(move || {
        let (mut fingerprints, mut errors) = (BTreeMap::new(), Vec::new());
        for (id, local) in repositories::locals(&repositories, &roots) {
            match local {
                Some(local) => {
                    fingerprints.insert(id, local.fingerprint());
                }
                None => errors.push(format!("{id}: localPath is not readable")),
            }
        }
        errors.sort();
        (fingerprints, errors)
    });
    watched.await.map_err(HttpError::internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configuration_takes_defaults_for_what_is_missing_or_wrong() {
        let defaults = json!({
            "enabled": false, "mode": "webhook", "pollIntervalMinutes": 5, "mainBranch": "main",
            "watchLocalSources": true, "watchIntervalMinutes": 1
        });
        assert_eq!(Config::parse(&json!({})).to_json(), defaults);
        let wrong = json!({"enabled": "yes", "mode": "often", "pollIntervalMinutes": "2"});
        assert_eq!(Config::parse(&wrong).to_json(), defaults);
        let config = json!({
            "enabled": true, "mode": "both", "pollIntervalMinutes": 0.2, "mainBranch": "dev",
            "watchLocalSources": false, "watchIntervalMinutes": 1e9
        });
        let parsed = Config::parse(&config);
        assert_eq!((parsed.poll_minutes, parsed.watch_minutes), (1, 10_080));
        assert_eq!(Config::parse(&parsed.to_json()), parsed);
        assert!(parsed.polls() && !parsed.watches());
    }
}
