//! Dev fee payment processing.
//!
//! Handles the full lifecycle of development fee payments: resolving LNURL
//! invoices, sending Lightning payments, crash recovery, and idempotency
//! checks to prevent duplicate payments (#620). The scheduler calls
//! [`run_dev_fee_cycle`] once per tick; all state‑machine logic lives here.
//!
//! # Full cycle of dev fee payment
//!
//! Each tick runs four phases in order. Later phases rely on DB state left
//! by earlier ones.
//!
//! ## Phase 1: Stale PENDING cleanup
//!
//! Orders with `dev_fee_payment_hash` like `PENDING-{uuid}-{ts}` older than
//! 5 minutes are reset (hash cleared, `dev_fee_paid = false`). They become
//! eligible again for Phase 4 once any retry backoff has elapsed.
//!
//! ## Phase 2: Verify confirmed orders
//!
//! Orders already marked `dev_fee_paid = 1` with a real (non-PENDING) hash
//! are re-checked against the LN node. On daemon restart the in-memory
//! `confirmed` set is empty, so every paid order is verified once. If LN
//! reports success, the order is added to `confirmed`. Failed/Unknown are
//! not reset to avoid duplicate payments (LNURL gives a new invoice each time).
//!
//! ## Phase 3: Recover partial payments
//!
//! Orders with a real payment hash but `dev_fee_paid = 0` are “partial”:
//! the daemon stored the hash and then crashed before LND confirmed. This
//! phase checks LN status for that hash. If **Succeeded**, the order is
//! updated to paid and added to `confirmed`. If **Failed**, the failure is
//! counted once per hash and its backoff is stored before clearing the hash.
//! A new invoice can be attempted once that backoff has elapsed. A failed
//! backoff write or an InFlight/Unknown result leaves the hash in place.
//!
//! ## Phase 4: Process new dev fee payments
//!
//! Orders with no existing payment hash (NULL or empty) and no future retry
//! deadline are processed:
//!
//! 1. **Claim** — Atomic DB update sets `dev_fee_payment_hash` to a unique
//!    `PENDING-{uuid}-{ts}`, rechecking the deadline so only an eligible
//!    order can be claimed by one scheduler cycle.
//! 2. **Resolve** — LNURL resolution for the dev fee lightning address yields
//!    a payment request and the real payment hash. On failure or timeout,
//!    the backoff is stored before releasing the PENDING claim. If that
//!    write fails, the claim is retained until stale-marker cleanup.
//! 3. **Store hash** — The real hash is written to the DB (with
//!    `dev_fee_paid` still false) *before* sending the payment. If the daemon
//!    crashes after this, Phase 3 will find the hash and verify with LND on
//!    the next run.
//! 4. **Send payment** — Lightning payment is sent (50s timeout). Outcome:
//!    - **Success** — DB is updated to reflect payment, order is added to
//!      `confirmed`, and an audit event may be published.
//!    - **Failure** — The failure is recorded while the hash is kept so
//!      the idempotency check (Phase 3 next cycle) can verify with LND.
//!    - **Timeout** — LN status is checked; if Succeeded, order is updated
//!      and confirmed; if Failed, backoff is stored before clearing the hash;
//!      InFlight/Unknown leave the hash in place to avoid duplicates.
//!
//! Key principle: the real payment hash is always stored before sending, and
//! recovery paths (Phase 3 and timeout handling) query LND by that hash
//! instead of resolving a new invoice, preventing double payment.
//!
//! ## Retry backoff
//!
//! Every failed attempt (LNURL resolution, payment failure, a timeout that
//! LND confirms as failed, or a payment the next cycle's recovery finds
//! failed) is recorded per order with [`record_dev_fee_failure`], once per
//! payment hash: it bumps `dev_fee_failed_attempts` and sets
//! `dev_fee_next_attempt_at`, before which `find_unpaid_dev_fees` does not
//! hand the order to Phase 4. The delay doubles from
//! [`DEV_FEE_RETRY_BASE_SECS`] up to [`DEV_FEE_RETRY_MAX_SECS`], with jitter
//! so orders that failed together do not retry together. Without it, a node
//! that cannot pay (2026-10-14: LND stuck on a stale chain) re-resolves and
//! re-sends every unpaid dev fee every cycle, hundreds of failed payments an
//! hour (#1063).

use crate::app::health::lnd_sync::LndSyncState;
use crate::config::constants::DEV_FEE_LIGHTNING_ADDRESS;
use crate::db::find_unpaid_dev_fees;
use crate::lightning::invoice::{decode_invoice, validate_payout_invoice};
use crate::lightning::LndConnector;
use crate::lnurl::resolv_ln_address;
use crate::util::{bytes_to_string, publish_dev_fee_audit_event};

use chrono::Utc;
use mostro_core::error::MostroError;
use mostro_core::error::MostroError::MostroInternalErr;
use mostro_core::error::ServiceError;
use mostro_core::order::Order;
use nostr_sdk::prelude::ToBech32;
use nostr_sdk::prelude::{Keys, PublicKey};
use sqlx::SqlitePool;
use std::collections::HashSet;
use tokio::sync::mpsc::channel;
use tracing::{debug, error, info, warn};

/// Delay before retrying a dev fee after its first failed attempt, seconds.
pub(crate) const DEV_FEE_RETRY_BASE_SECS: i64 = 60;
/// Longest delay between two attempts for the same dev fee, seconds.
pub(crate) const DEV_FEE_RETRY_MAX_SECS: i64 = 3_600;
/// Share of the delay added at random, so that dev fees that failed in the
/// same cycle spread out instead of retrying as one burst.
const DEV_FEE_RETRY_JITTER: f64 = 0.25;

// ── Public entry point ──────────────────────────────────────────────────

/// Whether a node on `networks` (LND `GetInfo` chains) pays dev fees at all.
///
/// [`DEV_FEE_LIGHTNING_ADDRESS`] only issues mainnet invoices, so on any
/// other chain every cycle would resolve it over LNURL just to reject the
/// invoice for the wrong currency (#1039). Unknown chains fail closed.
pub fn dev_fee_payments_enabled(networks: &[String]) -> bool {
    networks.first().map(String::as_str) == Some("mainnet")
}

/// Run one full dev‑fee processing cycle.
///
/// Called by the scheduler every tick. Phases run sequentially so each
/// phase can rely on the DB state left by the previous one.
#[mutants::skip]
pub async fn run_dev_fee_cycle(
    pool: &SqlitePool,
    ln_client: &mut LndConnector,
    confirmed: &mut HashSet<uuid::Uuid>,
    unverifiable: &mut HashSet<uuid::Uuid>,
    keys: &Keys,
    lnd_sync: &LndSyncState,
) {
    info!("Checking for unpaid development fees");

    cleanup_stale_pending_markers(pool).await;
    verify_confirmed_orders(pool, ln_client, confirmed, unverifiable).await;
    recover_partial_payments(pool, ln_client, confirmed).await;
    process_new_dev_fee_payments(pool, ln_client, confirmed, keys, lnd_sync).await;
}

// ── Phase 1: Stale PENDING cleanup ──────────────────────────────────────

/// Release every PENDING claim marker, whatever its age, and return how
/// many were released.
///
/// Only for nodes where [`dev_fee_payments_enabled`] is false: the dev fee
/// job never starts there, so nothing can be holding a claim, and a marker
/// left by an interrupted run would otherwise never be cleared. The
/// node-identity guard counts it as an in-flight dev fee and would block a
/// node change (#1039). A PENDING marker means no payment reached LND yet
/// (the real hash replaces it before sending), so releasing it is safe;
/// real payment hashes need LND to be verified and are left alone.
pub async fn release_all_pending_claims(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    sqlx::query(
        "UPDATE orders SET dev_fee_payment_hash = NULL \
         WHERE dev_fee_paid = 0 AND dev_fee_payment_hash LIKE 'PENDING-%'",
    )
    .execute(pool)
    .await
    .map(|result| result.rows_affected())
}

/// Reset PENDING markers older than `CLEANUP_TTL_SECS` so those orders
/// become eligible for a fresh payment attempt once any backoff has elapsed.
async fn cleanup_stale_pending_markers(pool: &SqlitePool) {
    const CLEANUP_TTL_SECS: u64 = 300; // 5 minutes
    let now_unix = Utc::now().timestamp() as u64;

    let pending_orders = match sqlx::query_as::<_, Order>(
        "SELECT * FROM orders WHERE dev_fee_payment_hash LIKE 'PENDING-%'",
    )
    .fetch_all(pool)
    .await
    {
        Ok(orders) => orders,
        Err(e) => {
            error!("Failed to query stale PENDING orders: {:?}", e);
            return;
        }
    };

    let mut stale_count = 0u32;

    for pending_order in pending_orders {
        let order_id = pending_order.id;
        let marker = pending_order
            .dev_fee_payment_hash
            .as_deref()
            .unwrap_or_default();

        let pending_ts = parse_pending_timestamp(marker);

        let is_stale = match pending_ts {
            Some(ts) => now_unix.saturating_sub(ts) >= CLEANUP_TTL_SECS,
            None => {
                warn!(
                    "Order {} has legacy PENDING marker without timestamp, treating as stale",
                    order_id
                );
                true
            }
        };

        if !is_stale {
            continue;
        }

        stale_count += 1;
        let age_display = pending_ts
            .map(|ts| format!("{}s", now_unix.saturating_sub(ts)))
            .unwrap_or_else(|| "unknown (legacy)".to_string());

        warn!(
            "Resetting stale PENDING order {} (age: {})",
            order_id, age_display
        );

        // Targeted update: only touch dev fee columns, and only if marker still matches.
        match sqlx::query(
            "UPDATE orders
             SET dev_fee_paid = 0, dev_fee_payment_hash = NULL
             WHERE id = ? AND dev_fee_payment_hash = ?",
        )
        .bind(order_id)
        .bind(marker)
        .execute(pool)
        .await
        {
            Ok(result) => {
                if result.rows_affected() > 0 {
                    info!(
                        "Reset stale PENDING for order {}, will retry payment",
                        order_id
                    );
                } else {
                    warn!(
                        "Skipping stale PENDING reset for order {}: marker changed concurrently",
                        order_id
                    );
                }
            }
            Err(e) => {
                error!(
                    "Failed to reset stale PENDING for order {}: {:?}",
                    order_id, e
                );
            }
        }
    }

    if stale_count > 0 {
        warn!(
            "Reset {} stale PENDING dev fee orders (TTL: {}s)",
            stale_count, CLEANUP_TTL_SECS
        );
    }
}

// ── Phase 2: Verify already‑paid orders against LN node ────────────────

/// For orders marked `dev_fee_paid=1` with a real hash, confirm the
/// payment actually succeeded on the LN node. On daemon restart the
/// `confirmed` set is empty so every paid order gets re‑checked once.
///
/// A hash the connected node has never seen (`NotOnThisNode` — after a
/// Lightning node migration, every dev fee paid by the old node) cannot be
/// verified by asking again: such orders go into `unverifiable` and are
/// skipped for the rest of the process lifetime instead of costing one
/// LND round-trip and one warning per cycle each (#946). They are re-tried
/// once after the next restart, like everything else.
async fn verify_confirmed_orders(
    pool: &SqlitePool,
    ln_client: &mut LndConnector,
    confirmed: &mut HashSet<uuid::Uuid>,
    unverifiable: &mut HashSet<uuid::Uuid>,
) {
    let real_hash_orders = match sqlx::query_as::<_, Order>(
        "SELECT * FROM orders
         WHERE dev_fee_paid = 1
           AND dev_fee_payment_hash IS NOT NULL
           AND dev_fee_payment_hash NOT LIKE 'PENDING-%'
           AND (status = 'settled-hold-invoice' OR status = 'success')",
    )
    .fetch_all(pool)
    .await
    {
        Ok(orders) => orders,
        Err(e) => {
            error!("Failed to query confirmed dev fee orders: {:?}", e);
            return;
        }
    };

    let mut not_on_this_node = 0u32;
    for real_hash_order in real_hash_orders {
        let order_id = real_hash_order.id;

        if !needs_verification(&order_id, confirmed, unverifiable) {
            continue;
        }

        match check_dev_fee_payment_status(&real_hash_order, ln_client).await {
            DevFeePaymentState::Succeeded => {
                confirmed.insert(order_id);
            }
            DevFeePaymentState::NotOnThisNode => {
                unverifiable.insert(order_id);
                not_on_this_node += 1;
            }
            DevFeePaymentState::Failed { .. } => {
                // Do NOT reset orders with real payment hashes. LND may report
                // "Failed" for payments that haven't been fully indexed yet.
                // Resetting prematurely causes duplicate payments because LNURL
                // resolution generates a NEW invoice every time (see #620).
                warn!(
                    "Dev fee payment reported as Failed for order {} (hash: {:?}), \
                     NOT resetting to avoid duplicate payment risk. \
                     Manual review may be needed.",
                    order_id, real_hash_order.dev_fee_payment_hash
                );
            }
            DevFeePaymentState::InFlight | DevFeePaymentState::Unknown => {}
        }
    }
    if not_on_this_node > 0 {
        info!(
            "{} paid dev fee(s) are unknown to the connected Lightning node (paid by a \
             previous node, or payment history pruned); left as paid, not re-checked \
             until restart",
            not_on_this_node
        );
    }
}

/// The Phase 2 skip guard: an order is queried against LND only if it is
/// neither confirmed nor parked as unverifiable. Kept as a function so the
/// guard has a unit test that fails if either set stops being honoured
/// (the flood of #946 was exactly "ask LND again every cycle").
fn needs_verification(
    order_id: &uuid::Uuid,
    confirmed: &HashSet<uuid::Uuid>,
    unverifiable: &HashSet<uuid::Uuid>,
) -> bool {
    !confirmed.contains(order_id) && !unverifiable.contains(order_id)
}

// ── Phase 3: Recover partial payments (hash stored, not yet confirmed) ──
//
// Scope note on the `unverifiable` cache: it is deliberately Phase 2 only.
// Phase 2 rows are `dev_fee_paid = 1` — money already accounted for; an
// unknown hash there changes nothing, so silencing it is safe. Phase 3 and
// the send-timeout path deal with `dev_fee_paid = 0` rows that still carry
// a hash: an unknown hash there means a dev fee whose fate is undecided
// (sent by a previous node, or never registered by this one), i.e. an
// operator problem. Those warnings stay per cycle on purpose so they are
// not lost; resolving them is a separate decision (see #946 discussion).

/// Orders that have a real payment hash but `dev_fee_paid=0` represent
/// a crash between "store hash" and "receive LND confirmation". This is
/// the PRIMARY defense against duplicate payments (#620): reuse the
/// existing hash instead of resolving a new LNURL invoice.
async fn recover_partial_payments(
    pool: &SqlitePool,
    ln_client: &mut LndConnector,
    confirmed: &mut HashSet<uuid::Uuid>,
) {
    let hash_orders = match sqlx::query_as::<_, Order>(
        "SELECT * FROM orders
         WHERE (status = 'settled-hold-invoice' OR status = 'success')
           AND dev_fee > 0
           AND dev_fee_paid = 0
           AND dev_fee_payment_hash IS NOT NULL
           AND dev_fee_payment_hash != ''
           AND dev_fee_payment_hash NOT LIKE 'PENDING-%'",
    )
    .fetch_all(pool)
    .await
    {
        Ok(orders) => orders,
        Err(e) => {
            error!("Failed to query partial-payment orders: {:?}", e);
            return;
        }
    };

    for hash_order in hash_orders {
        let order_id = hash_order.id;
        let existing_hash = hash_order.dev_fee_payment_hash.clone().unwrap_or_default();

        info!(
            "Order {} has existing payment hash '{}' but dev_fee_paid=0, checking LN status",
            order_id, existing_hash
        );

        match check_dev_fee_payment_status(&hash_order, ln_client).await {
            DevFeePaymentState::Succeeded => {
                info!(
                    "Order {} payment already succeeded (hash {}), marking as paid",
                    order_id, existing_hash
                );
                // Targeted update: mark paid only, without touching unrelated order columns.
                match sqlx::query(
                    "UPDATE orders
                     SET dev_fee_paid = 1
                     WHERE id = ? AND dev_fee_paid = 0 AND dev_fee_payment_hash = ?",
                )
                .bind(order_id)
                .bind(&existing_hash)
                .execute(pool)
                .await
                {
                    Ok(result) => {
                        if result.rows_affected() > 0 {
                            confirmed.insert(order_id);
                            if let Ok(updated) =
                                sqlx::query_as::<_, Order>("SELECT * FROM orders WHERE id = ?")
                                    .bind(order_id)
                                    .fetch_one(pool)
                                    .await
                            {
                                if let Err(e) =
                                    publish_dev_fee_audit_event(&updated, &existing_hash).await
                                {
                                    warn!(
                                        "Failed to publish audit event for recovered order {}: {:?}",
                                        order_id, e
                                    );
                                }
                            }
                        } else {
                            // Already updated (or hash changed). If it's already paid, confirm it.
                            if let Ok(is_paid) = sqlx::query_scalar::<_, i32>(
                                "SELECT dev_fee_paid FROM orders WHERE id = ?",
                            )
                            .bind(order_id)
                            .fetch_one(pool)
                            .await
                            {
                                if is_paid != 0 {
                                    confirmed.insert(order_id);
                                }
                            }
                        }
                    }
                    Err(e) => {
                        error!(
                            "Failed to mark order {} as paid after confirming payment: {:?}",
                            order_id, e
                        );
                    }
                }
            }
            DevFeePaymentState::Failed { resolved_at } => {
                info!(
                    "Order {} existing payment failed (hash {}), clearing for retry",
                    order_id, existing_hash
                );
                clear_failed_payment_hash(pool, order_id, &existing_hash, resolved_at).await;
            }
            DevFeePaymentState::InFlight => {
                info!(
                    "Order {} payment still in-flight (hash {}), skipping",
                    order_id, existing_hash
                );
            }
            DevFeePaymentState::Unknown | DevFeePaymentState::NotOnThisNode => {
                warn!(
                    "Order {} payment status unknown (hash {}), skipping to avoid duplicate",
                    order_id, existing_hash
                );
            }
        }
    }
}

// ── Phase 4: Process genuinely new (unclaimed) orders ──────────────────

/// Claim, resolve LNURL invoice, store hash, and send payment for orders
/// that have no existing payment hash.
async fn process_new_dev_fee_payments(
    pool: &SqlitePool,
    ln_client: &mut LndConnector,
    confirmed: &mut HashSet<uuid::Uuid>,
    keys: &Keys,
    lnd_sync: &LndSyncState,
) {
    let unpaid_orders = match find_unpaid_dev_fees(pool).await {
        Ok(orders) => orders,
        Err(e) => {
            error!("Failed to query unpaid dev fee orders: {:?}", e);
            return;
        }
    };
    info!("Found {} orders with unpaid dev fees", unpaid_orders.len());

    for order in unpaid_orders {
        let order_id = order.id;

        // A pass can take minutes (20 s to resolve, 50 s to send, per order):
        // stop as soon as our node can no longer pay (#1063).
        if lnd_sync.defers_outgoing_payments(Utc::now().timestamp()) {
            warn!("Stopping the dev fee pass: LND is not synced to chain or not reachable");
            break;
        }

        // STEP 0: Atomically claim this order to prevent duplicate processing.
        let now_ts = Utc::now().timestamp() as u64;
        let pending_marker = format!("PENDING-{}-{}", uuid::Uuid::new_v4(), now_ts);

        match try_claim_order_for_dev_fee(pool, order_id, &pending_marker).await {
            Ok(false) => {
                info!(
                    "Order {} already claimed by another cycle, skipping",
                    order_id
                );
                continue;
            }
            Err(e) => {
                error!(
                    "Failed to claim order {} for dev fee payment: {:?}",
                    order_id, e
                );
                continue;
            }
            Ok(true) => {
                info!("Claimed order {} with marker {}", order_id, pending_marker);
            }
        }

        // STEP 1: Resolve invoice and extract real payment hash.
        info!("Resolving dev fee invoice for order {}", order_id);

        let (payment_request, payment_hash_hex) = match tokio::time::timeout(
            std::time::Duration::from_secs(20),
            resolve_dev_fee_invoice(&order, keys),
        )
        .await
        {
            Ok(Ok(result)) => result,
            Ok(Err(e)) => {
                error!(
                    "Failed to resolve dev fee invoice for order {}: {:?}",
                    order_id, e
                );
                release_failed_claim(pool, order_id, &pending_marker).await;
                continue;
            }
            Err(_) => {
                error!(
                    "Dev fee invoice resolution timeout (20s) for order {}",
                    order_id
                );
                release_failed_claim(pool, order_id, &pending_marker).await;
                continue;
            }
        };

        // Resolving the invoice can take up to 20 s: check again before the
        // real hash is stored (only a DB write separates it from the send),
        // and give the order back if payments are deferred now. Nothing was
        // sent, so this is not a failure. Releasing the PENDING marker rather
        // than a real hash keeps it self-healing: if the release fails, Phase
        // 1 resets the stale marker, whereas recovery leaves alone a real hash
        // LND never saw.
        if release_if_deferred(pool, lnd_sync, order_id, &pending_marker).await {
            break;
        }

        // STEP 2: Store real payment hash BEFORE sending payment (leave dev_fee_paid false).
        // If daemon crashes after this point, Phase 3 will find the hash
        // on the next cycle and verify with LND.
        info!(
            "Storing payment hash {} for order {}",
            payment_hash_hex, order_id
        );
        let updated =
            match store_payment_hash(pool, order_id, &pending_marker, &payment_hash_hex).await {
                Err(e) => {
                    error!(
                        "Failed to store payment hash for order {}: {:?}",
                        order_id, e
                    );
                    release_pending_claim(pool, order_id, &pending_marker).await;
                    continue;
                }
                Ok(updated) => updated,
            };

        if !updated {
            warn!(
                "Order {}: cannot store dev fee payment hash; PENDING marker changed concurrently",
                order_id
            );
            continue;
        }

        let order = match sqlx::query_as::<_, Order>("SELECT * FROM orders WHERE id = ?")
            .bind(order_id)
            .fetch_one(pool)
            .await
        {
            Err(e) => {
                error!(
                    "Failed to reload order {} after storing payment hash: {:?}",
                    order_id, e
                );
                continue;
            }
            Ok(updated_order) => {
                info!("Order {} marked with real payment hash", order_id);
                updated_order
            }
        };

        // STEP 3: Send payment with pre-resolved invoice.
        match tokio::time::timeout(
            std::time::Duration::from_secs(50),
            send_dev_fee_payment(&order, &payment_request, ln_client),
        )
        .await
        {
            Ok(Ok(payment_hash)) => {
                handle_payment_success(order, pool, confirmed, &payment_hash).await;
            }
            Ok(Err(e)) => {
                handle_payment_failure(order, pool, order_id, &e).await;
            }
            Err(_) => {
                handle_payment_timeout(order, pool, ln_client, confirmed).await;
            }
        }
    }
}

// ── Payment outcome handlers ────────────────────────────────────────────

async fn handle_payment_success(
    mut order: Order,
    pool: &SqlitePool,
    confirmed: &mut HashSet<uuid::Uuid>,
    payment_hash: &str,
) {
    let order_id = order.id;
    let dev_fee_amount = order.dev_fee;

    if order.dev_fee_payment_hash.as_deref() != Some(payment_hash) {
        warn!(
            "Order {}: LND returned hash '{}' differs from stored hash '{:?}', using LND's value",
            order_id, payment_hash, order.dev_fee_payment_hash
        );
        order.dev_fee_payment_hash = Some(payment_hash.to_string());
    }
    // We only set dev_fee_paid to true if the payment hash is correct
    order.dev_fee_paid = true;

    info!("Payment succeeded for order {}, verifying DB", order_id);

    match sqlx::query(
        "UPDATE orders
         SET dev_fee_paid = 1, dev_fee_payment_hash = ?
         WHERE id = ? AND dev_fee_paid = 0",
    )
    .bind(payment_hash)
    .bind(order_id)
    .execute(pool)
    .await
    {
        Err(e) => {
            error!(
                "CRITICAL: Dev fee PAID for order {} but DB update FAILED",
                order_id
            );
            error!("   Payment amount: {} sats", dev_fee_amount);
            error!("   Payment hash: {}", payment_hash);
            error!("   Database error: {:?}", e);
            error!("   ACTION REQUIRED: Manual reconciliation");
        }
        Ok(result) => {
            if result.rows_affected() == 0 {
                // Already updated concurrently; still consider it confirmed if DB shows paid.
                if let Ok(is_paid) =
                    sqlx::query_scalar::<_, i32>("SELECT dev_fee_paid FROM orders WHERE id = ?")
                        .bind(order_id)
                        .fetch_one(pool)
                        .await
                {
                    if is_paid != 0 {
                        confirmed.insert(order_id);
                    }
                }
                return;
            }
            info!("Dev fee payment completed for order {}", order_id);
            info!("   Amount: {} sats, Hash: {}", dev_fee_amount, payment_hash);
            confirmed.insert(order_id);

            if let Ok(verified_order) =
                sqlx::query_as::<_, Order>("SELECT * FROM orders WHERE id = ?")
                    .bind(order_id)
                    .fetch_one(pool)
                    .await
            {
                info!(
                    "VERIFICATION: order_id={}, dev_fee_paid={}, hash={:?}",
                    verified_order.id,
                    verified_order.dev_fee_paid,
                    verified_order.dev_fee_payment_hash
                );

                if let Err(e) = publish_dev_fee_audit_event(&verified_order, payment_hash).await {
                    warn!(
                        "Failed to publish audit event for order {}: {:?}",
                        order_id, e
                    );
                }
            }
        }
    }
}

async fn handle_payment_failure(
    order: Order,
    pool: &SqlitePool,
    order_id: uuid::Uuid,
    e: &MostroError,
) {
    // Do NOT clear the hash. The idempotency check (Phase 3) on the next
    // cycle will verify with LND and clear if truly failed. This prevents
    // a race where "failed" is reported prematurely.
    error!(
        "Dev fee payment failed for order {} - error: {:?}",
        order_id, e
    );
    // An attempt was sent: its failure, once LND confirms it, must count
    // even if the invoice (and hash) is the same as a counted one.
    forget_counted_failure(pool, order_id).await;
    warn!(
        "Keeping payment hash for order {} to let idempotency check verify on next cycle",
        order_id
    );
    // Targeted no-op-ish update: never revert paid orders to unpaid.
    if let Err(db_err) = sqlx::query(
        "UPDATE orders
         SET dev_fee_paid = 0
         WHERE id = ? AND dev_fee_paid = 0",
    )
    .bind(order_id)
    .execute(pool)
    .await
    {
        error!(
            "Failed to update order {} after payment failure: {:?}",
            order_id, db_err
        );
    }
    // The hash is kept either way; on an error Phase 3 records it next cycle.
    let _ = record_dev_fee_failure(pool, order_id, order.dev_fee_payment_hash.as_deref()).await;
}

async fn handle_payment_timeout(
    order: Order,
    pool: &SqlitePool,
    ln_client: &mut LndConnector,
    confirmed: &mut HashSet<uuid::Uuid>,
) {
    let order_id = order.id;
    let dev_fee = order.dev_fee;
    warn!(
        "Dev fee payment timeout (50s) for order {} ({} sats), checking LN status",
        order_id, dev_fee
    );
    // An attempt was sent (see `forget_counted_failure`).
    forget_counted_failure(pool, order_id).await;

    match check_dev_fee_payment_status(&order, ln_client).await {
        DevFeePaymentState::Succeeded => {
            info!(
                "Payment actually succeeded for order {} despite timeout",
                order_id
            );
            if let Err(e) = sqlx::query(
                "UPDATE orders
                 SET dev_fee_paid = 1
                 WHERE id = ? AND dev_fee_paid = 0 AND dev_fee_payment_hash = ?",
            )
            .bind(order_id)
            .bind(order.dev_fee_payment_hash.as_deref().unwrap_or_default())
            .execute(pool)
            .await
            {
                error!(
                    "Payment succeeded but failed to update DB for order {}: {:?}",
                    order_id, e
                );
            }
            confirmed.insert(order_id);
        }
        DevFeePaymentState::InFlight => {
            warn!(
                "Payment still in-flight for order {}, keeping hash",
                order_id
            );
        }
        DevFeePaymentState::Failed { resolved_at } => {
            info!(
                "Payment confirmed failed for order {}, clearing hash for retry",
                order_id
            );
            clear_failed_payment_hash(
                pool,
                order_id,
                order.dev_fee_payment_hash.as_deref().unwrap_or_default(),
                resolved_at,
            )
            .await;
        }
        DevFeePaymentState::Unknown | DevFeePaymentState::NotOnThisNode => {
            warn!(
                "Cannot determine payment status for order {}, keeping hash to avoid duplicate",
                order_id
            );
        }
    }
}

// ── Helpers ─────────────────────────────────────────────────────────────

/// Delay before the next attempt for a dev fee that has failed
/// `failed_attempts` times in a row (`>= 1`), in seconds.
///
/// Doubles from [`DEV_FEE_RETRY_BASE_SECS`] up to [`DEV_FEE_RETRY_MAX_SECS`],
/// then adds `jitter` (in `[0, 1)`) times [`DEV_FEE_RETRY_JITTER`] of it.
/// Pure so the schedule is under test; the caller supplies the randomness.
pub(crate) fn dev_fee_retry_delay_secs(failed_attempts: i64, jitter: f64) -> i64 {
    let doublings = failed_attempts.saturating_sub(1).clamp(0, 30) as u32;
    let delay = DEV_FEE_RETRY_BASE_SECS
        .saturating_mul(1_i64 << doublings)
        .min(DEV_FEE_RETRY_MAX_SECS);
    let jitter = jitter.clamp(0.0, 1.0);
    delay + (delay as f64 * DEV_FEE_RETRY_JITTER * jitter) as i64
}

/// Record a failed attempt for `order_id`: bump `dev_fee_failed_attempts` and
/// push `dev_fee_next_attempt_at` out by [`dev_fee_retry_delay_secs`], so
/// [`find_unpaid_dev_fees`] skips the order until then. Never touches a paid
/// order. Persistence errors are logged and returned so callers can keep
/// the claim or payment hash until recovery can safely retry the operation.
///
/// `payment_hash` is the hash of the attempt that failed, when there is one.
/// A failure is counted once per hash: the send that fails and the next
/// cycle's recovery, which sees the same hash `Failed` in LND, both report
/// it. A failure without a hash (the LNURL invoice could not be resolved) is
/// always counted.
///
/// The count is incremented by one `UPDATE ... RETURNING`, so concurrent
/// failures never overwrite each other, and the deadline is written in the
/// same transaction ([`count_dev_fee_failure`]). Callers release the claim
/// or hash only after this returns.
///
/// Returns `Err` when nothing could be stored (the transaction rolled back):
/// the caller must then **keep** the claim or the hash, so the order is not
/// claimable without its deadline. A kept PENDING marker is reset by Phase 1
/// after `CLEANUP_TTL_SECS`; a kept failed hash is cleared by Phase 3 on the
/// next cycle, which records the failure again.
pub(crate) async fn record_dev_fee_failure(
    pool: &SqlitePool,
    order_id: uuid::Uuid,
    payment_hash: Option<&str>,
) -> Result<(), sqlx::Error> {
    record_dev_fee_failure_at(pool, order_id, payment_hash, Utc::now().timestamp()).await
}

/// [`record_dev_fee_failure`] for a failure that happened at `failed_at`:
/// a failure recovered from LND's record (Phase 3, or a send that timed out
/// and failed later) is counted for the health event at the time LND failed
/// it, not when it was recovered, so a failure hours old does not enter the
/// last-hour window on recovery (Codex review on #1066). The backoff is
/// still computed from now.
pub(crate) async fn record_dev_fee_failure_at(
    pool: &SqlitePool,
    order_id: uuid::Uuid,
    payment_hash: Option<&str>,
    failed_at: i64,
) -> Result<(), sqlx::Error> {
    match count_dev_fee_failure(pool, order_id, payment_hash).await {
        Ok(Some((failed_attempts, delay))) => {
            crate::app::health::stats::record_dev_fee_failure(failed_at);
            info!(
                "Dev fee for order {} failed {} time(s) in a row; next attempt in {}s",
                order_id, failed_attempts, delay
            );
            Ok(())
        }
        // Paid, gone, or this hash's failure was already counted.
        Ok(None) => Ok(()),
        Err(e) => {
            error!(
                "Failed to record the dev fee failure for order {}: {:?}",
                order_id, e
            );
            Err(e)
        }
    }
}

/// The writes behind [`record_dev_fee_failure`], in one transaction: the
/// count, the counted hash and the deadline are committed together or not
/// at all, so a crash or error in between can never leave a hash counted
/// with no deadline (which would let the order be retried at once).
/// Returns the new count and the delay, or `None` when nothing was counted.
async fn count_dev_fee_failure(
    pool: &SqlitePool,
    order_id: uuid::Uuid,
    payment_hash: Option<&str>,
) -> Result<Option<(i64, i64)>, sqlx::Error> {
    let mut tx = crate::db::begin_write(pool).await?;
    let Some(failed_attempts) = sqlx::query_scalar::<_, i64>(
        "UPDATE orders
         SET dev_fee_failed_attempts = dev_fee_failed_attempts + 1,
             dev_fee_failed_hash = ?2
         WHERE id = ?1 AND dev_fee_paid = 0
           AND (?2 IS NULL OR dev_fee_failed_hash IS NULL OR dev_fee_failed_hash != ?2)
         RETURNING dev_fee_failed_attempts",
    )
    .bind(order_id)
    .bind(payment_hash)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };
    let delay = dev_fee_retry_delay_secs(failed_attempts, rand::random::<f64>());
    sqlx::query("UPDATE orders SET dev_fee_next_attempt_at = ? WHERE id = ?")
        .bind(Utc::now().timestamp().saturating_add(delay))
        .bind(order_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some((failed_attempts, delay)))
}

/// LND confirmed `existing_hash` `Failed` (Phase 3, or a send that timed
/// out): count the failure if the send that made it did not (a payment that
/// timed out in flight and failed later), then clear the hash so the order
/// can be paid again once its backoff has passed.
///
/// The backoff is stored **before** the hash is cleared: while the hash is
/// set no cycle can claim the order, so there is no moment when it is
/// claimable without its deadline.
///
/// `failed_at` is when LND resolved the payment, when its record says; the
/// failure is counted for the health event at that time.
async fn clear_failed_payment_hash(
    pool: &SqlitePool,
    order_id: uuid::Uuid,
    existing_hash: &str,
    failed_at: Option<i64>,
) {
    let failed_at = failed_at.unwrap_or_else(|| Utc::now().timestamp());
    if record_dev_fee_failure_at(pool, order_id, Some(existing_hash), failed_at)
        .await
        .is_err()
    {
        warn!(
            "Keeping failed payment hash for order {} until its backoff is stored",
            order_id
        );
        return;
    }
    // Targeted update: clear hash only if it still matches the one we checked.
    if let Err(e) = sqlx::query(
        "UPDATE orders
         SET dev_fee_payment_hash = NULL
         WHERE id = ? AND dev_fee_paid = 0 AND dev_fee_payment_hash = ?",
    )
    .bind(order_id)
    .bind(existing_hash)
    .execute(pool)
    .await
    {
        error!(
            "Failed to clear failed payment hash for order {}: {:?}",
            order_id, e
        );
    }
}

/// The dev fee invoice could not be resolved: count the failure and store
/// its backoff while the PENDING claim is still held, then release the
/// claim, so no other cycle can claim the order in between with no deadline.
async fn release_failed_claim(pool: &SqlitePool, order_id: uuid::Uuid, pending_marker: &str) {
    if record_dev_fee_failure(pool, order_id, None).await.is_err() {
        warn!(
            "Keeping the PENDING claim on order {} until its backoff is stored \
             (Phase 1 resets it once stale)",
            order_id
        );
        return;
    }
    release_pending_claim(pool, order_id, pending_marker).await;
}

/// If payments are deferred now, release the PENDING claim without
/// counting a failure, since nothing was sent. Returns whether payments are
/// deferred, in which case the pass must stop. A release that fails leaves
/// the marker for Phase 1 to reset once stale.
async fn release_if_deferred(
    pool: &SqlitePool,
    lnd_sync: &LndSyncState,
    order_id: uuid::Uuid,
    pending_marker: &str,
) -> bool {
    if !lnd_sync.defers_outgoing_payments(Utc::now().timestamp()) {
        return false;
    }
    warn!(
        "Dev fee for order {}: LND stopped being synced or reachable before the send; \
         releasing the claim and stopping the pass",
        order_id
    );
    release_pending_claim(pool, order_id, pending_marker).await;
    true
}

/// Store the real payment hash of a new attempt, only if we still own the
/// PENDING marker. Returns whether the row was ours. The counted-failure
/// dedupe (`dev_fee_failed_hash`) is deliberately left alone here: nothing
/// has been sent yet, see [`forget_counted_failure`].
async fn store_payment_hash(
    pool: &SqlitePool,
    order_id: uuid::Uuid,
    pending_marker: &str,
    payment_hash_hex: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE orders
         SET dev_fee_payment_hash = ?
         WHERE id = ? AND dev_fee_paid = 0 AND dev_fee_payment_hash = ?",
    )
    .bind(payment_hash_hex)
    .bind(order_id)
    .bind(pending_marker)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// A new attempt was actually sent: forget the hash whose failure was
/// already counted, so this attempt's failure counts too.
///
/// `dev_fee_failed_hash` keeps a failure from being counted twice, by the
/// send and again by recovery, for the *same* attempt. An LNURL endpoint may
/// hand out the same invoice again for the next attempt; if the hash stayed
/// remembered, that attempt's failure would be skipped, no backoff set, and
/// the order retried every cycle (Codex review on #1065). It is reset only
/// once `send_payment` has returned, failed or timed out: resetting it before
/// the send would let a crash in between make recovery count the *old*
/// failure again for an attempt that never happened.
async fn forget_counted_failure(pool: &SqlitePool, order_id: uuid::Uuid) {
    if let Err(e) = sqlx::query(
        "UPDATE orders SET dev_fee_failed_hash = NULL WHERE id = ? AND dev_fee_paid = 0",
    )
    .bind(order_id)
    .execute(pool)
    .await
    {
        warn!(
            "Dev fee for order {}: could not reset the counted failure ({e}); \
             a failure of this attempt may go uncounted",
            order_id
        );
    }
}

/// Release a PENDING claim back to NULL using exact marker match (safe release).
/// Logs if the UPDATE fails (e.g. transient DB error).
async fn release_pending_claim(pool: &SqlitePool, order_id: uuid::Uuid, pending_marker: &str) {
    if let Err(e) = sqlx::query(
        "UPDATE orders SET dev_fee_payment_hash = NULL
         WHERE id = ? AND dev_fee_payment_hash = ?",
    )
    .bind(order_id)
    .bind(pending_marker)
    .execute(pool)
    .await
    {
        error!(
            "Failed to release PENDING claim for order {}: {:?}",
            order_id, e
        );
    }
}

/// Possible states of a dev fee payment after checking the LN node.
enum DevFeePaymentState {
    /// Payment confirmed successful on the LN node.
    Succeeded,
    /// Payment is still in-flight on the LN network.
    InFlight,
    /// Payment definitively failed — safe to retry. `resolved_at` is when
    /// LND's record says it failed (`PaymentLookup::resolved_at`).
    Failed { resolved_at: Option<i64> },
    /// The connected node has no record of this payment hash (gRPC
    /// `NotFound`, or an empty track stream). Asking again will not change
    /// the answer:
    /// the payment was sent by another node (Lightning node migration) or
    /// the node's payment history was pruned.
    NotOnThisNode,
    /// Could not determine status (LN node unreachable, timeout, undecodable
    /// hash). Transient: worth asking again next cycle.
    Unknown,
}

/// Check the actual payment status on the LN node for a dev fee payment.
///
/// Returns the current payment state so the caller can decide what to do.
async fn check_dev_fee_payment_status(
    order: &Order,
    ln_client: &mut LndConnector,
) -> DevFeePaymentState {
    use fedimint_tonic_lnd::lnrpc::payment::PaymentStatus;

    let payment_hash_str = match &order.dev_fee_payment_hash {
        Some(h) if !h.starts_with("PENDING-") => h.clone(),
        _ => {
            warn!(
                "Order {} has no trackable payment hash, cannot verify LN status",
                order.id
            );
            return DevFeePaymentState::Unknown;
        }
    };

    use bitcoin::hashes::hex::FromHex;
    let payment_hash_bytes: Vec<u8> = match FromHex::from_hex(&payment_hash_str) {
        Ok(bytes) => bytes,
        Err(e) => {
            error!(
                "Failed to decode payment hash '{}' for order {}: {}",
                payment_hash_str, order.id, e
            );
            return DevFeePaymentState::Unknown;
        }
    };

    // `lookup_payment` folds both ways LND says "never seen this hash" — a
    // gRPC `NotFound` and a track stream that ends without a payment — into
    // `Ok(None)`; only transport / gRPC failures are `Err`.
    match tokio::time::timeout(
        std::time::Duration::from_secs(10),
        ln_client.lookup_payment(&payment_hash_bytes),
    )
    .await
    {
        Ok(Ok(Some(found))) => match found.status {
            PaymentStatus::Succeeded => DevFeePaymentState::Succeeded,
            PaymentStatus::InFlight | PaymentStatus::Initiated => DevFeePaymentState::InFlight,
            PaymentStatus::Failed => DevFeePaymentState::Failed {
                resolved_at: found.resolved_at,
            },
            _ => DevFeePaymentState::Unknown,
        },
        Ok(Ok(None)) => {
            debug!(
                "LN node has no record of dev fee payment for order {} (hash {})",
                order.id, payment_hash_str
            );
            DevFeePaymentState::NotOnThisNode
        }
        Ok(Err(e)) => {
            warn!(
                "LN status check failed for order {} (hash {}): {:?}",
                order.id, payment_hash_str, e
            );
            DevFeePaymentState::Unknown
        }
        Err(_) => {
            warn!(
                "LN status check timed out for order {} (hash {})",
                order.id, payment_hash_str
            );
            DevFeePaymentState::Unknown
        }
    }
}

/// Atomically claim an order for dev fee processing.
///
/// Uses a SQL UPDATE with a WHERE guard so that only one scheduler cycle
/// can claim a given order.
///
/// Returns `Ok(true)` when the claim succeeds (rows_affected > 0),
/// `Ok(false)` when the order was already claimed (rows_affected == 0),
/// and `Err` on database errors.
pub(crate) async fn try_claim_order_for_dev_fee(
    pool: &SqlitePool,
    order_id: uuid::Uuid,
    pending_marker: &str,
) -> Result<bool, MostroError> {
    let result = sqlx::query(
        "UPDATE orders SET dev_fee_payment_hash = ?
         WHERE id = ?
           AND (status = 'settled-hold-invoice' OR status = 'success')
           AND dev_fee > 0
           AND dev_fee_paid = 0
           AND (dev_fee_payment_hash IS NULL OR dev_fee_payment_hash = '')
           AND (dev_fee_next_attempt_at IS NULL OR dev_fee_next_attempt_at <= ?)",
    )
    .bind(pending_marker)
    .bind(order_id)
    // The claim re-checks the retry backoff itself: a cycle working from a
    // stale `find_unpaid_dev_fees` result must not claim an order another
    // cycle has just backed off.
    .bind(Utc::now().timestamp())
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(result.rows_affected() > 0)
}

/// Extract the unix timestamp from a PENDING marker.
///
/// Marker format: `PENDING-{uuid}-{unix_timestamp}`
/// Legacy format: `PENDING-{uuid}` (no timestamp) → returns `None`
///
/// Returns `Some(timestamp)` if a valid unix timestamp is found at the end,
/// `None` otherwise.
fn parse_pending_timestamp(marker: &str) -> Option<u64> {
    let stripped = marker.strip_prefix("PENDING-")?;

    // UUID is exactly 36 chars (8-4-4-4-12 hex digits with dashes).
    // The timestamp follows after the UUID and a separating dash.
    if stripped.len() <= 37 {
        return None;
    }

    if stripped.as_bytes().get(36) != Some(&b'-') {
        return None;
    }

    let ts_str = &stripped[37..];
    ts_str.parse::<u64>().ok().filter(|&ts| ts > 1_000_000_000)
}

// ── Invoice resolution & payment (moved from release.rs) ───────────────

/// LUD-12 comment identifying which order/node a dev fee payment came
/// from. `node` is rendered as `npub…` rather than hex: it's the
/// self-describing form in a nostr project, and it's shorter.
fn dev_fee_comment(order_id: &uuid::Uuid, node: &PublicKey) -> String {
    let node_id = node.to_bech32().unwrap_or_else(|_| node.to_string());
    format!("mostro-dev-fee order={order_id} node={node_id}")
}

/// Resolve a dev fee LNURL invoice for the given order.
///
/// Contacts the dev fee lightning address via [`resolv_ln_address`] (shared
/// LNURL host policy, DNS pin, and per-request timeouts in `src/lnurl.rs`),
/// obtains a fresh invoice, decodes it, and returns the payment request and
/// payment hash.
///
/// # Timeouts
/// - Outer LNURL resolution budget: 15 seconds (inner GETs are shorter)
pub async fn resolve_dev_fee_invoice(
    order: &Order,
    keys: &Keys,
) -> Result<(String, String), MostroError> {
    info!(
        "Resolving dev fee invoice for order {} - amount: {} sats to {}",
        order.id, order.dev_fee, DEV_FEE_LIGHTNING_ADDRESS
    );

    if order.dev_fee <= 0 {
        return Err(MostroInternalErr(ServiceError::WrongAmountError));
    }

    // LUD-12 comment so the receiving end can trace which order/node a dev
    // fee payment came from.
    let comment = dev_fee_comment(&order.id, &keys.public_key());

    let payment_request = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        resolv_ln_address(
            DEV_FEE_LIGHTNING_ADDRESS,
            order.dev_fee as u64,
            Some(comment.as_str()),
        ),
    )
    .await
    .map_err(|_| {
        error!(
            "Dev fee LNURL resolution timeout for order {} ({} sats)",
            order.id, order.dev_fee
        );
        MostroInternalErr(ServiceError::LnAddressParseError)
    })?
    .map_err(|e| {
        error!(
            "Dev fee LNURL resolution failed for order {} ({} sats): {:?}",
            order.id, order.dev_fee, e
        );
        e
    })?;

    if payment_request.is_empty() {
        error!(
            "Dev fee LNURL resolution returned empty invoice for order {} ({} sats)",
            order.id, order.dev_fee
        );
        return Err(MostroInternalErr(ServiceError::LnAddressParseError));
    }

    let invoice = decode_invoice(&payment_request)?;
    // Resolved by an LNURL server rather than validated on the way in, so apply
    // the chain and final-CLTV rules here too.
    validate_payout_invoice(&invoice)?;
    let payment_hash_hex = bytes_to_string(invoice.payment_hash().as_ref());

    info!(
        "Resolved dev fee invoice for order {} - hash: {}",
        order.id, payment_hash_hex
    );

    Ok((payment_request, payment_hash_hex))
}

/// Send development fee payment via Lightning Network.
///
/// Sends a pre-resolved invoice payment via LND. The caller must first
/// call [`resolve_dev_fee_invoice`] to obtain the payment request and store
/// the payment hash in the database.
///
/// # Timeouts
/// - send_payment call: 5 seconds
/// - Payment result wait: 25 seconds
/// - Total: 30 seconds maximum
pub async fn send_dev_fee_payment(
    order: &Order,
    payment_request: &str,
    ln_client: &mut LndConnector,
) -> Result<String, MostroError> {
    use fedimint_tonic_lnd::lnrpc::payment::PaymentStatus;

    info!(
        "Sending dev fee payment for order {} - amount: {} sats",
        order.id, order.dev_fee
    );

    if order.dev_fee <= 0 {
        return Err(MostroInternalErr(ServiceError::WrongAmountError));
    }

    let (tx, mut rx) = channel(100);

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        ln_client.send_payment(payment_request, order.dev_fee, tx),
    )
    .await
    .map_err(|_| {
        error!(
            "Dev fee send_payment timeout for order {} ({} sats)",
            order.id, order.dev_fee
        );
        MostroInternalErr(ServiceError::LnPaymentError(
            "send_payment timeout".to_string(),
        ))
    })?
    .map_err(|e| {
        error!(
            "Dev fee send_payment failed for order {} ({} sats): {:?}",
            order.id, order.dev_fee, e
        );
        e
    })?;

    let payment_result = tokio::time::timeout(std::time::Duration::from_secs(25), async {
        while let Some(msg) = rx.recv().await {
            if let Ok(status) = PaymentStatus::try_from(msg.payment.status) {
                match status {
                    PaymentStatus::Succeeded => {
                        let paid = crate::lightning::paid::PaymentPaid::from_payment(
                            &msg.payment,
                            crate::lightning::routing_fee_cap_sats(order.dev_fee),
                        );
                        return Ok((msg.payment.payment_hash, paid));
                    }
                    PaymentStatus::Failed => {
                        error!(
                            "Dev fee payment failed for order {} ({} sats): {}",
                            order.id,
                            order.dev_fee,
                            crate::lightning::failure::PayoutFailure::from_payment(
                                &msg.payment,
                                crate::lightning::routing_fee_cap_sats(order.dev_fee),
                            )
                        );
                        return Err(MostroInternalErr(ServiceError::LnPaymentError(format!(
                            "payment failed: reason {}",
                            msg.payment.failure_reason
                        ))));
                    }
                    _ => {}
                }
            }
        }
        error!(
            "Dev fee payment channel closed for order {} ({} sats)",
            order.id, order.dev_fee
        );
        Err(MostroInternalErr(ServiceError::LnPaymentError(
            "channel closed".to_string(),
        )))
    })
    .await
    .map_err(|_| {
        error!(
            "Dev fee payment result timeout for order {} ({} sats)",
            order.id, order.dev_fee
        );
        MostroInternalErr(ServiceError::LnPaymentError("result timeout".to_string()))
    })??;
    let (payment_hash, paid) = payment_result;

    info!(
        "Dev fee payment succeeded for order {} - paid! {paid}, hash: {}",
        order.id, payment_hash
    );
    Ok(payment_hash)
}

// ── Tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::{
        cleanup_stale_pending_markers, dev_fee_payments_enabled, handle_payment_failure,
        handle_payment_success, parse_pending_timestamp, release_all_pending_claims,
        release_pending_claim, try_claim_order_for_dev_fee,
    };
    use crate::app::health::lnd_sync::LndSyncState;
    use crate::config::settings::Settings;
    use crate::config::MOSTRO_CONFIG;
    use mostro_core::error::MostroError;
    use sqlx::sqlite::SqlitePoolOptions;
    use std::collections::HashSet;

    fn init_test_settings() {
        crate::config::init_test_nostr_keys();
        let _ = MOSTRO_CONFIG.set(Settings {
            database: Default::default(),
            nostr: crate::config::NostrSettings {
                // Valid canonical test nsec: whichever module wins the
                // MOSTRO_CONFIG race must install a parseable key, or tests
                // that reach get_keys() flake on init ordering.
                nsec_privkey: secrecy::SecretString::from(
                    "nsec13as48eum93hkg7plv526r9gjpa0uc52zysqm93pmnkca9e69x6tsdjmdxd",
                ),
                relays: vec![],
            },
            mostro: Default::default(),
            lightning: Default::default(),
            rpc: Default::default(),
            expiration: Some(Default::default()),
            anti_abuse_bond: None,
            cashu: None,
            price: None,
            reputation_import: None,
            payer_history: None,
            health: Default::default(),
            reputation_export: None,
        });
    }

    async fn setup_orders_db() -> sqlx::SqlitePool {
        init_test_settings();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(":memory:")
            .await
            .expect("Failed to create in-memory DB");

        sqlx::query(include_str!("../../migrations/20221222153301_orders.sql"))
            .execute(&pool)
            .await
            .expect("Failed to create base orders table");
        sqlx::query(include_str!("../../migrations/20251126120000_dev_fee.sql"))
            .execute(&pool)
            .await
            .expect("Failed to apply dev_fee migration");
        sqlx::query(include_str!(
            "../../migrations/20260530120000_cashu_escrow_fields.sql"
        ))
        .execute(&pool)
        .await
        .expect("Failed to apply cashu escrow migration");
        sqlx::query(include_str!(
            "../../migrations/20261015120000_dev_fee_retry_backoff.sql"
        ))
        .execute(&pool)
        .await
        .expect("Failed to apply dev fee retry backoff migration");

        pool
    }

    async fn insert_test_order(
        pool: &sqlx::SqlitePool,
        id: uuid::Uuid,
        status: &str,
        dev_fee: i64,
        dev_fee_paid: bool,
        dev_fee_payment_hash: Option<&str>,
    ) {
        sqlx::query(
            r#"
            INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                                amount, fiat_code, fiat_amount, created_at, expires_at,
                                dev_fee, dev_fee_paid, dev_fee_payment_hash)
            VALUES (?, 'sell', 'evt1', ?, 0, 'cash', 1000, 'USD', 100, 0, 0, ?, ?, ?)
            "#,
        )
        .bind(id)
        .bind(status)
        .bind(dev_fee)
        .bind(dev_fee_paid as i32)
        .bind(dev_fee_payment_hash)
        .execute(pool)
        .await
        .expect("Failed to insert test order");
    }

    #[tokio::test]
    async fn atomic_claim_succeeds_for_unclaimed_order() {
        let pool = setup_orders_db().await;
        let order_id = uuid::Uuid::new_v4();
        insert_test_order(&pool, order_id, "success", 100, false, None).await;

        let claimed = try_claim_order_for_dev_fee(&pool, order_id, "PENDING-test-1234567890")
            .await
            .unwrap();
        assert!(claimed, "Should successfully claim an unclaimed order");

        let hash: Option<String> =
            sqlx::query_scalar("SELECT dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(order_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(hash.as_deref(), Some("PENDING-test-1234567890"));
    }

    #[tokio::test]
    async fn atomic_claim_fails_for_already_claimed_order() {
        let pool = setup_orders_db().await;
        let order_id = uuid::Uuid::new_v4();
        insert_test_order(
            &pool,
            order_id,
            "success",
            100,
            false,
            Some("PENDING-other-cycle"),
        )
        .await;

        let claimed = try_claim_order_for_dev_fee(&pool, order_id, "PENDING-test-1234567890")
            .await
            .unwrap();
        assert!(
            !claimed,
            "Should not claim an order already claimed by another cycle"
        );

        let hash: Option<String> =
            sqlx::query_scalar("SELECT dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(order_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(hash.as_deref(), Some("PENDING-other-cycle"));
    }

    #[tokio::test]
    async fn atomic_claim_fails_for_already_paid_order() {
        let pool = setup_orders_db().await;
        let order_id = uuid::Uuid::new_v4();
        insert_test_order(&pool, order_id, "success", 100, true, None).await;

        let claimed = try_claim_order_for_dev_fee(&pool, order_id, "PENDING-test-1234567890")
            .await
            .unwrap();
        assert!(!claimed, "Should not claim an already-paid order");
    }

    /// Codex review on #1064: two overlapping cycles both select the order;
    /// the first fails it and sets a backoff, the second must not claim it
    /// from its stale selection.
    #[tokio::test]
    async fn atomic_claim_respects_the_retry_backoff() {
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, None).await;
        let now = chrono::Utc::now().timestamp();
        let set_next_attempt = |at: i64| {
            sqlx::query("UPDATE orders SET dev_fee_next_attempt_at = ? WHERE id = ?")
                .bind(at)
                .bind(id)
                .execute(&pool)
        };

        set_next_attempt(now + 600).await.unwrap();
        assert!(!try_claim_order_for_dev_fee(&pool, id, "PENDING-a-1")
            .await
            .unwrap());

        set_next_attempt(now - 1).await.unwrap();
        assert!(try_claim_order_for_dev_fee(&pool, id, "PENDING-b-1")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn atomic_claim_fails_for_nonexistent_order() {
        let pool = setup_orders_db().await;
        let order_id = uuid::Uuid::new_v4();

        let claimed = try_claim_order_for_dev_fee(&pool, order_id, "PENDING-test-1234567890")
            .await
            .unwrap();
        assert!(!claimed, "Should not claim a nonexistent order");
    }

    #[tokio::test]
    async fn atomic_claim_with_empty_hash_succeeds() {
        let pool = setup_orders_db().await;
        let order_id = uuid::Uuid::new_v4();
        insert_test_order(&pool, order_id, "success", 100, false, Some("")).await;

        let claimed = try_claim_order_for_dev_fee(&pool, order_id, "PENDING-test-1234567890")
            .await
            .unwrap();
        assert!(claimed, "Should claim order with empty string payment hash");
    }

    #[test]
    fn test_parse_new_format_with_uuid() {
        let marker = "PENDING-550e8400-e29b-41d4-a716-446655440000-1707700000";
        assert_eq!(parse_pending_timestamp(marker), Some(1707700000));
    }

    #[test]
    fn test_parse_legacy_format_uuid() {
        let marker = "PENDING-550e8400-e29b-41d4-a716-446655440000";
        assert_eq!(parse_pending_timestamp(marker), None);
    }

    #[test]
    fn test_parse_not_pending() {
        assert_eq!(parse_pending_timestamp("some-random-hash"), None);
        assert_eq!(parse_pending_timestamp(""), None);
    }

    #[test]
    fn test_parse_plain_pending() {
        assert_eq!(parse_pending_timestamp("PENDING"), None);
        assert_eq!(parse_pending_timestamp("PENDING-"), None);
    }

    #[test]
    fn test_parse_invalid_timestamp() {
        let marker = "PENDING-550e8400-e29b-41d4-a716-446655440000-notanumber";
        assert_eq!(parse_pending_timestamp(marker), None);
    }

    #[test]
    fn test_parse_too_small_timestamp() {
        let marker = "PENDING-550e8400-e29b-41d4-a716-446655440000-12345";
        assert_eq!(parse_pending_timestamp(marker), None);
    }

    #[test]
    fn test_parse_missing_separator_dash() {
        // Long enough to pass the length check, but byte 36 (where the
        // UUID/timestamp separator dash must sit) is not '-': must
        // return None without ever attempting to parse a timestamp.
        let marker = format!("PENDING-{}", "x".repeat(50));
        assert_eq!(parse_pending_timestamp(&marker), None);
    }

    #[test]
    fn test_parse_current_timestamp() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let marker = format!("PENDING-550e8400-e29b-41d4-a716-446655440000-{}", now);
        assert_eq!(parse_pending_timestamp(&marker), Some(now));
    }

    #[tokio::test]
    async fn release_all_pending_claims_clears_every_pending_marker_only() {
        // Off mainnet the dev fee job never runs, so a claim left by an
        // interrupted run must be released at startup whatever its age, or
        // the node-identity guard keeps counting it as in flight (#1039).
        // Real payment hashes need LND to be verified and stay untouched.
        let pool = setup_orders_db().await;
        let fresh_pending = uuid::Uuid::new_v4();
        let stale_pending = uuid::Uuid::new_v4();
        let real_hash = uuid::Uuid::new_v4();
        let paid = uuid::Uuid::new_v4();
        insert_test_order(
            &pool,
            fresh_pending,
            "success",
            100,
            false,
            Some("PENDING-550e8400-e29b-41d4-a716-446655440000-9999999999"),
        )
        .await;
        insert_test_order(
            &pool,
            stale_pending,
            "success",
            100,
            false,
            Some("PENDING-550e8400-e29b-41d4-a716-446655440000-1"),
        )
        .await;
        insert_test_order(
            &pool,
            real_hash,
            "success",
            100,
            false,
            Some(VALID_HEX_HASH),
        )
        .await;
        insert_test_order(&pool, paid, "success", 100, true, Some(VALID_HEX_HASH)).await;

        let released = release_all_pending_claims(&pool).await.unwrap();

        assert_eq!(released, 2);
        let hash_of = |id: uuid::Uuid| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, Option<String>>(
                    "SELECT dev_fee_payment_hash FROM orders WHERE id = ?",
                )
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        assert_eq!(hash_of(fresh_pending).await, None);
        assert_eq!(hash_of(stale_pending).await, None);
        assert_eq!(hash_of(real_hash).await.as_deref(), Some(VALID_HEX_HASH));
        assert_eq!(hash_of(paid).await.as_deref(), Some(VALID_HEX_HASH));
    }

    #[tokio::test]
    async fn cleanup_stale_pending_markers_resets_only_stale() {
        let pool = setup_orders_db().await;
        let fresh_id = uuid::Uuid::new_v4();
        let stale_id = uuid::Uuid::new_v4();

        insert_test_order(
            &pool,
            fresh_id,
            "success",
            100,
            false,
            Some("PENDING-550e8400-e29b-41d4-a716-446655440000-9999999999"),
        )
        .await;
        insert_test_order(
            &pool,
            stale_id,
            "success",
            100,
            false,
            Some("PENDING-550e8400-e29b-41d4-a716-446655440000-1"),
        )
        .await;

        cleanup_stale_pending_markers(&pool).await;

        let fresh: (i32, Option<String>) =
            sqlx::query_as("SELECT dev_fee_paid, dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(fresh_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(fresh.0, 0);
        assert_eq!(
            fresh.1.as_deref(),
            Some("PENDING-550e8400-e29b-41d4-a716-446655440000-9999999999")
        );

        let stale: (i32, Option<String>) =
            sqlx::query_as("SELECT dev_fee_paid, dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(stale_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stale.0, 0);
        assert_eq!(stale.1, None);
    }

    #[tokio::test]
    async fn release_pending_claim_clears_matching_marker_only() {
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(
            &pool,
            id,
            "success",
            100,
            false,
            Some("PENDING-test-marker"),
        )
        .await;

        // Wrong marker should not change anything.
        release_pending_claim(&pool, id, "PENDING-other-marker").await;
        let hash: Option<String> =
            sqlx::query_scalar("SELECT dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(hash.as_deref(), Some("PENDING-test-marker"));

        // Exact marker clears the hash.
        release_pending_claim(&pool, id, "PENDING-test-marker").await;
        let hash_after: Option<String> =
            sqlx::query_scalar("SELECT dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(hash_after, None);
    }

    #[tokio::test]
    async fn release_pending_claim_logs_db_failure_without_panic() {
        // A RAISE trigger forces the release UPDATE to fail; the helper
        // must log and return without panicking, leaving the marker as-is.
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, Some("PENDING-marker")).await;
        sqlx::query(
            "CREATE TRIGGER fail_orders_update BEFORE UPDATE ON orders \
             BEGIN SELECT RAISE(ABORT, 'forced failure'); END;",
        )
        .execute(&pool)
        .await
        .unwrap();

        release_pending_claim(&pool, id, "PENDING-marker").await;

        let hash: Option<String> =
            sqlx::query_scalar("SELECT dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            hash.as_deref(),
            Some("PENDING-marker"),
            "failed release must leave the marker in place"
        );
    }

    #[tokio::test]
    async fn handle_payment_success_sets_paid_and_hash_in_db() {
        use mostro_core::order::Order;

        let pool = setup_orders_db().await;
        let order_id = uuid::Uuid::new_v4();
        insert_test_order(&pool, order_id, "success", 100, false, None).await;

        let order = sqlx::query_as::<_, Order>("SELECT * FROM orders WHERE id = ?")
            .bind(order_id)
            .fetch_one(&pool)
            .await
            .unwrap();

        let mut confirmed = HashSet::new();
        handle_payment_success(order, &pool, &mut confirmed, "deadbeef").await;

        let row: (i32, Option<String>) =
            sqlx::query_as("SELECT dev_fee_paid, dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(order_id)
                .fetch_one(&pool)
                .await
                .unwrap();

        assert_eq!(row.0, 1);
        assert_eq!(row.1.as_deref(), Some("deadbeef"));
        assert!(confirmed.contains(&order_id));
    }

    #[tokio::test]
    async fn handle_payment_failure_marks_unpaid_and_preserves_hash() {
        use mostro_core::order::Order;
        use mostro_core::prelude::ServiceError;

        let pool = setup_orders_db().await;
        let order_id = uuid::Uuid::new_v4();
        insert_test_order(
            &pool,
            order_id,
            "success",
            100,
            false,
            Some("existing-hash"),
        )
        .await;

        let order = sqlx::query_as::<_, Order>("SELECT * FROM orders WHERE id = ?")
            .bind(order_id)
            .fetch_one(&pool)
            .await
            .unwrap();

        let err = MostroError::MostroInternalErr(ServiceError::UnexpectedError(
            "test failure".to_string(),
        ));

        handle_payment_failure(order, &pool, order_id, &err).await;

        let row: (i32, Option<String>) =
            sqlx::query_as("SELECT dev_fee_paid, dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(order_id)
                .fetch_one(&pool)
                .await
                .unwrap();

        assert_eq!(row.0, 0);
        assert_eq!(row.1.as_deref(), Some("existing-hash"));
    }

    /// Regression for the 2026-10-14 retry storm: while LND could not pay,
    /// every cycle (60s) re-resolved a fresh LNURL invoice and re-sent the
    /// dev fee of every unpaid order back to back, ~400–670 failed payments
    /// an hour. A dev fee that just failed must wait before it is eligible
    /// again, instead of being picked up by the very next cycle.
    #[tokio::test]
    async fn failed_dev_fee_is_not_retried_on_the_next_cycle() {
        use mostro_core::order::Order;
        use mostro_core::prelude::ServiceError;

        let pool = setup_orders_db().await;
        let order_id = uuid::Uuid::new_v4();
        // Phase 4 stored the real hash before sending.
        insert_test_order(&pool, order_id, "success", 100, false, Some(VALID_HEX_HASH)).await;
        let order = sqlx::query_as::<_, Order>("SELECT * FROM orders WHERE id = ?")
            .bind(order_id)
            .fetch_one(&pool)
            .await
            .unwrap();

        // The send fails (no_route, incorrect_payment_details, ...).
        let err = MostroError::MostroInternalErr(ServiceError::LnPaymentError(
            "payment failed: reason 2".to_string(),
        ));
        handle_payment_failure(order, &pool, order_id, &err).await;

        // Next cycle, Phase 3 asks LND, which reports the payment Failed, and
        // clears the hash exactly as `recover_partial_payments` does.
        sqlx::query(
            "UPDATE orders SET dev_fee_payment_hash = NULL \
             WHERE id = ? AND dev_fee_paid = 0 AND dev_fee_payment_hash = ?",
        )
        .bind(order_id)
        .bind(VALID_HEX_HASH)
        .execute(&pool)
        .await
        .unwrap();

        // Phase 4 of that same cycle must not pick the order up again.
        let eligible = super::find_unpaid_dev_fees(&pool).await.unwrap();
        assert!(
            eligible.iter().all(|o| o.id != order_id),
            "a dev fee that just failed was immediately eligible for another attempt"
        );
    }

    /// Codex review on #1064: a payment that timed out in flight is not
    /// counted when the timeout fires; when the next cycle's recovery finds it
    /// `Failed`, it must be counted and backed off, not resent in Phase 4 of
    /// that same cycle.
    #[tokio::test]
    async fn recovery_counts_a_failure_the_send_did_not() {
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, Some(VALID_HEX_HASH)).await;

        super::clear_failed_payment_hash(&pool, id, VALID_HEX_HASH, None).await;

        let (hash, attempts, next_at): (Option<String>, i64, Option<i64>) = sqlx::query_as(
            "SELECT dev_fee_payment_hash, dev_fee_failed_attempts, dev_fee_next_attempt_at \
             FROM orders WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(hash, None);
        assert_eq!(attempts, 1);
        assert!(next_at.unwrap() > chrono::Utc::now().timestamp());
        let eligible = super::find_unpaid_dev_fees(&pool).await.unwrap();
        assert!(eligible.iter().all(|o| o.id != id));
    }

    /// Records, in `claim_releases`, the retry deadline an order had at the
    /// moment its claim marker or payment hash was released. NULL there means
    /// a window in which another cycle could claim it with no backoff.
    async fn watch_claim_releases(pool: &sqlx::SqlitePool) {
        for stmt in [
            "CREATE TABLE claim_releases (next_attempt_at INTEGER)",
            "CREATE TRIGGER watch_release AFTER UPDATE OF dev_fee_payment_hash ON orders \
             WHEN OLD.dev_fee_payment_hash IS NOT NULL AND NEW.dev_fee_payment_hash IS NULL \
             BEGIN INSERT INTO claim_releases VALUES (NEW.dev_fee_next_attempt_at); END",
        ] {
            sqlx::query(stmt).execute(pool).await.unwrap();
        }
    }

    async fn deadlines_at_release(pool: &sqlx::SqlitePool) -> Vec<Option<i64>> {
        sqlx::query_scalar("SELECT next_attempt_at FROM claim_releases")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    /// Codex review on #1065: an LNURL endpoint may return the same invoice
    /// for a later attempt. That attempt's failure must still be counted and
    /// get a backoff; only a repeat report of the *same* attempt is skipped.
    #[tokio::test]
    async fn a_failure_on_a_reused_invoice_is_counted_again() {
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, Some(VALID_HEX_HASH)).await;
        // First attempt: failed with this hash, counted once; the deadline
        // has since passed and the order was claimed again.
        super::record_dev_fee_failure(&pool, id, Some(VALID_HEX_HASH))
            .await
            .unwrap();
        let repeat = super::record_dev_fee_failure(&pool, id, Some(VALID_HEX_HASH)).await;
        assert!(
            repeat.is_ok(),
            "a repeat report of the same attempt is a no-op"
        );
        sqlx::query(
            "UPDATE orders SET dev_fee_payment_hash = 'PENDING-x-2', dev_fee_next_attempt_at = 0 \
             WHERE id = ?",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();

        // Second attempt resolves to the same invoice. Storing the hash alone
        // keeps the dedupe: a crash before the send must not let recovery
        // count the old failure again (Codex review on #1065, round 2).
        assert!(
            super::store_payment_hash(&pool, id, "PENDING-x-2", VALID_HEX_HASH)
                .await
                .unwrap()
        );
        super::record_dev_fee_failure(&pool, id, Some(VALID_HEX_HASH))
            .await
            .unwrap();
        let attempts: i64 =
            sqlx::query_scalar("SELECT dev_fee_failed_attempts FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(attempts, 1, "nothing was sent yet");

        // The send happened and failed: now the failure counts.
        super::forget_counted_failure(&pool, id).await;
        super::record_dev_fee_failure(&pool, id, Some(VALID_HEX_HASH))
            .await
            .unwrap();

        let row: (i64, Option<i64>) = sqlx::query_as(
            "SELECT dev_fee_failed_attempts, dev_fee_next_attempt_at FROM orders WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, 2, "the second attempt's failure is counted");
        assert!(
            row.1.is_some_and(|at| at > chrono::Utc::now().timestamp()),
            "and it gets a new backoff: {:?}",
            row.1
        );
    }

    /// Codex review on #1066: a failure recovered from LND's record is
    /// counted for the health event at the time LND failed it, so one that
    /// is hours old does not enter the last-hour window on recovery.
    #[tokio::test]
    async fn a_recovered_dev_fee_failure_is_counted_at_lnds_time() {
        use crate::app::health::stats::dev_fee_failures_1h;
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, Some(VALID_HEX_HASH)).await;
        // A time far from every other test's `now`, so the global window is
        // ours alone around it.
        let recovered_at: i64 = 3_000_000_000;
        let failed_at = recovered_at - 2 * 3_600;

        super::clear_failed_payment_hash(&pool, id, VALID_HEX_HASH, Some(failed_at)).await;

        assert_eq!(
            dev_fee_failures_1h(failed_at + 1),
            1,
            "counted when it failed"
        );
        assert_eq!(
            dev_fee_failures_1h(recovered_at),
            0,
            "not in the window at recovery"
        );
        let attempts: i64 =
            sqlx::query_scalar("SELECT dev_fee_failed_attempts FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(attempts, 1, "the backoff bookkeeping is unchanged");
    }

    /// Codex review on #1064 (round 3): the backoff must already be stored
    /// when a failed attempt gives the order back, on every failure path.
    #[tokio::test]
    async fn backoff_is_stored_before_a_failed_attempt_releases_the_order() {
        let pool = setup_orders_db().await;
        watch_claim_releases(&pool).await;
        let now = chrono::Utc::now().timestamp();

        // LNURL resolution failed: the PENDING claim is released.
        let unresolved = uuid::Uuid::new_v4();
        insert_test_order(
            &pool,
            unresolved,
            "success",
            100,
            false,
            Some("PENDING-x-1"),
        )
        .await;
        super::release_failed_claim(&pool, unresolved, "PENDING-x-1").await;

        // LND confirmed the payment failed (recovery or timeout): the real
        // hash is cleared.
        let failed = uuid::Uuid::new_v4();
        insert_test_order(&pool, failed, "success", 100, false, Some(VALID_HEX_HASH)).await;
        super::clear_failed_payment_hash(&pool, failed, VALID_HEX_HASH, None).await;

        let deadlines = deadlines_at_release(&pool).await;
        assert_eq!(deadlines.len(), 2, "both orders were given back");
        for deadline in deadlines {
            assert!(
                deadline.is_some_and(|at| at > now),
                "released with no backoff in place: {deadline:?}"
            );
        }
    }

    /// Codex review on #1064 (round 4): if storing the deadline fails after
    /// the count and hash were written, nothing may stay half-written: a
    /// counted hash with no deadline would let the order be retried at once.
    #[tokio::test]
    async fn a_failed_deadline_write_leaves_nothing_half_written() {
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, Some(VALID_HEX_HASH)).await;
        sqlx::query(
            "CREATE TRIGGER fail_deadline BEFORE UPDATE OF dev_fee_next_attempt_at ON orders \
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        assert!(
            super::record_dev_fee_failure(&pool, id, Some(VALID_HEX_HASH))
                .await
                .is_err()
        );

        let row: (i64, Option<String>, Option<i64>) = sqlx::query_as(
            "SELECT dev_fee_failed_attempts, dev_fee_failed_hash, dev_fee_next_attempt_at \
             FROM orders WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            row,
            (0, None, None),
            "the whole failure record is rolled back"
        );

        // Once the write works again, the same failure is counted normally.
        sqlx::query("DROP TRIGGER fail_deadline")
            .execute(&pool)
            .await
            .unwrap();
        super::record_dev_fee_failure(&pool, id, Some(VALID_HEX_HASH))
            .await
            .unwrap();
        let attempts: i64 =
            sqlx::query_scalar("SELECT dev_fee_failed_attempts FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(attempts, 1);
    }

    /// Codex review on #1064 (round 5): when the backoff cannot be stored,
    /// the failure paths must keep the claim or the hash instead of giving the
    /// order back with no deadline.
    #[tokio::test]
    async fn a_failed_backoff_write_keeps_the_claim_and_the_hash() {
        let pool = setup_orders_db().await;
        sqlx::query(
            "CREATE TRIGGER fail_deadline BEFORE UPDATE OF dev_fee_next_attempt_at ON orders \
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let unresolved = uuid::Uuid::new_v4();
        insert_test_order(
            &pool,
            unresolved,
            "success",
            100,
            false,
            Some("PENDING-x-1"),
        )
        .await;
        let failed = uuid::Uuid::new_v4();
        insert_test_order(&pool, failed, "success", 100, false, Some(VALID_HEX_HASH)).await;

        super::release_failed_claim(&pool, unresolved, "PENDING-x-1").await;
        super::clear_failed_payment_hash(&pool, failed, VALID_HEX_HASH, None).await;

        let hash = |id: uuid::Uuid| {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT dev_fee_payment_hash FROM orders WHERE id = ?",
            )
            .bind(id)
            .fetch_one(&pool)
        };
        assert_eq!(
            hash(unresolved).await.unwrap().as_deref(),
            Some("PENDING-x-1")
        );
        assert_eq!(hash(failed).await.unwrap().as_deref(), Some(VALID_HEX_HASH));
        assert!(super::find_unpaid_dev_fees(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failure_is_counted_once_per_hash() {
        use mostro_core::order::Order;
        use mostro_core::prelude::ServiceError;

        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, Some(VALID_HEX_HASH)).await;
        let order = sqlx::query_as::<_, Order>("SELECT * FROM orders WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let err = MostroError::MostroInternalErr(ServiceError::LnPaymentError(
            "payment failed: reason 2".to_string(),
        ));

        // The send fails, then the next cycle's recovery sees the same hash.
        handle_payment_failure(order, &pool, id, &err).await;
        super::clear_failed_payment_hash(&pool, id, VALID_HEX_HASH, None).await;

        let attempts: i64 =
            sqlx::query_scalar("SELECT dev_fee_failed_attempts FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn concurrent_failures_are_all_counted() {
        use super::record_dev_fee_failure;

        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, None).await;

        for result in
            futures::future::join_all((0..5).map(|_| record_dev_fee_failure(&pool, id, None))).await
        {
            result.unwrap();
        }

        let attempts: i64 =
            sqlx::query_scalar("SELECT dev_fee_failed_attempts FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(attempts, 5);
    }

    #[test]
    fn dev_fee_retry_delay_doubles_up_to_the_cap() {
        use super::{dev_fee_retry_delay_secs, DEV_FEE_RETRY_BASE_SECS, DEV_FEE_RETRY_MAX_SECS};

        assert_eq!(dev_fee_retry_delay_secs(1, 0.0), DEV_FEE_RETRY_BASE_SECS);
        assert_eq!(
            dev_fee_retry_delay_secs(2, 0.0),
            2 * DEV_FEE_RETRY_BASE_SECS
        );
        assert_eq!(
            dev_fee_retry_delay_secs(3, 0.0),
            4 * DEV_FEE_RETRY_BASE_SECS
        );
        assert_eq!(dev_fee_retry_delay_secs(7, 0.0), DEV_FEE_RETRY_MAX_SECS);
        // Huge counts neither overflow nor exceed the cap.
        assert_eq!(
            dev_fee_retry_delay_secs(i64::MAX, 0.0),
            DEV_FEE_RETRY_MAX_SECS
        );
        // A count of zero (never failed) is treated like the first failure.
        assert_eq!(dev_fee_retry_delay_secs(0, 0.0), DEV_FEE_RETRY_BASE_SECS);
    }

    #[test]
    fn dev_fee_retry_jitter_adds_at_most_a_quarter() {
        use super::{dev_fee_retry_delay_secs, DEV_FEE_RETRY_MAX_SECS};

        let base = dev_fee_retry_delay_secs(3, 0.0);
        let top = dev_fee_retry_delay_secs(3, 0.999);
        assert!(top > base, "jitter must spread retries out");
        assert!(
            top <= base + base / 4,
            "jitter is capped at 25% of the delay"
        );
        // Out-of-range randomness is clamped, never negative or unbounded.
        assert_eq!(dev_fee_retry_delay_secs(3, -1.0), base);
        assert!(dev_fee_retry_delay_secs(50, 7.0) <= DEV_FEE_RETRY_MAX_SECS * 5 / 4);
    }

    #[tokio::test]
    async fn dev_fee_retry_backs_off_per_order() {
        use super::record_dev_fee_failure;

        let pool = setup_orders_db().await;
        let failing = uuid::Uuid::new_v4();
        let healthy = uuid::Uuid::new_v4();
        insert_test_order(&pool, failing, "success", 100, false, None).await;
        insert_test_order(&pool, healthy, "success", 100, false, None).await;

        let before = chrono::Utc::now().timestamp();
        record_dev_fee_failure(&pool, failing, None).await.unwrap();
        record_dev_fee_failure(&pool, failing, None).await.unwrap();
        let after = chrono::Utc::now().timestamp();

        let (attempts, next_at): (i64, Option<i64>) = sqlx::query_as(
            "SELECT dev_fee_failed_attempts, dev_fee_next_attempt_at FROM orders WHERE id = ?",
        )
        .bind(failing)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(attempts, 2);
        let next_at = next_at.expect("backoff recorded");
        // Second failure: 2 × base, plus up to 25% jitter, from a clock read
        // between `before` and `after`.
        assert!(
            (before + 120..=after + 150).contains(&next_at),
            "next attempt at {next_at}, expected within [{}, {}]",
            before + 120,
            after + 150
        );
        let now = after;

        // Only the order that failed waits; the other is still due.
        let eligible: Vec<_> = super::find_unpaid_dev_fees(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(|o| o.id)
            .collect();
        assert_eq!(eligible, vec![healthy]);

        // Once the backoff has elapsed the order is due again.
        sqlx::query("UPDATE orders SET dev_fee_next_attempt_at = ? WHERE id = ?")
            .bind(now - 1)
            .bind(failing)
            .execute(&pool)
            .await
            .unwrap();
        let eligible = super::find_unpaid_dev_fees(&pool).await.unwrap();
        assert!(eligible.iter().any(|o| o.id == failing));
    }

    #[tokio::test]
    async fn dev_fee_failure_never_touches_a_paid_order() {
        use super::record_dev_fee_failure;

        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, true, Some(VALID_HEX_HASH)).await;

        record_dev_fee_failure(&pool, id, None).await.unwrap();

        let (attempts, next_at): (i64, Option<i64>) = sqlx::query_as(
            "SELECT dev_fee_failed_attempts, dev_fee_next_attempt_at FROM orders WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((attempts, next_at), (0, None));
    }

    #[tokio::test]
    async fn targeted_dev_fee_updates_do_not_overwrite_status() {
        use mostro_core::order::Order;

        let pool = setup_orders_db().await;
        let order_id = uuid::Uuid::new_v4();

        // Start in settled-hold-invoice with unpaid dev fee.
        insert_test_order(
            &pool,
            order_id,
            "settled-hold-invoice",
            100,
            false,
            Some("PENDING-test-marker"),
        )
        .await;

        // Stale snapshot (simulates dev-fee loop holding an Order across awaits).
        let stale_copy = sqlx::query_as::<_, Order>("SELECT * FROM orders WHERE id = ?")
            .bind(order_id)
            .fetch_one(&pool)
            .await
            .unwrap();

        // Concurrently, buyer payment succeeds and status is advanced.
        sqlx::query("UPDATE orders SET status = 'success' WHERE id = ?")
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();

        // Dev-fee completion runs with stale copy; should only touch dev-fee fields.
        let mut confirmed = HashSet::new();
        handle_payment_success(stale_copy, &pool, &mut confirmed, "deadbeef").await;

        let row: (String, i32, Option<String>) = sqlx::query_as(
            "SELECT status, dev_fee_paid, dev_fee_payment_hash FROM orders WHERE id = ?",
        )
        .bind(order_id)
        .fetch_one(&pool)
        .await
        .unwrap();

        assert_eq!(
            row.0, "success",
            "status must not be overwritten by dev-fee write"
        );
        assert_eq!(row.1, 1);
        assert_eq!(row.2.as_deref(), Some("deadbeef"));
        assert!(confirmed.contains(&order_id));
    }

    // ── LND-dependent phases against a lazily-connected dead client ──

    use super::{
        dev_fee_comment, handle_payment_timeout, needs_verification, process_new_dev_fee_payments,
        recover_partial_payments, resolve_dev_fee_invoice, run_dev_fee_cycle, send_dev_fee_payment,
        verify_confirmed_orders,
    };
    use crate::lightning::LndConnector;
    use nostr_sdk::prelude::Keys;

    /// Real `LndConnector` against a dead endpoint: `connect` is lazy,
    /// so it always builds; every RPC fails in ~1ms with a transport
    /// error — the "LN node unreachable" shape the recovery phases
    /// classify as `Unknown`.
    async fn dead_lnd() -> LndConnector {
        let dir = std::env::temp_dir().join(format!("mostro-test-lnd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cert = dir.join("tls.cert");
        let mac = dir.join("admin.macaroon");
        std::fs::write(&cert, b"").unwrap();
        std::fs::write(&mac, [1u8, 2u8]).unwrap();
        let client = fedimint_tonic_lnd::connect(
            "https://127.0.0.1:1".to_string(),
            cert.to_str().unwrap().to_string(),
            mac.to_str().unwrap().to_string(),
        )
        .await
        .expect("lazy connect never dials");
        LndConnector { client }
    }

    /// Freshly-signed bolt11 for `amount_sats` (1h expiry, throwaway key).
    fn signed_test_invoice(amount_sats: u64) -> String {
        use bitcoin::hashes::{sha256, Hash};
        use bitcoin::secp256k1::{Secp256k1, SecretKey};
        use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};

        let secp = Secp256k1::new();
        let sk = SecretKey::from_slice(&[42u8; 32]).unwrap();
        let payment_hash = sha256::Hash::hash(&uuid::Uuid::new_v4().into_bytes());
        InvoiceBuilder::new(Currency::Bitcoin)
            .description("mostro dev fee test".into())
            .payment_hash(payment_hash)
            .payment_secret(PaymentSecret([7u8; 32]))
            .amount_milli_satoshis(amount_sats * 1_000)
            .current_timestamp()
            .min_final_cltv_expiry_delta(18)
            .expiry_time(std::time::Duration::from_secs(3_600))
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &sk))
            .expect("valid invoice")
            .to_string()
    }

    const VALID_HEX_HASH: &str = "abababababababababababababababababababababababababababababababab";

    #[test]
    fn dev_fee_payments_only_run_on_mainnet() {
        // The dev fund address only issues mainnet invoices: any other chain
        // would hit its LNURL server every cycle for a payment that can never
        // succeed (#1039).
        let networks = |n: &str| vec![n.to_string()];
        assert!(dev_fee_payments_enabled(&networks("mainnet")));
        for n in ["regtest", "testnet", "testnet4", "signet", "simnet"] {
            assert!(
                !dev_fee_payments_enabled(&networks(n)),
                "{n} must not pay dev fees"
            );
        }
        // Unknown chain (no GetInfo data): fail closed.
        assert!(!dev_fee_payments_enabled(&[]));
    }

    #[tokio::test]
    async fn run_dev_fee_cycle_on_empty_db_is_a_noop() {
        let pool = setup_orders_db().await;
        let mut ln = dead_lnd().await;
        let mut confirmed = HashSet::new();
        run_dev_fee_cycle(
            &pool,
            &mut ln,
            &mut confirmed,
            &mut HashSet::new(),
            &Keys::generate(),
            &LndSyncState::new(),
        )
        .await;
        assert!(confirmed.is_empty());
    }

    #[tokio::test]
    async fn cleanup_resets_legacy_marker_without_timestamp() {
        // A pre-timestamp marker (`PENDING-{uuid}` only) has no age
        // anchor: it must be treated as stale and reset.
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(
            &pool,
            id,
            "success",
            100,
            false,
            Some("PENDING-550e8400-e29b-41d4-a716-446655440000"),
        )
        .await;

        cleanup_stale_pending_markers(&pool).await;

        let row: (i32, Option<String>) =
            sqlx::query_as("SELECT dev_fee_paid, dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 0);
        assert_eq!(row.1, None, "legacy marker must be cleared");
    }

    #[tokio::test]
    async fn cleanup_survives_query_and_update_failures() {
        // UPDATE failure: a RAISE trigger fires on the reset attempt;
        // cleanup must log and continue, leaving the marker in place.
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(
            &pool,
            id,
            "success",
            100,
            false,
            Some("PENDING-550e8400-e29b-41d4-a716-446655440000-1"),
        )
        .await;
        sqlx::query(
            "CREATE TRIGGER fail_orders_update BEFORE UPDATE ON orders \
             BEGIN SELECT RAISE(ABORT, 'forced failure'); END;",
        )
        .execute(&pool)
        .await
        .unwrap();
        cleanup_stale_pending_markers(&pool).await;
        let hash: Option<String> =
            sqlx::query_scalar("SELECT dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(hash.is_some(), "marker untouched after failed UPDATE");

        // SELECT failure: no orders table at all → phase returns early.
        let pool2 = setup_orders_db().await;
        sqlx::query("DROP TABLE orders")
            .execute(&pool2)
            .await
            .unwrap();
        cleanup_stale_pending_markers(&pool2).await;
    }

    #[tokio::test]
    async fn cleanup_skips_reset_when_marker_changes_concurrently() {
        // Two stale orders. Once the first is reset (hash -> NULL), a
        // trigger models a concurrent scheduler cycle claiming the
        // second order's marker before this cycle's own per-row UPDATE
        // (guarded on the *original* marker snapshot) gets to run.
        // That guarded UPDATE must then affect 0 rows, hitting the
        // "marker changed concurrently" skip branch instead of clobbering
        // the concurrently-claimed row.
        let pool = setup_orders_db().await;
        let first_id = uuid::Uuid::new_v4();
        let raced_id = uuid::Uuid::new_v4();

        insert_test_order(
            &pool,
            first_id,
            "success",
            100,
            false,
            Some("PENDING-550e8400-e29b-41d4-a716-446655440000-1"),
        )
        .await;
        insert_test_order(
            &pool,
            raced_id,
            "success",
            100,
            false,
            Some("PENDING-550e8400-e29b-41d4-a716-446655440001-1"),
        )
        .await;

        sqlx::query(
            "CREATE TRIGGER simulate_concurrent_claim AFTER UPDATE OF dev_fee_payment_hash ON orders
             WHEN NEW.dev_fee_payment_hash IS NULL
             BEGIN
                 UPDATE orders SET dev_fee_payment_hash = 'PENDING-raced-9999999999'
                 WHERE dev_fee_payment_hash LIKE 'PENDING-%' AND id != NEW.id;
             END;",
        )
        .execute(&pool)
        .await
        .unwrap();

        cleanup_stale_pending_markers(&pool).await;

        let first_hash: Option<String> =
            sqlx::query_scalar("SELECT dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(first_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(first_hash, None, "first stale order resets normally");

        let raced: (i32, Option<String>) =
            sqlx::query_as("SELECT dev_fee_paid, dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(raced_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            raced.1.as_deref(),
            Some("PENDING-raced-9999999999"),
            "concurrently-changed marker must be left untouched, not reset"
        );
        assert_eq!(raced.0, 0);
    }

    #[tokio::test]
    async fn verify_confirmed_skips_cached_and_leaves_unknown_alone() {
        let pool = setup_orders_db().await;
        let cached = uuid::Uuid::new_v4();
        let unknown_rpc = uuid::Uuid::new_v4();
        let unknown_hex = uuid::Uuid::new_v4();
        insert_test_order(&pool, cached, "success", 100, true, Some(VALID_HEX_HASH)).await;
        insert_test_order(
            &pool,
            unknown_rpc,
            "success",
            100,
            true,
            Some(VALID_HEX_HASH),
        )
        .await;
        // Undecodable hash → Unknown via the hex-decode error path.
        insert_test_order(&pool, unknown_hex, "success", 100, true, Some("zz-not-hex")).await;

        let mut ln = dead_lnd().await;
        let mut confirmed = HashSet::new();
        let mut unverifiable = HashSet::new();
        confirmed.insert(cached);
        verify_confirmed_orders(&pool, &mut ln, &mut confirmed, &mut unverifiable).await;

        // Unknown outcomes (dead node = transient) must not add to (or
        // remove from) either set: they are worth asking again next cycle.
        assert!(confirmed.contains(&cached));
        assert!(!confirmed.contains(&unknown_rpc));
        assert!(!confirmed.contains(&unknown_hex));
        assert!(unverifiable.is_empty());

        // Query-error arm: drop the table and re-run.
        sqlx::query("DROP TABLE orders")
            .execute(&pool)
            .await
            .unwrap();
        verify_confirmed_orders(&pool, &mut ln, &mut confirmed, &mut unverifiable).await;
    }

    /// The skip guard must honour both sets; this is the assertion that
    /// fails if the `unverifiable` check is removed again (the
    /// `LndConnector` seam is concrete, so the call count cannot be
    /// observed directly — the guard is tested as a function instead).
    #[test]
    fn needs_verification_honours_both_sets() {
        let fresh = uuid::Uuid::new_v4();
        let done = uuid::Uuid::new_v4();
        let parked = uuid::Uuid::new_v4();
        let confirmed: HashSet<_> = [done].into_iter().collect();
        let unverifiable: HashSet<_> = [parked].into_iter().collect();
        assert!(needs_verification(&fresh, &confirmed, &unverifiable));
        assert!(!needs_verification(&done, &confirmed, &unverifiable));
        assert!(!needs_verification(&parked, &confirmed, &unverifiable));
    }

    /// An order already parked in `unverifiable` is skipped without any LND
    /// call (#946): with a dead node a call would leave a warning and, more
    /// importantly, the set must be honoured so the per-cycle flood stops.
    #[tokio::test]
    async fn verify_confirmed_skips_unverifiable_orders() {
        let pool = setup_orders_db().await;
        let parked = uuid::Uuid::new_v4();
        insert_test_order(&pool, parked, "success", 100, true, Some(VALID_HEX_HASH)).await;

        let mut ln = dead_lnd().await;
        let mut confirmed = HashSet::new();
        let mut unverifiable = HashSet::new();
        unverifiable.insert(parked);
        verify_confirmed_orders(&pool, &mut ln, &mut confirmed, &mut unverifiable).await;

        assert!(!confirmed.contains(&parked));
        assert!(unverifiable.contains(&parked), "stays parked until restart");
        assert_eq!(unverifiable.len(), 1);
    }

    #[tokio::test]
    async fn recover_partial_payment_with_unknown_ln_status_is_left_alone() {
        // Hash stored, unpaid, LN unreachable → Unknown → the order must
        // keep its hash (the #620 duplicate-payment guard).
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, Some(VALID_HEX_HASH)).await;

        let mut ln = dead_lnd().await;
        let mut confirmed = HashSet::new();
        recover_partial_payments(&pool, &mut ln, &mut confirmed).await;

        let row: (i32, Option<String>) =
            sqlx::query_as("SELECT dev_fee_paid, dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 0);
        assert_eq!(row.1.as_deref(), Some(VALID_HEX_HASH));
        assert!(confirmed.is_empty());

        // Query-error arm.
        sqlx::query("DROP TABLE orders")
            .execute(&pool)
            .await
            .unwrap();
        recover_partial_payments(&pool, &mut ln, &mut confirmed).await;
    }

    #[tokio::test]
    async fn payment_timeout_with_unknown_status_keeps_hash() {
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, Some(VALID_HEX_HASH)).await;
        let order =
            sqlx::query_as::<_, mostro_core::order::Order>("SELECT * FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();

        let mut ln = dead_lnd().await;
        let mut confirmed = HashSet::new();
        handle_payment_timeout(order, &pool, &mut ln, &mut confirmed).await;

        let hash: Option<String> =
            sqlx::query_scalar("SELECT dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(hash.as_deref(), Some(VALID_HEX_HASH));
        assert!(confirmed.is_empty());
    }

    #[tokio::test]
    async fn payment_timeout_with_untrackable_hash_keeps_row() {
        // A PENDING- marker is not a trackable hash: status resolves to
        // Unknown without ever dialing LN.
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, Some("PENDING-x-1")).await;
        let order =
            sqlx::query_as::<_, mostro_core::order::Order>("SELECT * FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();

        let mut ln = dead_lnd().await;
        let mut confirmed = HashSet::new();
        handle_payment_timeout(order, &pool, &mut ln, &mut confirmed).await;
        assert!(confirmed.is_empty());
    }

    #[tokio::test]
    async fn process_new_payments_claim_failure_skips_order() {
        // A RAISE trigger makes the atomic claim UPDATE fail: the order
        // is skipped (error branch) and nothing else runs — crucially, no
        // LNURL resolution is attempted for it.
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, None).await;
        sqlx::query(
            "CREATE TRIGGER fail_orders_update BEFORE UPDATE ON orders \
             BEGIN SELECT RAISE(ABORT, 'forced failure'); END;",
        )
        .execute(&pool)
        .await
        .unwrap();

        let mut ln = dead_lnd().await;
        let mut confirmed = HashSet::new();
        process_new_dev_fee_payments(
            &pool,
            &mut ln,
            &mut confirmed,
            &Keys::generate(),
            &LndSyncState::new(),
        )
        .await;

        let row: (i32, Option<String>) =
            sqlx::query_as("SELECT dev_fee_paid, dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 0);
        assert_eq!(row.1, None);
        assert!(confirmed.is_empty());
    }

    /// Codex review on #1065: a pass stops as soon as payments are
    /// deferred, instead of trying (and backing off) every remaining order.
    #[tokio::test]
    async fn dev_fee_pass_stops_while_payments_are_deferred() {
        use crate::app::health::lnd_sync::LndObservation;
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, None).await;
        let lnd_sync = LndSyncState::new();
        let now = chrono::Utc::now().timestamp();
        lnd_sync.observe_at_startup(
            LndObservation {
                synced_to_chain: false,
                block_height: 1,
                best_header_timestamp: now,
                network: None,
                peers: 0,
                channels_active: 0,
                channels_inactive: 0,
                channels_pending: 0,
            },
            now,
        );

        let mut ln = dead_lnd().await;
        process_new_dev_fee_payments(
            &pool,
            &mut ln,
            &mut HashSet::new(),
            &Keys::generate(),
            &lnd_sync,
        )
        .await;

        let row: (Option<String>, i64) = sqlx::query_as(
            "SELECT dev_fee_payment_hash, dev_fee_failed_attempts FROM orders WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, (None, 0), "not claimed, not attempted, not backed off");
    }

    /// Codex review on #1066: LND can cross the deferral threshold while the
    /// invoice resolves; the order is then given back, unsent and uncounted.
    #[tokio::test]
    async fn a_dev_fee_resolved_into_a_deferral_is_released_uncounted() {
        use crate::app::health::lnd_sync::LndObservation;
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        let marker = "PENDING-dev-fee-1792000000";
        insert_test_order(&pool, id, "success", 100, false, Some(marker)).await;

        let healthy = LndSyncState::new();
        assert!(!super::release_if_deferred(&pool, &healthy, id, marker).await);

        let stuck = LndSyncState::new();
        let now = chrono::Utc::now().timestamp();
        stuck.observe_at_startup(
            LndObservation {
                synced_to_chain: false,
                block_height: 1,
                best_header_timestamp: now,
                network: None,
                peers: 0,
                channels_active: 0,
                channels_inactive: 0,
                channels_pending: 0,
            },
            now,
        );
        assert!(super::release_if_deferred(&pool, &stuck, id, marker).await);

        let row: (Option<String>, i64, Option<i64>) = sqlx::query_as(
            "SELECT dev_fee_payment_hash, dev_fee_failed_attempts, dev_fee_next_attempt_at \
             FROM orders WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, (None, 0, None), "released, not counted, no backoff");
    }

    /// Codex review on #1065: if the release fails, what is left is a
    /// PENDING marker that Phase 1 resets once stale, never a real hash that
    /// recovery would leave alone forever.
    #[tokio::test]
    async fn a_failed_deferred_release_leaves_a_self_healing_marker() {
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        let stale = format!("PENDING-{}-{}", uuid::Uuid::new_v4(), 1_000_000_000);
        insert_test_order(&pool, id, "success", 100, false, Some(&stale)).await;
        sqlx::query(
            "CREATE TRIGGER busy BEFORE UPDATE OF dev_fee_payment_hash ON orders \
             BEGIN SELECT RAISE(ABORT, 'busy'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let stuck = LndSyncState::new();
        let now = chrono::Utc::now().timestamp();
        stuck.observe_unreachable_at_startup(now);

        assert!(super::release_if_deferred(&pool, &stuck, id, &stale).await);

        sqlx::query("DROP TRIGGER busy")
            .execute(&pool)
            .await
            .unwrap();
        cleanup_stale_pending_markers(&pool).await;
        let hash: Option<String> =
            sqlx::query_scalar("SELECT dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(hash, None, "Phase 1 reset the stale marker");
    }

    #[tokio::test]
    async fn process_new_payments_query_failure_returns_early() {
        let pool = setup_orders_db().await;
        sqlx::query("DROP TABLE orders")
            .execute(&pool)
            .await
            .unwrap();
        let mut ln = dead_lnd().await;
        let mut confirmed = HashSet::new();
        process_new_dev_fee_payments(
            &pool,
            &mut ln,
            &mut confirmed,
            &Keys::generate(),
            &LndSyncState::new(),
        )
        .await;
        assert!(confirmed.is_empty());
    }

    #[tokio::test]
    async fn handle_payment_success_warns_on_hash_mismatch_and_uses_lnd_value() {
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, Some("stored-hash")).await;
        let order =
            sqlx::query_as::<_, mostro_core::order::Order>("SELECT * FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();

        let mut confirmed = HashSet::new();
        handle_payment_success(order, &pool, &mut confirmed, "lnd-hash").await;

        let row: (i32, Option<String>) =
            sqlx::query_as("SELECT dev_fee_paid, dev_fee_payment_hash FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, 1);
        assert_eq!(row.1.as_deref(), Some("lnd-hash"), "LND's hash wins");
        assert!(confirmed.contains(&id));
    }

    #[tokio::test]
    async fn handle_payment_success_confirms_already_paid_row() {
        // The guarded UPDATE (`WHERE dev_fee_paid = 0`) misses because a
        // concurrent path already marked the row paid: the handler must
        // still add the order to `confirmed` after re-checking the DB.
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, true, Some("deadbeef")).await;
        let mut order =
            sqlx::query_as::<_, mostro_core::order::Order>("SELECT * FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        // Stale snapshot claims unpaid.
        order.dev_fee_paid = false;

        let mut confirmed = HashSet::new();
        handle_payment_success(order, &pool, &mut confirmed, "deadbeef").await;
        assert!(confirmed.contains(&id));
    }

    #[tokio::test]
    async fn handle_payment_success_db_failure_logs_critical_without_panic() {
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, None).await;
        let order =
            sqlx::query_as::<_, mostro_core::order::Order>("SELECT * FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        sqlx::query(
            "CREATE TRIGGER fail_orders_update BEFORE UPDATE ON orders \
             BEGIN SELECT RAISE(ABORT, 'forced failure'); END;",
        )
        .execute(&pool)
        .await
        .unwrap();

        let mut confirmed = HashSet::new();
        handle_payment_success(order, &pool, &mut confirmed, "deadbeef").await;
        // Payment was delivered but the DB write failed: the handler
        // logs CRITICAL and does NOT mark the order confirmed.
        assert!(!confirmed.contains(&id));
    }

    #[tokio::test]
    async fn handle_payment_failure_db_failure_is_logged_not_propagated() {
        use mostro_core::prelude::ServiceError;
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, Some("h")).await;
        let order =
            sqlx::query_as::<_, mostro_core::order::Order>("SELECT * FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        sqlx::query(
            "CREATE TRIGGER fail_orders_update BEFORE UPDATE ON orders \
             BEGIN SELECT RAISE(ABORT, 'forced failure'); END;",
        )
        .execute(&pool)
        .await
        .unwrap();

        let err = MostroError::MostroInternalErr(ServiceError::UnexpectedError("x".into()));
        handle_payment_failure(order, &pool, id, &err).await;
    }

    #[tokio::test]
    async fn resolve_dev_fee_invoice_rejects_non_positive_fee() {
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 0, false, None).await;
        let order =
            sqlx::query_as::<_, mostro_core::order::Order>("SELECT * FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(resolve_dev_fee_invoice(&order, &Keys::generate())
            .await
            .is_err());
    }

    #[test]
    fn dev_fee_comment_has_expected_shape() {
        use nostr_sdk::prelude::ToBech32;

        let order_id = uuid::Uuid::new_v4();
        let keys = Keys::generate();
        let comment = dev_fee_comment(&order_id, &keys.public_key());
        assert_eq!(
            comment,
            format!(
                "mostro-dev-fee order={} node={}",
                order_id,
                keys.public_key().to_bech32().unwrap()
            )
        );
        assert!(comment.starts_with("mostro-dev-fee order="));
        assert!(comment.contains(" node=npub1"));
    }

    #[tokio::test]
    async fn send_dev_fee_payment_rejects_non_positive_fee() {
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 0, false, None).await;
        let order =
            sqlx::query_as::<_, mostro_core::order::Order>("SELECT * FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let mut ln = dead_lnd().await;
        assert!(send_dev_fee_payment(&order, "lnbc1p", &mut ln)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn send_dev_fee_payment_fails_fast_when_lnd_unreachable() {
        // Full send path against the dead endpoint: the pre-send track
        // check errors (treated as "never attempted"), the amount check
        // passes (invoice amount == dev_fee), and send_payment_v2 then
        // fails with a transport error → the helper surfaces Err.
        let pool = setup_orders_db().await;
        let id = uuid::Uuid::new_v4();
        insert_test_order(&pool, id, "success", 100, false, None).await;
        let order =
            sqlx::query_as::<_, mostro_core::order::Order>("SELECT * FROM orders WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let invoice = signed_test_invoice(100);
        let mut ln = dead_lnd().await;
        let result = send_dev_fee_payment(&order, &invoice, &mut ln).await;
        assert!(result.is_err(), "dead endpoint must fail the send");
    }
}
