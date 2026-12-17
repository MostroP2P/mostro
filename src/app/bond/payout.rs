//! Phase 3 — bond payout flow.
//!
//! Shared infrastructure that drains the queue of bonds Phase 2 left in
//! [`BondState::PendingPayout`] (and Phase 4+/5+/7 will fill the same
//! queue from the timeout and maker paths). Two entry points:
//!
//! - [`run_bond_payout_cycle`] — called once per scheduler tick. Walks
//!   every `PendingPayout` bond and drives it forward by one step: ask
//!   the non-slashed counterparty for a bolt11 if we haven't yet, then
//!   `send_payment` for the counterparty share. Transitions to
//!   `Forfeited` when `payout_claim_window_days` has elapsed with no
//!   invoice.
//! - [`add_bond_invoice_action`] — the action handler that consumes the
//!   counterparty's `Action::AddBondInvoice` reply, validates it, and
//!   persists the bolt11 onto the bond row.
//!
//! ## Slashed HTLC already claimed
//!
//! The bond hold invoice is **settled at slash time** in
//! [`super::slash::apply_bond_resolution`], not here. By the time this
//! module sees a `PendingPayout` row, the sats are already in Mostro's
//! wallet — this scheduler only drives the counterparty payout
//! (request bolt11 → `send_payment` → retries / forfeiture). Phase 3
//! never calls `settle_hold_invoice`.
//!
//! ## Why a dedicated action type
//!
//! Phase 3 originally reused `Action::AddInvoice` (the buyer-flow
//! action) and disambiguated by looking up a `PendingPayout` bond for
//! the order/sender pair. The protocol decision in this PR is to ship
//! `Action::AddBondInvoice` instead — it's the counterparty-direction
//! dual of Phase 1.5's `Action::PayBondInvoice`, and keeps the two
//! invoice flows disjoint at the routing layer. See
//! `docs/ANTI_ABUSE_BOND.md` §8.1 and §14.3.
//!
//! ## Split snapshot
//!
//! Every `PendingPayout` row was written with `node_share_sats` frozen
//! at the moment of transition (Phase 2 §7.3 step 4). The scheduler
//! reads that column; it never re-reads `slash_node_share_pct` from
//! config. This makes the split deterministic across daemon restarts
//! and operator config changes.
//!
//! ## Recipient resolution
//!
//! The non-slashed counterparty is fixed at slash time in
//! `bonds.payout_recipient` (by `slash_one` and the range slice-slash
//! insert) while the order still names both sides, and the scheduler
//! reads that column first. A waiting-state timeout clears the slashed
//! taker's pubkeys from the order right after the slash, so a resolver
//! that read only the order would name nobody and the share would
//! forfeit whole to the node (MOSTRO-006). Rows slashed before the column
//! existed fall back to recomputing it from `order.{buyer,seller}_pubkey`
//! and `bond.pubkey`, the same mapping the Phase 2 validator uses on the
//! way *in*.

use std::str::FromStr;
use std::time::Duration;

use chrono::Utc;
use fedimint_tonic_lnd::lnrpc::payment::PaymentStatus;
use mostro_core::db::Crud;
use mostro_core::error::{
    CantDoReason,
    MostroError::{self, MostroCantDo, MostroInternalErr},
    ServiceError,
};
use mostro_core::message::{Action, BondPayoutRequest, Message, Payload};
use mostro_core::order::{Kind, Order, SmallOrder};
use mostro_core::transport::UnwrappedMessage;
use nostr_sdk::prelude::*;
use sqlx::{Pool, Sqlite};
use tokio::sync::mpsc::channel;
use tokio::time::timeout;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::app::context::AppContext;
use crate::config::settings::Settings;
use crate::lightning::invoice::{decode_invoice, is_valid_bond_payout_invoice};
use crate::lightning::{
    claim_payout_slot, routing_fee_cap_sats, LndConnector, PayoutCaps, PayoutGateReason,
    SlotVerdict,
};
use crate::util::{bytes_to_string, enqueue_order_msg};

use super::db::{find_bond_by_id, find_bonds_by_state};
use crate::app::health::lnd_sync::LndSyncState;

/// A payout failure our own node caused: payments were deferred at some
/// moment since `sent_at`, the stamp of the send that failed
/// (`bonds.payout_sent_at`, persisted in the same CAS as the hash, so it
/// survives a restart). Without a stamp (a row from before that column
/// existed) nothing is attributed and the normal retry handling applies.
/// The persisted hash is cleared for a terminal failure, so the next tick
/// sends the same invoice again; an indeterminate one keeps it for
/// reconciliation. No retry is consumed and the winner is not re-prompted.
/// Returns whether the failure was handled this way.
async fn defer_bond_failure_if_ours(
    pool: &Pool<Sqlite>,
    bond: &Bond,
    lnd_sync: &LndSyncState,
    kind: PaymentFailureKind,
    payment_hash_hex: &str,
    sent_at: Option<i64>,
) -> bool {
    let Some(started_at) = sent_at else {
        return false;
    };
    if !lnd_sync
        .snapshot()
        .deferred_since(started_at, Utc::now().timestamp())
    {
        return false;
    }
    warn!(
        bond_id = %bond.id,
        order_id = %bond.order_id,
        "bond payout: failed while LND was not synced or reachable; not counting it as a retry"
    );
    if kind == PaymentFailureKind::Terminal {
        if let Err(e) = sqlx::query(
            "UPDATE bonds SET payout_payment_hash = NULL, payout_sent_at = NULL \
             WHERE id = ? AND state = ? AND payout_payment_hash = ?",
        )
        .bind(bond.id)
        .bind(BondState::PendingPayout.to_string())
        .bind(payment_hash_hex)
        .execute(pool)
        .await
        {
            warn!(
                bond_id = %bond.id,
                "bond payout: could not clear the failed hash ({e}); reconciliation will see it again"
            );
        }
    }
    true
}
use super::model::Bond;
use super::types::{BondRole, BondSlashReason, BondState};

/// One full pass over every bond in [`BondState::PendingPayout`].
///
/// Mirror of `dev_fee::run_dev_fee_cycle`: each tick walks the work
/// queue and advances each row by at most one step. The scheduler
/// calls this from a single task, so there is no in-process contention
/// — but every state transition is still done with a guarded CAS so a
/// concurrent admin retry or a daemon restart that re-fires the same
/// tick cannot double-settle a row.
pub async fn run_bond_payout_cycle(
    pool: &Pool<Sqlite>,
    ln_client: &mut LndConnector,
    lnd_sync: &crate::app::health::lnd_sync::LndSyncState,
) {
    let bonds = match find_bonds_by_state(pool, BondState::PendingPayout).await {
        Ok(b) => b,
        Err(e) => {
            error!("bond payout: failed to enumerate PendingPayout bonds: {e}");
            return;
        }
    };
    if bonds.is_empty() {
        return;
    }
    info!(
        "bond payout: processing {} PendingPayout bond(s)",
        bonds.len()
    );

    for bond in bonds {
        // Checked before each bond: a pass can outlast the moment our node
        // stops being able to pay (#1063).
        if lnd_sync.defers_outgoing_payments(chrono::Utc::now().timestamp()) {
            warn!("bond payout: stopping the pass, LND is not synced to chain or not reachable");
            break;
        }
        if let Err(e) = process_one_bond(pool, ln_client, &bond, lnd_sync).await {
            warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "bond payout: bond cycle errored: {e}"
            );
        }
    }
}

/// Drive a single bond forward by one step.
///
/// The bond HTLC was already settled at slash time (Phase 2 §7.3); this
/// state machine only governs the counterparty payout leg:
///
/// ```text
///                          ┌── forfeit window elapsed AND no invoice ──► Forfeited
///                          │
///   PendingPayout ─────────┤── no invoice yet AND cadence ok ──► AddBondInvoice message
///                          │
///                          │── invoice present (or node_share_pct=1.0) ──► [send_payment]
///                          │                                                      │
///                          └──── send_payment success ─► Slashed                  │
///                                                                                 │
///                  retries left ─► retry next tick ◄── send_payment failure ◄─────┤
///                                                                                 │
///       keep invoice (reconcile) ◄── retries exhausted, indeterminate failure ◄───┤
///                                                                                 │
///   re-arm (clear invoice, re-prompt) ◄── exhausted, terminal, in claim window ◄──┤
///                                                                                 │
///                              Failed ◄── exhausted, terminal, past claim window ◄─┘
/// ```
///
/// Each call advances by at most one of these arms; the scheduler
/// reruns the row on the next tick until a terminal state is reached.
/// The re-arm arm (Phase 4.5, [issue #750]) discards an unroutable
/// invoice and loops the row back to the invoice-request sub-phase so
/// the winner is re-prompted; it is bounded by the same forfeit window
/// as the never-claimed case. An *indeterminate* failure (timeout / EOF
/// / send RPC error) never abandons the invoice — see
/// [`PaymentFailureKind`].
///
/// [issue #750]: https://github.com/MostroP2P/mostro/issues/750
/// Phase 6 — should the payout scheduler **skip** `bond` this tick because
/// it is a child payout row (slice slash or maker refund) whose parent
/// range bond is still `Locked`?
///
/// The parent HTLC is settled only at range close
/// (`resolve_range_maker_bond_at_close` → parent `Slashed`); until then the
/// sats backing the child are not in Mostro's wallet, so the child must not
/// request an invoice or attempt `send_payment`. A missing parent (should
/// never happen) is treated as "skip" defensively. Non-child rows
/// (`parent_bond_id IS NULL`) are never blocked.
async fn child_payout_blocked_by_locked_parent(
    pool: &Pool<Sqlite>,
    bond: &Bond,
) -> Result<bool, MostroError> {
    let Some(parent_id) = bond.parent_bond_id else {
        return Ok(false);
    };
    match find_bond_by_id(pool, parent_id).await? {
        Some(parent) => Ok(parent.state == BondState::Locked.to_string()),
        None => {
            warn!(
                bond_id = %bond.id,
                parent_bond_id = %parent_id,
                "bond payout: child row's parent bond is missing; skipping this tick"
            );
            Ok(true)
        }
    }
}

async fn process_one_bond(
    pool: &Pool<Sqlite>,
    ln_client: &mut LndConnector,
    bond: &Bond,
    lnd_sync: &crate::app::health::lnd_sync::LndSyncState,
) -> Result<(), MostroError> {
    // Phase 6 — a child payout row (slice slash or maker refund) must not
    // be driven while its parent range bond is still `Locked`: the parent
    // HTLC has not been settled, so the sats are not yet in Mostro's wallet
    // and there is nothing to pay out from. `resolve_range_maker_bond_at_close`
    // settles the parent (→ `Slashed`) at range close, which unblocks every
    // child row on the next scheduler tick. Skip silently until then.
    if child_payout_blocked_by_locked_parent(pool, bond).await? {
        return Ok(());
    }

    let cfg = Settings::get_bond();
    let claim_window_seconds = cfg
        .map(|c| c.payout_claim_window_days as i64 * 86_400)
        .unwrap_or(15 * 86_400);
    let invoice_window_seconds = cfg
        .map(|c| c.payout_invoice_window_seconds as i64)
        .unwrap_or(300);
    let max_retries = cfg.map(|c| c.payout_max_retries as i64).unwrap_or(5);

    let now = Utc::now().timestamp();
    // Phase 2's slash CAS writes `slashed_at` atomically with the
    // transition to `PendingPayout`. A `None` here is an invariant
    // violation; defaulting to `now` would silently reset the forfeit
    // anchor and could indefinitely defer the forfeit transition.
    let slashed_at = bond.slashed_at.ok_or_else(|| {
        MostroInternalErr(ServiceError::UnexpectedError(format!(
            "bond {} in PendingPayout missing slashed_at (invariant violation)",
            bond.id
        )))
    })?;

    // Forfeit window has elapsed and counterparty never submitted a
    // bolt11: transition to `Forfeited`. The HTLC was already settled
    // at slash time, so the sats are already in Mostro's wallet — no
    // further LND interaction, no `send_payment` attempts. The node
    // retains `amount_sats` in full.
    if bond.payout_invoice.is_none() && now - slashed_at >= claim_window_seconds {
        return forfeit_bond(pool, bond).await;
    }

    // Normal payout: either request an invoice (counterparty leg), or
    // pay the counterparty from the already-settled HTLC funds.
    let counterparty_share = counterparty_share_sats(bond)?;

    if counterparty_share <= 0 {
        // `slash_node_share_pct = 1.0` (or full retention) — there's no
        // counterparty leg. Transition straight to `Slashed`. No
        // `AddBondInvoice` message, no `send_payment`.
        return finalize_node_only(pool, bond).await;
    }

    match bond.payout_invoice.as_deref() {
        None => request_payout_invoice(pool, bond, invoice_window_seconds).await,
        Some(invoice) => {
            pay_counterparty(
                pool,
                ln_client,
                bond,
                invoice,
                max_retries,
                claim_window_seconds,
                lnd_sync,
            )
            .await
        }
    }
}

/// Compute `amount_sats - node_share_sats`, erroring if the row is
/// missing `node_share_sats` or carries an out-of-range value. Phase 2's
/// slash CAS writes the column atomically with the transition to
/// `PendingPayout`, so a `None` here is an invariant violation that
/// should not be defaulted to 0 — silently treating node share as 0
/// would pay the entire bond to the counterparty. The same goes for
/// values outside `0..=amount_sats`: a negative share would corrupt the
/// invoice principal, and a share above the bond would imply Mostro
/// retains more than the user locked. The config's
/// `slash_node_share_pct` validator already rejects out-of-range
/// fractions at startup, but we re-check here as a belt-and-braces
/// guard against a corrupted DB row.
fn counterparty_share_sats(bond: &Bond) -> Result<i64, MostroError> {
    let node_share = bond.node_share_sats.ok_or_else(|| {
        MostroInternalErr(ServiceError::UnexpectedError(format!(
            "bond {} in PendingPayout missing node_share_sats (invariant violation)",
            bond.id
        )))
    })?;
    if !(0..=bond.amount_sats).contains(&node_share) {
        return Err(MostroInternalErr(ServiceError::UnexpectedError(format!(
            "bond {} in PendingPayout has node_share_sats {node_share} outside [0, {}] (invariant violation)",
            bond.id, bond.amount_sats
        ))));
    }
    Ok(bond.amount_sats - node_share)
}

/// Transition a `PendingPayout` row to `Forfeited`.
///
/// The HTLC was settled at slash time, so the sats are already in
/// Mostro's wallet; this function only flips the state. The
/// `AND payout_invoice IS NULL` predicate closes the race against
/// `add_bond_invoice_action`: if the counterparty's late invoice
/// landed between this scheduler's `bond.payout_invoice.is_none()`
/// snapshot and the UPDATE below, we must not flip the row to
/// `Forfeited` and silently discard their bolt11 — on the next tick
/// `pay_counterparty` will take over and route the funds.
async fn forfeit_bond(pool: &Pool<Sqlite>, bond: &Bond) -> Result<(), MostroError> {
    let result = sqlx::query(
        "UPDATE bonds SET state = ? WHERE id = ? AND state = ? AND payout_invoice IS NULL",
    )
    .bind(BondState::Forfeited.to_string())
    .bind(bond.id)
    .bind(BondState::PendingPayout.to_string())
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    if result.rows_affected() == 1 {
        info!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            amount_sats = bond.amount_sats,
            "bond forfeited: claim window elapsed, node retains full amount"
        );
    } else {
        info!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            "forfeit: counterparty invoice landed concurrently; payout will continue on next tick"
        );
    }
    Ok(())
}

/// Counterparty share is empty (`slash_node_share_pct = 1.0`): the
/// HTLC was already settled at slash time, so there is nothing left
/// for the scheduler to do beyond flipping the row to `Slashed`. No
/// messages, no `send_payment`.
async fn finalize_node_only(pool: &Pool<Sqlite>, bond: &Bond) -> Result<(), MostroError> {
    let result = sqlx::query("UPDATE bonds SET state = ? WHERE id = ? AND state = ?")
        .bind(BondState::Slashed.to_string())
        .bind(bond.id)
        .bind(BondState::PendingPayout.to_string())
        .execute(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    if result.rows_affected() == 1 {
        info!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            amount_sats = bond.amount_sats,
            "bond slashed (node-only): full amount retained by Mostro"
        );
    }
    Ok(())
}

/// Ask the non-slashed counterparty for a payout bolt11 via
/// `Action::AddBondInvoice`. Skip if the previous request landed
/// within `payout_invoice_window_seconds`. Bumps
/// `invoice_request_attempts` and `last_invoice_request_at` only — the
/// retry budget (`payout_max_retries`) is for `send_payment` failures
/// once an invoice is in hand, not for invoice-request messages.
async fn request_payout_invoice(
    pool: &Pool<Sqlite>,
    bond: &Bond,
    invoice_window_seconds: i64,
) -> Result<(), MostroError> {
    let now = Utc::now().timestamp();
    if let Some(last) = bond.last_invoice_request_at {
        if now - last < invoice_window_seconds {
            return Ok(());
        }
    }

    let order = match Order::by_id(pool, bond.order_id)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?
    {
        Some(o) => o,
        None => {
            warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "request_payout_invoice: order row missing; skipping"
            );
            return Ok(());
        }
    };

    let reason = bond
        .slashed_reason
        .as_deref()
        .and_then(|s| BondSlashReason::from_str(s).ok())
        .ok_or_else(|| {
            MostroInternalErr(ServiceError::UnexpectedError(format!(
                "bond {} in PendingPayout has unparseable slashed_reason {:?}",
                bond.id, bond.slashed_reason
            )))
        })?;

    let recipient_pubkey = match resolve_payout_recipient(&order, bond, reason)? {
        Some(pk) => pk,
        None => {
            warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "request_payout_invoice: cannot resolve recipient; skipping (will retry on next tick)"
            );
            return Ok(());
        }
    };

    let counterparty_share = counterparty_share_sats(bond)?;

    // `process_one_bond` already errored out on a missing `slashed_at`
    // before dispatching here, but re-check rather than `.unwrap()` so
    // the invariant holds at every emission point — every cadence retry
    // ships the same fixed anchor.
    let slashed_at = bond.slashed_at.ok_or_else(|| {
        MostroInternalErr(ServiceError::UnexpectedError(format!(
            "bond {} in PendingPayout missing slashed_at (invariant violation)",
            bond.id
        )))
    })?;

    let small = build_payout_small_order(&order, counterparty_share)?;

    // Persist the cadence bump *before* enqueuing the outbound
    // message. Order matters: `enqueue_order_msg` mutates an
    // in-process queue that the Nostr publisher flushes
    // asynchronously, so if we enqueued first and then crashed (or
    // the UPDATE itself failed) the durable state would still read
    // "no nudge sent" while the recipient (or relays, after flush)
    // may already have seen one — the next scheduler tick would then
    // emit a duplicate `Action::AddBondInvoice`. Persisting first
    // makes the DB the source of truth: in the worst case (crash
    // between UPDATE and enqueue) the recipient misses *this* nudge
    // and is re-prompted on the next tick after
    // `invoice_window_seconds` elapses — never double-prompted.
    //
    // The `state = 'pending-payout'` predicate also guards against
    // the row having moved out from under us (Forfeited, Slashed, or
    // via the Phase-3 resurrection path). If the UPDATE matches zero
    // rows, abort entirely instead of nudging a bond we can no
    // longer route against.
    let result = sqlx::query(
        "UPDATE bonds \
           SET invoice_request_attempts = invoice_request_attempts + 1, \
               last_invoice_request_at = ? \
         WHERE id = ? AND state = ?",
    )
    .bind(now)
    .bind(bond.id)
    .bind(BondState::PendingPayout.to_string())
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    if result.rows_affected() == 0 {
        return Ok(());
    }

    info!(
        bond_id = %bond.id,
        order_id = %bond.order_id,
        amount_sats = counterparty_share,
        recipient = %recipient_pubkey,
        slashed_at,
        attempt = bond.invoice_request_attempts + 1,
        "bond payout: requesting invoice from counterparty"
    );

    // Ship the structured `BondPayoutRequest` payload (mostro-core
    // 0.11.3): `order.amount` carries the counterparty share and
    // `slashed_at` is the slash anchor the client uses to render the
    // forfeit deadline locally (`slashed_at +
    // bond_payout_claim_window_days * 86_400`). The same anchor is
    // re-shipped verbatim on every cadence retry, so a recipient
    // offline for days still gets a correct deadline once their relay
    // catches up. No human-readable text is bundled — clients render
    // the warning in the user's own locale from these two values.
    enqueue_order_msg(
        None,
        Some(order.id),
        Action::AddBondInvoice,
        Some(Payload::BondPayoutRequest(BondPayoutRequest {
            order: small,
            slashed_at,
        })),
        recipient_pubkey,
        None,
    )
    .await;

    Ok(())
}

/// Maximum number of times the success-path `state = Slashed` CAS will
/// retry on a transient sqlx error before giving up. The payment has
/// already been delivered by the time this CAS runs, so we want a few
/// retries to absorb a brief DB blip — but the persisted
/// `payout_payment_hash` makes the operation idempotent, so it is safe
/// to bail out and let the next scheduler tick reconcile via LND.
const SLASH_CAS_MAX_ATTEMPTS: u32 = 5;

/// `send_payment` the counterparty share to the bolt11 they
/// submitted. The bond HTLC was already settled at slash time, so the
/// sats are already in Mostro's wallet — this function only drives
/// the counterparty leg and on success transitions the row to
/// `Slashed`.
///
/// ## Idempotency
///
/// `send_payment` and the follow-up `state = 'slashed'` CAS are *not*
/// atomic, and the success path is the dangerous one: a payment that
/// reaches LND but whose CAS fails (transient sqlx error, process
/// crash) would leave the row in `PendingPayout` while the sats are
/// already in flight. The next scheduler tick would re-enter here,
/// LND would reject the duplicate `send_payment` against an already-paid
/// invoice, `on_send_payment_failure` would burn the retry budget, and
/// in the worst case the row would flip to `Failed` despite a
/// successful delivery.
///
/// Defense (in order of execution):
///
/// 1. **Reconcile on entry.** If a `payout_payment_hash` is already
///    persisted on the row *and* it matches the current invoice's
///    hash, ask LND `track_payment_v2` what it knows. `Succeeded` →
///    skip the send and CAS straight to `Slashed`. `Failed` → route
///    through `on_send_payment_failure`. `InFlight` → defer to the
///    next tick. `Unknown`/`NotFound`/transport error → fall through
///    to a fresh send (LND will reject re-pay via its own checks).
/// 2. **Persist hash before send.** The routing-fee ceiling and the
///    payment_hash are written in a single CAS guarded on
///    `state = 'pending-payout'`. If the row has moved (e.g.,
///    concurrent `forfeit_bond`), the CAS misses zero rows and we
///    abort the send. If the CAS succeeds, every subsequent entry
///    will see the hash and use the reconciliation path.
/// 3. **Bounded retry on the success CAS.** Up to
///    [`SLASH_CAS_MAX_ATTEMPTS`] attempts with short backoff. If they
///    all fail, the persisted hash means the next tick will reconcile
///    cleanly; we surface the error loudly so operators see it.
async fn pay_counterparty(
    pool: &Pool<Sqlite>,
    ln_client: &mut LndConnector,
    bond: &Bond,
    invoice: &str,
    max_retries: i64,
    claim_window_seconds: i64,
    lnd_sync: &LndSyncState,
) -> Result<(), MostroError> {
    let counterparty_share = counterparty_share_sats(bond)?;

    // Decode the invoice so we can derive the BOLT11 `payment_hash`.
    // `add_bond_invoice_action::is_valid_bond_payout_invoice` already accepted this
    // bolt11; a decode failure here is an invariant violation, so we
    // route it through `on_send_payment_failure` rather than panic.
    let decoded = match decode_invoice(invoice) {
        Ok(d) => d,
        Err(e) => {
            // Structurally unusable invoice — no payment is or will be in
            // flight for it, so this is a terminal failure (safe to
            // abandon and re-prompt for a usable one).
            return on_send_payment_failure(
                pool,
                bond,
                max_retries,
                claim_window_seconds,
                PaymentFailureKind::Terminal,
                &format!("payout invoice decode failed: {e}"),
            )
            .await;
        }
    };
    // `Bolt11Invoice::payment_hash` returns `&sha256::Hash`; the
    // underlying `bitcoin_hashes::sha256::Hash` is `AsRef<[u8]>` so we
    // can take a slice without pulling in the `Hash` trait.
    let payment_hash_ref: &[u8] = decoded.payment_hash().as_ref();
    let payment_hash_hex = bytes_to_string(payment_hash_ref);

    // Step 1 — reconcile on entry. Only meaningful when a hash was
    // previously persisted *and* it matches the current invoice; the
    // mismatch case happens when the counterparty rotated their
    // invoice via `apply_payout_invoice` (resurrection), in which the
    // old hash is irrelevant.
    if let Some(persisted_hash) = bond.payout_payment_hash.as_deref() {
        if persisted_hash == payment_hash_hex {
            match ln_client.lookup_payment_status(payment_hash_ref).await {
                Ok(Some(PaymentStatus::Succeeded)) => {
                    info!(
                        bond_id = %bond.id,
                        order_id = %bond.order_id,
                        "bond payout: reconciled — LND already paid this invoice; finalizing Slashed without re-sending"
                    );
                    return slash_after_success(pool, bond, counterparty_share).await;
                }
                Ok(Some(PaymentStatus::Failed)) => {
                    // Caused by our node's unhealthy spell: not the
                    // winner's retry (#1063).
                    if defer_bond_failure_if_ours(
                        pool,
                        bond,
                        lnd_sync,
                        PaymentFailureKind::Terminal,
                        &payment_hash_hex,
                        bond.payout_sent_at,
                    )
                    .await
                    {
                        return Ok(());
                    }
                    // LND confirms the prior payment for this invoice
                    // failed — terminal, safe to abandon the invoice.
                    return on_send_payment_failure(
                        pool,
                        bond,
                        max_retries,
                        claim_window_seconds,
                        PaymentFailureKind::Terminal,
                        "tracked payment reported Failed on reconciliation",
                    )
                    .await;
                }
                // `Initiated` (LND >= 0.17): the payment is registered but no
                // HTLC has been attempted yet. Not terminal, so treat it like
                // an in-flight payment and never re-send on top of it.
                Ok(Some(PaymentStatus::InFlight)) | Ok(Some(PaymentStatus::Initiated)) => {
                    info!(
                        bond_id = %bond.id,
                        order_id = %bond.order_id,
                        "bond payout: prior send_payment still in flight; deferring to next tick"
                    );
                    return Ok(());
                }
                Ok(Some(PaymentStatus::Unknown)) | Ok(None) => {
                    // LND has no record (pruned, or the prior send
                    // never reached it). Safe to attempt a fresh send;
                    // `send_payment`'s own pre-send check will reject
                    // any payment LND does already know about.
                }
                Err(e) => {
                    warn!(
                        bond_id = %bond.id,
                        order_id = %bond.order_id,
                        "bond payout: reconciliation lookup failed ({e}); falling through to fresh send"
                    );
                }
            }
        }
    }

    // Step 1b — the payout slot gate, same ceilings as the buyer payout
    // (`do_payment`): a bond winner handing in a hold invoice pins an HTLC
    // exactly as a buyer can, and a payout that skipped the gate would
    // still count toward it at LND and keep honest buyers gated. Checked
    // before the hash is persisted, so a held payout leaves no marker: the
    // row stays `PendingPayout` and the next tick simply re-evaluates —
    // deferring, not waiting, because this runs inside the scheduler job.
    // Fails open like the buyer payout: a node that cannot answer is not a
    // reason to strand a payout.
    let destination = decoded.get_payee_pub_key().to_string();
    let caps = PayoutCaps::from_settings(Settings::get_ln());
    let mut reservation = match claim_payout_slot(ln_client, &destination, caps).await {
        Ok(SlotVerdict::Reserved(reservation)) => Some(reservation),
        Ok(SlotVerdict::Held { counted, reason }) => {
            let (count, cap, what) = match reason {
                PayoutGateReason::Destination => (
                    counted.to_destination,
                    caps.per_destination,
                    "to this destination",
                ),
                PayoutGateReason::Total => (counted.total, caps.total, "node-wide"),
            };
            info!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "bond payout: {count} payments already in flight {what} (cap {cap}); deferring to next tick"
            );
            return Ok(());
        }
        Err(e) => {
            warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "bond payout: in-flight payout count unavailable ({e}); sending without the slot gate"
            );
            None
        }
    };

    // The slot claim above can take up to its timeout: if our node stopped
    // being able to pay meanwhile, defer to a later tick like a held slot
    // (nothing persisted, no retry consumed) instead of sending (#1063).
    if lnd_sync.defers_outgoing_payments(chrono::Utc::now().timestamp()) {
        info!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            "bond payout: LND is not synced to chain or not reachable; deferring to next tick"
        );
        drop(reservation.take());
        return Ok(());
    }

    // Step 2 — persist routing-fee cap + payment_hash *before*
    // `send_payment`. The CAS is the idempotency anchor: from this
    // point on, every re-entry into this function for this bond will
    // take the reconciliation branch above instead of issuing a
    // duplicate send.
    // Mirror exactly what `send_payment` will pass to LND as
    // `fee_limit_sat`, so this informational column never misleads an
    // operator debugging a payout (notably small ones, where the
    // `min_routing_fee_sats` floor sets the cap rather than
    // `max_routing_fee`).
    // `payout_sent_at` is stamped here, before the send, so it bounds it:
    // a failure reported later is judged against the LND sync state since
    // this moment (#1063).
    let routing_fee_cap = routing_fee_cap_sats(counterparty_share);
    let sent_at = Utc::now().timestamp();
    let persisted = sqlx::query(
        "UPDATE bonds \
           SET payout_routing_fee_sats = ?, payout_payment_hash = ?, payout_sent_at = ? \
         WHERE id = ? AND state = ?",
    )
    .bind(routing_fee_cap)
    .bind(&payment_hash_hex)
    .bind(sent_at)
    .bind(bond.id)
    .bind(BondState::PendingPayout.to_string())
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    if persisted.rows_affected() == 0 {
        // The row moved off `PendingPayout` between the scheduler's
        // snapshot and this CAS (e.g., concurrent forfeit, manual
        // operator intervention). Skip the send so we never deliver
        // sats against a stale state. The next tick — if any — will
        // re-evaluate.
        info!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            "bond payout: row no longer PendingPayout at hash-persist CAS; skipping send_payment"
        );
        return Ok(());
    }

    // send_payment. The helper caps the fee via `routing_fee_cap_sats`,
    // the same value persisted above as `payout_routing_fee_sats`.
    // `send_payment` consumes LND's payment stream until a terminal state,
    // which a locked-in but unresolved HTLC (hold invoice as the winner's
    // payout invoice, or an HTLC stuck in route) can delay indefinitely, so
    // it is bounded with the same timeout as the buyer payout; LND stops
    // launching route attempts at 60s, so past 75s only an unresolved HTLC
    // keeps the stream open.
    //
    // The bounded send and the status drain run CONCURRENTLY (`join!`):
    // `send_payment` forwards every LND update through `tx` and blocks when
    // the channel fills, so draining only after it returned could deadlock a
    // chatty stream (>100 updates) until the timeout. Same watcher-before-send
    // pattern as the buyer payout in `do_payment`, kept on this task (no
    // spawn) because the scheduler job needs a single combined outcome. The
    // drain always terminates: when the send future ends — normal return, RPC
    // error, or dropped by the timeout — `tx` drops and `rx.recv()` yields
    // `None`.
    let (tx, mut rx) = channel(100);

    let send_fut = timeout(
        crate::lightning::PAYOUT_SEND_PAYMENT_TIMEOUT,
        ln_client.send_payment(invoice, counterparty_share, tx),
    );

    // Collect the first terminal status from the stream. Mirrors
    // dev_fee::send_dev_fee_payment. The drain is bounded transitively by the
    // send-side timeout above: when the send future ends — normal return, RPC
    // error, or dropped at the 75s bound — `tx` drops and `recv()` yields
    // `None`. We track *why* the stream ended: only an explicit
    // `PaymentStatus::Failed` is terminal. A clean EOF leaves the payment
    // outcome unknown (it may still be in flight), so it is routed as
    // `Indeterminate` — `on_send_payment_failure` then keeps the invoice +
    // hash for reconciliation instead of re-prompting.
    let drain_fut = async move {
        let mut outcome = StreamOutcome::Ended;
        while let Some(msg) = rx.recv().await {
            // LND now reports this payment itself; the slot booked at the
            // gate would count it a second time for the rest of the send.
            // Same release point as the buyer payout's watcher.
            reservation.take();
            if let Ok(status) = PaymentStatus::try_from(msg.payment.status) {
                match status {
                    PaymentStatus::Succeeded => {
                        info!(
                            bond_id = %bond.id,
                            order_id = %bond.order_id,
                            "bond payout: paid! {}",
                            crate::lightning::paid::PaymentPaid::from_payment(
                                &msg.payment,
                                routing_fee_cap,
                            )
                        );
                        outcome = StreamOutcome::Succeeded;
                        break;
                    }
                    PaymentStatus::Failed => {
                        outcome = StreamOutcome::Failed(format!(
                            "payment failed: {}",
                            crate::lightning::failure::PayoutFailure::from_payment(
                                &msg.payment,
                                routing_fee_cap,
                            )
                        ));
                        break;
                    }
                    _ => {}
                }
            }
        }
        // Unblock a send that is still pushing updates into a channel we are
        // done reading: dropping `rx` fails its next `listener.send`, so the
        // send future returns immediately instead of riding out the 75s
        // bound for a payment whose verdict we already hold.
        drop(rx);
        outcome
    };

    let (send_outcome, stream) = tokio::join!(send_fut, drain_fut);

    match classify_send_verdict(send_outcome, stream) {
        SendVerdict::Settled => slash_after_success(pool, bond, counterparty_share).await,
        SendVerdict::Failure(kind, msg) => {
            if defer_bond_failure_if_ours(
                pool,
                bond,
                lnd_sync,
                kind,
                &payment_hash_hex,
                Some(sent_at),
            )
            .await
            {
                return Ok(());
            }
            on_send_payment_failure(pool, bond, max_retries, claim_window_seconds, kind, &msg).await
        }
    }
}

/// What the status drain actually observed — exactly the three states its
/// loop can produce, so `classify_send_verdict`'s input domain has no
/// unrepresentable-but-typeable values (no `(succeeded, Some(failure))`
/// pairing, no indeterminate stream failure that nothing emits).
#[derive(Debug, PartialEq)]
enum StreamOutcome {
    /// A `PaymentStatus::Succeeded` update was delivered.
    Succeeded,
    /// A `PaymentStatus::Failed` update was delivered, with its reason.
    Failed(String),
    /// The channel closed (send returned, errored, or was dropped by the
    /// timeout) without a terminal update.
    Ended,
}

/// Combined verdict of a bounded `send_payment` and its concurrent status
/// drain (see `pay_counterparty`).
#[derive(Debug, PartialEq)]
enum SendVerdict {
    /// The stream reported `Succeeded`: the payment settled — finalize the
    /// slash.
    Settled,
    /// No settlement: route through `on_send_payment_failure` with this kind
    /// and cause.
    Failure(PaymentFailureKind, String),
}

/// Classify the joint outcome of the bounded send future and the status
/// drain into a single verdict.
///
/// A terminal verdict from the stream is the payment's actual outcome and
/// takes priority over however the send future ended: a `Succeeded`
/// delivered just before the timeout finalizes the slash immediately instead
/// of deferring to reconciliation, and an explicit `Failed` is safe to act
/// on regardless of the send-side result.
///
/// With no terminal verdict, classify by the most specific cause. Every such
/// branch is indeterminate — the payment may still settle, so the caller
/// keeps the invoice + hash for reconciliation and never re-prompts the
/// winner against a payment that may still succeed. (A locked-in HTLC cannot
/// be cancelled by the sender; dropping the send future on timeout closes
/// our side of the gRPC stream only.)
fn classify_send_verdict(
    send_outcome: Result<Result<(), MostroError>, tokio::time::error::Elapsed>,
    stream: StreamOutcome,
) -> SendVerdict {
    match stream {
        StreamOutcome::Succeeded => SendVerdict::Settled,
        StreamOutcome::Failed(msg) => SendVerdict::Failure(PaymentFailureKind::Terminal, msg),
        StreamOutcome::Ended => {
            let (kind, msg) = match send_outcome {
                Err(_) => (
                    PaymentFailureKind::Indeterminate,
                    format!(
                        "send_payment reached no terminal state after {}s",
                        crate::lightning::PAYOUT_SEND_PAYMENT_TIMEOUT.as_secs()
                    ),
                ),
                Ok(Err(e)) => {
                    // The RPC call itself errored. We cannot be sure the
                    // payment did not partially enter LND.
                    (PaymentFailureKind::Indeterminate, format!("{e}"))
                }
                // Clean EOF with no terminal status: the stream closed
                // without telling us the outcome.
                Ok(Ok(())) => (
                    PaymentFailureKind::Indeterminate,
                    "payment stream ended without terminal status".to_string(),
                ),
            };
            SendVerdict::Failure(kind, msg)
        }
    }
}

/// Flip a `PendingPayout` row to `Slashed` after a confirmed payment.
///
/// Bounded retry: the payment has already been delivered, so a residual
/// DB blip should not leave the row stuck in `PendingPayout` if we can
/// help it. After [`SLASH_CAS_MAX_ATTEMPTS`] failed attempts we bail out
/// with `Err`; the persisted `payout_payment_hash` guarantees the next
/// scheduler tick will reconcile via LND and re-attempt this CAS rather
/// than re-issuing `send_payment`.
async fn slash_after_success(
    pool: &Pool<Sqlite>,
    bond: &Bond,
    counterparty_share: i64,
) -> Result<(), MostroError> {
    let mut last_err: Option<String> = None;
    for attempt in 0..SLASH_CAS_MAX_ATTEMPTS {
        if attempt > 0 {
            // 50ms, 100ms, 200ms, 400ms — short enough to keep the
            // scheduler tick brisk, long enough to give sqlite a chance
            // to clear a BUSY lock.
            let backoff_ms = 50u64 << (attempt - 1);
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        }
        match sqlx::query("UPDATE bonds SET state = ? WHERE id = ? AND state = ?")
            .bind(BondState::Slashed.to_string())
            .bind(bond.id)
            .bind(BondState::PendingPayout.to_string())
            .execute(pool)
            .await
        {
            Ok(result) => {
                if result.rows_affected() == 1 {
                    info!(
                        bond_id = %bond.id,
                        order_id = %bond.order_id,
                        amount_sats = bond.amount_sats,
                        counterparty_share_sats = counterparty_share,
                        "bond payout: send_payment succeeded; bond transitioned to Slashed"
                    );
                    // Phase 3.5: confirm the payout to the winner so
                    // their client can close the claim (best-effort —
                    // never blocks or rolls back the slash).
                    notify_payout_completed(pool, bond, counterparty_share).await;
                } else {
                    // The row moved off `PendingPayout` between the
                    // send_payment and this CAS — only legitimate path
                    // is a parallel reconciliation already promoted the
                    // row to `Slashed`. Log at info and treat as
                    // success.
                    info!(
                        bond_id = %bond.id,
                        order_id = %bond.order_id,
                        "bond payout: Slashed CAS missed (concurrent transition); treating as already-finalized"
                    );
                }
                return Ok(());
            }
            Err(e) => last_err = Some(e.to_string()),
        }
    }
    let cause = last_err.unwrap_or_else(|| "<no underlying error captured>".to_string());
    error!(
        bond_id = %bond.id,
        order_id = %bond.order_id,
        counterparty_share_sats = counterparty_share,
        attempts = SLASH_CAS_MAX_ATTEMPTS,
        "bond payout: send_payment SUCCEEDED but state=Slashed CAS failed after retries — \
         next tick will reconcile via persisted payout_payment_hash. last db error: {cause}"
    );
    Err(MostroInternalErr(ServiceError::DbAccessError(cause)))
}

/// Whether a `send_payment` attempt failed in a way LND has confirmed
/// is terminal (the payment will not settle) or in a way that leaves the
/// outcome unknown (the payment may still be in flight).
///
/// This distinction is load-bearing for the Phase 4.5 re-prompt path
/// ([issue #750] review). Abandoning the current invoice — either by
/// re-arming for a fresh one or by giving up to `Failed` — clears
/// `payout_payment_hash`, which disables [`pay_counterparty`]'s
/// reconciliation branch. Doing that while a payment is still in flight
/// would let a freshly-prompted invoice be paid while the original later
/// settles: a **double payout**. So an invoice may only be abandoned on
/// a `Terminal` failure. An `Indeterminate` one keeps the invoice and
/// its hash so reconciliation can poll LND to a definitive answer on a
/// later tick.
///
/// [issue #750]: https://github.com/MostroP2P/mostro/issues/750
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PaymentFailureKind {
    /// LND reported the payment as `Failed` (via the status stream or
    /// reconciliation), or the invoice is structurally unusable — no
    /// payment is or will be in flight for it.
    Terminal,
    /// Outcome unknown: status-stream timeout, stream EOF, or a
    /// `send_payment` RPC error. The payment may still be in flight.
    Indeterminate,
}

/// Bump `payout_attempts` after a failed `send_payment`. This counter
/// only increments on real `send_payment` failures, not on
/// invoice-request messages.
///
/// What happens once `payout_max_retries` is reached against a single
/// invoice depends on **both** the failure kind and the forfeit window
/// (Phase 4.5, [issue #750]):
///
/// - **Indeterminate failure** (timeout / stream EOF / send RPC error):
///   the payment may still be in flight, so the invoice is **never
///   abandoned** here. The row keeps its `payout_invoice` +
///   `payout_payment_hash` and `pay_counterparty`'s reconciliation
///   branch drives it to a definitive Succeeded / Failed on a later
///   tick. This is the guard against the double-payout the review
///   flagged.
/// - **Terminal failure, inside the claim window**
///   (`now - slashed_at < claim_window`): the unroutable invoice is
///   discarded and the row is re-armed back into the invoice-request
///   sub-phase (`payout_invoice`, `payout_routing_fee_sats`,
///   `payout_payment_hash`, and `last_invoice_request_at` cleared;
///   `payout_attempts` reset to 0; `state` stays `PendingPayout`). The
///   next scheduler tick sees `payout_invoice IS NULL` and re-prompts
///   the winner via `request_payout_invoice`. The `slashed_at` anchor is
///   **never touched**, so re-prompting cannot extend the winner's
///   exposure — the forfeit deadline stays fixed and the
///   re-prompt/retry cycle is bounded by `payout_claim_window_days`
///   (after which `process_one_bond` forfeits the row). This makes the
///   previously-unreachable §8.2 recovery Mostro-driven instead of
///   relying on the winner spontaneously resubmitting.
/// - **Terminal failure, outside the claim window**: there is no point
///   re-prompting past the deadline, so the row transitions to `Failed`
///   — the terminal "we held a valid invoice but could not route it and
///   the window is closed" state, distinct from `Forfeited` (the winner
///   never submitted an invoice at all). `Failed` requires operator
///   attention.
///
/// [issue #750]: https://github.com/MostroP2P/mostro/issues/750
async fn on_send_payment_failure(
    pool: &Pool<Sqlite>,
    bond: &Bond,
    max_retries: i64,
    claim_window_seconds: i64,
    kind: PaymentFailureKind,
    cause: &str,
) -> Result<(), MostroError> {
    // Saturate at `max_retries`: an indeterminate failure never abandons
    // the invoice (see below), so without a cap a long LND outage could
    // grow the counter without bound.
    let new_attempts = std::cmp::min(bond.payout_attempts + 1, max_retries);
    sqlx::query("UPDATE bonds SET payout_attempts = ? WHERE id = ? AND state = ?")
        .bind(new_attempts)
        .bind(bond.id)
        .bind(BondState::PendingPayout.to_string())
        .execute(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    if new_attempts < max_retries {
        warn!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            attempts = new_attempts,
            max_retries,
            "bond payout: send_payment failure ({cause}); will retry on next tick"
        );
        return Ok(());
    }

    // Budget exhausted for the current invoice. An *indeterminate*
    // failure means the payment may still be in flight, so we must NOT
    // abandon the invoice: clearing `payout_invoice` /
    // `payout_payment_hash` would let a freshly-prompted invoice be paid
    // while the original later settles (double payout). Keep the invoice
    // + hash so `pay_counterparty`'s reconciliation branch resolves the
    // payment to a definitive Succeeded / Failed on a later tick; only a
    // Terminal failure (handled below) ever abandons the invoice.
    if kind == PaymentFailureKind::Indeterminate {
        warn!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            attempts = new_attempts,
            "bond payout: retry budget exhausted on an indeterminate failure ({cause}); keeping the current invoice for LND reconciliation — not re-prompting (payment may still be in flight)"
        );
        return Ok(());
    }

    // Terminal failure: no payment is in flight for this invoice, so it
    // is safe to abandon it. Decide between re-prompting the winner
    // (in-window) and giving up (out-of-window) based on the forfeit
    // deadline anchored on `slashed_at`. A missing `slashed_at` is an
    // invariant violation (Phase 2's slash CAS writes it atomically with
    // the transition to `PendingPayout`); treat it conservatively as
    // out-of-window so a corrupted row terminates in `Failed` for
    // operator review rather than looping forever.
    let now = Utc::now().timestamp();
    let within_window = bond
        .slashed_at
        .is_some_and(|slashed_at| now - slashed_at < claim_window_seconds);

    if within_window {
        // Phase 4.5: discard the unroutable invoice and re-arm the
        // invoice-request sub-phase. `request_payout_invoice` gates on
        // `payout_invoice IS NULL`, so clearing it is what re-prompts
        // the winner on the next tick. `last_invoice_request_at` is
        // cleared so the re-prompt fires immediately (the winner has
        // already waited through a full retry budget). `payout_attempts`
        // resets to 0 so the next invoice gets a fresh budget;
        // `payout_routing_fee_sats` / `payout_payment_hash` are cleared
        // because they describe the discarded attempt. `slashed_at` and
        // `invoice_request_attempts` are intentionally left untouched —
        // the deadline must not move, and the nudge counter is bounded
        // by the forfeit window (not the retry budget) so it keeps
        // accumulating across re-prompts for operator visibility.
        let result = sqlx::query(
            "UPDATE bonds \
               SET payout_invoice = NULL, \
                   payout_routing_fee_sats = NULL, \
                   payout_payment_hash = NULL, \
                   payout_sent_at = NULL, \
                   payout_attempts = 0, \
                   last_invoice_request_at = NULL \
             WHERE id = ? AND state = ?",
        )
        .bind(bond.id)
        .bind(BondState::PendingPayout.to_string())
        .execute(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

        if result.rows_affected() == 1 {
            warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                attempts = new_attempts,
                "bond payout: send_payment exhausted retries for this invoice ({cause}); re-requesting a fresh invoice from the winner (still inside claim window, deadline unchanged)"
            );
        } else {
            // The row moved off `PendingPayout` between the attempts
            // bump and this re-arm CAS (e.g. a concurrent forfeit at
            // the window edge). Nothing to do — the winning transition
            // already decided this row's fate.
            info!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "bond payout: re-arm CAS missed (concurrent transition); leaving row as-is"
            );
        }
        return Ok(());
    }

    sqlx::query("UPDATE bonds SET state = ? WHERE id = ? AND state = ?")
        .bind(BondState::Failed.to_string())
        .bind(bond.id)
        .bind(BondState::PendingPayout.to_string())
        .execute(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    error!(
        bond_id = %bond.id,
        order_id = %bond.order_id,
        attempts = new_attempts,
        "bond payout: send_payment exhausted retries past the claim window — transitioning to Failed; node share retained, counterparty share stranded (operator review required). last error: {cause}"
    );
    Ok(())
}

/// Map `(order, bond, reason)` to the non-slashed counterparty's
/// pubkey. Returns `None` when the order's buyer/seller fields are
/// unset (e.g. an in-flight take that never completed) so the caller
/// can no-op and retry on the next tick rather than crash.
///
/// - **`LostDispute`.** The bonded user is the slashed side; the
///   recipient is whoever is *not* `bond.pubkey` on the order. This
///   collapses the four §3.1 cases (sell/buy × seller/buyer) into a
///   single lookup at this layer.
/// - **`Timeout` (Phase 4+).** Same logic — the slashed party is the
///   one responsible for the elapsed waiting state, and the recipient
///   is the other side. The §9.2 table is encoded by *who got
///   slashed*, not consulted here.
///
/// A **maker** bond whose `pubkey` matches neither side (the maker rotated
/// their trade key before the rotation moved the bond along)
/// still pays the taker side, fixed by the order kind: the buyer of a sell
/// order, the seller of a buy order.
pub(super) fn resolve_recipient(
    order: &Order,
    bond: &Bond,
    _reason: BondSlashReason,
) -> Result<Option<PublicKey>, MostroError> {
    let buyer = order.buyer_pubkey.as_deref();
    let seller = order.seller_pubkey.as_deref();
    let recipient_str = match (buyer, seller) {
        (Some(b), Some(s)) if bond.pubkey == b => Some(s),
        (Some(b), Some(s)) if bond.pubkey == s => Some(b),
        (Some(b), Some(s)) if bond.role == BondRole::Maker.to_string() => {
            match order.get_order_kind().map_err(MostroInternalErr)? {
                Kind::Sell => Some(b),
                Kind::Buy => Some(s),
            }
        }
        _ => None,
    };
    let pk = recipient_str
        .map(PublicKey::from_str)
        .transpose()
        .map_err(|e| MostroInternalErr(ServiceError::UnexpectedError(e.to_string())))?;
    Ok(pk)
}

/// Payout recipient for any `PendingPayout` row, Phase-6 aware.
///
/// - **Maker-refund row** (Phase 6: `parent_bond_id` set, `child_order_id`
///   NULL) → the recipient is the **maker themselves** (`bond.pubkey`), not
///   a trade counterparty. This is the unslashed remainder being returned
///   after a partial range slash.
/// - **Everything else** — a normal slash row, or a Phase 6 *slice-slash*
///   child (whose `order_id` is the slice order and whose `pubkey` is the
///   maker's slice-side key) — resolves via [`resolve_recipient`] to the
///   non-`bond.pubkey` side of the order, i.e. the winning counterparty.
pub(super) fn resolve_payout_recipient(
    order: &Order,
    bond: &Bond,
    reason: BondSlashReason,
) -> Result<Option<PublicKey>, MostroError> {
    if bond.parent_bond_id.is_some() && bond.child_order_id.is_none() {
        let pk = PublicKey::from_str(&bond.pubkey)
            .map_err(|e| MostroInternalErr(ServiceError::UnexpectedError(e.to_string())))?;
        return Ok(Some(pk));
    }
    // The recipient fixed at slash time outranks the order: a timeout
    // clears the slashed taker's pubkeys from the order right after the
    // slash, and the order alone then names nobody (MOSTRO-006).
    if let Some(stored) = bond.payout_recipient.as_deref() {
        let pk = PublicKey::from_str(stored)
            .map_err(|e| MostroInternalErr(ServiceError::UnexpectedError(e.to_string())))?;
        return Ok(Some(pk));
    }
    resolve_recipient(order, bond, reason)
}

/// Build the `SmallOrder` carried by bond-payout messages
/// (`AddBondInvoice`, `BondInvoiceAccepted`, `BondPayoutCompleted`).
/// `order.amount` carries the **counterparty share** — the figure the
/// winner's client renders — not the trade amount.
fn build_payout_small_order(
    order: &Order,
    counterparty_share: i64,
) -> Result<SmallOrder, MostroError> {
    let order_kind = order.get_order_kind().map_err(MostroInternalErr)?;
    Ok(SmallOrder::new(
        Some(order.id),
        Some(order_kind),
        None,
        counterparty_share,
        order.fiat_code.clone(),
        order.min_amount,
        order.max_amount,
        order.fiat_amount,
        order.payment_method.clone(),
        order.premium,
        None,
        None,
        None,
        None,
        None,
    ))
}

/// Phase 3.5 — best-effort outbound acknowledgement to the winning
/// counterparty. Enqueues `action` (`BondInvoiceAccepted` or
/// `BondPayoutCompleted`) carrying the order as a `SmallOrder`
/// (amount = counterparty share) to `recipient`.
///
/// Deliberately infallible: a failure to *notify* must never roll back
/// the bond state transition that triggered it. The winner still
/// receives the sats over Lightning; the worst case of a dropped ack is
/// a missing confirmation message, which a later user action or the
/// generic `CantDo` backstop surfaces anyway. Failures are logged, not
/// propagated.
async fn enqueue_payout_ack(
    order: &Order,
    action: Action,
    recipient: PublicKey,
    counterparty_share: i64,
) {
    let small = match build_payout_small_order(order, counterparty_share) {
        Ok(s) => s,
        Err(e) => {
            warn!(
                order_id = %order.id,
                "bond payout: cannot build SmallOrder for {action} ack ({e:?}); skipping notification"
            );
            return;
        }
    };
    enqueue_order_msg(
        None,
        Some(order.id),
        action,
        Some(Payload::Order(small)),
        recipient,
        None,
    )
    .await;
}

/// Phase 3.5 — tell the winner their payout bolt11 was received and the
/// payment is now pending (`Action::BondInvoiceAccepted`). Sent to the
/// submitter (`recipient`) right after the invoice is persisted, so the
/// client stops prompting the user for another invoice. Best-effort.
async fn notify_invoice_received(
    pool: &Pool<Sqlite>,
    bond: &Bond,
    recipient: PublicKey,
    counterparty_share: i64,
) {
    match Order::by_id(pool, bond.order_id).await {
        Ok(Some(order)) => {
            enqueue_payout_ack(
                &order,
                Action::BondInvoiceAccepted,
                recipient,
                counterparty_share,
            )
            .await;
        }
        Ok(None) => warn!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            "bond payout: order row missing; skipping BondInvoiceAccepted ack"
        ),
        Err(e) => warn!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            "bond payout: order load failed ({e}); skipping BondInvoiceAccepted ack"
        ),
    }
}

/// Phase 3.5 — tell the winner the payout succeeded and the claim is
/// closed (`Action::BondPayoutCompleted`). Sent after the
/// `PendingPayout → Slashed` CAS lands. Resolves the recipient the same
/// way the invoice request does (the non-slashed counterparty).
/// Best-effort. **Not** sent on the node-only
/// (`slash_node_share_pct = 1.0`) path — there is no counterparty leg
/// and the winner was never asked for an invoice.
async fn notify_payout_completed(pool: &Pool<Sqlite>, bond: &Bond, counterparty_share: i64) {
    let order = match Order::by_id(pool, bond.order_id).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "bond payout: order row missing; skipping BondPayoutCompleted notification"
            );
            return;
        }
        Err(e) => {
            warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "bond payout: order load failed ({e}); skipping BondPayoutCompleted notification"
            );
            return;
        }
    };
    let reason = match bond
        .slashed_reason
        .as_deref()
        .and_then(|s| BondSlashReason::from_str(s).ok())
    {
        Some(r) => r,
        None => {
            warn!(
                bond_id = %bond.id,
                "bond payout: unparseable slashed_reason {:?}; skipping BondPayoutCompleted notification",
                bond.slashed_reason
            );
            return;
        }
    };
    match resolve_payout_recipient(&order, bond, reason) {
        Ok(Some(recipient)) => {
            enqueue_payout_ack(
                &order,
                Action::BondPayoutCompleted,
                recipient,
                counterparty_share,
            )
            .await;
        }
        Ok(None) => warn!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            "bond payout: cannot resolve recipient; skipping BondPayoutCompleted notification"
        ),
        Err(e) => warn!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            "bond payout: recipient resolution failed ({e:?}); skipping BondPayoutCompleted notification"
        ),
    }
}

// ── Inbound action handler ──────────────────────────────────────────────

/// Outcome of [`apply_payout_invoice`]: distinguishes the three terminal
/// branches so the caller can log appropriately without re-reading the
/// row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InvoiceApplyOutcome {
    /// CAS persisted the invoice onto a `PendingPayout` row that had
    /// `payout_invoice IS NULL`. The scheduler will route on its next
    /// tick.
    Persisted,
    /// CAS flipped a `Failed` row back to `PendingPayout`, overwriting
    /// the stale `payout_invoice` and resetting both attempt counters.
    /// The scheduler will retry `send_payment` against the fresh
    /// invoice on its next tick.
    Resurrected,
    /// CAS did not apply: either the bond's state changed under us
    /// (forfeited, slashed, or another concurrent submission landed
    /// first), `payout_invoice` was already set on a `PendingPayout`
    /// row, or the `Failed` resurrection request landed past the
    /// claim window. The caller maps this to
    /// `CantDo(NotAllowedByStatus)` uniformly.
    Rejected,
}

/// `Action::AddBondInvoice` handler: the counterparty replies with the
/// payout bolt11. Validates the bolt11 against the counterparty share,
/// then routes to one of two CAS branches:
///
/// - **`PendingPayout` + no `payout_invoice` yet.** The first-time
///   submission. Persists the invoice and resets
///   `invoice_request_attempts` to 0.
/// - **`Failed` (within `payout_claim_window_days`).** Resurrection:
///   flips the row back to `PendingPayout`, overwrites the stale
///   `payout_invoice`, resets `payout_attempts` and
///   `invoice_request_attempts` to 0. Gives the user another full
///   retry budget against the fresh bolt11.
///
/// Rejects with `CantDo(NotAllowedByStatus)` for `Forfeited`,
/// `Slashed`, `Released`, or `Failed`-past-claim-window — all the
/// states from which we cannot accept further user-side recovery. The
/// CAS predicate is the arbiter for the in-window cases; the
/// claim-window check is the only piece of clock logic, and it is
/// asymmetric: PendingPayout still admits a late invoice that beats
/// the scheduler's forfeit CAS (§8.2), but `Failed` resurrection is
/// strictly inside the window — `Failed` past the window is operator
/// territory.
pub async fn add_bond_invoice_action(
    ctx: &AppContext,
    msg: Message,
    event: &UnwrappedMessage,
    _my_keys: &Keys,
) -> Result<(), MostroError> {
    let pool = ctx.pool();
    let kind = msg.get_inner_message_kind();
    let order_id = kind.id.ok_or(MostroCantDo(CantDoReason::InvalidPayload))?;
    let payment_request = match kind.get_payment_request() {
        Some(pr) if !pr.is_empty() => pr,
        _ => return Err(MostroCantDo(CantDoReason::InvalidInvoice)),
    };

    let sender = event.sender;
    // Phase 6: a single order can carry more than one payout debt to the
    // *same* recipient (e.g. under `apply_to = both`, a range root may owe
    // the maker both a taker-slash counterparty share and an unslashed
    // refund). Decode the submitted invoice's amount so the finder can
    // disambiguate by `counterparty_share` when several candidates share a
    // recipient. `None` (amountless invoice / decode failure) falls back to
    // the legacy recipient-only match.
    let invoice_share_sats = decode_invoice(&payment_request)
        .ok()
        .and_then(|inv| inv.amount_milli_satoshis())
        .map(|msat| (msat / 1000) as i64);
    let bond = find_recoverable_bond_for_recipient(
        pool,
        order_id,
        &sender.to_string(),
        invoice_share_sats,
    )
    .await?;
    let bond = match bond {
        Some(b) => b,
        None => {
            // No bond on this order is in a state that accepts an
            // invoice from this sender. Could be: the bond was never
            // slashed (nothing to invoice for); the claim window
            // already expired with no invoice and the row moved to
            // `Forfeited`; the bond was already paid (`Slashed`); or
            // some other state. From the user's perspective they look
            // the same — we cannot route their bolt11.
            return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
        }
    };

    let counterparty_share = counterparty_share_sats(&bond)?;
    if counterparty_share <= 0 {
        // `slash_node_share_pct = 1.0` — there is no counterparty
        // share to pay out. Reject so the user isn't left waiting on
        // a payment that will never come.
        return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
    }

    // Validate the bolt11 amount matches the counterparty share. No fee
    // is subtracted because the counterparty share is what arrives at
    // the recipient; routing fees come out of Mostro's own wallet, not
    // the invoice principal. `min_payment_amount` is not applied: the
    // share is computed by the node and may be below the order floor.
    if is_valid_bond_payout_invoice(payment_request.clone(), counterparty_share as u64)
        .await
        .is_err()
    {
        return Err(MostroCantDo(CantDoReason::InvalidInvoice));
    }

    let cfg = Settings::get_bond();
    let claim_window_seconds = cfg
        .map(|c| c.payout_claim_window_days as i64 * 86_400)
        .unwrap_or(15 * 86_400);
    let now = Utc::now().timestamp();

    match apply_payout_invoice(pool, &bond, &payment_request, now, claim_window_seconds).await? {
        InvoiceApplyOutcome::Persisted => {
            info!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                sender = %sender,
                "bond payout: invoice accepted; awaiting scheduler tick for payout"
            );
        }
        InvoiceApplyOutcome::Resurrected => {
            info!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                sender = %sender,
                "bond payout: Failed -> PendingPayout (user submitted fresh invoice within claim window); payout_attempts reset, awaiting scheduler tick for payout"
            );
        }
        InvoiceApplyOutcome::Rejected => {
            return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
        }
    }

    // Phase 3.5: acknowledge receipt to the winner (best-effort) so the
    // client marks the invoice as received and stops prompting the user
    // for another one. The bolt11 is already persisted at this point;
    // a failed ack never affects the payout.
    notify_invoice_received(pool, &bond, sender, counterparty_share).await;
    Ok(())
}

/// Persist `invoice` onto `bond` via one of two state-specific CAS
/// branches. See [`InvoiceApplyOutcome`] for the result shape.
///
/// Race-safety: every transition is a single guarded `UPDATE` against
/// the state column. Two concurrent callers can race, but at most one
/// `UPDATE` matches.
///
/// - `PendingPayout` path uses `WHERE state = 'pending-payout' AND
///   payout_invoice IS NULL`. A second caller that found the row
///   `PendingPayout` but lost the race will see `rows_affected = 0`
///   (either because the invoice is now set or because the row moved
///   on) and gets `Rejected`.
/// - `Failed` path uses `WHERE state = 'failed'`. A second caller that
///   found the row `Failed` but lost the resurrection race will see
///   the row as `PendingPayout` at CAS time, so the predicate fails
///   and they get `Rejected`. The claim-window check is in Rust
///   *before* the CAS; a tiny window-edge race is benign because the
///   CAS itself does not gate on time.
async fn apply_payout_invoice(
    pool: &Pool<Sqlite>,
    bond: &Bond,
    invoice: &str,
    now: i64,
    claim_window_seconds: i64,
) -> Result<InvoiceApplyOutcome, MostroError> {
    let state = match BondState::from_str(&bond.state) {
        Ok(s) => s,
        Err(_) => return Ok(InvoiceApplyOutcome::Rejected),
    };

    match state {
        BondState::PendingPayout => {
            let result = sqlx::query(
                "UPDATE bonds \
                   SET payout_invoice = ?, invoice_request_attempts = 0 \
                 WHERE id = ? AND state = ? AND payout_invoice IS NULL",
            )
            .bind(invoice)
            .bind(bond.id)
            .bind(BondState::PendingPayout.to_string())
            .execute(pool)
            .await
            .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

            if result.rows_affected() == 0 {
                Ok(InvoiceApplyOutcome::Rejected)
            } else {
                Ok(InvoiceApplyOutcome::Persisted)
            }
        }
        BondState::Failed => {
            // `slashed_at` is the anchor for the claim window. A
            // `Failed` row that reached this state via the normal
            // flow always has `slashed_at` set (Phase 2's slash CAS
            // writes it atomically with the transition to
            // `PendingPayout`, and the row never leaves that anchor
            // afterwards). A `None` here would be an invariant
            // violation; reject conservatively rather than treat it
            // as "infinitely recoverable".
            let slashed_at = match bond.slashed_at {
                Some(t) => t,
                None => return Ok(InvoiceApplyOutcome::Rejected),
            };
            if now.saturating_sub(slashed_at) >= claim_window_seconds {
                return Ok(InvoiceApplyOutcome::Rejected);
            }

            // Resurrection CAS. The `state = 'failed'` predicate is
            // the arbiter: two concurrent calls can both pass the
            // Rust claim-window check, but only one matches `state =
            // 'failed'` at execution time. The loser sees
            // `rows_affected = 0` and gets `Rejected`. The scheduler
            // does not race here because it only enumerates
            // `PendingPayout` (Failed is invisible to it), and the
            // row reads consistent on the next tick because we set
            // state + invoice + counters in the same UPDATE.
            //
            // `payout_payment_hash` is also cleared: a row in `Failed`
            // carries the hash of the *previous* invoice's failed
            // payment attempts, and on the next scheduler tick
            // `pay_counterparty` would otherwise compare that stale
            // hash against the freshly-submitted invoice's hash and
            // skip the reconciliation branch. The comparison would
            // mismatch and fall through correctly, but clearing the
            // column here makes the invariant explicit ("a hash on the
            // row always refers to the *current* `payout_invoice`")
            // and gives defense-in-depth against any future code path
            // that reads the hash without re-validating it against the
            // invoice.
            let result = sqlx::query(
                "UPDATE bonds \
                   SET state = ?, \
                       payout_invoice = ?, \
                       payout_attempts = 0, \
                       invoice_request_attempts = 0, \
                       payout_payment_hash = NULL, \
                       payout_sent_at = NULL \
                 WHERE id = ? AND state = ?",
            )
            .bind(BondState::PendingPayout.to_string())
            .bind(invoice)
            .bind(bond.id)
            .bind(BondState::Failed.to_string())
            .execute(pool)
            .await
            .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

            if result.rows_affected() == 0 {
                Ok(InvoiceApplyOutcome::Rejected)
            } else {
                Ok(InvoiceApplyOutcome::Resurrected)
            }
        }
        // Any other state — `Requested`, `Locked`, `Released`,
        // `Slashed`, `Forfeited` — is not user-recoverable via this
        // path. The finder normally never returns these (it filters
        // on `pending-payout` / `failed`), but we treat unexpected
        // input defensively.
        _ => Ok(InvoiceApplyOutcome::Rejected),
    }
}

/// Find a bond on `order_id` whose recipient (the non-slashed side)
/// matches `sender_pubkey` *and* whose state still accepts a new
/// payout invoice from the user.
///
/// "Accepts a new invoice" means either:
/// - `PendingPayout` — the normal path, the user is responding to an
///   `AddBondInvoice` request for the first time (or replacing a
///   submission that hadn't yet landed against a CAS-set row).
/// - `Failed` — the user-recoverable resurrection path. The row's
///   `payout_invoice` is set from a prior failed delivery; the
///   handler will overwrite it and reset the retry counters, subject
///   to the claim window enforced at CAS time.
///
/// The bond row stores `bond.pubkey` = slashed user's trade pubkey,
/// not the recipient's. So we look up the order, compute the
/// recipient via [`resolve_recipient`], and confirm it matches the
/// sender of the AddBondInvoice reply.
async fn find_recoverable_bond_for_recipient(
    pool: &Pool<Sqlite>,
    order_id: Uuid,
    sender_pubkey: &str,
    expected_share_sats: Option<i64>,
) -> Result<Option<Bond>, MostroError> {
    let bonds: Vec<Bond> = sqlx::query_as::<_, Bond>(
        "SELECT * FROM bonds \
          WHERE order_id = ? AND (state = ? OR state = ?) \
          ORDER BY slashed_at DESC",
    )
    .bind(order_id)
    .bind(BondState::PendingPayout.to_string())
    .bind(BondState::Failed.to_string())
    .fetch_all(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    if bonds.is_empty() {
        return Ok(None);
    }

    let order = match Order::by_id(pool, order_id)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?
    {
        Some(o) => o,
        None => return Ok(None),
    };

    // Collect every recoverable row whose recipient matches the sender.
    // Usually there is exactly one; Phase 6 can produce two debts to the
    // same recipient on one order (see caller).
    let mut matches: Vec<Bond> = Vec::new();
    for bond in bonds {
        let reason = match bond
            .slashed_reason
            .as_deref()
            .and_then(|r| BondSlashReason::from_str(r).ok())
        {
            Some(r) => r,
            None => continue,
        };
        if let Some(recipient) = resolve_payout_recipient(&order, &bond, reason)? {
            if recipient.to_string() == sender_pubkey {
                matches.push(bond);
            }
        }
    }

    // Disambiguate by the submitted invoice amount when more than one debt
    // shares the recipient: prefer the row whose counterparty share equals
    // the invoice's amount. Fall back to the first (most recently slashed)
    // match for the single-candidate case or an amountless invoice — this
    // preserves the pre-Phase-6 behaviour exactly.
    if matches.len() > 1 {
        if let Some(target) = expected_share_sats {
            if let Some(exact) = matches.iter().find(|b| {
                counterparty_share_sats(b)
                    .map(|s| s == target)
                    .unwrap_or(false)
            }) {
                return Ok(Some(exact.clone()));
            }
        }
    }
    Ok(matches.into_iter().next())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::bond::db::create_bond;
    use crate::app::bond::types::BondRole;
    use mostro_core::order::{Kind, Status};
    use sqlx::sqlite::SqlitePoolOptions;

    async fn setup_pool() -> Pool<Sqlite> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(":memory:")
            .await
            .expect("open in-memory sqlite");
        sqlx::query(include_str!(
            "../../../migrations/20221222153301_orders.sql"
        ))
        .execute(&pool)
        .await
        .expect("orders migration");
        for stmt in include_str!("../../../migrations/20251126120000_dev_fee.sql")
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.lines().all(|l| l.trim_start().starts_with("--")))
        {
            sqlx::query(stmt)
                .execute(&pool)
                .await
                .expect("dev_fee migration");
        }
        sqlx::query(include_str!(
            "../../../migrations/20260423120000_anti_abuse_bond.sql"
        ))
        .execute(&pool)
        .await
        .expect("bonds migration");
        sqlx::query(include_str!(
            "../../../migrations/20260518120000_bond_payout_payment_hash.sql"
        ))
        .execute(&pool)
        .await
        .expect("bond_payout_payment_hash migration");
        sqlx::query(include_str!(
            "../../../migrations/20260913120000_bond_payout_recipient.sql"
        ))
        .execute(&pool)
        .await
        .expect("bond_payout_recipient migration");
        sqlx::query(include_str!(
            "../../../migrations/20261015120100_bond_payout_sent_at.sql"
        ))
        .execute(&pool)
        .await
        .expect("bond_payout_sent_at migration");
        // cashu escrow columns (mostro-core 0.12.1) — `Order::by_id` SELECTs
        // them. Apply each ALTER separately for the same reason as dev_fee.
        for stmt in include_str!("../../../migrations/20260530120000_cashu_escrow_fields.sql")
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.lines().all(|l| l.trim_start().starts_with("--")))
        {
            sqlx::query(stmt)
                .execute(&pool)
                .await
                .expect("cashu escrow migration");
        }
        pool
    }

    fn taker_pk() -> &'static str {
        "1111111111111111111111111111111111111111111111111111111111111111"
    }
    fn maker_pk() -> &'static str {
        "2222222222222222222222222222222222222222222222222222222222222222"
    }

    async fn insert_order(pool: &Pool<Sqlite>, id: Uuid, seller: &str, buyer: &str) {
        sqlx::query(
            r#"INSERT INTO orders (
                id, kind, event_id, status, premium, payment_method,
                amount, fiat_code, fiat_amount, created_at, expires_at,
                seller_pubkey, buyer_pubkey
            ) VALUES (?, 'sell', ?, ?, 0, 'cash', 100000, 'USD', 10, 0, 0, ?, ?)"#,
        )
        .bind(id)
        .bind(id.simple().to_string())
        .bind(Status::Dispute.to_string())
        .bind(seller)
        .bind(buyer)
        .execute(pool)
        .await
        .expect("insert order");
    }

    fn pending_payout_bond(
        order_id: Uuid,
        pubkey: &str,
        amount: i64,
        node_share: i64,
        slashed_at: i64,
        invoice: Option<&str>,
        last_request: Option<i64>,
    ) -> Bond {
        let mut b = Bond::new_requested(order_id, pubkey.to_string(), BondRole::Taker, amount);
        b.state = BondState::PendingPayout.to_string();
        b.node_share_sats = Some(node_share);
        b.slashed_reason = Some(BondSlashReason::LostDispute.to_string());
        b.slashed_at = Some(slashed_at);
        b.payout_invoice = invoice.map(|s| s.to_string());
        b.last_invoice_request_at = last_request;
        b
    }

    #[test]
    fn resolve_recipient_sell_order_taker_buyer_slashed() {
        // Sell-order: maker=seller, taker=buyer. Bond is on the
        // taker (buyer). Recipient = seller (the non-slashed side).
        let order = Order {
            kind: Kind::Sell.to_string(),
            seller_pubkey: Some(maker_pk().to_string()),
            buyer_pubkey: Some(taker_pk().to_string()),
            ..Order::default()
        };
        let bond = pending_payout_bond(Uuid::new_v4(), taker_pk(), 10_000, 5_000, 0, None, None);
        let r = resolve_recipient(&order, &bond, BondSlashReason::LostDispute).unwrap();
        assert_eq!(r.unwrap().to_string(), maker_pk());
    }

    #[test]
    fn resolve_recipient_buy_order_taker_seller_slashed() {
        let order = Order {
            kind: Kind::Buy.to_string(),
            buyer_pubkey: Some(maker_pk().to_string()),
            seller_pubkey: Some(taker_pk().to_string()),
            ..Order::default()
        };
        let bond = pending_payout_bond(Uuid::new_v4(), taker_pk(), 10_000, 5_000, 0, None, None);
        let r = resolve_recipient(&order, &bond, BondSlashReason::LostDispute).unwrap();
        assert_eq!(r.unwrap().to_string(), maker_pk());
    }

    /// MOSTRO-006: the timeout republish cleared the slashed taker's
    /// pubkeys from the order, so the order alone named nobody and the
    /// share forfeited to the node. The recipient fixed at slash time
    /// still names the maker.
    #[test]
    fn resolve_payout_recipient_prefers_the_recipient_fixed_at_slash_time() {
        let order = Order {
            kind: Kind::Sell.to_string(),
            seller_pubkey: Some(maker_pk().to_string()),
            buyer_pubkey: None,
            ..Order::default()
        };
        let mut bond =
            pending_payout_bond(Uuid::new_v4(), taker_pk(), 10_000, 5_000, 0, None, None);
        bond.slashed_reason = Some(BondSlashReason::Timeout.to_string());
        bond.payout_recipient = Some(maker_pk().to_string());
        let r = resolve_payout_recipient(&order, &bond, BondSlashReason::Timeout).unwrap();
        assert_eq!(r.unwrap().to_string(), maker_pk());
    }

    /// A maker bond whose `pubkey` went stale (the maker
    /// rotated their trade key) still pays the taker side.
    #[test]
    fn resolve_recipient_maker_bond_with_stale_pubkey_pays_the_taker() {
        let rotated = "3333333333333333333333333333333333333333333333333333333333333333";
        for (kind, seller, buyer) in [
            (Kind::Sell, rotated, taker_pk()),
            (Kind::Buy, taker_pk(), rotated),
        ] {
            let order = Order {
                kind: kind.to_string(),
                seller_pubkey: Some(seller.to_string()),
                buyer_pubkey: Some(buyer.to_string()),
                ..Order::default()
            };
            let mut bond =
                pending_payout_bond(Uuid::new_v4(), maker_pk(), 10_000, 5_000, 0, None, None);
            bond.role = BondRole::Maker.to_string();
            let r = resolve_recipient(&order, &bond, BondSlashReason::Timeout).unwrap();
            assert_eq!(r.unwrap().to_string(), taker_pk(), "{kind} order");
        }
    }

    #[test]
    fn resolve_recipient_missing_buyer_returns_none() {
        let order = Order {
            kind: Kind::Sell.to_string(),
            seller_pubkey: Some(maker_pk().to_string()),
            buyer_pubkey: None,
            ..Order::default()
        };
        let bond = pending_payout_bond(Uuid::new_v4(), taker_pk(), 10_000, 5_000, 0, None, None);
        let r = resolve_recipient(&order, &bond, BondSlashReason::LostDispute).unwrap();
        assert!(r.is_none());
    }

    #[test]
    fn resolve_payout_recipient_refund_row_pays_the_maker() {
        // Phase 6 maker-refund row: `parent_bond_id` set, `child_order_id`
        // NULL, `pubkey` = the maker. The recipient is the maker themselves,
        // not the trade counterparty.
        let order = Order {
            kind: Kind::Sell.to_string(),
            seller_pubkey: Some(maker_pk().to_string()),
            buyer_pubkey: Some(taker_pk().to_string()),
            ..Order::default()
        };
        let mut refund = pending_payout_bond(Uuid::new_v4(), maker_pk(), 600, 0, 0, None, None);
        refund.parent_bond_id = Some(Uuid::new_v4());
        refund.child_order_id = None;
        let r = resolve_payout_recipient(&order, &refund, BondSlashReason::LostDispute).unwrap();
        assert_eq!(
            r.unwrap().to_string(),
            maker_pk(),
            "the unslashed-remainder refund is paid back to the maker"
        );
    }

    #[test]
    fn resolve_payout_recipient_slice_slash_pays_the_winner() {
        // Phase 6 slice-slash child: `child_order_id` set, `pubkey` = the
        // maker's slice-side key → recipient = the slice's other side (the
        // winner), exactly as a normal slash resolves.
        let order = Order {
            kind: Kind::Sell.to_string(),
            seller_pubkey: Some(maker_pk().to_string()),
            buyer_pubkey: Some(taker_pk().to_string()),
            ..Order::default()
        };
        let mut child = pending_payout_bond(Uuid::new_v4(), maker_pk(), 400, 200, 0, None, None);
        child.parent_bond_id = Some(Uuid::new_v4());
        child.child_order_id = Some(Uuid::new_v4());
        let r = resolve_payout_recipient(&order, &child, BondSlashReason::LostDispute).unwrap();
        assert_eq!(
            r.unwrap().to_string(),
            taker_pk(),
            "a slice slash pays the non-maker winner"
        );
    }

    #[tokio::test]
    async fn child_payout_blocked_while_parent_locked() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;

        let mut parent =
            Bond::new_requested(order_id, maker_pk().to_string(), BondRole::Maker, 1_000);
        parent.state = BondState::Locked.to_string();
        let parent = create_bond(&pool, parent).await.unwrap();

        let mut child = pending_payout_bond(order_id, maker_pk(), 400, 0, 0, None, None);
        child.parent_bond_id = Some(parent.id);
        child.child_order_id = Some(order_id);
        let child = create_bond(&pool, child).await.unwrap();

        // Parent Locked → child must be skipped.
        assert!(child_payout_blocked_by_locked_parent(&pool, &child)
            .await
            .unwrap());

        // Settle the parent (range close) → child is unblocked.
        sqlx::query("UPDATE bonds SET state = ? WHERE id = ?")
            .bind(BondState::Slashed.to_string())
            .bind(parent.id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!child_payout_blocked_by_locked_parent(&pool, &child)
            .await
            .unwrap());

        // A normal (non-child) row is never blocked.
        let normal = pending_payout_bond(order_id, taker_pk(), 1_000, 0, 0, None, None);
        assert!(!child_payout_blocked_by_locked_parent(&pool, &normal)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn request_payout_invoice_respects_cadence_window() {
        // A request issued within `invoice_window_seconds` of the
        // previous one must no-op. This is the load-bearing guard
        // against spamming the counterparty on every 60s tick.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            now,
            None,
            Some(now - 10), // 10s ago, well within 300s window
        );
        let bond = create_bond(&pool, bond).await.unwrap();

        request_payout_invoice(&pool, &bond, 300).await.unwrap();

        let row: (i64, Option<i64>) = sqlx::query_as(
            "SELECT invoice_request_attempts, last_invoice_request_at FROM bonds WHERE id = ?",
        )
        .bind(bond.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        // Counter must NOT have advanced and timestamp must be
        // untouched.
        assert_eq!(row.0, 0);
        assert_eq!(row.1, Some(now - 10));
    }

    /// Count queued `Action::AddBondInvoice` messages targeting
    /// `order_id`. Used to verify enqueue ordering against the
    /// global `MESSAGE_QUEUES` without conflicting with concurrent
    /// tests — each test's `order_id` is a fresh `Uuid::new_v4()`
    /// so filtering by it makes the count deterministic.
    async fn count_add_bond_invoice_msgs(order_id: Uuid) -> usize {
        use crate::config::MESSAGE_QUEUES;
        MESSAGE_QUEUES
            .queue_order_msg
            .read()
            .await
            .iter()
            .filter(|(m, _)| {
                let kind = m.get_inner_message_kind();
                kind.id == Some(order_id) && kind.action == Action::AddBondInvoice
            })
            .count()
    }

    #[tokio::test]
    async fn request_payout_invoice_persists_before_enqueue_happy_path() {
        // Happy path: a PendingPayout bond with no prior request lands
        // in the UPDATE branch. The UPDATE bumps the counter and
        // timestamp atomically *before* the enqueue, and the enqueue
        // then publishes exactly one `Action::AddBondInvoice` message
        // to the recipient. Both halves must be observable post-call.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let bond = pending_payout_bond(order_id, taker_pk(), 10_000, 5_000, now, None, None);
        let bond = create_bond(&pool, bond).await.unwrap();

        let before = count_add_bond_invoice_msgs(order_id).await;
        request_payout_invoice(&pool, &bond, 300).await.unwrap();
        let after = count_add_bond_invoice_msgs(order_id).await;

        // Durable state advanced.
        let row: (i64, Option<i64>) = sqlx::query_as(
            "SELECT invoice_request_attempts, last_invoice_request_at FROM bonds WHERE id = ?",
        )
        .bind(bond.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, 1);
        assert!(row.1.is_some_and(|t| t >= now));

        // Exactly one outbound message for this order_id.
        assert_eq!(after - before, 1);
    }

    #[tokio::test]
    async fn request_payout_invoice_proceeds_after_cadence_window_elapsed() {
        // The counterpart of `respects_cadence_window`: `last_invoice_request_at`
        // is `Some`, but old enough that `invoice_window_seconds` has already
        // elapsed. Execution must fall through the inner `if` (not return
        // early) and issue a fresh request exactly like the no-prior-request
        // case — this is the branch the cadence guard's "not yet expired"
        // twin never exercises.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            now,
            None,
            Some(now - 400), // 400s ago, past the 300s window
        );
        let bond = create_bond(&pool, bond).await.unwrap();

        let before = count_add_bond_invoice_msgs(order_id).await;
        request_payout_invoice(&pool, &bond, 300).await.unwrap();
        let after = count_add_bond_invoice_msgs(order_id).await;

        let row: (i64, Option<i64>) = sqlx::query_as(
            "SELECT invoice_request_attempts, last_invoice_request_at FROM bonds WHERE id = ?",
        )
        .bind(bond.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, 1);
        assert!(row.1.is_some_and(|t| t >= now));
        assert_eq!(after - before, 1);
    }

    #[tokio::test]
    async fn request_payout_invoice_skips_enqueue_when_state_moved_off_pending_payout() {
        // Persist-first guarantee: if the row's state moved out of
        // `PendingPayout` between the scheduler snapshot and the
        // CAS UPDATE (Forfeited, Failed via the resurrection path,
        // Slashed, etc.), the `WHERE state = 'pending-payout'`
        // predicate yields `rows_affected = 0` and we must abort
        // *without* enqueuing. Otherwise the recipient would get a
        // nudge for a bond we cannot route against, and the cadence
        // bookkeeping would stay out of sync with what was sent.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        // Snapshot says PendingPayout — the in-memory `bond` we'll
        // pass to the function carries that state.
        let bond = pending_payout_bond(order_id, taker_pk(), 10_000, 5_000, now, None, None);
        let bond = create_bond(&pool, bond).await.unwrap();
        // Simulate the row having moved on under us: flip it to
        // Forfeited in the DB *after* the scheduler's snapshot
        // captured it as PendingPayout.
        sqlx::query("UPDATE bonds SET state = ? WHERE id = ?")
            .bind(BondState::Forfeited.to_string())
            .bind(bond.id)
            .execute(&pool)
            .await
            .unwrap();

        let before = count_add_bond_invoice_msgs(order_id).await;
        request_payout_invoice(&pool, &bond, 300).await.unwrap();
        let after = count_add_bond_invoice_msgs(order_id).await;

        // Durable state unchanged (CAS rejected by state predicate).
        let row: (i64, Option<i64>) = sqlx::query_as(
            "SELECT invoice_request_attempts, last_invoice_request_at FROM bonds WHERE id = ?",
        )
        .bind(bond.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, 0);
        assert_eq!(row.1, None);

        // Crucially: no message was enqueued. This is what
        // persist-first guarantees — the UPDATE failure short-circuits
        // before the enqueue.
        assert_eq!(after, before);
    }

    #[tokio::test]
    async fn forfeit_bond_transitions_pending_to_forfeited() {
        // The HTLC is settled at slash time (Phase 2), so `forfeit_bond`
        // is now a pure SQL transition with the `payout_invoice IS NULL`
        // CAS guard. No LND dependency.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let bond = pending_payout_bond(order_id, taker_pk(), 10_000, 5_000, now, None, None);
        let bond = create_bond(&pool, bond).await.unwrap();

        forfeit_bond(&pool, &bond).await.unwrap();

        let after: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.0, BondState::Forfeited.to_string());
    }

    #[tokio::test]
    async fn forfeit_bond_skips_when_invoice_landed_concurrently() {
        // If a late `add_bond_invoice_action` persisted a `payout_invoice`
        // between the scheduler's snapshot and the forfeit UPDATE, the
        // CAS predicate (`AND payout_invoice IS NULL`) must hold the row
        // in `PendingPayout` so the next tick can route to
        // `pay_counterparty` instead of discarding the bolt11.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            now,
            Some("lnbc1pCONCURRENT"),
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();

        forfeit_bond(&pool, &bond).await.unwrap();

        let after: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.0, BondState::PendingPayout.to_string());
    }

    #[tokio::test]
    async fn send_payment_failure_past_window_flips_to_failed() {
        // After `max_retries` consecutive `send_payment` failures, a bond
        // whose claim window has already elapsed must transition
        // `PendingPayout -> Failed` (Phase 4.5: re-prompting is pointless
        // past the deadline). Exercises `on_send_payment_failure` with a
        // tight retry budget and an out-of-window `slashed_at`.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        // slashed_at older than the claim window → out of window.
        let slashed_at = Utc::now().timestamp() - (CLAIM_WINDOW_SECONDS + 86_400);
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            slashed_at,
            Some("lnbc1pSOMETHING"),
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();

        // First failure: attempts 0 -> 1, still PendingPayout.
        on_send_payment_failure(
            &pool,
            &bond,
            3,
            CLAIM_WINDOW_SECONDS,
            PaymentFailureKind::Terminal,
            "transient",
        )
        .await
        .unwrap();
        let bond_after_1: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(bond_after_1.payout_attempts, 1);
        assert_eq!(bond_after_1.state, BondState::PendingPayout.to_string());

        // Second + third failures use the *fresh* row each time so the
        // counter math is exercised end-to-end. Third must flip Failed.
        on_send_payment_failure(
            &pool,
            &bond_after_1,
            3,
            CLAIM_WINDOW_SECONDS,
            PaymentFailureKind::Terminal,
            "transient",
        )
        .await
        .unwrap();
        let bond_after_2: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(bond_after_2.payout_attempts, 2);

        on_send_payment_failure(
            &pool,
            &bond_after_2,
            3,
            CLAIM_WINDOW_SECONDS,
            PaymentFailureKind::Terminal,
            "transient",
        )
        .await
        .unwrap();
        let bond_after_3: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(bond_after_3.payout_attempts, 3);
        assert_eq!(bond_after_3.state, BondState::Failed.to_string());
    }

    #[tokio::test]
    async fn send_payment_failure_within_window_reprompts_winner() {
        // Phase 4.5 / issue #750: after `max_retries` send_payment
        // failures against a submitted invoice, a bond still inside its
        // claim window must NOT terminate in `Failed`. Instead it
        // re-arms the invoice-request sub-phase: `payout_invoice` and
        // the per-attempt columns are cleared, `payout_attempts` resets
        // to 0, the row stays `PendingPayout`, and `slashed_at` (the
        // forfeit anchor) is left untouched so the deadline never moves.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let slashed_at = Utc::now().timestamp();
        let mut bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            slashed_at,
            Some("lnbc1pSTALE"),
            Some(slashed_at), // last_invoice_request_at set
        );
        // Simulate the per-attempt state accumulated during the failed
        // send: a routing-fee cap and a payment hash from the stale
        // invoice, plus one prior nudge to the winner.
        bond.payout_routing_fee_sats = Some(50);
        bond.payout_payment_hash = Some("deadbeef".to_string());
        bond.invoice_request_attempts = 1;
        let bond = create_bond(&pool, bond).await.unwrap();

        // First two failures: budget not exhausted, row stays put with
        // its invoice and counters intact.
        on_send_payment_failure(
            &pool,
            &bond,
            3,
            CLAIM_WINDOW_SECONDS,
            PaymentFailureKind::Terminal,
            "transient",
        )
        .await
        .unwrap();
        let after_1: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after_1.payout_attempts, 1);
        assert_eq!(after_1.state, BondState::PendingPayout.to_string());
        assert_eq!(after_1.payout_invoice.as_deref(), Some("lnbc1pSTALE"));

        on_send_payment_failure(
            &pool,
            &after_1,
            3,
            CLAIM_WINDOW_SECONDS,
            PaymentFailureKind::Terminal,
            "transient",
        )
        .await
        .unwrap();
        let after_2: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after_2.payout_attempts, 2);

        // Third failure hits `max_retries` (3) inside the window → re-arm.
        on_send_payment_failure(
            &pool,
            &after_2,
            3,
            CLAIM_WINDOW_SECONDS,
            PaymentFailureKind::Terminal,
            "transient",
        )
        .await
        .unwrap();
        let after_3: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();

        // Re-armed back into the invoice-request sub-phase, NOT Failed.
        assert_eq!(after_3.state, BondState::PendingPayout.to_string());
        assert!(after_3.payout_invoice.is_none());
        assert!(after_3.payout_routing_fee_sats.is_none());
        assert!(after_3.payout_payment_hash.is_none());
        assert!(after_3.last_invoice_request_at.is_none());
        assert_eq!(after_3.payout_attempts, 0);
        // Forfeit anchor untouched: the deadline must not move.
        assert_eq!(after_3.slashed_at, Some(slashed_at));
        // Nudge counter is bounded by the forfeit window, not the retry
        // budget, so it is preserved across the re-prompt.
        assert_eq!(after_3.invoice_request_attempts, 1);
    }

    #[tokio::test]
    async fn send_payment_indeterminate_failure_keeps_invoice() {
        // Double-payout guard (issue #750 review): when the retry budget
        // is exhausted by *indeterminate* failures (status-stream
        // timeout / EOF / send RPC error), the payment for the current
        // invoice may still be in flight. The row must keep its invoice
        // AND `payout_payment_hash` so `pay_counterparty`'s
        // reconciliation branch can poll LND before any new invoice is
        // paid — it must NOT re-arm (clear) or flip to `Failed`, even
        // well inside the claim window.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let slashed_at = Utc::now().timestamp();
        let mut bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            slashed_at,
            Some("lnbc1pINFLIGHT"),
            Some(slashed_at),
        );
        bond.payout_routing_fee_sats = Some(50);
        bond.payout_payment_hash = Some("cafebabe".to_string());
        let bond = create_bond(&pool, bond).await.unwrap();

        // Exhaust the budget with indeterminate failures.
        let mut current = bond;
        for _ in 0..3 {
            on_send_payment_failure(
                &pool,
                &current,
                3,
                CLAIM_WINDOW_SECONDS,
                PaymentFailureKind::Indeterminate,
                "stream timed out",
            )
            .await
            .unwrap();
            current = sqlx::query_as::<_, Bond>("SELECT * FROM bonds WHERE id = ?")
                .bind(current.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        }

        // Still PendingPayout, invoice + hash intact for reconciliation.
        assert_eq!(current.state, BondState::PendingPayout.to_string());
        assert_eq!(current.payout_invoice.as_deref(), Some("lnbc1pINFLIGHT"));
        assert_eq!(current.payout_payment_hash.as_deref(), Some("cafebabe"));
        // Counter saturates at max_retries rather than growing unbounded.
        assert_eq!(current.payout_attempts, 3);

        // A further indeterminate failure keeps it pinned, never Failed.
        on_send_payment_failure(
            &pool,
            &current,
            3,
            CLAIM_WINDOW_SECONDS,
            PaymentFailureKind::Indeterminate,
            "stream eof",
        )
        .await
        .unwrap();
        let after: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(current.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.state, BondState::PendingPayout.to_string());
        assert_eq!(after.payout_attempts, 3);
        assert_eq!(after.payout_invoice.as_deref(), Some("lnbc1pINFLIGHT"));
        assert_eq!(after.payout_payment_hash.as_deref(), Some("cafebabe"));
    }

    /// Produce a real `tokio::time::error::Elapsed` (it has no public
    /// constructor): a zero-duration timeout over a pending future.
    async fn elapsed() -> tokio::time::error::Elapsed {
        timeout(std::time::Duration::ZERO, std::future::pending::<()>())
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn classify_stream_succeeded_wins_over_send_timeout() {
        // A Succeeded delivered just before the 75s cutoff is the payment's
        // real outcome: finalize the slash immediately instead of deferring
        // to reconciliation, no matter how the send future ended.
        let verdict = classify_send_verdict(Err(elapsed().await), StreamOutcome::Succeeded);
        assert_eq!(verdict, SendVerdict::Settled);
    }

    #[tokio::test]
    async fn classify_stream_terminal_failed_maps_to_terminal() {
        let verdict = classify_send_verdict(
            Ok(Ok(())),
            StreamOutcome::Failed("payment failed: reason 1".to_string()),
        );
        assert_eq!(
            verdict,
            SendVerdict::Failure(
                PaymentFailureKind::Terminal,
                "payment failed: reason 1".to_string()
            )
        );
    }

    #[tokio::test]
    async fn classify_send_timeout_is_indeterminate() {
        // The Elapsed branch: dropping the send future does not cancel a
        // locked-in HTLC, so the verdict must be Indeterminate (keep the
        // invoice + hash for reconciliation), never Terminal.
        let verdict = classify_send_verdict(Err(elapsed().await), StreamOutcome::Ended);
        assert_eq!(
            verdict,
            SendVerdict::Failure(
                PaymentFailureKind::Indeterminate,
                format!(
                    "send_payment reached no terminal state after {}s",
                    crate::lightning::PAYOUT_SEND_PAYMENT_TIMEOUT.as_secs()
                )
            )
        );
    }

    #[tokio::test]
    async fn classify_send_rpc_error_is_indeterminate() {
        let rpc_err = MostroInternalErr(ServiceError::LnPaymentError("boom".to_string()));
        let verdict = classify_send_verdict(Ok(Err(rpc_err)), StreamOutcome::Ended);
        match verdict {
            SendVerdict::Failure(PaymentFailureKind::Indeterminate, msg) => {
                assert!(
                    msg.contains("boom"),
                    "cause must carry the RPC error: {msg}"
                );
            }
            other => panic!("expected indeterminate failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn classify_stream_succeeded_wins_over_send_error() {
        // Once the drain sees Succeeded it drops `rx`, which fails the send's
        // next `listener.send` — the resulting Ok(Err(..)) from the send
        // future must not shadow the settled verdict.
        let send_err = MostroInternalErr(ServiceError::LnNodeError("channel closed".to_string()));
        let verdict = classify_send_verdict(Ok(Err(send_err)), StreamOutcome::Succeeded);
        assert_eq!(verdict, SendVerdict::Settled);
    }

    #[tokio::test]
    async fn classify_stream_eof_is_indeterminate() {
        let verdict = classify_send_verdict(Ok(Ok(())), StreamOutcome::Ended);
        assert_eq!(
            verdict,
            SendVerdict::Failure(
                PaymentFailureKind::Indeterminate,
                "payment stream ended without terminal status".to_string()
            )
        );
    }

    #[tokio::test]
    async fn finalize_node_only_transitions_to_slashed() {
        // `slash_node_share_pct = 1.0` style row: counterparty share is
        // 0. `process_one_bond` routes to `finalize_node_only`, which is
        // now pure SQL — the HTLC was settled at slash time, so this
        // function just flips the state.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            10_000, // node_share == amount → counterparty_share = 0
            Utc::now().timestamp(),
            None,
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();

        finalize_node_only(&pool, &bond).await.unwrap();

        let after: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.0, BondState::Slashed.to_string());
    }

    #[tokio::test]
    async fn finalize_node_only_cas_miss_leaves_row_untouched() {
        // If the row moved off `PendingPayout` between the scheduler's
        // snapshot and this CAS (e.g. a concurrent operator transition),
        // the `WHERE state = 'pending-payout'` predicate must miss and the
        // function must leave the row exactly as it found it — no
        // clobbering a state that already advanced under us.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            10_000, // node_share == amount → counterparty_share = 0
            Utc::now().timestamp(),
            None,
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();
        sqlx::query("UPDATE bonds SET state = ? WHERE id = ?")
            .bind(BondState::Forfeited.to_string())
            .bind(bond.id)
            .execute(&pool)
            .await
            .unwrap();

        finalize_node_only(&pool, &bond).await.unwrap();

        let after: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            after.0,
            BondState::Forfeited.to_string(),
            "CAS miss must not clobber the concurrently-moved state"
        );
    }

    // ── apply_payout_invoice / resurrection ───────────────────────────

    const CLAIM_WINDOW_SECONDS: i64 = 15 * 86_400;

    #[tokio::test]
    async fn apply_payout_invoice_persists_on_pending_payout_null_invoice() {
        // First-time submission: PendingPayout with no prior invoice.
        // CAS lands, invoice is persisted, invoice_request_attempts
        // reset to 0.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let mut bond = pending_payout_bond(order_id, taker_pk(), 10_000, 5_000, now, None, None);
        bond.invoice_request_attempts = 2;
        let bond = create_bond(&pool, bond).await.unwrap();

        let outcome = apply_payout_invoice(&pool, &bond, "lnbc1pNEW", now, CLAIM_WINDOW_SECONDS)
            .await
            .unwrap();
        assert_eq!(outcome, InvoiceApplyOutcome::Persisted);

        let after: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.state, BondState::PendingPayout.to_string());
        assert_eq!(after.payout_invoice.as_deref(), Some("lnbc1pNEW"));
        assert_eq!(after.invoice_request_attempts, 0);
    }

    #[tokio::test]
    async fn apply_payout_invoice_rejects_pending_payout_when_invoice_already_set() {
        // PendingPayout with `payout_invoice` already populated: the
        // CAS `AND payout_invoice IS NULL` guard fires and the helper
        // returns `Rejected`. No clobbering of the existing bolt11.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            now,
            Some("lnbc1pOLD"),
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();

        let outcome = apply_payout_invoice(&pool, &bond, "lnbc1pNEW", now, CLAIM_WINDOW_SECONDS)
            .await
            .unwrap();
        assert_eq!(outcome, InvoiceApplyOutcome::Rejected);

        let after: (String, Option<String>) =
            sqlx::query_as("SELECT state, payout_invoice FROM bonds WHERE id = ?")
                .bind(bond.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(after.0, BondState::PendingPayout.to_string());
        assert_eq!(after.1.as_deref(), Some("lnbc1pOLD"));
    }

    #[tokio::test]
    async fn apply_payout_invoice_resurrects_failed_within_window() {
        // Failed bond, slash anchor 1 day ago, fresh invoice: the
        // resurrection CAS flips state back to PendingPayout,
        // overwrites the stale bolt11, and resets *both* attempt
        // counters so the user gets a full retry budget against the
        // new invoice.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let slashed_at = now - 86_400; // 1 day ago
        let mut bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            slashed_at,
            Some("lnbc1pBAD"),
            None,
        );
        bond.state = BondState::Failed.to_string();
        bond.payout_attempts = 5;
        bond.invoice_request_attempts = 3;
        let bond = create_bond(&pool, bond).await.unwrap();

        let outcome = apply_payout_invoice(&pool, &bond, "lnbc1pFRESH", now, CLAIM_WINDOW_SECONDS)
            .await
            .unwrap();
        assert_eq!(outcome, InvoiceApplyOutcome::Resurrected);

        let after: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.state, BondState::PendingPayout.to_string());
        assert_eq!(after.payout_invoice.as_deref(), Some("lnbc1pFRESH"));
        assert_eq!(after.payout_attempts, 0);
        assert_eq!(after.invoice_request_attempts, 0);
        // Slash anchor is *not* extended — the claim window remains
        // bounded by the original slash time.
        assert_eq!(after.slashed_at, Some(slashed_at));
    }

    #[tokio::test]
    async fn apply_payout_invoice_rejects_failed_past_claim_window() {
        // 1 second past the window: rejected. Row stays Failed with
        // the original counters intact (no clobber of operator
        // diagnostics).
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let slashed_at = now - CLAIM_WINDOW_SECONDS - 1;
        let mut bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            slashed_at,
            Some("lnbc1pBAD"),
            None,
        );
        bond.state = BondState::Failed.to_string();
        bond.payout_attempts = 5;
        let bond = create_bond(&pool, bond).await.unwrap();

        let outcome = apply_payout_invoice(&pool, &bond, "lnbc1pFRESH", now, CLAIM_WINDOW_SECONDS)
            .await
            .unwrap();
        assert_eq!(outcome, InvoiceApplyOutcome::Rejected);

        let after: (String, Option<String>, i64) =
            sqlx::query_as("SELECT state, payout_invoice, payout_attempts FROM bonds WHERE id = ?")
                .bind(bond.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(after.0, BondState::Failed.to_string());
        assert_eq!(after.1.as_deref(), Some("lnbc1pBAD"));
        assert_eq!(after.2, 5);
    }

    #[tokio::test]
    async fn apply_payout_invoice_rejects_failed_at_exact_window_boundary() {
        // Exactly at the window edge (`now - slashed_at ==
        // claim_window_seconds`): rejected. The check is `>=`, not
        // `>`, so the boundary belongs to operator territory.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let slashed_at = now - CLAIM_WINDOW_SECONDS;
        let mut bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            slashed_at,
            Some("lnbc1pBAD"),
            None,
        );
        bond.state = BondState::Failed.to_string();
        let bond = create_bond(&pool, bond).await.unwrap();

        let outcome = apply_payout_invoice(&pool, &bond, "lnbc1pFRESH", now, CLAIM_WINDOW_SECONDS)
            .await
            .unwrap();
        assert_eq!(outcome, InvoiceApplyOutcome::Rejected);
    }

    #[tokio::test]
    async fn apply_payout_invoice_rejects_failed_without_slashed_at() {
        // Defensive guard against an invariant violation: a `Failed`
        // row with NULL `slashed_at` has no claim-window anchor and
        // must not be treated as infinitely recoverable. Reject and
        // leave for operator inspection.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let mut bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            now,
            Some("lnbc1pBAD"),
            None,
        );
        bond.state = BondState::Failed.to_string();
        bond.slashed_at = None;
        let bond = create_bond(&pool, bond).await.unwrap();

        let outcome = apply_payout_invoice(&pool, &bond, "lnbc1pFRESH", now, CLAIM_WINDOW_SECONDS)
            .await
            .unwrap();
        assert_eq!(outcome, InvoiceApplyOutcome::Rejected);
    }

    #[tokio::test]
    async fn apply_payout_invoice_concurrent_resurrections_only_one_wins() {
        // Models two concurrent resurrection attempts on a Failed
        // bond. Both callers hold the same stale snapshot (state =
        // Failed). The first CAS wins; the second sees `state =
        // 'pending-payout'` at execution time, predicate misses,
        // `rows_affected = 0` → `Rejected`. The winner's invoice is
        // the one that persists.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let mut bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            now,
            Some("lnbc1pBAD"),
            None,
        );
        bond.state = BondState::Failed.to_string();
        bond.payout_attempts = 5;
        let bond = create_bond(&pool, bond).await.unwrap();

        let outcome_a =
            apply_payout_invoice(&pool, &bond, "lnbc1pFRESH_A", now, CLAIM_WINDOW_SECONDS)
                .await
                .unwrap();
        assert_eq!(outcome_a, InvoiceApplyOutcome::Resurrected);

        // Second call operates on the *same* stale `Bond` snapshot
        // (state still reads Failed in this Rust struct).
        let outcome_b =
            apply_payout_invoice(&pool, &bond, "lnbc1pFRESH_B", now, CLAIM_WINDOW_SECONDS)
                .await
                .unwrap();
        assert_eq!(outcome_b, InvoiceApplyOutcome::Rejected);

        let after: (String, Option<String>) =
            sqlx::query_as("SELECT state, payout_invoice FROM bonds WHERE id = ?")
                .bind(bond.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(after.0, BondState::PendingPayout.to_string());
        assert_eq!(after.1.as_deref(), Some("lnbc1pFRESH_A"));
    }

    #[tokio::test]
    async fn apply_payout_invoice_resurrects_after_re_failure() {
        // End-to-end cycle: Failed → resurrect with B → drive back to
        // Failed via on_send_payment_failure → resurrect with C. Each
        // resurrection independently resets the retry budget; the
        // user can absorb multiple bad invoices so long as they are
        // still inside the claim window.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let mut bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            now,
            Some("lnbc1pA"),
            None,
        );
        bond.state = BondState::Failed.to_string();
        bond.payout_attempts = 5;
        let bond = create_bond(&pool, bond).await.unwrap();

        // First resurrection.
        let outcome = apply_payout_invoice(&pool, &bond, "lnbc1pB", now, CLAIM_WINDOW_SECONDS)
            .await
            .unwrap();
        assert_eq!(outcome, InvoiceApplyOutcome::Resurrected);

        let bond_after_b: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(bond_after_b.state, BondState::PendingPayout.to_string());
        assert_eq!(bond_after_b.payout_attempts, 0);

        // Drive back to Failed via three consecutive send_payment
        // failures with retry budget = 3. Each call re-reads the row
        // so the counter math is exercised against fresh state.
        // `claim_window_seconds = 0` forces the out-of-window branch so
        // exhaustion terminates in `Failed` (Phase 4.5: an in-window
        // exhaustion would re-arm instead) — here we want a `Failed` row
        // to feed the second resurrection.
        let mut current = bond_after_b;
        for _ in 0..3 {
            on_send_payment_failure(
                &pool,
                &current,
                3,
                0,
                PaymentFailureKind::Terminal,
                "transient",
            )
            .await
            .unwrap();
            current = sqlx::query_as::<_, Bond>("SELECT * FROM bonds WHERE id = ?")
                .bind(bond.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        }
        assert_eq!(current.state, BondState::Failed.to_string());

        // Second resurrection with a different invoice.
        let outcome = apply_payout_invoice(&pool, &current, "lnbc1pC", now, CLAIM_WINDOW_SECONDS)
            .await
            .unwrap();
        assert_eq!(outcome, InvoiceApplyOutcome::Resurrected);

        let final_bond: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(final_bond.state, BondState::PendingPayout.to_string());
        assert_eq!(final_bond.payout_invoice.as_deref(), Some("lnbc1pC"));
        assert_eq!(final_bond.payout_attempts, 0);
    }

    #[tokio::test]
    async fn apply_payout_invoice_rejects_other_states() {
        // Defensive guard for the unexpected-input case: the finder
        // already filters to {PendingPayout, Failed}, but if a caller
        // hands the helper a row in any other state we must refuse
        // to mutate it.
        let pool = setup_pool().await;
        let now = Utc::now().timestamp();

        for state in [
            BondState::Slashed,
            BondState::Released,
            BondState::Forfeited,
            BondState::Locked,
            BondState::Requested,
        ] {
            let order_id = Uuid::new_v4();
            insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
            let mut bond = pending_payout_bond(
                order_id,
                taker_pk(),
                10_000,
                5_000,
                now,
                Some("lnbc1p"),
                None,
            );
            bond.state = state.to_string();
            let bond = create_bond(&pool, bond).await.unwrap();

            let outcome =
                apply_payout_invoice(&pool, &bond, "lnbc1pFRESH", now, CLAIM_WINDOW_SECONDS)
                    .await
                    .unwrap();
            assert_eq!(outcome, InvoiceApplyOutcome::Rejected, "state {state}");

            let after: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
                .bind(bond.id)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(after.0, state.to_string());
        }
    }

    #[tokio::test]
    async fn apply_payout_invoice_rejects_unparseable_bond_state() {
        // Defensive guard at the very top of the helper: a row whose
        // `state` column doesn't parse via `BondState::from_str` (should
        // never happen — every writer uses the enum's `Display`) must be
        // rejected before any SQL runs, not panic or fall into one of the
        // named-state branches.
        let pool = setup_pool().await;
        let now = Utc::now().timestamp();
        let mut bond =
            pending_payout_bond(Uuid::new_v4(), taker_pk(), 10_000, 5_000, now, None, None);
        bond.state = "quantum-superposition".to_string();

        let outcome = apply_payout_invoice(&pool, &bond, "lnbc1pFRESH", now, CLAIM_WINDOW_SECONDS)
            .await
            .unwrap();
        assert_eq!(outcome, InvoiceApplyOutcome::Rejected);
    }

    #[tokio::test]
    async fn apply_payout_invoice_resurrection_clears_payout_payment_hash() {
        // Failed → PendingPayout resurrection must NULL out the
        // `payout_payment_hash` column so the reconciliation branch in
        // `pay_counterparty` doesn't compare a fresh invoice against the
        // hash of a prior (failed) attempt's send. The defensive
        // invoice/hash-mismatch check in `pay_counterparty` would catch
        // it even if the hash leaked through, but the invariant we want
        // to hold across the codebase is "a non-NULL
        // `payout_payment_hash` always refers to the *current*
        // `payout_invoice`".
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let mut bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            now,
            Some("lnbc1pOLD"),
            None,
        );
        bond.state = BondState::Failed.to_string();
        bond.payout_attempts = 5;
        bond.payout_payment_hash = Some("a".repeat(64));
        let bond = create_bond(&pool, bond).await.unwrap();

        let outcome = apply_payout_invoice(&pool, &bond, "lnbc1pFRESH", now, CLAIM_WINDOW_SECONDS)
            .await
            .unwrap();
        assert_eq!(outcome, InvoiceApplyOutcome::Resurrected);

        let after: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.state, BondState::PendingPayout.to_string());
        assert_eq!(after.payout_invoice.as_deref(), Some("lnbc1pFRESH"));
        assert!(
            after.payout_payment_hash.is_none(),
            "resurrection must clear stale payout_payment_hash, got {:?}",
            after.payout_payment_hash
        );
    }

    #[tokio::test]
    async fn apply_payout_invoice_persists_leaves_payout_payment_hash_untouched() {
        // First-time invoice submission on a PendingPayout row with no
        // hash yet: the helper only writes `payout_invoice` and the
        // attempt counter — the hash column stays NULL and is filled
        // later by `pay_counterparty`'s pre-send CAS.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let bond = pending_payout_bond(order_id, taker_pk(), 10_000, 5_000, now, None, None);
        let bond = create_bond(&pool, bond).await.unwrap();

        let outcome = apply_payout_invoice(&pool, &bond, "lnbc1pFRESH", now, CLAIM_WINDOW_SECONDS)
            .await
            .unwrap();
        assert_eq!(outcome, InvoiceApplyOutcome::Persisted);

        let after: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(after.payout_payment_hash.is_none());
    }

    #[tokio::test]
    async fn slash_after_success_transitions_pending_to_slashed() {
        // Happy path for the post-`send_payment` CAS helper.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            Some("lnbc1pPAID"),
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();

        slash_after_success(&pool, &bond, 5_000).await.unwrap();

        let after: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.0, BondState::Slashed.to_string());
    }

    #[tokio::test]
    async fn slash_after_success_is_idempotent_when_already_slashed() {
        // If the row has already advanced past PendingPayout — e.g., a
        // concurrent reconciliation tick beat us to the CAS — the
        // helper must NOT return Err and must NOT mutate state. The
        // row's terminal state stays as it was.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let mut bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            Some("lnbc1pPAID"),
            None,
        );
        bond.state = BondState::Slashed.to_string();
        let bond = create_bond(&pool, bond).await.unwrap();

        // Caller still holds a snapshot showing PendingPayout in the
        // Rust struct; the CAS misses in SQL and the helper logs +
        // returns Ok.
        let mut snapshot = bond.clone();
        snapshot.state = BondState::PendingPayout.to_string();
        slash_after_success(&pool, &snapshot, 5_000).await.unwrap();

        let after: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.0, BondState::Slashed.to_string());
    }

    /// Recipient pubkeys (hex) of queued messages matching `order_id` +
    /// `action`. Lets a test assert both the count and the destination
    /// of Phase 3.5 acks against the global `MESSAGE_QUEUES`.
    async fn ack_recipients(order_id: Uuid, action: Action) -> Vec<String> {
        use crate::config::MESSAGE_QUEUES;
        MESSAGE_QUEUES
            .queue_order_msg
            .read()
            .await
            .iter()
            .filter(|(m, _)| {
                let k = m.get_inner_message_kind();
                k.id == Some(order_id) && k.action == action
            })
            .map(|(_, pk)| pk.to_string())
            .collect()
    }

    #[tokio::test]
    async fn notify_invoice_received_acks_submitter() {
        // Phase 3.5: when the winner's payout bolt11 is accepted, an
        // `Action::BondInvoiceAccepted` is enqueued back to the
        // submitter so their client stops prompting for an invoice.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let bond = pending_payout_bond(order_id, taker_pk(), 10_000, 5_000, now, None, None);
        let bond = create_bond(&pool, bond).await.unwrap();

        let recipient = PublicKey::from_str(maker_pk()).unwrap();
        let before = ack_recipients(order_id, Action::BondInvoiceAccepted)
            .await
            .len();
        notify_invoice_received(&pool, &bond, recipient, 5_000).await;
        let after = ack_recipients(order_id, Action::BondInvoiceAccepted).await;

        assert_eq!(after.len() - before, 1);
        assert!(after.contains(&maker_pk().to_string()));
    }

    #[tokio::test]
    async fn notify_payout_completed_acks_counterparty() {
        // Phase 3.5: after the payout settles, the non-slashed
        // counterparty (here the seller/maker, since the bond is on the
        // buyer/taker of a sell order) receives BondPayoutCompleted.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let bond = pending_payout_bond(order_id, taker_pk(), 10_000, 5_000, now, None, None);
        let bond = create_bond(&pool, bond).await.unwrap();

        let before = ack_recipients(order_id, Action::BondPayoutCompleted)
            .await
            .len();
        notify_payout_completed(&pool, &bond, 5_000).await;
        let after = ack_recipients(order_id, Action::BondPayoutCompleted).await;

        assert_eq!(after.len() - before, 1);
        assert!(after.contains(&maker_pk().to_string()));
    }

    #[tokio::test]
    async fn slash_after_success_notifies_winner() {
        // The success CAS that flips PendingPayout -> Slashed also
        // enqueues exactly one BondPayoutCompleted to the counterparty.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            now,
            Some("lnbc1pPAID"),
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();

        let before = ack_recipients(order_id, Action::BondPayoutCompleted)
            .await
            .len();
        slash_after_success(&pool, &bond, 5_000).await.unwrap();
        let after = ack_recipients(order_id, Action::BondPayoutCompleted).await;

        let state: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state.0, BondState::Slashed.to_string());
        assert_eq!(after.len() - before, 1);
        assert!(after.contains(&maker_pk().to_string()));
    }

    #[tokio::test]
    async fn finalize_node_only_does_not_notify_winner() {
        // slash_node_share_pct = 1.0: the whole bond is the node share,
        // there is no counterparty leg, and the winner was never asked
        // for an invoice — so no BondPayoutCompleted must be sent.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let now = Utc::now().timestamp();
        // node_share == amount → counterparty share is 0.
        let bond = pending_payout_bond(order_id, taker_pk(), 10_000, 10_000, now, None, None);
        let bond = create_bond(&pool, bond).await.unwrap();

        let before = ack_recipients(order_id, Action::BondPayoutCompleted)
            .await
            .len();
        finalize_node_only(&pool, &bond).await.unwrap();
        let after = ack_recipients(order_id, Action::BondPayoutCompleted).await;

        let state: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state.0, BondState::Slashed.to_string());
        assert_eq!(after.len(), before); // no new notification
    }

    // ── LND-dependent paths, driven against a lazily-connected client ──

    /// Initialize the process-wide settings (first-set-wins OnceCell;
    /// every init in the binary uses the same defaults).
    fn init_test_settings() {
        use crate::config::MOSTRO_CONFIG;
        let _ = crate::config::MOSTRO_CONFIG.set(crate::config::settings::Settings {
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
        let _ = &MOSTRO_CONFIG;
    }

    /// Build a real `LndConnector` against a dead endpoint.
    /// `fedimint_tonic_lnd::connect` is lazy (no TCP at build time), so
    /// this always succeeds; every RPC then fails in ~1ms with a
    /// transport error — exactly the "LND unreachable" shape the retry
    /// and reconciliation branches are written for.
    async fn dead_lnd() -> LndConnector {
        let dir = std::env::temp_dir().join(format!("mostro-test-lnd-{}", Uuid::new_v4()));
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

    /// Freshly-signed bolt11 for `amount_sats`, valid for one hour.
    /// Signed with a throwaway key — decoding and amount/expiry
    /// validation don't care whose key it is.
    fn signed_test_invoice(amount_sats: u64) -> String {
        use bitcoin::hashes::{sha256, Hash};
        use bitcoin::secp256k1::{Secp256k1, SecretKey};
        use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};

        let secp = Secp256k1::new();
        let sk = SecretKey::from_slice(&[42u8; 32]).unwrap();
        let payment_hash = sha256::Hash::hash(&Uuid::new_v4().into_bytes());
        InvoiceBuilder::new(Currency::Bitcoin)
            .description("mostro payout test".into())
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

    #[test]
    fn counterparty_share_missing_node_share_is_invariant_violation() {
        let mut bond = pending_payout_bond(Uuid::new_v4(), taker_pk(), 10_000, 0, 0, None, None);
        bond.node_share_sats = None;
        assert!(counterparty_share_sats(&bond).is_err());
    }

    #[test]
    fn counterparty_share_out_of_range_node_share_is_rejected() {
        let bond = pending_payout_bond(Uuid::new_v4(), taker_pk(), 10_000, -1, 0, None, None);
        assert!(counterparty_share_sats(&bond).is_err());
        let bond = pending_payout_bond(Uuid::new_v4(), taker_pk(), 10_000, 10_001, 0, None, None);
        assert!(counterparty_share_sats(&bond).is_err());
    }

    #[tokio::test]
    async fn child_blocked_when_parent_bond_row_missing() {
        // Defensive arm: a child row whose parent bond id resolves to
        // nothing must be skipped (treated as blocked), never driven.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let mut child = pending_payout_bond(order_id, maker_pk(), 400, 0, 0, None, None);
        child.parent_bond_id = Some(Uuid::new_v4()); // dangling
        child.child_order_id = Some(order_id);
        let child = create_bond(&pool, child).await.unwrap();

        assert!(child_payout_blocked_by_locked_parent(&pool, &child)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn run_cycle_no_pending_bonds_is_a_cheap_noop() {
        init_test_settings();
        let pool = setup_pool().await;
        let mut ln = dead_lnd().await;
        run_bond_payout_cycle(
            &pool,
            &mut ln,
            &crate::app::health::lnd_sync::LndSyncState::new(),
        )
        .await;
    }

    #[tokio::test]
    async fn run_cycle_survives_enumeration_failure() {
        init_test_settings();
        let pool = setup_pool().await;
        sqlx::query("DROP TABLE bonds")
            .execute(&pool)
            .await
            .unwrap();
        let mut ln = dead_lnd().await;
        // Must log-and-return, not panic or propagate.
        run_bond_payout_cycle(
            &pool,
            &mut ln,
            &crate::app::health::lnd_sync::LndSyncState::new(),
        )
        .await;
    }

    #[tokio::test]
    async fn run_cycle_processes_rows_and_warns_on_bad_ones() {
        // One row missing `slashed_at` (invariant violation → per-bond
        // warn) and one node-only row (finalized to Slashed). The cycle
        // must finish and leave each row in the right state.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;

        let mut broken = pending_payout_bond(order_id, taker_pk(), 10_000, 5_000, 0, None, None);
        broken.slashed_at = None;
        let broken = create_bond(&pool, broken).await.unwrap();

        let order2 = Uuid::new_v4();
        insert_order(&pool, order2, maker_pk(), taker_pk()).await;
        let node_only = pending_payout_bond(
            order2,
            taker_pk(),
            10_000,
            10_000,
            Utc::now().timestamp(),
            None,
            None,
        );
        let node_only = create_bond(&pool, node_only).await.unwrap();

        let mut ln = dead_lnd().await;
        run_bond_payout_cycle(
            &pool,
            &mut ln,
            &crate::app::health::lnd_sync::LndSyncState::new(),
        )
        .await;

        let broken_after: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(broken.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(broken_after.0, BondState::PendingPayout.to_string());
        let node_after: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(node_only.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(node_after.0, BondState::Slashed.to_string());
    }

    #[tokio::test]
    async fn process_one_bond_skips_blocked_child_row() {
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;

        let mut parent =
            Bond::new_requested(order_id, maker_pk().to_string(), BondRole::Maker, 1_000);
        parent.state = BondState::Locked.to_string();
        let parent = create_bond(&pool, parent).await.unwrap();

        let mut child = pending_payout_bond(order_id, maker_pk(), 400, 0, 0, None, None);
        child.parent_bond_id = Some(parent.id);
        child.child_order_id = Some(order_id);
        let child = create_bond(&pool, child).await.unwrap();

        let mut ln = dead_lnd().await;
        process_one_bond(
            &pool,
            &mut ln,
            &child,
            &crate::app::health::lnd_sync::LndSyncState::new(),
        )
        .await
        .unwrap();

        let after: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(child.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.0, BondState::PendingPayout.to_string());
    }

    #[tokio::test]
    async fn process_one_bond_forfeits_after_claim_window() {
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let slashed_at = Utc::now().timestamp() - (CLAIM_WINDOW_SECONDS + 86_400);
        let bond = pending_payout_bond(order_id, taker_pk(), 10_000, 5_000, slashed_at, None, None);
        let bond = create_bond(&pool, bond).await.unwrap();

        let mut ln = dead_lnd().await;
        process_one_bond(
            &pool,
            &mut ln,
            &bond,
            &crate::app::health::lnd_sync::LndSyncState::new(),
        )
        .await
        .unwrap();

        let after: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.0, BondState::Forfeited.to_string());
    }

    #[tokio::test]
    async fn process_one_bond_requests_invoice_when_none_submitted() {
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            None,
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();

        let before = count_add_bond_invoice_msgs(order_id).await;
        let mut ln = dead_lnd().await;
        process_one_bond(
            &pool,
            &mut ln,
            &bond,
            &crate::app::health::lnd_sync::LndSyncState::new(),
        )
        .await
        .unwrap();
        let after = count_add_bond_invoice_msgs(order_id).await;
        assert_eq!(after - before, 1);
    }

    #[tokio::test]
    async fn process_one_bond_pays_counterparty_when_invoice_present() {
        // The other arm of `process_one_bond`'s `match bond.payout_invoice`:
        // when an invoice is already on the row, it must route to
        // `pay_counterparty` (not `request_payout_invoice`). Against
        // `dead_lnd`, the send fails immediately (indeterminate), so the
        // observable signature is `payout_attempts` bumped to 1 while the
        // row stays `PendingPayout`.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let invoice = signed_test_invoice(5_000);
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            Some(&invoice),
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();

        let mut ln = dead_lnd().await;
        process_one_bond(
            &pool,
            &mut ln,
            &bond,
            &crate::app::health::lnd_sync::LndSyncState::new(),
        )
        .await
        .unwrap();

        let after: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.payout_attempts, 1);
        assert_eq!(after.state, BondState::PendingPayout.to_string());
    }

    #[tokio::test]
    async fn request_invoice_skips_when_order_row_missing() {
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            None,
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM orders WHERE id = ?")
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();

        request_payout_invoice(&pool, &bond, 300).await.unwrap();
        // No cadence bump: the helper bailed before the CAS.
        let row: (i64,) = sqlx::query_as("SELECT invoice_request_attempts FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.0, 0);
    }

    #[tokio::test]
    async fn request_invoice_errors_on_unparseable_slash_reason() {
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let mut bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            None,
            None,
        );
        bond.slashed_reason = Some("cosmic-rays".to_string());
        let bond = create_bond(&pool, bond).await.unwrap();

        assert!(request_payout_invoice(&pool, &bond, 300).await.is_err());
    }

    #[tokio::test]
    async fn request_invoice_skips_when_recipient_unresolvable() {
        // Order has no buyer pubkey → recipient resolution yields None →
        // skip-and-retry-next-tick, not an error.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO orders (
                id, kind, event_id, status, premium, payment_method,
                amount, fiat_code, fiat_amount, created_at, expires_at,
                seller_pubkey
            ) VALUES (?, 'sell', ?, 'dispute', 0, 'cash', 100000, 'USD', 10, 0, 0, ?)"#,
        )
        .bind(order_id)
        .bind(order_id.simple().to_string())
        .bind(maker_pk())
        .execute(&pool)
        .await
        .unwrap();
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            None,
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();

        let before = count_add_bond_invoice_msgs(order_id).await;
        request_payout_invoice(&pool, &bond, 300).await.unwrap();
        assert_eq!(count_add_bond_invoice_msgs(order_id).await, before);
    }

    #[tokio::test]
    async fn request_invoice_errors_when_slashed_at_missing() {
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let mut bond = pending_payout_bond(order_id, taker_pk(), 10_000, 5_000, 0, None, None);
        bond.slashed_at = None;
        let bond = create_bond(&pool, bond).await.unwrap();

        assert!(request_payout_invoice(&pool, &bond, 300).await.is_err());
    }

    #[tokio::test]
    async fn pay_counterparty_undecodable_invoice_is_terminal_failure() {
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            Some("not-an-invoice"),
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();

        let mut ln = dead_lnd().await;
        pay_counterparty(
            &pool,
            &mut ln,
            &bond,
            "not-an-invoice",
            5,
            CLAIM_WINDOW_SECONDS,
            &crate::app::health::lnd_sync::LndSyncState::new(),
        )
        .await
        .unwrap();

        let after: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.payout_attempts, 1, "terminal failure bumps attempts");
        assert_eq!(after.state, BondState::PendingPayout.to_string());
    }

    /// Codex review on #1065: a bond send that fails because our node went
    /// unhealthy during it does not consume the winner's retry budget.
    #[tokio::test]
    async fn pay_counterparty_failure_during_a_deferral_is_not_a_retry() {
        use crate::app::health::lnd_sync::LndObservation;
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let invoice = signed_test_invoice(5_000);
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            Some(&invoice),
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();
        // Payments are not deferred when the send starts, but a deferring
        // spell ends after it: the node went bad during the send.
        let state = LndSyncState::new();
        let later = Utc::now().timestamp() + 1_000;
        let observation = |synced| LndObservation {
            synced_to_chain: synced,
            block_height: 1,
            best_header_timestamp: later,
            network: None,
            peers: 0,
            channels_active: 0,
            channels_inactive: 0,
            channels_pending: 0,
        };
        state.observe(observation(false), later - 120);
        state.observe(observation(false), later - 30);
        state.observe(observation(true), later);

        // The dead endpoint fails the send.
        let mut ln = dead_lnd().await;
        pay_counterparty(
            &pool,
            &mut ln,
            &bond,
            &invoice,
            5,
            CLAIM_WINDOW_SECONDS,
            &state,
        )
        .await
        .unwrap();

        let after: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.payout_attempts, 0, "not the winner's retry");
        assert_eq!(after.payout_invoice.as_deref(), Some(invoice.as_str()));
        assert_eq!(after.state, BondState::PendingPayout.to_string());
    }

    /// Codex review on #1065: the slot claim can take seconds and fails
    /// open; if LND stopped being able to pay meanwhile, nothing is
    /// persisted or sent and no retry is consumed.
    #[tokio::test]
    async fn pay_counterparty_defers_when_lnd_went_bad_during_the_slot_claim() {
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let invoice = signed_test_invoice(5_000);
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            Some(&invoice),
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();
        let stuck = crate::app::health::lnd_sync::LndSyncState::new();
        stuck.observe_unreachable_at_startup(Utc::now().timestamp());

        // The dead endpoint makes the slot count fail, which fails open.
        let mut ln = dead_lnd().await;
        pay_counterparty(
            &pool,
            &mut ln,
            &bond,
            &invoice,
            5,
            CLAIM_WINDOW_SECONDS,
            &stuck,
        )
        .await
        .unwrap();

        let after: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.payout_payment_hash, None, "nothing persisted");
        assert_eq!(
            after.payout_attempts, bond.payout_attempts,
            "no retry consumed"
        );
        assert_eq!(after.state, bond.state);
    }

    /// The send time persisted with the hash (`payout_sent_at`) is what a
    /// failure is judged against, so it survives a restart: a spell that
    /// ended before the send does not excuse the failure, one that ended
    /// after it does. A row from before the column existed is not excused.
    #[tokio::test]
    async fn a_bond_failure_is_judged_against_the_persisted_send_time() {
        use crate::app::health::lnd_sync::LndObservation;
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let invoice = signed_test_invoice(5_000);
        let now = Utc::now().timestamp();
        let hash = "ab".repeat(32);
        // A deferring spell that ended at `now - 100`.
        let state = LndSyncState::new();
        let observation = |synced| LndObservation {
            synced_to_chain: synced,
            block_height: 1,
            best_header_timestamp: now,
            network: None,
            peers: 0,
            channels_active: 0,
            channels_inactive: 0,
            channels_pending: 0,
        };
        state.observe(observation(false), now - 300);
        state.observe(observation(true), now - 100);

        // Sent after the spell ended: the failure is the invoice's.
        let mut sent_after = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            now - 1_000,
            Some(&invoice),
            None,
        );
        sent_after.payout_payment_hash = Some(hash.clone());
        sent_after.payout_sent_at = Some(now - 50);
        let sent_after = create_bond(&pool, sent_after).await.unwrap();
        assert!(
            !defer_bond_failure_if_ours(
                &pool,
                &sent_after,
                &state,
                PaymentFailureKind::Terminal,
                &hash,
                sent_after.payout_sent_at,
            )
            .await
        );

        // Sent before the spell ended (e.g. before a restart): ours, and
        // the hash is cleared so the next tick sends the same invoice.
        let mut sent_before = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            now - 1_000,
            Some(&invoice),
            None,
        );
        sent_before.payout_payment_hash = Some(hash.clone());
        sent_before.payout_sent_at = Some(now - 200);
        let sent_before = create_bond(&pool, sent_before).await.unwrap();
        assert!(
            defer_bond_failure_if_ours(
                &pool,
                &sent_before,
                &state,
                PaymentFailureKind::Terminal,
                &hash,
                sent_before.payout_sent_at,
            )
            .await
        );
        let after: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(sent_before.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.payout_payment_hash, None);
        assert_eq!(after.payout_sent_at, None);
        assert_eq!(after.payout_attempts, 0);

        // No stamp (row older than the column): not attributed, the normal
        // retry handling applies.
        let mut legacy = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            now - 1_000,
            Some(&invoice),
            None,
        );
        legacy.payout_payment_hash = Some(hash.clone());
        let legacy = create_bond(&pool, legacy).await.unwrap();
        assert!(
            !defer_bond_failure_if_ours(
                &pool,
                &legacy,
                &state,
                PaymentFailureKind::Indeterminate,
                &hash,
                None,
            )
            .await
        );
    }

    #[tokio::test]
    async fn pay_counterparty_fresh_send_persists_hash_then_fails_indeterminate() {
        // The pre-send CAS must persist the routing-fee cap and the
        // invoice's payment hash BEFORE send_payment; the dead endpoint
        // then fails the send → indeterminate failure, attempts bumped,
        // invoice + hash retained for reconciliation.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let invoice = signed_test_invoice(5_000);
        let expected_hash =
            bytes_to_string(decode_invoice(&invoice).unwrap().payment_hash().as_ref());
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            Some(&invoice),
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();

        let before_send = Utc::now().timestamp();
        let mut ln = dead_lnd().await;
        pay_counterparty(
            &pool,
            &mut ln,
            &bond,
            &invoice,
            5,
            CLAIM_WINDOW_SECONDS,
            &crate::app::health::lnd_sync::LndSyncState::new(),
        )
        .await
        .unwrap();

        let after: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.payout_payment_hash.as_deref(), Some(&*expected_hash));
        assert!(
            after.payout_sent_at.is_some_and(|at| at >= before_send),
            "the send time is stamped with the hash: {:?}",
            after.payout_sent_at
        );
        assert_eq!(
            after.payout_routing_fee_sats,
            Some(routing_fee_cap_sats(5_000))
        );
        assert_eq!(after.payout_attempts, 1);
        assert_eq!(after.payout_invoice.as_deref(), Some(invoice.as_str()));
        assert_eq!(after.state, BondState::PendingPayout.to_string());
    }

    #[tokio::test]
    async fn pay_counterparty_reconcile_lookup_failure_falls_through_to_send() {
        // A persisted hash matching the invoice triggers the entry
        // reconciliation; with LND unreachable the lookup errors and the
        // code must fall through to a fresh send attempt (which also
        // fails → attempts bumped) instead of aborting.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let invoice = signed_test_invoice(5_000);
        let hash = bytes_to_string(decode_invoice(&invoice).unwrap().payment_hash().as_ref());
        let mut bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            Some(&invoice),
            None,
        );
        bond.payout_payment_hash = Some(hash.clone());
        let bond = create_bond(&pool, bond).await.unwrap();

        let mut ln = dead_lnd().await;
        pay_counterparty(
            &pool,
            &mut ln,
            &bond,
            &invoice,
            5,
            CLAIM_WINDOW_SECONDS,
            &crate::app::health::lnd_sync::LndSyncState::new(),
        )
        .await
        .unwrap();

        let after: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.payout_attempts, 1);
        assert_eq!(after.payout_payment_hash.as_deref(), Some(hash.as_str()));
    }

    #[tokio::test]
    async fn pay_counterparty_skips_send_when_row_left_pending_payout() {
        // Snapshot says PendingPayout but the DB row moved (Forfeited):
        // the hash-persist CAS misses and the send must be skipped.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let invoice = signed_test_invoice(5_000);
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            Some(&invoice),
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();
        sqlx::query("UPDATE bonds SET state = ? WHERE id = ?")
            .bind(BondState::Forfeited.to_string())
            .bind(bond.id)
            .execute(&pool)
            .await
            .unwrap();

        let mut ln = dead_lnd().await;
        pay_counterparty(
            &pool,
            &mut ln,
            &bond,
            &invoice,
            5,
            CLAIM_WINDOW_SECONDS,
            &crate::app::health::lnd_sync::LndSyncState::new(),
        )
        .await
        .unwrap();

        let after: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.state, BondState::Forfeited.to_string());
        assert_eq!(
            after.payout_attempts, 0,
            "no failure bump on a skipped send"
        );
        assert!(after.payout_payment_hash.is_none());
    }

    #[tokio::test]
    async fn slash_after_success_exhausts_cas_retries_on_db_failure() {
        // A RAISE trigger forces every CAS attempt to error; after
        // SLASH_CAS_MAX_ATTEMPTS the helper surfaces the DB error so the
        // next tick reconciles via the persisted payment hash.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            Some("lnbc1pPAID"),
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();
        sqlx::query(
            "CREATE TRIGGER fail_bonds_update BEFORE UPDATE ON bonds \
             BEGIN SELECT RAISE(ABORT, 'forced bonds failure'); END;",
        )
        .execute(&pool)
        .await
        .unwrap();

        let result = slash_after_success(&pool, &bond, 5_000).await;
        assert!(
            result.is_err(),
            "exhausted CAS retries must surface the error"
        );
    }

    #[tokio::test]
    async fn send_failure_re_arm_cas_miss_leaves_row_as_is() {
        // Terminal failure at the retry budget, inside the window, but
        // the row moved off PendingPayout concurrently: the re-arm CAS
        // misses and the row is left untouched.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let mut bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            Some("lnbc1pSTALE"),
            None,
        );
        bond.payout_attempts = 2;
        let bond = create_bond(&pool, bond).await.unwrap();
        // Row moves on under us.
        sqlx::query("UPDATE bonds SET state = ? WHERE id = ?")
            .bind(BondState::Slashed.to_string())
            .bind(bond.id)
            .execute(&pool)
            .await
            .unwrap();
        // Snapshot still claims PendingPayout with 2 prior attempts.
        let mut snapshot = bond.clone();
        snapshot.state = BondState::PendingPayout.to_string();

        on_send_payment_failure(
            &pool,
            &snapshot,
            3,
            CLAIM_WINDOW_SECONDS,
            PaymentFailureKind::Terminal,
            "unroutable",
        )
        .await
        .unwrap();

        let after: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after.state, BondState::Slashed.to_string());
        assert_eq!(after.payout_invoice.as_deref(), Some("lnbc1pSTALE"));
    }

    #[tokio::test]
    async fn enqueue_payout_ack_skips_unbuildable_small_order() {
        // An order with an unparseable kind cannot produce a SmallOrder:
        // the ack is skipped, never panicking.
        let order = Order {
            kind: "bogus".to_string(),
            ..Order::default()
        };
        let recipient = PublicKey::from_str(maker_pk()).unwrap();
        let before = ack_recipients(order.id, Action::BondInvoiceAccepted)
            .await
            .len();
        enqueue_payout_ack(&order, Action::BondInvoiceAccepted, recipient, 1_000).await;
        let after = ack_recipients(order.id, Action::BondInvoiceAccepted).await;
        assert_eq!(after.len(), before);
    }

    #[tokio::test]
    async fn notify_helpers_skip_when_order_row_missing() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        // Bond references an order that does not exist.
        let bond = pending_payout_bond(order_id, taker_pk(), 10_000, 5_000, 0, None, None);
        let recipient = PublicKey::from_str(maker_pk()).unwrap();
        notify_invoice_received(&pool, &bond, recipient, 5_000).await;
        notify_payout_completed(&pool, &bond, 5_000).await;
        assert_eq!(
            ack_recipients(order_id, Action::BondInvoiceAccepted)
                .await
                .len(),
            0
        );
        assert_eq!(
            ack_recipients(order_id, Action::BondPayoutCompleted)
                .await
                .len(),
            0
        );
    }

    #[tokio::test]
    async fn notify_helpers_skip_on_order_load_db_error() {
        // Distinct from the "order row missing" case (`Ok(None)`): here the
        // `Order::by_id` query itself errors (dropped table simulates a DB
        // blip). Both best-effort notifiers must log-and-return rather than
        // propagate or panic — a failed *notification* must never surface
        // as an error to callers that already committed the underlying
        // state transition.
        let pool = setup_pool().await;
        sqlx::query("DROP TABLE orders")
            .execute(&pool)
            .await
            .unwrap();
        let order_id = Uuid::new_v4();
        let bond = pending_payout_bond(order_id, taker_pk(), 10_000, 5_000, 0, None, None);
        let recipient = PublicKey::from_str(maker_pk()).unwrap();

        notify_invoice_received(&pool, &bond, recipient, 5_000).await;
        notify_payout_completed(&pool, &bond, 5_000).await;

        assert_eq!(
            ack_recipients(order_id, Action::BondInvoiceAccepted)
                .await
                .len(),
            0
        );
        assert_eq!(
            ack_recipients(order_id, Action::BondPayoutCompleted)
                .await
                .len(),
            0
        );
    }

    #[tokio::test]
    async fn notify_payout_completed_skips_bad_reason_and_bad_recipient() {
        let pool = setup_pool().await;

        // Unparseable slashed_reason.
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let mut bond = pending_payout_bond(order_id, taker_pk(), 10_000, 5_000, 0, None, None);
        bond.slashed_reason = Some("cosmic-rays".to_string());
        notify_payout_completed(&pool, &bond, 5_000).await;
        assert_eq!(
            ack_recipients(order_id, Action::BondPayoutCompleted)
                .await
                .len(),
            0
        );

        // Recipient unresolvable: bond pubkey matches neither side.
        let order_id2 = Uuid::new_v4();
        insert_order(&pool, order_id2, maker_pk(), taker_pk()).await;
        let bond2 = pending_payout_bond(order_id2, "unrelated", 10_000, 5_000, 0, None, None);
        notify_payout_completed(&pool, &bond2, 5_000).await;
        assert_eq!(
            ack_recipients(order_id2, Action::BondPayoutCompleted)
                .await
                .len(),
            0
        );

        // Recipient resolution errors: counterparty pubkey is not valid hex.
        let order_id3 = Uuid::new_v4();
        insert_order(&pool, order_id3, "not-a-valid-pubkey", taker_pk()).await;
        let bond3 = pending_payout_bond(order_id3, taker_pk(), 10_000, 5_000, 0, None, None);
        notify_payout_completed(&pool, &bond3, 5_000).await;
        assert_eq!(
            ack_recipients(order_id3, Action::BondPayoutCompleted)
                .await
                .len(),
            0
        );
    }

    // ── add_bond_invoice_action (inbound handler) ─────────────────────

    use crate::app::context::test_utils::{test_settings, TestContextBuilder};
    use mostro_core::message::MessageKind;
    use nostr_sdk::prelude::Timestamp;

    fn build_ctx(pool: &Pool<Sqlite>) -> crate::app::context::AppContext {
        TestContextBuilder::new()
            .with_pool(std::sync::Arc::new(pool.clone()))
            .with_settings(test_settings())
            .build()
    }

    fn add_invoice_msg(order_id: Option<Uuid>, invoice: Option<&str>) -> Message {
        Message::Order(MessageKind::new(
            order_id,
            None,
            None,
            Action::AddBondInvoice,
            invoice.map(|i| Payload::PaymentRequest(None, i.to_string(), None)),
        ))
    }

    fn unwrapped_from(sender: PublicKey, msg: &Message) -> UnwrappedMessage {
        UnwrappedMessage {
            message: msg.clone(),
            signature: None,
            sender,
            identity: Keys::generate().public_key(),
            created_at: Timestamp::now(),
        }
    }

    #[tokio::test]
    async fn add_bond_invoice_rejects_missing_order_id_and_invoice() {
        init_test_settings();
        let pool = setup_pool().await;
        let ctx = build_ctx(&pool);
        let keys = Keys::generate();
        let sender = PublicKey::from_str(maker_pk()).unwrap();

        // No order id → InvalidPayload.
        let msg = add_invoice_msg(None, Some("lnbc1p"));
        let event = unwrapped_from(sender, &msg);
        assert!(matches!(
            add_bond_invoice_action(&ctx, msg, &event, &keys).await,
            Err(MostroCantDo(CantDoReason::InvalidPayload))
        ));

        // No payment request → InvalidInvoice.
        let order_id = Uuid::new_v4();
        let msg = add_invoice_msg(Some(order_id), None);
        let event = unwrapped_from(sender, &msg);
        assert!(matches!(
            add_bond_invoice_action(&ctx, msg, &event, &keys).await,
            Err(MostroCantDo(CantDoReason::InvalidInvoice))
        ));
    }

    #[tokio::test]
    async fn add_bond_invoice_rejects_when_no_recoverable_bond() {
        init_test_settings();
        let pool = setup_pool().await;
        let ctx = build_ctx(&pool);
        let keys = Keys::generate();
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        // No bond rows at all on the order.
        let msg = add_invoice_msg(Some(order_id), Some("lnbc1p"));
        let event = unwrapped_from(PublicKey::from_str(maker_pk()).unwrap(), &msg);
        assert!(matches!(
            add_bond_invoice_action(&ctx, msg, &event, &keys).await,
            Err(MostroCantDo(CantDoReason::NotAllowedByStatus))
        ));
    }

    #[tokio::test]
    async fn add_bond_invoice_rejects_node_only_bond() {
        // Counterparty share is 0 (full retention): the sender must be
        // told there is nothing to invoice for.
        init_test_settings();
        let pool = setup_pool().await;
        let ctx = build_ctx(&pool);
        let keys = Keys::generate();
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            10_000,
            Utc::now().timestamp(),
            None,
            None,
        );
        create_bond(&pool, bond).await.unwrap();

        let msg = add_invoice_msg(Some(order_id), Some("lnbc1p"));
        let event = unwrapped_from(PublicKey::from_str(maker_pk()).unwrap(), &msg);
        assert!(matches!(
            add_bond_invoice_action(&ctx, msg, &event, &keys).await,
            Err(MostroCantDo(CantDoReason::NotAllowedByStatus))
        ));
    }

    #[tokio::test]
    async fn add_bond_invoice_rejects_undecodable_bolt11() {
        init_test_settings();
        let pool = setup_pool().await;
        let ctx = build_ctx(&pool);
        let keys = Keys::generate();
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            None,
            None,
        );
        create_bond(&pool, bond).await.unwrap();

        let msg = add_invoice_msg(Some(order_id), Some("garbage-bolt11"));
        let event = unwrapped_from(PublicKey::from_str(maker_pk()).unwrap(), &msg);
        assert!(matches!(
            add_bond_invoice_action(&ctx, msg, &event, &keys).await,
            Err(MostroCantDo(CantDoReason::InvalidInvoice))
        ));
    }

    #[tokio::test]
    async fn add_bond_invoice_happy_path_persists_and_acks() {
        // Full inbound flow: fresh signed bolt11 whose amount equals the
        // counterparty share, sent by the resolved recipient → invoice
        // persisted, BondInvoiceAccepted ack enqueued.
        init_test_settings();
        let pool = setup_pool().await;
        let ctx = build_ctx(&pool);
        let keys = Keys::generate();
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            None,
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();

        let invoice = signed_test_invoice(5_000);
        let msg = add_invoice_msg(Some(order_id), Some(&invoice));
        let event = unwrapped_from(PublicKey::from_str(maker_pk()).unwrap(), &msg);
        let before = ack_recipients(order_id, Action::BondInvoiceAccepted)
            .await
            .len();
        add_bond_invoice_action(&ctx, msg, &event, &keys)
            .await
            .expect("valid submission must be accepted");
        let after = ack_recipients(order_id, Action::BondInvoiceAccepted).await;
        assert_eq!(after.len() - before, 1);

        let row: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.payout_invoice.as_deref(), Some(invoice.as_str()));
        assert_eq!(row.state, BondState::PendingPayout.to_string());
    }

    #[tokio::test]
    async fn add_bond_invoice_accepts_share_below_min_payment_amount() {
        // Issue #1011: `min_payment_amount` is a floor on order sizes. The
        // counterparty share is computed by the node, so a share below that
        // floor must still be claimable with an invoice for exactly the share.
        init_test_settings();
        let min = Settings::get_mostro().min_payment_amount as i64;
        assert!(min > 1, "test needs a non-trivial min_payment_amount");
        let share = min / 2;
        let pool = setup_pool().await;
        let ctx = build_ctx(&pool);
        let keys = Keys::generate();
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            share * 2,
            share,
            Utc::now().timestamp(),
            None,
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();

        let invoice = signed_test_invoice(share as u64);
        let msg = add_invoice_msg(Some(order_id), Some(&invoice));
        let event = unwrapped_from(PublicKey::from_str(maker_pk()).unwrap(), &msg);
        add_bond_invoice_action(&ctx, msg, &event, &keys)
            .await
            .expect("a share below min_payment_amount must be claimable");

        let row: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.payout_invoice.as_deref(), Some(invoice.as_str()));
    }

    #[tokio::test]
    async fn add_bond_invoice_rejects_amount_other_than_share() {
        // Skipping the order minimum must not relax the exact-amount rule.
        init_test_settings();
        let pool = setup_pool().await;
        let ctx = build_ctx(&pool);
        let keys = Keys::generate();
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            100,
            50,
            Utc::now().timestamp(),
            None,
            None,
        );
        create_bond(&pool, bond).await.unwrap();

        let msg = add_invoice_msg(Some(order_id), Some(&signed_test_invoice(60)));
        let event = unwrapped_from(PublicKey::from_str(maker_pk()).unwrap(), &msg);
        assert!(matches!(
            add_bond_invoice_action(&ctx, msg, &event, &keys).await,
            Err(MostroCantDo(CantDoReason::InvalidInvoice))
        ));
    }

    #[tokio::test]
    async fn add_bond_invoice_resurrects_failed_bond_within_window() {
        // The `InvoiceApplyOutcome::Resurrected` arm: a `Failed` row, still
        // inside the claim window, receiving a fresh valid bolt11 from the
        // resolved recipient. Must be accepted (unlike the `PendingPayout`
        // happy path already covered) and the row must come back to
        // `PendingPayout` with both attempt counters reset.
        init_test_settings();
        let pool = setup_pool().await;
        let ctx = build_ctx(&pool);
        let keys = Keys::generate();
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let mut bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(), // recent slash → well within the window
            Some("lnbc1pOLDFAILED"),
            None,
        );
        bond.state = BondState::Failed.to_string();
        bond.payout_attempts = 5;
        bond.invoice_request_attempts = 2;
        let bond = create_bond(&pool, bond).await.unwrap();

        let invoice = signed_test_invoice(5_000);
        let msg = add_invoice_msg(Some(order_id), Some(&invoice));
        let event = unwrapped_from(PublicKey::from_str(maker_pk()).unwrap(), &msg);
        add_bond_invoice_action(&ctx, msg, &event, &keys)
            .await
            .expect("resurrection within the claim window must be accepted");

        let row: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.state, BondState::PendingPayout.to_string());
        assert_eq!(row.payout_invoice.as_deref(), Some(invoice.as_str()));
        assert_eq!(row.payout_attempts, 0);
        assert_eq!(row.invoice_request_attempts, 0);
    }

    #[tokio::test]
    async fn add_bond_invoice_rejects_when_invoice_already_persisted() {
        // `InvoiceApplyOutcome::Rejected` reached via the `PendingPayout`
        // CAS's `AND payout_invoice IS NULL` guard: a fresh, otherwise-valid
        // bolt11 submitted against a row that already has one on file must
        // be turned away with the same `NotAllowedByStatus` the caller
        // cannot distinguish from any other unroutable case — the existing
        // bolt11 is not clobbered.
        init_test_settings();
        let pool = setup_pool().await;
        let ctx = build_ctx(&pool);
        let keys = Keys::generate();
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            Some("lnbc1pALREADYSET"),
            None,
        );
        let bond = create_bond(&pool, bond).await.unwrap();

        let invoice = signed_test_invoice(5_000);
        let msg = add_invoice_msg(Some(order_id), Some(&invoice));
        let event = unwrapped_from(PublicKey::from_str(maker_pk()).unwrap(), &msg);
        assert!(matches!(
            add_bond_invoice_action(&ctx, msg, &event, &keys).await,
            Err(MostroCantDo(CantDoReason::NotAllowedByStatus))
        ));

        let row: (Option<String>,) =
            sqlx::query_as("SELECT payout_invoice FROM bonds WHERE id = ?")
                .bind(bond.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0.as_deref(), Some("lnbc1pALREADYSET"));
    }

    // ── find_recoverable_bond_for_recipient ───────────────────────────

    #[tokio::test]
    async fn find_recoverable_bond_returns_none_when_order_row_missing() {
        // At least one candidate bond row exists for `order_id`, but the
        // order itself is gone — the finder must bail with `Ok(None)`
        // rather than error, exactly like the "no candidate at all" case
        // looks from the caller's perspective.
        let pool = setup_pool().await;
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&pool)
            .await
            .unwrap();
        let order_id = Uuid::new_v4();
        // Deliberately no `insert_order` call.
        let bond = pending_payout_bond(
            order_id,
            taker_pk(),
            10_000,
            5_000,
            Utc::now().timestamp(),
            None,
            None,
        );
        create_bond(&pool, bond).await.unwrap();

        let result = find_recoverable_bond_for_recipient(&pool, order_id, maker_pk(), None)
            .await
            .unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn find_recoverable_bond_skips_bad_reason_and_recipient_mismatch() {
        // Three candidate rows on the same order: one with an unparseable
        // `slashed_reason` (skipped via `continue`), one whose `pubkey`
        // matches neither side of the order (recipient unresolvable, so it
        // is never pushed into `matches`), and one legitimate match. Only
        // the legitimate one may be returned.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await; // seller=maker, buyer=taker

        let mut bad_reason = pending_payout_bond(
            order_id,
            taker_pk(),
            1_000,
            500,
            Utc::now().timestamp(),
            None,
            None,
        );
        bad_reason.slashed_reason = Some("cosmic-rays".to_string());
        create_bond(&pool, bad_reason).await.unwrap();

        let unrelated = pending_payout_bond(
            order_id,
            "unrelated-pubkey",
            1_000,
            500,
            Utc::now().timestamp(),
            None,
            None,
        );
        create_bond(&pool, unrelated).await.unwrap();

        let good = pending_payout_bond(
            order_id,
            taker_pk(), // buyer → recipient is the seller, maker_pk()
            2_000,
            1_000,
            Utc::now().timestamp(),
            None,
            None,
        );
        let good = create_bond(&pool, good).await.unwrap();

        let result = find_recoverable_bond_for_recipient(&pool, order_id, maker_pk(), None)
            .await
            .unwrap();
        assert_eq!(result.map(|b| b.id), Some(good.id));
    }

    #[tokio::test]
    async fn find_recoverable_bond_disambiguates_multiple_debts_by_share() {
        // Phase 6: two debts on the same order resolving to the same
        // recipient (distinct counterparty shares). When the submitted
        // invoice's amount matches one of them, that row must win over the
        // "first / most-recently-slashed" fallback used for the
        // single-candidate case.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, maker_pk(), taker_pk()).await;

        let low = pending_payout_bond(
            order_id,
            taker_pk(),
            4_000,
            1_000, // counterparty share = 3_000
            Utc::now().timestamp(),
            None,
            None,
        );
        create_bond(&pool, low).await.unwrap();
        let high = pending_payout_bond(
            order_id,
            taker_pk(),
            9_000,
            2_000, // counterparty share = 7_000
            Utc::now().timestamp(),
            None,
            None,
        );
        let high = create_bond(&pool, high).await.unwrap();

        let exact = find_recoverable_bond_for_recipient(&pool, order_id, maker_pk(), Some(7_000))
            .await
            .unwrap();
        assert_eq!(
            exact.map(|b| b.id),
            Some(high.id),
            "exact share match must win the disambiguation"
        );

        // No candidate matches the submitted amount: falls back to the
        // first (most-recently-slashed) match rather than erroring.
        let fallback = find_recoverable_bond_for_recipient(&pool, order_id, maker_pk(), Some(42))
            .await
            .unwrap();
        assert!(
            fallback.is_some(),
            "an unmatched amount must still fall back to a candidate, not None"
        );
    }
}
