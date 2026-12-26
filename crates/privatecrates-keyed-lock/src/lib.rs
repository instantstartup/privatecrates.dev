//! One async lock per key, for keys that come and go: the table holds a key exactly while at least one guard or
//! waiter for it is alive, so it has no size bound or idle time that could split one key's lock in two.

use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use tokio::sync::OwnedMutexGuard;

type KeyMutex = Arc<tokio::sync::Mutex<()>>;

/// Locks by key: [`lock`](Self::lock) waits for every earlier holder of the same key, while different keys go ahead
/// in parallel.
pub struct KeyedLocks<K> {
    table: Mutex<HashMap<K, KeyMutex>>,
}

impl<K> Default for KeyedLocks<K> {
    fn default() -> Self {
        Self {
            table: Mutex::new(HashMap::new()),
        }
    }
}

impl<K: Hash + Eq + Clone> KeyedLocks<K> {
    /// Waits until no one else holds `key`, and holds it until the guard drops.
    pub async fn lock(&self, key: K) -> KeyedGuard<'_, K> {
        let mutex = Arc::clone(self.table().entry(key.clone()).or_default());
        // Built before the await, so a cancelled waiter drops it too and leaves the table.
        let entry = Entry {
            locks: self,
            key,
            mutex,
        };
        let held = Arc::clone(&entry.mutex).lock_owned().await;
        KeyedGuard {
            _held: held,
            _entry: entry,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.table().len()
    }
}

impl<K> KeyedLocks<K> {
    /// Each critical section is one insert or one remove, so the map is whole even after a panic poisoned it.
    fn table(&self) -> MutexGuard<'_, HashMap<K, KeyMutex>> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Holds a key of [`KeyedLocks`] until dropped.
pub struct KeyedGuard<'a, K: Hash + Eq> {
    // Declared first so it drops first: its clone of the key's mutex is gone before `_entry` counts the clones.
    _held: OwnedMutexGuard<()>,
    _entry: Entry<'a, K>,
}

/// One holder's or waiter's claim on a key's table entry.
struct Entry<'a, K: Hash + Eq> {
    locks: &'a KeyedLocks<K>,
    key: K,
    mutex: KeyMutex,
}

impl<K: Hash + Eq> Drop for Entry<'_, K> {
    fn drop(&mut self) {
        let mut table = self.locks.table();
        // Entries are made and dropped under the table's mutex, and any other clone of the key's mutex belongs to a
        // live entry, so two (the table's and this one) means no one else holds or awaits the key.
        if Arc::strong_count(&self.mutex) == 2 {
            table.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::task::{JoinHandle, yield_now};

    use super::KeyedLocks;

    type Locks = Arc<KeyedLocks<&'static str>>;

    /// A task that locks `key` and holds it until aborted.
    fn spawn_holder(locks: &Locks, key: &'static str) -> JoinHandle<()> {
        let locks = Arc::clone(locks);
        tokio::spawn(async move {
            let _held = locks.lock(key).await;
            std::future::pending::<()>().await;
        })
    }

    #[tokio::test]
    async fn one_key_serialises() {
        let locks = Locks::default();
        let held = locks.lock("a").await;
        let task = {
            let locks = Arc::clone(&locks);
            tokio::spawn(async move { drop(locks.lock("a").await) })
        };
        yield_now().await;
        assert!(!task.is_finished());
        drop(held);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn different_keys_run_in_parallel() {
        let locks = Locks::default();
        let _a = locks.lock("a").await;
        let task = {
            let locks = Arc::clone(&locks);
            tokio::spawn(async move { drop(locks.lock("b").await) })
        };
        yield_now().await;
        assert!(task.is_finished());
    }

    #[tokio::test]
    async fn table_holds_a_key_only_while_held_or_awaited() {
        let locks = Locks::default();
        let held = locks.lock("a").await;
        assert_eq!(locks.len(), 1);
        let waiter = spawn_holder(&locks, "a");
        yield_now().await;
        assert_eq!(locks.len(), 1);
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        assert_eq!(locks.len(), 1);
        drop(held);
        assert_eq!(locks.len(), 0);

        let held = locks.lock("a").await;
        let waiter = spawn_holder(&locks, "a");
        yield_now().await;
        drop(held);
        yield_now().await;
        assert_eq!(locks.len(), 1);
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        assert_eq!(locks.len(), 0);

        let locks = KeyedLocks::default();
        for key in 0..1_000 {
            drop(locks.lock(key).await);
        }
        assert_eq!(locks.len(), 0);
    }

    #[tokio::test]
    async fn many_held_keys_still_serialise() {
        let locks = Arc::new(KeyedLocks::default());
        let mut others = Vec::with_capacity(200_000);
        for n in 0..200_000_u64 {
            others.push(locks.lock((n, "other".to_owned())).await);
        }
        let held = locks.lock((7, "a_b".to_owned())).await;
        let task = {
            let locks = Arc::clone(&locks);
            tokio::spawn(async move { drop(locks.lock((7, "a_b".to_owned())).await) })
        };
        yield_now().await;
        assert!(!task.is_finished());
        drop(held);
        task.await.unwrap();
    }
}
