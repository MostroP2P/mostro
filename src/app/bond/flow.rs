//! Bond lifecycle wiring (Phase 1 + Phase 1.5).
//!
//! Phase 1 adds a single guarantee: when the feature is enabled and the
//! taker side is in scope (`apply_to ∈ {take, both}`), a taker is asked to
//! lock a Lightning hold invoice as a bond before the trade flow starts;
//! and on **every** exit — happy path, unilateral cancel, cooperative
//! cancel, admin action, scheduler timeout — the bond is **released**.
//!
//! Slashing is intentionally absent: it lands in Phase 2+. This means
//! operators can flip `enabled = true` in staging and exercise hold-invoice
//! custody end-to-end without any user funds at risk if Mostro mis-judges
//! the situation.
//!
//! Concurrent taker bonds (see `docs/ANTI_ABUSE_BOND.md`). Multiple
//! `Requested` taker bonds may coexist on a single order. Each take
//! creates a new bond row alongside any prior `Requested` rows; the
//! take handler does **not** mutate the order's taker fields
//! (`buyer_pubkey` / `seller_pubkey`, identities, per-take pricing,
//! buyer_invoice). That deferred context lives in the bond row's
//! `taker_*` columns until one bond wins the lock race —
//! [`on_bond_invoice_accepted`] promotes the winner's columns onto the
//! order, cancels every other still-`Requested` bond on the order,
//! and messages each loser `Action::Canceled`. A malicious taker who never
//! pays their bond does not block the order book: their HTLC expires
//! on its own LND-side TTL and the bond is released.
//!
//! Phase 1.5 protocol layer. Mostro now emits the bond bolt11 as a
//! dedicated [`Action::PayBondInvoice`] (not the generic
//! [`Action::PayInvoice`] reused in Phase 1) and parks the order at
//! [`Status::WaitingTakerBond`] while the bond is outstanding. The
//! wire-published NIP-33 status still maps to NIP-69 `pending`
//! (`nip33::create_status_tags`) so the order keeps advertising as
//! available — `WaitingTakerBond` is purely a daemon-internal
//! distinction between "matched, awaiting bond" and "advertised, no
//! taker yet". On `Locked` the status transitions out to
//! `WaitingPayment` / `WaitingBuyerInvoice` via `resume_take_after_bond`;
//! on bond release before lock (taker abandons, taker self-cancel, or
//! losing the lock race), if no other active bond remains on the
//! order, the status flips back to `Pending`.

use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;

use bitcoin::hashes::hex::FromHex;
use chrono::Utc;
use fedimint_tonic_lnd::lnrpc::invoice::InvoiceState;
use mostro_core::db::Crud;
use mostro_core::error::{MostroError, MostroError::MostroInternalErr, ServiceError};
use mostro_core::prelude::*;
use nostr_sdk::prelude::*;
use sqlx::{Pool, Sqlite};
use tokio::sync::mpsc::channel;
use tracing::{info, warn};
use uuid::Uuid;

use crate::app::cancel::CancelLightning;
use crate::config::settings::Settings;
use crate::lightning::{InvoiceMessage, LndConnector};
use crate::util::{
    bytes_to_string, enqueue_order_msg, get_keys, set_waiting_invoice_status, show_hold_invoice,
    HoldInvoiceOrigin,
};

use super::db::{create_bond, find_active_bonds, find_active_bonds_for_order, find_bond_by_hash};
use super::horizon;
use super::math::compute_bond_amount;
use super::model::Bond;
use super::types::{BondRole, BondState};

/// True when the configuration requires the **taker** to post a bond.
///
/// This is the single Phase 1 gate. Every bond touchpoint in the take
/// flow asks this question first, so a misconfigured node (no
/// `[anti_abuse_bond]` block at all) behaves exactly like before.
pub fn taker_bond_required() -> bool {
    Settings::get_bond()
        .filter(|cfg| cfg.enabled)
        .is_some_and(|cfg| cfg.apply_to.applies_to_taker())
}

/// True when the configuration requires the **maker** to post a bond.
///
/// Phase 5/6 gate, symmetric to [`taker_bond_required`]. `publish_order`
/// asks this question before publishing a new order to Nostr: when it is
/// true the order is parked at [`Status::WaitingMakerBond`] and no NIP-33
/// event is emitted until the maker locks the bond. Both fixed-amount
/// (Phase 5) and range (Phase 6) makers take this path; range makers size
/// the bond against `max_amount` and slash proportionally per slice.
pub fn maker_bond_required() -> bool {
    Settings::get_bond()
        .filter(|cfg| cfg.enabled)
        .is_some_and(|cfg| cfg.apply_to.applies_to_maker())
}

/// True when a `Locked` **taker** bond already exists among `bonds` — the
/// signal that the order's trade is committed and no further take may
/// begin (it must be rejected with `PendingOrderExists`).
///
/// The role scoping is load-bearing for Phase 5. Under `apply_to = both`
/// the maker's own bond is `Locked` on *every* published order — that is
/// the steady state, not a committed trade. Counting it here would reject
/// every taker. Only a `Locked` *taker* bond marks the
/// first-to-lock-wins race as decided (§6.5), so the take handlers
/// (`take_buy_action` / `take_sell_action`) gate on this predicate
/// instead of "any Locked bond".
pub fn trade_committed_by_locked_taker_bond(bonds: &[Bond]) -> bool {
    let locked = BondState::Locked.to_string();
    let taker = BondRole::Taker.to_string();
    bonds.iter().any(|b| b.state == locked && b.role == taker)
}

/// Per-take context that the take handler computed locally and now
/// stashes on the bond row instead of mutating the order.
///
/// Under concurrent taker bonds (see `docs/ANTI_ABUSE_BOND.md`), N
/// prospective takers may have outstanding `Requested` bonds on the
/// same order. The order row therefore can't carry "this take's"
/// pubkey / invoice / per-take pricing until exactly one bond wins
/// the lock race — `on_bond_invoice_accepted` copies the winning
/// bond's `taker_*` columns onto the order at that point.
#[derive(Debug, Clone)]
pub struct TakerContext {
    /// Identity (master) pubkey of the taker.
    pub identity: String,
    /// Trade index from the take message.
    pub trade_index: i64,
    /// Buyer payout invoice supplied by the taker (sell-order takes
    /// only; `None` for buy-order takes).
    pub buyer_invoice: Option<String>,
    /// Fiat amount this take committed to (matters for range orders).
    pub fiat_amount: i64,
    /// Sats amount this take committed to. For market-priced range
    /// orders this is the per-bond quote snapshot.
    pub amount: i64,
    /// Mostro fee snapshot for this take.
    pub fee: i64,
    /// Dev fee snapshot for this take.
    pub dev_fee: i64,
}

/// Invoice expiry, in seconds, of a taker bond's hold invoice (#990).
///
/// It is `hold_invoice_expiration_window`, the time the info event tells
/// a taker they have to pay. Without it LND keeps the invoice payable for
/// its 24 h default, and the order sits at `WaitingTakerBond` that long.
/// With it LND cancels the unpaid invoice when the window closes, even
/// while the daemon is down, and `on_bond_invoice_canceled` ends the take.
fn taker_bond_invoice_expiry(ln: &crate::config::types::LightningSettings) -> Option<i64> {
    Some(i64::from(ln.hold_invoice_expiration_window))
}

/// Create a hold invoice for the taker's bond, persist a `Bond` row in
/// `Requested`, ship the bolt11 to the taker, and start the LND
/// subscriber that flips the row to `Locked` once the taker pays.
///
/// On any failure inside this function the bond row may exist in
/// `Requested` with no LND counterpart — that's fine: Phase 1's
/// "always release" guarantee covers it on the next exit.
///
/// Under concurrent taker bonds, `taker_ctx` carries the per-take
/// context (taker pubkey is already on the bond row; identity, trade
/// index, per-bond pricing, etc. live in `taker_*` columns) so the
/// order row stays unmutated until the winning bond locks.
pub async fn request_taker_bond(
    pool: &Pool<Sqlite>,
    order: &Order,
    taker_pubkey: PublicKey,
    request_id: Option<u64>,
    taker_ctx: TakerContext,
) -> Result<Bond, MostroError> {
    let cfg = Settings::get_bond().ok_or_else(|| {
        MostroInternalErr(ServiceError::UnexpectedError(
            "anti_abuse_bond block is missing while bond was deemed required".into(),
        ))
    })?;

    // Bond amount is derived from the per-take sats amount (not
    // `order.amount`), so concurrent takers on a market-priced range
    // order each post a bond sized to their own quote.
    let amount = compute_bond_amount(taker_ctx.amount, cfg);
    let memo = format!("mostro bond order_id={}", order.id);

    let expiry = taker_bond_invoice_expiry(Settings::get_ln());
    let bond_cltv_delta = cfg.cltv_delta(Settings::get_ln().hold_invoice_cltv_delta);
    let mut ln_client = LndConnector::new().await?;
    let (invoice_resp, preimage, hash) = ln_client
        .create_hold_invoice_with_expiry(&memo, amount, expiry, bond_cltv_delta)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::HoldInvoiceError(e.to_string())))?;

    let mut bond = Bond::new_requested(order.id, taker_pubkey.to_string(), BondRole::Taker, amount);
    bond.hash = Some(bytes_to_string(&hash));
    bond.preimage = Some(bytes_to_string(&preimage));
    bond.payment_request = Some(invoice_resp.payment_request.clone());
    bond.taker_identity = Some(taker_ctx.identity.clone());
    bond.taker_trade_index = Some(taker_ctx.trade_index);
    bond.taker_invoice = taker_ctx.buyer_invoice.clone();
    bond.taker_fiat_amount = Some(taker_ctx.fiat_amount);
    bond.taker_amount = Some(taker_ctx.amount);
    bond.taker_fee = Some(taker_ctx.fee);
    bond.taker_dev_fee = Some(taker_ctx.dev_fee);

    let bond = create_bond(pool, bond).await?;

    info!(
        "Bond requested: bond_id={} order_id={} role={} amount_sats={}",
        bond.id, order.id, bond.role, bond.amount_sats
    );

    // Phase 1.5: the bond bolt11 ships as a dedicated
    // `Action::PayBondInvoice` (see module-level doc). The `SmallOrder`
    // payload mirrors what the order looks like to clients on the wire,
    // so its `status` field stays `Pending` — matching the NIP-69 bucket
    // that `WaitingTakerBond` maps to in `nip33::create_status_tags`.
    let order_kind = order.get_order_kind().map_err(MostroInternalErr)?;
    let bond_small = SmallOrder::new(
        Some(order.id),
        Some(order_kind),
        Some(Status::Pending),
        amount,
        order.fiat_code.clone(),
        order.min_amount,
        order.max_amount,
        taker_ctx.fiat_amount,
        order.payment_method.clone(),
        order.premium,
        None,
        None,
        None,
        None,
        None,
    );

    // Arm the LND subscriber BEFORE shipping the bolt11 to the taker.
    // If we emit the invoice first and the taker pays before the
    // subscriber is attached, we miss the `Accepted` event and the
    // take never resumes (the HTLC eventually unwinds via CLTV but
    // the trade is dead in the meantime). On subscribe failure, undo
    // the persisted bond so we don't strand a `Requested` row with
    // no listener — and keep the invoice unsent so the taker can
    // retry the take cleanly.
    if let Err(e) = bond_invoice_subscribe(hash, request_id).await {
        warn!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            "request_taker_bond: subscribe failed ({}); rolling back bond row",
            e
        );
        // Best-effort cleanup: cancel the LND hold invoice and mark
        // the row Released. Mirrors the "always release" exit path
        // contract.
        let _ = release_bond(pool, &bond).await;
        return Err(e);
    }

    enqueue_order_msg(
        request_id,
        Some(order.id),
        Action::PayBondInvoice,
        Some(Payload::PaymentRequest(
            Some(bond_small),
            invoice_resp.payment_request,
            None,
        )),
        taker_pubkey,
        Some(taker_ctx.trade_index),
    )
    .await;

    // Phase 1.5: park the order at `WaitingTakerBond` while the bond is
    // outstanding. The bond subscriber is armed before the message is sent
    // (a few lines up), so a fast `Accepted` callback can have already
    // transitioned this order to `WaitingPayment` / `WaitingBuyerInvoice`
    // by the time we get here; a concurrent maker cancel can have moved
    // it to `Canceled`; and a sibling take from a different pubkey can
    // have already flipped it to `WaitingTakerBond` itself. We must NOT
    // blindly write back our stale `order: &Order` snapshot — that
    // would revert any of those transitions.
    //
    // Atomically claim the `Pending → WaitingTakerBond` transition with
    // a compare-and-swap UPDATE. If `rows_affected == 0`, another path
    // already owns the order's status. No NIP-33 republish on a win:
    // `WaitingTakerBond` publishes as `pending`, so the relays already
    // hold the right event until the next real transition.
    let cas = sqlx::query("UPDATE orders SET status = ? WHERE id = ? AND status = ?")
        .bind(Status::WaitingTakerBond.to_string())
        .bind(order.id)
        .bind(Status::Pending.to_string())
        .execute(pool)
        .await;
    let claimed = match &cas {
        Ok(r) => r.rows_affected() == 1,
        Err(e) => {
            warn!(
                order_id = %order.id,
                "request_taker_bond: WaitingTakerBond compare-and-swap failed: {}", e
            );
            false
        }
    };
    if !claimed {
        // Lost the CAS. If it was to a cancel/expiry rather than to a
        // sibling take or a fast lock, this bond will never be promoted:
        // release it now instead of stranding the hold invoice (and the
        // taker) until CLTV expiry.
        release_bond_if_order_closed(pool, &bond).await;
    }

    Ok(bond)
}

/// Create a hold invoice for the **maker's** bond, persist a `Bond` row
/// in `Requested`, ship the bolt11 to the maker, and arm the LND
/// subscriber that flips the row to `Locked` once the maker pays.
///
/// Phase 5 counterpart of [`request_taker_bond`]. Unlike the taker side
/// there is exactly one maker bond per order (no concurrent-bonds race),
/// and the order has already been persisted at
/// [`Status::WaitingMakerBond`] by `publish_order` with **no** NIP-33
/// event emitted — the order stays invisible in the book until the bond
/// locks. On `Accepted`, [`on_bond_invoice_accepted`] resumes the
/// deferred publication (see `crate::util::resume_publish_after_maker_bond`).
///
/// `notional_sats` is the sats notional the bond is sized against: the
/// fixed order amount for a fixed-price order, or the price-converted
/// fiat amount for a market-priced single order. Range orders never
/// reach this function in Phase 5 (deferred to Phase 6).
///
/// On any failure the bond row may exist in `Requested` with no LND
/// counterpart; the order will be reaped (and the bond released) by the
/// `WaitingMakerBond` expiry path, mirroring the taker "always release"
/// contract.
pub async fn request_maker_bond(
    pool: &Pool<Sqlite>,
    order: &Order,
    maker_pubkey: PublicKey,
    notional_sats: i64,
    request_id: Option<u64>,
    trade_index: Option<i64>,
) -> Result<Bond, MostroError> {
    let cfg = Settings::get_bond().ok_or_else(|| {
        MostroInternalErr(ServiceError::UnexpectedError(
            "anti_abuse_bond block is missing while maker bond was deemed required".into(),
        ))
    })?;

    let amount = compute_bond_amount(notional_sats, cfg);
    let memo = format!("mostro bond order_id={}", order.id);

    // The invoice stops being payable when the maker's window closes, so LND
    // enforces the deadline even while the daemon is down (#942);
    // `expire_unpaid_maker_bonds` enforces it on the order side. The CLTV is
    // the bond's own (#1084): the bond has to last while the order rests in
    // the book and then through the trade, which the escrow's CLTV cannot.
    let expiry = i64::try_from(cfg.maker_bond_payment_timeout_seconds).unwrap_or(i64::MAX);
    let bond_cltv_delta = cfg.cltv_delta(Settings::get_ln().hold_invoice_cltv_delta);
    let mut ln_client = LndConnector::new().await?;
    let (invoice_resp, preimage, hash) = ln_client
        .create_hold_invoice_with_expiry(&memo, amount, Some(expiry), bond_cltv_delta)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::HoldInvoiceError(e.to_string())))?;

    let mut bond = Bond::new_requested(order.id, maker_pubkey.to_string(), BondRole::Maker, amount);
    bond.hash = Some(bytes_to_string(&hash));
    bond.preimage = Some(bytes_to_string(&preimage));
    bond.payment_request = Some(invoice_resp.payment_request.clone());
    // No `taker_*` context on a maker bond: those columns describe the
    // deferred take snapshot of a concurrent taker bond and stay NULL here.

    let bond = create_bond(pool, bond).await?;

    info!(
        "Maker bond requested: bond_id={} order_id={} amount_sats={}",
        bond.id, order.id, bond.amount_sats
    );

    // The bond bolt11 ships as a dedicated `Action::PayBondInvoice`, same
    // as the taker side. The order is not on the wire yet (no NIP-33
    // event), so the `SmallOrder` carries `Status::Pending` purely as a
    // neutral placeholder for the client.
    let order_kind = order.get_order_kind().map_err(MostroInternalErr)?;
    let bond_small = SmallOrder::new(
        Some(order.id),
        Some(order_kind),
        Some(Status::Pending),
        amount,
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
    );

    // Arm the subscriber BEFORE shipping the bolt11 (same ordering
    // rationale as the taker side: a fast payer must not race ahead of
    // the listener). On subscribe failure, release the row so we don't
    // strand a `Requested` bond with no listener.
    if let Err(e) = bond_invoice_subscribe(hash, request_id).await {
        warn!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            "request_maker_bond: subscribe failed ({}); rolling back bond row",
            e
        );
        let _ = release_bond(pool, &bond).await;
        return Err(e);
    }

    enqueue_order_msg(
        request_id,
        Some(order.id),
        Action::PayBondInvoice,
        Some(Payload::PaymentRequest(
            Some(bond_small),
            invoice_resp.payment_request,
            None,
        )),
        maker_pubkey,
        trade_index,
    )
    .await;

    Ok(bond)
}

/// Outcome of a `cancel_hold_invoice` attempt against LND, classified
/// from the structured gRPC error so the caller can decide whether the
/// HTLC is verifiably no longer encumbered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelOutcome {
    /// The cancel landed at LND (or didn't need to: the invoice was
    /// already canceled / never existed). The HTLC, if there ever was
    /// one, is no longer encumbered. Safe to mark `Released`.
    AlreadyDone,
    /// Transport / server error from LND, including LND being
    /// unreachable. The HTLC **may still be encumbered**. Leave the bond
    /// in its current active state so a future code path retries.
    Transient,
}

/// Classify the error returned by `LndConnector::cancel_hold_invoice`.
///
/// We rely on the `code=<grpc::Code>` prefix `cancel_hold_invoice`
/// embeds, plus message-text patterns LND emits when an invoice is
/// already canceled / unknown (those typically come back as
/// `code=Unknown` with a recognisable message, so message inspection is
/// load-bearing — not just defensive).
///
/// Anything we can't classify confidently maps to `Transient`: the
/// safer side is to delay cleanup until the next exit path or CLTV
/// expiry, never to falsely report a release on an HTLC LND still has.
pub(crate) fn classify_cancel_error(err: &MostroError) -> CancelOutcome {
    let s = err.to_string().to_lowercase();

    // gRPC codes that mean the cancel was idempotent / target wasn't there.
    if s.contains("code=notfound") || s.contains("code=alreadyexists") {
        return CancelOutcome::AlreadyDone;
    }
    // LND-specific message patterns that come back under `code=Unknown`.
    if s.contains("already cancelled")
        || s.contains("already canceled")
        || s.contains("unable to locate invoice")
        || s.contains("invoice not found")
        || s.contains("no such invoice")
    {
        return CancelOutcome::AlreadyDone;
    }
    // Everything else — Unavailable, DeadlineExceeded, transport errors,
    // unexpected Internal, codes we don't recognise — is conservatively
    // treated as transient. The bond stays active and gets retried on
    // the next exit path / CLTV expiry / daemon restart.
    CancelOutcome::Transient
}

/// Bound on LND's answer to a bond's `cancel_hold_invoice` in
/// [`release_bond_if_state`].
#[cfg(not(test))]
const BOND_CANCEL_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
#[cfg(test)]
const BOND_CANCEL_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

/// Release a single bond: cancel the hold invoice and transition the
/// row to `Released` **only if** the HTLC is verifiably no longer
/// encumbered.
///
/// **Idempotent for terminal states.** A bond already in `Released`,
/// `Slashed`, or `Failed` is a no-op.
///
/// **Safety contract for transient LND failures.** When
/// `cancel_hold_invoice` fails with a transport / server error (LND
/// unreachable, deadline exceeded, etc.) or does not answer within
/// `BOND_CANCEL_WAIT`, the bond is left in its
/// current active state and the error is propagated to the caller.
/// Marking `Released` here would drop the bond out of
/// `find_active_bonds*` (which filters on `state IN ('requested',
/// 'locked')`), stranding the taker's funds in LND with no retry path
/// — the issue raised in the Phase 1 review.
///
/// The recovery path for a left-active bond is implicit:
/// - The LND subscriber spawned by `bond_invoice_subscribe` (and
///   re-attached by `resubscribe_active_bonds` on restart) catches the
///   eventual `InvoiceState::Canceled` — emitted either when LND
///   recovers and we retry, or when the hold invoice's CLTV expires
///   and LND auto-cancels — and `on_bond_invoice_canceled` then marks
///   the bond `Released`.
/// - Operators see a structured `warn` event with `bond_id`, `order_id`,
///   and the classified outcome so they can spot and intervene if a
///   bond stays stuck.
///
/// **The state write is a compare-and-swap** from the caller's observed
/// `state`. Exit paths ([`release_bond`]) re-read and retry on a miss so a
/// bond that locked meanwhile is still cancelled — matching pre-CAS
/// behaviour when the order is leaving the book. The stranded-taker
/// sweep uses [`release_bond_if_state`], which leaves a concurrent
/// `Locked` winner alone. A transient cancel failure rolls the claim
/// back so the bond stays active for retry.
pub async fn release_bond(pool: &Pool<Sqlite>, bond: &Bond) -> Result<(), MostroError> {
    release_bond_with(pool, bond, &mut LazyLndCancel::default()).await
}

/// [`release_bond`] with an injectable LND canceller, so tests can run the
/// release path without a live node.
pub(crate) async fn release_bond_with<L: CancelLightning + Send>(
    pool: &Pool<Sqlite>,
    bond: &Bond,
    ln: &mut L,
) -> Result<(), MostroError> {
    // Exit paths mean "this bond must go". A stale `Requested` snapshot
    // that races a lock must still cancel the HTLC once we see `Locked`
    // — otherwise an expiry/cancel job can strand a Locked bond on a
    // terminal or republished order (grunch on #986). Cap retries: one
    // re-read covers Requested→Locked; further misses mean another
    // writer already finished or the row vanished.
    const MAX_ATTEMPTS: usize = 3;
    let mut snapshot = bond.clone();
    for attempt in 0..MAX_ATTEMPTS {
        match release_bond_if_state_with(pool, &snapshot, ln).await? {
            ReleaseBondOutcome::Released | ReleaseBondOutcome::AlreadyTerminal => return Ok(()),
            ReleaseBondOutcome::StateMoved => {
                let Some(fresh) = Bond::by_id(pool, bond.id)
                    .await
                    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?
                else {
                    info!(
                        bond_id = %bond.id,
                        order_id = %bond.order_id,
                        "release_bond: bond row gone after CAS miss; done"
                    );
                    return Ok(());
                };
                let fresh_state = BondState::from_str(&fresh.state).map_err(|e| {
                    MostroInternalErr(ServiceError::UnexpectedError(format!(
                        "Bond {} has unparseable state {:?}: {}",
                        fresh.id, fresh.state, e
                    )))
                })?;
                if !fresh_state.is_active() {
                    return Ok(());
                }
                info!(
                    bond_id = %bond.id,
                    order_id = %bond.order_id,
                    attempt,
                    from = %snapshot.state,
                    to = %fresh.state,
                    "release_bond: state moved; retrying release from fresh row"
                );
                snapshot = fresh;
            }
        }
    }
    warn!(
        bond_id = %bond.id,
        order_id = %bond.order_id,
        "release_bond: exhausted retries after concurrent state moves; leaving for the next exit path"
    );
    Ok(())
}

/// Outcome of a single compare-and-swap release attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReleaseBondOutcome {
    /// Row claimed `Released` and the hold invoice was cancelled (or
    /// had no hash / was already gone).
    Released,
    /// Caller's snapshot was already terminal or otherwise not
    /// releaseable (`PendingPayout`) — no-op.
    AlreadyTerminal,
    /// Row left the observed state before the claim; invoice was **not**
    /// cancelled. The stranded-taker sweep treats this as success (leave
    /// a concurrent `Locked` alone). Exit paths re-read and retry via
    /// [`release_bond`].
    StateMoved,
}

/// Release only if the bond is still in `bond.state`. Used by the
/// stranded-taker sweep: a `Requested` snapshot that lost to a lock
/// must not cancel the winner's HTLC.
#[cfg(test)]
pub(crate) async fn release_bond_if_state(
    pool: &Pool<Sqlite>,
    bond: &Bond,
) -> Result<ReleaseBondOutcome, MostroError> {
    release_bond_if_state_with(pool, bond, &mut LazyLndCancel::default()).await
}

/// [`release_bond_if_state`] with an injectable LND canceller.
pub(crate) async fn release_bond_if_state_with<L: CancelLightning + Send>(
    pool: &Pool<Sqlite>,
    bond: &Bond,
    ln: &mut L,
) -> Result<ReleaseBondOutcome, MostroError> {
    // Parse `state` once into the enum so callers don't depend on the
    // `Display` form for control flow (and a malformed value short-
    // circuits to "no-op" instead of falsely transitioning).
    let state = BondState::from_str(&bond.state).map_err(|e| {
        MostroInternalErr(ServiceError::UnexpectedError(format!(
            "Bond {} has unparseable state {:?}: {}",
            bond.id, bond.state, e
        )))
    })?;
    if !state.is_active() {
        return Ok(ReleaseBondOutcome::AlreadyTerminal);
    }

    // Claim the transition before touching LND. `Bond::update` writes
    // every column `WHERE id = ?`, so a stale `Requested` snapshot would
    // overwrite a concurrent `Locked` row — including `locked_at` — after
    // cancelling the winner's HTLC. A miss means that row already moved;
    // leave it, and do not cancel.
    let released_at = Utc::now().timestamp();
    let claimed =
        sqlx::query("UPDATE bonds SET state = ?, released_at = ? WHERE id = ? AND state = ?")
            .bind(BondState::Released.to_string())
            .bind(released_at)
            .bind(bond.id)
            .bind(&bond.state)
            .execute(pool)
            .await
            .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    if claimed.rows_affected() == 0 {
        info!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            "release_bond_if_state: bond left state {}; not cancelling the hold invoice",
            bond.state
        );
        return Ok(ReleaseBondOutcome::StateMoved);
    }

    if let Some(hash) = bond.hash.as_ref() {
        // An unreachable LND surfaces here as the connect error, which
        // classifies as transient: don't pretend the HTLC is gone.
        // Bounded: the row is already claimed `Released`, and a cancel LND
        // never answers would otherwise stall the caller for good (the
        // escrow-deadline guardian, and every pass behind it). A timeout is
        // transient: the claim is reverted below and the bond retried. If
        // LND did cancel meanwhile, the retry gets an already-canceled
        // answer and marks it `Released`.
        let cancel = tokio::time::timeout(BOND_CANCEL_WAIT, ln.cancel_hold_invoice(hash)).await;
        let cancel_err = match cancel {
            Err(_) => Some(MostroInternalErr(ServiceError::LnNodeError(format!(
                "cancel_hold_invoice timed out after {BOND_CANCEL_WAIT:?}"
            )))),
            Ok(Ok(())) => None,
            Ok(Err(e)) => match classify_cancel_error(&e) {
                CancelOutcome::AlreadyDone => {
                    // Common race with the subscriber, or the
                    // invoice was never created in the first place
                    // (request_taker_bond bailed before the row got
                    // a hash). HTLC is verifiably gone.
                    info!(
                        bond_id = %bond.id,
                        order_id = %bond.order_id,
                        "cancel_hold_invoice reports already-done ({}); marking Released",
                        e
                    );
                    None
                }
                CancelOutcome::Transient => Some(e),
            },
        };
        if let Some(e) = cancel_err {
            warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                outcome = "transient",
                "cancel_hold_invoice failed transiently ({}); restoring bond {} for retry",
                e, bond.state
            );
            if let Err(revert_err) = revert_bond_release_claim(pool, bond.id, &bond.state).await {
                warn!(
                    bond_id = %bond.id,
                    order_id = %bond.order_id,
                    "release_bond: failed to restore bond after transient cancel: {revert_err}"
                );
            }
            return Err(e);
        }
    }

    info!(
        "Bond {} released for order {} (was state={})",
        bond.id, bond.order_id, bond.state
    );
    Ok(ReleaseBondOutcome::Released)
}

/// [`CancelLightning`] that opens the LND connection on first use, so
/// callers only connect when a hold invoice actually needs cancelling
/// (hashless bonds and CAS misses never touch LND).
#[derive(Default)]
pub(crate) struct LazyLndCancel(Option<LndConnector>);

impl LazyLndCancel {
    async fn connector(&mut self) -> Result<&mut LndConnector, MostroError> {
        Ok(match &mut self.0 {
            Some(ln) => ln,
            slot => slot.insert(LndConnector::new().await?),
        })
    }
}

impl CancelLightning for LazyLndCancel {
    fn cancel_hold_invoice<'a>(
        &'a mut self,
        hash: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), MostroError>> + Send + 'a>> {
        Box::pin(async move {
            self.connector()
                .await?
                .cancel_hold_invoice(hash)
                .await
                .map(|_| ())
        })
    }

    fn lookup_invoice_state<'a>(
        &'a mut self,
        hash: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<InvoiceState>, MostroError>> + Send + 'a>> {
        Box::pin(async move { self.connector().await?.lookup_invoice_state(hash).await })
    }
}

/// Undo [`release_bond_if_state`]'s compare-and-swap after a transient LND
/// failure. Only the row we just marked `Released` is restored, so a
/// concurrent writer that moved it on is left alone.
async fn revert_bond_release_claim(
    pool: &Pool<Sqlite>,
    bond_id: Uuid,
    previous_state: &str,
) -> Result<(), MostroError> {
    sqlx::query("UPDATE bonds SET state = ?, released_at = NULL WHERE id = ? AND state = ?")
        .bind(previous_state)
        .bind(bond_id)
        .bind(BondState::Released.to_string())
        .execute(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    Ok(())
}

/// Release every active (`Requested` or `Locked`) bond attached to an
/// order. Designed to be the **single** call sites use from each exit
/// path — the lookup and the per-row release are both here.
///
/// **Not gated on `Settings::is_bond_enabled()`.** An operator can flip
/// the feature off (or remove the `[anti_abuse_bond]` block) while bonds
/// are still locked in LND from a prior enabled period; gating release
/// on the *current* config would strand those funds. The lookup is a
/// single indexed SELECT that returns zero rows for nodes that never
/// enabled the feature, so the cost of always running is negligible.
///
/// Returns `Ok(())` when no active bonds exist; never fails the caller
/// for individual bond failures (those are logged and the loop
/// continues).
pub async fn release_bonds_for_order(
    pool: &Pool<Sqlite>,
    order_id: Uuid,
) -> Result<(), MostroError> {
    release_active_bonds(pool, order_id, false).await
}

/// Release every active bond on `order_id`, optionally **retaining** the
/// maker's bond.
///
/// `retain_makers = true` is the waiting-timeout **republish** path: the
/// order returns to the book, the maker is still committed to it, so its
/// `Locked` bond must stay put and be resolved only when the order itself
/// terminates (completed, cancelled, or expired `Pending`). Only the
/// abandoning taker side is released. Every other path releases all bonds
/// (`retain_makers = false`).
async fn release_active_bonds(
    pool: &Pool<Sqlite>,
    order_id: Uuid,
    retain_makers: bool,
) -> Result<(), MostroError> {
    let bonds = find_active_bonds_for_order(pool, order_id).await?;
    let maker = BondRole::Maker.to_string();
    for bond in bonds.iter() {
        if retain_makers && bond.role == maker {
            continue;
        }
        if let Err(e) = release_bond(pool, bond).await {
            warn!("Failed to release bond {}: {}", bond.id, e);
        }
    }
    Ok(())
}

/// Best-effort release helper for the Phase 1 exit paths.
///
/// Every order-exit flow (release, cancel, admin actions, scheduler
/// timeouts) wants the same shape: try to release the bond, and on
/// failure log a warning tagged with the call site — never propagate.
/// Centralising the pattern keeps each call site to a single line and
/// guarantees consistent log structure for operators.
pub async fn release_bonds_for_order_or_warn(
    pool: &Pool<Sqlite>,
    order_id: Uuid,
    context: &'static str,
) {
    if let Err(e) = release_bonds_for_order(pool, order_id).await {
        warn!("{context}: bond release failed for {}: {}", order_id, e);
    }
}

/// Like [`release_bonds_for_order_or_warn`] but **retains the maker's
/// bond** — the waiting-timeout republish path (see [`release_active_bonds`]).
/// The maker's `Locked` bond stays put because the order returns to the
/// book with the maker still committed; only the abandoning taker side is
/// released.
pub async fn release_taker_bonds_for_order_or_warn(
    pool: &Pool<Sqlite>,
    order_id: Uuid,
    context: &'static str,
) {
    if let Err(e) = release_active_bonds(pool, order_id, true).await {
        warn!("{context}: bond release failed for {}: {}", order_id, e);
    }
}

/// Spawn the LND subscriber for a bond hold invoice. The subscriber
/// transitions the bond row through `Locked` / `Released` based on the
/// invoice state and, on `Locked`, resumes the original take flow.
///
/// Mirrors the structure of `crate::util::invoice_subscribe` so restart
/// resilience can later reuse the same shape.
pub async fn bond_invoice_subscribe(
    hash: Vec<u8>,
    request_id: Option<u64>,
) -> Result<(), MostroError> {
    let mut ln_client = LndConnector::new().await?;
    let (tx, mut rx) = channel::<InvoiceMessage>(100);

    tokio::spawn(async move {
        if let Err(e) = ln_client.subscribe_invoice(hash, tx).await {
            warn!("Bond invoice subscriber ended with error: {e}");
        }
    });

    let pool = crate::config::settings::get_db_pool();

    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            let hash_hex = bytes_to_string(msg.hash.as_ref());
            match msg.state {
                InvoiceState::Accepted => {
                    if let Err(e) = on_bond_invoice_accepted(&hash_hex, &pool, request_id).await {
                        warn!("Bond invoice accepted handler error: {e}");
                    }
                }
                InvoiceState::Canceled => {
                    if let Err(e) = on_bond_invoice_canceled(&hash_hex, &pool).await {
                        warn!("Bond invoice canceled handler error: {e}");
                    }
                }
                InvoiceState::Settled => {
                    info!("Bond hash {hash_hex}: invoice settled");
                }
                InvoiceState::Open => {
                    info!("Bond hash {hash_hex}: invoice open (waiting for payment)");
                }
            }
        }
    });

    Ok(())
}

/// Restart hook: re-subscribe to every bond that was still active when
/// the daemon stopped. Called from `main` next to `find_held_invoices`.
///
/// Like [`release_bonds_for_order`], this is **not gated on the current
/// feature flag**: bonds locked under a previous enabled period must
/// continue to flow through state transitions even after an operator
/// disables the feature, otherwise their hold invoices stay stranded
/// in LND.
pub async fn resubscribe_active_bonds(pool: &Arc<Pool<Sqlite>>) -> Result<(), MostroError> {
    let bonds = find_active_bonds(pool.as_ref()).await?;
    for bond in bonds.into_iter() {
        if let Some(hash) = bond.hash.as_ref() {
            // Hex string back to bytes for LND.
            match Vec::<u8>::from_hex(hash) {
                Ok(bytes) => {
                    if let Err(e) = bond_invoice_subscribe(bytes, None).await {
                        warn!("Failed to resubscribe bond {}: {}", bond.id, e);
                    } else {
                        info!("Resubscribed bond {} (state={})", bond.id, bond.state);
                    }
                }
                Err(e) => warn!("Bond {} has malformed hash: {}", bond.id, e),
            }
        }
    }
    Ok(())
}

/// Subscriber callback for `InvoiceState::Accepted`: a taker has just
/// locked their bond hold invoice.
///
/// Under concurrent taker bonds N prospective takers may have
/// outstanding `Requested` rows on the same order. The first bond to
/// reach `Locked` wins; this function is the chokepoint that decides
/// the winner and tears down the losers.
///
/// Algorithm:
/// 1. Atomically attempt `Requested → Locked` for this bond, **guarded
///    by `NOT EXISTS (… another bond on the same order already
///    Locked)`**. Exactly one concurrent firing can win per order; if
///    two `Accepted` events arrive in the same window, only one
///    UPDATE will affect a row.
/// 2. On `rows_affected == 0`, re-read the bond's current state to
///    distinguish a *duplicate firing for the already-`Locked` bond*
///    (LND reconnect / restart resubscriber, where we should fall
///    through and retry the resume) from a *lost race* (another bond
///    on this order locked first, where we cancel our own HTLC,
///    notify our taker, and exit).
/// 3. On `rows_affected == 1` (we won), iterate every other still-
///    `Requested` bond on the order, release each (cancels the LND
///    hold invoice + marks `Released`), and message `Action::Canceled`
///    to each losing taker.
/// 4. Copy the winning bond's `taker_*` columns onto the order row
///    (pubkeys, identity, trade index, per-bond pricing, optional
///    buyer invoice), then call `resume_take_after_bond` to drive
///    the take into the trade-flow status.
///
/// The state transition and the resume are decoupled (as before), so a
/// transient resume failure (LND/DB/Nostr blip while creating the
/// trade hold invoice) doesn't leave the order stuck — the next
/// `Accepted` redelivery, or the restart resubscriber, retries the
/// continuation as long as the bond is still `Locked` and the order is
/// still `Pending`.
async fn on_bond_invoice_accepted(
    hash: &str,
    pool: &Pool<Sqlite>,
    request_id: Option<u64>,
) -> Result<(), MostroError> {
    let bond = match find_bond_by_hash(pool, hash).await? {
        Some(b) => b,
        None => {
            warn!("Bond invoice accepted for unknown hash {hash}");
            return Ok(());
        }
    };

    // Phase 5: a maker bond is a singleton (one per order, posted at
    // order-creation time), so it never participates in the taker
    // first-to-lock-wins race below. Route it to its own lock + resume
    // path, which finishes the deferred order publication.
    if bond.role == BondRole::Maker.to_string() {
        return on_maker_bond_accepted(&bond, hash, pool, request_id).await;
    }

    // Atomic Requested → Locked with concurrent-bonds guard. Exactly
    // one bond can win per order — if two `Accepted` events arrive in
    // the same window, the loser's UPDATE returns `rows_affected = 0`.
    //
    // Phase 5: the guard counts only OTHER `Locked` *taker* bonds. The
    // first-to-lock-wins race is purely a taker concern; under
    // `apply_to = both` the maker's own bond is already `Locked` on every
    // published order (that is the steady state, not a competitor). Without
    // the `role = 'taker'` filter the `NOT EXISTS` subquery would see the
    // maker bond, this UPDATE would affect zero rows, and the first taker
    // to pay would be wrongly treated as a race loser — rejecting every
    // taker on a maker-bonded order.
    let now = Utc::now().timestamp();
    let result = sqlx::query(
        "UPDATE bonds SET state = ?, locked_at = ? \
         WHERE id = ? AND state = ? \
           AND NOT EXISTS ( \
             SELECT 1 FROM bonds b2 \
             WHERE b2.order_id = ? AND b2.state = ? AND b2.role = ? AND b2.id != ? \
           )",
    )
    .bind(BondState::Locked.to_string())
    .bind(now)
    .bind(bond.id)
    .bind(BondState::Requested.to_string())
    .bind(bond.order_id)
    .bind(BondState::Locked.to_string())
    .bind(BondRole::Taker.to_string())
    .bind(bond.id)
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    // Re-read the bond so a concurrent release (Locked → Released) is
    // visible.
    let current = match find_bond_by_hash(pool, hash).await? {
        Some(b) => b,
        None => return Ok(()),
    };
    let current_state = match BondState::from_str(&current.state) {
        Ok(s) => s,
        Err(e) => {
            warn!(
                "Bond {} has unparseable state {:?}: {} — skipping resume",
                current.id, current.state, e
            );
            return Ok(());
        }
    };

    if result.rows_affected() == 0 && current_state != BondState::Locked {
        // We did not win the lock. Either another bond on this order
        // beat us to it, or our row was released between the UPDATE
        // and the re-read. Cancel our own HTLC, notify our taker, and
        // exit. `release_bond` is idempotent for terminal states, so
        // safe even if a parallel path already marked us Released.
        info!(
            "Bond {} lost concurrent-bonds race (current state={}) — releasing and notifying taker",
            current.id, current.state
        );
        release_race_loser(pool, &current, current_state, &mut LazyLndCancel::default()).await;
        notify_loser(&current).await;
        return Ok(());
    }

    if result.rows_affected() == 1 {
        info!("Bond {} locked for order {}", bond.id, bond.order_id);

        // We just won. Tear down every other still-`Requested` bond on
        // this order: cancel the LND hold invoice (so the loser
        // taker's funds aren't held) and message them `Action::Canceled`.
        let losers = match find_active_bonds_for_order(pool, current.order_id).await {
            Ok(rows) => rows,
            Err(e) => {
                warn!(
                    order_id = %current.order_id,
                    "could not enumerate losing bonds after lock: {}", e
                );
                Vec::new()
            }
        };
        for loser in losers
            .iter()
            .filter(|b| b.id != current.id && b.state == BondState::Requested.to_string())
        {
            if let Err(e) = release_bond(pool, loser).await {
                warn!(
                    bond_id = %loser.id,
                    "failed to release losing concurrent bond: {}", e
                );
            }
            notify_loser(loser).await;
        }
    }

    // current_state == Locked at this point: either we just won, or a
    // duplicate firing for our already-locked bond. Fall through to
    // the resume retry.
    if current_state != BondState::Locked {
        return Ok(());
    }

    let order = Order::by_id(pool, current.order_id)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?
        .ok_or_else(|| {
            MostroInternalErr(ServiceError::UnexpectedError(format!(
                "Bond {} references missing order {}",
                current.id, current.order_id
            )))
        })?;

    // Defense-in-depth: only drive the take forward when the order is
    // still in a pre-trade state we left it in. Phase 1.5 parks the
    // order at `WaitingTakerBond` during the bond window; Phase 1 left
    // it at `Pending`. Both are valid pre-trade entry points. If the
    // order has already moved on (resume succeeded on a previous
    // firing, or maker / admin / scheduler canceled), do not re-trigger
    // the take.
    if order.status != Status::Pending.to_string()
        && order.status != Status::WaitingTakerBond.to_string()
    {
        // A closed order means this taker's bond locked against a trade
        // that will never start — the maker's cancel / admin cancel /
        // pending-expiry beat the promotion, or the cancel-side release
        // hit a transient LND failure. Release the bond here (idempotent:
        // the cancel path may already have done it) and tell the taker,
        // so their sats are not stranded until the bond invoice's CLTV
        // expiry. Any other non-pre-trade status is a live trade the bond
        // still backs — leave it alone.
        if matches!(
            order.get_order_status(),
            Ok(Status::Canceled
                | Status::CooperativelyCanceled
                | Status::CanceledByAdmin
                | Status::Expired)
        ) && !current_state.is_terminal()
        {
            info!(
                "Bond {} locked on closed order {} ({}) — releasing and notifying taker",
                current.id, order.id, order.status
            );
            if let Err(e) = release_bond(pool, &current).await {
                warn!(
                    bond_id = %current.id,
                    "release_bond on closed order failed ({}); the next exit path retries", e
                );
            }
            notify_loser(&current).await;
        }
        info!(
            "Bond {} accepted but order {} is in status {} — skipping resume",
            current.id, order.id, order.status
        );
        return Ok(());
    }

    // The take window can close while the taker pays: the order reached
    // its `expires_at`, or the maker-bond guardian pulled it forward because
    // the maker bond can no longer cover a trade (#1084). The expiry job
    // ends the order on its next tick; a lock landing first must not start
    // the trade, so release the bond and tell the taker, as on a closed
    // order. The promotion CAS re-checks the window atomically; on that
    // narrow miss the expiry job releases the bond.
    let now = Utc::now().timestamp();
    if crate::util::is_order_take_window_closed(&order, now) {
        info!(
            "Bond {} locked after the take window of order {} closed — releasing and notifying taker",
            current.id, order.id
        );
        if let Err(e) = release_bond(pool, &current).await {
            warn!(
                bond_id = %current.id,
                "release_bond after the take window closed failed ({}); the expiry job retries", e
            );
        }
        notify_loser(&current).await;
        return Ok(());
    }

    // Promote the winning bond's `taker_*` context onto the order row.
    // Under concurrent bonds the take handler deliberately did not
    // touch these fields (so racing takers couldn't clobber each
    // other); now that we know the winner, copy their snapshot.
    let order = promote_taker_context_to_order(pool, order, &current, now).await?;

    let my_keys = get_keys()?;
    resume_take_after_bond(pool, order, my_keys, request_id).await
}

/// Tear down a taker bond whose `Accepted` lost the lock `UPDATE` in
/// [`on_bond_invoice_accepted`]: another bond on the order locked first,
/// or another path claimed this row meanwhile.
///
/// A row already `Released` is not left alone: the claimer may have run
/// its LND cancel before this HTLC was accepted, so the hold invoice is
/// cancelled again best-effort. Other terminal states need nothing — a
/// `Slashed` HTLC was settled and `Failed` / `Forfeited` hold no funds.
async fn release_race_loser<L: CancelLightning + Send>(
    pool: &Pool<Sqlite>,
    current: &Bond,
    current_state: BondState,
    ln: &mut L,
) {
    if !current_state.is_terminal() {
        if let Err(e) = release_bond_with(pool, current, ln).await {
            warn!(
                bond_id = %current.id,
                "release_bond on race-loser failed: {}", e
            );
        }
        return;
    }
    if current_state != BondState::Released {
        return;
    }
    let Some(hash) = current.hash.as_deref() else {
        return;
    };
    if let Err(e) = ln.cancel_hold_invoice(hash).await {
        if classify_cancel_error(&e) == CancelOutcome::Transient {
            warn!(
                bond_id = %current.id,
                "cancel_hold_invoice on Released race-loser failed: {}", e
            );
        }
    }
}

/// Subscriber callback path for a **maker** bond reaching `Accepted`.
///
/// The maker bond is a singleton, so there is no first-to-lock-wins race
/// and no loser to cancel. We atomically flip `Requested → Locked`, then
/// — if the order is still parked at `WaitingMakerBond` — resume the
/// deferred order publication that `publish_order` skipped.
///
/// Idempotent across redeliveries and the restart resubscriber: a
/// duplicate firing for an already-`Locked` bond re-reads `Locked` and
/// falls through to the resume, which itself no-ops once the order has
/// moved on to `Pending` (already published).
async fn on_maker_bond_accepted(
    bond: &Bond,
    hash: &str,
    pool: &Pool<Sqlite>,
    request_id: Option<u64>,
) -> Result<(), MostroError> {
    let now = Utc::now().timestamp();
    // The lock and `close_unpublished_maker_order` exclude each other: the
    // bond does not lock once the close has ended its order, and the close
    // refuses while the bond is locked. Each is one statement, so whichever
    // commits first wins (#942). A payment racing a close that already won
    // leaves the bond `Requested`; the close's release (or the next
    // `expire_unpaid_maker_bonds` pass) cancels the HTLC and refunds it.
    let result = sqlx::query(
        "UPDATE bonds SET state = ?, locked_at = ? WHERE id = ? AND state = ? \
         AND NOT EXISTS (SELECT 1 FROM orders WHERE id = bonds.order_id \
                         AND status IN (?, ?, ?))",
    )
    .bind(BondState::Locked.to_string())
    .bind(now)
    .bind(bond.id)
    .bind(BondState::Requested.to_string())
    .bind(UNPUBLISHED_CLOSE_STATUSES[0].to_string())
    .bind(UNPUBLISHED_CLOSE_STATUSES[1].to_string())
    .bind(UNPUBLISHED_CLOSE_STATUSES[2].to_string())
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    // Re-read so a concurrent release (e.g. the order expired and its
    // bond was cancelled) is visible before we try to publish.
    let current = match find_bond_by_hash(pool, hash).await? {
        Some(b) => b,
        None => return Ok(()),
    };
    let current_state = match BondState::from_str(&current.state) {
        Ok(s) => s,
        Err(e) => {
            warn!(
                "Maker bond {} has unparseable state {:?}: {} — skipping publish",
                current.id, current.state, e
            );
            return Ok(());
        }
    };
    if current_state != BondState::Locked {
        info!(
            "Maker bond {} no longer Locked (state={}) — skipping publish",
            current.id, current.state
        );
        return Ok(());
    }
    if result.rows_affected() == 1 {
        info!(
            "Maker bond {} locked for order {}",
            current.id, current.order_id
        );
    }

    let order = Order::by_id(pool, current.order_id)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?
        .ok_or_else(|| {
            MostroInternalErr(ServiceError::UnexpectedError(format!(
                "Maker bond {} references missing order {}",
                current.id, current.order_id
            )))
        })?;

    // Only resume the deferred publication while the order is still
    // parked at `WaitingMakerBond`. A previous firing (or the restart
    // resubscriber) may already have published it (status `Pending`),
    // in which case we must not re-publish or re-ack the maker.
    if order.status != Status::WaitingMakerBond.to_string() {
        info!(
            "Maker bond {} accepted but order {} is in status {} — skipping publish",
            current.id, order.id, order.status
        );
        return Ok(());
    }

    // Only a bonded maker gets here, so the block is present; without it
    // there is no bond CLTV to clamp to.
    let book_blocks = match Settings::get_bond() {
        Some(cfg) => {
            let bond_cltv_delta = cfg.cltv_delta(Settings::get_ln().hold_invoice_cltv_delta);
            Some(book_blocks_at_maker_lock(&current, hash, bond_cltv_delta).await)
        }
        None => None,
    };
    let my_keys = get_keys()?;
    crate::util::resume_publish_after_maker_bond(pool, my_keys, order, request_id, book_blocks)
        .await
}

/// Blocks the order of `bond`, a maker bond that has just locked, may rest
/// in the book (#1084, [`horizon`]). Counted from the bond's accepted HTLC,
/// so a lock processed late (the daemon was down when the maker paid) does
/// not restart the window. Without a chain view the configured window
/// counts from now, and the guardian (`job_enforce_maker_bond_deadline`)
/// still checks the HTLC.
async fn book_blocks_at_maker_lock(bond: &Bond, hash: &str, bond_cltv_delta: u32) -> u32 {
    let hold_cltv = Settings::get_ln().hold_invoice_cltv_delta;
    let configured = horizon::maker_bond_book_blocks(bond_cltv_delta, hold_cltv);
    let probed = match LndConnector::new().await {
        Ok(mut ln) => {
            horizon::maker_bond_book_blocks_at_lock(&mut ln, hash, configured, hold_cltv).await
        }
        Err(e) => Err(e),
    };
    probed.unwrap_or_else(|e| {
        warn!(
            bond_id = %bond.id,
            "no chain view when the maker bond locked ({e}); its book window counts from now"
        );
        configured
    })
}

/// Message the taker of `bond` that their take was cancelled and the bond
/// released: another taker locked their bond first, the order closed
/// (canceled or expired) while they paid, or its take window closed before
/// their bond locked (#1084).
async fn notify_loser(bond: &Bond) {
    if let Ok(taker_pk) = PublicKey::from_str(&bond.pubkey) {
        enqueue_order_msg(
            None,
            Some(bond.order_id),
            Action::Canceled,
            None,
            taker_pk,
            None,
        )
        .await;
    }
}

/// Called when the `Pending → WaitingTakerBond` CAS in
/// [`request_taker_bond`] is lost. Decides whether the bond just created
/// still backs anything. A sibling take or a fast `Accepted` callback moved
/// the order forward: the bond stays in play. A cancel (maker, operator,
/// cooperative) or an expiry landed in the window between the take
/// handler's status read and the bond insert: nobody will ever promote this
/// bond, so release it now and tell the taker instead of leaving a
/// `Requested` hold invoice the taker could still pay open until CLTV
/// expiry — which also pins the maintenance drain's `open_bonds` counter.
/// Returns `true` when the order was found closed (release attempted,
/// taker notified).
pub async fn release_bond_if_order_closed(pool: &Pool<Sqlite>, bond: &Bond) -> bool {
    let order = match Order::by_id(pool, bond.order_id).await {
        Ok(Some(order)) => order,
        Ok(None) => {
            warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "release_bond_if_order_closed: order row missing; leaving bond for the exit paths"
            );
            return false;
        }
        Err(e) => {
            warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "release_bond_if_order_closed: order lookup failed ({}); leaving bond for the exit paths",
                e
            );
            return false;
        }
    };
    if !matches!(
        order.get_order_status(),
        Ok(Status::Canceled
            | Status::CooperativelyCanceled
            | Status::CanceledByAdmin
            | Status::Expired)
    ) {
        return false;
    }
    info!(
        "Bond {} requested on order {} that closed ({}) under the take — releasing and notifying taker",
        bond.id, order.id, order.status
    );
    if let Err(e) = release_bond(pool, bond).await {
        warn!(
            bond_id = %bond.id,
            "release_bond on closed order failed ({}); the next exit path retries", e
        );
    }
    notify_loser(bond).await;
    true
}

/// Copy the winning bond's deferred taker context onto the order row.
///
/// Called from `on_bond_invoice_accepted` once a bond wins the
/// `Requested → Locked` race. The take handler did not touch the
/// order's taker fields at take-time (under concurrent bonds the
/// "owner" is undefined until the lock), so we populate them here
/// from the bond's `taker_*` columns and persist before
/// `resume_take_after_bond` reads them back via
/// `order.get_buyer_pubkey()` / `order.get_seller_pubkey()`. `now` is the
/// time the order's take window is checked against.
async fn promote_taker_context_to_order(
    pool: &Pool<Sqlite>,
    mut order: Order,
    bond: &Bond,
    now: i64,
) -> Result<Order, MostroError> {
    let kind = order.get_order_kind().map_err(MostroInternalErr)?;
    match kind {
        mostro_core::order::Kind::Buy => {
            // Taker is the seller side of a buy order.
            order.seller_pubkey = Some(bond.pubkey.clone());
            order.master_seller_pubkey = bond.taker_identity.clone();
            order.trade_index_seller = bond.taker_trade_index;
        }
        mostro_core::order::Kind::Sell => {
            // Taker is the buyer side of a sell order.
            order.buyer_pubkey = Some(bond.pubkey.clone());
            order.master_buyer_pubkey = bond.taker_identity.clone();
            order.trade_index_buyer = bond.taker_trade_index;
            order.buyer_invoice = bond.taker_invoice.clone();
        }
    }
    if let Some(v) = bond.taker_fiat_amount {
        order.fiat_amount = v;
    }
    if let Some(v) = bond.taker_amount {
        order.amount = v;
    }
    if let Some(v) = bond.taker_fee {
        order.fee = v;
    }
    if let Some(v) = bond.taker_dev_fee {
        order.dev_fee = v;
    }
    order.set_timestamp_now();
    // Compare-and-swap: write only the promoted columns, and only while the
    // order is still pre-trade. A maker cancel that committed in the
    // meantime wins — aborting here leaves the row canceled and drops the
    // take; the cancel path already released this taker's bond. So does a
    // take window that closed by `now` (#1084): the order stays in the book
    // until the expiry job ends it and releases the bond.
    let won = crate::db::cas_promote_taker_context(pool, &order, now).await?;
    if !won {
        return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
    }
    Ok(order)
}

/// The statuses [`close_unpublished_maker_order`] writes. The maker bond
/// lock (`on_maker_bond_accepted`) refuses an order in any of them, and the
/// stranded-bond retry in [`expire_unpaid_maker_bonds`] releases only under
/// them: one list, so the two cannot drift apart.
pub(crate) const UNPUBLISHED_CLOSE_STATUSES: [Status; 3] =
    [Status::Expired, Status::CanceledByAdmin, Status::Canceled];

/// Close an order that is still waiting for its maker bond (#942).
///
/// Such an order was never published, so there is no NIP-33 event to
/// replace: publishing one would put a ghost entry in the book. The order
/// moves to `status` in the DB only, its bonds are released and the maker is
/// sent `notice` (on `request_id` when the maker asked for the close), so
/// their client can end the bond screen instead of counting down to nothing.
///
/// The transition is a compare-and-set on `waiting-maker-bond` that also
/// refuses while the maker bond is `locked`, and `on_maker_bond_accepted`
/// does not lock the bond of an order this function has closed (the statuses
/// it writes: `expired`, `canceled-by-admin`, `canceled`). The two exclude
/// each other, so a payment and a deadline cannot both win:
/// a bond that locked first gets its order published, and once the close has
/// committed the bond can no longer lock, so a payment arriving at that
/// instant is refunded together with the closed order.
///
/// Returns whether this call closed the order; `false` means another path
/// already owns its status.
pub async fn close_unpublished_maker_order(
    pool: &Pool<Sqlite>,
    order_id: Uuid,
    status: Status,
    notice: Action,
    request_id: Option<u64>,
) -> Result<bool, MostroError> {
    if !UNPUBLISHED_CLOSE_STATUSES.contains(&status) {
        return Err(MostroInternalErr(ServiceError::UnexpectedError(format!(
            "close_unpublished_maker_order: {status} is not a status the maker bond lock refuses"
        ))));
    }
    let closed = sqlx::query(
        "UPDATE orders SET status = ? WHERE id = ? AND status = ? \
         AND NOT EXISTS (SELECT 1 FROM bonds WHERE order_id = ? AND role = ? AND state = ?)",
    )
    .bind(status.to_string())
    .bind(order_id)
    .bind(Status::WaitingMakerBond.to_string())
    .bind(order_id)
    .bind(BondRole::Maker.to_string())
    .bind(BondState::Locked.to_string())
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    if closed.rows_affected() != 1 {
        return Ok(false);
    }
    info!("Unpublished maker-bond order {order_id} closed as {status}");

    // Bonds are Lightning-only and mutually exclusive with Cashu mode
    // (CF-1), whose node has no LND for the release helpers to open.
    if !Settings::is_cashu_enabled() {
        release_bonds_for_order_or_warn(pool, order_id, "close_unpublished_maker_order").await;
    }

    // The notice is best effort: the order is closed either way, and a
    // client that misses it still ends the window at the invoice's expiry.
    match Order::by_id(pool, order_id).await {
        Ok(Some(order)) => match order.get_creator_pubkey() {
            Ok(maker) => {
                enqueue_order_msg(request_id, Some(order_id), notice, None, maker, None).await;
            }
            Err(e) => warn!(%order_id, "close_unpublished_maker_order: no maker pubkey: {e}"),
        },
        Ok(None) => warn!(%order_id, "close_unpublished_maker_order: order vanished"),
        Err(e) => warn!(%order_id, "close_unpublished_maker_order: reload failed: {e}"),
    }
    Ok(true)
}

/// Enforce `maker_bond_payment_timeout_seconds` (#942), in two steps that
/// both read the current rows, never a snapshot.
///
/// 1. **Close** every order still `waiting-maker-bond` past the deadline,
///    whatever its bond's state: `requested` (unpaid), `released` (a crash
///    or failed close between `on_bond_invoice_canceled`'s two writes), or
///    no bond row at all. [`close_unpublished_maker_order`] refuses one
///    whose bond is `locked`.
/// 2. **Release** every maker bond still `requested` whose order that close
///    has already ended (LND could not cancel the invoice at close time).
///    Only orders in [`UNPUBLISHED_CLOSE_STATUSES`] qualify: the bond lock
///    refuses exactly those, so such a bond can never lock again and
///    releasing it cannot refund a payment that won. Retried every pass
///    until LND cancels it, so a late payment cannot strand an HTLC.
///
/// Returns how many orders this pass closed.
pub async fn expire_unpaid_maker_bonds(
    pool: &Pool<Sqlite>,
    now: i64,
) -> Result<usize, MostroError> {
    let timeout = Settings::get_bond()
        .map(|cfg| cfg.maker_bond_payment_timeout_seconds)
        .unwrap_or_else(|| {
            crate::config::types::AntiAbuseBondSettings::default()
                .maker_bond_payment_timeout_seconds
        });
    let cutoff = now.saturating_sub(i64::try_from(timeout).unwrap_or(i64::MAX));

    let overdue = sqlx::query_as::<_, (Uuid,)>(
        "SELECT id FROM orders WHERE status = ? AND created_at <= ? ORDER BY created_at ASC",
    )
    .bind(Status::WaitingMakerBond.to_string())
    .bind(cutoff)
    .fetch_all(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    let mut closed = 0;
    for (order_id,) in overdue {
        match close_unpublished_maker_order(pool, order_id, Status::Expired, Action::Canceled, None)
            .await
        {
            Ok(true) => {
                info!(%order_id, "maker bond unpaid past the deadline; order expired");
                closed += 1;
            }
            Ok(false) => {}
            Err(e) => {
                warn!(%order_id, "expire_unpaid_maker_bonds: close failed, retrying next pass: {e}")
            }
        }
    }

    let stranded = sqlx::query_as::<_, Bond>(
        "SELECT b.* FROM bonds b JOIN orders o ON o.id = b.order_id \
         WHERE b.role = ? AND b.state = ? AND b.parent_bond_id IS NULL \
         AND o.status IN (?, ?, ?)",
    )
    .bind(BondRole::Maker.to_string())
    .bind(BondState::Requested.to_string())
    .bind(UNPUBLISHED_CLOSE_STATUSES[0].to_string())
    .bind(UNPUBLISHED_CLOSE_STATUSES[1].to_string())
    .bind(UNPUBLISHED_CLOSE_STATUSES[2].to_string())
    .fetch_all(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    for bond in stranded.iter() {
        if let Err(e) = release_bond(pool, bond).await {
            warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "expire_unpaid_maker_bonds: stranded bond release failed, retrying next pass: {e}"
            );
        }
    }
    Ok(closed)
}

/// Take off the book every order whose maker bond LND canceled
/// ([`close_book_of_released_maker_bonds`](super::db::close_book_of_released_maker_bonds)).
/// Takes refuse it from now on and the regular expiry job ends it on its next
/// tick. Best-effort: the maker-bond guardian repeats it every pass.
pub async fn close_book_of_released_maker_bonds_or_warn(
    pool: &Pool<Sqlite>,
    context: &'static str,
) {
    match super::db::close_book_of_released_maker_bonds(pool, Utc::now().timestamp()).await {
        Ok(closed) => {
            for order_id in closed {
                warn!(
                    order_id = %order_id,
                    "{context}: order leaves the book — LND canceled its maker bond"
                );
            }
        }
        Err(e) => {
            warn!("{context}: could not close the orders left without a maker bond: {e}")
        }
    }
}

/// Subscriber callback for `InvoiceState::Canceled`: bond never locked
/// (taker abandoned the invoice, LND auto-canceled on expiration, or
/// the bond was cancelled by `release_bond` because another concurrent
/// taker locked first), or LND canceled a locked one.
///
/// Marks the bond `Released`. Under Phase 1.5, if no other active bond
/// remains on the order and the order is in `WaitingTakerBond`, the
/// status flips back to `Pending` and is republished so the orderbook
/// reflects the empty-bond state. If other bonds are still racing,
/// the order stays in `WaitingTakerBond` (its NIP-69 wire bucket
/// remains `pending` either way).
async fn on_bond_invoice_canceled(hash: &str, pool: &Pool<Sqlite>) -> Result<(), MostroError> {
    let bond = match find_bond_by_hash(pool, hash).await? {
        Some(b) => b,
        None => return Ok(()),
    };

    // A terminal bond has nothing left to release. A `PendingSettle` one
    // belongs to the settle retry (`slash::retry_pending_settles`): it
    // sees the canceled invoice on its next tick, releases the row with
    // the slash metadata cleared and reports the slash as lost.
    if BondState::from_str(&bond.state)
        .map(|s| s.is_terminal() || s == BondState::PendingSettle)
        .unwrap_or(false)
    {
        return Ok(());
    }

    let mut updated = bond.clone();
    updated.state = BondState::Released.to_string();
    updated.released_at = Some(Utc::now().timestamp());
    updated
        .update(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    info!(
        "Bond {} marked Released after LND cancel (order {})",
        bond.id, bond.order_id
    );

    // Phase 1.5: if this was the last active bond on the order and the
    // order is parked at `WaitingTakerBond`, flip it back to `Pending`
    // and republish so the orderbook reflects "no taker mid-bond".
    // Other active bonds (e.g. a Locked winner mid-resume, or a fresh
    // concurrent taker) keep the order at `WaitingTakerBond` — their
    // own paths own the next transition. Errors are warn-logged but
    // do not propagate: the bond is already marked Released, which is
    // the load-bearing invariant of this callback.
    if let Err(e) = maybe_drop_waiting_taker_bond(pool, bond.order_id).await {
        warn!(
            order_id = %bond.order_id,
            "on_bond_invoice_canceled: failed to flip status back to Pending: {}", e
        );
    }

    // #942: the maker-side twin. An unpaid maker bond invoice that LND
    // canceled (its expiry passed) ends the unpublished order with it;
    // otherwise the order sat in `WaitingMakerBond` until its own expiry.
    if bond.role == BondRole::Maker.to_string() {
        if let Err(e) = close_unpublished_maker_order(
            pool,
            bond.order_id,
            Status::Expired,
            Action::Canceled,
            None,
        )
        .await
        {
            warn!(
                order_id = %bond.order_id,
                "on_bond_invoice_canceled: failed to close the unpublished order: {}", e
            );
        }
        // #1190: a locked bond already had its order, or a remainder of its
        // range, in the book.
        close_book_of_released_maker_bonds_or_warn(pool, "on_bond_invoice_canceled").await;
    }
    Ok(())
}

/// Atomically transition `order_id` from `WaitingTakerBond` back to
/// `Pending` **iff** no active taker bond remains on it. Returns `true`
/// when the transition was applied, `false` when it was a no-op.
///
/// This is the load-bearing, side-effect-free core of
/// [`maybe_drop_waiting_taker_bond`] (the latter adds the NIP-33
/// republish, which needs process-wide keys). Splitting it out lets the
/// CAS semantics be unit-tested directly instead of via an inlined SQL
/// copy that could drift from production.
///
/// Race-free: the status check, active-bond check, and status update
/// run in a single conditional `UPDATE … WHERE … AND NOT EXISTS (…)`
/// statement. A concurrent `on_bond_invoice_accepted` that flips a
/// bond to `Locked` between our last check and the write would make
/// the `NOT EXISTS` clause false → `rows_affected == 0` → we skip
/// the republish. Likewise a concurrent transition out of
/// `WaitingTakerBond` (winner promotes to `WaitingPayment`, maker
/// cancels, etc.) is caught by the `status = 'waiting-taker-bond'`
/// predicate.
///
/// Phase 5: the active-bond check is scoped to `role = 'taker'`. Under
/// `apply_to = both` the order carries a `Locked` *maker* bond for the
/// whole trade; counting it here would make `NOT EXISTS` permanently
/// false, so a `WaitingTakerBond` order whose last taker bond was just
/// cancelled would never drop back to `Pending`. The drop-to-Pending
/// decision depends solely on whether any *taker* is still racing.
pub(crate) async fn drop_waiting_taker_bond_to_pending(
    pool: &Pool<Sqlite>,
    order_id: Uuid,
) -> Result<bool, MostroError> {
    let cas = sqlx::query(
        "UPDATE orders SET status = ? \
         WHERE id = ? AND status = ? \
           AND NOT EXISTS ( \
             SELECT 1 FROM bonds \
             WHERE order_id = ? AND state IN (?, ?) AND role = ? \
           )",
    )
    .bind(Status::Pending.to_string())
    .bind(order_id)
    .bind(Status::WaitingTakerBond.to_string())
    .bind(order_id)
    .bind(BondState::Requested.to_string())
    .bind(BondState::Locked.to_string())
    .bind(BondRole::Taker.to_string())
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(cas.rows_affected() == 1)
}

/// If `order_id` is currently in `Status::WaitingTakerBond` and has no
/// remaining active taker bond, transition it back to `Status::Pending`
/// and republish the NIP-33 event. No-op otherwise.
///
/// Used by `on_bond_invoice_canceled` (when LND cancels the only
/// outstanding bond's hold invoice) and by the taker self-cancel path
/// in `cancel.rs` (when the sender was the last bonded taker). Both
/// call sites need the same "drop back to Pending if empty" logic;
/// extracting it keeps them consistent. The CAS itself lives in
/// [`drop_waiting_taker_bond_to_pending`]; this wrapper adds the
/// NIP-33 republish.
pub(crate) async fn maybe_drop_waiting_taker_bond(
    pool: &Pool<Sqlite>,
    order_id: Uuid,
) -> Result<(), MostroError> {
    if !drop_waiting_taker_bond_to_pending(pool, order_id).await? {
        // Either the order is no longer in `WaitingTakerBond`
        // (winner / maker-cancel / admin already moved it on), or a
        // concurrent taker bond is still racing. Either way we have no
        // status transition to publish.
        return Ok(());
    }

    // We won the transition. Republish the NIP-33 event so the
    // orderbook reflects the new status. `update_order_event` re-reads
    // the current row state via the supplied `&Order`, so we fetch a
    // fresh snapshot first to avoid sending tags built from data that
    // changed mid-flight under us. Errors are non-fatal: the DB is
    // already at `Pending`, and the next genuine transition will
    // refresh the published event.
    let fresh = match Order::by_id(pool, order_id)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?
    {
        Some(o) => o,
        None => return Ok(()),
    };
    let my_keys = get_keys()?;
    match crate::util::update_order_event(my_keys, Status::Pending, &fresh).await {
        Ok(updated) => {
            if let Err(e) = sqlx::query("UPDATE orders SET event_id = ? WHERE id = ?")
                .bind(&updated.event_id)
                .bind(order_id)
                .execute(pool)
                .await
            {
                warn!(
                    order_id = %order_id,
                    "maybe_drop_waiting_taker_bond: failed to persist event_id after Pending republish: {}", e
                );
            }
        }
        Err(e) => {
            warn!(
                order_id = %order_id,
                "maybe_drop_waiting_taker_bond: Pending republish failed: {}", e
            );
        }
    }
    info!(
        "Order {} dropped back to Pending after last bond released",
        order_id
    );
    Ok(())
}

/// Whether an LND lookup that found an accepted hold-invoice HTLC must
/// block the stranded-taker sweep from releasing a still-`Requested`
/// bond row. `Some(expiry_height)` means LND already accepted an HTLC
/// ([`LndConnector::get_hold_invoice_expiry_height`]); cancelling then
/// would refund the payer before the subscriber can promote the row to
/// `Locked`.
pub(crate) fn accepted_htlc_blocks_stale_release(accepted_expiry_height: Option<u32>) -> bool {
    accepted_expiry_height.is_some()
}

/// LND lookup the stranded-taker sweep needs before cancelling a still-
/// `Requested` bond: whether an accepted HTLC already backs the hold
/// invoice. Mirrors [`crate::app::cancel::CancelLightning`] so tests can
/// pass a stub instead of a live [`LndConnector`].
pub trait HoldInvoiceProbe {
    fn get_hold_invoice_expiry_height<'a>(
        &'a mut self,
        hash: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<u32>, MostroError>> + Send + 'a>>;

    /// Attach a fresh LND subscriber to the bond hold invoice `hash`
    /// (hex). `SubscribeSingleInvoice` replays the current state, so an
    /// already-accepted HTLC reaches [`on_bond_invoice_accepted`].
    fn rearm_subscriber<'a>(
        &'a mut self,
        hash: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), MostroError>> + Send + 'a>>;
}

impl HoldInvoiceProbe for LndConnector {
    fn get_hold_invoice_expiry_height<'a>(
        &'a mut self,
        hash: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<u32>, MostroError>> + Send + 'a>> {
        Box::pin(async move { LndConnector::get_hold_invoice_expiry_height(self, hash).await })
    }

    fn rearm_subscriber<'a>(
        &'a mut self,
        hash: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), MostroError>> + Send + 'a>> {
        Box::pin(async move {
            let bytes = Vec::<u8>::from_hex(hash).map_err(|e| {
                MostroInternalErr(ServiceError::UnexpectedError(format!(
                    "malformed bond hash {hash}: {e}"
                )))
            })?;
            bond_invoice_subscribe(bytes, None).await
        })
    }
}

/// Probe that always reports no accepted HTLC. Unit tests that exercise
/// the hashless bail-early release path never open LND; this keeps the
/// sweep callable without a connector.
#[cfg(test)]
pub(crate) struct NoAcceptedHtlc;

#[cfg(test)]
impl HoldInvoiceProbe for NoAcceptedHtlc {
    fn get_hold_invoice_expiry_height<'a>(
        &'a mut self,
        _hash: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<u32>, MostroError>> + Send + 'a>> {
        Box::pin(async move { Ok(None) })
    }

    fn rearm_subscriber<'a>(
        &'a mut self,
        _hash: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), MostroError>> + Send + 'a>> {
        Box::pin(async move { Ok(()) })
    }
}

#[cfg(test)]
impl CancelLightning for NoAcceptedHtlc {
    fn cancel_hold_invoice<'a>(
        &'a mut self,
        _hash: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), MostroError>> + Send + 'a>> {
        Box::pin(async move { Ok(()) })
    }

    fn lookup_invoice_state<'a>(
        &'a mut self,
        _hash: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<InvoiceState>, MostroError>> + Send + 'a>> {
        Box::pin(async move { Ok(None) })
    }
}

/// Scheduler sweep (issue #927 part 2): bound the taker-bond window
/// independently of the LND cancel callback.
///
/// Ideal path: LND cancels the bond hold invoice at
/// `hold_invoice_expiration_window` (#990 / #999) and drives
/// `on_bond_invoice_canceled` → [`maybe_drop_waiting_taker_bond`]. This
/// sweep is the belt-and-braces path when that signal is missed: it
/// releases `Requested` taker bonds older than the window plus a grace
/// margin and drops the order back to `Pending`. Safe to run
/// redundantly with the LND path: every step no-ops when the order or
/// bond has already moved on.
///
/// Before cancelling, the sweep asks LND whether the invoice already has
/// an accepted HTLC. `Some(_)` means payment landed but
/// [`on_bond_invoice_accepted`] has not locked the row yet (common at
/// startup after `resubscribe_active_bonds`); the release is skipped so
/// the subscriber can promote the bond. Cancel only when the lookup
/// returns `None`.
pub async fn reconcile_stranded_taker_bonds(pool: &Pool<Sqlite>) {
    // Margin past `hold_invoice_expiration_window` before a `Requested`
    // bond counts as stale. Invoice expiry and the scheduler clock are
    // not synchronized; the LND accepted-HTLC probe (and the state CAS
    // once the lock has committed) keep a concurrent payment from being
    // cancelled.
    const STALE_GRACE_SECONDS: i64 = 60;
    let window = Settings::get_ln().hold_invoice_expiration_window as i64;
    let stale_cutoff = Utc::now().timestamp() - window - STALE_GRACE_SECONDS;

    // Cheap pre-check so an idle node never opens LND just to find nothing.
    match super::db::find_stale_waiting_taker_bond_orders(pool, stale_cutoff).await {
        Ok(orders) if orders.is_empty() => return,
        Ok(_) => {}
        Err(e) => {
            warn!("reconcile_taker_bonds: scan for stranded WaitingTakerBond orders failed: {e}");
            return;
        }
    }
    let mut ln = match LndConnector::new().await {
        Ok(l) => l,
        Err(e) => {
            warn!("reconcile_taker_bonds: cannot connect to LND to probe/cancel stale bonds: {e}");
            return;
        }
    };
    reconcile_stranded_taker_bonds_at_with(pool, stale_cutoff, &mut ln).await;
}

/// Testable core of [`reconcile_stranded_taker_bonds`]: the cutoff is
/// injected so tests don't depend on global LN settings. Uses
/// [`NoAcceptedHtlc`] — call [`reconcile_stranded_taker_bonds_at_with`]
/// when the probe outcome matters.
#[cfg(test)]
pub(crate) async fn reconcile_stranded_taker_bonds_at(pool: &Pool<Sqlite>, stale_cutoff: i64) {
    reconcile_stranded_taker_bonds_at_with(pool, stale_cutoff, &mut NoAcceptedHtlc).await;
}

/// Like [`reconcile_stranded_taker_bonds_at`], with an injectable LND
/// seam: [`HoldInvoiceProbe`] for the accepted-HTLC guard and
/// [`CancelLightning`] for the release.
pub(crate) async fn reconcile_stranded_taker_bonds_at_with<
    P: HoldInvoiceProbe + CancelLightning + Send,
>(
    pool: &Pool<Sqlite>,
    stale_cutoff: i64,
    probe: &mut P,
) {
    let stale = match super::db::find_stale_waiting_taker_bond_orders(pool, stale_cutoff).await {
        Ok(orders) => orders,
        Err(e) => {
            warn!("reconcile_taker_bonds: scan for stranded WaitingTakerBond orders failed: {e}");
            return;
        }
    };
    for order in stale {
        sweep_stranded_taker_bond_order(pool, order.id, stale_cutoff, probe).await;
    }
}

/// Per-order sweep step of [`reconcile_stranded_taker_bonds_at`].
///
/// Re-checks each bond's state and age at action time. The finder's
/// exclusions only hold at SELECT time, and a `WaitingTakerBond` order
/// is still takeable — so between the scan and this point a concurrent
/// take can add a fresh `Requested` bond, or one can lock. Releasing
/// either would cancel a live hold invoice (in the locked case: refund
/// the winner's bond mid-promotion). Only bonds matching the finder's
/// own stale predicate — `Requested`, taker role, created before the
/// cutoff — are released; anything fresher is skipped here and makes
/// `maybe_drop_waiting_taker_bond`'s CAS no-op below.
///
/// A stale `Requested` row can still back an **accepted** HTLC that the
/// daemon has not locked yet (payment while mostrod was down, or a
/// delayed `Accepted` callback after resubscribe). The CAS in
/// [`release_bond_if_state`] only helps once the lock `UPDATE` has
/// committed; before that the sweep probes LND and skips cancel when an
/// accepted HTLC is present. It also re-arms the bond subscriber: the
/// one attached at startup returns on its first stream error, and
/// without a live subscriber nothing would ever lock the row.
/// `SubscribeSingleInvoice` replays the current state, and a duplicate
/// `Accepted` is absorbed by the lock and promotion CAS guards. A lookup
/// that fails because LND does not know the invoice falls through to the
/// release; any other lookup failure skips the bond until the next tick.
/// When the row is already `Locked`, the CAS miss skips cancel so the
/// winner is not refunded. Exit paths use [`release_bond`], which
/// retries from the fresh state. A transient LND failure during the
/// cancel rolls the claim back and the next tick retries.
async fn sweep_stranded_taker_bond_order<P: HoldInvoiceProbe + CancelLightning + Send>(
    pool: &Pool<Sqlite>,
    order_id: Uuid,
    stale_cutoff: i64,
    probe: &mut P,
) {
    match find_active_bonds_for_order(pool, order_id).await {
        Ok(bonds) => {
            let taker_role = BondRole::Taker.to_string();
            let requested = BondState::Requested.to_string();
            for bond in bonds.iter().filter(|b| {
                b.role == taker_role && b.state == requested && b.created_at < stale_cutoff
            }) {
                if let Some(hash) = bond.hash.as_deref() {
                    match probe.get_hold_invoice_expiry_height(hash).await {
                        Ok(height) if accepted_htlc_blocks_stale_release(height) => {
                            info!(
                                bond_id = %bond.id,
                                order_id = %order_id,
                                "reconcile_taker_bonds: stale Requested bond has an accepted HTLC; re-arming subscriber"
                            );
                            if let Err(e) = probe.rearm_subscriber(hash).await {
                                warn!(
                                    bond_id = %bond.id,
                                    order_id = %order_id,
                                    "reconcile_taker_bonds: re-arming bond subscriber failed: {e}"
                                );
                            }
                            continue;
                        }
                        Ok(_) => {}
                        // LND has no such invoice: nothing to protect.
                        Err(e) if classify_cancel_error(&e) == CancelOutcome::AlreadyDone => {}
                        Err(e) => {
                            // Fail closed: do not cancel if we cannot tell
                            // whether an accepted HTLC is still held.
                            warn!(
                                bond_id = %bond.id,
                                order_id = %order_id,
                                "reconcile_taker_bonds: hold-invoice probe failed; skipping release: {e}"
                            );
                            continue;
                        }
                    }
                }
                if let Err(e) = release_bond_if_state_with(pool, bond, probe).await {
                    warn!(
                        bond_id = %bond.id,
                        order_id = %order_id,
                        "reconcile_taker_bonds: could not release stale taker bond: {e}"
                    );
                }
            }
        }
        Err(e) => {
            warn!(
                order_id = %order_id,
                "reconcile_taker_bonds: bond lookup failed: {e}"
            );
            return;
        }
    }
    // Republishes from a fresh DB read, so the orderbook gets correct
    // tags — not the taker-mutated in-memory struct the
    // `WaitingTakerBond` event was built from at take-time.
    if let Err(e) = maybe_drop_waiting_taker_bond(pool, order_id).await {
        warn!(
            order_id = %order_id,
            "reconcile_taker_bonds: drop back to Pending failed: {e}"
        );
    }
}

/// Resume the take flow after the winning bond locks.
///
/// The take handler deferred the trade hold-invoice step under
/// concurrent bonds; the winning bond's `taker_*` columns have just
/// been promoted onto the order by `promote_taker_context_to_order`,
/// so the order now has its `buyer_pubkey` / `seller_pubkey` /
/// `buyer_invoice` / per-take pricing in place and we can drive the
/// trade flow exactly as the legacy path would have.
async fn resume_take_after_bond(
    pool: &Pool<Sqlite>,
    mut order: Order,
    my_keys: &Keys,
    request_id: Option<u64>,
) -> Result<(), MostroError> {
    let kind = order.get_order_kind().map_err(MostroInternalErr)?;
    let buyer_pubkey = order.get_buyer_pubkey().map_err(MostroInternalErr)?;
    let seller_pubkey = order.get_seller_pubkey().map_err(MostroInternalErr)?;

    match kind {
        // Buy order → taker = seller, no buyer-invoice required up front:
        // mirror the post-take path in take_buy_action.
        mostro_core::order::Kind::Buy => {
            show_hold_invoice(
                my_keys,
                None,
                &buyer_pubkey,
                &seller_pubkey,
                order,
                request_id,
                HoldInvoiceOrigin::Take,
            )
            .await
        }
        // Sell order → taker = buyer. If the buyer included an invoice in
        // the take message we already persisted it on `order.buyer_invoice`;
        // otherwise we ask for one. This mirrors take_sell_action.
        mostro_core::order::Kind::Sell => {
            if order.buyer_invoice.is_some() {
                let payment_request = order.buyer_invoice.clone();
                show_hold_invoice(
                    my_keys,
                    payment_request,
                    &buyer_pubkey,
                    &seller_pubkey,
                    order,
                    request_id,
                    HoldInvoiceOrigin::Take,
                )
                .await
            } else {
                set_waiting_invoice_status(&mut order, buyer_pubkey, request_id)
                    .await
                    .map_err(|_| MostroInternalErr(ServiceError::UpdateOrderStatusError))?;
                let order_updated =
                    crate::util::update_order_event(my_keys, Status::WaitingBuyerInvoice, &order)
                        .await
                        .map_err(|e| MostroInternalErr(ServiceError::NostrError(e.to_string())))?;
                // Compare-and-swap, as in the unbonded take: bail if the order
                // left the pre-trade statuses (e.g. a maker cancel committed)
                // or its take window closed since the bond locked.
                let won =
                    crate::db::cas_complete_pretrade_take(pool, &order_updated, false).await?;
                if !won {
                    crate::util::republish_winning_state_after_cas_miss_for(
                        pool,
                        my_keys,
                        order_updated.id,
                        crate::nip33::OrderPublication::Take,
                    )
                    .await;
                    return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::bond::types::BondRole;
    use crate::lightning::lookup_invoice_error;
    use fedimint_tonic_lnd::tonic::Status as Status_;
    use sqlx::sqlite::SqlitePoolOptions;

    /// #990: the taker's bond invoice must stop being payable when the
    /// window the info event advertises closes, not after LND's 24 h
    /// default. LND then cancels it and `on_bond_invoice_canceled` ends the
    /// take, as the bond code expects.
    #[test]
    fn taker_bond_invoice_expires_with_the_advertised_window() {
        // Arrange
        let ln = crate::config::types::LightningSettings {
            hold_invoice_expiration_window: 300,
            ..Default::default()
        };

        // Act
        let expiry = taker_bond_invoice_expiry(&ln);

        // Assert
        assert_eq!(expiry, Some(300));
    }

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
        // dev_fee columns were added by a later migration but
        // `Order::by_id` SELECTs them. Apply each ALTER as a separate
        // statement (sqlx::query treats the whole string as one).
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

    async fn insert_order(pool: &Pool<Sqlite>, id: Uuid) {
        sqlx::query(
            r#"INSERT INTO orders (
                id, kind, event_id, status, premium, payment_method,
                amount, fiat_code, fiat_amount, created_at, expires_at
            ) VALUES (?, 'buy', ?, 'pending', 0, 'ln', 1000, 'USD', 10, 0, 0)"#,
        )
        .bind(id)
        .bind(id.simple().to_string())
        .execute(pool)
        .await
        .expect("insert order");
    }

    fn make_bond(order_id: Uuid, state: BondState) -> Bond {
        let mut b = Bond::new_requested(order_id, "a".repeat(64), BondRole::Taker, 1_500);
        b.state = state.to_string();
        b.hash = Some("c".repeat(64));
        b
    }

    /// Mirror of the production taker first-to-lock-wins CAS in
    /// `on_bond_invoice_accepted` (including the `role = 'taker'` filter on
    /// the `NOT EXISTS` guard). Returns `rows_affected`. Kept in lockstep
    /// with the real query so the race tests verify the actual semantics.
    async fn try_lock(pool: &Pool<Sqlite>, bond: &Bond) -> u64 {
        sqlx::query(
            "UPDATE bonds SET state = ?, locked_at = ? \
             WHERE id = ? AND state = ? \
               AND NOT EXISTS ( \
                 SELECT 1 FROM bonds b2 \
                 WHERE b2.order_id = ? AND b2.state = ? AND b2.role = ? AND b2.id != ? \
               )",
        )
        .bind(BondState::Locked.to_string())
        .bind(Utc::now().timestamp())
        .bind(bond.id)
        .bind(BondState::Requested.to_string())
        .bind(bond.order_id)
        .bind(BondState::Locked.to_string())
        .bind(BondRole::Taker.to_string())
        .bind(bond.id)
        .execute(pool)
        .await
        .unwrap()
        .rows_affected()
    }

    #[tokio::test]
    async fn release_bond_is_idempotent_for_terminal_states() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let bond = create_bond(&pool, make_bond(order_id, BondState::Released))
            .await
            .unwrap();

        // No LND, no panic: idempotent on terminal states.
        release_bond(&pool, &bond).await.unwrap();

        let after = find_bond_by_hash(&pool, &"c".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state, "released");
        assert_eq!(after.released_at, bond.released_at);
    }

    #[tokio::test]
    async fn release_bonds_for_order_runs_regardless_of_feature_flag() {
        // No `[anti_abuse_bond]` block in test settings → feature off.
        // Even so, an outstanding bond row from a prior enabled period
        // MUST still be released; otherwise an operator who toggles the
        // feature off strands taker funds in LND.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        // Use a hash-less Requested bond so release_bond skips LND in
        // the unit-test harness (no Lightning settings configured).
        let mut bond = make_bond(order_id, BondState::Requested);
        bond.hash = None;
        create_bond(&pool, bond).await.unwrap();

        release_bonds_for_order(&pool, order_id).await.unwrap();

        let active = find_active_bonds_for_order(&pool, order_id).await.unwrap();
        assert!(
            active.is_empty(),
            "bond must be released even with feature disabled"
        );
    }

    #[tokio::test]
    async fn release_bond_without_hash_marks_released() {
        // A `Requested` bond with no hash yet (e.g. failure between
        // `new_requested` and `create_hold_invoice`) must still be
        // releasable: the row transitions to `Released` and no LND call
        // is attempted.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let mut bond = make_bond(order_id, BondState::Requested);
        bond.hash = None;
        let bond = create_bond(&pool, bond).await.unwrap();

        release_bond(&pool, &bond).await.unwrap();

        let active = find_active_bonds_for_order(&pool, order_id).await.unwrap();
        assert!(active.is_empty(), "bond should no longer be active");
    }

    #[test]
    fn taker_bond_required_is_false_without_config() {
        // No global config initialized in unit tests → gate must be off.
        // Guarantees that all bond touchpoints are inert in the absence
        // of an `[anti_abuse_bond]` block.
        assert!(!taker_bond_required());
    }

    #[test]
    fn maker_bond_required_is_false_without_config() {
        // Phase 5: same inertness guarantee for the maker gate. With no
        // `[anti_abuse_bond]` block, `publish_order` must never park an
        // order at `WaitingMakerBond` or request a maker bond.
        assert!(!maker_bond_required());
    }

    #[test]
    fn locked_maker_bond_does_not_commit_the_trade() {
        // Phase 5 (load-bearing): under `apply_to = both` every published
        // order already carries a `Locked` maker bond. The take handlers'
        // committed-trade gate must NOT count it — otherwise the first
        // taker is wrongly rejected with `PendingOrderExists` on every
        // bond-enabled order. Only a `Locked` *taker* bond commits the
        // trade (first-to-lock-wins, §6.5).
        let order_id = Uuid::new_v4();
        let mut maker = Bond::new_requested(order_id, "a".repeat(64), BondRole::Maker, 1_000);
        maker.state = BondState::Locked.to_string();
        // A still-racing taker bond (Requested) must also not commit.
        let taker_requested = Bond::new_requested(order_id, "b".repeat(64), BondRole::Taker, 1_000);

        assert!(
            !trade_committed_by_locked_taker_bond(&[maker.clone(), taker_requested.clone()]),
            "a Locked maker bond + a Requested taker bond must not commit the trade"
        );

        // Once a taker bond reaches Locked, the trade IS committed.
        let mut taker_locked = taker_requested;
        taker_locked.state = BondState::Locked.to_string();
        assert!(
            trade_committed_by_locked_taker_bond(&[maker, taker_locked]),
            "a Locked taker bond commits the trade"
        );
    }

    #[test]
    fn empty_bond_set_does_not_commit_the_trade() {
        // Defensive: the no-bonds case (feature just enabled, or all
        // bonds released) must read as "not committed" so takes proceed.
        assert!(!trade_committed_by_locked_taker_bond(&[]));
    }

    #[tokio::test]
    async fn maker_bond_lock_is_singleton_and_idempotent() {
        // Phase 5: the maker bond is a singleton, so `on_maker_bond_accepted`
        // uses a plain `Requested → Locked` CAS (no concurrent-bonds
        // `NOT EXISTS` guard). The first firing locks it; a duplicate
        // firing (LND redelivery / restart resubscriber) affects zero
        // rows because the row is no longer `Requested`, and the bond
        // stays `Locked` exactly once.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        let mut bond = Bond::new_requested(order_id, "d".repeat(64), BondRole::Maker, 1_000);
        bond.hash = Some("e".repeat(64));
        let bond = create_bond(&pool, bond).await.unwrap();

        async fn try_lock(pool: &Pool<Sqlite>, bond: &Bond) -> u64 {
            sqlx::query("UPDATE bonds SET state = ?, locked_at = ? WHERE id = ? AND state = ?")
                .bind(BondState::Locked.to_string())
                .bind(Utc::now().timestamp())
                .bind(bond.id)
                .bind(BondState::Requested.to_string())
                .execute(pool)
                .await
                .unwrap()
                .rows_affected()
        }

        assert_eq!(try_lock(&pool, &bond).await, 1, "first lock wins");
        assert_eq!(
            try_lock(&pool, &bond).await,
            0,
            "duplicate firing is a no-op"
        );

        let after = find_bond_by_hash(&pool, &"e".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state, BondState::Locked.to_string());
        assert_eq!(after.role, BondRole::Maker.to_string());
    }

    #[tokio::test]
    async fn maker_bond_lock_does_not_touch_other_bonds() {
        // The maker lock CAS is keyed by `id`, so it must flip only the
        // maker row even when an unrelated bond row exists on the same
        // order. Guards against a future refactor accidentally widening
        // the predicate.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        let mut maker = Bond::new_requested(order_id, "d".repeat(64), BondRole::Maker, 1_000);
        maker.hash = Some("e".repeat(64));
        let maker = create_bond(&pool, maker).await.unwrap();

        let mut other = Bond::new_requested(order_id, "f".repeat(64), BondRole::Taker, 1_000);
        other.hash = Some("0".repeat(64));
        let other = create_bond(&pool, other).await.unwrap();

        sqlx::query("UPDATE bonds SET state = ?, locked_at = ? WHERE id = ? AND state = ?")
            .bind(BondState::Locked.to_string())
            .bind(Utc::now().timestamp())
            .bind(maker.id)
            .bind(BondState::Requested.to_string())
            .execute(&pool)
            .await
            .unwrap();

        let other_after = find_bond_by_hash(&pool, &"0".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            other_after.state,
            BondState::Requested.to_string(),
            "unrelated bond must stay Requested"
        );
        assert_eq!(other_after.id, other.id);
    }

    #[tokio::test]
    async fn lock_race_guard_admits_only_one_winner() {
        // With bonds A and B both Requested on the same order, the
        // first conditional UPDATE that runs flips A to Locked; the
        // second UPDATE for B sees the `NOT EXISTS … Locked` guard
        // fail and affects zero rows. This is the concurrent-bonds
        // chokepoint: exactly one bond per order may transition to
        // Locked.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        let mut a = make_bond(order_id, BondState::Requested);
        a.hash = Some("a".repeat(64));
        a.pubkey = "a".repeat(64);
        let bond_a = create_bond(&pool, a).await.unwrap();

        let mut b = make_bond(order_id, BondState::Requested);
        b.hash = Some("b".repeat(64));
        b.pubkey = "b".repeat(64);
        let bond_b = create_bond(&pool, b).await.unwrap();

        // A goes first and wins.
        assert_eq!(try_lock(&pool, &bond_a).await, 1);
        // B's UPDATE sees A already Locked → guarded out.
        assert_eq!(try_lock(&pool, &bond_b).await, 0);

        let active = find_active_bonds_for_order(&pool, order_id).await.unwrap();
        let states: Vec<_> = active.iter().map(|b| (b.id, b.state.clone())).collect();
        assert!(states
            .iter()
            .any(|(id, s)| *id == bond_a.id && s == &BondState::Locked.to_string()));
        assert!(states
            .iter()
            .any(|(id, s)| *id == bond_b.id && s == &BondState::Requested.to_string()));
    }

    #[tokio::test]
    async fn locked_maker_bond_does_not_block_taker_lock_race() {
        // Phase 5 regression (apply_to = both): a `Locked` maker bond is
        // present on every published order. The taker first-to-lock-wins
        // CAS must IGNORE it (its `NOT EXISTS` guard is scoped to
        // `role = 'taker'`), so the first taker to pay still wins. Without
        // the role filter the maker bond would satisfy the guard, the
        // taker's UPDATE would affect zero rows, and every taker would be
        // wrongly rejected as a race loser.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        // Maker bond already Locked (the steady state after publication).
        let mut maker = Bond::new_requested(order_id, "m".repeat(64), BondRole::Maker, 1_000);
        maker.state = BondState::Locked.to_string();
        maker.hash = Some("d".repeat(64));
        let maker = create_bond(&pool, maker).await.unwrap();

        // A taker now pays their bond.
        let mut taker = make_bond(order_id, BondState::Requested);
        taker.pubkey = "t".repeat(64);
        taker.hash = Some("e".repeat(64));
        let taker = create_bond(&pool, taker).await.unwrap();

        assert_eq!(
            try_lock(&pool, &taker).await,
            1,
            "taker must win the lock race despite the Locked maker bond"
        );

        // Maker bond untouched; taker bond now Locked.
        let maker_after = find_bond_by_hash(&pool, &"d".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(maker_after.id, maker.id);
        assert_eq!(maker_after.state, BondState::Locked.to_string());
        let taker_after = find_bond_by_hash(&pool, &"e".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(taker_after.id, taker.id);
        assert_eq!(taker_after.state, BondState::Locked.to_string());
    }

    #[tokio::test]
    async fn maybe_drop_waiting_taker_bond_ignores_locked_maker_bond() {
        // Phase 5 regression (apply_to = both): when the last taker bond is
        // cancelled, the order must drop from `WaitingTakerBond` back to
        // `Pending` even though the maker's `Locked` bond is still on the
        // order. The CAS's active-bond check is scoped to `role = 'taker'`,
        // so the lingering maker bond does not pin the order in
        // `WaitingTakerBond`. Exercises the real CAS helper
        // (`drop_waiting_taker_bond_to_pending`) — not an inlined SQL copy
        // — so the test tracks production semantics.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(Status::WaitingTakerBond.to_string())
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();

        // Only a Locked maker bond remains (the taker bond was already
        // released by the caller before maybe_drop runs).
        let mut maker = Bond::new_requested(order_id, "m".repeat(64), BondRole::Maker, 1_000);
        maker.state = BondState::Locked.to_string();
        maker.hash = Some("d".repeat(64));
        create_bond(&pool, maker).await.unwrap();

        let dropped = drop_waiting_taker_bond_to_pending(&pool, order_id)
            .await
            .unwrap();
        assert!(
            dropped,
            "order must drop to Pending: the Locked maker bond must not count as an active taker bond"
        );

        let status: String = sqlx::query_scalar("SELECT status FROM orders WHERE id = ?")
            .bind(order_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, Status::Pending.to_string());
    }

    #[tokio::test]
    async fn drop_waiting_taker_bond_held_by_active_taker_bond() {
        // Counterpart to the maker-bond test: a still-active *taker* bond
        // (Requested) MUST pin the order in `WaitingTakerBond` — the CAS
        // returns false and the status is unchanged. Confirms the role
        // filter does not over-drop while another taker is still racing.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(Status::WaitingTakerBond.to_string())
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();

        let mut taker = make_bond(order_id, BondState::Requested);
        taker.pubkey = "t".repeat(64);
        taker.hash = Some("e".repeat(64));
        create_bond(&pool, taker).await.unwrap();

        let dropped = drop_waiting_taker_bond_to_pending(&pool, order_id)
            .await
            .unwrap();
        assert!(!dropped, "an active taker bond must keep the order parked");

        let status: String = sqlx::query_scalar("SELECT status FROM orders WHERE id = ?")
            .bind(order_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, Status::WaitingTakerBond.to_string());
    }

    #[tokio::test]
    async fn concurrent_requested_bonds_coexist() {
        // Multiple Requested bonds on the same order coexist — they
        // are not released at retake-time (that was the Phase 1
        // supersede behaviour, now removed). Cancellation of the
        // losers happens at lock-time via on_bond_invoice_accepted.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        for tag in ['a', 'b', 'c'] {
            let mut bond = make_bond(order_id, BondState::Requested);
            bond.pubkey = tag.to_string().repeat(64);
            bond.hash = Some(tag.to_string().repeat(64));
            create_bond(&pool, bond).await.unwrap();
        }

        let active = find_active_bonds_for_order(&pool, order_id).await.unwrap();
        assert_eq!(active.len(), 3);
        assert!(active
            .iter()
            .all(|b| b.state == BondState::Requested.to_string()));
    }

    #[tokio::test]
    async fn maybe_drop_waiting_taker_bond_noop_when_other_bonds_active() {
        // Phase 1.5: dropping the order back to Pending only fires when
        // *no* other active bond remains. With one bond still Requested,
        // the helper must short-circuit before touching the order (so
        // even without Nostr globals it never errors).
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        // Mark order as WaitingTakerBond.
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(Status::WaitingTakerBond.to_string())
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();
        let mut bond = make_bond(order_id, BondState::Requested);
        bond.hash = None;
        create_bond(&pool, bond).await.unwrap();

        maybe_drop_waiting_taker_bond(&pool, order_id)
            .await
            .expect("noop when other bonds active");

        // Status must NOT have flipped — Pending would imply the helper
        // ran the transition path despite the surviving bond.
        let order = Order::by_id(&pool, order_id).await.unwrap().unwrap();
        assert_eq!(order.status, Status::WaitingTakerBond.to_string());
    }

    #[tokio::test]
    async fn maybe_drop_waiting_taker_bond_noop_when_order_not_in_waiting_status() {
        // If the order is somehow not in `WaitingTakerBond` (e.g. Phase 1
        // legacy state, or a parallel path already flipped it), the
        // helper must no-op rather than blindly republish.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await; // inserted as 'pending' by default

        maybe_drop_waiting_taker_bond(&pool, order_id)
            .await
            .expect("noop on non-WaitingTakerBond order");

        let order = Order::by_id(&pool, order_id).await.unwrap().unwrap();
        assert_eq!(order.status, Status::Pending.to_string());
    }

    async fn insert_waiting_taker_bond_order(pool: &Pool<Sqlite>) -> Uuid {
        let id = Uuid::new_v4();
        insert_order(pool, id).await;
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(Status::WaitingTakerBond.to_string())
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        id
    }

    /// Issue #927 part 2: the stale-order finder must select exactly the
    /// orders whose taker-bond window has demonstrably closed — and
    /// nothing else.
    #[tokio::test]
    async fn find_stale_waiting_taker_bond_orders_scopes_to_closed_windows() {
        let pool = setup_pool().await;
        let now = Utc::now().timestamp();
        let stale_cutoff = now - 360;

        // (a) Stale Requested taker bond → returned.
        let stale_requested = insert_waiting_taker_bond_order(&pool).await;
        let mut b = make_bond(stale_requested, BondState::Requested);
        b.created_at = stale_cutoff - 100;
        create_bond(&pool, b).await.unwrap();

        // (b) Fresh Requested taker bond (window still open) → not returned.
        let fresh_requested = insert_waiting_taker_bond_order(&pool).await;
        let mut b = make_bond(fresh_requested, BondState::Requested);
        b.created_at = now;
        create_bond(&pool, b).await.unwrap();

        // (c) Locked taker bond, however old → not returned. The winner's
        // sats are held; `on_bond_invoice_accepted` owns that transition.
        let locked = insert_waiting_taker_bond_order(&pool).await;
        let mut b = make_bond(locked, BondState::Locked);
        b.created_at = stale_cutoff - 100;
        create_bond(&pool, b).await.unwrap();

        // (d) No bond rows at all → returned (pure stranded status).
        let bondless = insert_waiting_taker_bond_order(&pool).await;

        // (e) Stale Requested taker bond + Locked MAKER bond (apply_to =
        // both) → returned: the role filter must ignore the maker bond.
        let with_maker = insert_waiting_taker_bond_order(&pool).await;
        let mut t = make_bond(with_maker, BondState::Requested);
        t.created_at = stale_cutoff - 100;
        create_bond(&pool, t).await.unwrap();
        let mut m = Bond::new_requested(with_maker, "m".repeat(64), BondRole::Maker, 1_000);
        m.state = BondState::Locked.to_string();
        m.created_at = now;
        create_bond(&pool, m).await.unwrap();

        // (f) Pending order with a stale Requested bond → not returned
        // (status filter).
        let pending = Uuid::new_v4();
        insert_order(&pool, pending).await;
        let mut b = make_bond(pending, BondState::Requested);
        b.created_at = stale_cutoff - 100;
        create_bond(&pool, b).await.unwrap();

        let found = super::super::db::find_stale_waiting_taker_bond_orders(&pool, stale_cutoff)
            .await
            .unwrap();
        let ids: std::collections::HashSet<Uuid> = found.iter().map(|o| o.id).collect();
        assert!(ids.contains(&stale_requested), "stale Requested must match");
        assert!(
            ids.contains(&bondless),
            "bondless stranded order must match"
        );
        assert!(
            ids.contains(&with_maker),
            "maker bond must not pin the order"
        );
        assert!(
            !ids.contains(&fresh_requested),
            "open window must not match"
        );
        assert!(!ids.contains(&locked), "Locked taker bond must not match");
        assert!(
            !ids.contains(&pending),
            "non-WaitingTakerBond must not match"
        );
    }

    /// Recording stub for [`HoldInvoiceProbe`] + [`CancelLightning`]:
    /// returns a fixed lookup result (height or error) and counts
    /// lookups, subscriber re-arms and cancels.
    struct StubHoldProbe {
        height: Option<u32>,
        lookup_err: Option<String>,
        calls: std::sync::atomic::AtomicUsize,
        rearms: std::sync::atomic::AtomicUsize,
        cancels: std::sync::atomic::AtomicUsize,
    }

    impl StubHoldProbe {
        fn with_height(height: Option<u32>) -> Self {
            Self {
                height,
                lookup_err: None,
                calls: std::sync::atomic::AtomicUsize::new(0),
                rearms: std::sync::atomic::AtomicUsize::new(0),
                cancels: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn with_lookup_err(msg: &str) -> Self {
            Self {
                lookup_err: Some(msg.to_string()),
                ..Self::with_height(None)
            }
        }

        fn count(counter: &std::sync::atomic::AtomicUsize) -> usize {
            counter.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl HoldInvoiceProbe for StubHoldProbe {
        fn get_hold_invoice_expiry_height<'a>(
            &'a mut self,
            _hash: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Option<u32>, MostroError>> + Send + 'a>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let result = match &self.lookup_err {
                Some(msg) => Err(MostroInternalErr(ServiceError::LnNodeError(msg.clone()))),
                None => Ok(self.height),
            };
            Box::pin(async move { result })
        }

        fn rearm_subscriber<'a>(
            &'a mut self,
            _hash: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<(), MostroError>> + Send + 'a>> {
            self.rearms
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move { Ok(()) })
        }
    }

    impl CancelLightning for StubHoldProbe {
        fn cancel_hold_invoice<'a>(
            &'a mut self,
            _hash: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<(), MostroError>> + Send + 'a>> {
            self.cancels
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move { Ok(()) })
        }

        fn lookup_invoice_state<'a>(
            &'a mut self,
            _hash: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Option<InvoiceState>, MostroError>> + Send + 'a>>
        {
            Box::pin(async move { Ok(None) })
        }
    }

    async fn bond_state(pool: &Pool<Sqlite>, bond_id: Uuid) -> String {
        sqlx::query_scalar("SELECT state FROM bonds WHERE id = ?")
            .bind(bond_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// grunch on #986: an accepted HTLC seen by the sweep must re-arm the
    /// bond subscriber — the startup one may have died on a stream error
    /// and would never deliver the `Accepted` that locks the bond.
    #[tokio::test]
    async fn sweep_rearms_subscriber_for_accepted_htlc() {
        init_test_settings();
        let pool = setup_pool().await;
        let now = Utc::now().timestamp();

        let order_id = insert_waiting_taker_bond_order(&pool).await;
        let mut bond = make_bond(order_id, BondState::Requested);
        bond.created_at = now - 1_000;
        let bond_id = bond.id;
        create_bond(&pool, bond).await.unwrap();

        let mut probe = StubHoldProbe::with_height(Some(800_000));
        sweep_stranded_taker_bond_order(&pool, order_id, now - 360, &mut probe).await;

        assert_eq!(
            StubHoldProbe::count(&probe.rearms),
            1,
            "accepted HTLC must re-arm the subscriber"
        );
        assert_eq!(StubHoldProbe::count(&probe.cancels), 0);
        assert_eq!(
            bond_state(&pool, bond_id).await,
            BondState::Requested.to_string()
        );
    }

    /// grunch on #986: a `NotFound` lookup means LND has no invoice to
    /// protect, so the sweep must release instead of pinning the order.
    #[tokio::test]
    async fn sweep_releases_bond_when_invoice_gone_at_lnd() {
        init_test_settings();
        let pool = setup_pool().await;
        let now = Utc::now().timestamp();

        let order_id = insert_waiting_taker_bond_order(&pool).await;
        let mut bond = make_bond(order_id, BondState::Requested);
        bond.created_at = now - 1_000;
        let bond_id = bond.id;
        create_bond(&pool, bond).await.unwrap();

        let mut probe =
            StubHoldProbe::with_lookup_err("code=NotFound message=there are no existing invoices");
        sweep_stranded_taker_bond_order(&pool, order_id, now - 360, &mut probe).await;

        assert_eq!(StubHoldProbe::count(&probe.rearms), 0);
        assert_eq!(
            bond_state(&pool, bond_id).await,
            BondState::Released.to_string(),
            "invoice unknown to LND must not block the release"
        );
        let order = Order::by_id(&pool, order_id).await.unwrap().unwrap();
        assert_eq!(order.status, Status::Pending.to_string());
    }

    /// A transient lookup failure keeps failing closed: the HTLC state is
    /// unknown, so the bond stays `Requested` for the next tick.
    #[tokio::test]
    async fn sweep_skips_bond_when_probe_unavailable() {
        init_test_settings();
        let pool = setup_pool().await;
        let now = Utc::now().timestamp();

        let order_id = insert_waiting_taker_bond_order(&pool).await;
        let mut bond = make_bond(order_id, BondState::Requested);
        bond.created_at = now - 1_000;
        let bond_id = bond.id;
        create_bond(&pool, bond).await.unwrap();

        let mut probe =
            StubHoldProbe::with_lookup_err("code=Unavailable message=connection refused");
        sweep_stranded_taker_bond_order(&pool, order_id, now - 360, &mut probe).await;

        assert_eq!(StubHoldProbe::count(&probe.cancels), 0);
        assert_eq!(
            bond_state(&pool, bond_id).await,
            BondState::Requested.to_string()
        );
        let order = Order::by_id(&pool, order_id).await.unwrap().unwrap();
        assert_eq!(order.status, Status::WaitingTakerBond.to_string());
    }

    /// LND reports a missing invoice on lookup as `NotFound`; the mapped
    /// error must carry the gRPC code so `classify_cancel_error` sees it.
    #[test]
    fn lookup_invoice_error_keeps_grpc_code() {
        let err = lookup_invoice_error(Status_::not_found("there are no existing invoices"));
        assert_eq!(classify_cancel_error(&err), CancelOutcome::AlreadyDone);

        let err = lookup_invoice_error(Status_::unavailable("connection refused"));
        assert_eq!(classify_cancel_error(&err), CancelOutcome::Transient);
    }

    /// CodeRabbit on #986: a race loser that finds the row already
    /// `Released` (a claim whose LND cancel may not have landed) must
    /// still cancel the hold invoice best-effort.
    #[tokio::test]
    async fn race_loser_cancels_htlc_behind_released_claim() {
        init_test_settings();
        let pool = setup_pool().await;

        let order_id = insert_waiting_taker_bond_order(&pool).await;
        let bond = make_bond(order_id, BondState::Released);
        assert!(bond.hash.is_some());

        let mut ln = StubHoldProbe::with_height(None);
        release_race_loser(&pool, &bond, BondState::Released, &mut ln).await;
        assert_eq!(
            StubHoldProbe::count(&ln.cancels),
            1,
            "Released race loser must cancel the HTLC"
        );

        let slashed = make_bond(order_id, BondState::Slashed);
        let mut ln = StubHoldProbe::with_height(None);
        release_race_loser(&pool, &slashed, BondState::Slashed, &mut ln).await;
        assert_eq!(
            StubHoldProbe::count(&ln.cancels),
            0,
            "Slashed bond's HTLC was settled; nothing to cancel"
        );
    }

    /// A stale `Requested` bond whose invoice lookup returns an accepted
    /// HTLC must not be released — the subscriber still needs to lock it
    /// (grunch on #986: Accepted-but-not-Locked at startup).
    #[tokio::test]
    async fn sweep_skips_requested_bond_with_accepted_htlc() {
        init_test_settings();
        let pool = setup_pool().await;
        let now = Utc::now().timestamp();

        let order_id = insert_waiting_taker_bond_order(&pool).await;
        let mut bond = make_bond(order_id, BondState::Requested);
        bond.created_at = now - 1_000;
        let bond_id = bond.id;
        create_bond(&pool, bond).await.unwrap();

        let mut probe = StubHoldProbe::with_height(Some(800_000));
        sweep_stranded_taker_bond_order(&pool, order_id, now - 360, &mut probe).await;

        assert_eq!(
            probe.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "sweep must probe LND before cancelling a hashed bond"
        );
        let state: String = sqlx::query_scalar("SELECT state FROM bonds WHERE id = ?")
            .bind(bond_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            state,
            BondState::Requested.to_string(),
            "accepted HTLC must block the sweep release"
        );
        let order = Order::by_id(&pool, order_id).await.unwrap().unwrap();
        assert_eq!(order.status, Status::WaitingTakerBond.to_string());
    }

    /// Issue #927 part 2: the sweep releases the stale `Requested` taker
    /// bond and drops the order back to `Pending` with no LND callback
    /// involved. Uses a bond without a hash (the `request_taker_bond`
    /// bailed-early shape) so `release_bond` skips the LND connection;
    /// the NIP-33 republish inside `maybe_drop_waiting_taker_bond` may
    /// fail without Nostr globals, but the status CAS commits before it
    /// and the sweep swallows that error.
    #[tokio::test]
    async fn reconcile_stranded_taker_bonds_releases_stale_and_drops_order() {
        init_test_settings();
        let pool = setup_pool().await;
        let now = Utc::now().timestamp();

        let order_id = insert_waiting_taker_bond_order(&pool).await;
        let mut bond = make_bond(order_id, BondState::Requested);
        bond.hash = None;
        bond.created_at = now - 1_000;
        let bond_id = bond.id;
        create_bond(&pool, bond).await.unwrap();

        reconcile_stranded_taker_bonds_at(&pool, now - 360).await;

        let state: String = sqlx::query_scalar("SELECT state FROM bonds WHERE id = ?")
            .bind(bond_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state, BondState::Released.to_string());
        let order = Order::by_id(&pool, order_id).await.unwrap().unwrap();
        assert_eq!(order.status, Status::Pending.to_string());
    }

    /// Race regression (issue #927 part 2 review): the finder's
    /// exclusions only hold at SELECT time, and a `WaitingTakerBond`
    /// order is still takeable — a concurrent take can add a fresh
    /// `Requested` bond (or a bond can lock) between the scan and the
    /// release loop. The per-order sweep step must re-check state and
    /// age at action time, or it would cancel a live hold invoice — in
    /// the locked case refunding the winner's bond mid-promotion.
    /// Simulates the post-scan state by invoking the step directly.
    #[tokio::test]
    async fn sweep_step_rechecks_bond_state_and_age_at_action_time() {
        init_test_settings();
        let pool = setup_pool().await;
        let now = Utc::now().timestamp();
        let order_id = insert_waiting_taker_bond_order(&pool).await;

        // Fresh `Requested` taker bond: a concurrent take that landed
        // after the scan. Must NOT be released.
        let mut fresh = make_bond(order_id, BondState::Requested);
        fresh.hash = None;
        fresh.created_at = now;
        let fresh_id = fresh.id;
        create_bond(&pool, fresh).await.unwrap();

        // Taker bond that locked after the scan (winner mid-promotion,
        // stale by age). Must NOT be released either — state, not just
        // age, gates the release. `hash = None` so a broken filter would
        // actually mark it Released (with a hash, `release_bond` merely
        // errors on the absent LND and the assert passes vacuously).
        let mut locked = make_bond(order_id, BondState::Locked);
        locked.hash = None;
        locked.pubkey = "w".repeat(64);
        locked.created_at = now - 1_000;
        let locked_id = locked.id;
        create_bond(&pool, locked).await.unwrap();

        sweep_stranded_taker_bond_order(&pool, order_id, now - 360, &mut NoAcceptedHtlc).await;

        let fresh_state: String = sqlx::query_scalar("SELECT state FROM bonds WHERE id = ?")
            .bind(fresh_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            fresh_state,
            BondState::Requested.to_string(),
            "a fresh Requested bond must survive the sweep"
        );
        let locked_state: String = sqlx::query_scalar("SELECT state FROM bonds WHERE id = ?")
            .bind(locked_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            locked_state,
            BondState::Locked.to_string(),
            "a Locked bond must survive the sweep regardless of age"
        );
        // And the drop CAS must no-op: the surviving bonds pin the order.
        let order = Order::by_id(&pool, order_id).await.unwrap().unwrap();
        assert_eq!(order.status, Status::WaitingTakerBond.to_string());
    }

    /// A fresh `Requested` bond keeps its order out of the sweep — the
    /// racing taker still has time to pay the bond invoice.
    #[tokio::test]
    async fn reconcile_stranded_taker_bonds_leaves_open_windows_alone() {
        init_test_settings();
        let pool = setup_pool().await;
        let now = Utc::now().timestamp();

        let order_id = insert_waiting_taker_bond_order(&pool).await;
        let mut bond = make_bond(order_id, BondState::Requested);
        bond.hash = None;
        bond.created_at = now;
        let bond_id = bond.id;
        create_bond(&pool, bond).await.unwrap();

        reconcile_stranded_taker_bonds_at(&pool, now - 360).await;

        let state: String = sqlx::query_scalar("SELECT state FROM bonds WHERE id = ?")
            .bind(bond_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state, BondState::Requested.to_string());
        let order = Order::by_id(&pool, order_id).await.unwrap().unwrap();
        assert_eq!(order.status, Status::WaitingTakerBond.to_string());
    }

    /// Phase 1.5 P2 regression: `maybe_drop_waiting_taker_bond` must
    /// not flip a `WaitingTakerBond` order back to `Pending` if a
    /// concurrent bond has just become `Locked`. The single conditional
    /// UPDATE checks both predicates (status + no active bonds) in one
    /// statement, so the race window is closed at the SQL layer.
    #[tokio::test]
    async fn maybe_drop_does_not_revert_concurrent_lock() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(Status::WaitingTakerBond.to_string())
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();
        // A `Locked` bond is the "concurrent winner racing past us"
        // scenario.
        let mut locked = make_bond(order_id, BondState::Locked);
        locked.hash = None;
        create_bond(&pool, locked).await.unwrap();

        maybe_drop_waiting_taker_bond(&pool, order_id)
            .await
            .expect("noop in the presence of a Locked bond");

        let order = Order::by_id(&pool, order_id).await.unwrap().unwrap();
        assert_eq!(
            order.status,
            Status::WaitingTakerBond.to_string(),
            "the CAS must NOT flip back to Pending while a Locked bond races"
        );
    }

    /// Phase 1.5 P1 regression: the `Pending → WaitingTakerBond` CAS
    /// in `request_taker_bond` must only flip when the live row is
    /// still `Pending`. If the bond subscriber wins the race (taker
    /// pays instantly) and transitions the order to `WaitingPayment`
    /// before our CAS runs, the CAS must refuse to overwrite. We can't
    /// invoke `request_taker_bond` directly in a unit test (LND), but
    /// we can exercise the exact CAS SQL it issues.
    #[tokio::test]
    async fn pending_to_waiting_taker_bond_cas_refuses_to_overwrite_concurrent_transition() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        // Simulate a concurrent transition (e.g. `on_bond_invoice_accepted`
        // racing past us): the order is no longer `Pending`.
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(Status::WaitingPayment.to_string())
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();

        // The CAS that `request_taker_bond` issues:
        let result = sqlx::query("UPDATE orders SET status = ? WHERE id = ? AND status = ?")
            .bind(Status::WaitingTakerBond.to_string())
            .bind(order_id)
            .bind(Status::Pending.to_string())
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(
            result.rows_affected(),
            0,
            "CAS must refuse to flip a no-longer-Pending order"
        );

        let order = Order::by_id(&pool, order_id).await.unwrap().unwrap();
        assert_eq!(
            order.status,
            Status::WaitingPayment.to_string(),
            "the concurrent transition must NOT be reverted"
        );
    }

    /// Companion to the CAS test: when the row is still `Pending`,
    /// the same SQL flips it cleanly.
    #[tokio::test]
    async fn pending_to_waiting_taker_bond_cas_flips_when_status_unchanged() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await; // inserted as 'pending'

        let result = sqlx::query("UPDATE orders SET status = ? WHERE id = ? AND status = ?")
            .bind(Status::WaitingTakerBond.to_string())
            .bind(order_id)
            .bind(Status::Pending.to_string())
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(result.rows_affected(), 1);
        let order = Order::by_id(&pool, order_id).await.unwrap().unwrap();
        assert_eq!(order.status, Status::WaitingTakerBond.to_string());
    }

    #[tokio::test]
    async fn maybe_drop_waiting_taker_bond_noop_when_order_missing() {
        // If the order row vanished between callsite and lookup, the
        // helper must no-op rather than propagate a hard error — the
        // bond is already marked Released by the time we get here, so
        // failing this best-effort cleanup would corrupt the call site's
        // error semantics.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        // No INSERT — the order does not exist.

        maybe_drop_waiting_taker_bond(&pool, order_id)
            .await
            .expect("noop on missing order");
    }

    fn ln_err(msg: &str) -> MostroError {
        MostroInternalErr(ServiceError::LnNodeError(msg.to_string()))
    }

    #[test]
    fn classify_already_done_by_grpc_code() {
        // The `code=NotFound` / `code=AlreadyExists` prefix is what the
        // updated `cancel_hold_invoice` emits for benign outcomes.
        assert_eq!(
            classify_cancel_error(&ln_err("code=NotFound message=...")),
            CancelOutcome::AlreadyDone
        );
        assert_eq!(
            classify_cancel_error(&ln_err("code=AlreadyExists message=duplicate")),
            CancelOutcome::AlreadyDone
        );
    }

    #[test]
    fn classify_already_done_by_lnd_message() {
        // LND returns these under `code=Unknown`, so message inspection
        // is load-bearing.
        for msg in [
            "code=Unknown message=invoice with that hash already cancelled",
            "code=Unknown message=invoice with that hash already canceled",
            "code=Unknown message=unable to locate invoice",
            "code=Unknown message=invoice not found for hash",
            "code=Unknown message=no such invoice",
        ] {
            assert_eq!(
                classify_cancel_error(&ln_err(msg)),
                CancelOutcome::AlreadyDone,
                "expected AlreadyDone for: {msg}"
            );
        }
    }

    #[test]
    fn classify_transient_for_transport_and_unknown() {
        // Transport / server errors must NOT be treated as already-done:
        // marking Released here would strand the HTLC.
        for msg in [
            "code=Unavailable message=connection refused",
            "code=DeadlineExceeded message=timeout",
            "code=Internal message=server crashed",
            "code=Unknown message=something we don't recognise",
            "transport error",
        ] {
            assert_eq!(
                classify_cancel_error(&ln_err(msg)),
                CancelOutcome::Transient,
                "expected Transient for: {msg}"
            );
        }
    }

    /// Initialize the process-wide settings so paths that reach
    /// `Settings::get_ln()` / `Settings::get_nostr()` don't panic. The
    /// `anti_abuse_bond` block stays `None`, matching every other test
    /// init in the binary (the OnceCell is first-set-wins).
    fn init_test_settings() {
        crate::config::init_test_nostr_keys();
        use crate::config::MOSTRO_CONFIG;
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

    async fn load_order(pool: &Pool<Sqlite>, id: Uuid) -> Order {
        Order::by_id(pool, id).await.unwrap().unwrap()
    }

    /// Count queued messages for `order_id` with `action` in the global
    /// message queue. Each test uses a fresh order id, so the count is
    /// deterministic under parallel tests.
    async fn count_msgs(order_id: Uuid, action: Action) -> usize {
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
            .count()
    }

    #[tokio::test]
    async fn request_taker_bond_errors_when_bond_config_missing() {
        // The take handlers only call this when `taker_bond_required()`
        // is true, but a raced config reload can leave the block absent:
        // the function must fail loudly, not panic.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let order = load_order(&pool, order_id).await;

        let ctx = TakerContext {
            identity: "i".repeat(64),
            trade_index: 1,
            buyer_invoice: None,
            fiat_amount: 10,
            amount: 1_000,
            fee: 1,
            dev_fee: 0,
        };
        let taker = Keys::generate().public_key();
        let result = request_taker_bond(&pool, &order, taker, None, ctx).await;
        assert!(result.is_err(), "missing anti_abuse_bond block must error");
        // And no bond row was persisted.
        let active = find_active_bonds_for_order(&pool, order_id).await.unwrap();
        assert!(active.is_empty());
    }

    #[tokio::test]
    async fn request_maker_bond_errors_when_bond_config_missing() {
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let order = load_order(&pool, order_id).await;

        let maker = Keys::generate().public_key();
        let result = request_maker_bond(&pool, &order, maker, 100_000, None, Some(1)).await;
        assert!(result.is_err(), "missing anti_abuse_bond block must error");
        let active = find_active_bonds_for_order(&pool, order_id).await.unwrap();
        assert!(active.is_empty());
    }

    #[tokio::test]
    async fn release_bond_with_unparseable_state_errors() {
        // A malformed `state` column must short-circuit with an error
        // instead of transitioning the row.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let mut bond = make_bond(order_id, BondState::Requested);
        bond.state = "definitely-not-a-state".to_string();
        let err = release_bond(&pool, &bond).await.unwrap_err();
        assert!(!err.to_string().is_empty());
    }

    #[tokio::test]
    async fn release_bond_with_hash_stays_active_when_lnd_unreachable() {
        // Safety contract: a transient LND failure (unreachable node in
        // this harness) must leave the bond in its active state and
        // propagate the error — never mark Released while the HTLC may
        // still be encumbered.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let bond = create_bond(&pool, make_bond(order_id, BondState::Requested))
            .await
            .unwrap();

        let result = release_bond(&pool, &bond).await;
        assert!(result.is_err(), "transient LND failure must propagate");

        let after = find_bond_by_hash(&pool, &"c".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            after.state,
            BondState::Requested.to_string(),
            "bond must stay active for a later retry"
        );
    }

    /// LND that never answers a bond's cancel. The row is claimed
    /// `Released` before the RPC, so an unbounded wait would stall the
    /// caller for good (the escrow-deadline guardian, and every later pass
    /// behind it) with the bond marked released and its HTLC still held.
    struct HangingCancel;

    impl CancelLightning for HangingCancel {
        fn cancel_hold_invoice<'a>(
            &'a mut self,
            _hash: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<(), MostroError>> + Send + 'a>> {
            Box::pin(std::future::pending())
        }

        fn lookup_invoice_state<'a>(
            &'a mut self,
            _hash: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Option<InvoiceState>, MostroError>> + Send + 'a>>
        {
            Box::pin(async move { Ok(None) })
        }
    }

    /// A bond cancel that LND never answers must return a transient error
    /// within the bound, with the claim reverted so the bond is retried.
    #[tokio::test]
    async fn release_bond_bounds_a_cancel_lnd_never_answers() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let bond = create_bond(&pool, make_bond(order_id, BondState::Locked))
            .await
            .unwrap();

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            release_bond_if_state_with(&pool, &bond, &mut HangingCancel),
        )
        .await
        .expect("the bond cancel must be bounded");

        assert!(
            result.is_err(),
            "a timeout is a transient failure: {result:?}"
        );
        assert_eq!(
            bond_state(&pool, bond.id).await,
            BondState::Locked.to_string(),
            "the claim is reverted so the bond is retried"
        );
    }

    /// Sweep path: a `Requested` snapshot must not cancel or overwrite a
    /// bond that locked after the snapshot was taken. `hash = None` so a
    /// missing state predicate would mark the row `Released` instead of
    /// failing on LND and hiding the overwrite. (ermeme P1 / Matobi98 /
    /// grunch on #928/#986)
    #[tokio::test]
    async fn release_bond_if_state_leaves_a_concurrent_lock_untouched() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let mut requested = make_bond(order_id, BondState::Requested);
        requested.hash = None;
        let created = create_bond(&pool, requested).await.unwrap();
        assert_eq!(try_lock(&pool, &created).await, 1);

        let mut stale = created.clone();
        stale.state = BondState::Requested.to_string();
        stale.locked_at = None;
        let outcome = release_bond_if_state(&pool, &stale).await.unwrap();
        assert_eq!(outcome, ReleaseBondOutcome::StateMoved);

        let after = Bond::by_id(&pool, created.id).await.unwrap().unwrap();
        assert_eq!(after.state, BondState::Locked.to_string());
        assert!(after.locked_at.is_some());
        let active = find_active_bonds_for_order(&pool, order_id).await.unwrap();
        assert_eq!(active.len(), 1);
    }

    /// Exit path: a `Locked` snapshot released after a concurrent slash
    /// moved the row to `PendingPayout` must not claim `Released` — the
    /// HTLC is already settled and Phase 3 owns the payout
    /// (CodeRabbit on #986). Fails while the retry only bails on
    /// `is_terminal()` (PendingPayout is neither terminal nor active).
    #[tokio::test]
    async fn release_bond_leaves_pending_payout_alone() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let mut locked = make_bond(order_id, BondState::Locked);
        locked.hash = None;
        locked.locked_at = Some(Utc::now().timestamp());
        let created = create_bond(&pool, locked).await.unwrap();

        // Concurrent slash: HTLC settled, payout job owns the row.
        sqlx::query("UPDATE bonds SET state = ? WHERE id = ?")
            .bind(BondState::PendingPayout.to_string())
            .bind(created.id)
            .execute(&pool)
            .await
            .unwrap();

        let mut stale = created.clone();
        stale.state = BondState::Locked.to_string();
        release_bond(&pool, &stale).await.unwrap();

        let after = Bond::by_id(&pool, created.id).await.unwrap().unwrap();
        assert_eq!(
            after.state,
            BondState::PendingPayout.to_string(),
            "release must not overwrite PendingPayout"
        );
        assert!(after.released_at.is_none());
    }

    /// Exit path: a `Requested` snapshot released after the row locked
    /// must still cancel — re-read and retry from `Locked` so expiry /
    /// cancel jobs do not strand the HTLC (grunch on #986).
    #[tokio::test]
    async fn release_bond_retries_and_releases_a_concurrent_lock() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let mut requested = make_bond(order_id, BondState::Requested);
        requested.hash = None;
        let created = create_bond(&pool, requested).await.unwrap();
        assert_eq!(try_lock(&pool, &created).await, 1);

        let mut stale = created.clone();
        stale.state = BondState::Requested.to_string();
        stale.locked_at = None;
        release_bond(&pool, &stale).await.unwrap();

        let after = Bond::by_id(&pool, created.id).await.unwrap().unwrap();
        assert_eq!(after.state, BondState::Released.to_string());
        assert!(after.released_at.is_some());
        let active = find_active_bonds_for_order(&pool, order_id).await.unwrap();
        assert!(active.is_empty());
    }

    /// Same exit-path contract through the order-level helper the pending
    /// expiry job uses.
    #[tokio::test]
    async fn release_taker_bonds_releases_after_concurrent_lock() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let mut requested = make_bond(order_id, BondState::Requested);
        requested.hash = None;
        let created = create_bond(&pool, requested).await.unwrap();
        assert_eq!(try_lock(&pool, &created).await, 1);

        release_taker_bonds_for_order_or_warn(&pool, order_id, "unit_test").await;

        let after = Bond::by_id(&pool, created.id).await.unwrap().unwrap();
        assert_eq!(after.state, BondState::Released.to_string());
        let active = find_active_bonds_for_order(&pool, order_id).await.unwrap();
        assert!(active.is_empty());
    }

    #[tokio::test]
    async fn release_bonds_for_order_swallows_per_bond_failures() {
        // The order-level helper warns and continues on individual bond
        // failures; the call itself succeeds.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        create_bond(&pool, make_bond(order_id, BondState::Requested))
            .await
            .unwrap();

        release_bonds_for_order(&pool, order_id).await.unwrap();

        // The bond is still active (LND unreachable → left for retry).
        let active = find_active_bonds_for_order(&pool, order_id).await.unwrap();
        assert_eq!(active.len(), 1);
    }

    #[tokio::test]
    async fn release_bonds_for_order_or_warn_never_propagates() {
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        create_bond(&pool, make_bond(order_id, BondState::Requested))
            .await
            .unwrap();

        // Must not panic or propagate despite the unreachable LND.
        release_bonds_for_order_or_warn(&pool, order_id, "unit_test").await;
    }

    #[tokio::test]
    async fn release_taker_bonds_retains_locked_maker_bond() {
        // Waiting-timeout republish path: the maker's Locked bond stays
        // put; only the taker side is released.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        let mut maker = Bond::new_requested(order_id, "m".repeat(64), BondRole::Maker, 1_000);
        maker.state = BondState::Locked.to_string();
        maker.hash = Some("d".repeat(64));
        create_bond(&pool, maker).await.unwrap();

        // Hashless taker bond → release succeeds without LND.
        let mut taker = make_bond(order_id, BondState::Requested);
        taker.pubkey = "t".repeat(64);
        taker.hash = None;
        create_bond(&pool, taker).await.unwrap();

        release_taker_bonds_for_order_or_warn(&pool, order_id, "unit_test").await;

        let active = find_active_bonds_for_order(&pool, order_id).await.unwrap();
        assert_eq!(active.len(), 1, "only the maker bond may remain");
        assert_eq!(active[0].role, BondRole::Maker.to_string());
        assert_eq!(active[0].state, BondState::Locked.to_string());
    }

    #[tokio::test]
    async fn bond_invoice_subscribe_errors_when_lnd_unreachable() {
        init_test_settings();
        let result = bond_invoice_subscribe(vec![0u8; 32], None).await;
        assert!(result.is_err(), "no LND in the unit-test harness");
    }

    #[tokio::test]
    async fn resubscribe_active_bonds_survives_bad_hash_and_no_lnd() {
        // One malformed hash (hex decode fails → warn) and one valid
        // hash (subscribe fails on unreachable LND → warn). The restart
        // hook must swallow both and return Ok.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        let mut malformed = make_bond(order_id, BondState::Requested);
        malformed.pubkey = "a".repeat(64);
        malformed.hash = Some("zz-not-hex".to_string());
        create_bond(&pool, malformed).await.unwrap();

        let mut valid = make_bond(order_id, BondState::Locked);
        valid.pubkey = "b".repeat(64);
        valid.hash = Some("ab".repeat(32));
        create_bond(&pool, valid).await.unwrap();

        let arc_pool = Arc::new(pool);
        resubscribe_active_bonds(&arc_pool).await.unwrap();
    }

    #[tokio::test]
    async fn accepted_callback_ignores_unknown_hash() {
        let pool = setup_pool().await;
        on_bond_invoice_accepted(&"9".repeat(64), &pool, None)
            .await
            .expect("unknown hash is a warn-and-return");
    }

    #[tokio::test]
    async fn accepted_callback_race_loser_is_notified_and_left_for_retry() {
        // Bond B fires `Accepted` after bond A already locked. B loses
        // the CAS, is not Locked on re-read, and gets the loser
        // treatment: release attempt (fails here: unreachable LND, so
        // the row stays Requested for a later retry) + `Canceled`
        // notification to its taker.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        let mut a = make_bond(order_id, BondState::Locked);
        a.pubkey = "a".repeat(64);
        a.hash = Some("a".repeat(64));
        create_bond(&pool, a).await.unwrap();

        let mut b = make_bond(order_id, BondState::Requested);
        b.pubkey = Keys::generate().public_key().to_string();
        b.hash = Some("b".repeat(64));
        create_bond(&pool, b).await.unwrap();

        let before = count_msgs(order_id, Action::Canceled).await;
        on_bond_invoice_accepted(&"b".repeat(64), &pool, None)
            .await
            .expect("loser path returns Ok");
        let after = count_msgs(order_id, Action::Canceled).await;
        assert_eq!(after - before, 1, "loser taker must be messaged Canceled");

        let b_after = find_bond_by_hash(&pool, &"b".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            b_after.state,
            BondState::Requested.to_string(),
            "release failed transiently (no LND) → left active for retry"
        );
    }

    #[tokio::test]
    async fn accepted_callback_terminal_loser_skips_release() {
        // A loser whose row is already terminal (Released) must not be
        // re-released; it is only notified.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        let mut a = make_bond(order_id, BondState::Locked);
        a.pubkey = "a".repeat(64);
        a.hash = Some("a".repeat(64));
        create_bond(&pool, a).await.unwrap();

        let mut b = make_bond(order_id, BondState::Released);
        b.pubkey = Keys::generate().public_key().to_string();
        b.hash = Some("b".repeat(64));
        create_bond(&pool, b).await.unwrap();

        let before = count_msgs(order_id, Action::Canceled).await;
        on_bond_invoice_accepted(&"b".repeat(64), &pool, None)
            .await
            .expect("terminal loser path returns Ok");
        let after = count_msgs(order_id, Action::Canceled).await;
        assert_eq!(after - before, 1);

        let b_after = find_bond_by_hash(&pool, &"b".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(b_after.state, BondState::Released.to_string());
    }

    #[tokio::test]
    async fn accepted_callback_winner_tears_down_requested_siblings() {
        // The winner's CAS lands; every other still-Requested bond on
        // the order is released (hashless here, so no LND involved) and
        // its taker messaged Canceled. The resume then fails in this
        // harness (no LND/keys), but the winner's Locked state and the
        // promoted taker context must already be durable.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        let winner_pk = Keys::generate().public_key().to_string();
        let mut w = make_bond(order_id, BondState::Requested);
        w.pubkey = winner_pk.clone();
        w.hash = Some("a".repeat(64));
        w.taker_identity = Some("i".repeat(64));
        w.taker_trade_index = Some(7);
        w.taker_fiat_amount = Some(42);
        w.taker_amount = Some(2_000);
        w.taker_fee = Some(3);
        w.taker_dev_fee = Some(1);
        create_bond(&pool, w).await.unwrap();

        let mut s = make_bond(order_id, BondState::Requested);
        s.pubkey = Keys::generate().public_key().to_string();
        s.hash = None; // hashless → release succeeds without LND
        create_bond(&pool, s).await.unwrap();

        let before = count_msgs(order_id, Action::Canceled).await;
        let result = on_bond_invoice_accepted(&"a".repeat(64), &pool, None).await;
        assert!(
            result.is_err(),
            "resume must fail in the unit harness (no LND / nostr keys)"
        );
        let after = count_msgs(order_id, Action::Canceled).await;
        assert_eq!(after - before, 1, "losing sibling must be notified");

        // Winner locked; sibling released.
        let w_after = find_bond_by_hash(&pool, &"a".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(w_after.state, BondState::Locked.to_string());
        let active = find_active_bonds_for_order(&pool, order_id).await.unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, w_after.id);

        // Taker context was promoted onto the order (buy order → seller
        // side) before the resume attempt.
        let order = load_order(&pool, order_id).await;
        assert_eq!(order.seller_pubkey.as_deref(), Some(winner_pk.as_str()));
        assert_eq!(
            order.master_seller_pubkey.as_deref(),
            Some(&*"i".repeat(64))
        );
        assert_eq!(order.trade_index_seller, Some(7));
        assert_eq!(order.fiat_amount, 42);
        assert_eq!(order.amount, 2_000);
        assert_eq!(order.fee, 3);
        assert_eq!(order.dev_fee, 1);
    }

    #[tokio::test]
    async fn accepted_callback_skips_resume_when_order_moved_on() {
        // Winner locks, but the order already advanced past the
        // pre-trade states (e.g. maker cancel) → no resume, Ok.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("UPDATE orders SET status = 'canceled' WHERE id = ?")
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();

        let mut w = make_bond(order_id, BondState::Requested);
        w.pubkey = "w".repeat(64);
        w.hash = Some("a".repeat(64));
        create_bond(&pool, w).await.unwrap();

        on_bond_invoice_accepted(&"a".repeat(64), &pool, None)
            .await
            .expect("moved-on order must skip resume with Ok");

        let w_after = find_bond_by_hash(&pool, &"a".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(w_after.state, BondState::Locked.to_string());
    }

    #[tokio::test]
    async fn accepted_callback_errors_on_missing_order_row() {
        // Bond exists but its order row vanished — an invariant
        // violation surfaced as an error, not a panic.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let mut w = make_bond(order_id, BondState::Requested);
        w.hash = Some("a".repeat(64));
        create_bond(&pool, w).await.unwrap();

        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM orders WHERE id = ?")
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();

        let result = on_bond_invoice_accepted(&"a".repeat(64), &pool, None).await;
        assert!(result.is_err(), "missing order row must error");
    }

    #[tokio::test]
    async fn accepted_callback_skips_bond_with_unparseable_state() {
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let mut b = make_bond(order_id, BondState::Requested);
        b.state = "garbage-state".to_string();
        b.hash = Some("a".repeat(64));
        create_bond(&pool, b).await.unwrap();

        on_bond_invoice_accepted(&"a".repeat(64), &pool, None)
            .await
            .expect("unparseable state is warn-and-return");
    }

    #[tokio::test]
    async fn maker_accepted_locks_and_skips_publish_when_not_waiting() {
        // A maker bond firing Accepted while the order is NOT parked at
        // WaitingMakerBond (already published) locks the row and skips
        // the publish idempotently.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await; // status 'pending'

        let mut maker = Bond::new_requested(order_id, "m".repeat(64), BondRole::Maker, 1_000);
        maker.hash = Some("e".repeat(64));
        create_bond(&pool, maker).await.unwrap();

        on_bond_invoice_accepted(&"e".repeat(64), &pool, None)
            .await
            .expect("published order → skip publish, Ok");

        let after = find_bond_by_hash(&pool, &"e".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state, BondState::Locked.to_string());
    }

    #[tokio::test]
    async fn maker_accepted_skips_when_bond_no_longer_locked() {
        // Duplicate firing after the bond was already released (order
        // expired): re-read sees a terminal state and skips.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        let mut maker = Bond::new_requested(order_id, "m".repeat(64), BondRole::Maker, 1_000);
        maker.state = BondState::Released.to_string();
        maker.hash = Some("e".repeat(64));
        create_bond(&pool, maker).await.unwrap();

        on_bond_invoice_accepted(&"e".repeat(64), &pool, None)
            .await
            .expect("released maker bond → skip, Ok");

        let after = find_bond_by_hash(&pool, &"e".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state, BondState::Released.to_string());
    }

    #[tokio::test]
    async fn maker_accepted_skips_unparseable_state() {
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        let mut maker = Bond::new_requested(order_id, "m".repeat(64), BondRole::Maker, 1_000);
        maker.state = "garbage-state".to_string();
        maker.hash = Some("e".repeat(64));
        create_bond(&pool, maker).await.unwrap();

        on_bond_invoice_accepted(&"e".repeat(64), &pool, None)
            .await
            .expect("unparseable maker state is warn-and-return");
    }

    #[tokio::test]
    async fn maker_accepted_attempts_resume_when_order_waiting_maker_bond() {
        // Order parked at WaitingMakerBond: the callback locks the bond
        // and attempts the deferred publication. In this harness the
        // publication path cannot complete meaningfully; the load-bearing
        // assertion is the durable Requested → Locked transition.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(Status::WaitingMakerBond.to_string())
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();

        let mut maker = Bond::new_requested(order_id, "m".repeat(64), BondRole::Maker, 1_000);
        maker.hash = Some("e".repeat(64));
        create_bond(&pool, maker).await.unwrap();

        // Result depends on which settings init won the process-wide
        // race (keys may or may not parse); the durable state must not.
        let _ = on_bond_invoice_accepted(&"e".repeat(64), &pool, None).await;

        let after = find_bond_by_hash(&pool, &"e".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state, BondState::Locked.to_string());
    }

    #[tokio::test]
    async fn canceled_callback_ignores_unknown_hash() {
        let pool = setup_pool().await;
        on_bond_invoice_canceled(&"9".repeat(64), &pool)
            .await
            .expect("unknown hash is a no-op");
    }

    #[tokio::test]
    async fn canceled_callback_noop_for_terminal_bond() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let mut b = make_bond(order_id, BondState::Slashed);
        b.hash = Some("a".repeat(64));
        let created = create_bond(&pool, b).await.unwrap();

        on_bond_invoice_canceled(&"a".repeat(64), &pool)
            .await
            .expect("terminal bond is a no-op");

        let after = find_bond_by_hash(&pool, &"a".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state, BondState::Slashed.to_string());
        assert_eq!(after.released_at, created.released_at);
    }

    #[tokio::test]
    async fn canceled_callback_leaves_a_pending_settle_bond_to_the_retry_job() {
        // LND canceled the hold invoice of a bond whose slash was recorded
        // but never settled. The settle retry owns that row: it is the one
        // that clears the slash metadata and reports the lost slash, so the
        // callback must not release the bond under it.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let mut b = make_bond(order_id, BondState::PendingSettle);
        b.hash = Some("a".repeat(64));
        b.slashed_reason = Some("timeout".to_string());
        create_bond(&pool, b).await.unwrap();

        on_bond_invoice_canceled(&"a".repeat(64), &pool)
            .await
            .expect("a pending-settle bond is a no-op");

        let after = find_bond_by_hash(&pool, &"a".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state, BondState::PendingSettle.to_string());
        assert_eq!(after.released_at, None);
    }

    #[tokio::test]
    async fn canceled_callback_expires_unpublished_maker_order() {
        // #942: LND cancels the unpaid maker bond invoice. The order was
        // never published, so it must end with the bond instead of sitting
        // in WaitingMakerBond until its own expiry.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(Status::WaitingMakerBond.to_string())
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();

        let mut maker = Bond::new_requested(order_id, "m".repeat(64), BondRole::Maker, 1_000);
        maker.hash = Some("a".repeat(64));
        create_bond(&pool, maker).await.unwrap();

        on_bond_invoice_canceled(&"a".repeat(64), &pool)
            .await
            .expect("cancel path returns Ok");

        let after = find_bond_by_hash(&pool, &"a".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state, BondState::Released.to_string());
        let order = load_order(&pool, order_id).await;
        assert_eq!(order.status, Status::Expired.to_string());
    }

    /// Insert an order in `status`, a day from its expiration, as a slice of
    /// `range_parent` when there is one.
    async fn insert_listed_order(
        pool: &Pool<Sqlite>,
        status: Status,
        range_parent: Option<Uuid>,
    ) -> Uuid {
        let order_id = Uuid::new_v4();
        insert_order(pool, order_id).await;
        sqlx::query(
            "UPDATE orders SET status = ?, range_parent_id = ?, expires_at = ? WHERE id = ?",
        )
        .bind(status.to_string())
        .bind(range_parent)
        .bind(Utc::now().timestamp() + 86_400)
        .bind(order_id)
        .execute(pool)
        .await
        .unwrap();
        order_id
    }

    /// Post a `Locked` maker bond on `order_id`, then have LND cancel it.
    async fn lnd_cancels_locked_maker_bond(pool: &Pool<Sqlite>, order_id: Uuid) {
        let mut maker = Bond::new_requested(order_id, "m".repeat(64), BondRole::Maker, 1_000);
        maker.hash = Some("a".repeat(64));
        maker.state = BondState::Locked.to_string();
        maker.locked_at = Some(Utc::now().timestamp());
        create_bond(pool, maker).await.unwrap();

        on_bond_invoice_canceled(&"a".repeat(64), pool)
            .await
            .expect("cancel path returns Ok");

        let after = find_bond_by_hash(pool, &"a".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state, BondState::Released.to_string());
    }

    async fn refuses_takes(pool: &Pool<Sqlite>, order_id: Uuid) -> bool {
        let order = load_order(pool, order_id).await;
        crate::util::is_order_take_window_closed(&order, Utc::now().timestamp())
    }

    #[tokio::test]
    async fn canceled_callback_takes_a_listed_order_off_the_book() {
        // #1190: nothing backs the maker anymore, so nobody may take it.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = insert_listed_order(&pool, Status::Pending, None).await;

        lnd_cancels_locked_maker_bond(&pool, order_id).await;

        assert!(refuses_takes(&pool, order_id).await);
    }

    #[tokio::test]
    async fn canceled_callback_takes_the_listed_slice_of_a_range_off_the_book() {
        // The bond lives on the range root, which is in a trade.
        init_test_settings();
        let pool = setup_pool().await;
        let root = insert_listed_order(&pool, Status::Active, None).await;
        let slice = insert_listed_order(&pool, Status::Pending, Some(root)).await;
        let other_maker = insert_listed_order(&pool, Status::Pending, None).await;

        lnd_cancels_locked_maker_bond(&pool, root).await;

        assert!(refuses_takes(&pool, slice).await);
        assert!(!refuses_takes(&pool, root).await, "a trade is left alone");
        assert!(!refuses_takes(&pool, other_maker).await);
    }

    /// The deadline `expire_unpaid_maker_bonds` enforces under the settings
    /// this test process happened to install.
    fn maker_timeout() -> i64 {
        let secs = Settings::get_bond()
            .map(|cfg| cfg.maker_bond_payment_timeout_seconds)
            .unwrap_or_else(|| {
                crate::config::types::AntiAbuseBondSettings::default()
                    .maker_bond_payment_timeout_seconds
            });
        i64::try_from(secs).unwrap()
    }

    async fn waiting_maker_bond_order(pool: &Pool<Sqlite>, bond_state: BondState) -> (Uuid, Bond) {
        let order_id = Uuid::new_v4();
        insert_order(pool, order_id).await;
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(Status::WaitingMakerBond.to_string())
            .bind(order_id)
            .execute(pool)
            .await
            .unwrap();
        // No hash: the release marks the row without an LND round-trip.
        let mut maker = Bond::new_requested(order_id, "m".repeat(64), BondRole::Maker, 1_000);
        maker.state = bond_state.to_string();
        let bond = create_bond(pool, maker).await.unwrap();
        // The deadline runs from the order's creation, which the fixture
        // leaves at 0: align it with the bond's.
        sqlx::query("UPDATE orders SET created_at = ? WHERE id = ?")
            .bind(bond.created_at)
            .bind(order_id)
            .execute(pool)
            .await
            .unwrap();
        (order_id, bond)
    }

    async fn set_order_status(pool: &Pool<Sqlite>, order_id: Uuid, status: Status) {
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(status.to_string())
            .bind(order_id)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn maker_bond_state(pool: &Pool<Sqlite>, order_id: Uuid) -> String {
        super::super::db::find_bond_by_order_and_role(pool, order_id, BondRole::Maker)
            .await
            .unwrap()
            .unwrap()
            .state
    }

    #[tokio::test]
    async fn a_requested_bond_whose_order_left_the_window_is_not_released() {
        // The payment won: by the time the pass looks, the order is no longer
        // waiting for the bond (the lock committed and the order was
        // published). A close that loses must never be followed by a
        // release, or the winner's bond is refunded under a live order.
        init_test_settings();
        let pool = setup_pool().await;
        let (order_id, bond) = waiting_maker_bond_order(&pool, BondState::Requested).await;
        set_order_status(&pool, order_id, Status::Pending).await;

        let closed = expire_unpaid_maker_bonds(&pool, bond.created_at + maker_timeout())
            .await
            .unwrap();

        assert_eq!(closed, 0);
        assert_eq!(
            maker_bond_state(&pool, order_id).await,
            BondState::Requested.to_string()
        );
        assert_eq!(
            load_order(&pool, order_id).await.status,
            Status::Pending.to_string()
        );
    }

    #[tokio::test]
    async fn a_bond_locked_past_the_deadline_keeps_its_order() {
        init_test_settings();
        let pool = setup_pool().await;
        let (order_id, bond) = waiting_maker_bond_order(&pool, BondState::Locked).await;

        let closed = expire_unpaid_maker_bonds(&pool, bond.created_at + maker_timeout())
            .await
            .unwrap();

        assert_eq!(closed, 0);
        assert_eq!(
            maker_bond_state(&pool, order_id).await,
            BondState::Locked.to_string()
        );
        assert_eq!(
            load_order(&pool, order_id).await.status,
            Status::WaitingMakerBond.to_string()
        );
    }

    #[tokio::test]
    async fn an_order_whose_released_bond_never_closed_it_expires() {
        // A crash (or a failed close) between on_bond_invoice_canceled's two
        // writes leaves the bond Released and the order still waiting. The
        // next pass must close it rather than leave it to its expires_at.
        init_test_settings();
        let pool = setup_pool().await;
        let (order_id, bond) = waiting_maker_bond_order(&pool, BondState::Released).await;

        let closed = expire_unpaid_maker_bonds(&pool, bond.created_at + maker_timeout())
            .await
            .unwrap();

        assert_eq!(closed, 1);
        assert_eq!(
            load_order(&pool, order_id).await.status,
            Status::Expired.to_string()
        );
    }

    #[tokio::test]
    async fn unpaid_maker_bond_past_the_deadline_expires_its_order() {
        // Arrange
        init_test_settings();
        let pool = setup_pool().await;
        let (order_id, bond) = waiting_maker_bond_order(&pool, BondState::Requested).await;

        // Act
        let closed = expire_unpaid_maker_bonds(&pool, bond.created_at + maker_timeout())
            .await
            .unwrap();

        // Assert
        assert_eq!(closed, 1);
        assert_eq!(
            load_order(&pool, order_id).await.status,
            Status::Expired.to_string()
        );
        let after = super::super::db::find_bond_by_order_and_role(&pool, order_id, BondRole::Maker)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state, BondState::Released.to_string());
    }

    #[tokio::test]
    async fn unpaid_maker_bond_within_the_deadline_is_left_alone() {
        // Arrange
        init_test_settings();
        let pool = setup_pool().await;
        let (order_id, bond) = waiting_maker_bond_order(&pool, BondState::Requested).await;

        // Act
        let closed = expire_unpaid_maker_bonds(&pool, bond.created_at + maker_timeout() - 1)
            .await
            .unwrap();

        // Assert
        assert_eq!(closed, 0);
        assert_eq!(
            load_order(&pool, order_id).await.status,
            Status::WaitingMakerBond.to_string()
        );
    }

    #[tokio::test]
    async fn a_stranded_maker_bond_on_a_closed_order_is_released() {
        // An earlier close could not cancel the invoice (LND down): the order
        // is already expired, the bond still requested. The next pass must
        // retry the release, and must not count or touch the order again.
        init_test_settings();
        let pool = setup_pool().await;
        let (order_id, bond) = waiting_maker_bond_order(&pool, BondState::Requested).await;
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(Status::Expired.to_string())
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();

        let closed = expire_unpaid_maker_bonds(&pool, bond.created_at + maker_timeout())
            .await
            .unwrap();

        assert_eq!(closed, 0);
        let after = super::super::db::find_bond_by_order_and_role(&pool, order_id, BondRole::Maker)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state, BondState::Released.to_string());
        assert_eq!(
            load_order(&pool, order_id).await.status,
            Status::Expired.to_string()
        );
    }

    #[tokio::test]
    async fn a_locked_maker_bond_wins_over_the_close() {
        // The maker paid at the last moment: the bond is Locked and the
        // publication is resuming. The close must refuse, so the order is
        // published and the payment is not refunded behind the maker's back.
        init_test_settings();
        let pool = setup_pool().await;
        let (order_id, _) = waiting_maker_bond_order(&pool, BondState::Locked).await;

        let closed =
            close_unpublished_maker_order(&pool, order_id, Status::Expired, Action::Canceled, None)
                .await
                .unwrap();

        assert!(!closed);
        assert_eq!(
            load_order(&pool, order_id).await.status,
            Status::WaitingMakerBond.to_string()
        );
    }

    #[tokio::test]
    async fn a_payment_after_the_close_cannot_lock_the_bond() {
        // The close committed first; LND reports the maker's payment a
        // moment later. The bond must not lock (the close's release refunds
        // it), and the closed order must stay closed.
        init_test_settings();
        let pool = setup_pool().await;
        let (order_id, _) = waiting_maker_bond_order(&pool, BondState::Requested).await;
        sqlx::query("UPDATE bonds SET hash = ? WHERE order_id = ?")
            .bind("c".repeat(64))
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(Status::Expired.to_string())
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();

        on_bond_invoice_accepted(&"c".repeat(64), &pool, None)
            .await
            .expect("a lock that loses to the close is not an error");

        let after = find_bond_by_hash(&pool, &"c".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state, BondState::Requested.to_string());
        assert_eq!(
            load_order(&pool, order_id).await.status,
            Status::Expired.to_string()
        );
    }

    #[tokio::test]
    async fn canceled_callback_releases_last_bond_and_drops_to_pending() {
        // The last active taker bond is canceled by LND: the row flips
        // to Released and the order drops WaitingTakerBond → Pending.
        // The NIP-33 republish is best-effort and must not affect the
        // durable transitions in this harness.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(Status::WaitingTakerBond.to_string())
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();

        let mut b = make_bond(order_id, BondState::Requested);
        b.hash = Some("a".repeat(64));
        create_bond(&pool, b).await.unwrap();

        on_bond_invoice_canceled(&"a".repeat(64), &pool)
            .await
            .expect("cancel path returns Ok");

        let after = find_bond_by_hash(&pool, &"a".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.state, BondState::Released.to_string());
        assert!(after.released_at.is_some());

        let order = load_order(&pool, order_id).await;
        assert_eq!(order.status, Status::Pending.to_string());
    }

    #[tokio::test]
    async fn promote_taker_context_buy_order_fills_seller_side() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await; // kind 'buy'
        let order = load_order(&pool, order_id).await;

        let mut bond = make_bond(order_id, BondState::Locked);
        bond.pubkey = "s".repeat(64);
        bond.taker_identity = Some("i".repeat(64));
        bond.taker_trade_index = Some(3);
        bond.taker_fiat_amount = Some(55);
        bond.taker_amount = Some(4_000);
        bond.taker_fee = Some(9);
        bond.taker_dev_fee = Some(2);

        let updated = promote_taker_context_to_order(&pool, order, &bond, Utc::now().timestamp())
            .await
            .unwrap();
        assert_eq!(updated.seller_pubkey.as_deref(), Some(&*"s".repeat(64)));
        assert_eq!(
            updated.master_seller_pubkey.as_deref(),
            Some(&*"i".repeat(64))
        );
        assert_eq!(updated.trade_index_seller, Some(3));
        assert_eq!(updated.fiat_amount, 55);
        assert_eq!(updated.amount, 4_000);
        assert_eq!(updated.fee, 9);
        assert_eq!(updated.dev_fee, 2);
        // Buyer side untouched on a buy order.
        assert!(updated.buyer_pubkey.is_none());
    }

    #[tokio::test]
    async fn promote_taker_context_sell_order_fills_buyer_side_and_invoice() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("UPDATE orders SET kind = 'sell' WHERE id = ?")
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();
        let order = load_order(&pool, order_id).await;

        let mut bond = make_bond(order_id, BondState::Locked);
        bond.pubkey = "b".repeat(64);
        bond.taker_identity = Some("i".repeat(64));
        bond.taker_trade_index = Some(4);
        bond.taker_invoice = Some("lnbc1pTEST".to_string());

        let updated = promote_taker_context_to_order(&pool, order, &bond, Utc::now().timestamp())
            .await
            .unwrap();
        assert_eq!(updated.buyer_pubkey.as_deref(), Some(&*"b".repeat(64)));
        assert_eq!(
            updated.master_buyer_pubkey.as_deref(),
            Some(&*"i".repeat(64))
        );
        assert_eq!(updated.trade_index_buyer, Some(4));
        assert_eq!(updated.buyer_invoice.as_deref(), Some("lnbc1pTEST"));
        assert!(updated.seller_pubkey.is_none());
    }

    /// The promotion is a compare-and-swap: when the maker's cancel (or any
    /// other transition) committed first, the write must miss and the row
    /// must stay canceled — a full-row write here would resurrect it.
    #[tokio::test]
    async fn promote_taker_context_loses_cas_when_order_already_canceled() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("UPDATE orders SET status = 'canceled' WHERE id = ?")
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();
        let order = load_order(&pool, order_id).await;

        let mut bond = make_bond(order_id, BondState::Locked);
        bond.pubkey = "s".repeat(64);

        let result =
            promote_taker_context_to_order(&pool, order, &bond, Utc::now().timestamp()).await;
        assert!(
            result.is_err(),
            "a committed cancel must win over the bond promotion"
        );

        let after = load_order(&pool, order_id).await;
        assert_eq!(after.status, Status::Canceled.to_string());
        assert!(
            after.seller_pubkey.is_none(),
            "no taker context may be written past the pre-trade window"
        );
    }

    /// A taker bond that reaches `Locked` against an already-canceled
    /// order (maker cancel won the race, or the cancel-side release hit a
    /// transient LND failure) must be released and its owner notified —
    /// never left locked until the bond invoice's CLTV expiry. Without
    /// LND the release attempt itself fails here, but the notification is
    /// unconditional.
    #[tokio::test]
    async fn accepted_bond_on_canceled_order_notifies_and_skips_resume() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("UPDATE orders SET status = 'canceled' WHERE id = ?")
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();
        let bond = make_bond(order_id, BondState::Locked);
        create_bond(&pool, bond).await.unwrap();

        on_bond_invoice_accepted(&"c".repeat(64), &pool, None)
            .await
            .expect("cancel-observation path returns Ok");

        assert!(
            count_msgs(order_id, Action::Canceled).await > 0,
            "the taker must be told the trade is dead"
        );
        let order = load_order(&pool, order_id).await;
        assert_eq!(order.status, Status::Canceled.to_string());
        assert!(
            order.buyer_pubkey.is_none() && order.seller_pubkey.is_none(),
            "no resume may happen on a canceled order"
        );
    }

    /// #1084: the maker-bond guardian (or the order's own expiration)
    /// closed the take window while the taker was paying their bond. The
    /// expiry job ends the order on its next tick; a lock landing first
    /// must not start the trade, and the taker must be told.
    #[tokio::test]
    async fn accepted_taker_bond_after_the_take_window_closed_starts_no_trade() {
        // Arrange
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await; // kind 'buy': the taker sells
        sqlx::query("UPDATE orders SET status = ?, expires_at = ? WHERE id = ?")
            .bind(Status::WaitingTakerBond.to_string())
            .bind(Utc::now().timestamp() - 60)
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();
        let bond = make_bond(order_id, BondState::Locked);
        create_bond(&pool, bond).await.unwrap();

        // Act
        on_bond_invoice_accepted(&"c".repeat(64), &pool, None)
            .await
            .expect("a closed take window is not an error");

        // Assert
        assert!(
            count_msgs(order_id, Action::Canceled).await > 0,
            "the taker must be told the take is dead"
        );
        let order = load_order(&pool, order_id).await;
        assert_eq!(order.status, Status::WaitingTakerBond.to_string());
        assert!(
            order.seller_pubkey.is_none(),
            "no taker context may be promoted past the take window"
        );
    }

    #[tokio::test]
    async fn resume_take_errors_on_bad_kind_and_missing_pubkeys() {
        init_test_settings();
        let pool = setup_pool().await;
        let my_keys = Keys::generate();

        // Unparseable order kind.
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let mut order = load_order(&pool, order_id).await;
        order.kind = "bogus".to_string();
        assert!(resume_take_after_bond(&pool, order, &my_keys, None)
            .await
            .is_err());

        // Buy order without buyer pubkey.
        let order = load_order(&pool, order_id).await;
        assert!(order.buyer_pubkey.is_none());
        assert!(resume_take_after_bond(&pool, order, &my_keys, None)
            .await
            .is_err());

        // Buy order with buyer but no seller.
        let mut order = load_order(&pool, order_id).await;
        order.buyer_pubkey = Some(Keys::generate().public_key().to_string());
        assert!(resume_take_after_bond(&pool, order, &my_keys, None)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn resume_take_buy_order_fails_at_hold_invoice_without_lnd() {
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let mut order = load_order(&pool, order_id).await;
        order.buyer_pubkey = Some(Keys::generate().public_key().to_string());
        order.seller_pubkey = Some(Keys::generate().public_key().to_string());

        let result = resume_take_after_bond(&pool, order, &Keys::generate(), None).await;
        assert!(result.is_err(), "show_hold_invoice requires LND");
    }

    #[tokio::test]
    async fn resume_take_sell_order_with_invoice_fails_without_lnd() {
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("UPDATE orders SET kind = 'sell' WHERE id = ?")
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();
        let mut order = load_order(&pool, order_id).await;
        order.buyer_pubkey = Some(Keys::generate().public_key().to_string());
        order.seller_pubkey = Some(Keys::generate().public_key().to_string());
        order.buyer_invoice = Some("lnbc1pWHATEVER".to_string());

        let result = resume_take_after_bond(&pool, order, &Keys::generate(), None).await;
        assert!(result.is_err(), "show_hold_invoice requires LND");
    }

    #[tokio::test]
    async fn resume_take_sell_order_without_invoice_asks_buyer_for_one() {
        // Sell take without a buyer invoice: the resume flips the order
        // to WaitingBuyerInvoice, messages the buyer, and persists — no
        // LND involved on this leg, so it completes end-to-end.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("UPDATE orders SET kind = 'sell' WHERE id = ?")
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();
        let mut order = load_order(&pool, order_id).await;
        let buyer = Keys::generate().public_key();
        order.buyer_pubkey = Some(buyer.to_string());
        order.seller_pubkey = Some(Keys::generate().public_key().to_string());

        let before = count_msgs(order_id, Action::AddInvoice).await;
        resume_take_after_bond(&pool, order, &Keys::generate(), None)
            .await
            .expect("waiting-buyer-invoice leg has no LND dependency");
        let after = count_msgs(order_id, Action::AddInvoice).await;
        assert_eq!(after - before, 1, "buyer must be asked for an invoice");

        let persisted = load_order(&pool, order_id).await;
        assert_eq!(persisted.status, Status::WaitingBuyerInvoice.to_string());
    }

    #[tokio::test]
    async fn resume_take_without_invoice_misses_once_the_take_window_closed() {
        // The window closes between the check that follows the bond lock and
        // this write, e.g. LND cancels the maker bond (#1190). The order must
        // stay where the expiry job can end it.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("UPDATE orders SET kind = 'sell', status = ?, expires_at = ? WHERE id = ?")
            .bind(Status::WaitingTakerBond.to_string())
            .bind(Utc::now().timestamp())
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();
        let mut order = load_order(&pool, order_id).await;
        order.buyer_pubkey = Some(Keys::generate().public_key().to_string());
        order.seller_pubkey = Some(Keys::generate().public_key().to_string());

        let result = resume_take_after_bond(&pool, order, &Keys::generate(), None).await;

        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::NotAllowedByStatus))
        ));
        let persisted = load_order(&pool, order_id).await;
        assert_eq!(persisted.status, Status::WaitingTakerBond.to_string());
    }

    #[tokio::test]
    async fn release_bonds_for_order_or_warn_swallows_db_error() {
        // Force `release_bonds_for_order` itself to error (not just an
        // individual bond release) by dropping the `bonds` table out
        // from under `find_active_bonds_for_order`. The `_or_warn`
        // wrapper must log and swallow it, never propagate or panic.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DROP TABLE bonds")
            .execute(&pool)
            .await
            .unwrap();

        release_bonds_for_order_or_warn(&pool, order_id, "unit_test").await;
    }

    #[tokio::test]
    async fn release_taker_bonds_for_order_or_warn_swallows_db_error() {
        // Same DB-error swallow contract for the retain-makers variant
        // used by the waiting-timeout republish path.
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DROP TABLE bonds")
            .execute(&pool)
            .await
            .unwrap();

        release_taker_bonds_for_order_or_warn(&pool, order_id, "unit_test").await;
    }

    #[tokio::test]
    async fn accepted_callback_noop_when_bond_vanishes_after_lock_cas() {
        // Deterministic stand-in for the bond row disappearing between
        // the Requested→Locked CAS and the immediately following
        // re-read: a trigger deletes the row the instant it locks. The
        // re-read then sees `None` and the callback must no-op rather
        // than error.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        sqlx::query(
            "CREATE TRIGGER vanish_after_lock AFTER UPDATE OF state ON bonds \
             WHEN NEW.state = 'locked' \
             BEGIN DELETE FROM bonds WHERE id = NEW.id; END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let mut b = make_bond(order_id, BondState::Requested);
        b.hash = Some("a".repeat(64));
        create_bond(&pool, b).await.unwrap();

        on_bond_invoice_accepted(&"a".repeat(64), &pool, None)
            .await
            .expect("bond vanishing after the lock CAS must no-op, not error");
    }

    #[tokio::test]
    async fn accepted_callback_warns_when_enumerating_losers_fails() {
        // After winning the lock, the callback enumerates every other
        // still-`Requested` bond on the order via
        // `find_active_bonds_for_order` (a `SELECT *` multi-row fetch).
        // Plant a sibling row whose `amount_sats` can't decode as `i64`
        // (SQLite stores the literal as TEXT under INTEGER affinity
        // since it isn't numeric) — `find_active_bonds_for_order` fails
        // to decode it and errors, while `find_bond_by_hash` (single row
        // keyed by a *different* hash) never touches it. This exercises
        // the warn-and-continue-with-empty-vec branch without dropping
        // the whole table (which would also break the winner's own
        // lookups).
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        let mut w = make_bond(order_id, BondState::Requested);
        w.hash = Some("a".repeat(64));
        create_bond(&pool, w).await.unwrap();

        sqlx::query(
            "INSERT INTO bonds (id, order_id, pubkey, role, amount_sats, state, created_at) \
             VALUES (?, ?, ?, 'taker', 'not-a-number', 'requested', ?)",
        )
        .bind(Uuid::new_v4())
        .bind(order_id)
        .bind("z".repeat(64))
        .bind(Utc::now().timestamp())
        .execute(&pool)
        .await
        .unwrap();

        // The winner's own Locked transition and the resume attempt
        // proceed regardless of the loser-enumeration failure; resume
        // then fails in this harness (no LND/keys), so the overall call
        // still errors — the load-bearing assertion is that the winner
        // is durably Locked despite the enumeration error.
        let _ = on_bond_invoice_accepted(&"a".repeat(64), &pool, None).await;

        let w_after = find_bond_by_hash(&pool, &"a".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(w_after.state, BondState::Locked.to_string());
    }

    #[tokio::test]
    async fn accepted_callback_winner_warns_when_sibling_release_fails() {
        // Unlike the hashless-sibling happy path exercised elsewhere, a
        // losing sibling WITH a hash forces `release_bond` to hit LND
        // (unreachable in this harness) and fail transiently. The
        // tear-down loop must still notify the loser and keep going
        // (warn, not propagate) instead of aborting the whole teardown.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        let mut w = make_bond(order_id, BondState::Requested);
        w.hash = Some("a".repeat(64));
        create_bond(&pool, w).await.unwrap();

        let mut s = make_bond(order_id, BondState::Requested);
        s.pubkey = Keys::generate().public_key().to_string();
        s.hash = Some("b".repeat(64));
        create_bond(&pool, s).await.unwrap();

        let before = count_msgs(order_id, Action::Canceled).await;
        let _ = on_bond_invoice_accepted(&"a".repeat(64), &pool, None).await;
        let after = count_msgs(order_id, Action::Canceled).await;
        assert_eq!(
            after - before,
            1,
            "sibling must still be notified despite the release failure"
        );

        let s_after = find_bond_by_hash(&pool, &"b".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            s_after.state,
            BondState::Requested.to_string(),
            "release failed transiently (no LND) → sibling stays active for retry"
        );
    }

    #[tokio::test]
    async fn accepted_callback_skips_resume_when_bond_flips_away_from_locked_via_trigger() {
        // Deterministic stand-in for the exceedingly narrow race where
        // the winning CAS's own re-read observes a state that already
        // moved past `Locked` (e.g. a same-tick release elsewhere). A
        // trigger flips the row to `released` the instant it locks, so
        // `result.rows_affected() == 1` (this statement won the CAS) but
        // the re-read sees `current_state != Locked` — the tear-down
        // loop still runs (no other siblings here), then the callback
        // must bail out before attempting the resume.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        sqlx::query(
            "CREATE TRIGGER flip_after_lock AFTER UPDATE OF state ON bonds \
             WHEN NEW.state = 'locked' \
             BEGIN UPDATE bonds SET state = 'released' WHERE id = NEW.id AND state = 'locked'; END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let mut b = make_bond(order_id, BondState::Requested);
        b.hash = Some("a".repeat(64));
        create_bond(&pool, b).await.unwrap();

        on_bond_invoice_accepted(&"a".repeat(64), &pool, None)
            .await
            .expect("post-lock state flip must bail out before resume, not error");

        let after = find_bond_by_hash(&pool, &"a".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            after.state,
            BondState::Released.to_string(),
            "trigger-induced flip must be the durable end state"
        );
    }

    #[tokio::test]
    async fn maker_accepted_noop_when_bond_vanishes_after_lock_cas() {
        // Maker-bond counterpart of the taker-side vanish-after-lock
        // test: the row disappears between the plain `Requested→Locked`
        // CAS and the immediately following re-read.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        sqlx::query(
            "CREATE TRIGGER vanish_maker_after_lock AFTER UPDATE OF state ON bonds \
             WHEN NEW.state = 'locked' \
             BEGIN DELETE FROM bonds WHERE id = NEW.id; END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let mut maker = Bond::new_requested(order_id, "m".repeat(64), BondRole::Maker, 1_000);
        maker.hash = Some("e".repeat(64));
        create_bond(&pool, maker).await.unwrap();

        on_bond_invoice_accepted(&"e".repeat(64), &pool, None)
            .await
            .expect("maker bond vanishing after the lock CAS must no-op, not error");
    }

    #[tokio::test]
    async fn maker_accepted_errors_on_missing_order_row() {
        // Maker-bond counterpart of
        // `accepted_callback_errors_on_missing_order_row`: the bond row
        // is durably Locked but its order vanished — an invariant
        // violation that must surface as an error, not a panic.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;

        let mut maker = Bond::new_requested(order_id, "m".repeat(64), BondRole::Maker, 1_000);
        maker.hash = Some("e".repeat(64));
        create_bond(&pool, maker).await.unwrap();

        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM orders WHERE id = ?")
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();

        let result = on_bond_invoice_accepted(&"e".repeat(64), &pool, None).await;
        assert!(result.is_err(), "missing order row must error (maker path)");
    }

    #[tokio::test]
    async fn canceled_callback_swallows_maybe_drop_db_error() {
        // Force `maybe_drop_waiting_taker_bond`'s status-flip UPDATE to
        // fail by dropping the `orders` table out from under it (the
        // bond row itself lives in `bonds`, untouched, so the release
        // half of `on_bond_invoice_canceled` still completes). The
        // failure must be warn-logged, not propagated: the bond release
        // is the load-bearing invariant of this callback.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(Status::WaitingTakerBond.to_string())
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();

        let mut b = make_bond(order_id, BondState::Requested);
        b.hash = Some("a".repeat(64));
        create_bond(&pool, b).await.unwrap();

        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DROP TABLE orders")
            .execute(&pool)
            .await
            .unwrap();

        on_bond_invoice_canceled(&"a".repeat(64), &pool)
            .await
            .expect("db error dropping status back to Pending must not propagate");

        let after = find_bond_by_hash(&pool, &"a".repeat(64))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            after.state,
            BondState::Released.to_string(),
            "bond release itself must remain durable despite the downstream DB error"
        );
    }

    #[tokio::test]
    async fn maybe_drop_waiting_taker_bond_noop_when_order_vanishes_after_transition() {
        // Deterministic stand-in for the order row disappearing between
        // the CAS that drops it to `Pending` and the subsequent re-read
        // used to build the NIP-33 republish: a trigger deletes the row
        // the instant it flips to `pending`.
        init_test_settings();
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(Status::WaitingTakerBond.to_string())
            .bind(order_id)
            .execute(&pool)
            .await
            .unwrap();

        sqlx::query(
            "CREATE TRIGGER vanish_after_pending AFTER UPDATE OF status ON orders \
             WHEN NEW.status = 'pending' \
             BEGIN DELETE FROM orders WHERE id = NEW.id; END",
        )
        .execute(&pool)
        .await
        .unwrap();

        maybe_drop_waiting_taker_bond(&pool, order_id)
            .await
            .expect("missing order after the drop-to-Pending CAS must no-op, not error");
    }

    #[tokio::test]
    async fn maybe_drop_waiting_taker_bond_republishes_and_persists_event_id() {
        // Full success path: the CAS wins, the fresh order carries a
        // resolvable identity (`master_buyer_pubkey == buyer_pubkey`, so
        // the reputation lookup's "no such user" fallback short-circuits
        // to a default rating instead of erroring), and `NOSTR_CLIENT`
        // being uninitialized in this harness is handled gracefully by
        // `update_order_event` (it skips the send, doesn't error) — so
        // the whole republish completes and the new `event_id` is
        // persisted back onto the order row.
        init_test_settings();
        let pool = setup_pool().await;
        // `get_ratings_for_pending_order` (reached via `update_order_event`
        // for a `Pending` republish) reads the *global* DB pool, not the
        // pool passed to this function. Best-effort install ours (a
        // sibling test file may have already won this OnceCell with an
        // unrelated pool — that's fine, `is_user_present` just needs to
        // fail-not-found there too, which it will for our random pubkey).
        let _ = crate::config::DB_POOL.set(Arc::new(pool.clone()));
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await; // kind 'buy'
        let same_pubkey = Keys::generate().public_key().to_string();
        sqlx::query(
            "UPDATE orders SET status = ?, buyer_pubkey = ?, master_buyer_pubkey = ? WHERE id = ?",
        )
        .bind(Status::WaitingTakerBond.to_string())
        .bind(&same_pubkey)
        .bind(&same_pubkey)
        .bind(order_id)
        .execute(&pool)
        .await
        .unwrap();

        maybe_drop_waiting_taker_bond(&pool, order_id)
            .await
            .expect("republish path must not propagate");

        let order = load_order(&pool, order_id).await;
        assert_eq!(order.status, Status::Pending.to_string());
        assert!(
            !order.event_id.is_empty(),
            "event_id must be persisted after a successful republish"
        );
    }

    // ── release_bond_if_order_closed (CAS lost to a cancel) ─────────────

    async fn set_status(pool: &Pool<Sqlite>, order_id: Uuid, status: Status) {
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(status.to_string())
            .bind(order_id)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn queued_actions_for(pubkey: &str) -> Vec<Action> {
        let pk = PublicKey::from_str(pubkey).unwrap();
        crate::config::MESSAGE_QUEUES
            .queue_order_msg
            .read()
            .await
            .iter()
            .filter(|(_, dest)| *dest == pk)
            .map(|(m, _)| m.get_inner_message_kind().action.clone())
            .collect()
    }

    /// The operator (or the maker) cancelled between the take handler's
    /// status read and the bond insert: the `Requested` bond is released
    /// and the taker told, instead of an open hold invoice lingering until
    /// CLTV expiry.
    #[tokio::test]
    async fn cas_lost_to_admin_cancel_releases_requested_bond_and_notifies_taker() {
        let pool = setup_pool().await;
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id).await;
        let taker = Keys::generate().public_key().to_string();
        let mut bond = Bond::new_requested(order_id, taker.clone(), BondRole::Taker, 1_500);
        bond.hash = None; // no LND in unit tests; release is a DB flip
        let bond = bond.create(&pool).await.unwrap();
        set_status(&pool, order_id, Status::CanceledByAdmin).await;

        let closed = release_bond_if_order_closed(&pool, &bond).await;

        assert!(closed);
        let stored = Bond::by_id(&pool, bond.id).await.unwrap().unwrap();
        assert_eq!(stored.state, BondState::Released.to_string());
        assert!(queued_actions_for(&taker).await.contains(&Action::Canceled));
    }

    /// Lost to a sibling take (order parked at `WaitingTakerBond`) or to a
    /// fast lock (`WaitingPayment`): the bond is still a live candidate and
    /// must be left alone.
    #[tokio::test]
    async fn cas_lost_to_a_live_transition_keeps_the_bond() {
        let pool = setup_pool().await;
        for status in [Status::WaitingTakerBond, Status::WaitingPayment] {
            let order_id = Uuid::new_v4();
            insert_order(&pool, order_id).await;
            let taker = Keys::generate().public_key().to_string();
            let mut bond = Bond::new_requested(order_id, taker.clone(), BondRole::Taker, 1_500);
            bond.hash = None;
            let bond = bond.create(&pool).await.unwrap();
            set_status(&pool, order_id, status).await;

            let closed = release_bond_if_order_closed(&pool, &bond).await;

            assert!(!closed, "{status}: order is live, bond must stay");
            let stored = Bond::by_id(&pool, bond.id).await.unwrap().unwrap();
            assert_eq!(stored.state, BondState::Requested.to_string());
            assert!(queued_actions_for(&taker).await.is_empty());
        }
    }
}
