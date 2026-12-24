//! A stale-while-revalidate, in-process copy of the whole MPD library, used
//! for local search.
//!
//! The store keeps a single `Arc<LibraryIndex>` snapshot: a precomputed search
//! index (see [`crate::search::LibraryIndex`]). Reads are cheap `Arc` clones;
//! the expensive part (a full library dump over the wire) happens at most once
//! per TTL window and is single-flighted. After the very first load, an
//! expired snapshot is served *immediately* and refreshed in the background,
//! so a search request is never blocked on the MPD round-trip.

use std::sync::Arc;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use mpd_client::MpdClient;

use crate::search::LibraryIndex;

#[derive(Clone)]
struct Entry {
    index: Arc<LibraryIndex>,
    loaded_at: Instant,
}

/// Bound on the very first load. The command timeout (60s default) is the
/// hard ceiling; this is slightly lower so the API answers with a clear error
/// instead of hanging on it.
const FIRST_LOAD_TIMEOUT: Duration = Duration::from_secs(45);

/// In-process library cache.
///
/// Memory note: a background refresh briefly holds two snapshots — the stale
/// one still referenced by in-flight searches and the new one being built —
/// before the swap. At roughly 100 bytes per track this stays irrelevant well
/// past a million tracks; it is the first thing to revisit if the design ever
/// needs to scale beyond a personal library.
pub struct LibraryStore {
    ttl: Duration,
    /// Never held across an `.await`: the snapshot is swapped in only after the
    /// network round-trip completes.
    data: RwLock<Option<Entry>>,
    /// Single-flight guard so only one task performs the dump at a time.
    loading: tokio::sync::Mutex<()>,
}

impl LibraryStore {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            data: RwLock::new(None),
            loading: tokio::sync::Mutex::new(()),
        }
    }

    /// Return the library snapshot. A fresh snapshot is served from memory; a
    /// stale one is served *and* refreshed in the background; the first load
    /// (no stale data to serve) waits for the dump, bounded by
    /// [`FIRST_LOAD_TIMEOUT`] so a wedged server surfaces an error quickly
    /// instead of hanging the request on the command timeout.
    pub async fn get(self: &Arc<Self>, client: &MpdClient) -> anyhow::Result<Arc<LibraryIndex>> {
        if let Some(entry) = self.current() {
            if entry.loaded_at.elapsed() < self.ttl {
                return Ok(entry.index);
            }
            self.refresh_in_background(client);
            return Ok(entry.index);
        }
        // First load: no stale data, so wait for the dump (single-flighted).
        let _guard = self.loading.lock().await;
        if let Some(entry) = self.current() {
            // Populated (and its own refresh, if any, kicked off) while we
            // waited for the guard.
            return Ok(entry.index);
        }
        let songs = tokio::time::timeout(FIRST_LOAD_TIMEOUT, client.library())
            .await
            .map_err(|_| anyhow::anyhow!("library load timed out after {FIRST_LOAD_TIMEOUT:?}"))??;
        let index = Arc::new(LibraryIndex::build(songs));
        self.store(index.clone());
        Ok(index)
    }

    /// Drop the cached snapshot (called when the MPD database changes).
    pub fn invalidate(&self) {
        // A poisoned lock (a thread that panicked while holding it) still
        // yields the data; ignoring the poison keeps a background refresh
        // from panicking a request handler over a past panic.
        let mut data = self.data.write().unwrap_or_else(|e| e.into_inner());
        *data = None;
    }

    /// Re-dump the library in the background, single-flighted. Failures keep
    /// the stale snapshot (logging the error) so search stays available.
    fn refresh_in_background(self: &Arc<Self>, client: &MpdClient) {
        let this = self.clone();
        let client = client.clone();
        tokio::spawn(async move {
            let _guard = this.loading.lock().await;
            if let Some(entry) = this.current() {
                if entry.loaded_at.elapsed() < this.ttl {
                    return; // Refreshed while we waited for the guard.
                }
            }
            match client.library().await {
                Ok(songs) => this.store(Arc::new(LibraryIndex::build(songs))),
                Err(error) => {
                    tracing::warn!(%error, "library refresh failed; keeping stale snapshot")
                }
            }
        });
    }

    fn current(&self) -> Option<Entry> {
        self.data.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn store(&self, index: Arc<LibraryIndex>) {
        *self.data.write().unwrap_or_else(|e| e.into_inner()) = Some(Entry {
            index,
            loaded_at: Instant::now(),
        });
    }
}

#[cfg(test)]
use mpd_client::Song;

#[cfg(test)]
impl LibraryStore {
    /// Seed the snapshot directly (tests only; bypasses the network).
    fn prime(&self, songs: Vec<Song>) {
        self.store(Arc::new(LibraryIndex::build(songs)));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn song(file: &str) -> Song {
        Song {
            file: file.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn snapshot_is_present_and_fresh_when_not_expired() {
        let store = LibraryStore::new(Duration::from_secs(60));
        store.prime(vec![song("a.flac"), song("b.flac")]);
        let entry = store.current().expect("snapshot present");
        assert_eq!(entry.index.len(), 2);
        assert!(entry.loaded_at.elapsed() < store.ttl);
        // A second read sees the same underlying data.
        assert_eq!(store.current().unwrap().index.len(), 2);
    }

    #[test]
    fn snapshot_is_stale_after_the_ttl() {
        let store = LibraryStore::new(Duration::from_millis(1));
        store.prime(vec![song("a.flac")]);
        std::thread::sleep(Duration::from_millis(5));
        let entry = store.current().expect("snapshot still present");
        assert!(entry.loaded_at.elapsed() >= store.ttl);
    }

    #[test]
    fn invalidate_drops_snapshot() {
        let store = LibraryStore::new(Duration::from_secs(60));
        store.prime(vec![song("a.flac")]);
        assert!(store.current().is_some());
        store.invalidate();
        assert!(store.current().is_none());
    }
}
