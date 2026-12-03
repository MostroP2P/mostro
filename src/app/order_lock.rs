//! Per-order async locks.
//!
//! The main event loop handles user messages one at a time, but the
//! scheduler jobs run in their own tasks and share only the database with
//! it. When a handler and a job both move the same order out of the same
//! state, each across LND or Nostr round trips, a database compare-and-swap
//! alone cannot keep them apart: the job may already have acted at LND
//! (e.g. canceled the escrow) before its write finds out it lost.
//!
//! [`OrderLocks`] serializes such pairs. Both sides take the lock for the
//! order's id before reading the state they act on and hold it until their
//! write is committed. Locks are created on demand and dropped once nobody
//! holds or waits for them, so the map only holds orders in contention.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use uuid::Uuid;

type LockMap = HashMap<Uuid, Arc<AsyncMutex<()>>>;

/// Keyed async mutex over order ids. Cloning shares the same locks.
#[derive(Clone, Default)]
pub struct OrderLocks {
    inner: Arc<Mutex<LockMap>>,
}

/// Held lock on one order; released on drop.
pub struct OrderLockGuard {
    id: Uuid,
    guard: Option<OwnedMutexGuard<()>>,
    map: Arc<Mutex<LockMap>>,
}

impl OrderLocks {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wait for, then take, the lock on `order_id`.
    pub async fn lock(&self, order_id: Uuid) -> OrderLockGuard {
        let mutex = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            map.entry(order_id).or_default().clone()
        };
        let guard = mutex.lock_owned().await;
        OrderLockGuard {
            id: order_id,
            guard: Some(guard),
            map: self.inner.clone(),
        }
    }

    /// How many tasks hold or wait for the lock on `order_id`.
    #[cfg(test)]
    pub(crate) fn contenders(&self, order_id: Uuid) -> usize {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // The map holds one reference; every holder or waiter holds another.
        map.get(&order_id)
            .map_or(0, |m| Arc::strong_count(m).saturating_sub(1))
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl Drop for OrderLockGuard {
    fn drop(&mut self) {
        // Release first, so the count below no longer includes this holder.
        self.guard.take();
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        // Waiters clone the entry under this same map lock before awaiting,
        // so a count of one (the map's own) means nobody is left.
        if map.get(&self.id).is_some_and(|m| Arc::strong_count(m) == 1) {
            map.remove(&self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn same_order_is_serialized() {
        let locks = OrderLocks::new();
        let id = Uuid::new_v4();
        let held = locks.lock(id).await;

        let waiter = {
            let locks = locks.clone();
            tokio::spawn(async move {
                let _g = locks.lock(id).await;
            })
        };
        while locks.contenders(id) < 2 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "second taker must wait");

        drop(held);
        waiter.await.unwrap();
    }

    #[tokio::test]
    async fn different_orders_do_not_block_each_other() {
        let locks = OrderLocks::new();
        let _a = locks.lock(Uuid::new_v4()).await;
        let b = tokio::time::timeout(Duration::from_secs(1), locks.lock(Uuid::new_v4())).await;
        assert!(b.is_ok());
    }

    #[tokio::test]
    async fn released_locks_are_removed() {
        let locks = OrderLocks::new();
        let id = Uuid::new_v4();
        let first = locks.lock(id).await;
        let waiter = {
            let locks = locks.clone();
            tokio::spawn(async move {
                let _g = locks.lock(id).await;
            })
        };
        while locks.contenders(id) < 2 {
            tokio::task::yield_now().await;
        }
        drop(first);
        // The waiter still needs the entry.
        waiter.await.unwrap();
        assert_eq!(locks.tracked(), 0);
        assert_eq!(locks.contenders(id), 0);
    }
}
