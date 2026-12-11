//! Rolling counters behind the health event's `payouts` and `dev_fee`
//! content (issue #1063).
//!
//! Only recent rates are needed, so the windows live in memory and start
//! empty after a restart. The one value that must survive a restart, when the
//! last buyer payout succeeded, is persisted in `daemon_state`.

use crate::app::daemon_state;
use crate::lightning::failure::PayoutSide;
use fedimint_tonic_lnd::lnrpc::PaymentFailureReason;
use mostro_core::error::MostroError;
use sqlx::SqlitePool;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};
use tracing::warn;
use uuid::Uuid;

/// Length of every `_1h` window, in seconds (protocol: `window_secs`).
pub const WINDOW_SECS: i64 = 3_600;

/// `daemon_state` key of the last successful buyer payout (unix seconds).
pub const KEY_LAST_PAYOUT_SUCCESS_AT: &str = "health_last_payout_success_at";

/// Bound on a background write of the last successful payout time.
const PERSIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Failure reason for a failure that cannot be mapped to one of LND's.
pub const REASON_OTHER: &str = "other";

/// Failure reason for a payout the node could not fund.
pub const REASON_INSUFFICIENT_BALANCE: &str = "insufficient_balance";

/// Upper bound on the entries a window keeps, whatever the rate. A node
/// failing faster than this per hour reports a capped (still alarming)
/// count instead of growing without bound.
const MAX_WINDOW_ENTRIES: usize = 100_000;

/// Upper bound on the orders whose last failure side is remembered. Past it
/// a new order's side is not kept, so it counts against the node: stricter,
/// never more lenient.
const MAX_REMEMBERED_SIDES: usize = 10_000;

/// The protocol key for an LND `PaymentFailureReason` (lowercase, without
/// the `FAILURE_REASON_` prefix), or [`REASON_OTHER`].
pub fn failure_reason_key(reason: i32) -> &'static str {
    match PaymentFailureReason::try_from(reason) {
        Ok(PaymentFailureReason::FailureReasonTimeout) => "timeout",
        Ok(PaymentFailureReason::FailureReasonNoRoute) => "no_route",
        Ok(PaymentFailureReason::FailureReasonError) => "error",
        Ok(PaymentFailureReason::FailureReasonIncorrectPaymentDetails) => {
            "incorrect_payment_details"
        }
        Ok(PaymentFailureReason::FailureReasonInsufficientBalance) => REASON_INSUFFICIENT_BALANCE,
        Ok(PaymentFailureReason::FailureReasonCanceled) => "canceled",
        _ => REASON_OTHER,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PayoutOutcome {
    Succeeded,
    /// A failed attempt, with the order it was for, the reason key, whose
    /// side the failure is on, and the attempt's identity.
    Failed(Uuid, &'static str, PayoutSide, AttemptId),
}

/// One recorded failed attempt, unique within this process: what a probe
/// that finishes later moves to another side (Codex on #1170). A time
/// would not do: two failures of one order can share a second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttemptId(u64);

/// Buyer payout attempts in the last hour.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PayoutWindow {
    pub succeeded: u64,
    pub failed: u64,
    /// Distinct orders with at least one failed attempt. The retries of one
    /// order against one bad invoice are several `failed` but one order.
    pub failed_orders: u64,
    /// Failed attempts by reason; reasons with no failures are absent.
    pub failure_reasons: BTreeMap<String, u64>,
    /// Among `failed`, those that failed at the payee's end (#1168).
    pub payee_side_failed: u64,
    /// Distinct orders with at least one failed attempt on the node's side.
    pub node_side_failed_orders: u64,
}

impl PayoutWindow {
    pub fn attempts(&self) -> u64 {
        self.succeeded + self.failed
    }
}

/// Timestamps of events in a sliding window, oldest first.
#[derive(Debug)]
struct Window<T> {
    entries: VecDeque<(i64, T)>,
}

impl<T> Default for Window<T> {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
        }
    }
}

impl<T> Window<T> {
    /// Record `value` at `at`. Usually the newest entry, but an outcome
    /// recovered by reconciliation carries LND's (older) time: the window
    /// stays ordered, so [`Window::recent`] drops it once it is out.
    fn push(&mut self, at: i64, value: T) {
        let index = self.entries.partition_point(|(t, _)| *t <= at);
        self.entries.insert(index, (at, value));
        while self.entries.len() > MAX_WINDOW_ENTRIES {
            self.entries.pop_front();
        }
    }

    /// Drop what is older than [`WINDOW_SECS`] at `now` and return the rest.
    fn recent(&mut self, now: i64) -> impl Iterator<Item = &T> {
        while self
            .entries
            .front()
            .is_some_and(|(at, _)| now.saturating_sub(*at) > WINDOW_SECS)
        {
            self.entries.pop_front();
        }
        self.entries.iter().map(|(_, value)| value)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Buyer payout outcomes, shared through `AppContext::health_stats()`.
/// Cheap to clone; every clone sees the same counters.
#[derive(Clone, Debug, Default)]
pub struct HealthStats {
    payouts: Arc<Mutex<Window<PayoutOutcome>>>,
    /// The latest successful payout this process has seen, and whether it
    /// has been persisted. Kept in memory so a failed write never loses it:
    /// the health event uses it at once, and [`HealthStats::persist_last_success`]
    /// retries the write until it lands.
    last_success: Arc<Mutex<LastSuccess>>,
    /// Per order, when its most recent failure happened and whose side it
    /// was on (#1168), until the order is paid. Memory only, on purpose:
    /// after a restart the side is unknown and the order counts against the
    /// node until its next attempt.
    failure_sides: Arc<Mutex<HashMap<Uuid, LatestFailure>>>,
    /// The next [`AttemptId`].
    next_attempt: Arc<std::sync::atomic::AtomicU64>,
    /// Per order, the payout held at the slot gate right now (its hash) and
    /// whose side holds it (#1168). Kept by [`GateHold`] while the dispatch
    /// task waits, so it ends with the wait however the wait ends.
    gate_holds: GateHolds,
}

/// When an order's latest failure happened, whose side it was on, and
/// which attempt it was.
type LatestFailure = (i64, PayoutSide, AttemptId);

type GateHolds = Arc<Mutex<HashMap<Uuid, (String, PayoutSide)>>>;

/// A payout held at the slot gate, as [`HealthStats::gate_side`] reports it
/// until this is dropped.
#[derive(Debug)]
pub struct GateHold {
    holds: GateHolds,
    order_id: Uuid,
    hash: String,
}

impl GateHold {
    /// Whose side holds the payout now: the gate may hold it for another
    /// reason on its next pass.
    pub fn set_side(&self, side: PayoutSide) {
        if let Some(hold) = lock(&self.holds).get_mut(&self.order_id) {
            if hold.0 == self.hash {
                hold.1 = side;
            }
        }
    }
}

impl Drop for GateHold {
    fn drop(&mut self) {
        let mut holds = lock(&self.holds);
        // A newer hold of the same order (another hash) is not this one's.
        if holds
            .get(&self.order_id)
            .is_some_and(|(hash, _)| *hash == self.hash)
        {
            holds.remove(&self.order_id);
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct LastSuccess {
    at: Option<i64>,
    persisted: bool,
}

impl HealthStats {
    pub fn new() -> Self {
        Self::default()
    }

    /// A buyer payout reached `Succeeded` in LND. Memory only: it never
    /// touches the database, so it can sit on the payout finalization path
    /// without delaying or failing it. The time also becomes the latest
    /// successful payout (newest wins), to be persisted by
    /// [`HealthStats::persist_last_success`] (in the background, see
    /// [`HealthStats::persist_last_success_in_background`], and on every
    /// health evaluation).
    pub fn record_payout_success(&self, now: i64, order_id: Uuid) {
        lock(&self.payouts).push(now, PayoutOutcome::Succeeded);
        lock(&self.failure_sides).remove(&order_id);
        let mut last = lock(&self.last_success);
        if last.at.is_none_or(|at| now >= at) {
            *last = LastSuccess {
                at: Some(now),
                persisted: false,
            };
        }
    }

    /// Persist the latest successful payout time off the caller's path, in
    /// a spawned task bounded to [`PERSIST_TIMEOUT`]. A failure only leaves it
    /// pending for the next attempt.
    pub fn persist_last_success_in_background(&self, pool: std::sync::Arc<SqlitePool>) {
        let stats = self.clone();
        tokio::spawn(async move {
            if tokio::time::timeout(PERSIST_TIMEOUT, stats.persist_last_success(&pool))
                .await
                .is_err()
            {
                warn!("Saving the last successful payout time did not finish in time");
            }
        });
    }

    /// Write the latest successful payout time if it is not persisted yet.
    /// Called after every success and on every health evaluation, so a time
    /// whose write failed reaches the database once it is available again.
    pub async fn persist_last_success(&self, pool: &SqlitePool) {
        let LastSuccess { at, persisted } = *lock(&self.last_success);
        let Some(at) = at.filter(|_| !persisted) else {
            return;
        };
        match save_last_success(pool, at).await {
            Ok(()) => {
                let mut last = lock(&self.last_success);
                // A newer success recorded meanwhile stays pending.
                if last.at == Some(at) {
                    last.persisted = true;
                }
            }
            Err(e) => warn!("Could not persist the last successful payout time: {e}"),
        }
    }

    /// The latest successful payout this process has seen, persisted or not.
    pub fn last_success_in_memory(&self) -> Option<i64> {
        lock(&self.last_success).at
    }

    /// A buyer payout reached `Failed` in LND, with this protocol reason key
    /// (see [`failure_reason_key`]) and whose side the failure is on. The
    /// side also becomes the order's latest, unless a newer failure of the
    /// same order is already known (reconciliation records LND's older time).
    /// Returns the attempt's identity, for [`HealthStats::reclassify_failure`].
    pub fn record_payout_failure(
        &self,
        now: i64,
        order_id: Uuid,
        reason: &'static str,
        side: PayoutSide,
    ) -> AttemptId {
        let attempt = AttemptId(
            self.next_attempt
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        );
        lock(&self.payouts).push(now, PayoutOutcome::Failed(order_id, reason, side, attempt));
        let mut sides = lock(&self.failure_sides);
        let full = sides.len() >= MAX_REMEMBERED_SIDES;
        match sides.get_mut(&order_id) {
            Some(latest) if latest.0 > now => {}
            Some(latest) => *latest = (now, side, attempt),
            None if !full => {
                sides.insert(order_id, (now, side, attempt));
            }
            None => warn!("Too many orders with a failed payout to remember their sides"),
        }
        attempt
    }

    /// Forget the side of `order_id`'s latest failure: the order left
    /// `settled-hold-invoice`, or a newer payout of it was given up with no
    /// outcome to classify (a send that failed before LND registered it),
    /// so the side recorded for an earlier attempt no longer describes its
    /// most recent one. The failure stays in the window as it was counted.
    pub fn forget_failure_side(&self, order_id: Uuid) {
        lock(&self.failure_sides).remove(&order_id);
    }

    /// The payout `hash` of `order_id` is held at the slot gate, on `side`,
    /// until the returned [`GateHold`] is dropped.
    pub fn hold_at_gate(&self, order_id: Uuid, hash: &str, side: PayoutSide) -> GateHold {
        lock(&self.gate_holds).insert(order_id, (hash.to_string(), side));
        GateHold {
            holds: Arc::clone(&self.gate_holds),
            order_id,
            hash: hash.to_string(),
        }
    }

    /// Whose side holds the payout `hash` of `order_id` at the slot gate, if
    /// it is held there now.
    pub fn gate_side(&self, order_id: Uuid, hash: &str) -> Option<PayoutSide> {
        lock(&self.gate_holds)
            .get(&order_id)
            .filter(|(held, _)| held == hash)
            .map(|(_, side)| *side)
    }

    /// The failed `attempt` of `order_id` turned out to be on `side`, after
    /// it was recorded (a probe that ran off the payout's path). Only that
    /// attempt moves: a newer failure or a success meanwhile is left alone.
    pub fn reclassify_failure(&self, order_id: Uuid, attempt: AttemptId, side: PayoutSide) {
        {
            let mut payouts = lock(&self.payouts);
            if let Some((_, PayoutOutcome::Failed(_, _, recorded, _))) =
                payouts.entries.iter_mut().find(|(_, outcome)| {
                    matches!(outcome, PayoutOutcome::Failed(id, _, _, recorded_attempt)
                        if *id == order_id && *recorded_attempt == attempt)
                })
            {
                *recorded = side;
            }
        }
        // Only if the probed failure is still the order's latest outcome.
        if let Some(latest) = lock(&self.failure_sides).get_mut(&order_id) {
            if latest.2 == attempt {
                latest.1 = side;
            }
        }
    }

    /// Whose side the most recent failure of `order_id` is on, if this
    /// process saw one since the order's last success.
    pub fn last_failure_side(&self, order_id: Uuid) -> Option<PayoutSide> {
        lock(&self.failure_sides)
            .get(&order_id)
            .map(|(_, side, _)| *side)
    }

    /// Outcomes in the last [`WINDOW_SECS`] at `now`.
    pub fn payout_window(&self, now: i64) -> PayoutWindow {
        let mut guard = lock(&self.payouts);
        let mut window = PayoutWindow::default();
        let mut failed_orders = std::collections::BTreeSet::new();
        let mut node_side_failed_orders = std::collections::BTreeSet::new();
        for outcome in guard.recent(now) {
            match outcome {
                PayoutOutcome::Succeeded => window.succeeded += 1,
                PayoutOutcome::Failed(order_id, reason, side, _) => {
                    window.failed += 1;
                    failed_orders.insert(*order_id);
                    match side {
                        PayoutSide::Payee => window.payee_side_failed += 1,
                        PayoutSide::Node => {
                            node_side_failed_orders.insert(*order_id);
                        }
                    }
                    *window
                        .failure_reasons
                        .entry((*reason).to_string())
                        .or_default() += 1;
                }
            }
        }
        window.failed_orders = failed_orders.len() as u64;
        window.node_side_failed_orders = node_side_failed_orders.len() as u64;
        window
    }
}

/// Store `at` as the last successful payout, unless a later time is already
/// stored: concurrent writers (the payout watcher, a reconciliation, the
/// health job's retry) may finish in any order, and the stored value must
/// never move back.
async fn save_last_success(pool: &SqlitePool, at: i64) -> Result<(), MostroError> {
    sqlx::query(
        "INSERT INTO daemon_state (key, value, updated_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at \
         WHERE CAST(excluded.value AS INTEGER) > CAST(daemon_state.value AS INTEGER) \
            OR daemon_state.value = ''",
    )
    .bind(KEY_LAST_PAYOUT_SUCCESS_AT)
    .bind(at.to_string())
    .bind(chrono::Utc::now().timestamp())
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| {
        mostro_core::error::MostroError::MostroInternalErr(
            mostro_core::error::ServiceError::DbAccessError(e.to_string()),
        )
    })
}

/// When the last buyer payout succeeded, from `daemon_state`. `None` if
/// there was never one (or it predates this feature).
pub async fn last_payout_success_at(pool: &SqlitePool) -> Result<Option<i64>, MostroError> {
    Ok(daemon_state::get(pool, KEY_LAST_PAYOUT_SUCCESS_AT)
        .await?
        .and_then(|value| value.parse::<i64>().ok()))
}

/// Failed dev fee attempts. Process-wide because the dev fee job works on the
/// database pool alone, without an `AppContext`; it is only ever read by the
/// health event.
static DEV_FEE_FAILURES: LazyLock<Mutex<Window<()>>> = LazyLock::new(Mutex::default);

/// A dev fee attempt failed (resolution or payment).
pub fn record_dev_fee_failure(now: i64) {
    lock(&DEV_FEE_FAILURES).push(now, ());
}

/// Failed dev fee attempts in the last [`WINDOW_SECS`] at `now`.
pub fn dev_fee_failures_1h(now: i64) -> u64 {
    lock(&DEV_FEE_FAILURES).recent(now).count() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_792_000_000;

    fn order(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    async fn pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    #[test]
    fn failure_reasons_use_the_protocol_keys() {
        assert_eq!(failure_reason_key(1), "timeout");
        assert_eq!(failure_reason_key(2), "no_route");
        assert_eq!(failure_reason_key(3), "error");
        assert_eq!(failure_reason_key(4), "incorrect_payment_details");
        assert_eq!(failure_reason_key(5), "insufficient_balance");
        assert_eq!(failure_reason_key(6), "canceled");
        // FAILURE_REASON_NONE on a failed payment, or a reason from a newer
        // LND, cannot be mapped.
        assert_eq!(failure_reason_key(0), REASON_OTHER);
        assert_eq!(failure_reason_key(99), REASON_OTHER);
    }

    #[tokio::test]
    async fn payout_window_counts_the_last_hour_only() {
        let stats = HealthStats::new();
        stats.record_payout_failure(T0, order(1), "no_route", PayoutSide::Node);
        stats.record_payout_success(T0 + 10, order(9));
        stats.record_payout_failure(
            T0 + 20,
            order(2),
            "incorrect_payment_details",
            PayoutSide::Node,
        );
        stats.record_payout_failure(
            T0 + 30,
            order(3),
            "incorrect_payment_details",
            PayoutSide::Node,
        );

        let window = stats.payout_window(T0 + 60);
        assert_eq!(window.succeeded, 1);
        assert_eq!(window.failed, 3);
        assert_eq!(window.attempts(), 4);
        assert_eq!(
            window.failure_reasons.get("incorrect_payment_details"),
            Some(&2)
        );
        assert_eq!(window.failure_reasons.get("no_route"), Some(&1));

        // An hour after the first failure it has left the window.
        let window = stats.payout_window(T0 + WINDOW_SECS + 1);
        assert_eq!(window.failed, 2);
        assert_eq!(window.failure_reasons.get("no_route"), None);
    }

    /// Staging, 2026-10-15: one buyer's LN address failed every retry of a
    /// single order. The window tells those retries apart from failures
    /// across several orders.
    #[test]
    fn payout_window_counts_the_orders_that_failed() {
        let stats = HealthStats::new();
        stats.record_payout_failure(T0, order(1), "no_route", PayoutSide::Node);
        stats.record_payout_failure(T0 + 60, order(1), "no_route", PayoutSide::Node);
        stats.record_payout_failure(T0 + 120, order(1), "no_route", PayoutSide::Node);
        stats.record_payout_failure(T0 + 180, order(2), "timeout", PayoutSide::Node);
        stats.record_payout_success(T0 + 200, order(9));

        let window = stats.payout_window(T0 + 300);
        assert_eq!(window.failed, 4);
        assert_eq!(window.failed_orders, 2);

        // Once the first order's retries leave the window, one order is left.
        let window = stats.payout_window(T0 + 150 + WINDOW_SECS);
        assert_eq!(window.failed, 1);
        assert_eq!(window.failed_orders, 1);
        let window = stats.payout_window(T0 + 180 + WINDOW_SECS + 1);
        assert_eq!(window.failed, 0);
        assert_eq!(window.failed_orders, 0);
    }

    /// Codex review on #1066: an outcome recorded late at its own (older)
    /// time is in the window only while that time is.
    #[test]
    fn an_outcome_recorded_late_counts_at_its_own_time() {
        let stats = HealthStats::new();
        let now = T0 + 3 * WINDOW_SECS;
        stats.record_payout_success(now - 10, order(9));
        stats.record_payout_failure(
            now - 2 * WINDOW_SECS,
            order(1),
            "no_route",
            PayoutSide::Node,
        );
        stats.record_payout_success(now - 3 * WINDOW_SECS, order(9));
        stats.record_payout_failure(now - 60, order(2), "no_route", PayoutSide::Node);

        let window = stats.payout_window(now);
        assert_eq!(window.succeeded, 1, "the hours-old success is out");
        assert_eq!(window.failed, 1, "the hours-old failure is out");
        assert_eq!(stats.last_success_in_memory(), Some(now - 10));
    }

    #[tokio::test]
    async fn last_payout_success_survives_a_restart() {
        let pool = pool().await;
        assert_eq!(last_payout_success_at(&pool).await.unwrap(), None);
        let first = HealthStats::new();
        first.record_payout_success(T0, order(9));
        first.persist_last_success(&pool).await;
        // A new process: fresh counters, same database.
        let restarted = HealthStats::new();
        assert_eq!(restarted.payout_window(T0 + 1).attempts(), 0);
        assert_eq!(last_payout_success_at(&pool).await.unwrap(), Some(T0));
    }

    /// Codex review on #1066: a success whose write fails is not lost.
    #[tokio::test]
    async fn a_success_whose_write_fails_is_kept_and_persisted_later() {
        let pool = pool().await;
        let block = "CREATE TRIGGER no_last_success BEFORE INSERT ON daemon_state \
             WHEN NEW.key = 'health_last_payout_success_at' \
             BEGIN SELECT RAISE(ABORT, 'injected'); END";
        sqlx::query(block).execute(&pool).await.unwrap();
        let stats = HealthStats::new();

        stats.record_payout_success(T0, order(9));
        stats.persist_last_success(&pool).await;

        assert_eq!(last_payout_success_at(&pool).await.unwrap(), None);
        assert_eq!(stats.last_success_in_memory(), Some(T0), "kept in memory");

        sqlx::query("DROP TRIGGER no_last_success")
            .execute(&pool)
            .await
            .unwrap();
        stats.persist_last_success(&pool).await;
        assert_eq!(last_payout_success_at(&pool).await.unwrap(), Some(T0));
    }

    /// Codex review on #1066: writes finishing out of order never move the
    /// stored time back.
    #[tokio::test]
    async fn the_stored_last_success_never_moves_back() {
        let pool = pool().await;
        save_last_success(&pool, T0 + 100).await.unwrap();
        // A slower writer with an older value lands afterwards.
        save_last_success(&pool, T0).await.unwrap();
        assert_eq!(last_payout_success_at(&pool).await.unwrap(), Some(T0 + 100));
        save_last_success(&pool, T0 + 200).await.unwrap();
        assert_eq!(last_payout_success_at(&pool).await.unwrap(), Some(T0 + 200));
    }

    #[tokio::test]
    async fn an_older_success_never_replaces_a_newer_one() {
        let pool = pool().await;
        let stats = HealthStats::new();
        stats.record_payout_success(T0 + 100, order(9));
        stats.record_payout_success(T0, order(9));
        stats.persist_last_success(&pool).await;
        assert_eq!(stats.last_success_in_memory(), Some(T0 + 100));
        assert_eq!(last_payout_success_at(&pool).await.unwrap(), Some(T0 + 100));
    }

    /// #1168: a buyer whose wallet cannot receive fails at its own end; the
    /// window keeps those failures apart from the node's.
    #[test]
    fn payee_side_failures_are_counted_apart_from_the_nodes() {
        let stats = HealthStats::new();
        stats.record_payout_failure(T0, order(1), "error", PayoutSide::Payee);
        stats.record_payout_failure(T0 + 10, order(2), "error", PayoutSide::Payee);
        stats.record_payout_failure(T0 + 20, order(3), "no_route", PayoutSide::Node);

        let window = stats.payout_window(T0 + 60);

        assert_eq!(window.failed, 3, "every failure is still reported");
        assert_eq!(window.payee_side_failed, 2);
        assert_eq!(window.failed_orders, 3);
        assert_eq!(window.node_side_failed_orders, 1);
    }

    #[test]
    fn the_side_of_an_orders_last_failure_is_kept_until_it_is_paid() {
        let stats = HealthStats::new();
        stats.record_payout_failure(T0, order(1), "error", PayoutSide::Node);
        stats.record_payout_failure(T0 + 60, order(1), "error", PayoutSide::Payee);

        assert_eq!(stats.last_failure_side(order(1)), Some(PayoutSide::Payee));
        assert_eq!(stats.last_failure_side(order(2)), None);

        stats.record_payout_success(T0 + 120, order(1));

        assert_eq!(stats.last_failure_side(order(1)), None);
    }

    /// An outcome recovered by reconciliation carries LND's (older) time; it
    /// does not replace the side of a newer failure of the same order.
    #[test]
    fn an_older_recovered_failure_does_not_replace_a_newer_side() {
        let stats = HealthStats::new();
        stats.record_payout_failure(T0 + 60, order(1), "error", PayoutSide::Payee);
        stats.record_payout_failure(T0, order(1), "error", PayoutSide::Node);

        assert_eq!(stats.last_failure_side(order(1)), Some(PayoutSide::Payee));
    }

    /// CodeRabbit on #1169: a newer payout given up without an outcome
    /// leaves no side behind, but its earlier failure stays counted.
    #[test]
    fn a_forgotten_side_is_unknown_and_its_failure_still_counted() {
        let stats = HealthStats::new();
        stats.record_payout_failure(T0, order(1), "error", PayoutSide::Payee);

        stats.forget_failure_side(order(1));

        assert_eq!(stats.last_failure_side(order(1)), None);
        assert_eq!(stats.payout_window(T0 + 1).payee_side_failed, 1);
    }

    /// #1168, protocol condition 4: a payout held at the slot gate is
    /// reported with its side only while it is held, and only for its hash.
    #[test]
    fn a_gate_hold_lasts_as_long_as_the_wait() {
        let stats = HealthStats::new();

        let hold = stats.hold_at_gate(order(1), "h1", PayoutSide::Payee);
        let while_held = stats.gate_side(order(1), "h1");
        let other_hash = stats.gate_side(order(1), "h2");
        hold.set_side(PayoutSide::Node);
        let after_switch = stats.gate_side(order(1), "h1");
        drop(hold);

        assert_eq!(while_held, Some(PayoutSide::Payee));
        assert_eq!(other_hash, None);
        assert_eq!(after_switch, Some(PayoutSide::Node));
        assert_eq!(stats.gate_side(order(1), "h1"), None);
    }

    #[test]
    fn an_old_gate_hold_does_not_end_a_newer_one() {
        let stats = HealthStats::new();
        let old = stats.hold_at_gate(order(1), "h1", PayoutSide::Node);
        let _new = stats.hold_at_gate(order(1), "h2", PayoutSide::Payee);

        drop(old);

        assert_eq!(stats.gate_side(order(1), "h2"), Some(PayoutSide::Payee));
    }

    #[test]
    fn a_restarted_process_knows_no_side() {
        let before = HealthStats::new();
        before.record_payout_failure(T0, order(1), "error", PayoutSide::Payee);

        let restarted = HealthStats::new();

        assert_eq!(restarted.last_failure_side(order(1)), None);
    }

    /// #1168: a `no_route` failure probed after the fact moves to the
    /// payee's side, in the window and as the order's latest side.
    #[test]
    fn a_reclassified_failure_moves_to_the_payee_side() {
        let stats = HealthStats::new();
        let attempt = stats.record_payout_failure(T0, order(1), "no_route", PayoutSide::Node);

        stats.reclassify_failure(order(1), attempt, PayoutSide::Payee);

        let window = stats.payout_window(T0 + 60);
        assert_eq!(window.failed, 1);
        assert_eq!(window.payee_side_failed, 1);
        assert_eq!(window.node_side_failed_orders, 0);
        assert_eq!(stats.last_failure_side(order(1)), Some(PayoutSide::Payee));
    }

    /// A probe that finishes after the order failed again, or was paid,
    /// only moves the failure it probed.
    #[test]
    fn a_late_reclassification_leaves_newer_outcomes_alone() {
        let stats = HealthStats::new();
        let first = stats.record_payout_failure(T0, order(1), "no_route", PayoutSide::Node);
        stats.record_payout_failure(T0 + 30, order(1), "error", PayoutSide::Node);
        let paid_later = stats.record_payout_failure(T0, order(2), "no_route", PayoutSide::Node);
        stats.record_payout_success(T0 + 40, order(2));

        stats.reclassify_failure(order(1), first, PayoutSide::Payee);
        stats.reclassify_failure(order(2), paid_later, PayoutSide::Payee);

        let window = stats.payout_window(T0 + 60);
        assert_eq!(window.payee_side_failed, 2, "the probed failures moved");
        assert_eq!(stats.last_failure_side(order(1)), Some(PayoutSide::Node));
        assert_eq!(stats.last_failure_side(order(2)), None);
    }

    /// Codex on #1170: two failures of one order in the same second are
    /// two attempts. The probe of the first moves only the first.
    #[test]
    fn two_failures_in_the_same_second_are_reclassified_apart() {
        let stats = HealthStats::new();
        let probed = stats.record_payout_failure(T0, order(1), "no_route", PayoutSide::Node);
        stats.record_payout_failure(T0, order(1), "error", PayoutSide::Node);

        stats.reclassify_failure(order(1), probed, PayoutSide::Payee);

        let window = stats.payout_window(T0 + 60);
        assert_eq!(window.payee_side_failed, 1);
        assert_eq!(window.node_side_failed_orders, 1);
        assert_eq!(stats.last_failure_side(order(1)), Some(PayoutSide::Node));
    }

    #[test]
    fn clones_share_their_counters() {
        let stats = HealthStats::new();
        stats
            .clone()
            .record_payout_failure(T0, order(1), "timeout", PayoutSide::Node);
        assert_eq!(stats.payout_window(T0).failed, 1);
    }

    #[test]
    fn dev_fee_failures_are_counted_per_hour() {
        // Process-wide: other tests may add failures concurrently, so only
        // assert on what this test adds, far from any real clock.
        let far = 4_000_000_000;
        let before = dev_fee_failures_1h(far);
        record_dev_fee_failure(far);
        record_dev_fee_failure(far);
        assert_eq!(dev_fee_failures_1h(far) - before, 2);
    }
}
