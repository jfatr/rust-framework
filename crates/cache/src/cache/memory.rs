use std::hash::RandomState;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use hashbrown::HashMap;

use super::store::{Store, add_to_integer};
use crate::error::Result;

/// A store that keeps values in this process's memory. `MemoryStore` is the `memory` driver.
///
/// Each application has its own memory store, so tests never see each other's values, and other
/// processes never see this one's. Clones share the values. The store removes an expired value
/// when it reads it. Batches of writes and lock acquisitions sweep expired values and locks,
/// including keys that are never read again. Flushing the store leaves the locks alone.
#[derive(Debug, Clone, Default)]
pub struct MemoryStore {
    entries: Arc<Mutex<Entries>>,
}

#[derive(Debug, Default)]
struct Entries {
    values: HashMap<String, Entry, RandomState>,
    locks: HashMap<String, Entry, RandomState>,
    value_sweep: Sweep,
    lock_sweep: Sweep,
}

#[derive(Debug)]
struct Entry {
    value: String,
    expires_at: Option<SystemTime>,
}

impl Entry {
    fn new(value: String, ttl: Duration, now: SystemTime) -> Self {
        let expires_at = now.checked_add(ttl);

        Self { value, expires_at }
    }

    fn is_live(&self, now: SystemTime) -> bool {
        self.expires_at.is_none_or(|expires_at| expires_at > now)
    }
}

#[derive(Debug, Default)]
struct Sweep {
    remaining: usize,
}

impl Sweep {
    fn tick(&mut self, map: &mut HashMap<String, Entry, RandomState>, now: SystemTime) {
        // Shorten the batch after removals, but never extend it as new keys arrive.
        self.remaining = self.remaining.min(map.len().max(64));
        if self.remaining <= 1 {
            self.run(map, now);
        } else {
            self.remaining -= 1;
        }
    }

    fn run(&mut self, map: &mut HashMap<String, Entry, RandomState>, now: SystemTime) {
        map.retain(|_, entry| entry.is_live(now));
        // retain scans capacity. Leave room for regrowth without scanning a past peak.
        self.remaining = map.len().max(64);
        map.shrink_to(self.remaining.saturating_mul(2));
    }
}

impl Entries {
    fn live(&mut self, key: &str, now: SystemTime) -> Option<&mut Entry> {
        if self.values.get(key).is_some_and(|entry| !entry.is_live(now)) {
            self.values.remove(key);
        }

        self.values.get_mut(key)
    }

    fn insert(&mut self, key: &str, value: String, ttl: Duration, now: SystemTime) {
        self.values.entry_ref(key).insert(Entry::new(value, ttl, now));
        self.record_write(now);
    }

    fn record_write(&mut self, now: SystemTime) {
        self.value_sweep.tick(&mut self.values, now);
        self.lock_sweep.tick(&mut self.locks, now);
    }

    fn record_lock(&mut self, now: SystemTime) {
        self.lock_sweep.tick(&mut self.locks, now);
    }

    fn sweep(&mut self, now: SystemTime) {
        self.value_sweep.run(&mut self.values, now);
        self.lock_sweep.run(&mut self.locks, now);
    }

    fn held_lock(&mut self, name: &str, now: SystemTime) -> Option<&mut Entry> {
        if self.locks.get(name).is_some_and(|lock| !lock.is_live(now)) {
            self.locks.remove(name);
        }

        self.locks.get_mut(name)
    }
}

impl MemoryStore {
    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Store for MemoryStore {
    async fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .entries()
            .live(key, crate::clock::system_now())
            .map(|entry| entry.value.clone()))
    }

    async fn put(&self, key: &str, value: String, ttl: Duration) -> Result<()> {
        self.entries().insert(key, value, ttl, crate::clock::system_now());

        Ok(())
    }

    async fn add(&self, key: &str, value: String, ttl: Duration) -> Result<bool> {
        self.compare_and_swap(key, None, value, ttl).await
    }

    async fn increment(&self, key: &str, by: i64) -> Result<Option<i64>> {
        let mut entries = self.entries();
        let now = crate::clock::system_now();
        let Some(entry) = entries.live(key, now) else {
            return Ok(None);
        };

        let value = add_to_integer(key, &entry.value, by)?;
        entry.value = value.to_string();

        Ok(Some(value))
    }

    async fn forget(&self, key: &str) -> Result<bool> {
        let mut entries = self.entries();
        let now = crate::clock::system_now();

        Ok(entries.values.remove(key).is_some_and(|entry| entry.is_live(now)))
    }

    async fn flush(&self) -> Result<()> {
        let mut entries = self.entries();
        let values = std::mem::take(&mut entries.values);
        drop(entries);
        drop(values);

        Ok(())
    }

    async fn increment_or_add(&self, key: &str, by: i64, ttl: Duration) -> Result<i64> {
        let mut entries = self.entries();
        let now = crate::clock::system_now();
        if let Some(entry) = entries.live(key, now) {
            let value = add_to_integer(key, &entry.value, by)?;
            entry.value = value.to_string();
            return Ok(value);
        }

        entries.insert(key, by.to_string(), ttl, now);

        Ok(by)
    }

    async fn compare_and_swap(&self, key: &str, current: Option<&str>, new: String, ttl: Duration) -> Result<bool> {
        let mut entries = self.entries();
        let now = crate::clock::system_now();
        if entries.live(key, now).map(|entry| entry.value.as_str()) != current {
            return Ok(false);
        }

        entries.insert(key, new, ttl, now);

        Ok(true)
    }

    async fn touch(&self, key: &str, ttl: Duration) -> Result<bool> {
        let mut entries = self.entries();
        let now = crate::clock::system_now();
        let Some(entry) = entries.live(key, now) else {
            return Ok(false);
        };

        entry.expires_at = now.checked_add(ttl);

        Ok(true)
    }

    async fn many(&self, keys: &[String]) -> Result<Vec<Option<String>>> {
        let mut entries = self.entries();
        let now = crate::clock::system_now();

        Ok(keys
            .iter()
            .map(|key| entries.live(key, now).map(|entry| entry.value.clone()))
            .collect())
    }

    async fn put_many(&self, values: Vec<(String, String)>, ttl: Duration) -> Result<()> {
        let mut entries = self.entries();
        let now = crate::clock::system_now();
        for (key, value) in values {
            entries.values.insert(key, Entry::new(value, ttl, now));
            entries.record_write(now);
        }

        Ok(())
    }

    async fn prune(&self) -> Result<bool> {
        self.entries().sweep(crate::clock::system_now());

        Ok(true)
    }

    async fn acquire_lock(&self, name: &str, owner: &str, ttl: Duration) -> Result<bool> {
        let mut entries = self.entries();
        let now = crate::clock::system_now();
        if entries.held_lock(name, now).is_some() {
            return Ok(false);
        }

        // Sweep before starting the lease so maintenance cannot consume its TTL.
        entries.record_lock(now);
        entries.locks.insert(
            name.to_owned(),
            Entry::new(owner.to_owned(), ttl, crate::clock::system_now()),
        );

        Ok(true)
    }

    async fn release_lock(&self, name: &str, owner: &str) -> Result<bool> {
        let mut entries = self.entries();
        let now = crate::clock::system_now();
        if entries.held_lock(name, now).is_none_or(|lock| lock.value != owner) {
            return Ok(false);
        }

        entries.locks.remove(name);

        Ok(true)
    }

    async fn force_release_lock(&self, name: &str) -> Result<()> {
        self.entries().locks.remove(name);

        Ok(())
    }

    async fn refresh_lock(&self, name: &str, owner: &str, ttl: Duration) -> Result<bool> {
        let mut entries = self.entries();
        let now = crate::clock::system_now();
        let Some(lock) = entries.held_lock(name, now).filter(|lock| lock.value == owner) else {
            return Ok(false);
        };

        lock.expires_at = now.checked_add(ttl);

        Ok(true)
    }

    async fn lock_owner(&self, name: &str) -> Result<Option<String>> {
        Ok(self
            .entries()
            .held_lock(name, crate::clock::system_now())
            .map(|lock| lock.value.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn forgetting_a_peak_shortens_the_next_batch() {
        let store = MemoryStore::default();
        for key in 0..1024 {
            store.put(&key.to_string(), "1".into(), MINUTE).await.unwrap();
        }
        store.prune().await.unwrap();
        for key in 0..1024 {
            store.forget(&key.to_string()).await.unwrap();
        }
        for key in 0..128 {
            store.put(&key.to_string(), "1".into(), Duration::ZERO).await.unwrap();
        }
        assert!(store.entries().values.len() <= 64);
    }

    #[tokio::test]
    async fn overwriting_a_key_replaces_both_value_and_expiration() {
        let store = MemoryStore::default();
        store.put("key", "old".into(), MINUTE).await.unwrap();
        store.put("key", "new".into(), Duration::MAX).await.unwrap();
        assert_eq!(store.get("key").await.unwrap().as_deref(), Some("new"));
        store.put("key", "expired".into(), Duration::ZERO).await.unwrap();
        assert_eq!(store.get("key").await.unwrap(), None);
    }

    #[tokio::test]
    async fn lock_writes_sweep_expired_locks_without_value_writes() {
        let store = MemoryStore::default();
        store.put("live", "1".into(), MINUTE).await.unwrap();
        let remaining = store.entries().value_sweep.remaining;
        assert!(store.acquire_lock("held", "owner", MINUTE).await.unwrap());
        for key in 0..1024 {
            assert!(
                store
                    .acquire_lock(&key.to_string(), "owner", Duration::ZERO)
                    .await
                    .unwrap()
            );
        }

        assert_eq!(store.entries().value_sweep.remaining, remaining);
        assert!(store.entries().locks.len() <= 64);
        assert!(!store.acquire_lock("held", "other", MINUTE).await.unwrap());
    }

    #[tokio::test]
    async fn pruning_reclaims_sparse_storage_and_flushing_preserves_locks() {
        let store = MemoryStore::default();
        store.acquire_lock("held", "owner", MINUTE).await.unwrap();
        store.put("live", "1".into(), MINUTE).await.unwrap();
        for key in 0..1024 {
            store.put(&key.to_string(), "1".into(), MINUTE).await.unwrap();
        }
        let capacity = store.entries().values.capacity();
        for key in 0..1024 {
            store.touch(&key.to_string(), Duration::ZERO).await.unwrap();
        }

        store.prune().await.unwrap();
        assert!(store.entries().values.capacity() < capacity / 2);
        assert_eq!(store.get("live").await.unwrap().as_deref(), Some("1"));

        store.flush().await.unwrap();
        assert_eq!(store.entries().values.capacity(), 0);
        assert_eq!(store.lock_owner("held").await.unwrap().as_deref(), Some("owner"));
    }

    #[tokio::test]
    async fn writes_sweep_expired_values() {
        let store = MemoryStore::default();
        for key in 0..10 {
            store
                .put(&key.to_string(), "1".into(), Duration::from_nanos(1))
                .await
                .unwrap();
        }
        std::thread::sleep(Duration::from_millis(1));

        for key in 10..80 {
            store.put(&key.to_string(), "1".into(), MINUTE).await.unwrap();
        }

        assert!(store.entries().values.len() < 80, "expired values were swept");
        assert_eq!(store.get("79").await.unwrap().as_deref(), Some("1"));
    }

    #[tokio::test]
    async fn ttls_too_long_to_represent_never_expire() {
        let store = MemoryStore::default();
        store.put("long", "1".into(), Duration::MAX).await.unwrap();

        assert_eq!(store.get("long").await.unwrap().as_deref(), Some("1"));
    }
}
