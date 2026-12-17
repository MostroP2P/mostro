//! Application context for dependency injection.
//!
//! `AppContext` holds all shared dependencies needed by handler functions,
//! replacing direct access to global state (`get_db_pool()`, `get_nostr_client()`,
//! `Settings::get_mostro()`, etc.).
//!
//! This enables unit testing with mock implementations — see `TestContextBuilder`.

use crate::app::health::lnd_sync::LndSyncState;
use crate::app::health::stats::HealthStats;
use crate::app::maintenance::MaintenanceState;
use crate::cashu::mints::CashuMints;
use crate::config::settings::Settings;
use mostro_core::prelude::Message;
use nostr_sdk::prelude::{Client, Keys, PublicKey};
use sqlx::{Pool, Sqlite};
use std::sync::Arc;
use tokio::sync::RwLock;

pub use order_lock::{OrderLockGuard, OrderLocks};

/// Shared application context passed to all handler functions.
///
/// Instead of reaching for globals, handlers receive `&AppContext` which
/// holds references to the database pool, Nostr client, and configuration.
///
/// # Example
///
/// ```rust,ignore
/// // DI entry point — extracts pool from ctx internally
/// cancel_action_with_ctx(&ctx, msg, event, my_keys, &mut ln_client).await?;
///
/// // Or access dependencies directly:
/// let pool = ctx.pool();
/// let settings = ctx.settings();
/// ```
/// Shared queue type used for outbound order messages.
pub type OrderMsgQueue = Arc<RwLock<Vec<(Message, PublicKey)>>>;

#[derive(Clone)]
pub struct AppContext {
    pool: Arc<Pool<Sqlite>>,
    nostr_client: Client,
    settings: Arc<Settings>,
    order_msg_queue: OrderMsgQueue,
    keys: Keys,
    /// Cashu mint clients, one per mint (docs/cashu/, issue #1046). `Some`
    /// only in Cashu mode, where `main.rs` connects the configured mints at
    /// boot and attaches the registry here; `None` in the default Lightning
    /// mode. Track A's lock handler reads it through
    /// [`AppContext::cashu_mints`].
    cashu_mints: Option<Arc<CashuMints>>,
    /// Maintenance (drain) mode flag. Defaults to a disabled, unpersisted
    /// flag; `main.rs` attaches the one loaded from `daemon_state` with
    /// [`AppContext::with_maintenance`].
    maintenance: MaintenanceState,
    /// Whether the Lightning node is synced to chain and reachable, fed by
    /// `job_lnd_sync_monitor`. Defaults to a state that knows nothing and
    /// defers nothing (tests, Cashu mode).
    lnd_sync: LndSyncState,
    /// Buyer payout outcomes over the last hour, for the health event.
    health_stats: HealthStats,
    /// Per-order locks shared by the handlers and the scheduler jobs, so a
    /// handler and a job cannot move the same order out of the same state
    /// at once. Clones of this context share them.
    order_locks: OrderLocks,
}

impl AppContext {
    /// Create a new application context.
    ///
    /// The Cashu mints default to `None` (Lightning mode). Cashu-mode boot
    /// attaches them with [`AppContext::with_cashu_mints`].
    pub fn new(
        pool: Arc<Pool<Sqlite>>,
        nostr_client: Client,
        settings: Arc<Settings>,
        order_msg_queue: OrderMsgQueue,
        keys: Keys,
    ) -> Self {
        Self {
            pool,
            nostr_client,
            settings,
            order_msg_queue,
            keys,
            cashu_mints: None,
            maintenance: MaintenanceState::new(),
            lnd_sync: LndSyncState::new(),
            health_stats: HealthStats::new(),
            order_locks: OrderLocks::new(),
        }
    }

    /// Attach the maintenance flag loaded from the database. The same clone
    /// must be handed to the admin RPC so both sides observe one flag.
    pub fn with_maintenance(mut self, maintenance: MaintenanceState) -> Self {
        self.maintenance = maintenance;
        self
    }

    /// Maintenance (drain) mode flag.
    pub fn maintenance(&self) -> &MaintenanceState {
        &self.maintenance
    }

    /// Attach a shared LND sync state (the one the monitor job feeds).
    pub fn with_lnd_sync(mut self, lnd_sync: LndSyncState) -> Self {
        self.lnd_sync = lnd_sync;
        self
    }

    /// Use `order_locks` instead of a fresh set. Every context that acts on
    /// orders (the event loop, the scheduler, the admin gRPC service) must
    /// share one set, or a lock taken in one is invisible to the others.
    pub fn with_order_locks(mut self, order_locks: OrderLocks) -> Self {
        self.order_locks = order_locks;
        self
    }

    /// Whether the Lightning node is synced to chain and reachable.
    pub fn lnd_sync(&self) -> &LndSyncState {
        &self.lnd_sync
    }

    /// Buyer payout outcomes, recorded where payouts finish.
    pub fn health_stats(&self) -> &HealthStats {
        &self.health_stats
    }

    /// Attach the Cashu mint clients (Cashu mode). Returns a new context; the
    /// Lightning path never calls this, so `cashu_mints()` stays `None` there.
    pub fn with_cashu_mints(mut self, cashu_mints: Arc<CashuMints>) -> Self {
        self.cashu_mints = Some(cashu_mints);
        self
    }

    /// Per-order locks (see [`OrderLocks`]).
    pub fn order_locks(&self) -> &OrderLocks {
        &self.order_locks
    }

    /// Database connection pool.
    pub fn pool(&self) -> &Pool<Sqlite> {
        &self.pool
    }

    /// Cloned database connection pool (`Arc`) for `'static` tasks/spawns.
    pub fn pool_arc(&self) -> Arc<Pool<Sqlite>> {
        self.pool.clone()
    }

    /// Nostr client for publishing events.
    pub fn nostr_client(&self) -> &Client {
        &self.nostr_client
    }

    /// Full application settings.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Shared queue for outbound order messages.
    pub fn order_msg_queue(&self) -> &OrderMsgQueue {
        &self.order_msg_queue
    }

    /// Mostro's Nostr signing keys.
    ///
    /// Parsed once at startup from `settings.nostr.nsec_privkey`.
    /// Use this instead of `get_keys()` to avoid re-parsing on every call.
    pub fn keys(&self) -> &Keys {
        &self.keys
    }

    /// The Cashu mint clients, if this node runs in Cashu mode.
    ///
    /// `Some` only when `[cashu] enabled = true`; `None` in Lightning mode.
    /// Track A's `add_cashu_escrow` handler takes the client for the order's
    /// mint from it to validate the seller's escrow token.
    pub fn cashu_mints(&self) -> Option<&Arc<CashuMints>> {
        self.cashu_mints.as_ref()
    }
}

#[cfg(test)]
pub mod test_utils {
    use super::*;
    use crate::config::secret::take_nsec_for_init;
    use crate::config::types::{
        DatabaseSettings, ExpirationSettings, LightningSettings, MostroSettings, NostrSettings,
        RpcSettings,
    };
    use secrecy::SecretString;

    thread_local! {
        static LOGGED: std::cell::RefCell<Option<Vec<u8>>> = const { std::cell::RefCell::new(None) };
        static ON_LOG: std::cell::RefCell<Option<LogHook>> = const { std::cell::RefCell::new(None) };
    }

    type LogHook = (String, Box<dyn FnOnce()>);

    /// Installs, once, the global subscriber behind [`logged_on_this_thread`]
    /// and [`on_log_line`]. A subscriber scoped to the test with
    /// `set_default` would miss lines: while it is the only one registered,
    /// a test on another thread that reaches the same log line first caches
    /// it as disabled. A global one is the subscriber every thread sees; it
    /// keeps only the lines of a thread that is capturing.
    fn install_thread_logger() {
        struct ThreadWriter;
        impl std::io::Write for ThreadWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                LOGGED.with(|logged| {
                    if let Some(logged) = logged.borrow_mut().as_mut() {
                        logged.extend_from_slice(buf);
                    }
                });
                let hook = ON_LOG.with(|hook| {
                    let mut hook = hook.borrow_mut();
                    let hit = matches!(hook.as_ref(), Some((needle, _))
                        if buf.windows(needle.len()).any(|line| line == needle.as_bytes()));
                    if hit {
                        hook.take().map(|(_, then)| then)
                    } else {
                        None
                    }
                });
                if let Some(then) = hook {
                    then();
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_writer(|| ThreadWriter)
                .with_ansi(false)
                .finish();
            tracing::subscriber::set_global_default(subscriber).unwrap();
        });
    }

    /// What this thread logs while `run` runs.
    pub async fn logged_on_this_thread<F: std::future::Future>(run: F) -> (F::Output, String) {
        install_thread_logger();
        LOGGED.with(|logged| *logged.borrow_mut() = Some(Vec::new()));
        let output = run.await;
        let logged = LOGGED.with(|logged| logged.borrow_mut().take().unwrap_or_default());
        (output, String::from_utf8(logged).unwrap())
    }

    /// Runs `run`, and `then` the first time this thread logs a line
    /// containing `needle`, before the code that logged it goes on. A test
    /// uses it to land a concurrent write at an exact point of a handler,
    /// such as between its read and its CAS, with no hook in production
    /// code. Panics if no such line was logged.
    pub async fn on_log_line<F: std::future::Future>(
        needle: &str,
        then: impl FnOnce() + 'static,
        run: F,
    ) -> F::Output {
        install_thread_logger();
        ON_LOG.with(|hook| *hook.borrow_mut() = Some((needle.to_string(), Box::new(then))));
        let output = run.await;
        let pending = ON_LOG.with(|hook| hook.borrow_mut().take());
        assert!(
            pending.is_none(),
            "no line containing {needle:?} was logged"
        );
        output
    }

    /// Runs `sql` on `pool` with `order_id` bound, blocking the calling
    /// thread, for an [`on_log_line`] hook. Needs a multi-thread runtime.
    pub fn execute_now(pool: &sqlx::SqlitePool, sql: &'static str, order_id: uuid::Uuid) {
        let pool = pool.clone();
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                let done = sqlx::query(sql)
                    .bind(order_id)
                    .execute(&pool)
                    .await
                    .unwrap();
                assert_eq!(done.rows_affected(), 1, "{sql}");
            })
        });
    }

    /// Test helper wrapper for inspecting the shared order-message queue.
    #[derive(Debug, Clone)]
    pub struct MockOrderMsgQueue {
        queue: OrderMsgQueue,
    }

    impl MockOrderMsgQueue {
        pub fn new() -> Self {
            Self {
                queue: Arc::new(RwLock::new(Vec::new())),
            }
        }

        pub fn queue(&self) -> OrderMsgQueue {
            self.queue.clone()
        }

        pub async fn len(&self) -> usize {
            self.queue.read().await.len()
        }

        pub async fn is_empty(&self) -> bool {
            self.queue.read().await.is_empty()
        }

        pub async fn clear(&self) {
            self.queue.write().await.clear();
        }
    }

    impl Default for MockOrderMsgQueue {
        fn default() -> Self {
            Self::new()
        }
    }

    /// Builder for creating test contexts with mock/test dependencies.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let ctx = TestContextBuilder::new()
    ///     .with_pool(test_pool)
    ///     .with_settings(test_settings)
    ///     .build();
    /// ```
    pub struct TestContextBuilder {
        pool: Option<Arc<Pool<Sqlite>>>,
        nostr_client: Option<Client>,
        settings: Option<Arc<Settings>>,
        order_msg_queue: Option<OrderMsgQueue>,
        mock_order_msg_queue: Option<MockOrderMsgQueue>,
        keys: Option<Keys>,
    }

    impl TestContextBuilder {
        pub fn new() -> Self {
            Self {
                pool: None,
                nostr_client: None,
                settings: None,
                order_msg_queue: None,
                mock_order_msg_queue: None,
                keys: None,
            }
        }

        /// Use a specific database pool (e.g., in-memory SQLite for tests).
        pub fn with_pool(mut self, pool: Arc<Pool<Sqlite>>) -> Self {
            self.pool = Some(pool);
            self
        }

        /// Use a specific Nostr client for tests.
        pub fn with_nostr_client(mut self, client: Client) -> Self {
            self.nostr_client = Some(client);
            self
        }

        /// Use specific settings.
        pub fn with_settings(mut self, settings: Settings) -> Self {
            self.settings = Some(Arc::new(settings));
            self
        }

        /// Use a specific order message queue.
        pub fn with_order_msg_queue(mut self, queue: OrderMsgQueue) -> Self {
            self.order_msg_queue = Some(queue);
            self.mock_order_msg_queue = None;
            self
        }

        /// Attach a mock order-message queue helper for test assertions.
        pub fn with_mock_order_msg_queue(mut self, mock: MockOrderMsgQueue) -> Self {
            self.order_msg_queue = Some(mock.queue());
            self.mock_order_msg_queue = Some(mock);
            self
        }

        /// Use specific keys for tests.
        pub fn with_keys(mut self, keys: Keys) -> Self {
            self.keys = Some(keys);
            self
        }

        /// Build the test context.
        ///
        /// This is synchronous: callers must provide dependencies explicitly.
        /// The pool is required to avoid forcing async tests for pure logic.
        ///
        /// # Panics
        ///
        /// Panics if `with_pool()` or `with_settings()` were not called.
        pub fn build(self) -> AppContext {
            let pool = self
                .pool
                .expect("TestContextBuilder requires with_pool() for synchronous build");

            let nostr_client = self.nostr_client.unwrap_or_default();

            let settings = self
                .settings
                .expect("TestContextBuilder requires with_settings() — Settings has no Default");

            let order_msg_queue = self
                .order_msg_queue
                .unwrap_or_else(|| Arc::new(RwLock::new(Vec::new())));

            let mut settings = Arc::try_unwrap(settings).unwrap_or_else(|arc| (*arc).clone());

            let keys = match self.keys {
                Some(keys) => {
                    settings.nostr.nsec_privkey = SecretString::default();
                    keys
                }
                None => take_nsec_for_init(&mut settings.nostr)
                    .expect("TestContextBuilder: invalid nsec_privkey in settings"),
            };

            let settings = Arc::new(settings);

            AppContext::new(pool, nostr_client, settings, order_msg_queue, keys)
        }

        /// Build context plus mock handles used for assertions.
        pub fn build_with_mocks(self) -> (AppContext, Option<MockOrderMsgQueue>) {
            let mock_order_msg_queue = self.mock_order_msg_queue.clone();
            let ctx = self.build();
            (ctx, mock_order_msg_queue)
        }
    }

    impl Default for TestContextBuilder {
        fn default() -> Self {
            Self::new()
        }
    }

    /// Generate deterministic test settings with sensible defaults.
    pub fn test_settings() -> Settings {
        Settings {
            database: DatabaseSettings {
                url: "sqlite::memory:".to_string(),
            },
            nostr: NostrSettings {
                // Valid test nsec from src/config/mod.rs tests
                nsec_privkey: SecretString::from(
                    "nsec13as48eum93hkg7plv526r9gjpa0uc52zysqm93pmnkca9e69x6tsdjmdxd",
                ),
                relays: vec!["wss://relay.test".to_string()],
            },
            mostro: MostroSettings::default(),
            lightning: LightningSettings::default(),
            rpc: RpcSettings::default(),
            expiration: Some(ExpirationSettings::default()),
            anti_abuse_bond: None,
            cashu: None,
            price: None,
            reputation_import: None,
            payer_history: None,
            health: Default::default(),
            reputation_export: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_utils::{test_settings, MockOrderMsgQueue, TestContextBuilder};
    use sqlx::SqlitePool;
    use std::sync::Arc;

    #[tokio::test]
    async fn builder_can_inject_mock_order_message_queue() {
        let pool = Arc::new(SqlitePool::connect("sqlite::memory:").await.unwrap());
        let mock_queue = MockOrderMsgQueue::new();

        let (ctx, mock_order_queue) = TestContextBuilder::new()
            .with_pool(pool)
            .with_settings(test_settings())
            .with_mock_order_msg_queue(mock_queue)
            .build_with_mocks();

        let queue = mock_order_queue.expect("mock queue should be present");
        assert!(Arc::ptr_eq(&queue.queue(), ctx.order_msg_queue()));
    }

    #[tokio::test]
    async fn context_accessors_expose_injected_dependencies() {
        let pool = Arc::new(SqlitePool::connect("sqlite::memory:").await.unwrap());
        let keys = nostr_sdk::prelude::Keys::generate();
        let client = nostr_sdk::prelude::Client::default();

        let ctx = TestContextBuilder::new()
            .with_pool(pool.clone())
            .with_settings(test_settings())
            .with_nostr_client(client)
            .with_keys(keys.clone())
            .build();

        // pool() and pool_arc() must expose the same injected pool.
        assert!(Arc::ptr_eq(&ctx.pool_arc(), &pool));
        assert!(std::ptr::eq(ctx.pool(), pool.as_ref()));

        // keys() must return the injected keys instead of parsing settings.
        assert_eq!(ctx.keys().public_key(), keys.public_key());

        // nostr_client() returns the injected client (no relays configured).
        assert!(ctx.nostr_client().relays().await.is_empty());

        // settings() exposes the injected settings.
        assert_eq!(ctx.settings().database.url, "sqlite::memory:");
    }

    #[tokio::test]
    async fn default_builders_and_mock_queue_helpers_work() {
        let pool = Arc::new(SqlitePool::connect("sqlite::memory:").await.unwrap());

        // Default impls delegate to new().
        let mock: super::test_utils::MockOrderMsgQueue = Default::default();
        let builder: super::test_utils::TestContextBuilder = Default::default();

        let ctx = builder
            .with_pool(pool)
            .with_settings(test_settings())
            .with_mock_order_msg_queue(mock.clone())
            .build();

        // Fresh queue starts empty.
        assert!(mock.is_empty().await);
        assert_eq!(mock.len().await, 0);

        // Push through the context handle, observe through the mock handle.
        let msg = mostro_core::prelude::Message::new_restore(None);
        let key = nostr_sdk::prelude::Keys::generate().public_key();
        ctx.order_msg_queue().write().await.push((msg, key));
        assert_eq!(mock.len().await, 1);
        assert!(!mock.is_empty().await);

        // clear() drains it again.
        mock.clear().await;
        assert!(mock.is_empty().await);
    }

    #[tokio::test]
    async fn builder_can_use_custom_queue() {
        let pool = Arc::new(SqlitePool::connect("sqlite::memory:").await.unwrap());
        let queue: super::OrderMsgQueue = Arc::new(tokio::sync::RwLock::new(Vec::new()));

        let ctx = TestContextBuilder::new()
            .with_pool(pool)
            .with_settings(test_settings())
            .with_order_msg_queue(queue.clone())
            .build();

        assert!(Arc::ptr_eq(&queue, ctx.order_msg_queue()));
    }
}

pub mod order_lock {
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

    /// Per order: its mutex, and how many registrations (holders plus
    /// waiters) still need it. The count is kept explicitly, under the map
    /// lock, rather than read off the `Arc`: a canceled acquisition drops its
    /// `Arc` clone at an unspecified point, so a strong count can still
    /// include it when the last registration goes away.
    type LockMap = HashMap<Uuid, (Arc<AsyncMutex<()>>, usize)>;

    /// How long a user handler waits for an order a scheduler job holds
    /// before refusing. Kept short: handlers run on the serial main loop,
    /// so no other message is handled meanwhile, and a job's own LND calls
    /// are unbounded — a user repeating a message while LND hangs must not
    /// stall the daemon for long each time. A job holds an order only while
    /// acting on it, which normally takes far less; refusing is safe, and
    /// the user can retry.
    pub const HANDLER_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

    /// Keyed async mutex over order ids. Cloning shares the same locks.
    #[derive(Clone, Default)]
    pub struct OrderLocks {
        inner: Arc<Mutex<LockMap>>,
    }

    /// One holder's or waiter's claim on an order's map entry. Dropping it
    /// releases the claim and removes the entry once no claim is left; it
    /// runs whether the acquisition completed or was canceled (e.g. by a
    /// timeout around [`OrderLocks::lock`]).
    struct Registration {
        id: Uuid,
        map: Arc<Mutex<LockMap>>,
    }

    impl Drop for Registration {
        fn drop(&mut self) {
            let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, claims)) = map.get_mut(&self.id) {
                *claims -= 1;
                if *claims == 0 {
                    map.remove(&self.id);
                }
            }
        }
    }

    /// Held lock on one order; released on drop.
    pub struct OrderLockGuard {
        // Field order matters: the mutex is released before the claim on the
        // entry, so the entry is never removed while its mutex is held — a
        // later caller would otherwise get a fresh mutex for the same order.
        _guard: OwnedMutexGuard<()>,
        _registration: Registration,
    }

    impl OrderLockGuard {
        /// The order this guard locks.
        pub fn order_id(&self) -> Uuid {
            self._registration.id
        }
    }

    impl OrderLocks {
        pub fn new() -> Self {
            Self::default()
        }

        /// Wait for, then take, the lock on `order_id`. Cancel-safe: dropping
        /// the future before it completes releases its claim on the entry.
        pub async fn lock(&self, order_id: Uuid) -> OrderLockGuard {
            let (mutex, registration) = {
                let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let (mutex, claims) = map.entry(order_id).or_default();
                *claims += 1;
                (
                    mutex.clone(),
                    Registration {
                        id: order_id,
                        map: self.inner.clone(),
                    },
                )
            };
            let guard = mutex.lock_owned().await;
            OrderLockGuard {
                _guard: guard,
                _registration: registration,
            }
        }

        /// [`Self::lock`] for a user handler, bounded by
        /// [`HANDLER_LOCK_WAIT`]. `None` when the wait ran out: the order is
        /// being acted on by a job, and the handler should refuse.
        pub async fn lock_for_handler(&self, order_id: Uuid) -> Option<OrderLockGuard> {
            tokio::time::timeout(HANDLER_LOCK_WAIT, self.lock(order_id))
                .await
                .ok()
        }

        /// How many tasks hold or wait for the lock on `order_id`.
        #[cfg(test)]
        pub(crate) fn contenders(&self, order_id: Uuid) -> usize {
            let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&order_id).map_or(0, |(_, claims)| *claims)
        }

        #[cfg(test)]
        fn tracked(&self) -> usize {
            self.inner.lock().unwrap_or_else(|e| e.into_inner()).len()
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

        /// A waiter that gives up (a timeout around `lock`) must not leave
        /// its entry behind, even when the holder released while it was
        /// still registered.
        #[tokio::test]
        async fn canceled_acquisitions_are_removed() {
            let locks = OrderLocks::new();
            let id = Uuid::new_v4();
            let held = locks.lock(id).await;
            let timed_out = tokio::time::timeout(Duration::from_millis(20), locks.lock(id)).await;
            assert!(timed_out.is_err());
            assert_eq!(locks.contenders(id), 1, "only the holder is left");
            drop(held);
            assert_eq!(locks.tracked(), 0);

            // Holder releases first, while the waiter is still registered;
            // the waiter is then dropped before it is polled again.
            let held = locks.lock(id).await;
            let mut waiter = Box::pin(locks.lock(id));
            assert!(futures::poll!(waiter.as_mut()).is_pending());
            drop(held);
            assert_eq!(locks.tracked(), 1, "the waiter still claims the entry");
            drop(waiter);
            assert_eq!(locks.tracked(), 0);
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
}
