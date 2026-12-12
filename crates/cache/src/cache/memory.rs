use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use hashbrown::HashTable;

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
    values: Table,
    locks: Table,
}

#[derive(Debug, Default)]
struct Table {
    rows: HashTable<Row>,
    hasher: RandomState,
    remaining: usize,
}

// Keep the hash for resizes. On 64-bit targets, dropping String's spare capacity
// field pays for the cached hash. Always compare the full key on lookup.
#[derive(Debug)]
struct Row {
    hash: u64,
    key: Box<str>,
    entry: Entry,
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

impl Table {
    fn live(&mut self, key: &str, now: SystemTime) -> Option<&mut Entry> {
        let hash = self.hasher.hash_one(key);
        let slot = self.rows.find_entry(hash, |row| row.key.as_ref() == key).ok()?;
        if !slot.get().entry.is_live(now) {
            slot.remove();
            return None;
        }
        Some(&mut slot.into_mut().entry)
    }

    fn remove(&mut self, key: &str) -> Option<Entry> {
        let hash = self.hasher.hash_one(key);
        let slot = self.rows.find_entry(hash, |row| row.key.as_ref() == key).ok()?;
        Some(slot.remove().0.entry)
    }

    #[inline(never)]
    fn insert(&mut self, key: impl AsRef<str> + Into<Box<str>>, entry: Entry) {
        let hash = self.hasher.hash_one(key.as_ref());
        // HashTable::entry reserves a slot even on a hit. Overwrites must not grow a full table.
        if let Some(row) = self.rows.find_mut(hash, |row| row.key.as_ref() == key.as_ref()) {
            row.entry = entry;
            return;
        }
        self.rows.insert_unique(
            hash,
            Row {
                hash,
                key: key.into(),
                entry,
            },
            |row| row.hash,
        );
    }

    fn tick(&mut self, now: SystemTime) {
        // Shorten the batch after removals, but never extend it as new keys arrive.
        self.remaining = self.remaining.min(self.rows.len().max(64));
        if self.remaining <= 1 {
            self.sweep(now);
        } else {
            self.remaining -= 1;
        }
    }

    fn sweep(&mut self, now: SystemTime) {
        self.rows.retain(|row| row.entry.is_live(now));
        // retain scans capacity. Leave room for regrowth without scanning a past peak.
        self.remaining = self.rows.len().max(64);
        self.rows.shrink_to(self.remaining.saturating_mul(2), |row| row.hash);
    }
}

impl Entries {
    fn insert(&mut self, key: impl AsRef<str> + Into<Box<str>>, value: String, ttl: Duration, now: SystemTime) {
        self.values.insert(key, Entry::new(value, ttl, now));
        self.values.tick(now);
        if self.locks.rows.capacity() > 0 {
            self.locks.tick(now);
        }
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
            .values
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
        let Some(entry) = entries.values.live(key, now) else {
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
        if let Some(entry) = entries.values.live(key, now) {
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
        if entries.values.live(key, now).map(|entry| entry.value.as_str()) != current {
            return Ok(false);
        }

        entries.insert(key, new, ttl, now);

        Ok(true)
    }

    async fn touch(&self, key: &str, ttl: Duration) -> Result<bool> {
        let mut entries = self.entries();
        let now = crate::clock::system_now();
        let Some(entry) = entries.values.live(key, now) else {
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
            .map(|key| entries.values.live(key, now).map(|entry| entry.value.clone()))
            .collect())
    }

    async fn put_many(&self, values: Vec<(String, String)>, ttl: Duration) -> Result<()> {
        let mut entries = self.entries();
        let now = crate::clock::system_now();
        for (key, value) in values {
            entries.insert(key, value, ttl, now);
        }

        Ok(())
    }

    async fn prune(&self) -> Result<bool> {
        let mut entries = self.entries();
        let now = crate::clock::system_now();
        entries.values.sweep(now);
        entries.locks.sweep(now);

        Ok(true)
    }

    async fn acquire_lock(&self, name: &str, owner: &str, ttl: Duration) -> Result<bool> {
        let mut entries = self.entries();
        let now = crate::clock::system_now();
        if entries.locks.live(name, now).is_some() {
            return Ok(false);
        }

        // Sweep before starting the lease so maintenance cannot consume its TTL.
        entries.locks.tick(now);
        entries
            .locks
            .insert(name, Entry::new(owner.to_owned(), ttl, crate::clock::system_now()));

        Ok(true)
    }

    async fn release_lock(&self, name: &str, owner: &str) -> Result<bool> {
        let mut entries = self.entries();
        let now = crate::clock::system_now();
        if entries.locks.live(name, now).is_none_or(|lock| lock.value != owner) {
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
        let Some(lock) = entries.locks.live(name, now).filter(|lock| lock.value == owner) else {
            return Ok(false);
        };

        lock.expires_at = now.checked_add(ttl);

        Ok(true)
    }

    async fn lock_owner(&self, name: &str) -> Result<Option<String>> {
        Ok(self
            .entries()
            .locks
            .live(name, crate::clock::system_now())
            .map(|lock| lock.value.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    #[test]
    fn overwriting_a_full_table_does_not_grow_it() {
        let mut table = Table::default();
        let now = SystemTime::UNIX_EPOCH;
        table.insert("first", Entry::new("old".into(), MINUTE, now));
        let capacity = table.rows.capacity();
        for index in 1..capacity {
            table.insert(index.to_string(), Entry::new("other".into(), MINUTE, now));
        }
        table.insert("first", Entry::new("new".into(), MINUTE, now));
        assert_eq!(table.rows.capacity(), capacity);
        assert_eq!(table.live("first", now).unwrap().value, "new");
    }

    #[tokio::test]
    async fn owned_and_borrowed_keys_survive_growth_and_compaction() {
        let store = MemoryStore::default();
        let keys: Vec<_> = (0..1000).map(|i| format!("artículo:{i}")).collect();
        store
            .put_many(keys.iter().map(|key| (key.clone(), key.clone())).collect(), MINUTE)
            .await
            .unwrap();
        assert_eq!(
            store.many(&keys).await.unwrap(),
            keys.iter().cloned().map(Some).collect::<Vec<_>>()
        );
        store.put(&keys[0], "updated".into(), MINUTE).await.unwrap();
        for key in &keys[1..] {
            assert!(store.forget(key).await.unwrap());
        }
        store.prune().await.unwrap();
        assert_eq!(store.get(&keys[0]).await.unwrap().as_deref(), Some("updated"));
        assert_eq!(store.entries().values.rows.len(), 1);
    }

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
        assert!(store.entries().values.rows.len() <= 64);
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
        let remaining = store.entries().values.remaining;
        assert!(store.acquire_lock("held", "owner", MINUTE).await.unwrap());
        for key in 0..1024 {
            assert!(
                store
                    .acquire_lock(&key.to_string(), "owner", Duration::ZERO)
                    .await
                    .unwrap()
            );
        }

        assert_eq!(store.entries().values.remaining, remaining);
        assert!(store.entries().locks.rows.len() <= 64);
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
        let capacity = store.entries().values.rows.capacity();
        for key in 0..1024 {
            store.touch(&key.to_string(), Duration::ZERO).await.unwrap();
        }

        store.prune().await.unwrap();
        assert!(store.entries().values.rows.capacity() < capacity / 2);
        assert_eq!(store.get("live").await.unwrap().as_deref(), Some("1"));

        store.flush().await.unwrap();
        assert_eq!(store.entries().values.rows.capacity(), 0);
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

        assert!(store.entries().values.rows.len() < 80, "expired values were swept");
        assert_eq!(store.get("79").await.unwrap().as_deref(), Some("1"));
    }

    #[tokio::test]
    async fn ttls_too_long_to_represent_never_expire() {
        let store = MemoryStore::default();
        store.put("long", "1".into(), Duration::MAX).await.unwrap();

        assert_eq!(store.get("long").await.unwrap().as_deref(), Some("1"));
    }
}
