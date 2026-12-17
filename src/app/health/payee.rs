//! Settled unpaid orders waiting on the payee (#1168).
//!
//! The `payouts` check must not read a buyer who cannot receive as a node
//! that cannot pay: `status` is public, and anyone can take a small order and
//! keep their wallet offline at no cost. An order is waiting on the payee
//! when the node did its part:
//!
//! 1. its current payout is in flight in LND with an HTLC that left our node
//!    (held downstream, usually by the payee's LSP);
//! 2. it has no payout in flight and its most recent attempt failed at the
//!    payee's end ([`crate::lightning::failure::failure_side`]), as this
//!    process recorded it in [`HealthStats`]; the same holds for a payout
//!    claimed again but not registered by LND yet, while its claim is
//!    younger than the reconcile grace; or
//! 3. its payout is held at the slot gate by the per-destination cap, and
//!    the payouts in flight to that destination are themselves past our
//!    node ([`crate::lightning::InflightPayments::held_by_payee`]).
//!
//! Anything that cannot be told apart counts against the node.

use crate::app::health::check::{PAYOUTS_STALE_SECS, PAYOUTS_STUCK_WARN_SECS};
use crate::app::health::stats::HealthStats;
use crate::app::release::PayoutStatusLookup;
use crate::lightning::failure::PayoutSide;
use bitcoin::hashes::hex::FromHex;
use fedimint_tonic_lnd::lnrpc::payment::PaymentStatus;
use mostro_core::error::MostroError::{self, MostroInternalErr};
use mostro_core::error::ServiceError;
use mostro_core::prelude::Status;
use sqlx::SqlitePool;
use std::time::{Duration, Instant};
use tracing::warn;
use uuid::Uuid;

/// The most overdue orders read per evaluation. Orders without a payout in
/// flight are judged from memory, at no cost, so this only bounds the read.
pub const OVERDUE_ORDERS_LIMIT: usize = 500;

/// The most payouts in flight looked up in LND per evaluation. Past it, the
/// orders whose payout would need a lookup count against the node.
pub const PAYOUT_LOOKUPS_LIMIT: usize = 25;

/// A settled unpaid order older than [`PAYOUTS_STUCK_WARN_SECS`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverdueOrder {
    pub id: Uuid,
    pub settled_at: i64,
    /// The hash of the payout in flight, if one is.
    pub payout_hash: Option<String>,
    /// When that payout was claimed (or its claim last refreshed).
    pub claimed_at: Option<i64>,
}

/// The oldest overdue orders, oldest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OverdueOrders {
    pub orders: Vec<OverdueOrder>,
    /// When more than [`OVERDUE_ORDERS_LIMIT`] orders are overdue, when the
    /// oldest one left out was settled.
    pub first_omitted_settled_at: Option<i64>,
}

/// Settled unpaid orders older than `?4`, oldest first, from
/// `idx_orders_status`: the same orders `PAYOUT_ROWS_QUERY` takes the oldest
/// age from, so neither those waiting for the buyer's new invoice nor stale
/// ones.
const OVERDUE_ORDERS_QUERY: &str = "SELECT id, \
       COALESCE(hold_settled_at, invoice_held_at) AS settled_at, payout_payment_hash, \
       payout_claimed_at \
     FROM orders \
     WHERE status = ?1 \
       AND COALESCE(hold_settled_at, invoice_held_at) < ?4 \
       AND NOT (COALESCE(failed_payment, 0) = 1 AND payout_payment_hash IS NULL \
                AND COALESCE(payment_attempts, 0) >= ?2) \
       AND NOT (COALESCE(failed_payment, 0) = 0 AND payout_payment_hash IS NULL \
                AND COALESCE(hold_settled_at, invoice_held_at, 0) < ?3) \
     ORDER BY settled_at ASC, id ASC \
     LIMIT ?5";

/// The oldest settled unpaid orders past the `warn` threshold at `now`, at
/// most [`OVERDUE_ORDERS_LIMIT`].
pub async fn overdue_orders(
    pool: &SqlitePool,
    payment_attempts: i64,
    now: i64,
) -> Result<OverdueOrders, MostroError> {
    let rows: Vec<(Uuid, i64, Option<String>, Option<i64>)> = sqlx::query_as(OVERDUE_ORDERS_QUERY)
        .bind(Status::SettledHoldInvoice.to_string())
        .bind(payment_attempts)
        .bind(now.saturating_sub(PAYOUTS_STALE_SECS))
        .bind(now.saturating_sub(PAYOUTS_STUCK_WARN_SECS))
        .bind(OVERDUE_ORDERS_LIMIT as i64 + 1)
        .fetch_all(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    let first_omitted_settled_at = rows.get(OVERDUE_ORDERS_LIMIT).map(|row| row.1);
    Ok(OverdueOrders {
        orders: rows
            .into_iter()
            .take(OVERDUE_ORDERS_LIMIT)
            .map(|(id, settled_at, payout_hash, claimed_at)| OverdueOrder {
                id,
                settled_at,
                payout_hash,
                claimed_at,
            })
            .collect(),
        first_omitted_settled_at,
    })
}

/// What the overdue orders mean for the `payouts` check.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OverdueVerdict {
    /// Age of the oldest overdue order not waiting on the payee.
    pub oldest_age_secs: Option<i64>,
    /// Overdue orders waiting on the payee.
    pub waiting_on_payee: Option<u64>,
    /// An LND lookup failed or ran out of time.
    pub lookup_failed: bool,
}

/// Judge every overdue order, oldest first, and give the check the age of
/// the oldest one not waiting on the payee.
///
/// An order whose payout is held at the slot gate takes the side the gate
/// gave it ([`HealthStats::gate_side`]). Any other order with a payout in
/// flight is judged by LND (`lookup`): it waits on the payee when LND
/// answers that an HTLC of it is in flight past our node, or, when LND has
/// no attempt of it in progress on record, while the claim is younger than
/// `grace_secs` (LND may not have registered the new attempt yet) and the
/// order's most recent failure was on the payee's side. A payout LND has
/// registered with no HTLC past our node counts against the node. No client, an error, running out of `deadline`
/// (shared by every lookup) or past [`PAYOUT_LOOKUPS_LIMIT`] lookups counts
/// it against the node; after an error or a timeout no further lookup is
/// made. An order without a payout in flight waits on the payee when its
/// most recent failure, as this process recorded it, was on the payee's
/// side.
///
/// Past [`OVERDUE_ORDERS_LIMIT`] the orders left unread are younger than
/// every order read, so when every order read waits on the payee the check
/// takes the age of the oldest one left out: never more lenient than the
/// orders it could not look at. `waiting_on_payee` is `None` when it is not
/// known: some orders were left out, or a payout got no answer from LND.
pub async fn judge_overdue<L: PayoutStatusLookup + ?Sized>(
    overdue: &OverdueOrders,
    stats: &HealthStats,
    mut lookup: Option<&mut L>,
    now: i64,
    deadline: Duration,
    grace_secs: i64,
) -> OverdueVerdict {
    let until = Instant::now() + deadline;
    let age = |settled_at: i64| now.saturating_sub(settled_at).max(0);
    let mut verdict = OverdueVerdict::default();
    let mut waiting = 0_u64;
    let mut unanswered = false;
    let mut lookups = 0_usize;
    for order in &overdue.orders {
        let last_failed_at_payee = stats.last_failure_side(order.id) == Some(PayoutSide::Payee);
        let waits = match &order.payout_hash {
            Some(hash) => match stats.gate_side(order.id, hash) {
                Some(side) => side == PayoutSide::Payee,
                None => {
                    let answer = match lookup.as_deref_mut() {
                        Some(client)
                            if !verdict.lookup_failed && lookups < PAYOUT_LOOKUPS_LIMIT =>
                        {
                            lookups += 1;
                            held_downstream(client, order.id, hash, until).await
                        }
                        _ => Lookup::Skipped,
                    };
                    let claim_is_young = order
                        .claimed_at
                        .is_some_and(|at| now.saturating_sub(at) < grace_secs);
                    match answer {
                        Lookup::Answered(Downstream::Held) => true,
                        Lookup::Answered(Downstream::NotHeld) => false,
                        Lookup::Answered(Downstream::NotRegistered) => {
                            claim_is_young && last_failed_at_payee
                        }
                        Lookup::Failed => {
                            verdict.lookup_failed = true;
                            unanswered = true;
                            false
                        }
                        Lookup::Skipped => {
                            unanswered = true;
                            false
                        }
                    }
                }
            },
            None => last_failed_at_payee,
        };
        if waits {
            waiting += 1;
        } else if verdict.oldest_age_secs.is_none() {
            verdict.oldest_age_secs = Some(age(order.settled_at));
        }
    }
    let truncated = overdue.first_omitted_settled_at.is_some();
    if verdict.oldest_age_secs.is_none() {
        verdict.oldest_age_secs = overdue.first_omitted_settled_at.map(age);
    }
    verdict.waiting_on_payee = (!truncated && !unanswered).then_some(waiting);
    verdict
}

/// What LND said about one payout.
enum Lookup {
    /// Where the payout stands past our node.
    Answered(Downstream),
    /// The lookup failed or ran out of time.
    Failed,
    /// Not asked: no client, or an earlier lookup failed.
    Skipped,
}

/// Where LND says a payout stands.
enum Downstream {
    /// In flight with an HTLC past our node.
    Held,
    /// Registered as the attempt in progress, with no HTLC past our node.
    NotHeld,
    /// No attempt in progress on record: LND does not know the payment, or
    /// knows only an attempt that already ended, so the retry just claimed
    /// may not be registered yet (CodeRabbit on #1169).
    NotRegistered,
}

/// Ask LND where the payout under `hash` stands, before `until`.
async fn held_downstream<L: PayoutStatusLookup + ?Sized>(
    client: &mut L,
    order_id: Uuid,
    hash: &str,
    until: Instant,
) -> Lookup {
    let bytes = match Vec::<u8>::from_hex(hash) {
        Ok(bytes) if bytes.len() == 32 => bytes,
        // A corrupt marker is reconciliation's to clear; here it is simply
        // not shown to be waiting on the payee.
        _ => return Lookup::Answered(Downstream::NotHeld),
    };
    let remaining = until.saturating_duration_since(Instant::now());
    match tokio::time::timeout(remaining, client.lookup_payment(&bytes)).await {
        Ok(Ok(Some(found))) if found.htlc_in_flight => Lookup::Answered(Downstream::Held),
        Ok(Ok(Some(found)))
            if matches!(
                found.status,
                PaymentStatus::InFlight | PaymentStatus::Initiated
            ) =>
        {
            Lookup::Answered(Downstream::NotHeld)
        }
        Ok(Ok(_)) => Lookup::Answered(Downstream::NotRegistered),
        Ok(Err(e)) => {
            warn!("Health event: looking up the payout of order {order_id} failed: {e}");
            Lookup::Failed
        }
        Err(_) => {
            warn!("Health event: looking up the payout of order {order_id} did not finish in time");
            Lookup::Failed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::health::check::{payouts_check, CheckState, PayoutFacts};
    use crate::app::release::PayoutLookup;
    use crate::lightning::PaymentLookup;
    use fedimint_tonic_lnd::lnrpc::payment::PaymentStatus;
    use std::future::Future;
    use std::pin::Pin;

    const NOW: i64 = 1_792_000_000;
    const HELD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const AT_OUR_NODE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const UNKNOWN: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    const BROKEN: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
    const SLOW: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    /// A payout whose only record in LND is the attempt that already
    /// failed: the retry under the same invoice is not registered yet.
    const FAILED_BEFORE: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

    async fn pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    /// LND as the publisher sees it: each payout hash answers as configured,
    /// and every lookup is counted.
    #[derive(Default)]
    struct StubLnd {
        lookups: Vec<String>,
    }

    fn in_flight(htlc_in_flight: bool) -> PaymentLookup {
        PaymentLookup {
            status: PaymentStatus::InFlight,
            resolved_at: None,
            record_created_ns: None,
            failure_reason: 0,
            failure_side: PayoutSide::Node,
            htlc_in_flight,
            fee_sat: 0,
        }
    }

    impl PayoutStatusLookup for StubLnd {
        fn lookup_payment_with_proof<'a>(
            &'a mut self,
            payment_hash: &'a [u8],
        ) -> Pin<Box<dyn Future<Output = Result<Option<PayoutLookup>, MostroError>> + Send + 'a>>
        {
            let hash: String = payment_hash.iter().map(|b| format!("{b:02x}")).collect();
            self.lookups.push(hash.clone());
            Box::pin(async move {
                let found: Result<Option<PaymentLookup>, MostroError> = match hash.as_str() {
                    HELD => Ok(Some(in_flight(true))),
                    AT_OUR_NODE => Ok(Some(in_flight(false))),
                    FAILED_BEFORE => Ok(Some(PaymentLookup {
                        status: PaymentStatus::Failed,
                        ..in_flight(false)
                    })),
                    BROKEN => Err(MostroInternalErr(ServiceError::LnPaymentError(
                        "stub".to_string(),
                    ))),
                    SLOW => {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        Ok(Some(in_flight(true)))
                    }
                    _ => Ok(None),
                };
                found.map(|found| found.map(|lookup| (lookup, None)))
            })
        }
    }

    /// A settled order `age` seconds old, with a payout in flight under
    /// `hash` or, without one, an attempt that already failed.
    async fn settled_order(pool: &SqlitePool, age: i64, hash: Option<&str>) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO orders (id, kind, event_id, status, premium, payment_method, amount, \
             fiat_code, fiat_amount, created_at, expires_at, failed_payment, payment_attempts, \
             invoice_held_at, hold_settled_at, payout_payment_hash) \
             VALUES (?, 'sell', 'e', 'settled-hold-invoice', 0, 'cash', 1000, 'USD', 10, 0, 0, \
             ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(hash.is_none())
        .bind(i64::from(hash.is_none()))
        .bind(NOW - age - 3_600)
        .bind(NOW - age)
        .bind(hash)
        .execute(pool)
        .await
        .unwrap();
        id
    }

    async fn verdict(
        pool: &SqlitePool,
        stats: &HealthStats,
        lnd: Option<&mut StubLnd>,
        deadline: Duration,
    ) -> OverdueVerdict {
        let overdue = overdue_orders(pool, 3, NOW).await.unwrap();
        judge_overdue(&overdue, stats, lnd, NOW, deadline, GRACE_SECS).await
    }

    /// The reconcile grace with default settings.
    const GRACE_SECS: i64 = 30;

    /// The payout of `id` was claimed (or its claim refreshed) at `at`.
    async fn claimed(pool: &SqlitePool, id: Uuid, at: i64) {
        sqlx::query("UPDATE orders SET payout_claimed_at = ? WHERE id = ?")
            .bind(at)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// The `payouts` check with payouts going out, so only the overdue
    /// orders can move it.
    fn check(verdict: OverdueVerdict) -> CheckState {
        let facts = PayoutFacts {
            last_success_at: Some(NOW - 60),
            oldest_settled_unpaid_age_secs: verdict.oldest_age_secs,
            ..Default::default()
        };
        payouts_check(Some(&facts), NOW)
    }

    const DEADLINE: Duration = Duration::from_secs(5);

    /// #1168, the Phoenix case: the payout left our node and the payee's LSP
    /// holds it while the wallet is asleep. The node did its part.
    #[tokio::test]
    async fn a_payout_held_by_the_payees_lsp_does_not_warn() {
        let pool = pool().await;
        settled_order(&pool, 2_400, Some(HELD)).await;
        let mut lnd = StubLnd::default();

        let verdict = verdict(&pool, &HealthStats::new(), Some(&mut lnd), DEADLINE).await;

        assert_eq!(verdict.oldest_age_secs, None);
        assert_eq!(verdict.waiting_on_payee, Some(1));
        assert_eq!(check(verdict), CheckState::Ok);
    }

    /// An in-flight payment with no HTLC out (registered, or between two
    /// attempts) is still in our node's hands.
    #[tokio::test]
    async fn a_payout_with_no_htlc_out_still_warns() {
        let pool = pool().await;
        settled_order(&pool, 2_400, Some(AT_OUR_NODE)).await;
        let mut lnd = StubLnd::default();

        let verdict = verdict(&pool, &HealthStats::new(), Some(&mut lnd), DEADLINE).await;

        assert_eq!(verdict.oldest_age_secs, Some(2_400));
        assert_eq!(verdict.waiting_on_payee, Some(0));
        assert_eq!(check(verdict), CheckState::Warn);
    }

    #[tokio::test]
    async fn an_order_whose_last_attempt_failed_at_the_payee_does_not_warn() {
        let pool = pool().await;
        let id = settled_order(&pool, 2_400, None).await;
        let stats = HealthStats::new();
        stats.record_payout_failure(NOW - 600, id, "error", PayoutSide::Payee);

        let verdict = verdict(&pool, &stats, None, DEADLINE).await;

        assert_eq!(verdict.waiting_on_payee, Some(1));
        assert_eq!(check(verdict), CheckState::Ok);
    }

    #[tokio::test]
    async fn an_order_whose_last_attempt_failed_at_our_node_still_warns() {
        let pool = pool().await;
        let id = settled_order(&pool, 2_400, None).await;
        let stats = HealthStats::new();
        stats.record_payout_failure(NOW - 900, id, "error", PayoutSide::Payee);
        stats.record_payout_failure(NOW - 600, id, "error", PayoutSide::Node);

        let verdict = verdict(&pool, &stats, None, DEADLINE).await;

        assert_eq!(verdict.waiting_on_payee, Some(0));
        assert_eq!(check(verdict), CheckState::Warn);
    }

    /// The side is kept in memory only: after a restart it is unknown and
    /// the order counts against the node, stricter and never more lenient.
    #[tokio::test]
    async fn a_restart_forgets_the_side_and_counts_the_order() {
        let pool = pool().await;
        let id = settled_order(&pool, 2_400, None).await;
        let before = HealthStats::new();
        before.record_payout_failure(NOW - 600, id, "error", PayoutSide::Payee);

        let before_restart = verdict(&pool, &before, None, DEADLINE).await;
        let after_restart = verdict(&pool, &HealthStats::new(), None, DEADLINE).await;

        assert_eq!(check(before_restart), CheckState::Ok);
        assert_eq!(check(after_restart), CheckState::Warn);
    }

    /// A payout in flight is judged by LND alone: a failure on the payee's
    /// side recorded for an earlier attempt says nothing about it.
    #[tokio::test]
    async fn an_earlier_payee_failure_does_not_excuse_the_payout_in_flight() {
        let pool = pool().await;
        let id = settled_order(&pool, 2_400, Some(AT_OUR_NODE)).await;
        let stats = HealthStats::new();
        stats.record_payout_failure(NOW - 900, id, "error", PayoutSide::Payee);
        let mut lnd = StubLnd::default();

        let verdict = verdict(&pool, &stats, Some(&mut lnd), DEADLINE).await;

        assert_eq!(check(verdict), CheckState::Warn);
    }

    /// Without an answer from LND nothing says the HTLC left our node.
    #[tokio::test]
    async fn a_payout_lnd_cannot_vouch_for_counts_against_the_node() {
        for (case, hash, reachable) in [
            ("LND not reachable", HELD, false),
            ("LND does not know the hash", UNKNOWN, true),
            ("the lookup fails", BROKEN, true),
        ] {
            let pool = pool().await;
            settled_order(&pool, 2_400, Some(hash)).await;
            let mut lnd = StubLnd::default();
            let lnd = reachable.then_some(&mut lnd);

            let verdict = verdict(&pool, &HealthStats::new(), lnd, DEADLINE).await;

            assert_eq!(check(verdict), CheckState::Warn, "{case}");
        }
    }

    #[tokio::test]
    async fn a_lookup_that_runs_out_of_time_counts_against_the_node() {
        let pool = pool().await;
        settled_order(&pool, 2_400, Some(SLOW)).await;
        let mut lnd = StubLnd::default();
        let started = std::time::Instant::now();

        let verdict = verdict(
            &pool,
            &HealthStats::new(),
            Some(&mut lnd),
            Duration::from_millis(100),
        )
        .await;

        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(verdict.lookup_failed);
        assert_eq!(check(verdict), CheckState::Warn);
    }

    /// An order waiting on the payee for over two hours, with nothing paid
    /// since, is not the node stuck; another order that is still fails it.
    #[tokio::test]
    async fn an_order_held_downstream_for_hours_does_not_fail_the_check() {
        let pool = pool().await;
        settled_order(&pool, 8_000, Some(HELD)).await;
        let mut lnd = StubLnd::default();
        let stuck = |verdict: OverdueVerdict| {
            let facts = PayoutFacts {
                last_success_at: None,
                oldest_settled_unpaid_age_secs: verdict.oldest_age_secs,
                ..Default::default()
            };
            payouts_check(Some(&facts), NOW)
        };

        let held_only = verdict(&pool, &HealthStats::new(), Some(&mut lnd), DEADLINE).await;
        settled_order(&pool, 7_500, Some(AT_OUR_NODE)).await;
        let with_a_stuck_one = verdict(&pool, &HealthStats::new(), Some(&mut lnd), DEADLINE).await;

        assert_eq!(stuck(held_only), CheckState::Ok);
        assert_eq!(with_a_stuck_one.oldest_age_secs, Some(7_500));
        assert_eq!(with_a_stuck_one.waiting_on_payee, Some(1));
        assert_eq!(stuck(with_a_stuck_one), CheckState::Fail);
    }

    /// LND is asked only about orders old enough to matter to the check.
    #[tokio::test]
    async fn only_overdue_payouts_are_looked_up() {
        let pool = pool().await;
        settled_order(&pool, 600, Some(UNKNOWN)).await;
        settled_order(&pool, 2_400, Some(HELD)).await;
        let mut lnd = StubLnd::default();

        verdict(&pool, &HealthStats::new(), Some(&mut lnd), DEADLINE).await;

        assert_eq!(lnd.lookups, vec![HELD.to_string()]);
    }

    /// Catrya and CodeRabbit on #1169: past the read limit, the check takes
    /// the age of the oldest order left out, not that of an order already
    /// shown to wait on the payee, and the count is unknown.
    #[tokio::test]
    async fn past_the_read_limit_the_oldest_order_left_out_counts_against_the_node() {
        let pool = pool().await;
        let stats = HealthStats::new();
        for _ in 0..OVERDUE_ORDERS_LIMIT {
            let id = settled_order(&pool, 10_800, None).await;
            stats.record_payout_failure(NOW - 60, id, "error", PayoutSide::Payee);
        }
        let left_out = settled_order(&pool, 1_900, None).await;
        stats.record_payout_failure(NOW - 60, left_out, "error", PayoutSide::Payee);
        let nothing_paid = |verdict: OverdueVerdict| {
            let facts = PayoutFacts {
                last_success_at: None,
                oldest_settled_unpaid_age_secs: verdict.oldest_age_secs,
                ..Default::default()
            };
            payouts_check(Some(&facts), NOW)
        };

        let verdict = verdict(&pool, &stats, None, DEADLINE).await;

        assert_eq!(verdict.oldest_age_secs, Some(1_900));
        assert_eq!(verdict.waiting_on_payee, None);
        assert_eq!(nothing_paid(verdict), CheckState::Warn);
    }

    /// Catrya on #1169: only LND lookups need a limit. Orders judged from
    /// memory are judged whatever their number.
    #[tokio::test]
    async fn past_the_lookup_limit_orders_judged_from_memory_still_wait_on_the_payee() {
        let pool = pool().await;
        let stats = HealthStats::new();
        let orders = PAYOUT_LOOKUPS_LIMIT as i64 + 1;
        for n in 0..orders {
            let id = settled_order(&pool, 5_000 - n, None).await;
            stats.record_payout_failure(NOW - 60, id, "error", PayoutSide::Payee);
        }

        let verdict = verdict(&pool, &stats, None, DEADLINE).await;

        assert_eq!(verdict.waiting_on_payee, Some(orders as u64));
        assert_eq!(check(verdict), CheckState::Ok);
    }

    /// Payouts in flight past the lookup limit are not looked up and count
    /// against the node, from the oldest of them.
    #[tokio::test]
    async fn past_the_lookup_limit_the_payouts_not_looked_up_count_against_the_node() {
        let pool = pool().await;
        for n in 0..=PAYOUT_LOOKUPS_LIMIT as i64 {
            settled_order(&pool, 5_000 - n, Some(HELD)).await;
        }
        let mut lnd = StubLnd::default();

        let verdict = verdict(&pool, &HealthStats::new(), Some(&mut lnd), DEADLINE).await;

        assert_eq!(lnd.lookups.len(), PAYOUT_LOOKUPS_LIMIT);
        assert_eq!(
            verdict.oldest_age_secs,
            Some(5_000 - PAYOUT_LOOKUPS_LIMIT as i64)
        );
        assert_eq!(verdict.waiting_on_payee, None);
        assert_eq!(check(verdict), CheckState::Warn);
    }

    /// Catrya on #1169, protocol condition 4: eleven small orders to a
    /// buyer who holds ten HTLCs leave the eleventh at the per-destination
    /// gate, with nothing in LND under its hash. It waits on the payee.
    #[tokio::test]
    async fn a_payout_the_destination_cap_holds_behind_the_payees_htlcs_does_not_warn() {
        let pool = pool().await;
        let id = settled_order(&pool, 2_400, Some(UNKNOWN)).await;
        let stats = HealthStats::new();
        let _hold = stats.hold_at_gate(id, UNKNOWN, PayoutSide::Payee);
        let mut lnd = StubLnd::default();

        let verdict = verdict(&pool, &stats, Some(&mut lnd), DEADLINE).await;

        assert_eq!(verdict.waiting_on_payee, Some(1));
        assert_eq!(check(verdict), CheckState::Ok);
        assert!(lnd.lookups.is_empty(), "nothing to ask LND");
    }

    /// Held at the gate on the node's side (the node-wide cap, or payouts
    /// to that destination still in our hands): it counts.
    #[tokio::test]
    async fn a_payout_the_gate_holds_on_the_nodes_side_still_warns() {
        let pool = pool().await;
        let id = settled_order(&pool, 2_400, Some(HELD)).await;
        let stats = HealthStats::new();
        stats.record_payout_failure(NOW - 60, id, "error", PayoutSide::Payee);
        claimed(&pool, id, NOW - 5).await;
        let _hold = stats.hold_at_gate(id, HELD, PayoutSide::Node);
        let mut lnd = StubLnd::default();

        let verdict = verdict(&pool, &stats, Some(&mut lnd), DEADLINE).await;

        assert_eq!(check(verdict), CheckState::Warn);
    }

    /// Catrya on #1169: between the claim and LND registering the new
    /// attempt, a retried order is judged by its most recent attempt, as
    /// remembered, while the claim is younger than the reconcile grace.
    #[tokio::test]
    async fn a_retry_lnd_has_not_registered_yet_keeps_the_side_of_the_last_failure() {
        // (case, claimed this long ago, side of the last failure, expected)
        let cases = [
            ("just claimed", 5, PayoutSide::Payee, CheckState::Ok),
            (
                "past the grace",
                GRACE_SECS,
                PayoutSide::Payee,
                CheckState::Warn,
            ),
            ("last failure ours", 5, PayoutSide::Node, CheckState::Warn),
        ];
        for (case, claimed_ago, side, expected) in cases {
            let pool = pool().await;
            let id = settled_order(&pool, 2_400, Some(UNKNOWN)).await;
            claimed(&pool, id, NOW - claimed_ago).await;
            let stats = HealthStats::new();
            stats.record_payout_failure(NOW - 60, id, "error", side);
            let mut lnd = StubLnd::default();

            let verdict = verdict(&pool, &stats, Some(&mut lnd), DEADLINE).await;

            assert_eq!(check(verdict), expected, "{case}");
        }
    }

    /// CodeRabbit on #1169: the grace covers only a retry LND has not
    /// registered. Once LND reports it in flight with no HTLC past our
    /// node, the earlier payee failure no longer excuses it.
    #[tokio::test]
    async fn a_retry_lnd_registered_is_judged_by_lnd_not_by_the_last_failure() {
        // (case, payout hash, expected)
        let cases = [
            ("registered, no HTLC out", AT_OUR_NODE, CheckState::Warn),
            ("registered, held downstream", HELD, CheckState::Ok),
            (
                "only the failed attempt on record",
                FAILED_BEFORE,
                CheckState::Ok,
            ),
            ("not on record", UNKNOWN, CheckState::Ok),
        ];
        for (case, hash, expected) in cases {
            let pool = pool().await;
            let id = settled_order(&pool, 2_400, Some(hash)).await;
            claimed(&pool, id, NOW - 5).await;
            let stats = HealthStats::new();
            stats.record_payout_failure(NOW - 60, id, "error", PayoutSide::Payee);
            let mut lnd = StubLnd::default();

            let verdict = verdict(&pool, &stats, Some(&mut lnd), DEADLINE).await;

            assert_eq!(check(verdict), expected, "{case}");
        }
    }

    /// The overdue orders are the settled unpaid ones the check already
    /// watched: not those waiting for the buyer's new invoice, nor stale
    /// ones, nor any younger than the `warn` threshold.
    #[tokio::test]
    async fn overdue_orders_are_the_settled_unpaid_ones_past_the_warn_threshold() {
        let pool = pool().await;
        let retrying = settled_order(&pool, 2_400, None).await;
        let in_flight = settled_order(&pool, 5_000, Some(HELD)).await;
        settled_order(&pool, 1_000, Some(UNKNOWN)).await;
        let awaiting_invoice = settled_order(&pool, 3_000, None).await;
        sqlx::query("UPDATE orders SET payment_attempts = 3 WHERE id = ?")
            .bind(awaiting_invoice)
            .execute(&pool)
            .await
            .unwrap();
        let stale = settled_order(&pool, PAYOUTS_STALE_SECS + 1, None).await;
        sqlx::query("UPDATE orders SET failed_payment = 0, payment_attempts = 0 WHERE id = ?")
            .bind(stale)
            .execute(&pool)
            .await
            .unwrap();

        let overdue = overdue_orders(&pool, 3, NOW).await.unwrap();

        assert_eq!(
            overdue,
            OverdueOrders {
                orders: vec![
                    OverdueOrder {
                        id: in_flight,
                        settled_at: NOW - 5_000,
                        payout_hash: Some(HELD.to_string()),
                        claimed_at: None,
                    },
                    OverdueOrder {
                        id: retrying,
                        settled_at: NOW - 2_400,
                        payout_hash: None,
                        claimed_at: None,
                    },
                ],
                first_omitted_settled_at: None,
            }
        );
    }

    #[tokio::test]
    async fn the_overdue_query_uses_an_index() {
        let pool = pool().await;
        let plan: Vec<String> = sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(
            format!("EXPLAIN QUERY PLAN {OVERDUE_ORDERS_QUERY}"),
        ))
        .bind("settled-hold-invoice")
        .bind(3_i64)
        .bind(NOW - PAYOUTS_STALE_SECS)
        .bind(NOW - PAYOUTS_STUCK_WARN_SECS)
        .bind(26_i64)
        .fetch_all(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(|(_, _, _, detail)| detail)
        .collect();

        assert!(plan.iter().any(|d| d.contains("USING INDEX")), "{plan:?}");
        assert!(
            !plan.iter().any(|d| d.starts_with("SCAN orders")),
            "{plan:?}"
        );
    }
}
