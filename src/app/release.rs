use crate::app::bond;
use crate::app::context::AppContext;
use crate::app::dispute::close_dispute_after_resolution;
use crate::escrow::EscrowBackend;
use crate::lightning::failure::{FailureClass, PayoutFailure};
use crate::lightning::invoice::{decode_invoice, validate_payout_invoice};
use crate::lightning::{
    claim_payout_slot, LndConnector, PaymentLookup, PaymentMessage, PayoutCaps, PayoutGateReason,
    SlotVerdict, PAYOUT_SEND_PAYMENT_TIMEOUT,
};
use crate::lnurl::resolv_ln_address;
use crate::nip33::{new_order_event_with_created_at, order_to_tags};
use crate::util::{
    bytes_to_string, enqueue_order_msg, get_expiration_date, get_order,
    mark_orderbook_publish_failed, monotonic_order_event_timestamp, settle_seller_hold_invoice,
    update_order_event,
};
use crate::Result;
use bitcoin::hashes::hex::FromHex;

use fedimint_tonic_lnd::lnrpc::payment::PaymentStatus;
use fedimint_tonic_lnd::lnrpc::{Payment, PaymentFailureReason};
use lnurl::lightning_address::LightningAddress;
use lnurl::lnurl::LnUrl;
use mostro_core::db::Crud;
use mostro_core::prelude::*;
use nostr_sdk::prelude::*;
use sqlx::{Pool, Sqlite};
use std::str::FromStr;
use std::time::Duration;
use tokio::sync::mpsc::{channel, Sender};
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tracing::{info, warn};

/// Cap on concurrently running payout send tasks. Since `do_payment` returns
/// right after claiming, the scheduler retry loop can fan a backlog of N
/// failed payouts into N background tasks; this semaphore makes the sends
/// queue instead of fanning out. It bounds concurrent *payment streams*, NOT
/// LND connections: `LndConnector::new()` runs before the claim (a connect
/// blip must never leave a marker set), so a backlog still opens N
/// connections that sit idle while queued — a deliberate trade for the
/// fail-fast-before-claim property.
///
/// The queue puts an unbounded wait between the claim and the send, with two
/// hazards, both closed by `touch_order_payout_claim`:
/// - **double payout**: reconciliation re-arms the claim and the buyer
///   supplies a fresh invoice under a *different* hash — a case neither the
///   pre-send duplicate guard nor LND's duplicate rejection can catch.
///   Closed by the revalidating touch right after the permit: a task whose
///   claim was re-armed or replaced while it queued drops its send.
/// - **spurious failure**: a queued-but-never-sent payout ages past the
///   reconcile grace window and is re-armed as failed, burning the buyer's
///   retry budget and eventually re-prompting for an invoice that was never
///   needed. Closed by the heartbeat touch while waiting (see
///   [`PAYOUT_QUEUE_HEARTBEAT`]), which keeps the claim younger than grace.
///
/// Fixed for now; could become a settings knob later.
static PAYOUT_DISPATCH_SEMAPHORE: Semaphore = Semaphore::const_new(8);

/// Refresh cadence for a payout claim while its task waits for a send
/// permit. Derived from — and strictly below — the reconciler's minimum
/// grace window, so a queued claim is always re-stamped before it becomes
/// eligible for reconciliation.
const PAYOUT_QUEUE_HEARTBEAT: Duration =
    Duration::from_secs(crate::scheduler::MIN_GRACE_SECS as u64 * 2 / 3);

/// How many times a claim heartbeat retries a failed write before giving the
/// dispatch up, and the delay it starts from (doubling each time, so five
/// attempts span ~1.5s — comfortably inside the reconcile grace window).
///
/// SQLite answers a contended write with `SQLITE_BUSY`, and the slot gate
/// makes contention routine: a payout can be gated for as long as an abusive
/// payee holds its HTLCs, heartbeating all the while alongside every other
/// gated payout and the reconciler. Treating that as fatal would drop a
/// perfectly healthy payout, let reconciliation re-arm it as failed, and burn
/// the buyer's retry budget over a lock that cleared in milliseconds — the
/// exact outcome "a gated payout is delayed, not lost" promises not to have.
const PAYOUT_HEARTBEAT_ATTEMPTS: u32 = 8;
const PAYOUT_HEARTBEAT_BACKOFF: Duration = Duration::from_millis(100);
/// Ceiling on one backoff step, so eight attempts span ~10s rather than
/// doubling into the reconcile grace window (`MIN_GRACE_SECS`, 30s).
const PAYOUT_HEARTBEAT_MAX_BACKOFF: Duration = Duration::from_secs(2);

/// How long a payout claim is kept while LND reports no record of it, counted
/// from the claim, which is re-stamped right before the send.
///
/// Shortly after a send, "no record" can also mean that LND has not registered
/// the payment yet, so the answer is only trusted once the claim is this old. A
/// payout LND really refused without a record is retried that much later.
const UNREGISTERED_PAYOUT_WAIT_SECS: i64 = 300;

/// What a claim heartbeat found.
enum ClaimHeartbeat {
    /// The claim is still ours, re-stamped at this timestamp.
    Refreshed(i64),
    /// Reconciliation re-armed or replaced the claim: a newer payout owns
    /// this order and this dispatch must not go out.
    Lost,
    /// The claim could not be written after [`PAYOUT_HEARTBEAT_ATTEMPTS`]
    /// tries (~10s, still inside the reconcile grace window). The marker is
    /// kept, so reconciliation can still resolve it.
    Unwritable(MostroError),
}

/// Re-stamp a payout claim, retrying a failed write before giving up.
///
/// Only a write that keeps failing ends the dispatch; `Ok(None)` — the claim
/// genuinely no longer ours — ends it immediately, because retrying that
/// would send a payout a newer claim has superseded.
async fn heartbeat_payout_claim(
    ctx: &AppContext,
    order_id: uuid::Uuid,
    payout_hash: &str,
    payout_claimed_at: i64,
) -> ClaimHeartbeat {
    let mut backoff = PAYOUT_HEARTBEAT_BACKOFF;
    let mut last_error = None;
    for attempt in 1..=PAYOUT_HEARTBEAT_ATTEMPTS {
        match crate::db::touch_order_payout_claim(
            ctx.pool(),
            order_id,
            payout_hash,
            Some(payout_claimed_at),
        )
        .await
        {
            Ok(Some(refreshed_at)) => return ClaimHeartbeat::Refreshed(refreshed_at),
            Ok(None) => return ClaimHeartbeat::Lost,
            Err(e) => {
                if attempt < PAYOUT_HEARTBEAT_ATTEMPTS {
                    warn!(
                        "Order {order_id}: payout claim heartbeat attempt {attempt} failed ({e}); retrying in {backoff:?}"
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(PAYOUT_HEARTBEAT_MAX_BACKOFF);
                }
                last_error = Some(e);
            }
        }
    }
    ClaimHeartbeat::Unwritable(last_error.unwrap_or_else(|| {
        MostroInternalErr(ServiceError::DbAccessError(
            "claim heartbeat exhausted its attempts".to_string(),
        ))
    }))
}

/// What is known about a failed buyer payout when it is counted (#1163).
#[derive(Debug, Clone, Copy)]
pub enum FailedPayout<'a> {
    /// LND's full record of the payment, attempts included: the live watcher.
    Observed(&'a PayoutFailure),
    /// Only what LND's payment lookup says: its failure reason when LND
    /// reports the payment failed, `None` when it reports no failure (an
    /// unknown or missing record). Reconciliation and a send RPC error.
    Lookup(Option<i32>),
    /// The payout failed before LND was asked to pay it.
    Unsent,
}

/// Whether a counted payout failure extends the order's no-route streak
/// (`orders.payout_no_route_streak`), which raises the routing fee cap of the
/// next attempt (#1163). Every other counted failure sets the streak back
/// to 0. This is the one place that decides which failures escalate the cap.
///
/// Today: every failure where LND found no route within the cap. An offline
/// payee does not count even though LND also reports it as
/// `FAILURE_REASON_NO_ROUTE` ([`PayoutFailure::class`]). A lookup carries no
/// attempts to tell an offline payee apart, so a no-route failure recovered
/// that way counts: dropping it would take the next attempt back to the
/// first cap after a real no-route failure, and a wrong guess costs one step
/// of a bounded escalation.
fn counts_toward_no_route_streak(failed: FailedPayout<'_>) -> bool {
    match failed {
        FailedPayout::Observed(failure) => failure.class() == FailureClass::NoRoute,
        FailedPayout::Lookup(reason) => {
            reason == Some(PaymentFailureReason::FailureReasonNoRoute as i32)
        }
        FailedPayout::Unsent => false,
    }
}

/// Why the payout failed, as the buyer is told in `payment-failed` (#1163).
///
/// Only what LND's full record shows. A lookup has no attempts: it reports
/// `FAILURE_REASON_NO_ROUTE` for an offline payee too, and "no route" would
/// keep that buyer from opening their wallet.
fn payment_failed_reason(failed: FailedPayout<'_>) -> Option<PaymentFailedReason> {
    match failed {
        FailedPayout::Observed(failure) => match failure.class() {
            FailureClass::PayeeUnreachable => Some(PaymentFailedReason::PayeeUnreachable),
            FailureClass::NoRoute => Some(PaymentFailedReason::NoRoute),
            FailureClass::Other => None,
        },
        FailedPayout::Lookup(_) | FailedPayout::Unsent => None,
    }
}

/// Whether a failed record a lookup returned (`record_ns`, its
/// [`crate::lightning::payment_record_created_ns`]) is this attempt's, given
/// the record the order's last release accounted for (`accounted_ns`,
/// [`crate::db::payout_failed_record_ns`]). A lookup by hash can return an
/// earlier attempt's failure: LND refuses an expired invoice before it
/// records a new attempt, so the old record is what it finds (CodeRabbit
/// review on #1167). Such a record must not raise the next cap or count in
/// the health window a second time.
///
/// LND replaces the record when it accepts a new payment for the hash, so
/// the same value is the same record, whatever the clocks say: the two
/// values are both LND's, compared for equality, and mostrod's clock takes no
/// part. Comparing the record's time with the claim's failed both ways: a
/// retry started in the second the old record resolved in took it as its
/// own, and an LND clock behind mostrod's made a fresh failure look old.
///
/// A record no release accounted for is this attempt's, also when it is in
/// fact older: a failure LND reached after reconciliation gave the payment up
/// as unknown was never counted with its reason. Without either value nothing
/// tells them apart, and the record is taken as this attempt's: that extends
/// the streak by one bounded step at most, where the opposite guess would
/// send a real no-route failure back to the first cap.
fn failure_is_this_attempts(record_ns: Option<i64>, accounted_ns: Option<i64>) -> bool {
    match (record_ns, accounted_ns) {
        (Some(record_ns), Some(accounted_ns)) => record_ns != accounted_ns,
        _ => true,
    }
}

/// The status a lookup gives *this* attempt: an earlier attempt's `Failed`
/// record ([`failure_is_this_attempts`]) is no record of this one, which LND
/// may still be about to register.
fn this_attempts_status(
    found: Option<PaymentStatus>,
    failure_is_this_attempts: bool,
) -> Option<PaymentStatus> {
    found.filter(|status| *status != PaymentStatus::Failed || failure_is_this_attempts)
}

/// [`failure_is_this_attempts`] for the failed record a lookup returned for
/// `order_id`. Read while the caller's claim is held or observed: only the
/// release of that claim writes the value, and the caller's own release is
/// guarded by it. On a failed read the caller keeps the claim, for
/// reconciliation to compare again: assuming a new failure could count the
/// same one twice.
async fn looked_up_failure_is_this_attempts(
    pool: &Pool<Sqlite>,
    order_id: uuid::Uuid,
    record_ns: Option<i64>,
) -> Result<bool, MostroError> {
    let accounted_ns = crate::db::payout_failed_record_ns(pool, order_id).await?;
    Ok(failure_is_this_attempts(record_ns, accounted_ns))
}

/// While our own Lightning node cannot pay (not synced to chain, or not
/// reachable — `ctx.lnd_sync()`), a payout failure is not the buyer's: it is
/// recorded without consuming a payment attempt and without notifying the
/// buyer, and `job_retry_failed_payments` pays the order once the node
/// recovers (#1063). Before this, three failed retries during an LND stall
/// sent the buyer an `add-invoice` for a payment that was never theirs to fix.
///
/// `attempt_started_at` is when the failed payment was sent (or claimed),
/// when known: a failure that arrives after LND recovered is still not
/// counted if payments were deferred at any moment since then.
fn payout_failure_is_ours(
    ctx: &AppContext,
    order_id: uuid::Uuid,
    attempt_started_at: Option<i64>,
) -> bool {
    let now = chrono::Utc::now().timestamp();
    let snapshot = ctx.lnd_sync().snapshot();
    let ours = match attempt_started_at {
        Some(started_at) => snapshot.deferred_since(started_at, now),
        None => snapshot.defers_outgoing_payments(now),
    };
    if ours {
        warn!(
            "Order id {order_id}: payout failed while LND is not synced to chain or not reachable; \
             not counting it as a payment attempt"
        );
    }
    ours
}

/// Record a payout failure that happened while our node could not pay
/// ([`payout_failure_is_ours`]): retryable, no attempt counted.
async fn defer_failed_payout(ctx: &AppContext, order_id: uuid::Uuid) {
    if let Err(e) = defer_payout_durably(ctx.pool(), order_id).await {
        tracing::error!("Order id {order_id}: could not record the deferred payout: {e}");
    }
}

/// Run [`check_failure_retries`] for a payout that failed before it was
/// claimed, and surface bookkeeping failures instead of silently dropping
/// them. A failure while our own node cannot pay is deferred instead
/// ([`payout_failure_is_ours`]). A claimed payout goes through
/// [`fail_claimed_payout`].
async fn check_failure_retries_or_log(
    ctx: &AppContext,
    order: &Order,
    request_id: Option<u64>,
    attempt_started_at: Option<i64>,
    failed: FailedPayout<'_>,
) {
    if payout_failure_is_ours(ctx, order.id, attempt_started_at) {
        defer_failed_payout(ctx, order.id).await;
        return;
    }
    match check_failure_retries(ctx, order, request_id, failed).await {
        Ok(failed_payment) => {
            info!(
                "Order id {} has {} failed payments retries",
                failed_payment.id, failed_payment.payment_attempts
            );
        }
        Err(e) => {
            warn!(
                "Order id {}: check_failure_retries failed: {:?}",
                order.id, e
            );
        }
    }
}

/// Release a failed payout's claim and record the failure (#1163).
///
/// Counted failures go through [`crate::db::record_counted_payout_failure`],
/// one write guarded by the claim (`payout_hash`, `claimed_at`) that releases
/// it and stores `payment_attempts` and the no-route streak together: no
/// retry can start, and no replacement invoice be accepted, with the state of
/// the previous attempt. A failure while our own node cannot pay releases
/// the claim and is deferred, uncounted ([`payout_failure_is_ours`]).
/// Both store `failed_record_ns`, LND's record of the failure when there is
/// one, as the one accounted for ([`failure_is_this_attempts`]).
///
/// Returns whether this caller still owned the claim; only then is the
/// failure recorded and the buyer notified, so a stale watcher never touches
/// a newer payout's retry state. A database error is returned as such, not
/// as a lost claim, so reconciliation reports it instead of succeeding with
/// the marker still set.
#[allow(clippy::too_many_arguments)]
async fn fail_claimed_payout(
    ctx: &AppContext,
    order_id: uuid::Uuid,
    payout_hash: &str,
    claimed_at: Option<i64>,
    request_id: Option<u64>,
    attempt_started_at: Option<i64>,
    failed: FailedPayout<'_>,
    failed_record_ns: Option<i64>,
) -> Result<bool, MostroError> {
    let pool = ctx.pool();
    if payout_failure_is_ours(ctx, order_id, attempt_started_at) {
        let owned = crate::db::fail_order_payout_of_record(
            pool,
            order_id,
            payout_hash,
            claimed_at,
            failed_record_ns,
        )
        .await?;
        if owned {
            defer_failed_payout(ctx, order_id).await;
        }
        return Ok(owned);
    }
    let retries_number = ctx.settings().lightning.payment_attempts as i64;
    let Some(counted) = crate::db::record_counted_payout_failure(
        pool,
        order_id,
        payout_hash,
        claimed_at,
        retries_number,
        counts_toward_no_route_streak(failed),
        failed_record_ns,
    )
    .await?
    else {
        return Ok(false);
    };
    info!(
        "Order id {} has {} failed payments retries",
        order_id, counted.order.payment_attempts
    );
    if let Err(e) = notify_payout_failure(
        ctx,
        &counted.order,
        counted.is_first_failure,
        request_id,
        failed,
    )
    .await
    {
        warn!("Order id {order_id}: could not notify the buyer of the failed payout: {e:?}");
    }
    Ok(true)
}

/// The watcher's bookkeeping for a payout LND reports `Failed`: log why,
/// then release the claim and count the failure with LND's full record of
/// it ([`fail_claimed_payout`]). Returns whether this watcher still owned
/// the claim.
#[allow(clippy::too_many_arguments)]
async fn on_watched_payout_failure(
    ctx: &AppContext,
    order_id: uuid::Uuid,
    payment: &Payment,
    payout_hash: &str,
    claimed_at: i64,
    fee_cap: i64,
    request_id: Option<u64>,
    send_started_at: i64,
) -> bool {
    let failure = PayoutFailure::from_payment(payment, fee_cap);
    warn!(
        "Order Id {}: Invoice with hash: {} has failed: {}",
        order_id, payment.payment_hash, failure
    );
    let owned = fail_claimed_payout(
        ctx,
        order_id,
        payout_hash,
        Some(claimed_at),
        request_id,
        Some(send_started_at),
        FailedPayout::Observed(&failure),
        crate::lightning::payment_record_created_ns(payment),
    )
    .await
    .unwrap_or_else(|e| {
        // The claim stays set: reconciliation resolves it by hash.
        warn!("Order id {order_id}: could not record the failed payout of hash {payout_hash}: {e}");
        false
    });
    if owned {
        // Counted once, by whoever wins the guarded release.
        let side = crate::lightning::failure::failure_side(payment);
        let attempt = ctx.health_stats().record_payout_failure(
            chrono::Utc::now().timestamp(),
            order_id,
            crate::app::health::stats::failure_reason_key(payment.failure_reason),
            side,
        );
        // No route before any HTLC went out: probe the invoice's route hints
        // off this path, in case only the payee's last channel is missing
        // (#1168).
        if crate::lightning::reachability::probes_no_route(payment, side) {
            crate::lightning::reachability::spawn_no_route_probe(
                ctx.health_stats().clone(),
                order_id,
                attempt,
                payment.payment_request.clone(),
                crate::lightning::reachability::PayoutLimits {
                    amount_sat: payment.value_sat,
                    // The same constraints `send_payment` sent it under:
                    // this attempt's cap, escalated after no-route (#1163).
                    fee_cap_sat: fee_cap,
                    cltv_limit: crate::lightning::ceiling::CLTV_CEILING_REFUSAL.probe_ceiling(
                        crate::lightning::payment_cltv_limit_blocks(
                            ctx.settings().lightning.payment_cltv_limit,
                            ctx.settings().lightning.max_final_cltv_expiry_delta,
                        ),
                    ),
                },
            );
        }
    }
    owned
}

/// Count a failed payout of `order` (no claim held: it failed before the
/// send), store it, and notify the buyer.
///
/// Also extends or resets the no-route streak
/// ([`counts_toward_no_route_streak`]).
pub async fn check_failure_retries(
    ctx: &AppContext,
    order: &Order,
    request_id: Option<u64>,
    failed: FailedPayout<'_>,
) -> Result<Order, MostroError> {
    let mut order = order.clone();

    let pool = ctx.pool();

    // Get max number of retries
    let retries_number = ctx.settings().lightning.payment_attempts as i64;

    let is_first_failure = order.payment_attempts == 0;

    // Count payment retries up to limit
    order.count_failed_payment(retries_number);

    // Persist before anything that can fail. The flag is what keeps a settled
    // order selectable by `find_failed_payment`, so it must not depend on the
    // notification path below succeeding: resolving the buyer pubkey, and the
    // three payload checks in the retries-exhausted branch, all return early.
    // An order reaching here with an unusable buyer key would otherwise end up
    // with neither the flag nor a payout marker — invisible to every recovery
    // job, exactly the state this bookkeeping exists to prevent. Writing first
    // also means the buyer is never told about a failure that was not stored.
    //
    // Only the payment-retry fields, to avoid overwriting fields modified by
    // concurrent processes (dev_fee_paid, dev_fee_payment_hash, status, etc.)
    sqlx::query(
        "UPDATE orders SET failed_payment = ?, payment_attempts = ?, \
         payout_no_route_streak = CASE WHEN ? THEN payout_no_route_streak + 1 ELSE 0 END \
         WHERE id = ?",
    )
    .bind(order.failed_payment)
    .bind(order.payment_attempts)
    .bind(counts_toward_no_route_streak(failed))
    .bind(order.id)
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    notify_payout_failure(ctx, &order, is_first_failure, request_id, failed).await?;
    Ok(order)
}

/// Tell the buyer about a counted payout failure of `order` (with the
/// failure already counted): `payment-failed` on the first one, with the
/// reason when it is known ([`payment_failed_reason`]), and `add-invoice`
/// once the retries are exhausted.
async fn notify_payout_failure(
    ctx: &AppContext,
    order: &Order,
    is_first_failure: bool,
    request_id: Option<u64>,
    failed: FailedPayout<'_>,
) -> Result<(), MostroError> {
    let ln_settings = &ctx.settings().lightning;
    let retries_number = ln_settings.payment_attempts as i64;
    let buyer_pubkey = order.get_buyer_pubkey().map_err(MostroInternalErr)?;

    // Only send notification on first failure
    if is_first_failure {
        // Create payment failed payload with retry configuration
        let retry = PaymentFailedInfo::new(
            ln_settings.payment_attempts.saturating_sub(1),
            ln_settings.payment_retries_interval,
        );
        let payment_failed_info = match payment_failed_reason(failed) {
            Some(reason) => retry.with_reason(reason),
            None => retry,
        };

        enqueue_order_msg(
            request_id,
            Some(order.id),
            Action::PaymentFailed,
            Some(Payload::PaymentFailed(payment_failed_info)),
            buyer_pubkey,
            None,
        )
        .await;
    } else if order.payment_attempts >= retries_number {
        // Clone order
        let mut order_payment_failed = order.clone();
        // Update amount notified to the buyer (only Mostro fee, not dev fee)
        order_payment_failed.amount = order_payment_failed.amount.saturating_sub(order.fee);
        if order_payment_failed.amount <= 0 {
            return Err(MostroCantDo(CantDoReason::InvalidAmount));
        }
        // Check errors
        if mostro_core::order::Kind::from_str(&order.kind).is_err() {
            return Err(MostroCantDo(CantDoReason::InvalidOrderKind));
        }
        // Check status
        if order_payment_failed.get_order_status().is_err() {
            return Err(MostroInternalErr(ServiceError::InvalidOrderStatus));
        }

        // Send message to buyer indicating payment failed
        enqueue_order_msg(
            request_id,
            Some(order.id),
            Action::AddInvoice,
            Some(Payload::Order(SmallOrder::from(
                order_payment_failed.clone(),
            ))),
            buyer_pubkey,
            None,
        )
        .await;
    }
    Ok(())
}

/// Escalation step of the next buyer payout
/// ([`crate::lightning::routing_fee_cap_for_attempt`]): one more than the
/// order's consecutive no-route failures (#1163). A new invoice from the
/// buyer sets the streak back to 0, so it restarts the escalation: it may be
/// another wallet, behind other routes, and nothing says the old one's fee
/// problem carries over.
fn escalation_step(no_route_streak: i64) -> u32 {
    u32::try_from(no_route_streak)
        .unwrap_or(0)
        .saturating_add(1)
}

/// Routing fee cap, in sats, for the next payout of `amount` sats to the
/// buyer of `order_id`, after `streak` consecutive no-route failures
/// ([`escalation_step`]). Dispatch takes `streak` from the claim itself
/// ([`crate::db::claim_buyer_payout`]). Bond payouts and the dev fee never
/// escalate: they keep [`crate::lightning::routing_fee_cap_sats`].
fn buyer_payout_fee_cap_for_streak(
    ctx: &AppContext,
    order_id: uuid::Uuid,
    amount: i64,
    streak: i64,
) -> i64 {
    let attempt = escalation_step(streak);
    let cap =
        crate::lightning::routing_fee_cap_for_attempt(amount, &ctx.settings().mostro, attempt);
    if attempt > 1 {
        info!(
            "Order {order_id}: payout after {streak} consecutive no-route failure(s); routing fee cap raised to {cap} sats"
        );
    }
    cap
}

/// [`buyer_payout_fee_cap_for_streak`] with the streak read from the order,
/// for tests.
#[cfg(test)]
async fn buyer_payout_fee_cap(ctx: &AppContext, order_id: uuid::Uuid, amount: i64) -> i64 {
    let streak = crate::db::payout_no_route_streak(ctx.pool(), order_id)
        .await
        .unwrap()
        .unwrap_or(0);
    buyer_payout_fee_cap_for_streak(ctx, order_id, amount, streak)
}

/// The LND call that sends a buyer payout, behind a trait so a test can see
/// the routing fee cap that reaches it.
pub(crate) trait PayoutSender {
    /// Pay `payment_request` with the routing fee capped at `max_fee` sats.
    async fn send_buyer_payout(
        &mut self,
        payment_request: &str,
        amount: i64,
        max_fee: i64,
        listener: Sender<PaymentMessage>,
    ) -> Result<(), MostroError>;
}

impl PayoutSender for LndConnector {
    async fn send_buyer_payout(
        &mut self,
        payment_request: &str,
        amount: i64,
        max_fee: i64,
        listener: Sender<PaymentMessage>,
    ) -> Result<(), MostroError> {
        self.send_payment_with_fee_cap(payment_request, amount, max_fee, listener)
            .await
    }
}

/// A buyer payout's routing fee cap, chosen once
/// ([`buyer_payout_fee_cap_for_streak`]), and the send that hands it to LND.
/// The dispatch path logs `fee_cap` on a failure and on a success, and sends
/// with [`BuyerPayoutSend::send`], so all of them show the same value.
struct BuyerPayoutSend {
    fee_cap: i64,
}

impl BuyerPayoutSend {
    fn prepare(ctx: &AppContext, order_id: uuid::Uuid, amount: i64, streak: i64) -> Self {
        Self {
            fee_cap: buyer_payout_fee_cap_for_streak(ctx, order_id, amount, streak),
        }
    }

    async fn send<S: PayoutSender>(
        &self,
        sender: &mut S,
        payment_request: &str,
        amount: i64,
        listener: Sender<PaymentMessage>,
    ) -> Result<(), MostroError> {
        sender
            .send_buyer_payout(payment_request, amount, self.fee_cap, listener)
            .await
    }
}

/// Handles the release action for an order, managing the release of funds and subsequent order flow.
///
/// This function is responsible for processing the release of funds in a trade, which is a critical
/// step in the order lifecycle. It verifies the seller's identity, manages the settlement of hold
/// invoices, and coordinates the creation of child orders for range orders. The function also
/// handles notifications to both buyer and seller about the release status.
///
/// # Arguments
///
/// * `ctx` - Application context containing the database pool and other dependencies
/// * `msg` - The message containing the release request and associated metadata
/// * `event` - The unwrapped gift event containing the seller's signature and verification data
/// * `my_keys` - The Mostro node's keys used for signing events and messages
/// * `escrow` - Escrow backend used to settle the held funds (Lightning
///   hold-invoice pass-through today; see `crate::escrow`)
///
/// # Returns
///
/// Returns a `Result<(), MostroError>` where:
/// * `Ok(())` indicates successful release of funds and order processing
/// * `Err(MostroError)` indicates an error occurred during the process
///
/// # Flow
///
/// 1. Validates the request:
///    - Verifies the seller's identity matches the order
///    - Checks if the order status allows for release
///
/// 2. Processes the release:
///    - Settles the seller's hold invoice
///    - Updates the order status to SettledHoldInvoice
///    - Notifies the buyer about the release
///
/// 3. Handles child orders (for range orders):
///    - Creates and processes child orders if applicable
///    - Sends notifications to next traders in the sequence
///
/// 4. Sends notifications:
///    - Notifies seller about hold invoice settlement
///    - Requests rating from seller
///    - Initiates payment to buyer
///
/// # Errors
///
/// This function may return the following errors:
/// * `MostroCantDo(CantDoReason::InvalidPeer)` - If the seller's identity doesn't match
/// * `MostroCantDo(CantDoReason::NotAllowedByStatus)` - If the order status doesn't allow release
/// * `MostroInternalErr(ServiceError::DbAccessError)` - If database operations fail
/// * `MostroInternalErr(ServiceError::NostrError)` - If there are issues with Nostr operations
/// * `MostroInternalErr(ServiceError::InvoiceInvalidError)` - If there are issues with the invoice
///
/// # Security Considerations
///
/// * Only the seller can release funds for their order
/// * The seller's identity is verified through the event signature
/// * Hold invoices are settled only after proper verification
pub async fn release_action(
    ctx: &AppContext,
    msg: Message,
    event: &UnwrappedMessage,
    my_keys: &Keys,
    escrow: &mut dyn EscrowBackend,
) -> Result<(), MostroError> {
    let pool = ctx.pool();
    // Get request id
    let request_id = msg.get_inner_message_kind().request_id;
    // Get order
    let mut order = get_order(&msg, pool).await?;
    // Get seller pubkey hex
    let seller_pubkey = order.get_seller_pubkey().map_err(MostroInternalErr)?;
    // We send a message to buyer indicating seller released funds
    let buyer_pubkey = order.get_buyer_pubkey().map_err(MostroInternalErr)?;

    // Check if the pubkey is the seller pubkey - Only the seller can release funds
    if seller_pubkey != event.sender {
        return Err(MostroCantDo(CantDoReason::InvalidPeer));
    }

    // Check if order is in status fiat sent or dispute
    if order.check_status(Status::FiatSent).is_err() && order.check_status(Status::Dispute).is_err()
    {
        return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
    }

    // Get next trade key
    let next_trade = msg
        .get_inner_message_kind()
        .get_next_trade_key()
        .map_err(MostroInternalErr)?;

    // Ask LND how long the maker bond can back a remainder before the escrow
    // settles, not after: between the settlement and `do_payment` the order
    // has no failed-payment flag and no payout marker, so neither payout
    // recovery job finds it if the daemon stops there.
    let bond_deadline = match range_remainder(&order) {
        Some(_) => range_maker_bond_deadline(pool, &order, Timestamp::now().as_secs() as i64).await,
        None => None,
    };

    // Settle seller hold invoice
    settle_seller_hold_invoice(event, escrow, Action::Released, false, &order).await?;
    // Update order event with status SettledHoldInvoice
    order = update_order_event(my_keys, Status::SettledHoldInvoice, &order)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::NostrError(e.to_string())))?;

    // Persist the status change to DB before calling do_payment.
    // do_payment spawns async tasks that capture an Order copy; without this
    // explicit write the settled-hold-invoice status only lived in memory and
    // was persisted as a side-effect of the full-row writes in
    // check_failure_retries / payment_success (now replaced by targeted updates).
    let result = sqlx::query(
        "UPDATE orders SET status = ?, event_id = ?, hold_settled_at = ? \
             WHERE id = ? AND status IN (?, ?)",
    )
    .bind(&order.status)
    .bind(&order.event_id)
    .bind(chrono::Utc::now().timestamp())
    .bind(order.id)
    .bind(Status::FiatSent.to_string())
    .bind(Status::Dispute.to_string())
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    if result.rows_affected() == 0 {
        tracing::warn!(
            "Order {} not transitioned to settled-hold-invoice: status changed concurrently",
            order.id
        );
        return Ok(());
    }

    // If there was an active dispute on this order, close it since the seller
    // released the funds, resolving the situation. `Released`, not `Settled`:
    // the outcome is the same for the buyer, but `Settled` is what a solver's
    // `admin-settle` writes, and keeping the two apart is what lets anyone
    // reading the dispute tell a trade the users resolved themselves from
    // one a solver decided.
    close_dispute_after_resolution(ctx, &order, DisputeStatus::Released, my_keys, "release").await;

    enqueue_order_msg(
        None,
        Some(order.id),
        Action::Released,
        None,
        buyer_pubkey,
        None,
    )
    .await;

    // Handle child order for range orders. A spawned remainder means the
    // range continues, so the maker stays committed and its bond stays
    // `Locked`. No remainder means the range is fully consumed (or this was
    // a fixed-amount order) — resolve the maker bond at close (Phase 6
    // settle-at-close, or the Phase 5 release for a non-range maker bond).
    match get_child_order(ctx, order.clone(), my_keys, bond_deadline).await {
        Ok((Some(child_order), Some(event))) => {
            let child_order_id = child_order.id;
            // The hold invoice is already settled at this point, so a child
            // failure must never abort the release: skip the remainder,
            // resolve the maker bond and continue to the buyer payout. The
            // child order is persisted before its event is published so a
            // persistence failure never leaves a ghost order on the book.
            match handle_child_order(child_order, &order, next_trade, ctx.pool(), request_id).await
            {
                Ok(()) => {
                    let client = ctx.nostr_client();
                    // A per-relay rejection resolves to `Ok` with the
                    // refusing relays in `output.failed`; both that and a
                    // full send error leave the book divergent somewhere,
                    // so queue the child for the reconciler.
                    match client.send_event(&event).await {
                        Ok(output) if output.failed.is_empty() => {}
                        Ok(output) => {
                            tracing::warn!(
                                "child order event rejected by {} relay(s) for order id: {}: {:?}; queued for republish by the orderbook reconciler",
                                output.failed.len(),
                                child_order_id,
                                output.failed
                            );
                            mark_orderbook_publish_failed(child_order_id);
                        }
                        Err(_) => {
                            tracing::warn!("Failed sending child order event for order id: {}; queued for republish by the orderbook reconciler", child_order_id);
                            mark_orderbook_publish_failed(child_order_id);
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        order_id = %order.id,
                        error = %e,
                        "handle_child_order failed (e.g. Release without NextTrade); skipping remainder, resolving maker bond and continuing with buyer payout"
                    );
                    bond::resolve_range_maker_bond_at_close_or_warn(pool, &order, "release_action")
                        .await;
                }
            }
        }
        Ok(_) => {
            bond::resolve_range_maker_bond_at_close_or_warn(pool, &order, "release_action").await;
        }
        Err(e) => {
            // `get_child_order` only *computes* the remainder (it neither
            // persists nor publishes a child), so on error no remainder
            // exists on the book — the range has effectively ended. Resolve
            // the maker bond at close rather than leaving it Locked until
            // the LND CLTV safety net. (mostro does not retry child-order
            // creation anywhere; the lost remainder is a pre-existing
            // limitation, logged here.)
            tracing::warn!(
                order_id = %order.id,
                error = %e,
                "get_child_order failed; resolving maker bond at close (no remainder was created)"
            );
            bond::resolve_range_maker_bond_at_close_or_warn(pool, &order, "release_action").await;
        }
    }

    // We send a HoldInvoicePaymentSettled message to seller, the client should
    // indicate *funds released* message to seller
    enqueue_order_msg(
        request_id,
        Some(order.id),
        Action::HoldInvoicePaymentSettled,
        None,
        seller_pubkey,
        None,
    )
    .await;

    // We send a message to seller indicating seller released funds
    enqueue_order_msg(
        None,
        Some(order.id),
        Action::Rate,
        None,
        seller_pubkey,
        None,
    )
    .await;

    // Phase 1/6: release the taker bond(s) on this slice. The maker bond is
    // handled by `resolve_range_maker_bond_at_close_or_warn` above — its
    // single HTLC may span a whole range, so releasing it here would
    // wrongly cancel a bond still committed to a continuing range. A failed
    // bond release is logged but does not block trade finalization.
    bond::release_taker_bonds_for_order_or_warn(pool, order.id, "release_action").await;

    // Finally we try to pay buyer's invoice
    let _ = do_payment(ctx, order, request_id).await;

    Ok(())
}

/// Helper function to handle buy order case in child order creation
fn handle_buy_child_order(
    child_order: &mut Order,
    order: &Order,
    normal_buyer_idkey: Option<String>,
) -> Result<(Option<String>, Option<i64>), MostroError> {
    let next_buyer_pubkey = order.next_trade_pubkey.clone().ok_or_else(|| {
        MostroInternalErr(ServiceError::UnexpectedError(
            "Next trade buyer pubkey is missing".to_string(),
        ))
    })?;

    child_order.buyer_pubkey = Some(next_buyer_pubkey.clone());
    child_order.trade_index_buyer = order.next_trade_index;
    child_order.creator_pubkey = next_buyer_pubkey.clone();
    // if user is in full privacy mode, use the next trade key
    // if user is in normal mode, use the master buyer pubkey
    match normal_buyer_idkey {
        Some(idkey) => {
            child_order.master_buyer_pubkey = Some(idkey);
        }
        None => {
            child_order.master_buyer_pubkey = Some(next_buyer_pubkey);
        }
    }

    Ok((
        child_order.buyer_pubkey.clone(),
        child_order.trade_index_buyer,
    ))
}

/// Helper function to handle sell order case in child order creation
fn handle_sell_child_order(
    child_order: &mut Order,
    next_trade: Option<(String, u32)>,
    normal_seller_idkey: Option<String>,
) -> Result<(Option<String>, Option<i64>), MostroError> {
    let (next_trade_pubkey, next_trade_index) = next_trade.ok_or_else(|| {
        MostroInternalErr(ServiceError::UnexpectedError(
            "Next trade seller pubkey is missing".to_string(),
        ))
    })?;

    let next_trade_pubkey = PublicKey::from_str(&next_trade_pubkey)
        .map_err(|_| MostroInternalErr(ServiceError::InvalidPubkey))?;

    child_order.seller_pubkey = Some(next_trade_pubkey.to_string());
    child_order.trade_index_seller = Some(next_trade_index as i64);
    child_order.creator_pubkey = next_trade_pubkey.to_string();
    // if user is in full privacy mode, use the next trade key as master seller pubkey
    // if user is in normal mode, use the master seller pubkey as master seller pubkey
    match normal_seller_idkey {
        Some(idkey) => {
            child_order.master_seller_pubkey = Some(idkey);
        }
        None => {
            child_order.master_seller_pubkey = Some(next_trade_pubkey.to_string());
        }
    }

    Ok((
        child_order.seller_pubkey.clone(),
        child_order.trade_index_seller,
    ))
}

/// Manages the creation and update of child orders in a range order sequence.
///
/// This function handles the creation and setup of child orders for range orders, which are orders
/// that can be split into multiple smaller orders. It manages assignment of pubkeys, sets up
/// trade indices, and handles notifications to the next trader in the sequence.
///
/// # Arguments
///
/// * `child_order` - The child order to be created/updated. This is a new order derived from the parent order.
/// * `order` - The parent order from which the child order is derived. Contains the original order details.
/// * `next_trade` - Optional tuple containing the next trader's information:
///   - First element: The public key of the next trader
///   - Second element: The trade index for the next trade
/// * `pool` - Database connection pool for storing the child order
/// * `request_id` - Optional request ID used for message queuing and tracking
///
/// # Returns
///
/// Returns a `Result<(), MostroError>` where:
/// * `Ok(())` indicates successful creation and setup of the child order
/// * `Err(MostroError)` indicates an error occurred during the process
///
/// # Flow
///
/// 1. Determines if users are in rating mode or full privacy mode
/// 2. Based on order type (buy/sell):
///    - For buy orders: Sets up buyer-specific fields and assigns buyer pubkey
///    - For sell orders: Sets up seller-specific fields and assigns seller pubkey
/// 3. Creates a new pending child order
/// 4. If next trade information is available:
///    - Enqueues a notification message to the next trader
/// 5. Stores the child order in the database
///
/// # Errors
///
/// This function may return the following errors:
/// * `MostroInternalErr(ServiceError::UnexpectedError)` - If the order type or creator is invalid
/// * `MostroInternalErr(ServiceError::DbAccessError)` - If database operations fail
/// * `MostroInternalErr(ServiceError::NostrError)` - If there are issues with Nostr operations
async fn handle_child_order(
    mut child_order: Order,
    order: &Order,
    next_trade: Option<(String, u32)>,
    pool: &Pool<Sqlite>,
    request_id: Option<u64>,
) -> Result<(), MostroError> {
    // Check if users are in rating mode or full privacy mode - if a key is Some the user in in normal mode
    // if a key is None the user is in full privacy mode
    let (normal_buyer_idkey, normal_seller_idkey) =
        order.is_full_privacy_order().map_err(|_| {
            MostroInternalErr(ServiceError::UnexpectedError(
                "Error creating order event".to_string(),
            ))
        })?;

    let (notification_pubkey, new_trade_index) = if order.is_buy_order().is_ok()
        && order.buyer_pubkey.as_ref() == Some(&order.creator_pubkey)
    {
        handle_buy_child_order(&mut child_order, order, normal_buyer_idkey)?
    } else if order.is_sell_order().is_ok()
        && order.seller_pubkey.as_ref() == Some(&order.creator_pubkey)
    {
        handle_sell_child_order(&mut child_order, next_trade, normal_seller_idkey)?
    } else {
        return Err(MostroInternalErr(ServiceError::UnexpectedError(
            "Invalid order type or creator".to_string(),
        )));
    };

    // Prepare new pending child order
    let new_order = child_order.as_new_order();

    // Validate the notification data before touching the database
    let Some(destination_pubkey) = notification_pubkey else {
        return Err(MostroInternalErr(ServiceError::UnexpectedError(
            "Next trade index or pubkey is missing - user cannot be notified".to_string(),
        )));
    };
    let destination_pubkey = PublicKey::from_str(&destination_pubkey)
        .map_err(|_| MostroInternalErr(ServiceError::NostrError("Invalid pubkey".to_string())))?;

    // Create the child order in database before queueing its notification,
    // so the queue never delivers a NewOrder message for a row that does
    // not exist (e.g. on a transient insert failure).
    child_order
        .create(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    enqueue_order_msg(
        request_id,
        new_order.id,
        Action::NewOrder,
        Some(Payload::Order(new_order)),
        destination_pubkey,
        new_trade_index,
    )
    .await;

    Ok(())
}

/// Dispatch the buyer payout for a settled-hold-invoice order.
///
/// `Ok(())` means the payout was *dispatched* (or a claim already exists),
/// not that it settled: everything up to and including the idempotency claim
/// runs inline — bounded work only — and the `send_payment` call itself runs
/// in a background task so a payment that never reaches a terminal state
/// (hold invoice, HTLC stuck in route) cannot freeze the event loop. The
/// task is bounded by [`PAYOUT_SEND_PAYMENT_TIMEOUT`]; on timeout the claim
/// marker is kept and `reconcile_inflight_payout` owns the outcome.
///
/// Lightning Addresses **and** bech32 LNURLs are resolved via
/// [`resolv_ln_address`] under the LNURL host policy. A non-empty `pr` must
/// decode as BOLT11 and pass [`validate_payout_invoice`] (chain match, final
/// CLTV bound, not already expired) before LND submission. *Every* pre-claim
/// failure — destination resolve, invoice decode, payout validation, LND
/// client setup, the claim write itself — goes through
/// [`check_failure_retries_or_log`] here before returning `Err`, so a settled
/// order is never left invisible to both recovery jobs (see
/// [`dispatch_payout`]). `send_payment` RPC errors and streamed
/// `PaymentStatus::Failed` updates bump the same retry bookkeeping from the
/// background task. Callers such as `release_action` ignore the result after
/// hold settlement — retries are driven by the failed-payment job.
pub async fn do_payment(
    ctx: &AppContext,
    order: Order,
    request_id: Option<u64>,
) -> Result<(), MostroError> {
    // Our own node cannot pay right now (#1063): do not even try. The order
    // is left where `job_retry_failed_payments` finds it once LND recovers,
    // with no attempt consumed and no notice to the buyer.
    if ctx
        .lnd_sync()
        .defers_outgoing_payments(chrono::Utc::now().timestamp())
    {
        warn!(
            "Order id {}: deferring the buyer payout, LND is not synced to chain or not reachable",
            order.id
        );
        // Our own node cannot pay, so this attempt never reached the payee
        // and an earlier payee failure no longer excuses the order. No
        // failure is counted: LND made none.
        ctx.health_stats().forget_failure_side(order.id);
        return defer_payout_durably(ctx.pool(), order.id).await;
    }
    // Single bookkeeping point for the pre-claim paths. An `Err` out of
    // `dispatch_payout` means the buyer was not paid *and* no payout marker
    // was left behind, so the order has to be marked `failed_payment` here:
    // otherwise it is selected by neither `find_failed_payment` (which needs
    // the flag) nor `find_inflight_payouts` (which needs the marker), and it
    // sits in settled-hold-invoice forever with the buyer never notified and
    // no retry ever attempted.
    match dispatch_payout(ctx, &order, request_id).await {
        Ok(()) => Ok(()),
        Err(e) => {
            // This attempt never reached the payee, so the side an earlier
            // failure left no longer describes the order's latest attempt
            // (CodeRabbit on #1169). No failure is counted: LND made none.
            ctx.health_stats().forget_failure_side(order.id);
            check_failure_retries_or_log(ctx, &order, request_id, None, FailedPayout::Unsent).await;
            Err(e)
        }
    }
}

/// Body of [`do_payment`]: the bounded inline work — resolve the payout
/// destination, connect to LND, persist the idempotency claim — and the spawn
/// of the background dispatch task. See [`do_payment`] for the contract this
/// implements.
///
/// **Every `Err` returned from here is treated as a payment failure** by
/// [`do_payment`], which runs [`check_failure_retries_or_log`] on it. That
/// holds exactly today — this function is only reached once the order itself
/// has been validated, so every error exit means "the buyer could not be
/// paid" — and centralizing it is what keeps the bookkeeping off the
/// individual `?` sites, where it was repeatedly forgotten. Keep it that way:
/// an error that is *not* a payment failure would burn a retry and send the
/// buyer a spurious `PaymentFailed`.
///
/// Two paths deliberately return `Ok(())` and so skip that bookkeeping: a
/// lost claim CAS (another payout is already in flight for this order), and
/// all post-claim work, which runs in the spawned task and does its own — the
/// task keeps or releases the claim marker, and `reconcile_inflight_payout`
/// owns whatever it leaves behind.
async fn dispatch_payout(
    ctx: &AppContext,
    order: &Order,
    request_id: Option<u64>,
) -> Result<(), MostroError> {
    let payment_request = match order.buyer_invoice.as_ref() {
        Some(req) => req.to_string(),
        _ => return Err(MostroInternalErr(ServiceError::InvoiceInvalidError)),
    };

    let ln_addr = LightningAddress::from_str(&payment_request);
    // Calculate buyer's portion after subtracting only the Mostro fee
    // Dev fee is NOT charged to buyer - it's paid by mostrod from its earnings
    let amount = (order.amount as u64).saturating_sub(order.fee as u64);
    if amount == 0 {
        return Err(MostroInternalErr(ServiceError::InvoiceInvalidError));
    }
    // `is_valid_invoice` accepts a Lightning Address *and* an encoded LNURL, so
    // both have to be resolved to a BOLT11 invoice here. An unresolved LNURL
    // reaches `send_payment`, fails to decode and burns the retry budget
    // instead of ever paying the buyer.
    let payout_destination = match &ln_addr {
        Ok(addr) => Some(addr.to_string()),
        Err(_) if LnUrl::from_str(&payment_request).is_ok() => Some(payment_request.clone()),
        Err(_) => None,
    };

    let payment_request = match payout_destination {
        // Resolving a payout destination is a network round-trip to a host the
        // buyer chose. When it yields no usable invoice — forbidden host (SSRF
        // policy), unreachable, LNURL-level ERROR, malformed or unpayable `pr`
        // — that is a payment failure and gets the same bookkeeping as a failed
        // `send_payment`: the `Err` returns to `do_payment`, which marks the
        // order and notifies the buyer.
        Some(destination) => match resolv_ln_address(&destination, amount, None).await {
            Ok(pr) if !pr.is_empty() => match decode_invoice(&pr) {
                // The LNURL server picked this invoice, not the buyer, so it
                // never went through `validate_invoice`. Apply the payout rules
                // before handing it to LND.
                Ok(invoice) => match validate_payout_invoice(&invoice) {
                    Ok(()) => pr,
                    Err(e) => {
                        warn!(
                            "Order id {}: payout address returned unpayable invoice: {:?}",
                            order.id, e
                        );
                        return Err(e);
                    }
                },
                Err(e) => {
                    warn!(
                        "Order id {}: payout address returned malformed invoice: {:?}",
                        order.id, e
                    );
                    return Err(MostroInternalErr(ServiceError::LnAddressParseError));
                }
            },
            outcome => {
                match outcome {
                    Err(e) => warn!(
                        "Order id {}: could not resolve payout address: {:?}",
                        order.id, e
                    ),
                    _ => warn!("Order id {}: payout address returned no invoice", order.id),
                }
                return Err(MostroInternalErr(ServiceError::LnAddressParseError));
            }
        },
        None => payment_request,
    };

    // Resolve the buyer pubkey *before* claiming: a malformed order fails
    // here without a claim, so no marker is ever left set for a payout that
    // was never dispatched.
    let buyer_pubkey = order.get_buyer_pubkey().map_err(MostroInternalErr)?;

    // Connect to LND *before* claiming: if the connection fails, `?` returns
    // here without a claim, so a transient connect blip never leaves a marker
    // set with no payment behind it.
    let mut ln_client_payment = LndConnector::new().await?;

    // Idempotency claim: persist the payout invoice's `payment_hash` (and the
    // claim timestamp) immediately before dispatch. While the marker is set,
    // `find_failed_payment` skips this order and `pay_new_invoice` rejects
    // invoice swaps, so no second payout can be dispatched for the same settled
    // escrow. This CAS also loses to a concurrent claim (two scheduler ticks
    // racing) — only the winner pays. Cleared on a confirmed-terminal outcome or
    // by reconciliation; the timestamp keeps reconciliation from acting on this
    // payout until LND has surely registered it (closing the reconcile-vs-send
    // race). The dispatch task re-validates and refreshes this claim
    // (`touch_order_payout_claim`) after its semaphore wait, so the window
    // between the (refreshed) claim and LND registering the payment is only
    // the send call itself even when the task queued behind a backlog.
    let payout_hash = decode_invoice(&payment_request)
        .map(|inv| bytes_to_string(inv.payment_hash().as_ref()))
        .map_err(|_| MostroInternalErr(ServiceError::InvoiceInvalidError))?;
    // Destination of this payout, for the per-destination arm of the slot
    // gate below. `get_payee_pub_key` recovers the key from the signature
    // when the invoice omits the `n` field, so this is always available, and
    // it is hex-encoded to match the pubkeys LND reports on route hops.
    let payout_destination_pubkey = decode_invoice(&payment_request)
        .map(|inv| inv.get_payee_pub_key().to_string())
        .map_err(|_| MostroInternalErr(ServiceError::InvoiceInvalidError))?;
    let Some(claim) = crate::db::claim_buyer_payout(ctx.pool(), order.id, &payout_hash).await?
    else {
        warn!(
            "Order {}: a payout is already in flight (or status changed); skipping duplicate send_payment",
            order.id
        );
        return Ok(());
    };
    let payout_claimed_at = claim.claimed_at;

    // The cap this attempt is sent with, from the streak the claim returned,
    // so the success and failure logs show the value LND enforced.
    let payout_send = BuyerPayoutSend::prepare(ctx, order.id, amount as i64, claim.no_route_streak);
    let fee_cap = payout_send.fee_cap;

    // Get Mostro keys from context
    let my_keys = ctx.keys().clone();

    // Clone ctx and the order for the background task
    let ctx = ctx.clone();
    let order = order.clone();

    // From here on the payout runs OFF the event loop: `send_payment` waits
    // for LND's payment stream to reach a terminal state, which a locked-in
    // but unresolved HTLC (hold invoice, HTLC stuck in route) can delay
    // indefinitely — awaiting it inline froze the whole daemon. The claim
    // persisted above is what makes backgrounding safe: whatever happens to
    // this task (RPC error, timeout, process restart), reconciliation can
    // always finish or fail the payout by hash, so it is never lost or paid
    // twice.
    tokio::spawn(async move {
        // The claim token; refreshed by every successful touch below.
        let mut payout_claimed_at = payout_claimed_at;

        // Slot gate, BEFORE the dispatch semaphore. The semaphore bounds
        // how many sends run at once, but a send returns after
        // PAYOUT_SEND_PAYMENT_TIMEOUT while the HTLC it created stays
        // locked in — a payee that never settles keeps it, and the slot
        // behind it, until the CLTV expires. So the semaphore alone cannot
        // stop unresolved payouts from accumulating until the node runs
        // out of HTLC slots.
        //
        // Two ceilings, and the per-destination one does the real work:
        // holding an HTLC requires controlling the node that receives it,
        // so the HTLCs an abusive payee refuses to settle all share a
        // destination. That makes a handful of unresolved payments to one
        // pubkey a far sharper signal than a large node-wide total, and it
        // prices the attack in funded channels — a new destination node per
        // `max_inflight_payouts_per_destination` held HTLCs. The node-wide
        // cap stays as a backstop for congestion with no single culprit.
        //
        // Wait rather than fail: the claim is durable and heartbeated, so a
        // gated payout is delayed, not lost, and it goes out by itself once
        // the node has room. Failing here would burn the buyer's retry budget
        // over a condition they did not cause.
        //
        // The wait happens WITHOUT a dispatch permit. A gated payout can
        // wait for as long as the held HTLCs take to expire; holding a
        // permit through that would let one payee sitting at its cap park
        // every permit with a few more cheap trades to itself, and no
        // payout to anyone else would leave the node.
        //
        // The count comes from LND plus what this process has already
        // booked (`claim_payout_slot`): LND alone is a snapshot, and every
        // task reading the same snapshot would pass together; the payout
        // rows are never counted, because a row is claimed before its send
        // and a backlog would gate itself into a standstill.
        //
        // A node that cannot answer — or does not answer within
        // PAYOUT_INFLIGHT_COUNT_TIMEOUT — is not a reason to strand a
        // payout, so the gate fails open, the same call the duplicate guard
        // in `send_payment` makes for the same reason.
        let caps = PayoutCaps::from_settings(&ctx.settings().lightning);
        // While the gate holds the payout, the health event knows whose side
        // holds it (#1168): the payee's when the per-destination cap is
        // reached by payouts already past our node, ours otherwise.
        let mut gate_hold: Option<crate::app::health::stats::GateHold> = None;
        let mut reservation = loop {
            let held = match claim_payout_slot(
                &mut ln_client_payment,
                &payout_destination_pubkey,
                caps,
            )
            .await
            {
                Ok(SlotVerdict::Reserved(reservation)) => break Some(reservation),
                Ok(SlotVerdict::Held { counted, reason }) => {
                    let side = gate_side(counted, reason, caps);
                    match &gate_hold {
                        Some(hold) => hold.set_side(side),
                        None => {
                            gate_hold = Some(ctx.health_stats().hold_at_gate(
                                order.id,
                                &payout_hash,
                                side,
                            ))
                        }
                    }
                    (counted, reason)
                }
                Err(e) => {
                    warn!(
                        "Order {}: in-flight payout count unavailable ({e}); dispatching hash {} without the slot gate",
                        order.id, payout_hash
                    );
                    break None;
                }
            };
            match held {
                (counted, PayoutGateReason::Destination) => warn!(
                    "Order {}: {} payments already in flight to {} (cap {}); holding payout of hash {} — a destination sitting on unresolved HTLCs is not settling them",
                    order.id,
                    counted.to_destination,
                    payout_destination_pubkey,
                    caps.per_destination,
                    payout_hash
                ),
                (counted, PayoutGateReason::Total) => warn!(
                    "Order {}: {} payments already in flight node-wide (cap {}); holding payout of hash {} until the node has room",
                    order.id, counted.total, caps.total, payout_hash
                ),
            }
            tokio::time::sleep(PAYOUT_QUEUE_HEARTBEAT).await;
            match heartbeat_payout_claim(&ctx, order.id, &payout_hash, payout_claimed_at).await {
                ClaimHeartbeat::Refreshed(refreshed_at) => payout_claimed_at = refreshed_at,
                ClaimHeartbeat::Lost => {
                    warn!(
                        "Order {}: payout claim was re-armed or replaced while gated; dropping stale dispatch of hash {}",
                        order.id, payout_hash
                    );
                    return;
                }
                ClaimHeartbeat::Unwritable(e) => {
                    warn!(
                        "Order {}: could not heartbeat payout claim while gated ({e}); dropping dispatch of hash {} — reconciliation will resolve the kept marker",
                        order.id, payout_hash
                    );
                    return;
                }
            }
        };
        drop(gate_hold);

        // Bound concurrent sends (see PAYOUT_DISPATCH_SEMAPHORE). While
        // queued, heartbeat the claim: re-validate and re-stamp it every
        // PAYOUT_QUEUE_HEARTBEAT so it never ages past the reconcile grace
        // window — without this, reconciliation would treat a queued-but-
        // never-sent payout as failed, burning the buyer's retry budget for
        // a payment that was never attempted. The acquire future is pinned
        // OUTSIDE the loop so the task keeps its FIFO position in the
        // semaphore queue across heartbeats. The semaphore is static and
        // never closed, so acquire() only errs if it were closed; proceeding
        // unpermitted in that impossible case beats silently dropping a
        // claimed payout. The permit is then held for the send and the
        // RPC-error reconcile via RAII — the watcher is a sibling task and
        // finishes its bookkeeping outside the bound. The slot reservation
        // booked above is held through this wait on purpose: it is what
        // keeps the gate honest for the tasks behind this one.
        let acquire = PAYOUT_DISPATCH_SEMAPHORE.acquire();
        tokio::pin!(acquire);
        let _permit = loop {
            tokio::select! {
                permit = &mut acquire => break permit,
                _ = tokio::time::sleep(PAYOUT_QUEUE_HEARTBEAT) => {
                    match heartbeat_payout_claim(&ctx, order.id, &payout_hash, payout_claimed_at).await {
                        ClaimHeartbeat::Refreshed(refreshed_at) => payout_claimed_at = refreshed_at,
                        ClaimHeartbeat::Lost => {
                            warn!(
                                "Order {}: payout claim was re-armed or replaced while queued; dropping stale dispatch of hash {}",
                                order.id, payout_hash
                            );
                            return;
                        }
                        ClaimHeartbeat::Unwritable(e) => {
                            warn!(
                                "Order {}: could not heartbeat payout claim while queued ({e}); dropping dispatch of hash {} — reconciliation will resolve the kept marker",
                                order.id, payout_hash
                            );
                            return;
                        }
                    }
                }
            }
        };

        // Final re-validation now that the queue wait is over, refreshing
        // the timestamp in the same CAS (the last heartbeat may be up to a
        // full PAYOUT_QUEUE_HEARTBEAT old). If reconciliation re-armed the
        // claim while this task queued (the buyer may already have supplied
        // a fresh invoice under a different hash), a newer payout owns the
        // order and this invoice must NOT be sent. On a DB error, dropping
        // the send is also the safe direction: the kept marker is
        // recoverable by reconciliation, a blind send is not. The refreshed
        // timestamp is the claim token from here on — it restarts the
        // reconcile grace clock and invalidates any pre-touch snapshot a
        // reconciler already holds.
        payout_claimed_at = match crate::db::touch_order_payout_claim(
            ctx.pool(),
            order.id,
            &payout_hash,
            Some(payout_claimed_at),
        )
        .await
        {
            Ok(Some(refreshed_at)) => refreshed_at,
            Ok(None) => {
                warn!(
                    "Order {}: payout claim was re-armed or replaced while queued; dropping stale dispatch of hash {}",
                    order.id, payout_hash
                );
                return;
            }
            Err(e) => {
                warn!(
                    "Order {}: could not re-validate payout claim after queue ({e}); dropping dispatch of hash {} — reconciliation will resolve the kept marker",
                    order.id, payout_hash
                );
                return;
            }
        };

        // The waits above can be long: if our node stopped being able to
        // pay meanwhile, give the claim back as deferred instead of sending.
        if defer_after_wait(&ctx, order.id, &payout_hash, payout_claimed_at).await {
            return;
        }
        let send_started_at = chrono::Utc::now().timestamp();

        let (tx, mut rx) = channel::<PaymentMessage>(100);

        // Start the status watcher BEFORE `send_payment` and run them
        // concurrently: `send_payment` forwards every LND update through `tx`
        // and blocks when the channel fills, so a watcher started only after
        // it returns could deadlock the payment on a chatty stream. The
        // watcher ends on its own when `tx` drops (send_payment returned or
        // its future was dropped by the timeout).
        let watcher = {
            let ctx = ctx.clone();
            let payout_hash = payout_hash.clone();
            let mut order = order.clone();
            // Stands in for the invoice in the payout proof if LND's own
            // record of the payment carries none.
            let dispatched_invoice = payment_request.clone();
            // The reservation rides with the watcher: it ends when LND
            // first reports the payment, or with the watcher if it never
            // does (the send errored before anything went out).
            let mut reservation = reservation.take();
            async move {
                // Receiving msgs from send_payment()
                while let Some(msg) = rx.recv().await {
                    // LND now reports this payment itself, so the slot
                    // booked at the gate is no longer needed to keep the
                    // count honest — and keeping it would count the
                    // payment twice for as long as the send runs.
                    reservation.take();
                    if let Ok(status) = PaymentStatus::try_from(msg.payment.status) {
                        match status {
                            PaymentStatus::Succeeded => {
                                let paid = crate::lightning::paid::PaymentPaid::from_payment(
                                    &msg.payment,
                                    fee_cap,
                                );
                                info!(
                                    "Order Id {}: Invoice with hash: {} paid! {paid}",
                                    order.id, msg.payment.payment_hash
                                );
                                // Release our claim only if the order actually
                                // reached Success. If finalization fails, keep the
                                // marker so reconciliation retries it — clearing it
                                // here would strand a paid order with no recovery.
                                let proof = payout_proof_or_warn(
                                    order.id,
                                    &payout_hash,
                                    crate::lightning::payout_proof(
                                        &msg.payment,
                                        Some(&dispatched_invoice),
                                    ),
                                );
                                if payment_success(
                                    &ctx,
                                    &mut order,
                                    buyer_pubkey,
                                    &my_keys,
                                    request_id,
                                    Some(chrono::Utc::now().timestamp()),
                                    paid.fee_sat,
                                    proof,
                                )
                                .await
                                .unwrap_or(false)
                                {
                                    let _ = clear_payout_marker_durably(
                                        ctx.pool(),
                                        order.id,
                                        &payout_hash,
                                        Some(payout_claimed_at),
                                    )
                                    .await;
                                }
                            }
                            PaymentStatus::Failed => {
                                // Release our own claim (scoped to this hash and
                                // the per-claim timestamp) and re-arm retry, in
                                // the same write that counts the failure. Only
                                // if we still owned the claim, so a stale
                                // watcher never pollutes a newer payout's retry
                                // state or notifies against it — even when the
                                // retry reused the same invoice/hash.
                                on_watched_payout_failure(
                                    &ctx,
                                    order.id,
                                    &msg.payment,
                                    &payout_hash,
                                    payout_claimed_at,
                                    fee_cap,
                                    request_id,
                                    send_started_at,
                                )
                                .await;
                            }
                            _ => {}
                        }
                    }
                }
            }
        };
        tokio::spawn(watcher);

        let send_outcome = timeout(
            PAYOUT_SEND_PAYMENT_TIMEOUT,
            payout_send.send(&mut ln_client_payment, &payment_request, amount as i64, tx),
        )
        .await;

        // The status lookup is only meaningful after an RPC-level send
        // failure: it is what decides between keeping the marker and
        // re-arming. `None` alongside an Ok(Err) send means the hash was
        // unusable (should not happen — it was built from the invoice).
        let lookup = match &send_outcome {
            Ok(Err(_)) => match Vec::<u8>::from_hex(&payout_hash) {
                Ok(bytes) if bytes.len() == 32 => {
                    Some(ln_client_payment.lookup_payment(&bytes).await)
                }
                _ => None,
            },
            _ => None,
        };

        // LND reports the payment failed although the send RPC errored: a
        // final failed attempt for the health event's payout counters, at
        // the time LND failed it and with its reason (Codex review on #1066).
        // A failed record already accounted for is an earlier attempt's:
        // LND refused this send before recording it
        // ([`failure_is_this_attempts`]).
        let failed_record = match &lookup {
            Some(Ok(Some(found))) if found.status == PaymentStatus::Failed => Some(*found),
            _ => None,
        };
        let failed_record_ns = failed_record.and_then(|failed| failed.record_created_ns);
        let is_this_attempts = match failed_record {
            Some(_) => {
                looked_up_failure_is_this_attempts(ctx.pool(), order.id, failed_record_ns).await
            }
            None => Ok(false),
        };
        let failed_lookup = failed_record.filter(|_| matches!(is_this_attempts, Ok(true)));
        let lookup = lookup.map(|result| result.map(|found| found.map(|found| found.status)));
        let verdict = match is_this_attempts {
            Ok(is_this_attempts) => classify_dispatch(
                send_outcome,
                lookup.map(|result| {
                    result.map(|status| this_attempts_status(status, is_this_attempts))
                }),
            ),
            // LND reports a failed payment: reconciliation releases the claim
            // once it can tell whether that failure was already accounted for.
            Err(e) => DispatchVerdict::KeepMarker(format!(
                "could not read the payout failure last accounted for: {e}"
            )),
        };
        match verdict {
            // The send stream ended. Usually a terminal update was delivered
            // and the watcher finishes the bookkeeping — but send_payment's
            // `while let Ok(Some(..))` swallows a mid-stream gRPC error, so
            // this also covers a stream that died or EOF'd with no terminal
            // update. In that case the watcher exits without acting, the
            // claim marker stays set, and reconciliation resolves the real
            // outcome by payment hash.
            DispatchVerdict::StreamEnded => {}
            DispatchVerdict::KeepMarker(cause) => {
                warn!(
                    "Order Id {}: keeping payout claim for hash {}: {cause}",
                    order.id, payout_hash
                );
            }
            DispatchVerdict::ReArm(cause) => {
                warn!(
                    "Order Id {}: payout dispatch failed ({cause}); re-arming retry for hash {}",
                    order.id, payout_hash
                );
                let owned = fail_claimed_payout(
                    &ctx,
                    order.id,
                    &payout_hash,
                    Some(payout_claimed_at),
                    request_id,
                    Some(send_started_at),
                    FailedPayout::Lookup(failed_lookup.map(|failed| failed.failure_reason)),
                    failed_record_ns,
                )
                .await
                .unwrap_or_else(|e| {
                    // The claim stays set: reconciliation resolves it by hash.
                    warn!(
                        "Order id {}: could not record the failed payout of hash {}: {e}",
                        order.id, payout_hash
                    );
                    false
                });
                if owned {
                    record_rearmed_payout(&ctx, order.id, failed_lookup);
                }
            }
        }
    });

    Ok(())
}

/// The health bookkeeping of a payout re-armed after its send RPC errored,
/// with what LND reported for it (`failed`, when LND reports it `Failed`).
///
/// Counted only with LND's own time, as in reconciliation: a record with no
/// resolution time is not placed in the window at an invented moment. A
/// payout that ended with no outcome to classify leaves no side, and the
/// side of an earlier attempt no longer describes the order's most recent
/// one, so it is forgotten (CodeRabbit on #1169).
fn record_rearmed_payout(ctx: &AppContext, order_id: uuid::Uuid, failed: Option<PaymentLookup>) {
    match failed.and_then(|failed| failed.resolved_at.map(|at| (failed, at))) {
        Some((failed, at)) => {
            ctx.health_stats().record_payout_failure(
                at,
                order_id,
                crate::app::health::stats::failure_reason_key(failed.failure_reason),
                failed.failure_side,
            );
        }
        None => ctx.health_stats().forget_failure_side(order_id),
    }
}

/// Whose side holds a payout the slot gate holds back (#1168, protocol
/// condition 4): the payee's only when the per-destination cap holds it and
/// the payouts in flight to that destination are themselves past our node.
fn gate_side(
    counted: crate::lightning::InflightPayments,
    reason: PayoutGateReason,
    caps: PayoutCaps,
) -> crate::lightning::failure::PayoutSide {
    match reason {
        PayoutGateReason::Destination if counted.held_by_payee(caps) => {
            crate::lightning::failure::PayoutSide::Payee
        }
        _ => crate::lightning::failure::PayoutSide::Node,
    }
}

/// [`crate::db::clear_order_payout`] after a finalized payout, retried with
/// the same short backoff as [`defer_payout_durably`]. Once the order is
/// `success`, `find_inflight_payouts` never revisits it, so a marker left by
/// a single failed write would stay forever (inert, but misleading).
async fn clear_payout_marker_durably(
    pool: &Pool<Sqlite>,
    order_id: uuid::Uuid,
    payout_hash: &str,
    claimed_at: Option<i64>,
) -> Result<bool, MostroError> {
    let mut last_error =
        match crate::db::clear_order_payout(pool, order_id, payout_hash, claimed_at).await {
            Ok(cleared) => return Ok(cleared),
            Err(e) => e,
        };
    for delay in DEFER_PAYOUT_RETRY_DELAYS {
        warn!(
            "Order {order_id}: could not clear the payout marker ({last_error}); retrying in {delay:?}"
        );
        tokio::time::sleep(delay).await;
        match crate::db::clear_order_payout(pool, order_id, payout_hash, claimed_at).await {
            Ok(cleared) => return Ok(cleared),
            Err(e) => last_error = e,
        }
    }
    tracing::error!(
        "Order {order_id}: could not clear the payout marker of a finalized payout ({last_error})"
    );
    Err(last_error)
}

/// Pauses between the attempts of [`defer_payout_durably`].
const DEFER_PAYOUT_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_secs(1),
    Duration::from_secs(4),
];

/// [`crate::db::mark_payout_deferred`], retried with a short backoff. The
/// mark is what makes a deferred payout discoverable by
/// `job_retry_failed_payments` (`failed_payment = true`): `release` and
/// `admin-settle` do not act on `do_payment`'s error, so a single busy
/// SQLite would otherwise leave the order settled with no payout and no
/// recovery job looking at it. Returns the last error if every attempt fails.
async fn defer_payout_durably(
    pool: &Pool<Sqlite>,
    order_id: uuid::Uuid,
) -> Result<(), MostroError> {
    let mut last_error = match crate::db::mark_payout_deferred(pool, order_id).await {
        Ok(marked) => {
            warn_if_nothing_deferred(order_id, marked);
            return Ok(());
        }
        Err(e) => e,
    };
    for delay in DEFER_PAYOUT_RETRY_DELAYS {
        warn!(
            "Order id {order_id}: could not mark the payout deferred ({last_error}); retrying in {delay:?}"
        );
        tokio::time::sleep(delay).await;
        match crate::db::mark_payout_deferred(pool, order_id).await {
            Ok(marked) => {
                warn_if_nothing_deferred(order_id, marked);
                return Ok(());
            }
            Err(e) => last_error = e,
        }
    }
    tracing::error!(
        "Order id {order_id}: could not mark the payout deferred after {} attempts ({last_error}); \
         the buyer payout of this settled order needs attention",
        DEFER_PAYOUT_RETRY_DELAYS.len() + 1
    );
    Err(last_error)
}

/// The mark found nothing to mark: the order is not `settled-hold-invoice`
/// with no payout in flight. Not an error for the caller (the order is not
/// ours to pay in that state), but said out loud, since no recovery job will
/// look at it.
fn warn_if_nothing_deferred(order_id: uuid::Uuid, marked: bool) {
    if !marked {
        warn!(
            "Order id {order_id}: nothing to defer, the order is not settled-hold-invoice \
             without a payout in flight"
        );
    }
}

/// After the slot gate and the dispatch semaphore, whose waits can be long:
/// if payments are deferred now, release the claim as a deferred payout
/// (`failed_payment` set, attempts untouched, buyer not notified) for
/// `job_retry_failed_payments` to send once LND recovers. Returns whether it
/// did, in which case nothing must be sent.
async fn defer_after_wait(
    ctx: &AppContext,
    order_id: uuid::Uuid,
    payout_hash: &str,
    payout_claimed_at: i64,
) -> bool {
    if !ctx
        .lnd_sync()
        .defers_outgoing_payments(chrono::Utc::now().timestamp())
    {
        return false;
    }
    warn!(
        "Order {order_id}: LND stopped being synced or reachable while this payout waited; \
         deferring hash {payout_hash}"
    );
    // As in `do_payment`: a payout our own node defers never reached the
    // payee.
    ctx.health_stats().forget_failure_side(order_id);
    if let Err(e) =
        crate::db::fail_order_payout(ctx.pool(), order_id, payout_hash, Some(payout_claimed_at))
            .await
    {
        warn!("Order {order_id}: could not release the deferred payout claim ({e}); reconciliation will");
    }
    true
}

/// What the dispatch task must do with its claim once the bounded send has
/// ended (see `do_payment`).
#[derive(Debug, PartialEq)]
enum DispatchVerdict {
    /// The send stream ended; the watcher owns any bookkeeping. Nothing to
    /// do with the claim here.
    StreamEnded,
    /// KEEP the claim marker (with this cause): the payment may still
    /// settle, so reconciliation owns the outcome and no second payout is
    /// ever dispatched.
    KeepMarker(String),
    /// Release the claim (scoped to hash + token) and re-arm retry now, with
    /// this cause: LND confirms nothing is or will be in flight for it.
    ReArm(String),
}

/// Classify the outcome of the bounded `send_payment` into what happens to
/// the payout claim. Pure — the LND status lookup is a parameter — so the
/// central safety invariant of the background dispatch ("a timed-out send
/// keeps the claim") is under test rather than under a comment.
///
/// - A timed-out send KEEPS the marker: dropping the send future closes our
///   side of the gRPC stream but does NOT cancel the payment — a locked-in
///   HTLC cannot be cancelled by the sender and may still settle later (up
///   to its CLTV). Re-arming against it risks a double payout; kept, the
///   payout is delayed by at most the reconciler cadence, never lost.
/// - An RPC-level send failure resolves the claim by what LND reports for
///   the hash: initiated / in flight / settled / lookup error → KEEP (the payment may
///   still settle); unknown / no record → KEEP too: asked this soon after the
///   send, LND may not have registered the payment yet, so reconciliation
///   asks again later ([`UNREGISTERED_PAYOUT_WAIT_SECS`]). The caller passes
///   an earlier attempt's failure as no record ([`this_attempts_status`]).
///   Failed / unusable hash → re-arm retry now (and notify the buyer)
///   instead of waiting for the grace-delayed reconciliation job.
fn classify_dispatch(
    send_outcome: Result<Result<(), MostroError>, tokio::time::error::Elapsed>,
    lookup: Option<Result<Option<PaymentStatus>, MostroError>>,
) -> DispatchVerdict {
    match send_outcome {
        Ok(Ok(())) => DispatchVerdict::StreamEnded,
        Err(_) => DispatchVerdict::KeepMarker(format!(
            "no terminal state after {}s; a locked-in HTLC cannot be cancelled by the sender and may still settle — reconciliation will resolve it",
            PAYOUT_SEND_PAYMENT_TIMEOUT.as_secs()
        )),
        Ok(Err(send_err)) => match lookup {
            // `Initiated` counts as pending: LND registered the payment and
            // may still attempt HTLCs even though the send RPC errored.
            Some(Ok(Some(PaymentStatus::InFlight)))
            | Some(Ok(Some(PaymentStatus::Initiated)))
            | Some(Ok(Some(PaymentStatus::Succeeded))) => {
                DispatchVerdict::KeepMarker(format!(
                    "send errored ({send_err}) but LND reports the payment pending or settled"
                ))
            }
            Some(Err(lookup_err)) => DispatchVerdict::KeepMarker(format!(
                "send errored ({send_err}) and the status lookup failed ({lookup_err}); the payment may still settle"
            )),
            Some(Ok(Some(PaymentStatus::Unknown))) | Some(Ok(None)) => {
                DispatchVerdict::KeepMarker(format!(
                    "send errored ({send_err}) and LND has no record of the payment yet; reconciliation will ask again"
                ))
            }
            // Failed — or an unusable hash (None), which cannot confirm an
            // in-flight payment: nothing to wait for.
            Some(Ok(Some(PaymentStatus::Failed))) | None => {
                DispatchVerdict::ReArm(format!("{send_err}"))
            }
        },
    }
}

/// Finalize a paid order: transition `settled-hold-invoice` → `Success` and
/// notify the buyer, but only after the status CAS actually commits.
///
/// Returns `Ok(true)` when the order is now terminal — this call committed the
/// transition, or a concurrent task already did — meaning the caller may safely
/// release the payout marker. Returns `Ok(false)` when the transition could not
/// be built/persisted (`update_order_event` failed): the caller must KEEP the
/// marker so reconciliation retries finalization, otherwise the buyer would be
/// paid on an order stranded in `settled-hold-invoice` with no recovery hook.
///
/// Buyer notifications (`PurchaseCompleted`, `Rate`) are enqueued only after a
/// successful commit, so a retried finalization never spams the buyer.
///
/// `succeeded_at` is when LND settled the payout, for the health event: now
/// for the live watcher, LND's own record for a payout recovered by
/// reconciliation (possibly hours old). `None` when unknown: the success is
/// then left out of the time-bounded health metrics (the one-hour window
/// and the last successful payout) rather than counted as recent.
///
/// `routing_fee` is the fee LND reports it paid for the payout, in sats
/// ([`crate::lightning::paid::paid_fee_sats`]). It is written to
/// `orders.routing_fee` in the same guarded UPDATE as the status, so only
/// the task that finalizes the order records it.
///
/// `proof` is sent to the buyer as the payload of `PurchaseCompleted`. It is
/// information for the buyer, not a condition of the transition: without
/// one the order still reaches `Success` and the message carries no payload.
#[allow(clippy::too_many_arguments)]
async fn payment_success(
    ctx: &AppContext,
    order: &mut Order,
    buyer_pubkey: PublicKey,
    my_keys: &Keys,
    request_id: Option<u64>,
    succeeded_at: Option<i64>,
    routing_fee: i64,
    proof: Option<PayoutProof>,
) -> Result<bool> {
    let pool = ctx.pool();

    let order_updated = match update_order_event(my_keys, Status::Success, order).await {
        Ok(updated) => updated,
        // Could not build/publish the Success event: leave the order in
        // settled-hold-invoice and signal "not finalized" so the caller keeps
        // the marker for reconciliation.
        Err(_) => return Ok(false),
    };

    // Only update status, event_id and the payout's routing fee to avoid
    // overwriting fields modified by concurrent processes (dev_fee_paid,
    // dev_fee_payment_hash, etc.)
    // The WHERE guard prevents double success transitions from concurrent tasks.
    let result = sqlx::query(
        "UPDATE orders SET status = ?, event_id = ?, routing_fee = ? WHERE id = ? AND status = ?",
    )
    .bind(&order_updated.status)
    .bind(&order_updated.event_id)
    .bind(routing_fee)
    .bind(order_updated.id)
    .bind(Status::SettledHoldInvoice.to_string())
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    // The order has left settled-hold-invoice, whichever task moved it and
    // whether or not LND gave a time: nothing is waiting on the payee now.
    ctx.health_stats().forget_failure_side(order_updated.id);

    if result.rows_affected() == 0 {
        // Another task already finalized this order: it is terminal, so the
        // caller may release the marker, but the notifications were already
        // sent by that task — do not duplicate them.
        tracing::warn!(
            "Order {} not transitioned to success: already processed by another task",
            order_updated.id
        );
        return Ok(true);
    }

    // Committed by us: the payout is counted for the health event here,
    // atomically with finalization in effect (only the task that wins this
    // status CAS gets here), so it is counted once and never lost to a
    // later cleanup failure.
    // Memory only here; the time is persisted in the background, so the
    // database cannot delay or fail the buyer's notifications below.
    if let Some(at) = succeeded_at {
        ctx.health_stats()
            .record_payout_success(at, order_updated.id);
        ctx.health_stats()
            .persist_last_success_in_background(ctx.pool_arc());
    }

    // Committed by us — notify the buyer now.
    enqueue_order_msg(
        None,
        Some(order_updated.id),
        Action::PurchaseCompleted,
        proof.map(Payload::PayoutProof),
        buyer_pubkey,
        None,
    )
    .await;
    enqueue_order_msg(
        request_id,
        Some(order_updated.id),
        Action::Rate,
        None,
        buyer_pubkey,
        None,
    )
    .await;
    Ok(true)
}

/// A payment as LND records it, with the proof of the payout when that
/// record holds one.
pub type PayoutLookup = (PaymentLookup, Option<PayoutProof>);

/// The one LND capability `reconcile_inflight_payout` needs: query a payment's
/// status by hash, with the time it reached it and the proof of the payout.
/// Behind a trait (mirroring [`crate::app::cancel`]'s `CancelLightning`) so
/// the reconcile branches are unit-testable with a stub instead of a live
/// node.
pub trait PayoutStatusLookup {
    fn lookup_payment_with_proof<'a>(
        &'a mut self,
        payment_hash: &'a [u8],
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Option<PayoutLookup>, MostroError>> + Send + 'a,
        >,
    >;

    /// [`Self::lookup_payment_with_proof`] without the proof, for the
    /// callers that only judge where a payout stands.
    fn lookup_payment<'a>(
        &'a mut self,
        payment_hash: &'a [u8],
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Option<PaymentLookup>, MostroError>>
                + Send
                + 'a,
        >,
    > {
        let lookup = self.lookup_payment_with_proof(payment_hash);
        Box::pin(async move { lookup.await.map(|found| found.map(|(lookup, _)| lookup)) })
    }
}

impl PayoutStatusLookup for LndConnector {
    fn lookup_payment_with_proof<'a>(
        &'a mut self,
        payment_hash: &'a [u8],
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Option<PayoutLookup>, MostroError>> + Send + 'a,
        >,
    > {
        Box::pin(async move { LndConnector::lookup_payment_with_proof(self, payment_hash).await })
    }
}

/// Pass `proof` through, logging when there is none to send. Only the order
/// id and the payment hash are logged: the preimage and the invoice never
/// reach the logs.
fn payout_proof_or_warn(
    order_id: uuid::Uuid,
    payment_hash: &str,
    proof: Option<PayoutProof>,
) -> Option<PayoutProof> {
    if proof.is_none() {
        warn!(
            "Order {order_id}: no payout proof for hash {payment_hash}; purchase-completed goes out without it"
        );
    }
    proof
}

/// Whether a payout claimed at `claimed_at` was recent enough at `asked_at`,
/// when LND was asked about it, that LND may still register it
/// ([`UNREGISTERED_PAYOUT_WAIT_SECS`]). A claim without a timestamp has no age
/// to wait for.
fn payout_may_still_register(claimed_at: Option<i64>, asked_at: i64) -> bool {
    claimed_at.is_some_and(|at| asked_at.saturating_sub(at) < UNREGISTERED_PAYOUT_WAIT_SECS)
}

/// Reconcile a single in-flight buyer payout against LND.
///
/// Called by the scheduler for every order whose `payout_payment_hash` is set.
/// This is the counterpart to `do_payment`'s in-process status watcher: it
/// resolves the durable marker for payouts whose watcher never delivered a
/// terminal update — a held/stranded HTLC, or a payout whose watcher task was
/// lost across a restart. Without it, such an order would stay locked forever
/// (regressing the do-payment-stuck bug); with it, the marker is authoritative
/// only until LND confirms the real outcome:
///
/// - `Succeeded` → finalize as `Success` (idempotent via the status CAS) and
///   clear the marker.
/// - `Unknown` / not found / an earlier attempt's `Failed` while the claim is
///   younger than [`UNREGISTERED_PAYOUT_WAIT_SECS`] → leave as is: LND may
///   still register the payment.
/// - This attempt's `Failed`, or any of those past that wait → clear the
///   marker, re-arm retry, and run the same failure bookkeeping as the
///   in-process watcher (advance `payment_attempts`, notify the buyer).
///   LND rejects a second `SendPaymentV2` for a payment hash it already has,
///   but that only covers a retry of the same invoice: a Lightning Address is
///   resolved again on every attempt and the buyer may send another invoice,
///   so a claim released too early can pay the order twice.
/// - `InFlight` → leave as is; the payout is genuinely pending.
///
/// `payout_claimed_at` is the per-claim token observed for this marker; every
/// release is scoped to it so a claim replaced between the snapshot and here is
/// never clobbered.
pub async fn reconcile_inflight_payout(
    ctx: &AppContext,
    ln_client: &mut impl PayoutStatusLookup,
    order_id: uuid::Uuid,
    payout_payment_hash: &str,
    payout_claimed_at: Option<i64>,
) -> Result<(), MostroError> {
    let pool = ctx.pool();

    // A payment hash is exactly 32 bytes (64 hex chars). Decode with the same
    // `FromHex` used across the codebase and length-check it; a bad-hex or
    // wrong-length marker is corrupt, so treat it as malformed and re-arm rather
    // than sending a truncated hash to LND.
    let hash_bytes = match Vec::<u8>::from_hex(payout_payment_hash) {
        Ok(bytes) if bytes.len() == 32 => bytes,
        _ => {
            warn!("Order {order_id}: malformed payout_payment_hash; clearing and re-arming retry");
            if crate::db::fail_order_payout(pool, order_id, payout_payment_hash, payout_claimed_at)
                .await?
            {
                ctx.health_stats().forget_failure_side(order_id);
            }
            return Ok(());
        }
    };

    // The proof is read from the same LND record as the status; there is no
    // dispatched invoice in memory here, so LND is its only source.
    // The clock is read before asking: the lookup has no time limit, and a
    // late answer says nothing newer than when it was asked for.
    let asked_at = chrono::Utc::now().timestamp();
    let (lookup, proof) = match ln_client.lookup_payment_with_proof(&hash_bytes).await {
        Ok(Some((found, proof))) => (Ok(Some(found)), proof),
        Ok(None) => (Ok(None), None),
        Err(e) => (Err(e), None),
    };
    // When LND says the payment reached its final state: an outcome
    // recovered here may be hours old, so the health metrics count it at
    // that time, or not at all when LND gives none.
    let failure_reason = match &lookup {
        Ok(Some(found)) => found.failure_reason,
        _ => 0,
    };
    let resolved_at = match &lookup {
        Ok(Some(found)) => found.resolved_at,
        _ => None,
    };
    // Whose side the failure is on, from the HTLC records LND returned with
    // the payment; without them it is the node's.
    let failure_side = match &lookup {
        Ok(Some(found)) => found.failure_side,
        _ => crate::lightning::failure::PayoutSide::Node,
    };
    let fee_sat = match &lookup {
        Ok(Some(found)) => found.fee_sat,
        _ => 0,
    };
    let failed_record_ns = match &lookup {
        Ok(Some(found)) if found.status == PaymentStatus::Failed => found.record_created_ns,
        _ => None,
    };
    match lookup.map(|found| found.map(|found| found.status)) {
        Ok(Some(PaymentStatus::Succeeded)) => {
            // Clear the marker only once the order is actually finalized. If
            // finalization fails (or the buyer key is unreadable), keep the
            // marker so a later tick retries it instead of stranding a paid
            // order in settled-hold-invoice.
            let finalized = match Order::by_id(pool, order_id).await {
                Ok(Some(mut order)) => {
                    let my_keys = ctx.keys().clone();
                    match order.get_buyer_pubkey() {
                        Ok(buyer_pubkey) => payment_success(
                            ctx,
                            &mut order,
                            buyer_pubkey,
                            &my_keys,
                            None,
                            resolved_at,
                            fee_sat,
                            payout_proof_or_warn(order_id, payout_payment_hash, proof),
                        )
                        .await
                        .unwrap_or(false),
                        Err(_) => false,
                    }
                }
                _ => false,
            };
            if finalized {
                clear_payout_marker_durably(pool, order_id, payout_payment_hash, payout_claimed_at)
                    .await?;
            }
        }
        lookup
        @ (Ok(Some(PaymentStatus::Failed)) | Ok(Some(PaymentStatus::Unknown)) | Ok(None)) => {
            // Re-arm retry, and — only if we still owned this claim — run the
            // same failure bookkeeping the in-process watcher does, in the
            // same guarded write, so a payout that resolves only through
            // reconciliation (watcher lost across a restart) still advances
            // payment_attempts and notifies the buyer. The claim is stamped
            // before the send, so it bounds it. A no-route reason extends the
            // no-route streak like a watched failure
            // ([`counts_toward_no_route_streak`]).
            // A failed record already accounted for is an earlier attempt's
            // on the same hash ([`failure_is_this_attempts`]).
            let failed = matches!(lookup, Ok(Some(PaymentStatus::Failed)))
                && looked_up_failure_is_this_attempts(pool, order_id, failed_record_ns).await?;
            if !failed && payout_may_still_register(payout_claimed_at, asked_at) {
                info!(
                    "Order {order_id}: LND has no record yet of the payout with hash {payout_payment_hash}; keeping its claim"
                );
                return Ok(());
            }
            if fail_claimed_payout(
                ctx,
                order_id,
                payout_payment_hash,
                payout_claimed_at,
                None,
                payout_claimed_at,
                FailedPayout::Lookup(failed.then_some(failure_reason)),
                failed_record_ns,
            )
            .await?
            {
                // Only a payment LND reports as Failed reached a final state
                // (an unknown or missing record is not an attempt), and it is
                // counted once, by whoever wins the guarded re-arm, at the
                // time LND failed it.
                match resolved_at.filter(|_| failed) {
                    Some(at) => {
                        ctx.health_stats().record_payout_failure(
                            at,
                            order_id,
                            crate::app::health::stats::failure_reason_key(failure_reason),
                            failure_side,
                        );
                    }
                    // No outcome to classify: the earlier side is stale.
                    None => ctx.health_stats().forget_failure_side(order_id),
                }
            }
        }
        Ok(Some(PaymentStatus::InFlight)) | Ok(Some(PaymentStatus::Initiated)) => {
            // Still pending (`Initiated` = registered by LND, no HTLC attempted
            // yet) — do not re-dispatch; a later tick will reconcile.
        }
        Err(e) => {
            warn!("Order {order_id}: payout reconciliation lookup failed: {e}");
        }
    }

    Ok(())
}

/// Check if order is range type
/// Add parent range id and update max amount
/// publish a new replaceable kind nostr event with the status updated
/// and update on local database the status and new event id
///
/// `bond_deadline` is what [`range_maker_bond_deadline`] returned for
/// `order`. The caller reads it before the escrow settles, so nothing here
/// waits on LND between the settlement and the buyer payout.
pub async fn get_child_order(
    ctx: &AppContext,
    order: Order,
    my_keys: &Keys,
    bond_deadline: Option<i64>,
) -> Result<(Option<Order>, Option<Event>), MostroError> {
    let (Some(new_max), Some(min_amount)) = (range_remainder(&order), order.min_amount) else {
        return Ok((None, None));
    };

    let mut new_order = create_base_order(&order)?;
    let now = Timestamp::now().as_secs() as i64;
    let (created_at, expires_at) = child_listing_window(&order, now, bond_deadline);
    new_order.created_at = created_at;
    new_order.expires_at = expires_at;

    let (child, event) = if new_max == min_amount {
        order_for_equal(ctx, new_max, &mut new_order, my_keys).await?
    } else {
        order_for_greater(ctx, new_max, &mut new_order, my_keys).await?
    };
    Ok((Some(child), Some(event)))
}

/// What `order`, a slice of a range, leaves for a child: `None` when it is
/// not a range, or too little is left for another slice.
fn range_remainder(order: &Order) -> Option<i64> {
    let (max_amount, min_amount) = (order.max_amount?, order.min_amount?);
    max_amount
        .checked_sub(order.fiat_amount)
        .filter(|left| *left >= min_amount)
}

/// How long the release waits for LND to say what the range's maker bond
/// still leaves a child in the book ([`range_maker_bond_deadline`]).
const CHILD_BOND_HORIZON_TIMEOUT: Duration = Duration::from_secs(2);

/// When a range child is listed and until when (#1133): from `now`, for
/// the lifetime its maker asked of the parent (`expires_at - created_at`),
/// under `max_expiration_days`. A parent without a usable lifetime (a
/// legacy row with no `expires_at`) gives the default `expiration_hours`,
/// under the same cap.
///
/// Inheriting the parent's absolute `expires_at` listed the child only
/// for what was left of the parent's life, and a child spawned after that
/// deadline (a slice can trade for hours) was born expired.
///
/// `bond_deadline` is the last moment the range's maker bond can still
/// back a listing ([`range_maker_bond_deadline`]); the child never
/// outlives it, as a fresh listing does not when its bond locks.
fn child_listing_window(parent: &Order, now: i64, bond_deadline: Option<i64>) -> (i64, i64) {
    let asked = parent.expires_at.saturating_sub(parent.created_at);
    let expires_at = if parent.expires_at > 0 && parent.created_at > 0 && asked > 0 {
        get_expiration_date(Some(now.saturating_add(asked)))
    } else {
        // The default `expiration_hours` is not capped by
        // `get_expiration_date(None)`; settings may set it past the cap.
        get_expiration_date(Some(get_expiration_date(None)))
    };
    let expires_at = match bond_deadline {
        Some(deadline) => expires_at.min(deadline),
        None => expires_at,
    };
    (now, expires_at)
}

/// The bond deadline of a child of `parent` when the maker bond's HTLC
/// could be read (`book_blocks` it still leaves the book, counted from
/// `now`) or not (`None`). Unread, the child keeps the parent's deadline:
/// the HTLC was not renewed, so restarting the configured window would
/// list a child the bond may no longer cover, and takes check
/// `expires_at`, not the HTLC. A parent without one closes the child's
/// take window at once.
fn child_bond_deadline(parent: &Order, now: i64, book_blocks: Option<u32>) -> i64 {
    match book_blocks {
        Some(blocks) => now.saturating_add(bond::horizon::book_window_secs(blocks)),
        None if parent.expires_at > 0 => parent.expires_at,
        None => now,
    }
}

/// The last moment the maker bond of `parent`'s range can back a child in
/// the book ([`child_bond_deadline`]); `None` when the range never had a
/// maker bond. The chain-height guardian (`job_enforce_maker_bond_deadline`)
/// still closes the take window when blocks come faster than the nominal
/// 10 minutes.
///
/// Only a `Locked` bond whose HTLC can be read earns the child a fresh
/// window. One that is no longer `Locked` (LND canceled its HTLC), or that
/// is left from before maker bonds were turned off, is not watched by the
/// guardian, so the child keeps the parent's deadline.
async fn range_maker_bond_deadline(pool: &Pool<Sqlite>, parent: &Order, now: i64) -> Option<i64> {
    let unread = Some(child_bond_deadline(parent, now, None));
    let maker_bond = match bond::db::find_maker_bond_for_order(pool, parent).await {
        Ok(Some(maker_bond)) => maker_bond,
        Ok(None) => return None,
        Err(e) => {
            warn!(
                order_id = %parent.id,
                "range child: maker bond lookup failed ({e}); the child keeps its parent's deadline"
            );
            return unread;
        }
    };
    // The same gate that starts the guardian.
    if maker_bond.state != bond::BondState::Locked.to_string() || !bond::maker_bond_required() {
        return unread;
    }
    let (Some(cfg), Some(hash)) = (
        crate::config::Settings::get_bond(),
        maker_bond.hash.as_deref(),
    ) else {
        return unread;
    };
    let hold_cltv = crate::config::Settings::get_ln().hold_invoice_cltv_delta;
    let configured = bond::horizon::maker_bond_book_blocks(cfg.cltv_delta(hold_cltv), hold_cltv);
    // The release and the event loop wait behind this: never let a silent
    // LND hold them.
    let probe = async {
        let mut ln = LndConnector::new().await?;
        bond::horizon::maker_bond_book_blocks_at_lock(&mut ln, hash, configured, hold_cltv).await
    };
    let book_blocks = match timeout(CHILD_BOND_HORIZON_TIMEOUT, probe).await {
        Ok(Ok(blocks)) => Some(blocks),
        Ok(Err(e)) => {
            warn!(
                order_id = %parent.id,
                "range child: maker bond horizon unreadable ({e}); the child keeps its parent's deadline"
            );
            None
        }
        Err(_) => {
            warn!(
                order_id = %parent.id,
                "range child: maker bond horizon probe timed out; the child keeps its parent's deadline"
            );
            None
        }
    };
    Some(child_bond_deadline(parent, now, book_blocks))
}

fn create_base_order(order: &Order) -> Result<Order, MostroError> {
    let mut new_order = order.clone();
    new_order.id = uuid::Uuid::new_v4();
    new_order.status = Status::Pending.to_string();
    new_order.amount = 0;
    new_order.hash = None;
    new_order.preimage = None;
    new_order.buyer_invoice = None;
    new_order.taken_at = 0;
    new_order.invoice_held_at = 0;
    new_order.range_parent_id = Some(order.id);
    // The next-trade rotation is consumed by the time a child is spawned —
    // it is how the child got its counterparty. Never carry it forward.
    new_order.next_trade_index = None;
    new_order.next_trade_pubkey = None;
    // The dispute flags belong to the slice that just closed, not to the
    // offer. A child that keeps one is born "already disputed" with no
    // dispute row, and `setup_dispute` then refuses that party's dispute
    // for good (#1126).
    new_order.buyer_dispute = false;
    new_order.seller_dispute = false;
    // Same for a cooperative cancel one party asked for before the seller
    // released: an inherited initiator turns the child's first `cancel`
    // into a confirmation checked against a key from the previous trade.
    new_order.cancel_initiator_pubkey = None;
    new_order.buyer_cooperativecancel = false;
    new_order.seller_cooperativecancel = false;
    // Rating, payout and dev-fee bookkeeping are written after the child
    // is spawned, so they are clean here today. Reset them anyway: they
    // describe the closed slice, and the child must not depend on when it
    // was cloned.
    new_order.buyer_sent_rate = false;
    new_order.seller_sent_rate = false;
    new_order.failed_payment = false;
    new_order.payment_attempts = 0;
    new_order.dev_fee_paid = false;
    new_order.dev_fee_payment_hash = None;

    match new_order.get_order_kind().map_err(MostroInternalErr)? {
        mostro_core::order::Kind::Sell => {
            new_order.buyer_pubkey = None;
            new_order.master_buyer_pubkey = None;
            new_order.trade_index_buyer = None;
        }
        mostro_core::order::Kind::Buy => {
            new_order.seller_pubkey = None;
            new_order.master_seller_pubkey = None;
            new_order.trade_index_seller = None;
        }
    }

    Ok(new_order)
}

async fn create_order_event(
    ctx: &AppContext,
    new_order: &mut Order,
    my_keys: &Keys,
) -> Result<Event, MostroError> {
    let pool = ctx.pool();

    // Extract user for rating tag
    let identity_pubkey = match new_order.is_sell_order() {
        Ok(_) => new_order
            .get_master_seller_pubkey()
            .map_err(MostroInternalErr)?,
        Err(_) => new_order
            .get_master_buyer_pubkey()
            .map_err(MostroInternalErr)?,
    };

    // If user has sent the order with his identity key means that he wants to be rate so we can just
    // check if we have identity key in db - if present we have to send reputation tags otherwise no.
    let mostro_pubkey = my_keys.public_key().to_hex();
    let tags = match crate::db::is_user_present(pool, identity_pubkey.to_string()).await {
        Ok(user) => order_to_tags(
            new_order,
            Some((user.total_rating, user.total_reviews, user.created_at)),
            Some(&mostro_pubkey),
        )?,
        Err(_) => order_to_tags(new_order, Some((0.0, 0, 0)), Some(&mostro_pubkey))?,
    };

    // Prepare new child order event for sending (kind 38383 for orders).
    // Stamp it through the monotonic registry so a same-second follow-up
    // revision of the child order cannot tie on `created_at`.
    let event = if let Some(tags) = tags {
        let created_at = monotonic_order_event_timestamp(new_order.id, Timestamp::now());
        new_order_event_with_created_at(my_keys, "", new_order.id.to_string(), tags, created_at)
            .map_err(|e| MostroInternalErr(ServiceError::NostrError(e.to_string())))?
    } else {
        return Err(MostroInternalErr(ServiceError::UnexpectedError(
            "Error creating order event".to_string(),
        )));
    };

    new_order.event_id = event.id.to_string();
    Ok(event)
}

async fn order_for_equal(
    ctx: &AppContext,
    new_max: i64,
    new_order: &mut Order,
    my_keys: &Keys,
) -> Result<(Order, Event), MostroError> {
    new_order.fiat_amount = new_max;
    new_order.max_amount = None;
    new_order.min_amount = None;
    let event = create_order_event(ctx, new_order, my_keys).await?;

    Ok((new_order.clone(), event))
}

async fn order_for_greater(
    ctx: &AppContext,
    new_max: i64,
    new_order: &mut Order,
    my_keys: &Keys,
) -> Result<(Order, Event), MostroError> {
    new_order.max_amount = Some(new_max);
    new_order.fiat_amount = 0;
    let event = create_order_event(ctx, new_order, my_keys).await?;

    Ok((new_order.clone(), event))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::context::test_utils::{test_settings, TestContextBuilder};
    use crate::app::context::AppContext;
    use crate::config::{MESSAGE_QUEUES, MOSTRO_CONFIG};
    use async_trait::async_trait;
    use nostr_sdk::prelude::{Keys, Timestamp};
    use sqlx::SqlitePool;
    use std::sync::Arc;

    /// The `MOSTRO_CONFIG` OnceLock is process-global: set it to the shared
    /// `test_settings()` defaults (idempotent across concurrent tests).
    fn init_global_config() {
        let _ = MOSTRO_CONFIG.set(test_settings());
    }

    async fn create_test_pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        pool
    }

    fn build_ctx(pool: &SqlitePool) -> AppContext {
        TestContextBuilder::new()
            .with_pool(Arc::new(pool.clone()))
            .with_settings(test_settings())
            .build()
    }

    /// Build an `UnwrappedMessage` whose trade key (rumor author / `sender`)
    /// is `pubkey`, mirroring the fixture used by the cancel handler tests.
    fn create_unwrapped_message_with_pubkey(pubkey: PublicKey) -> UnwrappedMessage {
        UnwrappedMessage::new(
            Message::Order(MessageKind::new(
                Some(uuid::Uuid::new_v4()),
                Some(1),
                None,
                Action::Release,
                None,
            )),
            pubkey,
            Keys::generate().public_key(),
            Timestamp::now(),
        )
    }

    /// Sell order in `FiatSent` with a preimage so the hold invoice can be
    /// settled. Master keys equal the trade keys (normal mode, deterministic).
    fn fiat_sent_sell_order(seller: PublicKey, buyer: PublicKey) -> Order {
        Order {
            id: uuid::Uuid::new_v4(),
            status: Status::FiatSent.to_string(),
            kind: mostro_core::order::Kind::Sell.to_string(),
            fiat_code: "USD".to_string(),
            creator_pubkey: seller.to_string(),
            seller_pubkey: Some(seller.to_string()),
            master_seller_pubkey: Some(seller.to_string()),
            buyer_pubkey: Some(buyer.to_string()),
            master_buyer_pubkey: Some(buyer.to_string()),
            preimage: Some("aa".to_string()),
            amount: 21_000,
            fee: 21,
            fiat_amount: 40,
            ..Default::default()
        }
    }

    fn release_message(order_id: uuid::Uuid, payload: Option<Payload>) -> Message {
        Message::new_order(Some(order_id), Some(1), None, Action::Release, payload)
    }

    /// Actions queued on the process-global order queue for a given order id.
    /// The queue is shared across concurrently running tests, so assertions
    /// must always filter by our own order id.
    async fn queued_actions_for(order_id: uuid::Uuid) -> Vec<Action> {
        MESSAGE_QUEUES
            .queue_order_msg
            .read()
            .await
            .iter()
            .filter(|(msg, _)| msg.get_inner_message_kind().id == Some(order_id))
            .map(|(msg, _)| msg.get_inner_message_kind().action.clone())
            .collect()
    }

    /// Assert a pre-claim payout failure left the order recoverable: the
    /// failure bookkeeping ran, so the row carries the retry flag and its
    /// first attempt, the buyer was told, and no payout marker was left
    /// behind for a payment that was never sent. Without the flag the order
    /// is invisible to `find_failed_payment`, and without a marker it is
    /// invisible to `find_inflight_payouts` — it would sit in
    /// settled-hold-invoice forever.
    async fn assert_payout_failure_recorded(pool: &SqlitePool, order_id: uuid::Uuid) {
        let db_order = Order::by_id(pool, order_id).await.unwrap().unwrap();
        assert!(
            db_order.failed_payment,
            "a pre-claim payout failure must set failed_payment"
        );
        assert_eq!(
            db_order.payment_attempts, 1,
            "the failure must count exactly once"
        );
        let marker: Option<String> =
            sqlx::query_scalar("SELECT payout_payment_hash FROM orders WHERE id = ?")
                .bind(order_id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert!(
            marker.is_none(),
            "no payout marker may be left for a payment that was never sent"
        );
        assert!(queued_actions_for(order_id)
            .await
            .contains(&Action::PaymentFailed));
    }

    struct StubEscrow;

    #[async_trait]
    impl EscrowBackend for StubEscrow {
        async fn create_hold_invoice(
            &mut self,
            _description: &str,
            _amount: i64,
        ) -> Result<(String, Vec<u8>, Vec<u8>), MostroError> {
            Ok(("lnbc1".to_string(), vec![0u8; 32], vec![1u8; 32]))
        }

        async fn settle_hold_invoice(&mut self, _preimage: &str) -> Result<(), MostroError> {
            Ok(())
        }

        async fn cancel_hold_invoice(&mut self, _hash: &str) -> Result<(), MostroError> {
            Ok(())
        }
    }

    struct FailingSettleEscrow;

    #[async_trait]
    impl EscrowBackend for FailingSettleEscrow {
        async fn create_hold_invoice(
            &mut self,
            _description: &str,
            _amount: i64,
        ) -> Result<(String, Vec<u8>, Vec<u8>), MostroError> {
            Ok(("lnbc1".to_string(), vec![0u8; 32], vec![1u8; 32]))
        }

        async fn settle_hold_invoice(&mut self, _preimage: &str) -> Result<(), MostroError> {
            Err(MostroInternalErr(ServiceError::HoldInvoiceError(
                "stub settle failure".to_string(),
            )))
        }

        async fn cancel_hold_invoice(&mut self, _hash: &str) -> Result<(), MostroError> {
            Ok(())
        }
    }

    // ---------------------------------------------------------------
    // check_failure_retries
    // ---------------------------------------------------------------

    /// An LND sync state that has reported `synced_to_chain = false` for the
    /// last `secs` seconds, polled like `job_lnd_sync_monitor` does.
    fn lnd_unsynced_for(secs: i64) -> crate::app::health::lnd_sync::LndSyncState {
        use crate::app::health::lnd_sync::{LndObservation, LndSyncState};
        let state = LndSyncState::new();
        let now = chrono::Utc::now().timestamp();
        let observation = LndObservation {
            synced_to_chain: false,
            block_height: 971_349,
            best_header_timestamp: now - secs,
            network: Some("mainnet".to_string()),
            peers: 19,
            channels_active: 8,
            channels_inactive: 0,
            channels_pending: 0,
        };
        let mut at = now - secs;
        while at < now {
            state.observe(observation.clone(), at);
            at += 15;
        }
        state.observe(observation, now);
        state
    }

    fn settled_order(seller: PublicKey, buyer: PublicKey) -> Order {
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.status = Status::SettledHoldInvoice.to_string();
        order.buyer_invoice = Some("buyer@example.com".to_string());
        order.payment_attempts = 0;
        order.failed_payment = false;
        order
    }

    #[tokio::test]
    async fn payout_attempt_not_consumed_while_lnd_unsynced() {
        // Arrange: our own node has been stuck on a stale chain for 2 min.
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool).with_lnd_sync(lnd_unsynced_for(120));
        let order = settled_order(Keys::generate().public_key(), Keys::generate().public_key())
            .create(&pool)
            .await
            .unwrap();

        // Act: a payout fails (incorrect_payment_details, as on 2026-10-14).
        check_failure_retries_or_log(&ctx, &order, None, None, FailedPayout::Unsent).await;

        // Assert: left for the retry job, no attempt burned, buyer not told.
        let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert!(db_order.failed_payment, "the retry job must still find it");
        assert_eq!(db_order.payment_attempts, 0);
        let queued = queued_actions_for(order.id).await;
        assert!(!queued.contains(&Action::PaymentFailed));
        assert!(!queued.contains(&Action::AddInvoice));
    }

    #[tokio::test]
    async fn payout_attempt_counted_when_lnd_is_synced() {
        let pool = create_test_pool().await;
        // A few seconds of `false` while a block arrives is normal.
        let ctx = build_ctx(&pool).with_lnd_sync(lnd_unsynced_for(10));
        let order = settled_order(Keys::generate().public_key(), Keys::generate().public_key())
            .create(&pool)
            .await
            .unwrap();

        check_failure_retries_or_log(&ctx, &order, None, None, FailedPayout::Unsent).await;

        let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert!(db_order.failed_payment);
        assert_eq!(db_order.payment_attempts, 1);
        assert!(queued_actions_for(order.id)
            .await
            .contains(&Action::PaymentFailed));
    }

    #[tokio::test]
    async fn do_payment_defers_while_lnd_unsynced() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool).with_lnd_sync(lnd_unsynced_for(120));
        let order = settled_order(Keys::generate().public_key(), Keys::generate().public_key())
            .create(&pool)
            .await
            .unwrap();

        // Nothing is sent: an LND call would fail in this test.
        do_payment(&ctx, order.clone(), None).await.unwrap();

        let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(db_order.status, Status::SettledHoldInvoice.to_string());
        assert!(db_order.failed_payment, "the retry job picks it up later");
        assert_eq!(db_order.payment_attempts, 0);
        assert!(crate::db::find_failed_payment(&pool)
            .await
            .unwrap()
            .iter()
            .any(|o| o.id == order.id));
        assert!(!queued_actions_for(order.id)
            .await
            .contains(&Action::PaymentFailed));
    }

    /// Whether the overdue order `id` (settled `age` seconds ago) is judged
    /// as waiting on the payee, from memory alone.
    async fn waits_on_payee(pool: &SqlitePool, ctx: &AppContext, id: uuid::Uuid, age: i64) -> bool {
        use crate::app::health::payee::{judge_overdue, overdue_orders};
        let now = chrono::Utc::now().timestamp();
        sqlx::query("UPDATE orders SET hold_settled_at = ? WHERE id = ?")
            .bind(now - age)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        let overdue = overdue_orders(pool, 3, now).await.unwrap();
        assert!(overdue.orders.iter().any(|order| order.id == id), "overdue");
        let verdict = judge_overdue::<dyn PayoutStatusLookup + Send>(
            &overdue,
            ctx.health_stats(),
            None,
            now,
            std::time::Duration::from_secs(1),
            30,
        )
        .await;
        verdict.waiting_on_payee == Some(1)
    }

    /// A payout deferred because our own LND is not synced did not reach
    /// the payee: the side an earlier failure left is forgotten, so the
    /// order no longer counts as waiting on the payee, and no failure is
    /// counted for the deferral.
    #[tokio::test]
    async fn a_deferred_payout_no_longer_waits_on_the_payee() {
        use crate::lightning::failure::PayoutSide;
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool).with_lnd_sync(lnd_unsynced_for(120));
        let order = settled_order(Keys::generate().public_key(), Keys::generate().public_key())
            .create(&pool)
            .await
            .unwrap();
        let now = chrono::Utc::now().timestamp();
        ctx.health_stats()
            .record_payout_failure(now - 60, order.id, "error", PayoutSide::Payee);

        do_payment(&ctx, order.clone(), None).await.unwrap();

        assert_eq!(ctx.health_stats().last_failure_side(order.id), None);
        assert!(!waits_on_payee(&pool, &ctx, order.id, 2_400).await);
        assert_eq!(
            ctx.health_stats().payout_window(now).failed,
            1,
            "no attempt is invented"
        );
    }

    /// The same when the payout is deferred after waiting at the slot gate
    /// or the dispatch semaphore.
    #[tokio::test]
    async fn a_payout_deferred_after_its_wait_forgets_the_earlier_side() {
        use crate::lightning::failure::PayoutSide;
        let pool = create_test_pool().await;
        let order = settled_order(Keys::generate().public_key(), Keys::generate().public_key())
            .create(&pool)
            .await
            .unwrap();
        let hash = "b".repeat(64);
        let token = crate::db::claim_order_payout(&pool, order.id, &hash)
            .await
            .unwrap()
            .expect("claimed");
        let ctx = build_ctx(&pool).with_lnd_sync(lnd_unsynced_for(120));
        let now = chrono::Utc::now().timestamp();
        ctx.health_stats()
            .record_payout_failure(now - 60, order.id, "error", PayoutSide::Payee);

        assert!(defer_after_wait(&ctx, order.id, &hash, token).await);

        assert_eq!(ctx.health_stats().last_failure_side(order.id), None);
        assert_eq!(ctx.health_stats().payout_window(now).failed, 1);
    }

    /// Codex review on #1065: a payout sent before LND went bad, whose
    /// failure arrives after it recovered, is not the buyer's failure.
    #[tokio::test]
    async fn a_failure_after_recovery_is_not_counted_if_the_send_was_deferred() {
        use crate::app::health::lnd_sync::{LndObservation, LndSyncState};
        let pool = create_test_pool().await;
        let now = chrono::Utc::now().timestamp();
        let observation = |synced| LndObservation {
            synced_to_chain: synced,
            block_height: 971_349,
            best_header_timestamp: now,
            network: None,
            peers: 1,
            channels_active: 1,
            channels_inactive: 0,
            channels_pending: 0,
        };
        let state = LndSyncState::new();
        let sent_at = now - 200;
        state.observe(observation(true), sent_at);
        let mut at = now - 180;
        while at <= now - 30 {
            state.observe(observation(false), at);
            at += 15;
        }
        state.observe(observation(true), now);
        let ctx = build_ctx(&pool).with_lnd_sync(state);
        let order = settled_order(Keys::generate().public_key(), Keys::generate().public_key())
            .create(&pool)
            .await
            .unwrap();

        check_failure_retries_or_log(&ctx, &order, None, Some(sent_at), FailedPayout::Unsent).await;

        let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert!(db_order.failed_payment);
        assert_eq!(db_order.payment_attempts, 0, "not the buyer's attempt");

        // A send that started after the spell ended counts as usual.
        let later = settled_order(Keys::generate().public_key(), Keys::generate().public_key())
            .create(&pool)
            .await
            .unwrap();
        check_failure_retries_or_log(&ctx, &later, None, Some(now + 1), FailedPayout::Unsent).await;
        let db_later = Order::by_id(&pool, later.id).await.unwrap().unwrap();
        assert_eq!(db_later.payment_attempts, 1);
    }

    /// Codex review on #1065: a payout that waited at the slot gate or the
    /// dispatch semaphore while LND went bad is given back, not sent.
    #[tokio::test]
    async fn a_payout_that_waited_into_a_deferral_is_given_back() {
        let pool = create_test_pool().await;
        let order = settled_order(Keys::generate().public_key(), Keys::generate().public_key())
            .create(&pool)
            .await
            .unwrap();
        let hash = "b".repeat(64);
        let token = crate::db::claim_order_payout(&pool, order.id, &hash)
            .await
            .unwrap()
            .expect("claimed");

        let healthy = build_ctx(&pool);
        assert!(!defer_after_wait(&healthy, order.id, &hash, token).await);
        assert!(Order::by_id(&pool, order.id).await.unwrap().is_some());

        let stuck = build_ctx(&pool).with_lnd_sync(lnd_unsynced_for(120));
        assert!(defer_after_wait(&stuck, order.id, &hash, token).await);
        let payout: Option<String> =
            sqlx::query_scalar("SELECT payout_payment_hash FROM orders WHERE id = ?")
                .bind(order.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(payout, None, "claim released");
        let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert!(db_order.failed_payment, "left for the retry job");
        assert_eq!(db_order.payment_attempts, 0);
    }

    /// Codex review on #1066: a transient database error while marking a
    /// deferred payout must not leave the order invisible to the retry job.
    #[tokio::test]
    async fn a_deferred_payout_mark_is_retried_until_it_lands() {
        let pool = create_test_pool().await;
        let order = settled_order(Keys::generate().public_key(), Keys::generate().public_key())
            .create(&pool)
            .await
            .unwrap();
        for stmt in [
            "CREATE TABLE busy (x INTEGER)",
            "INSERT INTO busy VALUES (1)",
            "CREATE TRIGGER busy_orders BEFORE UPDATE OF failed_payment ON orders \
             WHEN (SELECT COUNT(*) FROM busy) > 0 BEGIN SELECT RAISE(ABORT, 'busy'); END",
        ] {
            sqlx::query(stmt).execute(&pool).await.unwrap();
        }
        // The database recovers shortly after the first attempt fails.
        let unblock = {
            let pool = pool.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                sqlx::query("DROP TRIGGER busy_orders")
                    .execute(&pool)
                    .await
                    .unwrap();
            })
        };

        defer_payout_durably(&pool, order.id).await.unwrap();
        unblock.await.unwrap();

        let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert!(db_order.failed_payment, "the retry job can find it");
        assert!(crate::db::find_failed_payment(&pool)
            .await
            .unwrap()
            .iter()
            .any(|o| o.id == order.id));
    }

    #[tokio::test]
    async fn mark_payout_deferred_never_touches_an_inflight_payout() {
        let pool = create_test_pool().await;
        let order = settled_order(Keys::generate().public_key(), Keys::generate().public_key())
            .create(&pool)
            .await
            .unwrap();
        crate::db::claim_order_payout(&pool, order.id, &"ab".repeat(32))
            .await
            .unwrap()
            .expect("claimed");

        let marked = crate::db::mark_payout_deferred(&pool, order.id)
            .await
            .unwrap();

        assert!(!marked, "the caller is told nothing was marked");
        let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert!(!db_order.failed_payment);
    }

    // --- routing fee escalation on retries (#1163 phase 3) -----------------

    mod escalation {
        use super::*;
        use fedimint_tonic_lnd::lnrpc::failure::FailureCode;
        use fedimint_tonic_lnd::lnrpc::htlc_attempt::HtlcStatus;
        use fedimint_tonic_lnd::lnrpc::{payment, Failure, Hop, HtlcAttempt, Route};

        const ROUTING: &str = "02aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const LSP: &str = "02bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        const PAYEE: &str = "03cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

        /// LND's terminal record of a payout that failed with `reason`, its
        /// one attempt failing with `code` at hop `source_index` of the route
        /// routing node → LSP → payee.
        fn lnd_failure(
            reason: PaymentFailureReason,
            code: FailureCode,
            source_index: u32,
        ) -> Payment {
            let hops = [ROUTING, LSP, PAYEE]
                .iter()
                .map(|pub_key| Hop {
                    pub_key: pub_key.to_string(),
                    ..Default::default()
                })
                .collect();
            Payment {
                payment_hash: "80d4b651".to_string(),
                value_sat: 1_000,
                status: payment::PaymentStatus::Failed as i32,
                failure_reason: reason as i32,
                htlcs: vec![HtlcAttempt {
                    status: HtlcStatus::Failed as i32,
                    route: Some(Route {
                        hops,
                        ..Default::default()
                    }),
                    failure: Some(Failure {
                        code: code as i32,
                        failure_source_index: source_index,
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }
        }

        /// No route within the cap: a routing node ran out of liquidity.
        fn no_route() -> Payment {
            lnd_failure(
                PaymentFailureReason::FailureReasonNoRoute,
                FailureCode::TemporaryChannelFailure,
                1,
            )
        }

        /// The LSP cannot reach the wallet; LND still says NO_ROUTE.
        fn payee_unreachable() -> Payment {
            lnd_failure(
                PaymentFailureReason::FailureReasonNoRoute,
                FailureCode::UnknownNextPeer,
                2,
            )
        }

        /// A settled order in the payout retry loop, on a 3-attempt budget.
        async fn escalation_fixture() -> (SqlitePool, AppContext, Order) {
            let pool = create_test_pool().await;
            let mut settings = test_settings();
            settings.lightning.payment_attempts = 3;
            let ctx = TestContextBuilder::new()
                .with_pool(Arc::new(pool.clone()))
                .with_settings(settings)
                .build();
            let order = settled_order(Keys::generate().public_key(), Keys::generate().public_key())
                .create(&pool)
                .await
                .unwrap();
            (pool, ctx, order)
        }

        /// Claim the payout of `order_id` under `hash`, as `dispatch_payout`
        /// does before the send; returns the claim timestamp.
        async fn claim(pool: &SqlitePool, order_id: uuid::Uuid, hash: &str) -> i64 {
            crate::db::claim_order_payout(pool, order_id, hash)
                .await
                .unwrap()
                .expect("the payout is claimable")
        }

        /// One payout of the order sent under a fresh claim and failed with
        /// `payment`, through the live watcher's bookkeeping.
        async fn watched_failure(
            pool: &SqlitePool,
            ctx: &AppContext,
            order_id: uuid::Uuid,
            payment: &Payment,
        ) -> bool {
            let hash = format!("{:064x}", rand::random::<u128>());
            let claimed_at = claim(pool, order_id, &hash).await;
            let fee_cap = buyer_payout_fee_cap(ctx, order_id, 1_000).await;
            on_watched_payout_failure(
                ctx, order_id, payment, &hash, claimed_at, fee_cap, None, claimed_at,
            )
            .await
        }

        async fn streak_of(pool: &SqlitePool, order_id: uuid::Uuid) -> i64 {
            crate::db::payout_no_route_streak(pool, order_id)
                .await
                .unwrap()
                .unwrap()
        }

        #[test]
        fn the_escalation_step_is_one_more_than_the_streak() {
            assert_eq!(escalation_step(0), 1);
            assert_eq!(escalation_step(1), 2);
            assert_eq!(escalation_step(2), 3);
            assert_eq!(escalation_step(-1), 1);
        }

        #[test]
        fn only_a_no_route_failure_extends_the_streak() {
            let no_route = PayoutFailure::from_payment(&no_route(), 20);
            let offline = PayoutFailure::from_payment(&payee_unreachable(), 20);
            let wrong_invoice = PayoutFailure::from_payment(
                &lnd_failure(
                    PaymentFailureReason::FailureReasonIncorrectPaymentDetails,
                    FailureCode::IncorrectOrUnknownPaymentDetails,
                    3,
                ),
                20,
            );
            assert!(counts_toward_no_route_streak(FailedPayout::Observed(
                &no_route
            )));
            assert!(!counts_toward_no_route_streak(FailedPayout::Observed(
                &offline
            )));
            assert!(!counts_toward_no_route_streak(FailedPayout::Observed(
                &wrong_invoice
            )));
            assert!(counts_toward_no_route_streak(FailedPayout::Lookup(Some(
                PaymentFailureReason::FailureReasonNoRoute as i32
            ))));
            assert!(!counts_toward_no_route_streak(FailedPayout::Lookup(Some(
                PaymentFailureReason::FailureReasonTimeout as i32
            ))));
            assert!(!counts_toward_no_route_streak(FailedPayout::Lookup(None)));
            assert!(!counts_toward_no_route_streak(FailedPayout::Unsent));
        }

        #[tokio::test]
        async fn no_route_failures_raise_the_next_payout_cap() {
            let (pool, ctx, order) = escalation_fixture().await;
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 1_000).await, 20);
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 20_000).await, 40);

            assert!(watched_failure(&pool, &ctx, order.id, &no_route()).await);
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 1_000).await, 30);
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 20_000).await, 60);

            assert!(watched_failure(&pool, &ctx, order.id, &no_route()).await);
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 1_000).await, 45);
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 20_000).await, 90);
        }

        /// The `payment-failed` notice queued for the buyer of `order_id`.
        async fn failure_notice(order_id: uuid::Uuid) -> PaymentFailedInfo {
            let queue = MESSAGE_QUEUES.queue_order_msg.read().await;
            queue
                .iter()
                .map(|(message, _)| message.get_inner_message_kind())
                .filter(|kind| kind.id == Some(order_id))
                .find_map(|kind| match &kind.payload {
                    Some(Payload::PaymentFailed(info)) => Some(info.clone()),
                    _ => None,
                })
                .expect("a payment-failed notice")
        }

        #[tokio::test]
        async fn the_buyer_is_told_that_their_wallet_is_unreachable() {
            let (pool, ctx, order) = escalation_fixture().await;
            assert!(watched_failure(&pool, &ctx, order.id, &payee_unreachable()).await);
            let reason = failure_notice(order.id).await.reason;
            assert_eq!(reason, Some(PaymentFailedReason::PayeeUnreachable));
        }

        #[tokio::test]
        async fn the_buyer_is_told_that_no_route_was_found() {
            let (pool, ctx, order) = escalation_fixture().await;
            assert!(watched_failure(&pool, &ctx, order.id, &no_route()).await);
            let reason = failure_notice(order.id).await.reason;
            assert_eq!(reason, Some(PaymentFailedReason::NoRoute));
        }

        #[tokio::test]
        async fn the_buyer_gets_no_reason_when_it_is_not_certain() {
            // A lookup says "no route" for an offline payee too, and has no
            // attempts to tell them apart.
            let no_route = Some(PaymentFailureReason::FailureReasonNoRoute as i32);
            for failed in [FailedPayout::Lookup(no_route), FailedPayout::Unsent] {
                let (_pool, ctx, order) = escalation_fixture().await;
                check_failure_retries(&ctx, &order, None, failed)
                    .await
                    .unwrap();
                assert_eq!(failure_notice(order.id).await.reason, None, "{failed:?}");
            }

            // An observed failure of class `Other` (a wrong invoice here)
            // says neither "offline" nor "no route": it must not reach the
            // buyer as either (Catrya's review on #1178).
            let wrong_invoice = PayoutFailure::from_payment(
                &lnd_failure(
                    PaymentFailureReason::FailureReasonIncorrectPaymentDetails,
                    FailureCode::IncorrectOrUnknownPaymentDetails,
                    3,
                ),
                20,
            );
            assert_eq!(wrong_invoice.class(), FailureClass::Other);
            let (_pool, ctx, order) = escalation_fixture().await;
            check_failure_retries(&ctx, &order, None, FailedPayout::Observed(&wrong_invoice))
                .await
                .unwrap();
            assert_eq!(failure_notice(order.id).await.reason, None);
        }

        #[tokio::test]
        async fn a_payee_unreachable_failure_then_a_no_route_one_is_the_second_step() {
            // #1167 review: the step counts no-route failures in a row, not
            // attempts. 45 sats comes only after two of them.
            let (_pool, ctx, order) = escalation_fixture().await;
            let offline = PayoutFailure::from_payment(&payee_unreachable(), 20);
            let order = check_failure_retries(&ctx, &order, None, FailedPayout::Observed(&offline))
                .await
                .unwrap();
            let no_route = PayoutFailure::from_payment(&no_route(), 20);
            let order =
                check_failure_retries(&ctx, &order, None, FailedPayout::Observed(&no_route))
                    .await
                    .unwrap();
            assert_eq!(order.payment_attempts, 2);
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 1_000).await, 30);
        }

        #[tokio::test]
        async fn a_payee_unreachable_failure_does_not_raise_the_cap() {
            let (pool, ctx, order) = escalation_fixture().await;
            assert!(watched_failure(&pool, &ctx, order.id, &payee_unreachable()).await);
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 1_000).await, 20);
        }

        #[tokio::test]
        async fn a_payee_unreachable_failure_after_a_no_route_one_resets_the_streak() {
            let (pool, ctx, order) = escalation_fixture().await;
            assert!(watched_failure(&pool, &ctx, order.id, &no_route()).await);
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 1_000).await, 30);
            assert!(watched_failure(&pool, &ctx, order.id, &payee_unreachable()).await);
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 1_000).await, 20);
            assert!(watched_failure(&pool, &ctx, order.id, &no_route()).await);
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 1_000).await, 30);
        }

        #[tokio::test]
        async fn a_failure_before_the_send_resets_the_streak() {
            let (pool, ctx, order) = escalation_fixture().await;
            assert!(watched_failure(&pool, &ctx, order.id, &no_route()).await);
            let order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
            check_failure_retries(&ctx, &order, None, FailedPayout::Unsent)
                .await
                .unwrap();
            assert_eq!(streak_of(&pool, order.id).await, 0);
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 1_000).await, 20);
        }

        #[tokio::test]
        async fn a_no_route_failure_recovered_from_a_lookup_extends_the_streak() {
            // #1167 review item 7: reconciliation and a send RPC error only
            // have LND's failure reason.
            let (pool, ctx, order) = escalation_fixture().await;
            let hash = "ab".repeat(32);
            let claimed_at = claim(&pool, order.id, &hash).await;
            let reason = Some(PaymentFailureReason::FailureReasonNoRoute as i32);
            assert!(fail_claimed_payout(
                &ctx,
                order.id,
                &hash,
                Some(claimed_at),
                None,
                Some(claimed_at),
                FailedPayout::Lookup(reason),
                None,
            )
            .await
            .unwrap());
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 1_000).await, 30);

            // An unknown or missing record is not a no-route failure.
            let claimed_at = claim(&pool, order.id, &hash).await;
            assert!(fail_claimed_payout(
                &ctx,
                order.id,
                &hash,
                Some(claimed_at),
                None,
                Some(claimed_at),
                FailedPayout::Lookup(None),
                None,
            )
            .await
            .unwrap());
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 1_000).await, 20);
        }

        /// CodeRabbit review on #1167: what tells a looked-up failure from
        /// an earlier attempt's is LND's record, not a clock. The record the
        /// watcher counted is not counted again when a retry LND never
        /// recorded finds it; the record of a retry LND did take is.
        #[tokio::test]
        async fn a_failure_the_watcher_counted_is_not_counted_again_by_a_lookup() {
            let (pool, ctx, order) = escalation_fixture().await;
            let hash = "ab".repeat(32);
            let failed_at = chrono::Utc::now().timestamp();
            let payment = Payment {
                creation_time_ns: failed_at * 1_000_000_000,
                ..no_route()
            };
            let claimed_at = claim(&pool, order.id, &hash).await;
            assert!(
                on_watched_payout_failure(
                    &ctx, order.id, &payment, &hash, claimed_at, 20, None, claimed_at,
                )
                .await
            );
            assert_eq!(streak_of(&pool, order.id).await, 1);

            let mut ln = StubLnClient {
                status: Some(PaymentStatus::Failed),
                error: false,
                resolved_at: Some(failed_at),
                proof: None,
            };
            claim(&pool, order.id, &hash).await;
            let claimed_at = age_claim(&pool, order.id, UNREGISTERED_PAYOUT_WAIT_SECS).await;
            reconcile_inflight_payout(&ctx, &mut ln, order.id, &hash, Some(claimed_at))
                .await
                .unwrap();
            assert_eq!(streak_of(&pool, order.id).await, 0, "the same record");

            // LND's clock stepped back: the new record is still another one.
            ln.resolved_at = Some(failed_at - 30);
            let claimed_at = claim(&pool, order.id, &hash).await;
            reconcile_inflight_payout(&ctx, &mut ln, order.id, &hash, Some(claimed_at))
                .await
                .unwrap();
            assert_eq!(streak_of(&pool, order.id).await, 1, "a new record");
        }

        #[test]
        fn only_the_record_already_accounted_for_is_an_earlier_attempts() {
            assert!(!failure_is_this_attempts(Some(7), Some(7)));
            assert!(failure_is_this_attempts(Some(8), Some(7)));
            assert!(failure_is_this_attempts(Some(6), Some(7)));
            // Nothing to compare: taken as this attempt's.
            assert!(failure_is_this_attempts(Some(7), None));
            assert!(failure_is_this_attempts(None, Some(7)));
            assert!(failure_is_this_attempts(None, None));
        }

        #[tokio::test]
        async fn a_watched_failure_releases_the_claim_and_counts_it_in_one_write() {
            let (pool, ctx, order) = escalation_fixture().await;
            assert!(watched_failure(&pool, &ctx, order.id, &no_route()).await);
            let (hash, claimed_at, failed, attempts, streak): (
                Option<String>,
                Option<i64>,
                bool,
                i64,
                i64,
            ) = sqlx::query_as(
                "SELECT payout_payment_hash, payout_claimed_at, failed_payment, \
                 payment_attempts, payout_no_route_streak FROM orders WHERE id = ?",
            )
            .bind(order.id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!((hash, claimed_at), (None, None));
            assert!(failed);
            assert_eq!((attempts, streak), (1, 1));
            assert!(queued_actions_for(order.id)
                .await
                .contains(&Action::PaymentFailed));
        }

        #[tokio::test]
        async fn a_replacement_invoice_is_not_overwritten_by_the_old_watcher() {
            // #1167 review (CodeRabbit): the failure of the replaced invoice
            // must not land on the replacement's reset counters. The watcher
            // of hash A reports after the claim moved on to hash B.
            let (pool, ctx, order) = escalation_fixture().await;
            assert!(watched_failure(&pool, &ctx, order.id, &no_route()).await);
            let old_hash = "aa".repeat(32);
            let old_claim = claim(&pool, order.id, &old_hash).await;
            // Reconciliation re-arms the old claim, the buyer sends a new
            // invoice, and its payout is claimed under hash B.
            assert!(
                crate::db::fail_order_payout(&pool, order.id, &old_hash, Some(old_claim))
                    .await
                    .unwrap()
            );
            let mut current = Order::by_id(&pool, order.id).await.unwrap().unwrap();
            current.buyer_invoice = Some("new@example.com".to_string());
            let msg = Message::new_order(Some(order.id), Some(1), None, Action::AddInvoice, None);
            crate::app::add_invoice::pay_new_invoice(&mut current, &pool, &msg)
                .await
                .unwrap();
            assert_eq!(streak_of(&pool, order.id).await, 0);
            let new_hash = "bb".repeat(32);
            let new_claim = claim(&pool, order.id, &new_hash).await;

            // The old watcher reports its NO_ROUTE failure late.
            assert!(
                !on_watched_payout_failure(
                    &ctx,
                    order.id,
                    &no_route(),
                    &old_hash,
                    old_claim,
                    30,
                    None,
                    old_claim,
                )
                .await
            );

            let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
            assert_eq!(db_order.payment_attempts, 0);
            assert_eq!(streak_of(&pool, order.id).await, 0);
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 1_000).await, 20);
            let (hash, claimed_at): (Option<String>, Option<i64>) = sqlx::query_as(
                "SELECT payout_payment_hash, payout_claimed_at FROM orders WHERE id = ?",
            )
            .bind(order.id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!((hash, claimed_at), (Some(new_hash), Some(new_claim)));
        }

        #[tokio::test]
        async fn a_new_invoice_restarts_the_escalation() {
            let (pool, ctx, order) = escalation_fixture().await;
            assert!(watched_failure(&pool, &ctx, order.id, &no_route()).await);
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 1_000).await, 30);

            let mut current = Order::by_id(&pool, order.id).await.unwrap().unwrap();
            current.buyer_invoice = Some("new@example.com".to_string());
            let msg = Message::new_order(Some(order.id), Some(1), None, Action::AddInvoice, None);
            crate::app::add_invoice::pay_new_invoice(&mut current, &pool, &msg)
                .await
                .unwrap();
            assert_eq!(buyer_payout_fee_cap(&ctx, order.id, 1_000).await, 20);
        }

        /// Records the routing fee cap each send hands to LND.
        #[derive(Default)]
        struct RecordingSender {
            sent: Vec<(i64, i64)>,
        }

        impl PayoutSender for RecordingSender {
            async fn send_buyer_payout(
                &mut self,
                _payment_request: &str,
                amount: i64,
                max_fee: i64,
                _listener: Sender<PaymentMessage>,
            ) -> Result<(), MostroError> {
                self.sent.push((amount, max_fee));
                Ok(())
            }
        }

        #[tokio::test]
        async fn the_raised_cap_is_the_one_handed_to_lnd() {
            // #1167 review item 3: from LND's failure record, through the
            // watcher's bookkeeping, to the cap the next send passes to LND.
            // The global settings hold the same defaults, so a send that fell
            // back to `routing_fee_cap_sats` would hand LND 20 again.
            init_global_config();
            let (pool, ctx, order) = escalation_fixture().await;
            let (tx, _rx) = channel::<PaymentMessage>(1);
            let mut lnd = RecordingSender::default();

            let first = BuyerPayoutSend {
                fee_cap: buyer_payout_fee_cap(&ctx, order.id, 1_000).await,
            };
            first
                .send(&mut lnd, "lnbc1", 1_000, tx.clone())
                .await
                .unwrap();

            assert!(watched_failure(&pool, &ctx, order.id, &no_route()).await);
            // The retry takes its streak from the claim, as dispatch does.
            let claim = crate::db::claim_buyer_payout(&pool, order.id, &"cd".repeat(32))
                .await
                .unwrap()
                .expect("the failure released the claim");
            assert_eq!(claim.no_route_streak, 1);
            let retry = BuyerPayoutSend::prepare(&ctx, order.id, 1_000, claim.no_route_streak);
            assert_eq!(retry.fee_cap, 30);
            retry.send(&mut lnd, "lnbc1", 1_000, tx).await.unwrap();

            assert_eq!(lnd.sent, [(1_000, 20), (1_000, 30)]);
        }
    }

    #[tokio::test]
    async fn check_failure_retries_notifies_buyer_on_first_failure() {
        // Arrange
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.payment_attempts = 0;
        order.failed_payment = false;
        let order = order.create(&pool).await.unwrap();

        // Act
        let result = check_failure_retries(&ctx, &order, None, FailedPayout::Unsent).await;

        // Assert
        let updated = result.unwrap();
        assert!(updated.failed_payment);
        assert_eq!(updated.payment_attempts, 1);
        let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert!(db_order.failed_payment);
        assert_eq!(db_order.payment_attempts, 1);
        assert!(queued_actions_for(order.id)
            .await
            .contains(&Action::PaymentFailed));
    }

    #[tokio::test]
    async fn check_failure_retries_sends_add_invoice_when_retries_exhausted() {
        // Arrange: custom per-ctx settings with a 3-attempt budget.
        let pool = create_test_pool().await;
        let mut settings = test_settings();
        settings.lightning.payment_attempts = 3;
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool.clone()))
            .with_settings(settings)
            .build();
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.payment_attempts = 3;
        order.failed_payment = true;
        order.amount = 5_000;
        order.fee = 100;
        let order = order.create(&pool).await.unwrap();

        // Act
        let result = check_failure_retries(&ctx, &order, None, FailedPayout::Unsent).await;

        // Assert
        let updated = result.unwrap();
        assert_eq!(updated.payment_attempts, 3);
        assert!(queued_actions_for(order.id)
            .await
            .contains(&Action::AddInvoice));
    }

    #[tokio::test]
    async fn check_failure_retries_rejects_non_positive_amount() {
        // Arrange: amount minus fee is zero on the retry-exhausted branch.
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.payment_attempts = 1;
        order.failed_payment = true;
        order.amount = 100;
        order.fee = 100;

        // Act
        let result = check_failure_retries(&ctx, &order, None, FailedPayout::Unsent).await;

        // Assert
        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidAmount))
        ));
    }

    #[tokio::test]
    async fn check_failure_retries_rejects_invalid_order_kind() {
        // Arrange
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.payment_attempts = 1;
        order.failed_payment = true;
        order.kind = "bogus-kind".to_string();

        // Act
        let result = check_failure_retries(&ctx, &order, None, FailedPayout::Unsent).await;

        // Assert
        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidOrderKind))
        ));
    }

    #[tokio::test]
    async fn check_failure_retries_rejects_invalid_order_status() {
        // Arrange
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.payment_attempts = 1;
        order.failed_payment = true;
        order.status = "bogus-status".to_string();

        // Act
        let result = check_failure_retries(&ctx, &order, None, FailedPayout::Unsent).await;

        // Assert
        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::InvalidOrderStatus))
        ));
    }

    // ---------------------------------------------------------------
    // release_action
    // ---------------------------------------------------------------

    #[tokio::test]
    async fn release_action_rejects_non_seller_sender() {
        // Arrange
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let order = fiat_sent_sell_order(seller, buyer)
            .create(&pool)
            .await
            .unwrap();
        let intruder = Keys::generate().public_key();
        let event = create_unwrapped_message_with_pubkey(intruder);
        let msg = release_message(order.id, None);
        let my_keys = Keys::generate();
        let mut escrow = StubEscrow;

        // Act
        let result = release_action(&ctx, msg, &event, &my_keys, &mut escrow).await;

        // Assert
        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidPeer))
        ));
    }

    #[tokio::test]
    async fn release_action_rejects_order_with_wrong_status() {
        // Arrange: Active is neither FiatSent nor Dispute.
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.status = Status::Active.to_string();
        let order = order.create(&pool).await.unwrap();
        let event = create_unwrapped_message_with_pubkey(seller);
        let msg = release_message(order.id, None);
        let my_keys = Keys::generate();
        let mut escrow = StubEscrow;

        // Act
        let result = release_action(&ctx, msg, &event, &my_keys, &mut escrow).await;

        // Assert
        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::NotAllowedByStatus))
        ));
    }

    #[tokio::test]
    async fn release_action_propagates_escrow_settle_failure() {
        // Arrange
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let order = fiat_sent_sell_order(seller, buyer)
            .create(&pool)
            .await
            .unwrap();
        let event = create_unwrapped_message_with_pubkey(seller);
        let msg = release_message(order.id, None);
        let my_keys = Keys::generate();
        let mut escrow = FailingSettleEscrow;

        // Act
        let result = release_action(&ctx, msg, &event, &my_keys, &mut escrow).await;

        // Assert: escrow error propagates and the order does not move.
        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::HoldInvoiceError(_)))
        ));
        let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(db_order.status, Status::FiatSent.to_string());
    }

    #[tokio::test]
    async fn release_action_settles_and_notifies_on_happy_path() {
        // Arrange: non-range order, no buyer invoice (do_payment fails fast).
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let order = fiat_sent_sell_order(seller, buyer)
            .create(&pool)
            .await
            .unwrap();
        let event = create_unwrapped_message_with_pubkey(seller);
        let msg = release_message(order.id, None);
        let my_keys = Keys::generate();
        let mut escrow = StubEscrow;

        // Act
        let result = release_action(&ctx, msg, &event, &my_keys, &mut escrow).await;

        // Assert
        assert!(result.is_ok());
        let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(db_order.status, Status::SettledHoldInvoice.to_string());
        let actions = queued_actions_for(order.id).await;
        assert!(actions.contains(&Action::Released));
        assert!(actions.contains(&Action::HoldInvoicePaymentSettled));
        assert!(actions.contains(&Action::Rate));
    }

    #[tokio::test]
    async fn release_action_closes_open_dispute() {
        // Arrange: disputed order with an open dispute row.
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.status = Status::Dispute.to_string();
        order.seller_dispute = true;
        let order = order.create(&pool).await.unwrap();
        Dispute::new(order.id, Status::Dispute.to_string())
            .create(&pool)
            .await
            .unwrap();
        let event = create_unwrapped_message_with_pubkey(seller);
        let msg = release_message(order.id, None);
        let my_keys = Keys::generate();
        let mut escrow = StubEscrow;

        // Act
        let result = release_action(&ctx, msg, &event, &my_keys, &mut escrow).await;

        // Assert: order settled and dispute auto-closed as Released — not
        // Settled, which is reserved for a solver's admin-settle.
        assert!(result.is_ok());
        let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(db_order.status, Status::SettledHoldInvoice.to_string());
        let dispute = crate::db::find_dispute_by_order_id(&pool, order.id)
            .await
            .unwrap();
        assert_eq!(dispute.status, DisputeStatus::Released.to_string());
    }

    #[tokio::test]
    async fn release_action_creates_child_order_for_range_order() {
        // Arrange: sell range order with remaining budget and a next-trade key.
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let next_seller = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.max_amount = Some(100);
        order.min_amount = Some(10);
        order.fiat_amount = 40;
        order.next_trade_pubkey = Some(Keys::generate().public_key().to_string());
        order.next_trade_index = Some(9);
        let order = order.create(&pool).await.unwrap();
        let event = create_unwrapped_message_with_pubkey(seller);
        let msg = release_message(
            order.id,
            Some(Payload::NextTrade(next_seller.to_string(), 2)),
        );
        let my_keys = Keys::generate();
        let mut escrow = StubEscrow;

        // Act
        let result = release_action(&ctx, msg, &event, &my_keys, &mut escrow).await;

        // Assert: a pending child order carries the remaining range.
        assert!(result.is_ok());
        let child: Order =
            sqlx::query_as::<_, Order>("SELECT * FROM orders WHERE range_parent_id = ?")
                .bind(order.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(child.status, Status::Pending.to_string());
        assert_eq!(child.max_amount, Some(60));
        assert_eq!(child.fiat_amount, 0);
        assert_eq!(child.seller_pubkey, Some(next_seller.to_string()));
        assert_eq!(child.trade_index_seller, Some(2));
        assert_eq!(child.next_trade_pubkey, None);
        assert_eq!(child.next_trade_index, None);
        assert!(queued_actions_for(child.id)
            .await
            .contains(&Action::NewOrder));
    }

    #[tokio::test]
    async fn release_action_still_succeeds_when_child_order_creation_fails() {
        // Arrange: range order whose child event cannot be built (no master
        // seller pubkey), driving the `Err` arm of the child-order match.
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.master_seller_pubkey = None;
        order.max_amount = Some(100);
        order.min_amount = Some(10);
        let order = order.create(&pool).await.unwrap();
        let event = create_unwrapped_message_with_pubkey(seller);
        let msg = release_message(order.id, None);
        let my_keys = Keys::generate();
        let mut escrow = StubEscrow;

        // Act
        let result = release_action(&ctx, msg, &event, &my_keys, &mut escrow).await;

        // Assert: release completes, no child order was persisted.
        assert!(result.is_ok());
        let children = sqlx::query("SELECT id FROM orders WHERE range_parent_id = ?")
            .bind(order.id)
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(children.is_empty());
    }

    #[tokio::test]
    async fn release_action_pays_buyer_when_release_omits_next_trade_on_sell_range() {
        // Arrange: sell range with a valid remainder, so get_child_order
        // returns Ok(Some, Some), but the Release carries no NextTrade —
        // handle_child_order fails after the hold invoice was settled.
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.max_amount = Some(100);
        order.min_amount = Some(10);
        order.fiat_amount = 40;
        let order = order.create(&pool).await.unwrap();
        let event = create_unwrapped_message_with_pubkey(seller);
        let msg = release_message(order.id, None);
        let my_keys = Keys::generate();
        let mut escrow = StubEscrow;

        // Act
        let result = release_action(&ctx, msg, &event, &my_keys, &mut escrow).await;

        // Assert: release completes instead of aborting, the remainder is
        // skipped (no child row) and the buyer-payout flow still runs.
        assert!(result.is_ok());
        let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(db_order.status, Status::SettledHoldInvoice.to_string());
        let children = sqlx::query("SELECT id FROM orders WHERE range_parent_id = ?")
            .bind(order.id)
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(children.is_empty());
        let actions = queued_actions_for(order.id).await;
        assert!(actions.contains(&Action::Released));
        assert!(actions.contains(&Action::HoldInvoicePaymentSettled));
        assert!(actions.contains(&Action::Rate));
    }

    // ---------------------------------------------------------------
    // handle_buy_child_order / handle_sell_child_order
    // ---------------------------------------------------------------

    #[test]
    fn handle_buy_child_order_requires_next_trade_pubkey() {
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let order = fiat_sent_sell_order(seller, buyer);
        let mut child = order.clone();

        let result = handle_buy_child_order(&mut child, &order, None);

        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::UnexpectedError(_)))
        ));
    }

    #[test]
    fn handle_buy_child_order_uses_identity_key_in_normal_mode() {
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let next_buyer = Keys::generate().public_key();
        let idkey = Keys::generate().public_key().to_string();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.next_trade_pubkey = Some(next_buyer.to_string());
        order.next_trade_index = Some(5);
        let mut child = order.clone();

        let (notify_pubkey, trade_index) =
            handle_buy_child_order(&mut child, &order, Some(idkey.clone())).unwrap();

        assert_eq!(notify_pubkey, Some(next_buyer.to_string()));
        assert_eq!(trade_index, Some(5));
        assert_eq!(child.master_buyer_pubkey, Some(idkey));
        assert_eq!(child.creator_pubkey, next_buyer.to_string());
    }

    #[test]
    fn handle_buy_child_order_uses_trade_key_in_full_privacy_mode() {
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let next_buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.next_trade_pubkey = Some(next_buyer.to_string());
        order.next_trade_index = Some(7);
        let mut child = order.clone();

        handle_buy_child_order(&mut child, &order, None).unwrap();

        assert_eq!(child.master_buyer_pubkey, Some(next_buyer.to_string()));
    }

    #[test]
    fn handle_sell_child_order_requires_next_trade() {
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut child = fiat_sent_sell_order(seller, buyer);

        let result = handle_sell_child_order(&mut child, None, None);

        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::UnexpectedError(_)))
        ));
    }

    #[test]
    fn handle_sell_child_order_rejects_invalid_pubkey() {
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut child = fiat_sent_sell_order(seller, buyer);

        let result =
            handle_sell_child_order(&mut child, Some(("not-a-pubkey".to_string(), 1)), None);

        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::InvalidPubkey))
        ));
    }

    #[test]
    fn handle_sell_child_order_sets_seller_fields_for_both_privacy_modes() {
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let next_seller = Keys::generate().public_key();
        let idkey = Keys::generate().public_key().to_string();

        // Normal mode: identity key becomes the master seller pubkey.
        let mut child = fiat_sent_sell_order(seller, buyer);
        let (notify_pubkey, trade_index) = handle_sell_child_order(
            &mut child,
            Some((next_seller.to_string(), 3)),
            Some(idkey.clone()),
        )
        .unwrap();
        assert_eq!(notify_pubkey, Some(next_seller.to_string()));
        assert_eq!(trade_index, Some(3));
        assert_eq!(child.master_seller_pubkey, Some(idkey));
        assert_eq!(child.creator_pubkey, next_seller.to_string());

        // Full privacy mode: the next trade key doubles as master pubkey.
        let mut child = fiat_sent_sell_order(seller, buyer);
        handle_sell_child_order(&mut child, Some((next_seller.to_string(), 3)), None).unwrap();
        assert_eq!(child.master_seller_pubkey, Some(next_seller.to_string()));
    }

    // ---------------------------------------------------------------
    // handle_child_order
    // ---------------------------------------------------------------

    #[tokio::test]
    async fn handle_child_order_creates_buy_child_when_creator_is_buyer() {
        // Arrange
        let pool = create_test_pool().await;
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let next_buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.kind = mostro_core::order::Kind::Buy.to_string();
        order.creator_pubkey = buyer.to_string();
        order.next_trade_pubkey = Some(next_buyer.to_string());
        order.next_trade_index = Some(4);
        let child = create_base_order(&order).unwrap();

        // Act
        let result = handle_child_order(child.clone(), &order, None, &pool, None).await;

        // Assert: child persisted and next buyer notified.
        assert!(result.is_ok());
        let db_child = Order::by_id(&pool, child.id).await.unwrap().unwrap();
        assert_eq!(db_child.buyer_pubkey, Some(next_buyer.to_string()));
        assert_eq!(db_child.trade_index_buyer, Some(4));
        assert_eq!(db_child.next_trade_pubkey, None);
        assert_eq!(db_child.next_trade_index, None);
        assert!(queued_actions_for(child.id)
            .await
            .contains(&Action::NewOrder));
    }

    #[tokio::test]
    async fn handle_child_order_creates_sell_child_when_creator_is_seller() {
        // Arrange
        let pool = create_test_pool().await;
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let next_seller = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        // Seed the rotation on the parent. `create_base_order` is the only
        // path that builds a child, so this is the shape production sees.
        order.next_trade_pubkey = Some(Keys::generate().public_key().to_string());
        order.next_trade_index = Some(9);
        let child = create_base_order(&order).unwrap();

        // Act
        let result = handle_child_order(
            child.clone(),
            &order,
            Some((next_seller.to_string(), 6)),
            &pool,
            None,
        )
        .await;

        // Assert
        assert!(result.is_ok());
        let db_child = Order::by_id(&pool, child.id).await.unwrap().unwrap();
        assert_eq!(db_child.seller_pubkey, Some(next_seller.to_string()));
        assert_eq!(db_child.trade_index_seller, Some(6));
        assert_eq!(db_child.next_trade_pubkey, None);
        assert_eq!(db_child.next_trade_index, None);
    }

    #[tokio::test]
    async fn child_of_a_disputed_slice_is_persisted_without_dispute_flags() {
        // #1126: the buyer disputed the parent slice and the seller released.
        let pool = create_test_pool().await;
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let next_seller = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.buyer_dispute = true;
        let child = create_base_order(&order).unwrap();

        handle_child_order(
            child.clone(),
            &order,
            Some((next_seller.to_string(), 6)),
            &pool,
            None,
        )
        .await
        .unwrap();

        let db_child = Order::by_id(&pool, child.id).await.unwrap().unwrap();
        assert!(!db_child.buyer_dispute);
        assert!(!db_child.seller_dispute);
    }

    #[tokio::test]
    async fn handle_child_order_rejects_invalid_type_or_creator() {
        // Arrange: sell order whose creator is the buyer — neither branch fits.
        let pool = create_test_pool().await;
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.creator_pubkey = buyer.to_string();
        let child = order.clone();

        // Act
        let result = handle_child_order(child, &order, None, &pool, None).await;

        // Assert
        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::UnexpectedError(_)))
        ));
    }

    #[tokio::test]
    async fn handle_child_order_fails_when_next_trade_is_missing() {
        // Arrange: sell-creator branch without a next trade key.
        let pool = create_test_pool().await;
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let order = fiat_sent_sell_order(seller, buyer);
        let child = order.clone();

        // Act
        let result = handle_child_order(child, &order, None, &pool, None).await;

        // Assert
        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::UnexpectedError(_)))
        ));
    }

    // ---------------------------------------------------------------
    // create_base_order / get_child_order
    // ---------------------------------------------------------------

    #[test]
    fn create_base_order_resets_trade_state_for_sell_orders() {
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.next_trade_pubkey = Some(Keys::generate().public_key().to_string());
        order.next_trade_index = Some(9);

        let base = create_base_order(&order).unwrap();

        assert_ne!(base.id, order.id);
        assert_eq!(base.status, Status::Pending.to_string());
        assert_eq!(base.amount, 0);
        assert_eq!(base.preimage, None);
        assert_eq!(base.buyer_invoice, None);
        assert_eq!(base.range_parent_id, Some(order.id));
        // Sell orders clear the buyer side.
        assert_eq!(base.buyer_pubkey, None);
        assert_eq!(base.master_buyer_pubkey, None);
        assert_eq!(base.trade_index_buyer, None);
        // ... and keep the seller side.
        assert_eq!(base.seller_pubkey, order.seller_pubkey);
        // ... and drop the consumed next-trade rotation.
        assert_eq!(base.next_trade_pubkey, None);
        assert_eq!(base.next_trade_index, None);
    }

    #[test]
    fn create_base_order_drops_the_closed_slice_trade_state() {
        // A parent slice that saw a dispute and a cooperative-cancel request
        // before the seller released: none of it belongs to the remainder.
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.buyer_dispute = true;
        order.seller_dispute = true;
        order.cancel_initiator_pubkey = Some(buyer.to_string());
        order.buyer_cooperativecancel = true;
        order.seller_cooperativecancel = true;
        order.buyer_sent_rate = true;
        order.seller_sent_rate = true;
        order.failed_payment = true;
        order.payment_attempts = 3;
        order.dev_fee_paid = true;
        order.dev_fee_payment_hash = Some("aa".to_string());

        let base = create_base_order(&order).unwrap();

        assert!(!base.buyer_dispute);
        assert!(!base.seller_dispute);
        assert_eq!(base.cancel_initiator_pubkey, None);
        assert!(!base.buyer_cooperativecancel);
        assert!(!base.seller_cooperativecancel);
        assert!(!base.buyer_sent_rate);
        assert!(!base.seller_sent_rate);
        assert!(!base.failed_payment);
        assert_eq!(base.payment_attempts, 0);
        assert!(!base.dev_fee_paid);
        assert_eq!(base.dev_fee_payment_hash, None);
    }

    #[test]
    fn create_base_order_clears_seller_side_for_buy_orders() {
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.kind = mostro_core::order::Kind::Buy.to_string();

        let base = create_base_order(&order).unwrap();

        assert_eq!(base.seller_pubkey, None);
        assert_eq!(base.master_seller_pubkey, None);
        assert_eq!(base.trade_index_seller, None);
        assert_eq!(base.buyer_pubkey, order.buyer_pubkey);
    }

    #[test]
    fn create_base_order_rejects_invalid_kind() {
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.kind = "bogus-kind".to_string();

        assert!(create_base_order(&order).is_err());
    }

    #[tokio::test]
    async fn get_child_order_returns_none_for_non_range_order() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let order = fiat_sent_sell_order(seller, buyer);
        let my_keys = Keys::generate();

        let (child, event) = get_child_order(&ctx, order, &my_keys, None).await.unwrap();

        assert!(child.is_none());
        assert!(event.is_none());
    }

    #[tokio::test]
    async fn get_child_order_consumes_range_when_remainder_equals_min() {
        // Arrange: user present in db → rating branch of create_order_event.
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.max_amount = Some(100);
        order.min_amount = Some(50);
        order.fiat_amount = 50;
        crate::db::add_new_user(
            &pool,
            mostro_core::user::User::new(seller.to_string(), 0, 0, 0, 0, 0),
        )
        .await
        .unwrap();
        let my_keys = Keys::generate();

        // Act
        let (child, event) = get_child_order(&ctx, order, &my_keys, None).await.unwrap();

        // Assert: the child becomes a fixed-amount order at the minimum.
        let child = child.unwrap();
        let event = event.unwrap();
        assert_eq!(child.fiat_amount, 50);
        assert_eq!(child.max_amount, None);
        assert_eq!(child.min_amount, None);
        assert_eq!(child.event_id, event.id.to_string());
    }

    #[tokio::test]
    async fn get_child_order_keeps_range_when_remainder_exceeds_min() {
        // Arrange: user absent from db → fallback rating branch.
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.max_amount = Some(100);
        order.min_amount = Some(10);
        order.fiat_amount = 40;
        let my_keys = Keys::generate();

        // Act
        let (child, event) = get_child_order(&ctx, order, &my_keys, None).await.unwrap();

        // Assert: the child keeps a shrunk range.
        let child = child.unwrap();
        assert!(event.is_some());
        assert_eq!(child.max_amount, Some(60));
        assert_eq!(child.min_amount, Some(10));
        assert_eq!(child.fiat_amount, 0);
    }

    /// A range order `10..100` that sold 40, listed at `created_at` to
    /// expire at `expires_at`.
    fn range_parent_listed(created_at: i64, expires_at: i64) -> Order {
        let mut order =
            fiat_sent_sell_order(Keys::generate().public_key(), Keys::generate().public_key());
        order.max_amount = Some(100);
        order.min_amount = Some(10);
        order.fiat_amount = 40;
        order.created_at = created_at;
        order.expires_at = expires_at;
        order
    }

    #[tokio::test]
    async fn range_child_is_listed_for_the_lifetime_its_maker_asked() {
        // Arrange: the parent was asked to live 1200 s and waited 1000 s.
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let now = Timestamp::now().as_secs() as i64;
        let order = range_parent_listed(now - 1_000, now + 200);

        // Act
        let (child, _) = get_child_order(&ctx, order, &Keys::generate(), None)
            .await
            .unwrap();

        // Assert: the child is listed now, for the same 1200 s.
        let child = child.unwrap();
        assert!(
            (now..=now + 5).contains(&child.created_at),
            "child created_at {} is not now ({now})",
            child.created_at
        );
        assert_eq!(child.expires_at - child.created_at, 1_200);
    }

    #[tokio::test]
    async fn range_child_of_a_parent_past_its_expiry_is_not_born_expired() {
        // Arrange: the slice outlived the parent's `expires_at`.
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let now = Timestamp::now().as_secs() as i64;
        let order = range_parent_listed(now - 4_000, now - 600);

        // Act
        let (child, _) = get_child_order(&ctx, order, &Keys::generate(), None)
            .await
            .unwrap();

        // Assert
        let child = child.unwrap();
        assert!(
            child.expires_at > now,
            "child expires at {}, already past now ({now})",
            child.expires_at
        );
    }

    #[tokio::test]
    async fn range_child_of_a_parent_without_expiry_gets_the_default_one() {
        // Arrange: a legacy row stored without `expires_at`.
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let now = Timestamp::now().as_secs() as i64;
        let order = range_parent_listed(now - 4_000, 0);

        // Act
        let (child, _) = get_child_order(&ctx, order, &Keys::generate(), None)
            .await
            .unwrap();

        // Assert: `expiration_hours` from now.
        let child = child.unwrap();
        let hours = i64::from(crate::config::settings::Settings::get_mostro().expiration_hours);
        let lifetime = child.expires_at - now;
        assert!(
            (hours * 3_600..=hours * 3_600 + 5).contains(&lifetime),
            "child lives {lifetime}s, not {hours} h"
        );
    }

    #[test]
    fn range_child_listing_is_clamped_to_what_the_maker_bond_leaves() {
        // Arrange: a day asked, but the bond leaves the book 6 blocks.
        init_global_config();
        let now = Timestamp::now().as_secs() as i64;
        let parent = range_parent_listed(now - 100, now - 100 + 86_400);

        // Act
        let (created_at, expires_at) = child_listing_window(
            &parent,
            now,
            Some(child_bond_deadline(&parent, now, Some(6))),
        );

        // Assert: six 10-minute blocks from now.
        assert_eq!(created_at, now);
        assert_eq!(expires_at, now + 3_600);
    }

    #[test]
    fn range_child_listing_keeps_its_lifetime_when_the_bond_leaves_more() {
        init_global_config();
        let now = Timestamp::now().as_secs() as i64;
        let parent = range_parent_listed(now - 100, now - 100 + 1_200);

        let (_, expires_at) = child_listing_window(
            &parent,
            now,
            Some(child_bond_deadline(&parent, now, Some(144))),
        );

        assert_eq!(expires_at, now + 1_200);
    }

    #[test]
    fn range_child_keeps_its_parent_deadline_when_the_bond_cannot_be_read() {
        // Arrange: a day asked; the parent's bond-clamped deadline is 10 min
        // away and the HTLC cannot be read.
        init_global_config();
        let now = Timestamp::now().as_secs() as i64;
        let parent = range_parent_listed(now - 86_000, now + 600);

        // Act
        let deadline = child_bond_deadline(&parent, now, None);
        let (_, expires_at) = child_listing_window(&parent, now, Some(deadline));

        // Assert: no fresh window the HTLC may not cover.
        assert_eq!(expires_at, now + 600);
    }

    #[test]
    fn range_child_of_a_parent_without_deadline_closes_when_the_bond_cannot_be_read() {
        let now = Timestamp::now().as_secs() as i64;
        let parent = range_parent_listed(now - 100, 0);

        assert_eq!(child_bond_deadline(&parent, now, None), now);
    }

    /// Store `parent` and a maker bond for it in `state`.
    async fn store_with_maker_bond(pool: &SqlitePool, parent: Order, state: bond::BondState) {
        let mut maker_bond = bond::Bond::new_requested(
            parent.id,
            parent.creator_pubkey.clone(),
            bond::BondRole::Maker,
            1_000,
        );
        maker_bond.state = state.to_string();
        maker_bond.hash = Some("ab".repeat(32));
        parent.create(pool).await.unwrap();
        maker_bond.create(pool).await.unwrap();
    }

    #[tokio::test]
    async fn range_child_keeps_its_parent_deadline_when_the_maker_bond_is_gone() {
        // Arrange: LND canceled the bond's HTLC while the slice traded, so
        // no guardian watches this range anymore.
        init_global_config();
        let pool = create_test_pool().await;
        let now = Timestamp::now().as_secs() as i64;
        let parent = range_parent_listed(now - 4_000, now - 600);
        store_with_maker_bond(&pool, parent.clone(), bond::BondState::Released).await;

        // Act
        let deadline = range_maker_bond_deadline(&pool, &parent, now).await;

        // Assert: no fresh window without a bond behind it.
        assert_eq!(deadline, Some(now - 600));
    }

    #[tokio::test]
    async fn range_child_keeps_its_parent_deadline_when_bonds_were_turned_off() {
        // Arrange: the bond is still locked, but the settings have no
        // `[anti_abuse_bond]` block, so the guardian does not run.
        init_global_config();
        let pool = create_test_pool().await;
        let now = Timestamp::now().as_secs() as i64;
        let parent = range_parent_listed(now - 4_000, now + 600);
        store_with_maker_bond(&pool, parent.clone(), bond::BondState::Locked).await;

        // Act
        let deadline = range_maker_bond_deadline(&pool, &parent, now).await;

        // Assert
        assert_eq!(deadline, Some(now + 600));
    }

    #[tokio::test]
    async fn range_child_has_no_bond_deadline_without_a_maker_bond() {
        init_global_config();
        let pool = create_test_pool().await;
        let now = Timestamp::now().as_secs() as i64;
        let parent = range_parent_listed(now - 4_000, now + 600);
        parent.clone().create(&pool).await.unwrap();

        assert_eq!(range_maker_bond_deadline(&pool, &parent, now).await, None);
    }

    #[test]
    fn range_child_listing_is_capped_at_max_expiration_days() {
        // Arrange: a parent row asking far beyond the cap.
        init_global_config();
        let now = Timestamp::now().as_secs() as i64;
        let parent = range_parent_listed(now - 100, now + 1_000 * 86_400);

        // Act
        let (_, expires_at) = child_listing_window(&parent, now, None);

        // Assert
        let max_days =
            i64::from(crate::config::settings::Settings::get_mostro().max_expiration_days);
        assert!(
            expires_at <= Timestamp::now().as_secs() as i64 + max_days * 86_400,
            "child expires at {expires_at}, past the {max_days}-day cap"
        );
    }

    #[tokio::test]
    async fn get_child_order_returns_none_when_remainder_below_min() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.max_amount = Some(100);
        order.min_amount = Some(80);
        order.fiat_amount = 50;
        let my_keys = Keys::generate();

        let (child, event) = get_child_order(&ctx, order, &my_keys, None).await.unwrap();

        assert!(child.is_none());
        assert!(event.is_none());
    }

    #[tokio::test]
    async fn get_child_order_returns_none_on_subtraction_overflow() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.max_amount = Some(i64::MIN);
        order.min_amount = Some(0);
        order.fiat_amount = 1;
        let my_keys = Keys::generate();

        let (child, event) = get_child_order(&ctx, order, &my_keys, None).await.unwrap();

        assert!(child.is_none());
        assert!(event.is_none());
    }

    // ---------------------------------------------------------------
    // do_payment / payment_success
    // ---------------------------------------------------------------

    #[tokio::test]
    async fn do_payment_fails_without_buyer_invoice() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.status = Status::SettledHoldInvoice.to_string();
        let order = order.create(&pool).await.unwrap();
        let order_id = order.id;

        let result = do_payment(&ctx, order, None).await;

        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::InvoiceInvalidError))
        ));
        assert_payout_failure_recorded(&pool, order_id).await;
    }

    #[tokio::test]
    async fn do_payment_fails_when_amount_is_consumed_by_fee() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.buyer_invoice = Some("lnbc1notchecked".to_string());
        order.amount = 100;
        order.fee = 100;
        order.status = Status::SettledHoldInvoice.to_string();
        let order = order.create(&pool).await.unwrap();
        let order_id = order.id;

        let result = do_payment(&ctx, order, None).await;

        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::InvoiceInvalidError))
        ));
        assert_payout_failure_recorded(&pool, order_id).await;
    }

    /// An unusable buyer pubkey fails inside `dispatch_payout` *and* inside
    /// the bookkeeping's own `get_buyer_pubkey` call. The retry state is still
    /// persisted, because it is written before the notification path — without
    /// that ordering the settled order would again carry neither the flag nor
    /// a payout marker. No message is enqueued: there is no key to send one to.
    #[tokio::test]
    async fn do_payment_records_the_failure_when_the_buyer_pubkey_is_unusable() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.buyer_invoice = Some("lnbc1notchecked".to_string());
        order.buyer_pubkey = None;
        order.status = Status::SettledHoldInvoice.to_string();
        let order = order.create(&pool).await.unwrap();
        let order_id = order.id;

        let result = do_payment(&ctx, order, None).await;

        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::InvalidPubkey))
        ));
        let db_order = Order::by_id(&pool, order_id).await.unwrap().unwrap();
        assert!(
            db_order.failed_payment,
            "the retry flag must survive a failed notification"
        );
        assert_eq!(db_order.payment_attempts, 1);
        assert!(
            queued_actions_for(order_id).await.is_empty(),
            "no buyer key, so nothing can be notified"
        );
    }

    /// Regression test for the stranded-order class: this exit is reached
    /// through `?`, and before the bookkeeping moved into `do_payment` it
    /// left a settled order with neither the retry flag nor a payout marker
    /// — invisible to both recovery jobs, with the buyer never notified.
    #[tokio::test]
    async fn do_payment_fails_fast_when_lnd_is_unreachable() {
        // Arrange: with the global config set to test defaults, the LND cert
        // path is invalid, so LndConnector::new() returns an error without
        // any network access.
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.buyer_invoice = Some("lnbc1notchecked".to_string());
        order.status = Status::SettledHoldInvoice.to_string();
        let order = order.create(&pool).await.unwrap();
        let order_id = order.id;

        // Act
        let result = do_payment(&ctx, order, None).await;

        // Assert
        assert!(result.is_err());
        assert_payout_failure_recorded(&pool, order_id).await;
    }

    /// An expired regtest invoice: rejected by `validate_payout_invoice` on
    /// every chain, either for the currency or for having expired, so the
    /// assertion below does not depend on what `LN_STATUS` holds.
    const EXPIRED_INVOICE: &str = "lnbcrt500u1p3lzwdzpp5t9kgwgwd07y2lrwdscdnkqu4scrcgpm5pt9uwx0rxn5rxawlxlvqdqqcqzpgxqyz5vqsp5a6k7syfxeg8jy63rteywwjla5rrg2pvhedx8ajr2ltm4seydhsqq9qyyssq0n2uwlumsx4d0mtjm8tp7jw3y4da6p6z9gyyjac0d9xugf72lhh4snxpugek6n83geafue9ndgrhuhzk98xcecu2t3z56ut35mkammsqscqp0n";

    /// Stand-in LNURL-pay server: the well-known endpoint points at its own
    /// callback, which hands back `EXPIRED_INVOICE`.
    async fn start_lnurl_test_server() -> (String, tokio::task::JoinHandle<()>) {
        use axum::{routing::get, Json, Router};
        use serde_json::json;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let callback = format!("http://127.0.0.1:{port}/callback");

        let app = Router::new()
            .route(
                "/.well-known/lnurlp/payout",
                get(move || {
                    let callback = callback.clone();
                    async move {
                        Json(json!({
                            "tag": "payRequest",
                            "callback": callback,
                            "minSendable": 1,
                            "maxSendable": 100_000_000_000u64,
                            "metadata": "[[\"text/plain\",\"payout\"]]"
                        }))
                    }
                }),
            )
            .route(
                "/callback",
                get(|| async { Json(json!({ "pr": EXPIRED_INVOICE })) }),
            );

        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let lnurl = LnUrl {
            url: format!("http://127.0.0.1:{port}/.well-known/lnurlp/payout"),
        }
        .encode();

        (lnurl, handle)
    }

    /// An encoded LNURL is a payout destination `is_valid_invoice` accepts, so
    /// `do_payment` has to resolve it and validate the invoice it gets back.
    /// Reaching `InvoiceInvalidError` proves both happened: unresolved, the
    /// LNURL string would have travelled on to the LND connector instead.
    #[tokio::test]
    async fn do_payment_resolves_and_validates_an_encoded_lnurl() {
        init_global_config();
        // The mock LNURL server binds on loopback, which the LNURL host policy
        // forbids in production. Take the policy lock before flipping the flag
        // so a concurrent test cannot observe private hosts as allowed.
        let _policy_lock = crate::lnurl::AllowPrivateLnurlHostsGuard::lock_policy().await;
        let _allow_private = crate::lnurl::AllowPrivateLnurlHostsGuard::enable();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let (lnurl, server) = start_lnurl_test_server().await;

        let mut order = fiat_sent_sell_order(seller, buyer);
        order.buyer_invoice = Some(lnurl);
        order.status = Status::SettledHoldInvoice.to_string();
        let order = order.create(&pool).await.unwrap();
        let order_id = order.id;

        let result = do_payment(&ctx, order, None).await;

        assert!(
            matches!(
                result,
                Err(MostroInternalErr(ServiceError::InvoiceInvalidError))
            ),
            "the resolved invoice must be rejected before LND is contacted: {result:?}"
        );
        // This branch used to run the bookkeeping inline; `do_payment` now
        // owns it. `payment_attempts == 1` pins that it runs exactly once —
        // counting twice would silently halve the buyer's retry budget.
        assert_payout_failure_recorded(&pool, order_id).await;

        server.abort();
    }

    /// Produce a real `tokio::time::error::Elapsed` (it has no public
    /// constructor): a zero-duration timeout over a pending future.
    async fn elapsed() -> tokio::time::error::Elapsed {
        timeout(Duration::ZERO, std::future::pending::<()>())
            .await
            .unwrap_err()
    }

    fn send_err() -> MostroError {
        MostroInternalErr(ServiceError::LnPaymentError("boom".to_string()))
    }

    #[tokio::test]
    async fn dispatch_stream_end_needs_no_claim_action() {
        assert_eq!(
            classify_dispatch(Ok(Ok(())), None),
            DispatchVerdict::StreamEnded
        );
    }

    #[tokio::test]
    async fn dispatch_timeout_keeps_the_marker() {
        // The central safety invariant of the background dispatch: a
        // timed-out send must NEVER re-arm retry — the HTLC may still
        // settle, and re-arming against it risks a double payout.
        match classify_dispatch(Err(elapsed().await), None) {
            DispatchVerdict::KeepMarker(cause) => assert!(
                cause.contains(&format!(
                    "no terminal state after {}s",
                    PAYOUT_SEND_PAYMENT_TIMEOUT.as_secs()
                )),
                "cause must name the timeout: {cause}"
            ),
            other => panic!("a timed-out send must keep the marker, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dispatch_rpc_error_with_inflight_payment_keeps_the_marker() {
        match classify_dispatch(Ok(Err(send_err())), Some(Ok(Some(PaymentStatus::InFlight)))) {
            DispatchVerdict::KeepMarker(cause) => {
                assert!(cause.contains("boom"), "cause must carry the send error")
            }
            other => panic!("an in-flight payment must keep the marker, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dispatch_rpc_error_with_settled_payment_keeps_the_marker() {
        assert!(matches!(
            classify_dispatch(
                Ok(Err(send_err())),
                Some(Ok(Some(PaymentStatus::Succeeded)))
            ),
            DispatchVerdict::KeepMarker(_)
        ));
    }

    #[tokio::test]
    async fn dispatch_rpc_error_with_initiated_payment_keeps_the_marker() {
        // `Initiated`: LND registered the payment but attempted no HTLC
        // yet. It may still go in flight and settle, so re-arming would
        // risk a double payout.
        assert!(matches!(
            classify_dispatch(
                Ok(Err(send_err())),
                Some(Ok(Some(PaymentStatus::Initiated)))
            ),
            DispatchVerdict::KeepMarker(_)
        ));
    }

    #[tokio::test]
    async fn dispatch_rpc_error_with_failed_lookup_keeps_the_marker() {
        // An unanswerable lookup cannot rule out an in-flight payment, so
        // the conservative direction is to keep the claim.
        assert!(matches!(
            classify_dispatch(
                Ok(Err(send_err())),
                Some(Err(MostroInternalErr(ServiceError::LnPaymentError(
                    "lookup down".to_string()
                ))))
            ),
            DispatchVerdict::KeepMarker(_)
        ));
    }

    #[tokio::test]
    async fn dispatch_rpc_error_with_failed_payment_rearms() {
        match classify_dispatch(Ok(Err(send_err())), Some(Ok(Some(PaymentStatus::Failed)))) {
            DispatchVerdict::ReArm(cause) => {
                assert!(cause.contains("boom"), "cause must carry the send error")
            }
            other => panic!("a failed payment must re-arm retry, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dispatch_rpc_error_with_unknown_payment_keeps_the_marker() {
        assert!(matches!(
            classify_dispatch(Ok(Err(send_err())), Some(Ok(Some(PaymentStatus::Unknown)))),
            DispatchVerdict::KeepMarker(_)
        ));
    }

    #[tokio::test]
    async fn dispatch_rpc_error_with_no_lnd_record_keeps_the_marker() {
        // Asked right after the send, LND may not have registered it yet.
        match classify_dispatch(Ok(Err(send_err())), Some(Ok(None))) {
            DispatchVerdict::KeepMarker(cause) => {
                assert!(cause.contains("boom"), "cause must carry the send error")
            }
            other => panic!("no record yet must keep the marker, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dispatch_rpc_error_with_an_earlier_attempts_failure_keeps_the_marker() {
        let verdict = |is_this_attempts| {
            let status = this_attempts_status(Some(PaymentStatus::Failed), is_this_attempts);
            classify_dispatch(Ok(Err(send_err())), Some(Ok(status)))
        };
        assert!(matches!(verdict(false), DispatchVerdict::KeepMarker(_)));
        assert!(matches!(verdict(true), DispatchVerdict::ReArm(_)));
    }

    #[test]
    fn only_a_failed_record_can_be_an_earlier_attempts() {
        for status in [
            PaymentStatus::InFlight,
            PaymentStatus::Initiated,
            PaymentStatus::Succeeded,
            PaymentStatus::Unknown,
        ] {
            assert_eq!(this_attempts_status(Some(status), false), Some(status));
        }
        assert_eq!(this_attempts_status(None, false), None);
    }

    #[tokio::test]
    async fn dispatch_rpc_error_with_unusable_hash_rearms() {
        // No lookup was possible (hash undecodable): an in-flight payment
        // cannot be confirmed, so re-arm rather than strand the payout.
        assert!(matches!(
            classify_dispatch(Ok(Err(send_err())), None),
            DispatchVerdict::ReArm(_)
        ));
    }

    #[tokio::test]
    async fn payment_success_transitions_settled_order_to_success() {
        // Arrange
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.status = Status::SettledHoldInvoice.to_string();
        let mut order = order.create(&pool).await.unwrap();
        let my_keys = Keys::generate();

        // Act
        let proof = test_proof();
        let result = payment_success(
            &ctx,
            &mut order,
            buyer,
            &my_keys,
            None,
            Some(chrono::Utc::now().timestamp()),
            0,
            Some(proof.clone()),
        )
        .await;

        // Assert: committed the transition (returns true) and notified the buyer.
        assert!(result.unwrap(), "a committed finalization returns true");
        let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(db_order.status, Status::Success.to_string());
        let actions = queued_actions_for(order.id).await;
        assert!(actions.contains(&Action::PurchaseCompleted));
        assert!(actions.contains(&Action::Rate));
        // The proof rides on `PurchaseCompleted` only.
        assert_eq!(
            queued_proofs_for(order.id, Action::PurchaseCompleted).await,
            vec![Some(proof)]
        );
        assert_eq!(queued_proofs_for(order.id, Action::Rate).await, vec![None]);
    }

    #[tokio::test]
    async fn payment_success_skips_orders_already_processed() {
        // Arrange: DB row is Active, so the guarded UPDATE matches no rows.
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.status = Status::Active.to_string();
        let mut order = order.create(&pool).await.unwrap();
        let my_keys = Keys::generate();

        // Act
        let result = payment_success(
            &ctx,
            &mut order,
            buyer,
            &my_keys,
            None,
            Some(chrono::Utc::now().timestamp()),
            0,
            Some(test_proof()),
        )
        .await;

        // Assert: the guarded UPDATE matched no rows (already finalized
        // elsewhere), so the call reports terminal (`true`) — the caller may
        // release the marker — but sends no duplicate notifications, and the
        // status is left untouched.
        assert!(
            result.unwrap(),
            "a no-op CAS (already processed) is terminal and returns true"
        );
        let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(db_order.status, Status::Active.to_string());
        let actions = queued_actions_for(order.id).await;
        assert!(!actions.contains(&Action::PurchaseCompleted));
        assert!(!actions.contains(&Action::Rate));
    }

    // --- payout proof on purchase-completed (#1158) ---

    /// Preimage behind every invoice [`invoice_for_test_preimage`] signs.
    const TEST_PREIMAGE: [u8; 32] = [0x5a; 32];

    fn test_preimage_hex() -> String {
        bytes_to_string(&TEST_PREIMAGE)
    }

    /// Freshly-signed bolt11 whose payment hash is `sha256(TEST_PREIMAGE)`,
    /// with or without an amount.
    fn invoice_for_test_preimage(amount_sats: Option<u64>) -> String {
        use bitcoin::hashes::{sha256, Hash};
        use bitcoin::secp256k1::{Secp256k1, SecretKey};
        use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};

        let secp = Secp256k1::new();
        let sk = SecretKey::from_slice(&[42u8; 32]).unwrap();
        let builder = InvoiceBuilder::new(Currency::Regtest)
            .description("payout proof test".into())
            .payment_hash(sha256::Hash::hash(&TEST_PREIMAGE))
            .payment_secret(PaymentSecret([7u8; 32]))
            .current_timestamp()
            .min_final_cltv_expiry_delta(18)
            .expiry_time(std::time::Duration::from_secs(3_600));
        let builder = match amount_sats {
            Some(sats) => builder.amount_milli_satoshis(sats * 1_000),
            None => builder,
        };
        builder
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &sk))
            .expect("valid invoice")
            .to_string()
    }

    fn test_proof() -> PayoutProof {
        PayoutProof {
            payment_request: invoice_for_test_preimage(Some(9_900)),
            preimage: test_preimage_hex(),
            amount: 9_900,
        }
    }

    /// LND's `Succeeded` update for a payout, as the live watcher gets it.
    fn succeeded_payment(
        payment_request: &str,
        preimage: &str,
        value_sat: i64,
    ) -> fedimint_tonic_lnd::lnrpc::Payment {
        fedimint_tonic_lnd::lnrpc::Payment {
            status: PaymentStatus::Succeeded as i32,
            payment_request: payment_request.to_string(),
            payment_preimage: preimage.to_string(),
            value_sat,
            ..Default::default()
        }
    }

    /// The payout proof (or its absence) on each message with `action`
    /// queued for `order_id`. Any other payload is a failure.
    async fn queued_proofs_for(order_id: uuid::Uuid, action: Action) -> Vec<Option<PayoutProof>> {
        MESSAGE_QUEUES
            .queue_order_msg
            .read()
            .await
            .iter()
            .map(|(msg, _)| msg.get_inner_message_kind())
            .filter(|kind| kind.id == Some(order_id) && kind.action == action)
            .map(|kind| match &kind.payload {
                Some(Payload::PayoutProof(proof)) => Some(proof.clone()),
                None => None,
                other => panic!("unexpected payload on {action:?}: {other:?}"),
            })
            .collect()
    }

    /// What the live watcher does on LND's `Succeeded` update: build the
    /// proof from that update, with the dispatched invoice as fallback, and
    /// finalize the order. `buyer_invoice` is what the order row holds.
    /// Returns the order id.
    async fn finalize_live_payout(
        buyer_invoice: &str,
        dispatched_invoice: &str,
        payment: &fedimint_tonic_lnd::lnrpc::Payment,
    ) -> (SqlitePool, uuid::Uuid) {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(Keys::generate().public_key(), buyer);
        order.status = Status::SettledHoldInvoice.to_string();
        order.buyer_invoice = Some(buyer_invoice.to_string());
        let mut order = order.create(&pool).await.unwrap();
        let proof = payout_proof_or_warn(
            order.id,
            &"a".repeat(64),
            crate::lightning::payout_proof(payment, Some(dispatched_invoice)),
        );
        let finalized = payment_success(
            &ctx,
            &mut order,
            buyer,
            &Keys::generate(),
            None,
            Some(chrono::Utc::now().timestamp()),
            0,
            proof,
        )
        .await
        .unwrap();
        assert!(finalized);
        (pool, order.id)
    }

    async fn assert_success(pool: &SqlitePool, id: uuid::Uuid) {
        let db_order = Order::by_id(pool, id).await.unwrap().unwrap();
        assert_eq!(db_order.status, Status::Success.to_string());
    }

    #[tokio::test]
    async fn live_payout_proof_carries_what_lnd_recorded() {
        let paid = invoice_for_test_preimage(Some(9_900));
        let dispatched = invoice_for_test_preimage(Some(1));
        let payment = succeeded_payment(&paid, &test_preimage_hex(), 9_900);

        let (pool, id) = finalize_live_payout(&dispatched, &dispatched, &payment).await;

        assert_success(&pool, id).await;
        assert_eq!(
            queued_proofs_for(id, Action::PurchaseCompleted).await,
            vec![Some(PayoutProof {
                payment_request: paid,
                preimage: test_preimage_hex(),
                amount: 9_900,
            })]
        );
    }

    #[tokio::test]
    async fn live_payout_proof_falls_back_to_the_dispatched_invoice() {
        let dispatched = invoice_for_test_preimage(Some(9_900));
        let payment = succeeded_payment("", &test_preimage_hex(), 9_900);

        let (_pool, id) = finalize_live_payout(&dispatched, &dispatched, &payment).await;

        assert_eq!(
            queued_proofs_for(id, Action::PurchaseCompleted).await,
            vec![Some(PayoutProof {
                payment_request: dispatched,
                preimage: test_preimage_hex(),
                amount: 9_900,
            })]
        );
    }

    /// The order row keeps the Lightning address; the buyer must get the
    /// invoice Mostro obtained from it and paid.
    #[tokio::test]
    async fn payout_proof_carries_the_resolved_invoice_not_the_address() {
        let address = "buyer@example.com";
        let resolved = invoice_for_test_preimage(Some(9_900));
        let payment = succeeded_payment(&resolved, &test_preimage_hex(), 9_900);

        let (_pool, id) = finalize_live_payout(address, &resolved, &payment).await;

        let payloads = queued_proofs_for(id, Action::PurchaseCompleted).await;
        let [Some(proof)] = payloads.as_slice() else {
            panic!("expected one purchase-completed with a proof, got {payloads:?}");
        };
        assert_eq!(proof.payment_request, resolved);
        assert_ne!(proof.payment_request, address);
    }

    /// No preimage (empty, or the 64 zeros LND reports for a payment that
    /// has not settled) or no invoice from either source: the order still
    /// reaches `success` and the buyer is told, with no payload.
    #[tokio::test]
    async fn payout_without_proof_still_completes_the_purchase() {
        let invoice = invoice_for_test_preimage(Some(9_900));
        let cases = [
            succeeded_payment(&invoice, "", 9_900),
            succeeded_payment(&invoice, &"0".repeat(64), 9_900),
        ];
        for payment in &cases {
            let (pool, id) = finalize_live_payout(&invoice, &invoice, payment).await;
            assert_success(&pool, id).await;
            assert_eq!(
                queued_proofs_for(id, Action::PurchaseCompleted).await,
                vec![None]
            );
        }

        let no_invoice = succeeded_payment("", &test_preimage_hex(), 9_900);
        let (pool, id) = finalize_live_payout(&invoice, "", &no_invoice).await;
        assert_success(&pool, id).await;
        assert_eq!(
            queued_proofs_for(id, Action::PurchaseCompleted).await,
            vec![None]
        );
    }

    #[tokio::test]
    async fn payout_proof_preimage_hashes_to_the_invoice_payment_hash() {
        use bitcoin::hashes::{sha256, Hash};
        // An invoice without amount: the proof's amount is what LND paid.
        let paid = invoice_for_test_preimage(None);
        let payment = succeeded_payment(&paid, &test_preimage_hex(), 7_777);

        let (_pool, id) = finalize_live_payout(&paid, &paid, &payment).await;

        let payloads = queued_proofs_for(id, Action::PurchaseCompleted).await;
        let [Some(proof)] = payloads.as_slice() else {
            panic!("expected one purchase-completed with a proof, got {payloads:?}");
        };
        let preimage = Vec::<u8>::from_hex(&proof.preimage).unwrap();
        let invoice = decode_invoice(&proof.payment_request).unwrap();
        assert_eq!(
            sha256::Hash::hash(&preimage).to_byte_array().as_slice(),
            AsRef::<[u8]>::as_ref(invoice.payment_hash())
        );
        assert_eq!(proof.amount, 7_777);
    }

    #[tokio::test]
    async fn payment_success_records_the_routing_fee() {
        // Arrange
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.status = Status::SettledHoldInvoice.to_string();
        let mut order = order.create(&pool).await.unwrap();
        let my_keys = Keys::generate();

        // Act
        let result = payment_success(
            &ctx,
            &mut order,
            buyer,
            &my_keys,
            None,
            Some(chrono::Utc::now().timestamp()),
            7,
            None,
        )
        .await;

        // Assert: the fee LND paid lands in orders.routing_fee with Success.
        assert!(result.unwrap());
        let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(db_order.status, Status::Success.to_string());
        assert_eq!(db_order.routing_fee, 7);
    }

    // --- reconcile_inflight_payout branch coverage (stubbed LND) ---

    /// Configurable LND stub: returns a fixed `PaymentStatus` (or an error) for
    /// every `lookup_payment_status`, so the four reconcile branches can be
    /// exercised without a live node.
    struct StubLnClient {
        status: Option<PaymentStatus>,
        error: bool,
        /// When LND resolved the payment (`PaymentLookup::resolved_at`). A
        /// `Failed` it reports had no HTLC, so this is also when LND created
        /// the record, which identifies it
        /// (`PaymentLookup::record_created_ns`).
        resolved_at: Option<i64>,
        /// The payout proof LND's record yields, if any.
        proof: Option<PayoutProof>,
    }

    /// LND's reason for every `Failed` the stub reports: `no_route`, so a
    /// test can tell a mapped reason from the `other` fallback.
    const STUB_FAILURE_REASON: i32 =
        fedimint_tonic_lnd::lnrpc::PaymentFailureReason::FailureReasonNoRoute as i32;

    /// The routing fee the stub reports, for every status: a failed lookup
    /// carries one too, so a test can tell that only a success writes it.
    const STUB_FEE_SAT: i64 = 7;

    impl PayoutStatusLookup for StubLnClient {
        fn lookup_payment_with_proof<'a>(
            &'a mut self,
            _payment_hash: &'a [u8],
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Option<PayoutLookup>, MostroError>>
                    + Send
                    + 'a,
            >,
        > {
            let status = self.status;
            let error = self.error;
            let resolved_at = self.resolved_at;
            let proof = self.proof.clone();
            Box::pin(async move {
                if error {
                    Err(MostroInternalErr(ServiceError::LnPaymentError(
                        "stub".to_string(),
                    )))
                } else {
                    Ok(status.map(|status| {
                        let lookup = PaymentLookup {
                            status,
                            resolved_at,
                            record_created_ns: resolved_at.map(|at| at * 1_000_000_000),
                            fee_sat: STUB_FEE_SAT,
                            failure_reason: match status {
                                PaymentStatus::Failed => STUB_FAILURE_REASON,
                                _ => 0,
                            },
                            failure_side: crate::lightning::failure::PayoutSide::Node,
                            htlc_in_flight: false,
                        };
                        (lookup, proof)
                    }))
                }
            })
        }
    }

    /// Create a `settled-hold-invoice` order and claim a payout marker on it,
    /// returning `(order_id, payout_hash, claim_token)`.
    async fn settled_order_with_marker(pool: &SqlitePool) -> (uuid::Uuid, String, i64) {
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.status = Status::SettledHoldInvoice.to_string();
        let order = order.create(pool).await.unwrap();
        let hash = "a".repeat(64);
        let token = crate::db::claim_order_payout(pool, order.id, &hash)
            .await
            .unwrap()
            .expect("claim must win on a fresh order");
        (order.id, hash, token)
    }

    async fn marker_of(pool: &SqlitePool, id: uuid::Uuid) -> Option<String> {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT payout_payment_hash FROM orders WHERE id = ?",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn reconcile_succeeded_finalizes_and_clears_marker() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Succeeded),
            error: false,
            resolved_at: Some(chrono::Utc::now().timestamp()),
            proof: None,
        };

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();

        let db_order = Order::by_id(&pool, id).await.unwrap().unwrap();
        assert_eq!(db_order.status, Status::Success.to_string());
        assert!(
            marker_of(&pool, id).await.is_none(),
            "marker released after finalize"
        );
    }

    /// A payout recovered by reconciliation carries the proof read from the
    /// lookup, exactly as the live watcher's does.
    #[tokio::test]
    async fn reconcile_succeeded_sends_the_proof_from_the_lookup() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        let proof = test_proof();
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Succeeded),
            error: false,
            resolved_at: Some(chrono::Utc::now().timestamp()),
            proof: Some(proof.clone()),
        };

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();

        assert_success(&pool, id).await;
        assert_eq!(
            queued_proofs_for(id, Action::PurchaseCompleted).await,
            vec![Some(proof)]
        );
    }

    #[tokio::test]
    async fn reconcile_succeeded_without_proof_still_completes_the_purchase() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Succeeded),
            error: false,
            resolved_at: Some(chrono::Utc::now().timestamp()),
            proof: None,
        };

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();

        assert_success(&pool, id).await;
        assert!(marker_of(&pool, id).await.is_none());
        assert_eq!(
            queued_proofs_for(id, Action::PurchaseCompleted).await,
            vec![None]
        );
    }

    #[tokio::test]
    async fn reconcile_succeeded_records_the_routing_fee() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Succeeded),
            error: false,
            resolved_at: Some(chrono::Utc::now().timestamp()),
            proof: None,
        };

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();

        let db_order = Order::by_id(&pool, id).await.unwrap().unwrap();
        assert_eq!(db_order.routing_fee, STUB_FEE_SAT);
    }

    #[tokio::test]
    async fn reconcile_failed_leaves_the_routing_fee_untouched() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        sqlx::query("UPDATE orders SET routing_fee = 3 WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Failed),
            error: false,
            resolved_at: Some(chrono::Utc::now().timestamp()),
            proof: None,
        };

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();

        let db_order = Order::by_id(&pool, id).await.unwrap().unwrap();
        assert!(db_order.failed_payment, "the failure was processed");
        assert_eq!(db_order.routing_fee, 3);
    }

    /// The happy path: the claim is still ours and comes back re-stamped
    /// with a token later dispatch can keep using.
    #[tokio::test]
    async fn claim_heartbeat_refreshes_a_claim_that_is_still_ours() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;

        let beat = heartbeat_payout_claim(&ctx, id, &hash, token).await;

        assert!(
            matches!(beat, ClaimHeartbeat::Refreshed(_)),
            "a live claim must come back refreshed"
        );
    }

    /// A claim reconciliation re-armed belongs to a newer payout: retrying
    /// the write would be retrying the wrong answer, so this ends the
    /// dispatch at once rather than looping.
    #[tokio::test]
    async fn claim_heartbeat_reports_a_claim_that_is_no_longer_ours() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;

        let beat = heartbeat_payout_claim(&ctx, id, &hash, token - 1).await;

        assert!(
            matches!(beat, ClaimHeartbeat::Lost),
            "a stale token must not pass as a refresh"
        );
    }

    /// The regression this retry exists for: SQLite answers a contended
    /// write with `database is locked`, and the slot gate makes that
    /// routine — a payout can be gated for hours, heartbeating alongside
    /// every other gated payout and the reconciler. A database that cannot
    /// be written at all must still terminate, and say so, rather than
    /// spin; a database that is merely busy is retried, which is what keeps
    /// a healthy gated payout from being dropped and re-armed as failed.
    #[tokio::test]
    async fn claim_heartbeat_gives_up_only_after_retrying_an_unwritable_database() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        // Every write from here on fails, the way a permanently locked
        // database would answer.
        pool.close().await;

        let started = std::time::Instant::now();
        let beat = heartbeat_payout_claim(&ctx, id, &hash, token).await;

        assert!(
            matches!(beat, ClaimHeartbeat::Unwritable(_)),
            "an unwritable database must end the dispatch, not hang it"
        );
        // Five attempts at 100ms doubling: it really retried rather than
        // giving up on the first error.
        assert!(
            started.elapsed() >= PAYOUT_HEARTBEAT_BACKOFF * 3,
            "the heartbeat gave up without retrying: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn reconcile_failed_rearms_and_runs_bookkeeping() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Failed),
            error: false,
            resolved_at: Some(chrono::Utc::now().timestamp()),
            proof: None,
        };

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();

        assert!(marker_of(&pool, id).await.is_none(), "marker released");
        let db_order = Order::by_id(&pool, id).await.unwrap().unwrap();
        assert!(db_order.failed_payment, "retry re-armed");
        assert_eq!(
            db_order.payment_attempts, 1,
            "bookkeeping advanced payment_attempts"
        );
        assert!(
            queued_actions_for(id)
                .await
                .contains(&Action::PaymentFailed),
            "buyer notified on first failure"
        );
    }

    /// Claim the payout of `id` again, as the retry job does after a counted
    /// failure, with the claim stamped at `claimed_at`.
    async fn reclaim_at(pool: &SqlitePool, id: uuid::Uuid, hash: &str, claimed_at: i64) {
        crate::db::claim_order_payout(pool, id, hash)
            .await
            .unwrap()
            .expect("the failed payout released its claim");
        sqlx::query("UPDATE orders SET payout_claimed_at = ? WHERE id = ?")
            .bind(claimed_at)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// Reconcile a first attempt LND failed with `NO_ROUTE` at `failed_at`,
    /// then a retry claimed at `retry_claimed_at` that LND refused before
    /// recording it (an expired invoice): the lookup by hash still returns
    /// the first attempt's record. Returns the order.
    async fn reconcile_a_failure_then_an_unrecorded_retry(
        ctx: &AppContext,
        pool: &SqlitePool,
        failed_at: i64,
        retry_claimed_at: i64,
    ) -> uuid::Uuid {
        let (id, hash, _) = settled_order_with_marker(pool).await;
        sqlx::query("UPDATE orders SET payout_claimed_at = ? WHERE id = ?")
            .bind(failed_at)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Failed),
            error: false,
            resolved_at: Some(failed_at),
            proof: None,
        };
        reconcile_inflight_payout(ctx, &mut ln, id, &hash, Some(failed_at))
            .await
            .unwrap();
        let streak = crate::db::payout_no_route_streak(pool, id).await.unwrap();
        assert_eq!(streak, Some(1), "the first attempt's own no-route");

        reclaim_at(pool, id, &hash, retry_claimed_at).await;
        reconcile_inflight_payout(ctx, &mut ln, id, &hash, Some(retry_claimed_at))
            .await
            .unwrap();
        assert!(marker_of(pool, id).await.is_none(), "marker released");
        id
    }

    /// CodeRabbit review on #1167: a lookup by hash can return an earlier
    /// attempt's failure (an expired invoice is refused before LND records a
    /// new attempt). That `NO_ROUTE` says nothing about this attempt and must
    /// not raise the next cap.
    #[tokio::test]
    async fn an_earlier_attempts_no_route_does_not_extend_the_streak() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let now = chrono::Utc::now().timestamp();

        let id =
            reconcile_a_failure_then_an_unrecorded_retry(&ctx, &pool, now - 1200, now - 600).await;

        let streak = crate::db::payout_no_route_streak(&pool, id).await.unwrap();
        assert_eq!(streak, Some(0));
    }

    /// CodeRabbit review on #1167: the earlier attempt's failure is still an
    /// earlier attempt's when the retry starts in the second it resolved in.
    /// Neither the streak nor the health window takes it twice.
    #[tokio::test]
    async fn an_earlier_attempts_no_route_of_the_same_second_does_not_extend_the_streak() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let now = chrono::Utc::now().timestamp();

        let id =
            reconcile_a_failure_then_an_unrecorded_retry(&ctx, &pool, now - 600, now - 600).await;

        let streak = crate::db::payout_no_route_streak(&pool, id).await.unwrap();
        assert_eq!(streak, Some(0));
        assert_eq!(ctx.health_stats().payout_window(now).failed, 1);
    }

    /// CodeRabbit review on #1167: LND stamps the failure and mostrod the
    /// claim. With LND's clock behind, this attempt's failure reads as older
    /// than the claim, and is still this attempt's.
    #[tokio::test]
    async fn this_attempts_no_route_extends_the_streak_when_lnds_clock_lags() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Failed),
            error: false,
            resolved_at: Some(token - 120),
            proof: None,
        };

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();

        let streak = crate::db::payout_no_route_streak(&pool, id).await.unwrap();
        assert_eq!(streak, Some(1));
        assert_eq!(ctx.health_stats().payout_window(token).failed, 1);
    }

    /// CodeRabbit review on #1167: when the failure last accounted for cannot
    /// be read, the looked-up one is not assumed new. The claim stays, and the
    /// next reconciliation compares again.
    #[tokio::test]
    async fn an_unreadable_accounted_failure_keeps_the_claim() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Failed),
            error: false,
            resolved_at: Some(token),
            proof: None,
        };
        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();
        let accounted_ns = crate::db::payout_failed_record_ns(&pool, id).await.unwrap();
        reclaim_at(&pool, id, &hash, token + 1).await;
        // Text in the integer column: the read fails, a write would not.
        set_failed_record_ns(&pool, id, "unreadable").await;

        let result = reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token + 1)).await;

        assert!(result.is_err(), "got {result:?}");
        assert!(marker_of(&pool, id).await.is_some(), "claim kept");
        let streak = crate::db::payout_no_route_streak(&pool, id).await.unwrap();
        assert_eq!(streak, Some(1), "not counted again");
        assert_eq!(ctx.health_stats().payout_window(token).failed, 1);

        set_failed_record_ns(&pool, id, accounted_ns).await;
        let aged = age_claim(&pool, id, UNREGISTERED_PAYOUT_WAIT_SECS).await;
        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(aged))
            .await
            .unwrap();

        assert!(marker_of(&pool, id).await.is_none(), "claim released");
        let streak = crate::db::payout_no_route_streak(&pool, id).await.unwrap();
        assert_eq!(streak, Some(0), "an earlier attempt's failure");
    }

    async fn set_failed_record_ns<'q, T>(pool: &SqlitePool, id: uuid::Uuid, value: T)
    where
        T: 'q + Send + sqlx::Encode<'q, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite>,
    {
        sqlx::query("UPDATE orders SET payout_failed_record_ns = ? WHERE id = ?")
            .bind(value)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn this_attempts_no_route_extends_the_streak() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Failed),
            error: false,
            resolved_at: Some(token),
            proof: None,
        };

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();

        let streak = crate::db::payout_no_route_streak(&pool, id).await.unwrap();
        assert_eq!(streak, Some(1));
    }

    /// CodeRabbit review on #1167: a failed write is an error, not a claim
    /// someone else owns, so reconciliation reports it.
    #[tokio::test]
    async fn a_failed_release_write_is_an_error_not_a_lost_claim() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        pool.close().await;

        let result = fail_claimed_payout(
            &ctx,
            id,
            &hash,
            Some(token),
            None,
            Some(token),
            FailedPayout::Lookup(None),
            None,
        )
        .await;

        assert!(result.is_err(), "got {result:?}");
    }

    /// [`StubLnClient`] whose failed payments failed on `side`.
    struct SidedStub {
        inner: StubLnClient,
        side: crate::lightning::failure::PayoutSide,
    }

    impl PayoutStatusLookup for SidedStub {
        fn lookup_payment_with_proof<'a>(
            &'a mut self,
            payment_hash: &'a [u8],
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Option<PayoutLookup>, MostroError>>
                    + Send
                    + 'a,
            >,
        > {
            let side = self.side;
            let lookup = self.inner.lookup_payment_with_proof(payment_hash);
            Box::pin(async move {
                lookup.await.map(|found| {
                    found.map(|(found, proof)| {
                        (
                            PaymentLookup {
                                failure_side: side,
                                ..found
                            },
                            proof,
                        )
                    })
                })
            })
        }
    }

    /// #1168: a failure recovered by reconciliation keeps the side LND's
    /// HTLC records give it, for the order and for the failure rate.
    #[tokio::test]
    async fn reconciliation_records_whose_side_a_failure_is_on() {
        use crate::lightning::failure::PayoutSide;
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        let now = chrono::Utc::now().timestamp();
        let mut ln = SidedStub {
            inner: StubLnClient {
                status: Some(PaymentStatus::Failed),
                error: false,
                resolved_at: Some(now),
                proof: None,
            },
            side: PayoutSide::Payee,
        };

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();

        assert_eq!(
            ctx.health_stats().last_failure_side(id),
            Some(PayoutSide::Payee)
        );
        assert_eq!(ctx.health_stats().payout_window(now).payee_side_failed, 1);
    }

    /// Catrya on #1169: the payout watcher records the side LND's HTLC
    /// records give the failure, not the node's by default.
    #[tokio::test]
    async fn the_payout_watcher_records_whose_side_a_failure_is_on() {
        use crate::lightning::failure::PayoutSide;
        use fedimint_tonic_lnd::lnrpc::failure::FailureCode;
        use fedimint_tonic_lnd::lnrpc::htlc_attempt::HtlcStatus;
        use fedimint_tonic_lnd::lnrpc::{Failure, Hop, HtlcAttempt, Payment, Route};
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        let hop = |key: &str| Hop {
            pub_key: key.to_string(),
            ..Default::default()
        };
        let at_the_payee = Payment {
            status: PaymentStatus::Failed as i32,
            failure_reason: fedimint_tonic_lnd::lnrpc::PaymentFailureReason::FailureReasonIncorrectPaymentDetails as i32,
            htlcs: vec![HtlcAttempt {
                status: HtlcStatus::Failed as i32,
                route: Some(Route {
                    hops: vec![hop("lsp"), hop("payee")],
                    ..Default::default()
                }),
                failure: Some(Failure {
                    code: FailureCode::IncorrectOrUnknownPaymentDetails as i32,
                    failure_source_index: 2,
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        };

        let owned =
            on_watched_payout_failure(&ctx, id, &at_the_payee, &hash, token, 0, None, token).await;

        assert!(owned, "the watcher still owned the claim");

        assert_eq!(
            ctx.health_stats().last_failure_side(id),
            Some(PayoutSide::Payee)
        );
        let now = chrono::Utc::now().timestamp();
        assert_eq!(ctx.health_stats().payout_window(now).payee_side_failed, 1);
    }

    /// CodeRabbit on #1169: a newer payout re-armed with no outcome to
    /// classify invalidates the side remembered for an earlier attempt; one
    /// LND failed records its own.
    #[tokio::test]
    async fn a_payout_rearmed_without_an_outcome_forgets_the_earlier_side() {
        use crate::lightning::failure::PayoutSide;
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let id = uuid::Uuid::new_v4();
        let now = chrono::Utc::now().timestamp();
        ctx.health_stats()
            .record_payout_failure(now - 60, id, "error", PayoutSide::Payee);

        record_rearmed_payout(&ctx, id, None);
        let forgotten = ctx.health_stats().last_failure_side(id);
        record_rearmed_payout(
            &ctx,
            id,
            Some(PaymentLookup {
                status: PaymentStatus::Failed,
                resolved_at: Some(now),
                record_created_ns: None,
                failure_reason: 0,
                failure_side: PayoutSide::Payee,
                htlc_in_flight: false,
                fee_sat: 0,
            }),
        );

        assert_eq!(forgotten, None);
        assert_eq!(
            ctx.health_stats().last_failure_side(id),
            Some(PayoutSide::Payee)
        );
        assert_eq!(
            ctx.health_stats().payout_window(now).failed,
            2,
            "no attempt is invented"
        );
    }

    /// CodeRabbit on #1169: a retry that fails before its claim (here, LND
    /// cannot be reached) never reached the payee, so the side of the
    /// earlier failure no longer describes the order's latest attempt. No
    /// timed failure is recorded for it.
    #[tokio::test]
    async fn a_retry_that_fails_before_its_claim_forgets_the_earlier_side() {
        use crate::lightning::failure::PayoutSide;
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let mut order =
            fiat_sent_sell_order(Keys::generate().public_key(), Keys::generate().public_key());
        order.buyer_invoice = Some("lnbc1notchecked".to_string());
        order.status = Status::SettledHoldInvoice.to_string();
        let order = order.create(&pool).await.unwrap();
        let id = order.id;
        let now = chrono::Utc::now().timestamp();
        ctx.health_stats()
            .record_payout_failure(now - 60, id, "error", PayoutSide::Payee);

        let result = do_payment(&ctx, order, None).await;

        assert!(result.is_err());
        assert_eq!(ctx.health_stats().last_failure_side(id), None);
        assert_eq!(
            ctx.health_stats().payout_window(now).failed,
            1,
            "no attempt is invented"
        );
    }

    /// The same in reconciliation: LND has no record of the new payout.
    #[tokio::test]
    async fn reconciling_a_payout_lnd_never_saw_forgets_the_earlier_side() {
        use crate::lightning::failure::PayoutSide;
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, _) = settled_order_with_marker(&pool).await;
        let token = age_claim(&pool, id, UNREGISTERED_PAYOUT_WAIT_SECS).await;
        let now = chrono::Utc::now().timestamp();
        ctx.health_stats()
            .record_payout_failure(now - 60, id, "error", PayoutSide::Payee);
        let mut ln = StubLnClient {
            status: None,
            error: false,
            resolved_at: None,
            proof: None,
        };

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();

        assert_eq!(ctx.health_stats().last_failure_side(id), None);
        assert_eq!(ctx.health_stats().payout_window(now).failed, 1);
    }

    /// Catrya on #1169: an order that leaves settled-hold-invoice leaves no
    /// side behind, even when LND gave no time for the success, or another
    /// task finalized it first.
    #[tokio::test]
    async fn a_finalized_order_forgets_its_side_with_or_without_a_time() {
        use crate::lightning::failure::PayoutSide;
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let my_keys = Keys::generate();
        let buyer = Keys::generate().public_key();
        for status in [Status::SettledHoldInvoice, Status::Success] {
            let mut order = fiat_sent_sell_order(Keys::generate().public_key(), buyer);
            order.status = status.to_string();
            let mut order = order.create(&pool).await.unwrap();
            ctx.health_stats().record_payout_failure(
                chrono::Utc::now().timestamp(),
                order.id,
                "error",
                PayoutSide::Payee,
            );

            let finalized = payment_success(&ctx, &mut order, buyer, &my_keys, None, None, 0, None)
                .await
                .unwrap();

            assert!(finalized, "{status}");
            assert_eq!(
                ctx.health_stats().last_failure_side(order.id),
                None,
                "{status}"
            );
        }
    }

    /// #1168, protocol condition 4: the gate holds a payout on the payee's
    /// side only behind the per-destination cap, and only when the payouts
    /// to that destination are past our node.
    #[test]
    fn the_gate_holds_a_payout_on_the_payees_side_only_behind_its_own_htlcs() {
        use crate::lightning::failure::PayoutSide;
        use crate::lightning::InflightPayments;
        let caps = PayoutCaps {
            total: 100,
            per_destination: 10,
        };
        let counted = |held_to_destination| InflightPayments {
            total: 10,
            to_destination: 10,
            held_to_destination,
        };

        assert_eq!(
            gate_side(counted(10), PayoutGateReason::Destination, caps),
            PayoutSide::Payee
        );
        assert_eq!(
            gate_side(counted(9), PayoutGateReason::Destination, caps),
            PayoutSide::Node
        );
        assert_eq!(
            gate_side(counted(10), PayoutGateReason::Total, caps),
            PayoutSide::Node
        );
    }

    /// Codex review on #1066: a failed payout is counted once, by whoever
    /// wins the guarded re-arm. A second reconcile of the same (already
    /// released) claim, or one with a stale token, must not count it again.
    #[tokio::test]
    async fn a_failed_payout_is_counted_once() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Failed),
            error: false,
            resolved_at: Some(chrono::Utc::now().timestamp()),
            proof: None,
        };
        let now = chrono::Utc::now().timestamp();

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();
        // The same snapshot reconciled again (another tick, or the watcher
        // racing): the claim is already gone.
        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();
        // A stale token that never owned the claim.
        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token - 1))
            .await
            .unwrap();

        let window = ctx.health_stats().payout_window(now);
        assert_eq!(window.failed, 1);
        assert_eq!(window.succeeded, 0);
        // Codex review on #1066: a reconciled failure keeps LND's reason
        // instead of falling back to `other`.
        assert_eq!(window.failure_reasons.get("no_route"), Some(&1));
        assert_eq!(window.failure_reasons.get("other"), None);
    }

    /// Codex review on #1066: a success is counted when the order is
    /// finalized, not when the marker is cleared, so a failing cleanup can
    /// neither lose it nor count it twice; the cleanup is retried.
    #[tokio::test]
    async fn a_paid_payout_is_counted_even_if_the_marker_cleanup_fails() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        sqlx::query(
            "CREATE TRIGGER busy_marker BEFORE UPDATE OF payout_payment_hash ON orders \
             WHEN NEW.payout_payment_hash IS NULL BEGIN SELECT RAISE(ABORT, 'busy'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let unblock = {
            let pool = pool.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                sqlx::query("DROP TRIGGER busy_marker")
                    .execute(&pool)
                    .await
                    .unwrap();
            })
        };
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Succeeded),
            error: false,
            resolved_at: Some(chrono::Utc::now().timestamp()),
            proof: None,
        };
        let now = chrono::Utc::now().timestamp();

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();
        unblock.await.unwrap();

        assert_eq!(ctx.health_stats().payout_window(now).succeeded, 1);
        assert!(marker_of(&pool, id).await.is_none(), "cleanup retried");
        let db_order = Order::by_id(&pool, id).await.unwrap().unwrap();
        assert_eq!(db_order.status, Status::Success.to_string());
    }

    /// Codex review on #1066: the success time's database write is off the
    /// finalization path; if it fails, the buyer is still notified, the
    /// claim is still cleared and the success is still known.
    #[tokio::test]
    async fn a_payout_is_finalized_even_if_the_success_time_cannot_be_saved() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        sqlx::query(
            "CREATE TRIGGER no_last_success BEFORE INSERT ON daemon_state \
             WHEN NEW.key = 'health_last_payout_success_at' \
             BEGIN SELECT RAISE(ABORT, 'busy'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Succeeded),
            error: false,
            resolved_at: Some(chrono::Utc::now().timestamp()),
            proof: None,
        };
        let now = chrono::Utc::now().timestamp();

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();

        let db_order = Order::by_id(&pool, id).await.unwrap().unwrap();
        assert_eq!(db_order.status, Status::Success.to_string());
        assert!(marker_of(&pool, id).await.is_none());
        assert!(queued_actions_for(id)
            .await
            .contains(&Action::PurchaseCompleted));
        assert_eq!(ctx.health_stats().payout_window(now).succeeded, 1);
        assert!(ctx.health_stats().last_success_in_memory().is_some());
    }

    #[tokio::test]
    async fn a_paid_payout_is_counted_once() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Succeeded),
            error: false,
            resolved_at: Some(chrono::Utc::now().timestamp()),
            proof: None,
        };
        let now = chrono::Utc::now().timestamp();

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();
        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();

        let window = ctx.health_stats().payout_window(now);
        assert_eq!(window.succeeded, 1);
        assert_eq!(window.failed, 0);
    }

    /// Codex review on #1066: a payout recovered by reconciliation is
    /// counted at the time LND resolved it, so an hours-old success neither
    /// lands in the one-hour window nor looks like a recent payout.
    #[tokio::test]
    async fn a_reconciled_success_is_counted_at_lnds_time() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        let now = chrono::Utc::now().timestamp();
        let settled_at = now - 3 * 3600;
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Succeeded),
            error: false,
            resolved_at: Some(settled_at),
            proof: None,
        };

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();

        let db_order = Order::by_id(&pool, id).await.unwrap().unwrap();
        assert_eq!(db_order.status, Status::Success.to_string());
        assert_eq!(ctx.health_stats().payout_window(now).succeeded, 0);
        assert_eq!(
            ctx.health_stats().last_success_in_memory(),
            Some(settled_at)
        );
    }

    /// Without LND's time, a recovered outcome stays out of the
    /// time-bounded metrics; the order is still finalized or re-armed.
    #[tokio::test]
    async fn a_reconciled_outcome_without_lnds_time_is_not_counted() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let now = chrono::Utc::now().timestamp();

        let (paid, hash, token) = settled_order_with_marker(&pool).await;
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Succeeded),
            error: false,
            resolved_at: None,
            proof: None,
        };
        reconcile_inflight_payout(&ctx, &mut ln, paid, &hash, Some(token))
            .await
            .unwrap();
        let db_order = Order::by_id(&pool, paid).await.unwrap().unwrap();
        assert_eq!(db_order.status, Status::Success.to_string());
        assert!(ctx.health_stats().last_success_in_memory().is_none());

        let (failed, hash, token) = settled_order_with_marker(&pool).await;
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Failed),
            error: false,
            resolved_at: None,
            proof: None,
        };
        reconcile_inflight_payout(&ctx, &mut ln, failed, &hash, Some(token))
            .await
            .unwrap();
        assert!(marker_of(&pool, failed).await.is_none(), "re-armed");

        let window = ctx.health_stats().payout_window(now);
        assert_eq!(window.attempts(), 0);
    }

    /// An hours-old failure recovered by reconciliation cannot trip the
    /// failure-rate rule; a recent one counts.
    #[tokio::test]
    async fn a_reconciled_failure_is_counted_at_lnds_time() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let now = chrono::Utc::now().timestamp();
        for resolved_at in [now - 3 * 3600, now - 60] {
            let (id, hash, _) = settled_order_with_marker(&pool).await;
            // The claim precedes the send, and the send the failure.
            let token = resolved_at - 10;
            sqlx::query("UPDATE orders SET payout_claimed_at = ? WHERE id = ?")
                .bind(token)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            let mut ln = StubLnClient {
                status: Some(PaymentStatus::Failed),
                error: false,
                resolved_at: Some(resolved_at),
                proof: None,
            };
            reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
                .await
                .unwrap();
        }

        assert_eq!(ctx.health_stats().payout_window(now).failed, 1);
    }

    /// Stamp the claim of `id` as `secs` old, returning the new token.
    async fn age_claim(pool: &SqlitePool, id: uuid::Uuid, secs: i64) -> i64 {
        let claimed_at = chrono::Utc::now().timestamp() - secs;
        sqlx::query("UPDATE orders SET payout_claimed_at = ? WHERE id = ?")
            .bind(claimed_at)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        claimed_at
    }

    /// LND that answers "no record" only once a claim made at `claimed_at` is
    /// past the wait.
    struct SlowNoRecordStub {
        claimed_at: i64,
    }

    impl PayoutStatusLookup for SlowNoRecordStub {
        fn lookup_payment_with_proof<'a>(
            &'a mut self,
            _payment_hash: &'a [u8],
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Option<PayoutLookup>, MostroError>>
                    + Send
                    + 'a,
            >,
        > {
            let past_the_wait = self.claimed_at + UNREGISTERED_PAYOUT_WAIT_SECS;
            Box::pin(async move {
                while chrono::Utc::now().timestamp() < past_the_wait {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Ok(None)
            })
        }
    }

    /// CodeRabbit review on #1210: an answer asked for during the wait is not
    /// trusted because it arrived after it. The next reconciliation asks again.
    #[tokio::test]
    async fn a_lookup_started_during_the_wait_does_not_release_the_claim() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, _) = settled_order_with_marker(&pool).await;
        let claimed_at = age_claim(&pool, id, UNREGISTERED_PAYOUT_WAIT_SECS - 2).await;
        let mut ln = SlowNoRecordStub { claimed_at };

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(claimed_at))
            .await
            .unwrap();
        assert!(marker_of(&pool, id).await.is_some(), "claim kept");

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(claimed_at))
            .await
            .unwrap();
        assert!(marker_of(&pool, id).await.is_none(), "claim released");
    }

    /// A payout LND has no record of is not given up while LND may still
    /// register it: no retry, no replacement invoice, no failure counted.
    /// Once the wait is over it is a failure like any other, counted once.
    #[tokio::test]
    async fn a_payout_without_an_lnd_record_is_released_only_after_the_wait() {
        init_global_config();
        for status in [None, Some(PaymentStatus::Unknown)] {
            let pool = create_test_pool().await;
            let ctx = build_ctx(&pool);
            let (id, hash, _) = settled_order_with_marker(&pool).await;
            let mut ln = StubLnClient {
                status,
                error: false,
                resolved_at: None,
                proof: None,
            };

            let token = age_claim(&pool, id, UNREGISTERED_PAYOUT_WAIT_SECS - 30).await;
            reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
                .await
                .unwrap();

            assert_eq!(marker_of(&pool, id).await.as_deref(), Some(hash.as_str()));
            let mut order = Order::by_id(&pool, id).await.unwrap().unwrap();
            assert!(!order.failed_payment);
            assert_eq!(order.payment_attempts, 0);
            assert!(crate::db::find_failed_payment(&pool)
                .await
                .unwrap()
                .is_empty());
            assert!(!queued_actions_for(id)
                .await
                .contains(&Action::PaymentFailed));
            order.buyer_invoice = Some("lnbc-another".to_string());
            let msg = Message::new_order(Some(id), None, None, Action::AddInvoice, None);
            assert!(matches!(
                crate::app::add_invoice::pay_new_invoice(&mut order, &pool, &msg).await,
                Err(MostroCantDo(CantDoReason::NotAllowedByStatus))
            ));

            let token = age_claim(&pool, id, UNREGISTERED_PAYOUT_WAIT_SECS).await;
            reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
                .await
                .unwrap();

            assert!(marker_of(&pool, id).await.is_none(), "released");
            let order = Order::by_id(&pool, id).await.unwrap().unwrap();
            assert!(order.failed_payment, "retry re-armed");
            assert_eq!(order.payment_attempts, 1);
        }
    }

    /// On a retry of the same invoice, the lookup returns the record of the
    /// attempt before until LND registers the new one. That record is no
    /// answer about the retry, so its claim waits like one without a record.
    #[tokio::test]
    async fn an_earlier_attempts_failure_does_not_release_a_recent_retry() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::Failed),
            error: false,
            resolved_at: Some(token),
            proof: None,
        };
        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();
        assert!(marker_of(&pool, id).await.is_none(), "its own failure");

        crate::db::claim_order_payout(&pool, id, &hash)
            .await
            .unwrap()
            .expect("the retry claims the payout");
        let token = age_claim(&pool, id, UNREGISTERED_PAYOUT_WAIT_SECS - 30).await;
        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();

        assert_eq!(marker_of(&pool, id).await.as_deref(), Some(hash.as_str()));
        let now = chrono::Utc::now().timestamp();
        assert_eq!(ctx.health_stats().payout_window(now).failed, 1);

        // A new record is this retry's own failure: no wait.
        ln.resolved_at = Some(token + 1);
        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();
        assert!(marker_of(&pool, id).await.is_none(), "released");
        assert_eq!(ctx.health_stats().payout_window(now).failed, 2);
    }

    #[tokio::test]
    async fn reconcile_inflight_is_a_noop() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (id, hash, token) = settled_order_with_marker(&pool).await;
        let mut ln = StubLnClient {
            status: Some(PaymentStatus::InFlight),
            error: false,
            resolved_at: Some(chrono::Utc::now().timestamp()),
            proof: None,
        };

        reconcile_inflight_payout(&ctx, &mut ln, id, &hash, Some(token))
            .await
            .unwrap();

        assert_eq!(
            marker_of(&pool, id).await.as_deref(),
            Some(hash.as_str()),
            "an in-flight payout keeps its marker"
        );
        let db_order = Order::by_id(&pool, id).await.unwrap().unwrap();
        assert_eq!(db_order.status, Status::SettledHoldInvoice.to_string());
        assert!(!db_order.failed_payment, "in-flight must not re-arm retry");
    }

    #[tokio::test]
    async fn reconcile_malformed_hash_rearms_without_lookup() {
        init_global_config();
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = fiat_sent_sell_order(seller, buyer);
        order.status = Status::SettledHoldInvoice.to_string();
        let order = order.create(&pool).await.unwrap();
        // Force a corrupt (non-32-byte) marker directly.
        sqlx::query(
            "UPDATE orders SET payout_payment_hash = ?, payout_claimed_at = ? WHERE id = ?",
        )
        .bind("abc")
        .bind(1000_i64)
        .bind(order.id)
        .execute(&pool)
        .await
        .unwrap();

        // Stub set to error to prove it is never consulted for a malformed hash.
        let mut ln = StubLnClient {
            status: None,
            error: true,
            resolved_at: Some(chrono::Utc::now().timestamp()),
            proof: None,
        };
        reconcile_inflight_payout(&ctx, &mut ln, order.id, "abc", Some(1000))
            .await
            .unwrap();

        assert!(
            marker_of(&pool, order.id).await.is_none(),
            "malformed marker cleared"
        );
        let db_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert!(db_order.failed_payment, "malformed marker re-arms retry");
    }
}
