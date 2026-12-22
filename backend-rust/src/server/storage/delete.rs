//! Deletion of objects that no row needs. It runs in a task of its own, so a
//! client that goes away does not stop it.

use super::{
    ObjectLocation, installation_is_off, load,
    s3::{S3, S3Error},
};
use crate::server::state::ServerState;
use std::{collections::BTreeMap, fmt, mem};
use tokio::{runtime::Handle, sync::OnceCell, task::JoinSet};

/// How many deletions run at the same time.
pub(super) const PARALLEL: usize = 8;

/// Deletes objects in the background. The log names each object that stays, as
/// nothing else knows of it.
pub fn discard(state: &ServerState, locations: Vec<ObjectLocation>) {
    if locations.is_empty() {
        return;
    }
    match Handle::try_current() {
        Ok(runtime) => {
            let state = state.clone();
            runtime.spawn(async move { delete_all(&state, locations).await });
        }
        // The server has stopped.
        Err(error) => report(&locations, error),
    }
}

/// Objects that no row names yet. They are deleted when this is dropped.
pub(super) struct Unclaimed {
    state: ServerState,
    locations: Vec<ObjectLocation>,
}

impl Unclaimed {
    pub fn new(state: &ServerState, locations: Vec<ObjectLocation>) -> Self {
        let state = state.clone();
        Self { state, locations }
    }

    pub fn add(&mut self, locations: Vec<ObjectLocation>) {
        self.locations.extend(locations);
    }

    /// Takes the objects out, so they stay.
    pub fn keep(&mut self) -> Vec<ObjectLocation> {
        mem::take(&mut self.locations)
    }
}

impl Drop for Unclaimed {
    fn drop(&mut self) {
        let locations = self.keep();
        discard(&self.state, locations);
    }
}

pub(super) async fn delete_all(state: &ServerState, locations: Vec<ObjectLocation>) {
    let mut groups: BTreeMap<Option<String>, Vec<ObjectLocation>> = BTreeMap::new();
    for location in locations {
        let id = location.connection().map(str::to_owned);
        groups.entry(id).or_default().push(location);
    }
    let settings = OnceCell::new();
    for (id, locations) in groups {
        let storage = &state.storage;
        let client = match id {
            None => storage.installation.clone().ok_or_else(installation_is_off),
            Some(id) => match settings.get_or_init(|| load(state)).await {
                Ok(connections) => connections
                    .find(&id)
                    .and_then(|stored| storage.client(stored)),
                Err(error) => Err(error.clone()),
            },
        };
        match client {
            Ok(client) => delete_group(state, client, locations).await,
            Err(error) => report(&locations, error),
        }
    }
}

/// Deletes objects of one storage, and gives up when it is offline.
async fn delete_group(state: &ServerState, client: S3, locations: Vec<ObjectLocation>) {
    let mut running = JoinSet::new();
    let mut waiting = locations.into_iter();
    let mut offline = false;
    loop {
        while running.len() < PARALLEL
            && !offline
            && let Some(location) = waiting.next()
        {
            let (state, client) = (state.clone(), client.clone());
            running.spawn(async move {
                let _permit = state.storage.deletions.acquire().await;
                let result = client.delete(&location.bucket, &location.key).await;
                (location, result)
            });
        }
        let Some(finished) = running.join_next().await else {
            break;
        };
        if let Ok((location, Err(error))) = finished {
            offline |= error.is_outage();
            report(&[location], error);
        }
    }
    report(waiting.as_slice(), S3Error::Unreachable("given up".into()));
}

fn report(locations: &[ObjectLocation], reason: impl fmt::Display) {
    for location in locations {
        eprintln!("An unused object stays in the object storage: {reason} ({location})");
    }
}
