//! Coalesces Response cache hit times on the writer. A read may finish
//! on a blocking thread after its caller has stopped waiting. The read's
//! result therefore owns the pending flush until the writer takes it.

use std::sync::Arc;

use rusqlite::Connection;

use super::{ResponseCache, Use, index_time};
use crate::sqlite_store;
use crate::sync::{Mutex, StateOwner};

const USED: &str = "UPDATE entries SET used_at = ?1 WHERE partition = ?2 AND person = ?3 AND country = ?4 AND language = ?5 AND device = ?6 AND method = ?7 AND url = ?8 AND vary_key = ?9 AND replay_key = ?10 AND used_at < ?1";

#[derive(Debug, Default)]
struct Pending {
    hits: Vec<Use>,
    scheduled: bool,
}

#[derive(Debug)]
pub(super) struct Uses(Arc<Mutex<Pending>>);

impl Uses {
    pub(super) fn new(owner: StateOwner) -> Self {
        Self(Arc::new(Mutex::owned(Pending::default(), owner)))
    }

    pub(super) fn record(&self, hit: Use) -> Option<Flush> {
        let mut pending = self.0.lock();
        pending.hits.push(hit);
        if pending.scheduled {
            return None;
        }
        pending.scheduled = true;
        Some(Flush {
            queue: Arc::clone(&self.0),
            armed: true,
        })
    }

    /// Stores and clears drain the hits before eviction or deletion. A
    /// scheduled flush still owns the next batch until it runs or drops.
    pub(super) fn flush(&self, connection: &Connection) -> rusqlite::Result<()> {
        let hits = std::mem::take(&mut self.0.lock().hits);
        write(connection, hits)
    }
}

pub(super) struct Flush {
    queue: Arc<Mutex<Pending>>,
    armed: bool,
}

impl Flush {
    pub(super) fn submit(self, cache: &ResponseCache) {
        let receiver = cache.clone();
        let _ = cache.store.try_write(
            move |file, connection| {
                sqlite_store::immediate(connection, |connection| write(connection, self.take()))
                    .map_err(|error| file.failed(&error))
            },
            move |flushed| {
                receiver.settled(flushed);
            },
        );
    }

    fn take(mut self) -> Vec<Use> {
        let mut pending = self.queue.lock();
        self.armed = false;
        std::mem::take(&mut *pending).hits
    }
}

impl Drop for Flush {
    fn drop(&mut self) {
        if self.armed
            && let Some(mut pending) = self.queue.lock_if_live()
        {
            pending.scheduled = false;
        }
    }
}

fn write(connection: &Connection, uses: Vec<Use>) -> rusqlite::Result<()> {
    let mut statement = connection.prepare_cached(USED)?;
    for used in uses {
        statement.execute(rusqlite::params![
            index_time(used.at),
            used.kept_in,
            used.partition.person,
            used.partition.country,
            used.partition.language,
            used.partition.device,
            used.method,
            used.url,
            used.vary_key,
            used.replay_key,
        ])?;
    }
    Ok(())
}
