//! Phase 2 — solver-directed dispute slash.
//!
//! Translates a [`BondResolution`] payload carried by `Action::AdminSettle`
//! / `Action::AdminCancel` into concrete bond transitions:
//!
//! - **Slashed sides** have their hold invoice **immediately settled**
//!   (`settle_hold_invoice(preimage)`) and the row moves
//!   `Locked` → `PendingPayout`, with `slashed_reason`, `slashed_at`, and
//!   `node_share_sats` snapshotted in the same `UPDATE` so a later config
//!   change or daemon restart cannot rebalance the split. The HTLC is
//!   claimed by Mostro **here**, not asynchronously by Phase 3.
//! - **Non-slashed sides** are released exactly as Phase 1 did
//!   (`cancel_hold_invoice` + state = `Released`).
//!
//! The recipient payout (asking the winning counterparty for a bolt11,
//! `send_payment` retries, forfeiture on the long-stop window) is still
//! the job of Phase 3 (`job_process_bond_payouts`). Phase 3 no longer
//! settles HTLCs — by the time it picks up a `PendingPayout` row, the
//! sats are already in Mostro's wallet.
//!
//! ## Flow contract
//!
//! Handlers (`admin_settle_action`, `admin_cancel_action`) call
//! [`validate_bond_resolution`] **before** any trade-side mutation. If the
//! solver requested `slash_*=true` for a side with no `Locked` bond row,
//! the validator returns `MostroCantDo(InvalidPayload)`; the handler
//! propagates that and the trade resolution does not run — the solver
//! resends a corrected payload. After the trade-side mutation succeeds,
//! the handler calls [`apply_bond_resolution`] to perform the transitions.
//!
//! ## Feature-gate behaviour
//!
//! These functions are safe to call even when the anti-abuse bond feature
//! is disabled. `find_active_bonds_for_order` returns an empty set when
//! no bonds exist for the order, and both functions then no-op. This
//! preserves the Phase 1 invariant that a `null` payload + no bond rows
//! yields exactly the legacy behaviour.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;

use chrono::Utc;
use fedimint_tonic_lnd::lnrpc::invoice::InvoiceState;
use mostro_core::db::Crud;
use mostro_core::error::{
    CantDoReason,
    MostroError::{self, MostroCantDo, MostroInternalErr},
    ServiceError,
};
use mostro_core::message::{Action, BondResolution, Message, Payload};
use mostro_core::order::{Kind, Order, SmallOrder, Status};
use nostr_sdk::prelude::PublicKey;
use sqlx::{Pool, Sqlite};
use tracing::{error, info, warn};
use uuid::Uuid;

use super::db::{
    find_active_bonds_for_order, find_child_slashes_for_parent, find_maker_bond_for_order,
    find_range_root_order,
};
use super::flow::{
    release_bond, release_bonds_for_order_or_warn, release_taker_bonds_for_order_or_warn,
};
use super::math::compute_node_share;
use super::model::Bond;
use super::types::{BondRole, BondSlashReason, BondState};
use crate::config::settings::Settings;
use crate::config::types::AntiAbuseBondSettings;
use crate::lightning::LndConnector;
use crate::util::enqueue_order_msg;

/// Minimal LND-side capability the slash path needs: settle a hold
/// invoice by preimage. Mirrors the [`crate::app::cancel::CancelLightning`]
/// pattern so tests can pass a stub instead of a live `LndConnector`.
pub trait SettleLightning {
    fn settle_hold_invoice<'a>(
        &'a mut self,
        preimage: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), MostroError>> + Send + 'a>>;
}

impl SettleLightning for LndConnector {
    fn settle_hold_invoice<'a>(
        &'a mut self,
        preimage: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), MostroError>> + Send + 'a>> {
        Box::pin(async move {
            LndConnector::settle_hold_invoice(self, preimage)
                .await
                .map(|_| ())
        })
    }
}

/// Classify a `settle_hold_invoice` failure: an "already settled"
/// response is treated as success so admin retries (where the row is
/// still `Locked` but the HTLC is already claimed) drive the bond into
/// `PendingPayout` instead of looping forever on a benign error.
pub(super) fn is_already_settled_error(err: &MostroError) -> bool {
    let s = err.to_string().to_lowercase();
    s.contains("already settled")
        || s.contains("invoice already settled")
        || s.contains("code=alreadyexists")
}

/// Classify a SQLite error as a UNIQUE-constraint violation. sqlx 0.6's
/// `DatabaseError` exposes the extended result code (2067 =
/// `SQLITE_CONSTRAINT_UNIQUE`) and the driver message; either is sufficient.
/// Used so the partial UNIQUE index on `(parent_bond_id, child_order_id)`
/// (migration `20260611120000`) collapses a forced duplicate slice slash into
/// the same idempotent no-op as the `INSERT ... WHERE NOT EXISTS` guard.
pub(super) fn is_unique_violation(err: &sqlx::Error) -> bool {
    err.as_database_error().is_some_and(|d| {
        d.code().as_deref() == Some("2067")
            || d.message()
                .to_lowercase()
                .contains("unique constraint failed")
    })
}

/// Which trade-flow side a slash flag is targeting. Internal helper —
/// callers think in `BondResolution::slash_seller` / `slash_buyer`
/// terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Seller,
    Buyer,
}

/// Extract a [`BondResolution`] from an admin message, defaulting to
/// "release all bonds" when the payload is absent, `null`, or carries
/// a different shape.
///
/// `MessageKind::verify` upstream already rejects `BondResolution` on
/// actions other than `AdminSettle` / `AdminCancel` (see `mostro-core`
/// 0.11.0 §verify), so by the time we're here the only "wrong shape"
/// case is the legitimate "no payload at all" — admin clients on the
/// pre-Phase-2 wire format. Defaulting to `false`/`false` is the
/// behaviour Phase 1 had.
pub fn extract_bond_resolution(msg: &Message) -> BondResolution {
    match &msg.get_inner_message_kind().payload {
        Some(Payload::BondResolution(br)) => br.clone(),
        _ => BondResolution {
            slash_seller: false,
            slash_buyer: false,
        },
    }
}

/// Pre-flight validation for a [`BondResolution`] payload.
///
/// Must be called **before** any trade-side mutation
/// (`settle_seller_hold_invoice`, `cancel_hold_invoice`,
/// `update_order_event`, …): if validation fails, the admin handler
/// returns `MostroCantDo(InvalidPayload)` and the trade itself is not
/// settled or cancelled. The solver is expected to resend a corrected
/// directive — see §7.3 step 3 of `docs/ANTI_ABUSE_BOND.md`.
///
/// Returns:
/// - `Ok(())` when no slash is requested (`null` payload ≡ both flags
///   `false`), or when every requested slash maps to a side with a
///   `Locked` bond row.
/// - `Err(MostroCantDo(InvalidPayload))` when any requested slash targets
///   a side that has no `Locked` bond. This naturally covers
///   "feature disabled / `apply_to=none` / no bond posted" without a
///   separate config check — the absence of the row is the signal.
pub async fn validate_bond_resolution(
    pool: &Pool<Sqlite>,
    order: &Order,
    resolution: &BondResolution,
) -> Result<(), MostroError> {
    if !resolution.slash_seller && !resolution.slash_buyer {
        return Ok(());
    }
    let bonds = find_active_bonds_for_order(pool, order.id).await?;
    let is_range = order_has_range_maker_bond(pool, order).await?;
    if resolution.slash_seller
        && resolve_slash_target(pool, order, &bonds, Side::Seller, is_range)
            .await?
            .is_none()
    {
        return Err(MostroCantDo(CantDoReason::InvalidPayload));
    }
    if resolution.slash_buyer
        && resolve_slash_target(pool, order, &bonds, Side::Buyer, is_range)
            .await?
            .is_none()
    {
        return Err(MostroCantDo(CantDoReason::InvalidPayload));
    }
    Ok(())
}

/// Is the bonded party on `side` the **maker** (vs the taker) for this
/// order? §3.1: a `sell` order's maker is the seller; a `buy` order's
/// maker is the buyer.
fn side_is_maker(order: &Order, side: Side) -> Result<bool, MostroError> {
    let kind = order.get_order_kind().map_err(MostroInternalErr)?;
    Ok(matches!(
        (kind, side),
        (Kind::Sell, Side::Seller) | (Kind::Buy, Side::Buyer)
    ))
}

/// Resolve the `Locked` bond a slash flag targets, owned so callers don't
/// juggle borrow lifetimes across the range-root fallback.
///
/// Resolution order:
/// 1. **Pubkey match on this order's active bonds** ([`resolve_locked_bond`]
///    via the §3.1 buyer/seller → trade-pubkey lookup). This covers taker
///    bonds and a non-range / first-slice maker bond (which lives on the
///    order itself).
/// 2. **Range-root fallback** — only for the *maker* side of a range order
///    whose slash landed on a descendant slice (the maker bond lives on the
///    range root, not the slice). Walks `range_parent_id` via
///    [`find_maker_bond_for_order`].
/// 3. **Maker-role fallback** — for the *maker* side of a non-range order,
///    the `Locked` maker bond on this order whatever its `pubkey` says. A
///    maker who rotated their trade key before the rotation moved the bond
///    along left it under the old key, and the pubkey match
///    alone would let that maker escape every slash.
async fn resolve_slash_target(
    pool: &Pool<Sqlite>,
    order: &Order,
    bonds: &[Bond],
    side: Side,
    is_range: bool,
) -> Result<Option<Bond>, MostroError> {
    let is_maker = side_is_maker(order, side)?;
    let role = if is_maker {
        BondRole::Maker
    } else {
        BondRole::Taker
    };
    if let Some(b) = resolve_locked_bond(order, bonds, side, role) {
        return Ok(Some(b.clone()));
    }
    if !is_maker {
        return Ok(None);
    }
    let locked = BondState::Locked.to_string();
    if is_range {
        if let Some(b) = find_maker_bond_for_order(pool, order).await? {
            if b.state == locked {
                return Ok(Some(b));
            }
        }
        return Ok(None);
    }
    let maker_role = BondRole::Maker.to_string();
    Ok(bonds
        .iter()
        .find(|b| b.role == maker_role && b.state == locked && b.parent_bond_id.is_none())
        .cloned())
}

/// Apply a validated [`BondResolution`] to every active bond on the order.
///
/// For each currently active bond:
/// - if the bond's owner is on the slashed side(s), record the slash
///   (CAS `state='locked' → state='pending-settle'`, writing
///   `slashed_reason`, `node_share_sats` and `payout_recipient` in the
///   same statement), **settle the hold invoice**
///   (`settle_hold_invoice(preimage)`, claiming the sats into Mostro's
///   wallet) and then CAS `state='pending-settle' →
///   state='pending-payout'`, which stamps `slashed_at`. The split
///   snapshot is intentionally frozen when the slash is recorded —
///   Phase 3's payout job never reads `slash_node_share_pct` from
///   config; it reads `node_share_sats` from the row.
/// - otherwise, release the bond exactly as Phase 1 did
///   (`cancel_hold_invoice` + state = `Released`).
///
/// **Ordering invariant**: the slash is recorded before the settle, and
/// the row reaches `PendingPayout` only after the settle succeeds. The
/// admin handler closes the dispute right after this call and its status
/// guard rejects a second resolution, so a slash that only lived in the
/// solver's message would be lost with a failed settle. If settle fails
/// (and is not the benign "already settled" idempotent case), the row
/// stays `PendingSettle` and [`retry_pending_settles`] re-runs the
/// settle; the payout job never sees a row whose HTLC is still
/// encumbered.
///
/// Idempotent: a bond that already moved out of `Locked` (e.g. a
/// duplicate admin call or a concurrent path) is left untouched by the
/// CAS, and the loop continues to the next bond. Settling an
/// already-settled HTLC is also benign (LND returns AlreadyExists,
/// which [`is_already_settled_error`] classifies as success).
///
/// `reason` is `LostDispute` in Phase 2 (called from admin handlers);
/// Phase 4 (timeout slash) will reuse this helper with `Timeout`.
///
/// Returns the bond rows whose slash is *confirmed*, so the caller can send
/// each a best-effort `Action::BondSlashed` forfeiture notice (#768). A
/// failed settle (bond left `PendingSettle`) yields no row, so the notice
/// is never untruthful — the retry job sends it once the slash lands; an
/// idempotent admin retry yields none either,
/// so a winner is never re-notified. Range rows carry the slice amount, all
/// others the full bond amount.
pub async fn apply_bond_resolution<L: SettleLightning + Send>(
    pool: &Pool<Sqlite>,
    ln_client: &mut L,
    order: &Order,
    resolution: &BondResolution,
    reason: BondSlashReason,
) -> Result<Vec<Bond>, MostroError> {
    // Active bonds attached to *this* order — i.e. the taker bond(s) on
    // this slice. The maker bond may live on a range root elsewhere and is
    // resolved separately via `find_maker_bond_for_order`.
    let active = find_active_bonds_for_order(pool, order.id).await?;

    // Snapshot the split percentage *once* per call. Phase 3 will read
    // `node_share_sats` off each row; we never recompute it after the
    // transition.
    let node_share_pct = Settings::get_bond().map_or(0.0, |c| c.slash_node_share_pct);

    // Is the maker bond governing this order a *range* bond (one HTLC sized
    // against `max_amount`, slashed proportionally per slice and settled
    // only at range close)? If so, the maker bond must never be settled or
    // released inline here — `resolve_range_maker_bond_at_close` owns its
    // HTLC. We still record a proportional child slash row below.
    let is_range = order_has_range_maker_bond(pool, order).await?;

    // Track the bonds we slashed inline (via `slash_one`) so the release
    // sweep at the end skips them. Range maker slashes don't go here — the
    // parent HTLC stays `Locked` and is excluded from the sweep by the
    // `is_range` guard instead.
    let mut slashed_ids: HashSet<Uuid> = HashSet::new();

    // Rows worth a `BondSlashed` forfeiture notice — only the slashes that
    // are *confirmed* to have landed, so the caller never tells a user
    // their bond was forfeited while the HTLC is still theirs (a failed
    // settle leaves the bond `PendingSettle` for the retry job). Non-range rows carry the
    // full bond amount; range rows carry the slice's proportional amount.
    // Mirrors `slash_or_release_on_timeout`'s `slashed_row` (#768).
    let mut notify_rows: Vec<Bond> = Vec::new();

    for (flag, side) in [
        (resolution.slash_seller, Side::Seller),
        (resolution.slash_buyer, Side::Buyer),
    ] {
        if !flag {
            continue;
        }
        // No-op if no Locked bond resolves: validation should have run
        // before any trade-side mutation. Reaching here with a missing bond
        // means a concurrent path raced between validate and apply — the
        // release sweep below handles whatever remains safely.
        let Some(target) = resolve_slash_target(pool, order, &active, side, is_range).await? else {
            continue;
        };
        if is_range && side_is_maker(order, side)? {
            // Phase 6: the maker bond on a range order is slashed
            // proportionally per slice — record a child row and leave the
            // parent HTLC `Locked`. The single settle happens at range close
            // (`resolve_range_maker_bond_at_close`, called by the admin
            // handler right after this returns). Only notify when this call
            // actually inserted the child row — an idempotent re-run must
            // not re-notify the maker for a slice already slashed.
            let root = find_range_root_order(pool, order.clone()).await?;
            let inserted =
                record_maker_slice_slash(pool, order, &root, &target, reason, node_share_pct)
                    .await?;
            if inserted {
                if let Some(child) = find_slice_slash_child(pool, target.id, order.id).await? {
                    notify_rows.push(child);
                }
            }
        } else {
            // Taker bond, or a non-range maker bond (Phase 2/5): settle the
            // HTLC inline. Skip the release sweep regardless of outcome —
            // a failed settle leaves the bond `PendingSettle` for the retry
            // job, never released. Queue a notice only when this call
            // finished the slash.
            let recipient = payout_recipient_of(order, &target, reason);
            let slashed =
                slash_one(pool, ln_client, &target, reason, node_share_pct, recipient).await?;
            slashed_ids.insert(target.id);
            if slashed {
                notify_rows.push(target.clone());
            }
        }
    }

    // Release the non-slashed bonds attached to this order. For a range
    // order the maker bond is deliberately retained: its HTLC spans the
    // whole range and is resolved (settled-at-close or released) by
    // `resolve_range_maker_bond_at_close` once the range terminates — the
    // admin handler calls that right after this function returns.
    let maker_role = BondRole::Maker.to_string();
    for bond in active.iter() {
        if slashed_ids.contains(&bond.id) {
            continue;
        }
        if is_range && bond.role == maker_role {
            continue;
        }
        if let Err(e) = release_bond(pool, bond).await {
            warn!(
                bond_id = %bond.id,
                order_id = %order.id,
                "apply_bond_resolution: release_bond failed: {}", e
            );
        }
    }

    Ok(notify_rows)
}

/// True when the maker bond governing `order` is a **range** bond — i.e.
/// the order's range root carries a `max_amount`. Range maker bonds use
/// the Phase 6 accumulate-and-settle-at-close path; everything else uses
/// the Phase 2/5 inline settle.
async fn order_has_range_maker_bond(
    pool: &Pool<Sqlite>,
    order: &Order,
) -> Result<bool, MostroError> {
    let root = find_range_root_order(pool, order.clone()).await?;
    Ok(root.max_amount.is_some())
}

/// Phase 4 — timeout-slash dispatch for the scheduler's
/// `job_cancel_orders`.
///
/// Given the **pre-cancel** snapshot of an order whose waiting-state
/// deadline elapsed, decide — from the waiting state alone (the §9.2
/// responsibility table) and the node's bond policy — whether the
/// responsible party's bond is slashed with `BondSlashReason::Timeout`,
/// or every bond on the order is simply released (the Phase 1 "always
/// release" behaviour).
///
/// Responsibility maps directly from the waiting state:
/// `WaitingBuyerInvoice → buyer`, `WaitingPayment → seller`. The
/// buyer/seller → bond-row resolution then reuses the §3.1 order-kind
/// mapping (a slash side is matched against `order.buyer_pubkey` /
/// `order.seller_pubkey`, with the Phase 6 range-root fallback for a
/// maker bond living on the range root). Phase 4 armed the taker side of
/// the §9.2 table; Phase 7 fills the maker-responsible rows — the gate
/// checks `apply_to` against the *responsible* party's posting role.
///
/// A slash happens **only** when all of the following hold:
/// - the feature is enabled, `slash_on_waiting_timeout = true`, and
///   `apply_to` covers the responsible party's posting role (taker since
///   Phase 4, maker since Phase 7);
/// - the order is in a waiting state;
/// - the responsible party holds a `Locked` bond.
///
/// A maker-responsible slash on a **range** order goes through the Phase 6
/// partial-slash path: a proportional child row is recorded and the parent
/// HTLC stays `Locked` (the single settle happens at range close — the
/// scheduler's cancel branch runs the close right after the order
/// terminates, with the reconciliation sweep as backstop). The returned
/// bond is then the *child* row, carrying the slice's slashed amount.
///
/// Otherwise every active bond is released. This preserves today's
/// behaviour when the feature is off, when the bond belongs to the
/// non-responsible party, or when no bond exists — and it is the path
/// that drains stray bonds left over from a previously-enabled period,
/// so it is **not** gated on the current feature flag.
///
/// Returns `Ok(Some(bond))` with the slashed bond row when this call
/// finished a timeout slash, so the caller can notify the slashed user;
/// `Ok(None)` otherwise. A slash whose settle failed is not lost: the bond
/// is left `PendingSettle` and [`retry_pending_settles`] settles it and
/// sends the notice later, so the caller moves the order on either way.
/// A `Some` return therefore guarantees the bond was really forfeited and
/// the notice is truthful.
///
/// `order` MUST carry the pre-cancel waiting status and the trade
/// pubkeys, and MUST be a *fresh* read whose timeout eligibility was just
/// re-confirmed (see `scheduler::reconfirm_timeout_eligibility`): blame
/// is assigned from `order.status`, so a stale snapshot taken before a
/// duty handoff would slash the wrong party. Call this from the
/// persist-success branch that replaces the
/// Phase 1 release call. `bond_cfg` is the node's `[anti_abuse_bond]`
/// config (the scheduler passes `Settings::get_bond()`); it is taken as a
/// parameter rather than read from the global so the gate is unit-testable
/// without mutating process-wide state.
/// Does a waiting-state timeout on this order **republish** it (return it
/// to the book in `Pending`) rather than cancel it outright?
///
/// Mirrors the republish branch of `scheduler::job_cancel_orders`:
/// `(WaitingBuyerInvoice, Sell)` and `(WaitingPayment, Buy)` republish —
/// in both the responsible party is the *taker*, so the maker stays
/// committed and the order goes back to the book. The complementary
/// `(WaitingBuyerInvoice, Buy)` / `(WaitingPayment, Sell)` cases cancel the
/// order (the responsible party is the *maker*). Keep this in sync with the
/// scheduler's match.
fn order_republishes_on_timeout(order: &Order) -> bool {
    matches!(
        (order.get_order_status(), order.get_order_kind()),
        (Ok(Status::WaitingBuyerInvoice), Ok(Kind::Sell))
            | (Ok(Status::WaitingPayment), Ok(Kind::Buy))
    )
}

/// Release the still-active bonds on a timed-out order, honouring the
/// republish-vs-cancel distinction: on a republish the maker's `Locked`
/// bond is retained (it follows the order's lifecycle), otherwise every
/// bond is released.
async fn release_on_timeout(pool: &Pool<Sqlite>, order_id: Uuid, republishes: bool) {
    if republishes {
        release_taker_bonds_for_order_or_warn(pool, order_id, "scheduler_timeout").await;
    } else {
        release_bonds_for_order_or_warn(pool, order_id, "scheduler_timeout").await;
    }
}

pub async fn slash_or_release_on_timeout<L: SettleLightning + Send>(
    pool: &Pool<Sqlite>,
    ln_client: &mut L,
    order: &Order,
    bond_cfg: Option<&AntiAbuseBondSettings>,
) -> Result<Option<Bond>, MostroError> {
    // Responsible side from the waiting state. Anything else is not a
    // Phase 4 trigger — release defensively and bail. (The scheduler only
    // calls this for waiting-state orders, but we never assume it.)
    let side = match order.get_order_status() {
        Ok(Status::WaitingBuyerInvoice) => Side::Buyer,
        Ok(Status::WaitingPayment) => Side::Seller,
        _ => {
            release_bonds_for_order_or_warn(pool, order.id, "scheduler_timeout").await;
            return Ok(None);
        }
    };

    // Will this timeout **republish** the order (return it to the book) or
    // **terminate** it? When the taker is the responsible party the order
    // goes back to `Pending` and is republished, so the maker's commitment
    // survives — its bond stays `Locked` and is resolved only when the
    // order itself terminates (completed / cancelled / `Pending` expiry).
    // Only the abandoning taker side is settled here. When the maker is
    // responsible the order is cancelled outright, so every bond is
    // released. This mirrors `scheduler::job_cancel_orders`' own
    // republish-vs-cancel split (keep the two in sync).
    let republishes = order_republishes_on_timeout(order);

    // Gate the slash per responsible role. `apply_to` is a posting-timing
    // switch: Phase 4 armed the taker side, Phase 7 widens to the maker —
    // the slash only arms when `apply_to` covers the *responsible* party's
    // posting role. When the gate is closed we still release — bonds left
    // over from a prior enabled period must drain regardless (but a
    // republish still retains the maker bond).
    let responsible_is_maker = side_is_maker(order, side)?;
    let slash_armed = bond_cfg.is_some_and(|c| {
        c.enabled
            && c.slash_on_waiting_timeout
            && if responsible_is_maker {
                c.apply_to.applies_to_maker()
            } else {
                c.apply_to.applies_to_taker()
            }
    });
    if !slash_armed {
        release_on_timeout(pool, order.id, republishes).await;
        return Ok(None);
    }

    // Does the responsible party hold a `Locked` bond? Phase 7: a range
    // order's maker bond lives on the range *root*, so the resolver must be
    // range-aware (`resolve_slash_target` falls back to the root walk for
    // the maker side; the taker side resolves on this order's bonds alone,
    // exactly as Phase 4 did).
    let bonds = find_active_bonds_for_order(pool, order.id).await?;
    let is_range = order_has_range_maker_bond(pool, order).await?;
    let Some(responsible) = resolve_slash_target(pool, order, &bonds, side, is_range).await? else {
        // Responsible party has no bond (e.g. the maker under
        // `apply_to = take`), or the bond already moved out of `Locked`.
        // No slash; release whatever is still active on the order
        // (retaining the maker bond on a republish).
        release_on_timeout(pool, order.id, republishes).await;
        return Ok(None);
    };

    // Slash the responsible bond, then resolve the remaining active bonds:
    // release them — but on a republish retain the maker's still-`Locked`
    // bond, which the abandoning taker's timeout must not disturb. (We
    // intentionally do **not** route this through `apply_bond_resolution`,
    // which always releases every non-slashed bond — that is correct for a
    // terminal dispute resolution but would wrongly release the maker on a
    // republish.)
    //
    // Two slash shapes (mirroring `apply_bond_resolution`):
    // - **Range maker** (Phase 7 × Phase 6): record a proportional child
    //   slash row and leave the parent HTLC `Locked` — the single settle
    //   happens at range close (`resolve_range_maker_bond_at_close`, run
    //   by the scheduler's cancel branch / reconciliation sweep once the
    //   order terminates). The notice-worthy row is the *child* (it carries
    //   the slice's slashed amount), and only when this call actually
    //   inserted it — an idempotent re-run must not re-notify.
    // - **Everything else** (taker, non-range maker): settle the HTLC
    //   inline via the Phase 2 `slash_one` primitive, which reports whether
    //   this call finished the slash; one whose settle failed is left
    //   `PendingSettle` for the retry job, which sends the notice.
    let node_share_pct = Settings::get_bond().map_or(0.0, |c| c.slash_node_share_pct);
    let slashed_row: Option<Bond> = if responsible_is_maker && is_range {
        let root = find_range_root_order(pool, order.clone()).await?;
        let inserted = record_maker_slice_slash(
            pool,
            order,
            &root,
            &responsible,
            BondSlashReason::Timeout,
            node_share_pct,
        )
        .await?;
        if inserted {
            find_slice_slash_child(pool, responsible.id, order.id).await?
        } else {
            None
        }
    } else {
        let recipient = payout_recipient_of(order, &responsible, BondSlashReason::Timeout);
        // Claim the slash only when this call finished it: a failed settle
        // leaves the bond `PendingSettle` for the retry job, which sends
        // the notice once the HTLC is really settled. We must never tell a
        // user their bond was forfeited while the HTLC is still theirs.
        slash_one(
            pool,
            ln_client,
            &responsible,
            BondSlashReason::Timeout,
            node_share_pct,
            recipient,
        )
        .await?
        .then(|| responsible.clone())
    };

    let maker = BondRole::Maker.to_string();
    for bond in bonds.iter() {
        if bond.id == responsible.id {
            continue;
        }
        // Retain the maker bond when the order survives (republish) or when
        // it is a range parent — the latter spans the whole range and is
        // resolved only at range close, never inline here.
        if bond.role == maker && (republishes || is_range) {
            continue;
        }
        if let Err(e) = release_bond(pool, bond).await {
            warn!(
                bond_id = %bond.id,
                order_id = %order.id,
                "scheduler_timeout: release_bond failed: {}", e
            );
        }
    }

    match slashed_row {
        Some(slashed) => {
            info!(
                bond_id = %slashed.id,
                order_id = %order.id,
                role = %slashed.role,
                "Bond slashed on waiting-state timeout"
            );
            Ok(Some(slashed))
        }
        None => {
            warn!(
                bond_id = %responsible.id,
                order_id = %order.id,
                "timeout slash not finished by this call (owed to the retry job / already slashed); no forfeiture notice sent"
            );
            Ok(None)
        }
    }
}

/// Fetch the Phase 6 child slash row recorded for `(parent_bond_id,
/// slice_order_id)` — the row the Phase 7 range-maker timeout path returns
/// to the caller for the `BondSlashed` notice (it carries the slice's
/// proportional slashed amount, not the whole parent bond).
async fn find_slice_slash_child(
    pool: &Pool<Sqlite>,
    parent_bond_id: Uuid,
    slice_order_id: Uuid,
) -> Result<Option<Bond>, MostroError> {
    sqlx::query_as::<_, Bond>("SELECT * FROM bonds WHERE parent_bond_id = ? AND child_order_id = ?")
        .bind(parent_bond_id)
        .bind(slice_order_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))
}

/// Phase 4 — best-effort forfeiture notice to the slashed user
/// (`Action::BondSlashed`). Mirrors the Phase 3.5 payout acks: a dropped
/// message must never roll back the slash, so failures are logged, not
/// propagated. The slashed user also receives the order's
/// `Action::Canceled` from the scheduler's normal cancel notification;
/// this message is the bond-specific complement explaining the
/// forfeiture. The `SmallOrder` carries the slashed bond amount in
/// `amount` so the client can render the figure in the user's locale.
pub async fn notify_bond_slashed(order: &Order, slashed: &Bond) {
    let recipient = match PublicKey::from_str(&slashed.pubkey) {
        Ok(pk) => pk,
        Err(e) => {
            warn!(
                bond_id = %slashed.id,
                order_id = %order.id,
                "bond slash: unparseable bonded pubkey ({e}); skipping BondSlashed notice"
            );
            return;
        }
    };
    let order_kind = match order.get_order_kind() {
        Ok(k) => k,
        Err(e) => {
            warn!(
                order_id = %order.id,
                "bond slash: cannot resolve order kind ({e:?}); skipping BondSlashed notice"
            );
            return;
        }
    };
    let small = SmallOrder::new(
        Some(order.id),
        Some(order_kind),
        None,
        slashed.amount_sats,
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
    enqueue_order_msg(
        None,
        Some(order.id),
        Action::BondSlashed,
        Some(Payload::Order(small)),
        recipient,
        None,
    )
    .await;
}

/// The counterparty the share of `bond` goes to, read off `order` while
/// it still names both sides. Logged and `None` when the order cannot
/// say (the resolver then falls back to the order at payout time).
fn payout_recipient_of(order: &Order, bond: &Bond, reason: BondSlashReason) -> Option<String> {
    match super::payout::resolve_recipient(order, bond, reason) {
        Ok(Some(pk)) => Some(pk.to_string()),
        Ok(None) => {
            warn!(
                bond_id = %bond.id,
                order_id = %order.id,
                "slash: the order names no counterparty for the payout; recipient left unset"
            );
            None
        }
        Err(e) => {
            warn!(
                bond_id = %bond.id,
                order_id = %order.id,
                "slash: payout recipient unreadable ({e}); recipient left unset"
            );
            None
        }
    }
}

/// Single-bond slash: record the slash on the row (`Locked →
/// PendingSettle`), settle the hold invoice into Mostro's wallet, then
/// finish the row (`PendingSettle → PendingPayout`).
///
/// The slash is recorded *before* LND is asked to settle because the
/// callers move the order on whatever happens next: a timeout cancels or
/// republishes it, a dispute resolution closes it, and neither order state
/// is ever looked at again for bonds. A settle that fails therefore leaves
/// the row `PendingSettle`, where [`retry_pending_settles`] finds it, and
/// not `Locked` with no trace that a slash was due. `PendingSettle` also
/// takes the bond out of the active set, so no release path cancels an
/// HTLC that a slash already claimed, and a republished order is not
/// blocked by the bond of the taker who left.
///
/// The first CAS uses `WHERE id = ? AND state = 'locked'` so a duplicate
/// admin call or a concurrent transition cannot overwrite a row that
/// already moved on; when it misses, nothing is settled. It is the only
/// place `slashed_reason`, `node_share_sats` and `payout_recipient` are
/// populated for an inline slash, which is what makes the split snapshot
/// deterministic across restarts and config changes. The recipient is
/// taken from the order as the caller still sees it: a timeout clears the
/// slashed taker's pubkeys from the order right after the slash, and a
/// resolver that read the order then could not name the winner.
/// `slashed_at` is stamped by the second CAS, when the HTLC is settled.
///
/// Returns `Ok(true)` only when this call finished the slash, so the
/// caller sends the `BondSlashed` notice exactly then: never for a slash
/// still owed, and never twice when the retry job finishes it instead.
/// Returns `Err` only when recording the slash fails at the DB level;
/// nothing was settled and the bond is still `Locked`.
async fn slash_one<L: SettleLightning + Send>(
    pool: &Pool<Sqlite>,
    ln_client: &mut L,
    bond: &Bond,
    reason: BondSlashReason,
    node_share_pct: f64,
    payout_recipient: Option<String>,
) -> Result<bool, MostroError> {
    let preimage = match bond.preimage.as_deref() {
        Some(p) => p,
        None => {
            warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "slash: bond has no preimage — cannot settle HTLC; leaving Locked for operator review"
            );
            return Ok(false);
        }
    };

    let node_share_sats = compute_node_share(bond.amount_sats, node_share_pct);
    let recorded = sqlx::query(
        "UPDATE bonds \
           SET state = ?, slashed_reason = ?, node_share_sats = ?, payout_recipient = ? \
         WHERE id = ? AND state = ?",
    )
    .bind(BondState::PendingSettle.to_string())
    .bind(reason.to_string())
    .bind(node_share_sats)
    .bind(payout_recipient)
    .bind(bond.id)
    .bind(BondState::Locked.to_string())
    .execute(pool)
    .await
    .map_err(|e| {
        warn!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            "slash: recording the slash failed: {e} (nothing settled, bond still Locked)"
        );
        MostroInternalErr(ServiceError::DbAccessError(e.to_string()))
    })?;
    if recorded.rows_affected() != 1 {
        // The bond moved out of `Locked` between our enumerate and our
        // CAS; whatever path owned that transition is responsible for the
        // HTLC.
        warn!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            "slash CAS no-op (bond state changed concurrently); nothing settled"
        );
        return Ok(false);
    }

    if let Err(e) = ln_client.settle_hold_invoice(preimage).await {
        if is_already_settled_error(&e) {
            info!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "slash: HTLC already settled (idempotent retry); finishing the row"
            );
        } else {
            warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "slash: settle_hold_invoice failed: {e} — bond left PendingSettle for the retry job"
            );
            return Ok(false);
        }
    }

    match complete_pending_settle(pool, bond.id).await {
        Ok(true) => {
            info!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                reason = %reason,
                node_share_sats,
                counterparty_share_sats = bond.amount_sats - node_share_sats,
                "Bond HTLC settled and row transitioned to PendingPayout"
            );
            Ok(true)
        }
        Ok(false) => {
            // The retry job finished the row first; the notice is its.
            info!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "slash: row already finished by the retry job; HTLC was settled"
            );
            Ok(false)
        }
        Err(e) => {
            // The HTLC is settled and the row says a slash is owed: the
            // retry job sees `Settled` at LND and finishes it.
            warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "slash: HTLC settled but finishing the row failed: {e}; left PendingSettle for the retry job"
            );
            Ok(false)
        }
    }
}

/// Phase 6 — record a proportional slash of a range maker bond against the
/// taken slice `slice`, **without settling the parent HTLC**.
///
/// A range maker posts a single hold invoice (the `parent_bond`) sized
/// against `max_amount`. A BOLT11 hold invoice is all-or-nothing, so we
/// cannot claim only one slice's share mid-range. Instead we insert a child
/// row recording the share and leave the parent `Locked`; the actual settle
/// happens once, at range close
/// ([`resolve_range_maker_bond_at_close`], Option A / "accumulate and
/// settle-at-close").
///
/// The share is **price-invariant**: `slice.fiat_amount / root.max_amount`
/// (both fiat — the ratio is independent of any BTC price drift between
/// publication and take), times the locked bond amount. The child row's
/// `order_id` and maker-side `pubkey` are the slice's, so the Phase 3
/// recipient resolver pays the slice's *other* side (the winner).
///
/// Returns `Ok(true)` when a child row was actually inserted by this call,
/// `Ok(false)` on every idempotent skip (slice already slashed, parent no
/// longer `Locked`, degenerate share). The Phase 7 timeout path keys the
/// one-shot `BondSlashed` notice on this so a scheduler retry never
/// re-notifies the maker for a slash that already landed.
async fn record_maker_slice_slash(
    pool: &Pool<Sqlite>,
    slice: &Order,
    root: &Order,
    parent_bond: &Bond,
    reason: BondSlashReason,
    node_share_pct: f64,
) -> Result<bool, MostroError> {
    let kind = slice.get_order_kind().map_err(MostroInternalErr)?;
    let maker_slice_pubkey = match kind {
        Kind::Sell => slice.seller_pubkey.as_deref(),
        Kind::Buy => slice.buyer_pubkey.as_deref(),
    };
    let Some(maker_slice_pubkey) = maker_slice_pubkey else {
        warn!(
            bond_id = %parent_bond.id,
            slice_order_id = %slice.id,
            "record_maker_slice_slash: slice has no maker-side pubkey; skipping"
        );
        return Ok(false);
    };
    let Some(max_fiat) = root.max_amount.filter(|m| *m > 0) else {
        warn!(
            bond_id = %parent_bond.id,
            root_order_id = %root.id,
            "record_maker_slice_slash: range root missing positive max_amount; skipping"
        );
        return Ok(false);
    };

    // Price-invariant proportional share, clamped so the cumulative slashed
    // share can never exceed the locked bond (rounding guard).
    let raw = (parent_bond.amount_sats as f64 * slice.fiat_amount as f64 / max_fiat as f64).round()
        as i64;
    let remaining = (parent_bond.amount_sats - parent_bond.slashed_share_sats).max(0);
    let slash_amount = raw.clamp(0, remaining);
    if slash_amount <= 0 {
        warn!(
            bond_id = %parent_bond.id,
            slice_order_id = %slice.id,
            raw, remaining,
            "record_maker_slice_slash: computed non-positive / over-allocated share; skipping"
        );
        return Ok(false);
    }

    let now = Utc::now().timestamp();
    let node_share = compute_node_share(slash_amount, node_share_pct);
    // The winning counterparty, fixed now while the slice still names it: a
    // waiting-state timeout clears the taker's pubkeys from the slice right
    // after this insert (`edit_pubkeys_order`), and the payout resolver could
    // then no longer name the winner (MOSTRO-006).
    let payout_recipient = match kind {
        Kind::Sell => slice.buyer_pubkey.as_deref(),
        Kind::Buy => slice.seller_pubkey.as_deref(),
    };

    // Insert the child slash row **atomically** with two guards, so a slice is
    // slashed at most once under a given parent *and* only while that parent is
    // still open. This must be a single statement, not a read-then-`create_bond`:
    // admin settle/cancel has two independent entry points (the serial Nostr
    // loop and the RPC service, each with its own LND client), and `admin_cancel`
    // has no order-status CAS, so two concurrent duplicate cancels could
    // otherwise both pass a separate existence check and both allocate against
    // the same (single) HTLC.
    //
    // The guards:
    //   * `NOT EXISTS (child for this slice)` — at-most-once per slice.
    //   * `EXISTS (parent still Locked)` — lock the child out once the parent
    //     close wins its `Locked → Slashed` CAS (see
    //     `resolve_range_maker_bond_at_close`). Without this a slash that lands
    //     after the close already settled + refunded the HTLC would insert a
    //     `PendingPayout` child that the scheduler pays out, pushing the total
    //     distributed past the single settled HTLC. A slice that misses this
    //     window is dropped (logged below): the safe direction, since the HTLC
    //     amount is already fixed.
    //
    // Both run under SQLite's single write lock, so they observe the same
    // committed parent state as the close CAS; the loser sees `rows_affected = 0`.
    // `order_id` is the slice's and there is no `preimage`/`hash`/`payment_request`
    // — the child shares the parent HTLC. Unset columns take their schema
    // defaults (`slashed_share_sats`/`payout_attempts`/`invoice_request_attempts`
    // = 0, the rest NULL), matching `Bond::new_requested`.
    let insert = sqlx::query(
        "INSERT INTO bonds \
            (id, order_id, parent_bond_id, child_order_id, pubkey, role, \
             amount_sats, state, slashed_reason, node_share_sats, payout_recipient, \
             slashed_at, created_at) \
         SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ? \
         WHERE NOT EXISTS ( \
             SELECT 1 FROM bonds WHERE parent_bond_id = ? AND child_order_id = ?) \
           AND EXISTS ( \
             SELECT 1 FROM bonds WHERE id = ? AND state = ?)",
    )
    .bind(Uuid::new_v4())
    .bind(slice.id)
    .bind(parent_bond.id)
    .bind(slice.id)
    .bind(maker_slice_pubkey)
    .bind(BondRole::Maker.to_string())
    .bind(slash_amount)
    .bind(BondState::PendingPayout.to_string())
    .bind(reason.to_string())
    .bind(node_share)
    .bind(payout_recipient)
    .bind(now)
    .bind(now)
    .bind(parent_bond.id)
    .bind(slice.id)
    .bind(parent_bond.id)
    .bind(BondState::Locked.to_string())
    .execute(pool)
    .await;
    // The `WHERE NOT EXISTS` guard makes the loser of a race insert 0 rows.
    // The partial UNIQUE index on `(parent_bond_id, child_order_id)`
    // (migration `20260611120000`) is defence-in-depth for any future caller
    // that forgets the guard: treat a constraint violation as the same
    // idempotent no-op, never an error.
    let inserted = match insert {
        Ok(r) => r,
        Err(e) if is_unique_violation(&e) => {
            info!(
                bond_id = %parent_bond.id,
                slice_order_id = %slice.id,
                "record_maker_slice_slash: slice already slashed (unique index); skipping duplicate"
            );
            return Ok(false);
        }
        Err(e) => {
            return Err(MostroInternalErr(ServiceError::DbAccessError(
                e.to_string(),
            )))
        }
    };
    if inserted.rows_affected() == 0 {
        // Either the slice was already slashed (duplicate) or the parent bond
        // is no longer `Locked` — its close already settled the HTLC, so this
        // slice missed the slash window and is intentionally dropped.
        info!(
            bond_id = %parent_bond.id,
            slice_order_id = %slice.id,
            "record_maker_slice_slash: slice already slashed or parent no longer Locked; skipping"
        );
        return Ok(false);
    }

    // Recompute the parent's running total from the authoritative slice
    // child rows (self-healing: a crash between the insert above and this
    // update is repaired by the next slash or by the close recompute). Only
    // touch a still-`Locked` parent. The refund row (`child_order_id NULL`)
    // is excluded so it never inflates the slashed total.
    sqlx::query(
        "UPDATE bonds SET slashed_share_sats = \
            (SELECT COALESCE(SUM(amount_sats), 0) FROM bonds \
               WHERE parent_bond_id = ? AND child_order_id IS NOT NULL) \
         WHERE id = ? AND state = ?",
    )
    .bind(parent_bond.id)
    .bind(parent_bond.id)
    .bind(BondState::Locked.to_string())
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    info!(
        bond_id = %parent_bond.id,
        slice_order_id = %slice.id,
        reason = %reason,
        slash_amount,
        "Phase 6: recorded proportional maker slice slash (parent HTLC stays Locked)"
    );
    Ok(true)
}

/// Phase 6 — resolve a maker bond when its order (range chain) terminates
/// (settle-at-close, "Option A").
///
/// Called from every terminal hook for an order *except* a successful
/// release that spawns a range remainder (the range continues then, so the
/// maker stays committed). Idempotent and best-effort:
///
/// - **Non-range maker bond** → released inline (`cancel_hold_invoice`).
///   Unifies the Phase 5 completion/cancel behaviour so hooks call one
///   function for both fixed and range makers.
/// - **Range, no slice ever slashed** → released: the maker gets the whole
///   bond back (the HTLC is cancelled, never charged).
/// - **Range, ≥1 slice slashed** → the single parent HTLC is settled
///   **once** (claiming the full bond into Mostro's wallet), the parent row
///   moves `Locked → Slashed`, and an unslashed-remainder **refund row**
///   (`child_order_id = NULL`, recipient = the maker) is created. The
///   per-slice child rows and the refund row — all `PendingPayout` — are
///   then driven by the Phase 3 payout scheduler, which skipped them while
///   the parent was `Locked`.
pub async fn resolve_range_maker_bond_at_close<L: SettleLightning + Send>(
    pool: &Pool<Sqlite>,
    ln_client: &mut L,
    order: &Order,
) -> Result<(), MostroError> {
    let Some(parent) = find_maker_bond_for_order(pool, order).await? else {
        return Ok(());
    };
    // Idempotent: act only on a still-`Locked` parent. A prior close (or a
    // Phase 5 inline release/slash) already moved it on.
    if parent.state != BondState::Locked.to_string() {
        return Ok(());
    }

    let root = find_range_root_order(pool, order.clone()).await?;
    let slice_children: Vec<Bond> = if root.max_amount.is_some() {
        find_child_slashes_for_parent(pool, parent.id)
            .await?
            .into_iter()
            .filter(|c| c.child_order_id.is_some())
            .collect()
    } else {
        // Non-range maker bond: no child rows exist; fall through to release.
        Vec::new()
    };

    // Snapshot total, used only as a fast-path hint to choose release vs.
    // settle. The refund below is recomputed authoritatively *inside* the
    // close transaction — this read can be stale (a concurrent slice slash may
    // commit between here and the CAS).
    let snapshot_slashed: i64 = slice_children.iter().map(|c| c.amount_sats).sum();
    if snapshot_slashed == 0 {
        // Nothing was ever slashed across the whole range (or non-range
        // happy path): release the bond back to the maker.
        return release_bond(pool, &parent).await;
    }

    // ≥1 slice slashed: settle the whole HTLC once. Settle BEFORE the CAS so
    // a transient failure leaves the parent retryably `Locked`.
    let Some(preimage) = parent.preimage.as_deref() else {
        warn!(
            bond_id = %parent.id,
            "range close: parent bond has no preimage; cannot settle — left Locked"
        );
        return Ok(());
    };
    if let Err(e) = ln_client.settle_hold_invoice(preimage).await {
        if is_already_settled_error(&e) {
            info!(
                bond_id = %parent.id,
                "range close: parent HTLC already settled (idempotent); proceeding"
            );
        } else {
            warn!(
                bond_id = %parent.id,
                "range close: settle_hold_invoice failed: {e} — leaving Locked for retry"
            );
            return Ok(());
        }
    }

    // The HTLC is now settled while the parent is still `Locked`. Perform ALL
    // the DB-side close work — the CAS, the child claim-window re-anchor, and
    // the maker-refund row — in ONE transaction, so `Slashed` only ever
    // becomes visible once the dependent rows are durably written together.
    // A crash anywhere in here leaves a `Locked` parent that the
    // reconciliation sweep retries; the retry re-settles harmlessly (LND
    // returns "already settled", classified as success above). `Locked` is
    // thus the sole in-flight state and there is no partially-closed `Slashed`
    // window to repair.
    let now = Utc::now().timestamp();

    let mut tx = pool
        .begin()
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    // Move the parent `Locked → Slashed`. The CAS — kept inside the tx —
    // ensures exactly one close wins if two terminal hooks race; the loser
    // sees `rows_affected = 0`, rolls back, and returns with no side effects
    // (so it never writes a second refund row).
    let cas = sqlx::query("UPDATE bonds SET state = ? WHERE id = ? AND state = ?")
        .bind(BondState::Slashed.to_string())
        .bind(parent.id)
        .bind(BondState::Locked.to_string())
        .execute(&mut *tx)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    if cas.rows_affected() != 1 {
        let _ = tx.rollback().await;
        info!(
            bond_id = %parent.id,
            "range close: parent already closed concurrently; skipping refund row"
        );
        return Ok(());
    }

    // Recompute the slashed total authoritatively from the child rows *inside*
    // the transaction. The CAS above now holds the write lock and the parent is
    // `Slashed`, so the gated slice-slash INSERT (see `record_maker_slice_slash`)
    // can no longer add a child: this SUM is the final, consistent set. Deriving
    // the refund from the pre-transaction `snapshot_slashed` instead would
    // over-refund the maker whenever a slice slash committed between the snapshot
    // read and the CAS — the late child would still be paid out, pushing the
    // total distributed (children + refund) past the single settled HTLC.
    let total_slashed: i64 = sqlx::query_scalar::<_, i64>(
        "SELECT COALESCE(SUM(amount_sats), 0) FROM bonds \
         WHERE parent_bond_id = ? AND child_order_id IS NOT NULL",
    )
    .bind(parent.id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    let refund_amount = (parent.amount_sats - total_slashed).max(0);

    // Phase 6: anchor each slice child's claim window at *close* time, not at
    // slice-slash time. A child can only be paid out once the parent HTLC is
    // settled (now); leaving its `slashed_at` at slice-slash time would let
    // the `payout_claim_window_days` countdown run while the bond was still
    // unpayable, so a range that stayed open past the window could forfeit a
    // child the instant it became processable, before the counterparty was
    // ever asked for an invoice. (In the dispute path close follows the slash
    // almost immediately, but the timeout-slash path in Phase 7 may not.)
    if !slice_children.is_empty() {
        sqlx::query(
            "UPDATE bonds SET slashed_at = ? \
             WHERE parent_bond_id = ? AND child_order_id IS NOT NULL AND state = ?",
        )
        .bind(now)
        .bind(parent.id)
        .bind(BondState::PendingPayout.to_string())
        .execute(&mut *tx)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    }

    if refund_amount > 0 {
        // Inherit a parseable reason from a slice child so the Phase 3
        // `slashed_reason` invariant holds; the refund recipient is resolved
        // directly from the row (the maker), not via the reason. Raw INSERT
        // (mirroring the slice-slash insert, `child_order_id = NULL` marks the
        // maker-refund row) so it runs on the same transaction as the CAS.
        // Unset columns take their schema defaults, matching `Bond::new_requested`.
        let reason = slice_children
            .first()
            .and_then(|c| c.slashed_reason.clone())
            .unwrap_or_else(|| BondSlashReason::LostDispute.to_string());
        sqlx::query(
            "INSERT INTO bonds \
                (id, order_id, parent_bond_id, child_order_id, pubkey, role, \
                 amount_sats, state, slashed_reason, node_share_sats, slashed_at, created_at) \
             VALUES (?, ?, ?, NULL, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::new_v4())
        .bind(root.id)
        .bind(parent.id)
        .bind(parent.pubkey.clone())
        .bind(BondRole::Maker.to_string())
        .bind(refund_amount)
        .bind(BondState::PendingPayout.to_string())
        .bind(reason)
        .bind(0_i64) // node_share_sats = 0: full refund to the maker
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    }

    tx.commit()
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    info!(
        bond_id = %parent.id,
        order_id = %root.id,
        amount_sats = parent.amount_sats,
        total_slashed,
        refund_amount,
        children = slice_children.len(),
        "Phase 6: range maker bond settled at close; distributing child shares + maker refund"
    );

    Ok(())
}

/// Open an `LndConnector` and run [`resolve_range_maker_bond_at_close`],
/// logging on failure. For the non-admin terminal hooks (completion,
/// cancel, scheduler expiry) that don't already hold an LND client. A cheap
/// pre-check skips opening LND entirely when there is no `Locked` maker bond
/// to resolve — the common case. The admin handlers pass their own
/// `ln_client` to the generic function directly.
pub async fn resolve_range_maker_bond_at_close_or_warn(
    pool: &Pool<Sqlite>,
    order: &Order,
    context: &'static str,
) {
    let locked = BondState::Locked.to_string();
    match find_maker_bond_for_order(pool, order).await {
        Ok(Some(b)) if b.state == locked => {}
        Ok(_) => return,
        Err(e) => {
            warn!("{context}: maker bond lookup failed for {}: {e}", order.id);
            return;
        }
    }
    let mut ln = match LndConnector::new().await {
        Ok(l) => l,
        Err(e) => {
            warn!("{context}: cannot connect to LND to resolve maker bond at close: {e}");
            return;
        }
    };
    if let Err(e) = resolve_range_maker_bond_at_close(pool, &mut ln, order).await {
        warn!(
            order_id = %order.id,
            "{context}: resolve_range_maker_bond_at_close failed: {e}"
        );
    }
}

/// Collect the range-root orders whose maker bond is still `Locked` even
/// though the whole range tree has terminated — the stranded set the
/// reconciliation sweep retries.
///
/// `resolve_range_maker_bond_at_close[_or_warn]` is best-effort (§8.2): on a
/// transient LND/DB failure it logs and leaves the parent `Locked`, and once
/// the order is terminal nothing re-invokes it, so the HTLC would sit
/// `Locked` until the LND CLTV safety net (and any slashed slice's payout
/// stays blocked the whole time). This is the scan side of the periodic
/// retry: a parent maker bond is "stranded" when it is still `Locked` and
/// every order in its range tree (root + every `range_parent_id` descendant)
/// is in a terminal status, so a legitimately-open range — whose maker bond
/// is `Locked` by design — is never touched.
async fn collect_stranded_range_maker_roots(
    pool: &Pool<Sqlite>,
) -> Result<Vec<Order>, MostroError> {
    let mut stranded = Vec::new();
    for bond in super::db::find_locked_maker_parent_bonds(pool).await? {
        // Best-effort, per-root isolation (§8.2): a transient failure on one
        // root (DB busy, a missing/corrupt order row) must only skip that
        // root, never abort the whole tick and starve retries for every other
        // stranded bond. So per-root errors log and `continue` rather than
        // propagate via `?`.
        //
        // The parent maker bond lives on the range root, so `bond.order_id`
        // is the root id.
        let root = match Order::by_id(pool, bond.order_id).await {
            Ok(Some(root)) => root,
            Ok(None) => continue, // missing order row (should never happen)
            Err(e) => {
                warn!(
                    order_id = %bond.order_id,
                    error = %e,
                    "reconcile_sweep: range-root order lookup failed; skipping this root"
                );
                continue;
            }
        };
        match super::db::range_tree_fully_terminal(pool, bond.order_id).await {
            Ok(true) => stranded.push(root),
            Ok(false) => {}
            Err(e) => {
                warn!(
                    order_id = %bond.order_id,
                    error = %e,
                    "reconcile_sweep: range-tree terminal check failed; skipping this root"
                );
                continue;
            }
        }
    }
    Ok(stranded)
}

/// Reconciliation sweep (testable core): retry the settle-at-close for every
/// stranded range maker bond, returning how many resolved without error.
///
/// `resolve_range_maker_bond_at_close` is idempotent (a CAS `Locked →
/// Slashed`), so re-invoking it is safe whether the prior close half-finished
/// or never ran. A per-bond failure is logged and the sweep moves on — the
/// next tick (and ultimately the CLTV safety net) retries.
pub(crate) async fn reconcile_stranded_range_maker_bonds_with<L: SettleLightning + Send>(
    pool: &Pool<Sqlite>,
    ln_client: &mut L,
) -> usize {
    let roots = match collect_stranded_range_maker_roots(pool).await {
        Ok(r) => r,
        Err(e) => {
            warn!("reconcile_sweep: scan for stranded maker bonds failed: {e}");
            return 0;
        }
    };
    let mut resolved = 0;
    for order in &roots {
        match resolve_range_maker_bond_at_close(pool, ln_client, order).await {
            Ok(()) => resolved += 1,
            Err(e) => warn!(
                order_id = %order.id,
                "reconcile_sweep: resolve_range_maker_bond_at_close failed: {e}"
            ),
        }
    }
    resolved
}

/// Reconciliation sweep (scheduler entry point): scan for range maker bonds
/// stranded `Locked` after a failed close and retry each one. Opens a single
/// `LndConnector` for the batch, and only when there is at least one stranded
/// bond — the common case (no stranded bond) costs one indexed query and
/// never touches LND.
pub async fn reconcile_stranded_range_maker_bonds(pool: &Pool<Sqlite>) {
    // Cheap pre-check so an idle node never opens LND just to find nothing.
    match collect_stranded_range_maker_roots(pool).await {
        Ok(roots) if roots.is_empty() => return,
        Ok(_) => {}
        Err(e) => {
            warn!("reconcile_sweep: scan for stranded maker bonds failed: {e}");
            return;
        }
    }
    let mut ln = match LndConnector::new().await {
        Ok(l) => l,
        Err(e) => {
            warn!("reconcile_sweep: cannot connect to LND to retry stranded maker bonds: {e}");
            return;
        }
    };
    let resolved = reconcile_stranded_range_maker_bonds_with(pool, &mut ln).await;
    if resolved > 0 {
        info!(
            resolved,
            "reconcile_sweep: retried stranded range maker bond(s) at close"
        );
    }
}

/// LND lookup the settle retry needs: where the bond hold invoice stands.
/// A trait so tests can pass a stub instead of a live [`LndConnector`].
pub trait BondInvoiceLookup {
    /// See [`LndConnector::lookup_invoice_state`]: `None` when LND has no
    /// record of the invoice.
    fn lookup_invoice_state<'a>(
        &'a mut self,
        hash: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<InvoiceState>, MostroError>> + Send + 'a>>;
}

impl BondInvoiceLookup for LndConnector {
    fn lookup_invoice_state<'a>(
        &'a mut self,
        hash: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<InvoiceState>, MostroError>> + Send + 'a>> {
        Box::pin(async move { LndConnector::lookup_invoice_state(self, hash).await })
    }
}

/// Finish a recorded slash whose HTLC is settled: CAS the row
/// `PendingSettle → PendingPayout` and stamp `slashed_at`, the anchor of
/// the payout claim window. Returns whether this call moved the row, so of
/// two concurrent finishers exactly one sends the forfeiture notice.
async fn complete_pending_settle(pool: &Pool<Sqlite>, bond_id: Uuid) -> Result<bool, MostroError> {
    let result =
        sqlx::query("UPDATE bonds SET state = ?, slashed_at = ? WHERE id = ? AND state = ?")
            .bind(BondState::PendingPayout.to_string())
            .bind(Utc::now().timestamp())
            .bind(bond_id)
            .bind(BondState::PendingSettle.to_string())
            .execute(pool)
            .await
            .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    Ok(result.rows_affected() == 1)
}

/// Give up a recorded slash whose HTLC LND no longer holds: CAS the row
/// `PendingSettle → Released`. The bonded party already has the sats back,
/// so the slash metadata is cleared and nothing is owed to the
/// counterparty. Returns whether this call moved the row.
async fn abandon_pending_settle(pool: &Pool<Sqlite>, bond_id: Uuid) -> Result<bool, MostroError> {
    let result = sqlx::query(
        "UPDATE bonds \
           SET state = ?, released_at = ?, slashed_reason = NULL, node_share_sats = NULL, \
               payout_recipient = NULL \
         WHERE id = ? AND state = ?",
    )
    .bind(BondState::Released.to_string())
    .bind(Utc::now().timestamp())
    .bind(bond_id)
    .bind(BondState::PendingSettle.to_string())
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    Ok(result.rows_affected() == 1)
}

/// What one retry of a `PendingSettle` bond came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingSettleOutcome {
    /// The HTLC is settled and this call moved the row to `PendingPayout`.
    Slashed,
    /// LND no longer holds the HTLC; the row is `Released`.
    Abandoned,
    /// Nothing final yet (LND unreachable, settle failed again) or another
    /// writer moved the row first: the next tick looks again.
    Deferred,
}

/// Retry the settle of one `PendingSettle` bond.
///
/// LND's own view of the hold invoice decides, not the wording of a settle
/// error: `Accepted` is still claimable and is settled, `Settled` only needs
/// the row finished, and anything else means the HTLC is gone — LND cancels
/// an accepted hold invoice by itself shortly before its CLTV expiry, and a
/// settle can never succeed after that. That bounds the retries without a
/// counter.
async fn retry_pending_settle<L: SettleLightning + BondInvoiceLookup + Send>(
    pool: &Pool<Sqlite>,
    ln_client: &mut L,
    bond: &Bond,
) -> Result<PendingSettleOutcome, MostroError> {
    let Some(preimage) = bond.preimage.as_deref() else {
        warn!(
            bond_id = %bond.id,
            order_id = %bond.order_id,
            "settle retry: bond has no preimage; leaving PendingSettle for operator review"
        );
        return Ok(PendingSettleOutcome::Deferred);
    };

    // A bond without a hash has no invoice to look up (not a row the bond
    // flow creates); the settle itself is then the only probe there is.
    let state = match bond.hash.as_deref() {
        Some(hash) => ln_client.lookup_invoice_state(hash).await?,
        None => Some(InvoiceState::Accepted),
    };
    match state {
        Some(InvoiceState::Settled) => {}
        Some(InvoiceState::Accepted) => {
            if let Err(e) = ln_client.settle_hold_invoice(preimage).await {
                if !is_already_settled_error(&e) {
                    warn!(
                        bond_id = %bond.id,
                        order_id = %bond.order_id,
                        "settle retry: settle_hold_invoice failed: {e}; next tick retries"
                    );
                    return Ok(PendingSettleOutcome::Deferred);
                }
            }
        }
        Some(InvoiceState::Open) | Some(InvoiceState::Canceled) | None => {
            if !abandon_pending_settle(pool, bond.id).await? {
                return Ok(PendingSettleOutcome::Deferred);
            }
            error!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                invoice_state = ?state,
                "settle retry: LND no longer holds the bond HTLC; the slash is lost and the bond is released"
            );
            return Ok(PendingSettleOutcome::Abandoned);
        }
    }

    if !complete_pending_settle(pool, bond.id).await? {
        return Ok(PendingSettleOutcome::Deferred);
    }
    info!(
        bond_id = %bond.id,
        order_id = %bond.order_id,
        "settle retry: bond HTLC settled and row transitioned to PendingPayout"
    );
    Ok(PendingSettleOutcome::Slashed)
}

/// Bonds whose slash is recorded but not settled, oldest first.
async fn find_pending_settle_bonds(pool: &Pool<Sqlite>) -> Result<Vec<Bond>, MostroError> {
    sqlx::query_as::<_, Bond>("SELECT * FROM bonds WHERE state = ? ORDER BY created_at ASC")
        .bind(BondState::PendingSettle.to_string())
        .fetch_all(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))
}

/// How long one bond's retry may take: the invoice lookup and the settle.
/// LND calls carry no deadline of their own, so a node that stops answering
/// would otherwise hold the whole sweep, and every bond after it, until the
/// call returns — possibly past the CLTV, when LND cancels the HTLCs and
/// the slashes are lost.
const PENDING_SETTLE_RETRY_TIMEOUT: tokio::time::Duration = tokio::time::Duration::from_secs(30);

/// Settle retry (testable core): retry every `PendingSettle` bond once and
/// return the ones this call slashed, each worth a `BondSlashed` notice. A
/// per-bond failure is logged and the sweep moves on.
pub(crate) async fn retry_pending_settles_with<L: SettleLightning + BondInvoiceLookup + Send>(
    pool: &Pool<Sqlite>,
    ln_client: &mut L,
) -> Vec<Bond> {
    retry_pending_settles_within(pool, ln_client, PENDING_SETTLE_RETRY_TIMEOUT).await
}

/// [`retry_pending_settles_with`] with each bond's retry bounded by
/// `per_bond`. A retry that runs out of time is dropped and the bond stays
/// `PendingSettle`: the next tick asks LND again before it acts, so a
/// settle LND received before the deadline is seen as `Settled` then.
async fn retry_pending_settles_within<L: SettleLightning + BondInvoiceLookup + Send>(
    pool: &Pool<Sqlite>,
    ln_client: &mut L,
    per_bond: tokio::time::Duration,
) -> Vec<Bond> {
    let bonds = match find_pending_settle_bonds(pool).await {
        Ok(b) => b,
        Err(e) => {
            warn!("settle retry: scan for pending-settle bonds failed: {e}");
            return Vec::new();
        }
    };
    let mut slashed = Vec::new();
    for bond in bonds {
        let outcome = match tokio::time::timeout(
            per_bond,
            retry_pending_settle(pool, ln_client, &bond),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(_) => {
                warn!(
                    bond_id = %bond.id,
                    order_id = %bond.order_id,
                    "settle retry: LND did not answer within {per_bond:?}; next tick retries"
                );
                continue;
            }
        };
        match outcome {
            Ok(PendingSettleOutcome::Slashed) => slashed.push(bond),
            Ok(PendingSettleOutcome::Abandoned | PendingSettleOutcome::Deferred) => {}
            Err(e) => warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "settle retry: {e}; next tick retries"
            ),
        }
    }
    slashed
}

/// Settle retry (scheduler entry point): finish the slashes that were
/// recorded but whose hold invoice is not settled yet, and tell each
/// slashed party. Opens LND only when there is such a bond — the common
/// case costs one indexed query.
pub async fn retry_pending_settles(pool: &Pool<Sqlite>) {
    match find_pending_settle_bonds(pool).await {
        Ok(bonds) if bonds.is_empty() => return,
        Ok(_) => {}
        Err(e) => {
            warn!("settle retry: scan for pending-settle bonds failed: {e}");
            return;
        }
    }
    let mut ln = match LndConnector::new().await {
        Ok(l) => l,
        Err(e) => {
            warn!("settle retry: cannot connect to LND to settle pending bonds: {e}");
            return;
        }
    };
    for bond in retry_pending_settles_with(pool, &mut ln).await {
        match Order::by_id(pool, bond.order_id).await {
            Ok(Some(order)) => notify_bond_slashed(&order, &bond).await,
            Ok(None) => warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "settle retry: order not found; skipping BondSlashed notice"
            ),
            Err(e) => warn!(
                bond_id = %bond.id,
                order_id = %bond.order_id,
                "settle retry: order lookup failed ({e}); skipping BondSlashed notice"
            ),
        }
    }
}

/// Resolve a buyer/seller slash flag to the matching `Locked` bond row,
/// if any. The mapping uses the §3.1 buyer-side → trade-pubkey lookup
/// on the order, then filters bonds by `pubkey`, `state = Locked` and the
/// posting `role` of that side: a maker can rotate onto the key a taker
/// bonded with, and the pubkey alone would then pick either bond.
///
/// Returns `None` when the side has no `Locked` bond row — either no
/// bond exists on this order for that pubkey, the bond already moved
/// out of `Locked` (e.g. into `Released` or `PendingPayout`), or the
/// side's pubkey is unset on the order. Validation treats `None` as
/// "InvalidPayload"; `apply` treats it as a benign skip.
fn resolve_locked_bond<'a>(
    order: &Order,
    bonds: &'a [Bond],
    side: Side,
    role: BondRole,
) -> Option<&'a Bond> {
    let target_pubkey = match side {
        Side::Seller => order.seller_pubkey.as_deref()?,
        Side::Buyer => order.buyer_pubkey.as_deref()?,
    };
    let locked = BondState::Locked.to_string();
    let role = role.to_string();
    bonds
        .iter()
        .find(|b| b.pubkey == target_pubkey && b.role == role && b.state == locked)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use mostro_core::error::{MostroError, ServiceError};
    use mostro_core::message::{Action, Message, Payload};
    use mostro_core::order::{Kind, Order, Status};
    use sqlx::sqlite::SqlitePoolOptions;
    use sqlx::{Pool, Sqlite};

    use super::*;
    use crate::app::bond::model::Bond;
    use crate::app::bond::types::{BondRole, BondSlashReason, BondState};

    /// Recording stub for `SettleLightning`. Captures each preimage the
    /// caller asked LND to settle, and can be primed to return either
    /// success, an "already settled" error, or a transient transport
    /// failure. Used end-to-end to verify the slash path settles at
    /// slash time (one HTLC per slashed bond) and that it skips
    /// non-slashed bonds entirely.
    #[derive(Default)]
    struct StubSettle {
        calls: Mutex<Vec<String>>,
        // When set, force every settle to return this canned error.
        fail_with: Mutex<Option<String>>,
        // What `lookup_invoice_state` answers; `Accepted` when unset.
        invoice_state: Mutex<Option<Result<Option<InvoiceState>, String>>>,
        lookups: Mutex<Vec<String>>,
        // A hash whose lookup never answers, like a hung LND.
        hang_on: Mutex<Option<String>>,
    }

    impl StubSettle {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        fn fail_next_with(&self, msg: &str) {
            *self.fail_with.lock().unwrap() = Some(msg.to_string());
        }
        fn invoice_state_is(&self, state: Result<Option<InvoiceState>, &str>) {
            *self.invoice_state.lock().unwrap() = Some(state.map_err(str::to_string));
        }
        fn lookups(&self) -> Vec<String> {
            self.lookups.lock().unwrap().clone()
        }
        fn hang_on_lookup_of(&self, hash: &str) {
            *self.hang_on.lock().unwrap() = Some(hash.to_string());
        }
    }

    impl BondInvoiceLookup for Arc<StubSettle> {
        fn lookup_invoice_state<'a>(
            &'a mut self,
            hash: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Option<InvoiceState>, MostroError>> + Send + 'a>>
        {
            Box::pin(async move {
                self.lookups.lock().unwrap().push(hash.to_string());
                let hangs = self.hang_on.lock().unwrap().as_deref() == Some(hash);
                if hangs {
                    std::future::pending::<()>().await;
                }
                match self.invoice_state.lock().unwrap().clone() {
                    None => Ok(Some(InvoiceState::Accepted)),
                    Some(Ok(state)) => Ok(state),
                    Some(Err(msg)) => Err(MostroError::MostroInternalErr(
                        ServiceError::LnNodeError(msg),
                    )),
                }
            })
        }
    }

    impl SettleLightning for Arc<StubSettle> {
        fn settle_hold_invoice<'a>(
            &'a mut self,
            preimage: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<(), MostroError>> + Send + 'a>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(preimage.to_string());
                if let Some(msg) = self.fail_with.lock().unwrap().take() {
                    return Err(MostroError::MostroInternalErr(ServiceError::LnNodeError(
                        msg,
                    )));
                }
                Ok(())
            })
        }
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
        // Phase 6 chain-walk tests load full `Order` rows via `Order::by_id`,
        // which selects every column the model declares — so the orders
        // table must carry the later Cashu columns too.
        for stmt in include_str!("../../../migrations/20260530120000_cashu_escrow_fields.sql")
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.lines().all(|l| l.trim_start().starts_with("--")))
        {
            sqlx::query(stmt)
                .execute(&pool)
                .await
                .expect("cashu_escrow_fields migration");
        }
        sqlx::query(include_str!(
            "../../../migrations/20260611120000_bond_slice_slash_unique.sql"
        ))
        .execute(&pool)
        .await
        .expect("bond_slice_slash_unique migration");
        pool
    }

    async fn insert_order_row(pool: &Pool<Sqlite>, order: &Order) {
        sqlx::query(
            r#"INSERT INTO orders (
                id, kind, event_id, status, premium, payment_method,
                amount, fiat_code, fiat_amount, created_at, expires_at,
                seller_pubkey, buyer_pubkey
            ) VALUES (?, ?, ?, ?, 0, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(order.id)
        .bind(&order.kind)
        .bind(order.id.simple().to_string())
        .bind(&order.status)
        .bind(&order.payment_method)
        .bind(order.amount)
        .bind(&order.fiat_code)
        .bind(order.fiat_amount)
        .bind(order.created_at)
        .bind(order.expires_at)
        .bind(order.seller_pubkey.as_deref())
        .bind(order.buyer_pubkey.as_deref())
        .execute(pool)
        .await
        .expect("insert order");
    }

    fn fixture_order(kind: Kind, seller_pk: &str, buyer_pk: &str) -> Order {
        Order {
            id: Uuid::new_v4(),
            kind: kind.to_string(),
            status: Status::Dispute.to_string(),
            seller_pubkey: Some(seller_pk.to_string()),
            buyer_pubkey: Some(buyer_pk.to_string()),
            amount: 100_000,
            fiat_code: "USD".to_string(),
            fiat_amount: 10,
            payment_method: "lightning".to_string(),
            created_at: Utc::now().timestamp(),
            expires_at: Utc::now().timestamp() + 3600,
            ..Order::default()
        }
    }

    /// 32-byte zero preimage as a 64-char hex string. Real bonds carry
    /// a random preimage populated by `request_taker_bond`; tests just
    /// need *something* well-formed for the stub `SettleLightning` to
    /// observe.
    fn stub_preimage() -> String {
        "00".repeat(32)
    }

    async fn insert_bond(
        pool: &Pool<Sqlite>,
        order_id: Uuid,
        pubkey: &str,
        state: BondState,
    ) -> Bond {
        insert_bond_with_role(pool, order_id, pubkey, BondRole::Taker, state).await
    }

    /// Phase 5: same fixture as [`insert_bond`] but parameterised on the
    /// posting role, so maker-bond dispute-slash tests can assert the
    /// buyer/seller → bond-row resolution resolves to the maker row when
    /// the maker is on the named side (§3.1).
    async fn insert_bond_with_role(
        pool: &Pool<Sqlite>,
        order_id: Uuid,
        pubkey: &str,
        role: BondRole,
        state: BondState,
    ) -> Bond {
        let mut b = Bond::new_requested(order_id, pubkey.to_string(), role, 10_000);
        b.state = state.to_string();
        b.preimage = Some(stub_preimage());
        // No hash → release_bond skips the LND cancel branch entirely
        // (see `release_bond` in flow.rs).
        b.hash = None;
        b.clone().create(pool).await.unwrap();
        b
    }

    fn taker_pk() -> &'static str {
        "1111111111111111111111111111111111111111111111111111111111111111"
    }
    fn maker_pk() -> &'static str {
        "2222222222222222222222222222222222222222222222222222222222222222"
    }

    fn order_msg_with(payload: Option<Payload>) -> Message {
        Message::new_order(
            Some(Uuid::new_v4()),
            None,
            None,
            Action::AdminSettle,
            payload,
        )
    }

    #[test]
    fn extract_returns_default_when_payload_absent() {
        // The pre-Phase-2 admin client sends `payload: None`. The
        // extractor must default to "release all bonds" so Phase 1
        // behaviour is preserved bit-for-bit.
        let msg = order_msg_with(None);
        let br = extract_bond_resolution(&msg);
        assert!(!br.slash_seller);
        assert!(!br.slash_buyer);
    }

    #[test]
    fn extract_returns_default_for_unrelated_payload_shapes() {
        // A payload of the wrong shape is upstream-rejected by verify
        // for AdminSettle/Cancel, but defending here means an exotic
        // future variant cannot accidentally activate a slash.
        let msg = order_msg_with(Some(Payload::TextMessage("hi".into())));
        let br = extract_bond_resolution(&msg);
        assert!(!br.slash_seller);
        assert!(!br.slash_buyer);
    }

    #[test]
    fn extract_returns_payload_when_present() {
        let payload = Payload::BondResolution(BondResolution {
            slash_seller: true,
            slash_buyer: false,
        });
        let msg = order_msg_with(Some(payload));
        let br = extract_bond_resolution(&msg);
        assert!(br.slash_seller);
        assert!(!br.slash_buyer);
    }

    #[tokio::test]
    async fn validate_null_payload_passes_with_no_bonds() {
        // null/false-false payload + no bond rows = legacy Phase 1
        // behaviour. Must pass without touching the DB beyond the
        // (empty) lookup.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let res = BondResolution {
            slash_seller: false,
            slash_buyer: false,
        };
        validate_bond_resolution(&pool, &order, &res).await.unwrap();
    }

    #[tokio::test]
    async fn validate_slash_buyer_passes_when_buyer_has_locked_bond() {
        // sell-order: taker is buyer, with a Locked bond.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let res = BondResolution {
            slash_seller: false,
            slash_buyer: true,
        };
        validate_bond_resolution(&pool, &order, &res).await.unwrap();
    }

    #[tokio::test]
    async fn validate_slash_seller_on_sell_apply_to_take_rejects() {
        // Spec test: cancel + slash_seller on a sell-order with
        // apply_to=take. The seller is the maker and has no bond (only
        // taker bonds in Phase 2). Must fail before any trade mutation.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        // Taker has a Locked bond, but the seller (maker) has none.
        insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let res = BondResolution {
            slash_seller: true,
            slash_buyer: false,
        };
        let err = validate_bond_resolution(&pool, &order, &res)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MostroCantDo(CantDoReason::InvalidPayload)),
            "expected CantDo(InvalidPayload), got {err:?}"
        );
    }

    #[tokio::test]
    async fn validate_rejects_when_bond_table_is_empty() {
        // Feature-disabled-style scenario: no bond rows at all. Any
        // slash flag must be rejected.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let res = BondResolution {
            slash_seller: false,
            slash_buyer: true,
        };
        let err = validate_bond_resolution(&pool, &order, &res)
            .await
            .unwrap_err();
        assert!(matches!(err, MostroCantDo(CantDoReason::InvalidPayload)));
    }

    #[tokio::test]
    async fn apply_null_payload_releases_all_active_bonds() {
        // payload=null preserves Phase 1: any active bond on the order
        // is released. Bond table contents are exercised; LND is not
        // touched because the bond has `hash = None`.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;

        let res = BondResolution {
            slash_seller: false,
            slash_buyer: false,
        };
        apply_bond_resolution(
            &pool,
            &mut StubSettle::new(),
            &order,
            &res,
            BondSlashReason::LostDispute,
        )
        .await
        .unwrap();

        let row: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            row.0,
            BondState::Released.to_string(),
            "null payload must release, not slash"
        );
    }

    #[tokio::test]
    async fn apply_slash_buyer_on_sell_order_transitions_taker_bond() {
        // Spec example: settle + slash_buyer=true on a sell-order. Taker
        // is the buyer; their Locked bond enters PendingPayout with the
        // split snapshot persisted on the row.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let res = BondResolution {
            slash_seller: false,
            slash_buyer: true,
        };
        apply_bond_resolution(
            &pool,
            &mut StubSettle::new(),
            &order,
            &res,
            BondSlashReason::LostDispute,
        )
        .await
        .unwrap();

        let row: (String, Option<String>, Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT state, slashed_reason, slashed_at, node_share_sats \
             FROM bonds WHERE id = ?",
        )
        .bind(bond.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, BondState::PendingPayout.to_string());
        assert_eq!(row.1.as_deref(), Some("lost-dispute"));
        assert!(row.2.unwrap() > 0, "slashed_at must be set");
        // No `[anti_abuse_bond]` block in test config → Settings::get_bond
        // returns None and the helper falls back to pct=0.0 (legacy
        // winner-takes-all). The load-bearing assertion is that the
        // snapshot is *persisted* on the row; the specific value is a
        // function of config and is exercised by math.rs tests.
        assert_eq!(row.3, Some(0));
    }

    #[tokio::test]
    async fn apply_slash_seller_on_sell_order_transitions_maker_bond() {
        // Phase 5 (§10.2 / §10.4 acceptance bullet 3): on a sell-order
        // the maker IS the seller, so `slash_seller=true` must resolve to
        // the maker's bond row via the §3.1 pubkey mapping — even though
        // the resolver is role-agnostic and matches on
        // `order.seller_pubkey`. With both a maker bond (seller) and a
        // taker bond (buyer) posted, slashing only the seller transitions
        // the maker bond to PendingPayout and releases the taker bond,
        // proving the two sides resolve orthogonally.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let maker_bond = insert_bond_with_role(
            &pool,
            order.id,
            maker_pk(),
            BondRole::Maker,
            BondState::Locked,
        )
        .await;
        let taker_bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let res = BondResolution {
            slash_seller: true,
            slash_buyer: false,
        };

        // Pre-flight validation must accept the directive: the seller
        // (maker) holds a Locked bond.
        validate_bond_resolution(&pool, &order, &res).await.unwrap();

        apply_bond_resolution(
            &pool,
            &mut StubSettle::new(),
            &order,
            &res,
            BondSlashReason::LostDispute,
        )
        .await
        .unwrap();

        let maker_row: (String, Option<String>) =
            sqlx::query_as("SELECT state, slashed_reason FROM bonds WHERE id = ?")
                .bind(maker_bond.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            maker_row.0,
            BondState::PendingPayout.to_string(),
            "maker bond must be slashed on slash_seller for a sell order"
        );
        assert_eq!(maker_row.1.as_deref(), Some("lost-dispute"));

        let taker_state: String = sqlx::query_scalar("SELECT state FROM bonds WHERE id = ?")
            .bind(taker_bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            taker_state,
            BondState::Released.to_string(),
            "the non-slashed taker bond must be released, not settled"
        );
    }

    #[tokio::test]
    async fn apply_slash_buyer_on_buy_order_transitions_maker_bond() {
        // Phase 5 (§3.1 mirror): on a buy-order the maker IS the buyer,
        // so `slash_buyer=true` resolves to the maker's bond row. This is
        // the buy-order counterpart of the sell-order test above and
        // completes the §10.4 acceptance bullet 3 matrix.
        let pool = setup_pool().await;
        // Buy order: maker is the buyer, taker is the seller.
        let order = fixture_order(Kind::Buy, taker_pk(), maker_pk());
        insert_order_row(&pool, &order).await;
        let maker_bond = insert_bond_with_role(
            &pool,
            order.id,
            maker_pk(),
            BondRole::Maker,
            BondState::Locked,
        )
        .await;
        let res = BondResolution {
            slash_seller: false,
            slash_buyer: true,
        };

        validate_bond_resolution(&pool, &order, &res).await.unwrap();
        apply_bond_resolution(
            &pool,
            &mut StubSettle::new(),
            &order,
            &res,
            BondSlashReason::LostDispute,
        )
        .await
        .unwrap();

        let row: (String, Option<String>) =
            sqlx::query_as("SELECT state, slashed_reason FROM bonds WHERE id = ?")
                .bind(maker_bond.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            row.0,
            BondState::PendingPayout.to_string(),
            "maker bond must be slashed on slash_buyer for a buy order"
        );
        assert_eq!(row.1.as_deref(), Some("lost-dispute"));
    }

    #[tokio::test]
    async fn apply_is_idempotent_on_already_pending_payout() {
        // A duplicate admin call (or a slash CAS racing with itself)
        // must not rebump `slashed_at` or rewrite `node_share_sats`.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let res = BondResolution {
            slash_seller: false,
            slash_buyer: true,
        };

        apply_bond_resolution(
            &pool,
            &mut StubSettle::new(),
            &order,
            &res,
            BondSlashReason::LostDispute,
        )
        .await
        .unwrap();
        let first: (String, Option<i64>, Option<i64>) =
            sqlx::query_as("SELECT state, slashed_at, node_share_sats FROM bonds WHERE id = ?")
                .bind(bond.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(first.0, BondState::PendingPayout.to_string());

        // Pretend a duplicate admin message arrived a second later.
        std::thread::sleep(std::time::Duration::from_secs(1));
        apply_bond_resolution(
            &pool,
            &mut StubSettle::new(),
            &order,
            &res,
            BondSlashReason::LostDispute,
        )
        .await
        .unwrap();
        let second: (String, Option<i64>, Option<i64>) =
            sqlx::query_as("SELECT state, slashed_at, node_share_sats FROM bonds WHERE id = ?")
                .bind(bond.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        // The state must not flip back to `Released` or anything else —
        // a regression in `find_active_bonds_for_order`'s state filter
        // could route the row through `release_bond` on the second pass
        // without this assertion catching it.
        assert_eq!(
            second.0,
            BondState::PendingPayout.to_string(),
            "second apply must not transition the bond out of PendingPayout"
        );
        assert_eq!(
            first, second,
            "second apply must not rebump state / slashed_at / node_share_sats"
        );
    }

    #[tokio::test]
    async fn apply_with_no_bond_rows_is_noop() {
        // Feature-disabled-shaped path: bond table is empty. The helper
        // must complete without error and without writing anything.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let res = BondResolution {
            slash_seller: false,
            slash_buyer: false,
        };
        apply_bond_resolution(
            &pool,
            &mut StubSettle::new(),
            &order,
            &res,
            BondSlashReason::LostDispute,
        )
        .await
        .unwrap();
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM bonds")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 0);
    }

    // ── Immediate-settle (the Phase 2 change shipped here) ──────────────────

    #[tokio::test]
    async fn slash_one_settles_exactly_one_htlc() {
        // Single slashed taker bond → `settle_hold_invoice` runs once
        // with that bond's preimage as part of the slash step. The row
        // ends up in `PendingPayout` for Phase 3 to handle the
        // counterparty payout asynchronously.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();
        let res = BondResolution {
            slash_seller: false,
            slash_buyer: true,
        };

        apply_bond_resolution(&pool, &mut ln, &order, &res, BondSlashReason::LostDispute)
            .await
            .unwrap();

        assert_eq!(
            ln.calls(),
            vec![stub_preimage()],
            "slash path must settle exactly the slashed bond's HTLC"
        );
        let state: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state.0, BondState::PendingPayout.to_string());
    }

    #[tokio::test]
    async fn slash_both_settles_both_htlcs() {
        // Both flags set + both buyer and seller carry a `Locked` bond:
        // `settle_hold_invoice` must run **twice** (once per slashed
        // bond) and both rows end up in `PendingPayout`. This is the
        // Phase 5+ "both behaved badly" path; Phase 2 cannot reach it
        // in production (taker-only world), but the slash machinery
        // must handle the case correctly when Phase 5 wires it.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let buyer_bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let seller_bond = insert_bond_with_role(
            &pool,
            order.id,
            maker_pk(),
            BondRole::Maker,
            BondState::Locked,
        )
        .await;
        let mut ln = StubSettle::new();
        let res = BondResolution {
            slash_seller: true,
            slash_buyer: true,
        };

        apply_bond_resolution(&pool, &mut ln, &order, &res, BondSlashReason::LostDispute)
            .await
            .unwrap();

        // Both preimages observed (order-independent: the apply loop
        // walks `find_active_bonds_for_order` results which are not
        // ordered by side).
        assert_eq!(
            ln.calls().len(),
            2,
            "both slashed bonds must have their HTLCs settled immediately"
        );
        for b in [&buyer_bond, &seller_bond] {
            let state: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
                .bind(b.id)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(state.0, BondState::PendingPayout.to_string());
        }
    }

    #[tokio::test]
    async fn non_slashed_bond_is_released_not_settled() {
        // When the resolution releases (no flags set), the slash path
        // must NOT touch `settle_hold_invoice` — release is the
        // Phase 1 `cancel_hold_invoice` flow.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();
        let res = BondResolution {
            slash_seller: false,
            slash_buyer: false,
        };

        apply_bond_resolution(&pool, &mut ln, &order, &res, BondSlashReason::LostDispute)
            .await
            .unwrap();

        assert!(
            ln.calls().is_empty(),
            "non-slashed (released) bonds must not invoke settle_hold_invoice"
        );
        let state: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state.0, BondState::Released.to_string());
    }

    #[tokio::test]
    async fn slash_treats_already_settled_as_success() {
        // Admin retry: the HTLC was claimed on a previous attempt but
        // the CAS failed. LND returns "already settled"; the slash
        // path must classify that as success via
        // `is_already_settled_error` and complete the CAS to
        // `PendingPayout`.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();
        ln.fail_next_with("code=AlreadyExists: invoice already settled");
        let res = BondResolution {
            slash_seller: false,
            slash_buyer: true,
        };

        apply_bond_resolution(&pool, &mut ln, &order, &res, BondSlashReason::LostDispute)
            .await
            .unwrap();

        let state: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            state.0,
            BondState::PendingPayout.to_string(),
            "already-settled error must not block the CAS"
        );
    }

    // ── Phase 4 — timeout-slash dispatch ────────────────────────────────────

    use crate::config::types::{AntiAbuseBondSettings, BondApplyTo};

    /// Bond config for the Phase 4 gate. `Default` is `enabled = false`;
    /// override only the three flags `slash_or_release_on_timeout`
    /// inspects.
    fn timeout_cfg(
        enabled: bool,
        slash_on_waiting_timeout: bool,
        apply_to: BondApplyTo,
    ) -> AntiAbuseBondSettings {
        AntiAbuseBondSettings {
            enabled,
            slash_on_waiting_timeout,
            apply_to,
            ..AntiAbuseBondSettings::default()
        }
    }

    /// `fixture_order` parks the order in `Dispute`; the Phase 4 dispatch
    /// keys off the waiting state, so override it.
    fn waiting_order(kind: Kind, seller_pk: &str, buyer_pk: &str, status: Status) -> Order {
        let mut o = fixture_order(kind, seller_pk, buyer_pk);
        o.status = status.to_string();
        o
    }

    async fn read_bond_state(pool: &Pool<Sqlite>, id: Uuid) -> String {
        let row: (String,) = sqlx::query_as("SELECT state FROM bonds WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
        row.0
    }

    #[tokio::test]
    async fn timeout_slash_disabled_releases_without_slashing() {
        // slash_on_waiting_timeout = false: even with the responsible
        // taker holding a Locked bond on a timed-out waiting state, the
        // bond is released (Phase 1 behaviour), never slashed, and the
        // HTLC is never settled.
        let pool = setup_pool().await;
        let order = waiting_order(
            Kind::Sell,
            maker_pk(),
            taker_pk(),
            Status::WaitingBuyerInvoice,
        );
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, false, BondApplyTo::Take);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert!(
            result.is_none(),
            "disabled timeout slash must not report a slash"
        );
        assert!(
            ln.calls().is_empty(),
            "release path must not settle the HTLC"
        );
        assert_eq!(
            read_bond_state(&pool, bond.id).await,
            BondState::Released.to_string()
        );
    }

    #[tokio::test]
    async fn timeout_slash_sell_buyer_silent_slashes_taker_bond() {
        // sell order, WaitingBuyerInvoice: the buyer is responsible and on
        // a sell order the buyer is the taker. Gate armed → the taker bond
        // is slashed with reason=Timeout and the HTLC is settled exactly
        // once. The dispatch reports the slashed bond.
        let pool = setup_pool().await;
        let order = waiting_order(
            Kind::Sell,
            maker_pk(),
            taker_pk(),
            Status::WaitingBuyerInvoice,
        );
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, true, BondApplyTo::Take);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert_eq!(
            result.map(|b| b.id),
            Some(bond.id),
            "must report the slashed bond for notification"
        );
        assert_eq!(
            ln.calls(),
            vec![stub_preimage()],
            "slash settles exactly the responsible bond's HTLC"
        );
        let row: (String, Option<String>, Option<i64>) =
            sqlx::query_as("SELECT state, slashed_reason, slashed_at FROM bonds WHERE id = ?")
                .bind(bond.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, BondState::PendingPayout.to_string());
        assert_eq!(row.1.as_deref(), Some("timeout"));
        assert!(row.2.unwrap() > 0, "slashed_at must be set");
    }

    #[tokio::test]
    async fn timeout_republish_retains_maker_bond_sell_order() {
        // Regression (PR #767 review): sell order, WaitingBuyerInvoice. The
        // buyer (taker) times out, so the order is **republished** to the
        // book — the maker (seller) is still committed to it. The taker
        // bond must be slashed, but the maker bond must stay `Locked`:
        // releasing it would put a takeable order back in the book with no
        // maker bond backing it. It is only released when the order itself
        // terminates.
        let pool = setup_pool().await;
        let order = waiting_order(
            Kind::Sell,
            maker_pk(),
            taker_pk(),
            Status::WaitingBuyerInvoice,
        );
        insert_order_row(&pool, &order).await;
        let maker_bond = insert_bond_with_role(
            &pool,
            order.id,
            maker_pk(),
            BondRole::Maker,
            BondState::Locked,
        )
        .await;
        let taker_bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();

        // apply_to=both so a maker bond is in play alongside the taker bond.
        let cfg = timeout_cfg(true, true, BondApplyTo::Both);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert_eq!(
            result.map(|b| b.id),
            Some(taker_bond.id),
            "the abandoning taker's bond is the one slashed"
        );
        assert_eq!(
            read_bond_state(&pool, taker_bond.id).await,
            BondState::PendingPayout.to_string(),
            "taker bond is slashed on the republish path"
        );
        assert_eq!(
            read_bond_state(&pool, maker_bond.id).await,
            BondState::Locked.to_string(),
            "maker bond must stay Locked when the order is republished"
        );
        assert_eq!(
            ln.calls(),
            vec![stub_preimage()],
            "only the slashed taker HTLC is settled; the maker HTLC is untouched"
        );
    }

    #[tokio::test]
    async fn timeout_republish_with_no_slash_still_retains_maker_bond() {
        // Same republish scenario but with the slash gate closed
        // (slash_on_waiting_timeout = false). The taker bond drains via the
        // Phase 1 release, but the maker bond must still be retained — the
        // order goes back to the book with the maker committed.
        let pool = setup_pool().await;
        let order = waiting_order(
            Kind::Sell,
            maker_pk(),
            taker_pk(),
            Status::WaitingBuyerInvoice,
        );
        insert_order_row(&pool, &order).await;
        let maker_bond = insert_bond_with_role(
            &pool,
            order.id,
            maker_pk(),
            BondRole::Maker,
            BondState::Locked,
        )
        .await;
        let taker_bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, false, BondApplyTo::Both);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert!(result.is_none(), "gate closed → no slash reported");
        assert!(ln.calls().is_empty(), "release path never settles an HTLC");
        assert_eq!(
            read_bond_state(&pool, taker_bond.id).await,
            BondState::Released.to_string(),
            "taker bond is released when the slash gate is closed"
        );
        assert_eq!(
            read_bond_state(&pool, maker_bond.id).await,
            BondState::Locked.to_string(),
            "maker bond is retained on republish even when no slash happens"
        );
    }

    #[tokio::test]
    async fn timeout_cancel_releases_maker_bond_sell_order() {
        // Counterpart to the republish case: sell order, WaitingPayment.
        // The seller (maker) is responsible, so the order is **cancelled**
        // outright (not republished). Because the order terminates, the
        // maker bond must be released — the retain-on-republish carve-out
        // must NOT leak into the terminal cancel path. Gate closed
        // (slash_on_waiting_timeout = false) keeps this purely about the
        // release routing, mirroring the republish/no-slash test above.
        let pool = setup_pool().await;
        let order = waiting_order(Kind::Sell, maker_pk(), taker_pk(), Status::WaitingPayment);
        insert_order_row(&pool, &order).await;
        let maker_bond = insert_bond_with_role(
            &pool,
            order.id,
            maker_pk(),
            BondRole::Maker,
            BondState::Locked,
        )
        .await;
        let taker_bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, false, BondApplyTo::Both);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert!(result.is_none());
        assert!(ln.calls().is_empty());
        assert_eq!(
            read_bond_state(&pool, maker_bond.id).await,
            BondState::Released.to_string(),
            "maker bond is released when the order is cancelled (terminal)"
        );
        assert_eq!(
            read_bond_state(&pool, taker_bond.id).await,
            BondState::Released.to_string(),
            "taker bond is released too on a terminal cancel"
        );
    }

    #[tokio::test]
    async fn timeout_slash_buy_seller_silent_slashes_taker_bond() {
        // buy order, WaitingPayment: the seller is responsible and on a
        // buy order the seller is the taker. (For a buy order the maker is
        // the buyer, so the taker's trade pubkey lives in `seller_pubkey`.)
        // Gate armed → taker bond slashed with reason=Timeout.
        let pool = setup_pool().await;
        let order = waiting_order(Kind::Buy, taker_pk(), maker_pk(), Status::WaitingPayment);
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, true, BondApplyTo::Take);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert_eq!(result.map(|b| b.id), Some(bond.id));
        assert_eq!(ln.calls(), vec![stub_preimage()]);
        assert_eq!(
            read_bond_state(&pool, bond.id).await,
            BondState::PendingPayout.to_string()
        );
    }

    #[tokio::test]
    async fn timeout_no_slash_when_responsible_party_is_maker_sell_order() {
        // sell order, WaitingPayment: the seller is responsible, and on a
        // sell order the seller is the *maker*, who holds no bond under
        // apply_to=take. The taker (buyer) bond exists but belongs to the
        // non-responsible party — it must be released, never slashed.
        // This is the load-bearing money-safety case: a counterparty
        // going silent must not cost the *other* party their bond.
        let pool = setup_pool().await;
        let order = waiting_order(Kind::Sell, maker_pk(), taker_pk(), Status::WaitingPayment);
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, true, BondApplyTo::Take);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert!(
            result.is_none(),
            "maker-responsible row must not slash the taker's bond"
        );
        assert!(ln.calls().is_empty());
        assert_eq!(
            read_bond_state(&pool, bond.id).await,
            BondState::Released.to_string()
        );
    }

    #[tokio::test]
    async fn timeout_no_slash_when_responsible_party_is_maker_buy_order() {
        // buy order, WaitingBuyerInvoice: the buyer is responsible, and on
        // a buy order the buyer is the maker (no bond under apply_to=take).
        // The taker (seller) bond is released, not slashed.
        let pool = setup_pool().await;
        let order = waiting_order(
            Kind::Buy,
            taker_pk(),
            maker_pk(),
            Status::WaitingBuyerInvoice,
        );
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, true, BondApplyTo::Take);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert!(result.is_none());
        assert!(ln.calls().is_empty());
        assert_eq!(
            read_bond_state(&pool, bond.id).await,
            BondState::Released.to_string()
        );
    }

    #[tokio::test]
    async fn timeout_slash_skipped_when_apply_to_make_only() {
        // apply_to=make: the taker side posts no bond, so the timeout path
        // must not slash a taker bond even with an otherwise-armed config.
        let pool = setup_pool().await;
        let order = waiting_order(
            Kind::Sell,
            maker_pk(),
            taker_pk(),
            Status::WaitingBuyerInvoice,
        );
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, true, BondApplyTo::Make);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert!(result.is_none());
        assert!(ln.calls().is_empty());
        assert_eq!(
            read_bond_state(&pool, bond.id).await,
            BondState::Released.to_string()
        );
    }

    // ── Phase 7 — maker timeout slash ───────────────────────────────────────

    #[tokio::test]
    async fn timeout_maker_responsible_slashes_maker_bond_sell_order() {
        // Phase 7: sell order, WaitingPayment — the seller is responsible
        // and on a sell order the seller is the *maker*. With apply_to=make
        // armed, the maker's bond is slashed with reason=Timeout (the §9.2
        // "no slash" row filled in by Phase 7).
        let pool = setup_pool().await;
        let order = waiting_order(Kind::Sell, maker_pk(), taker_pk(), Status::WaitingPayment);
        insert_order_row(&pool, &order).await;
        let maker_bond = insert_bond_with_role(
            &pool,
            order.id,
            maker_pk(),
            BondRole::Maker,
            BondState::Locked,
        )
        .await;
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, true, BondApplyTo::Make);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert_eq!(
            result.map(|b| b.id),
            Some(maker_bond.id),
            "must report the slashed maker bond for notification"
        );
        assert_eq!(
            ln.calls(),
            vec![stub_preimage()],
            "the non-range maker slash settles the HTLC inline"
        );
        let row: (String, Option<String>) =
            sqlx::query_as("SELECT state, slashed_reason FROM bonds WHERE id = ?")
                .bind(maker_bond.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, BondState::PendingPayout.to_string());
        assert_eq!(row.1.as_deref(), Some("timeout"));
    }

    #[tokio::test]
    async fn timeout_maker_responsible_buy_order_slashes_maker_and_releases_taker() {
        // Phase 7 buy-order mirror: WaitingBuyerInvoice → buyer responsible,
        // and on a buy order the buyer is the maker. Under apply_to=both the
        // taker (seller) also holds a bond — it belongs to the
        // non-responsible party, so it must be released, never slashed, and
        // never retained (the timeout cancels the order outright).
        let pool = setup_pool().await;
        let order = waiting_order(
            Kind::Buy,
            taker_pk(),
            maker_pk(),
            Status::WaitingBuyerInvoice,
        );
        insert_order_row(&pool, &order).await;
        let maker_bond = insert_bond_with_role(
            &pool,
            order.id,
            maker_pk(),
            BondRole::Maker,
            BondState::Locked,
        )
        .await;
        let taker_bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, true, BondApplyTo::Both);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert_eq!(result.map(|b| b.id), Some(maker_bond.id));
        assert_eq!(
            read_bond_state(&pool, maker_bond.id).await,
            BondState::PendingPayout.to_string(),
            "maker bond slashed on maker-responsible timeout"
        );
        assert_eq!(
            read_bond_state(&pool, taker_bond.id).await,
            BondState::Released.to_string(),
            "the non-responsible taker's bond is released on the terminal cancel"
        );
        assert_eq!(
            ln.calls(),
            vec![stub_preimage()],
            "only the slashed maker HTLC is settled"
        );
    }

    #[tokio::test]
    async fn timeout_maker_slash_skipped_when_apply_to_take_only() {
        // Per-role gate: a maker-responsible timeout with a leftover Locked
        // maker bond (posted during a prior apply_to=make period) must NOT
        // slash under apply_to=take — the gate checks the responsible
        // party's posting role, not "any side is covered". The bond drains
        // via release instead.
        let pool = setup_pool().await;
        let order = waiting_order(Kind::Sell, maker_pk(), taker_pk(), Status::WaitingPayment);
        insert_order_row(&pool, &order).await;
        let maker_bond = insert_bond_with_role(
            &pool,
            order.id,
            maker_pk(),
            BondRole::Maker,
            BondState::Locked,
        )
        .await;
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, true, BondApplyTo::Take);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert!(result.is_none());
        assert!(ln.calls().is_empty());
        assert_eq!(
            read_bond_state(&pool, maker_bond.id).await,
            BondState::Released.to_string()
        );
    }

    #[tokio::test]
    async fn timeout_range_maker_slash_records_child_and_keeps_parent_locked() {
        // Phase 7 × Phase 6: a maker-responsible timeout on a *range* order
        // goes through the partial-slash path — a proportional child row is
        // recorded (slice fiat 40 / max 100 × bond 1000 = 400, reason
        // timeout) and the parent HTLC stays Locked; the single settle
        // happens at range close, never here. The reported bond is the
        // child (it carries the slice's slashed amount for the notice).
        // The taker's own bond is released on the terminal cancel.
        let pool = setup_pool().await;
        let mut root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        root.status = Status::WaitingPayment.to_string();
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        let taker_bond = insert_bond(&pool, root.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, true, BondApplyTo::Both);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &root, Some(&cfg))
            .await
            .unwrap();

        let child = result.expect("range maker timeout must report the child slash row");
        assert_eq!(child.parent_bond_id, Some(parent.id));
        assert_eq!(child.child_order_id, Some(root.id));
        assert_eq!(child.amount_sats, 400, "proportional slice share");
        assert_eq!(child.state, BondState::PendingPayout.to_string());
        assert_eq!(child.slashed_reason.as_deref(), Some("timeout"));
        assert_eq!(child.pubkey, maker_pk(), "the maker is the slashed party");

        assert!(
            ln.calls().is_empty(),
            "the parent HTLC must NOT be settled mid-range (settle-at-close)"
        );
        let parent_row = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(parent_row.state, BondState::Locked.to_string());
        assert_eq!(parent_row.slashed_share_sats, 400);
        assert_eq!(
            read_bond_state(&pool, taker_bond.id).await,
            BondState::Released.to_string(),
            "taker bond released on the terminal cancel"
        );
    }

    #[tokio::test]
    async fn timeout_range_maker_slash_resolves_root_bond_from_descendant_slice() {
        // The maker bond lives on the range *root*; a timeout on a
        // descendant slice (range remainder spawned by an earlier release)
        // must walk `range_parent_id` to find it and record the child slash
        // against the slice's own order id.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 0, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let mut slice = range_slice(Kind::Sell, maker_pk(), taker_pk(), 25, 10, 100);
        slice.status = Status::WaitingPayment.to_string();
        slice.range_parent_id = Some(root.id);
        insert_range_order_row(&pool, &slice).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, true, BondApplyTo::Make);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &slice, Some(&cfg))
            .await
            .unwrap();

        let child = result.expect("slice timeout must resolve the root's maker bond");
        assert_eq!(child.parent_bond_id, Some(parent.id));
        assert_eq!(child.child_order_id, Some(slice.id));
        assert_eq!(child.amount_sats, 250, "25/100 of the 1000-sat bond");
        assert!(ln.calls().is_empty());
        assert_eq!(
            read_bond_state(&pool, parent.id).await,
            BondState::Locked.to_string()
        );
    }

    #[tokio::test]
    async fn timeout_range_maker_slash_is_idempotent_per_slice() {
        // A slice whose share was already slashed (e.g. by a dispute, or by
        // a prior tick whose order-persist failed) must not be slashed
        // twice, and — crucially for the notice — the dispatch must report
        // None so the maker is never re-notified for the same slash.
        let pool = setup_pool().await;
        let mut root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        root.status = Status::WaitingPayment.to_string();
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        // Pre-existing child slash for this same slice.
        let inserted = record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.0,
        )
        .await
        .unwrap();
        assert!(inserted, "fixture insert must land");
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, true, BondApplyTo::Make);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &root, Some(&cfg))
            .await
            .unwrap();

        assert!(
            result.is_none(),
            "an already-slashed slice must not re-notify"
        );
        assert!(ln.calls().is_empty());
        let children = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap();
        assert_eq!(children.len(), 1, "no duplicate child row");
        assert_eq!(
            children[0].slashed_reason.as_deref(),
            Some("lost-dispute"),
            "the original slash row is untouched"
        );
    }

    #[tokio::test]
    async fn timeout_no_config_releases_bond() {
        // No [anti_abuse_bond] block (cfg = None): the dispatch still
        // drains any active bond (release), and never slashes. This is the
        // path that cleans up bonds left over from a previously-enabled
        // period.
        let pool = setup_pool().await;
        let order = waiting_order(
            Kind::Sell,
            maker_pk(),
            taker_pk(),
            Status::WaitingBuyerInvoice,
        );
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();

        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, None)
            .await
            .unwrap();

        assert!(result.is_none());
        assert!(ln.calls().is_empty());
        assert_eq!(
            read_bond_state(&pool, bond.id).await,
            BondState::Released.to_string()
        );
    }

    #[tokio::test]
    async fn timeout_slash_settle_failure_records_the_slash_for_retry() {
        // The scheduler moves the order on after this call, so nothing
        // reads its waiting status again: the slash a failed settle left
        // undone must be recorded on the bond itself, or it is lost.
        let pool = setup_pool().await;
        let order = waiting_order(
            Kind::Sell,
            maker_pk(),
            taker_pk(),
            Status::WaitingBuyerInvoice,
        );
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();
        ln.fail_next_with("code=Unavailable: connection refused");

        let cfg = timeout_cfg(true, true, BondApplyTo::Take);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert!(
            result.is_none(),
            "an unconfirmed slash must not be reported to the caller"
        );
        let row: (String, Option<String>, Option<String>, Option<i64>) = sqlx::query_as(
            "SELECT state, slashed_reason, payout_recipient, slashed_at FROM bonds WHERE id = ?",
        )
        .bind(bond.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, "pending-settle", "the slash must stay owed");
        assert_eq!(row.1, Some(BondSlashReason::Timeout.to_string()));
        assert_eq!(row.2.as_deref(), Some(maker_pk()));
        assert_eq!(row.3, None, "the bond is not slashed until it settles");
    }

    #[tokio::test]
    async fn notify_bond_slashed_targets_the_slashed_user() {
        // The forfeiture notice goes to the bonded (slashed) taker,
        // carrying Action::BondSlashed scoped to the order.
        use crate::config::MESSAGE_QUEUES;
        let pool = setup_pool().await;
        let order = waiting_order(
            Kind::Sell,
            maker_pk(),
            taker_pk(),
            Status::WaitingBuyerInvoice,
        );
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::PendingPayout).await;

        notify_bond_slashed(&order, &bond).await;

        let recipients: Vec<String> = MESSAGE_QUEUES
            .queue_order_msg
            .read()
            .await
            .iter()
            .filter(|(m, _)| {
                let k = m.get_inner_message_kind();
                k.id == Some(order.id) && k.action == Action::BondSlashed
            })
            .map(|(_, pk)| pk.to_string())
            .collect();
        assert_eq!(
            recipients,
            vec![taker_pk().to_string()],
            "BondSlashed must be enqueued to the slashed taker only"
        );
    }

    // ── Phase 6: range-order maker bond ────────────────────────────────

    use crate::app::bond::db::{
        find_bond_by_id, find_child_slashes_for_parent, find_maker_bond_for_order,
        find_range_root_order,
    };

    /// Insert an order row including the range columns (`min_amount`,
    /// `max_amount`, `range_parent_id`) that `insert_order_row` omits.
    async fn insert_range_order_row(pool: &Pool<Sqlite>, order: &Order) {
        sqlx::query(
            r#"INSERT INTO orders (
                id, kind, event_id, status, premium, payment_method,
                amount, fiat_code, fiat_amount, min_amount, max_amount,
                range_parent_id, created_at, expires_at, seller_pubkey, buyer_pubkey
            ) VALUES (?, ?, ?, ?, 0, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(order.id)
        .bind(&order.kind)
        .bind(order.id.simple().to_string())
        .bind(&order.status)
        .bind(&order.payment_method)
        .bind(order.amount)
        .bind(&order.fiat_code)
        .bind(order.fiat_amount)
        .bind(order.min_amount)
        .bind(order.max_amount)
        .bind(order.range_parent_id)
        .bind(order.created_at)
        .bind(order.expires_at)
        .bind(order.seller_pubkey.as_deref())
        .bind(order.buyer_pubkey.as_deref())
        .execute(pool)
        .await
        .expect("insert range order");
    }

    /// A range-order slice: `amount = 0`, `min`/`max` set (so
    /// `is_range_order()` and the root-`max_amount` check hold).
    fn range_slice(
        kind: Kind,
        seller_pk: &str,
        buyer_pk: &str,
        fiat_amount: i64,
        min: i64,
        max: i64,
    ) -> Order {
        let mut o = fixture_order(kind, seller_pk, buyer_pk);
        o.amount = 0;
        o.fiat_amount = fiat_amount;
        o.min_amount = Some(min);
        o.max_amount = Some(max);
        o
    }

    /// A `Locked` parent maker bond with a settleable preimage and **no**
    /// `hash` (so the release path skips the live LND `cancel_hold_invoice`
    /// and the settle path is exercised only via the `StubSettle`).
    async fn insert_parent_maker_bond(
        pool: &Pool<Sqlite>,
        order_id: Uuid,
        pubkey: &str,
        amount_sats: i64,
    ) -> Bond {
        let mut b = Bond::new_requested(order_id, pubkey.to_string(), BondRole::Maker, amount_sats);
        b.state = BondState::Locked.to_string();
        b.preimage = Some(stub_preimage());
        b.hash = None;
        b.clone().create(pool).await.unwrap();
        b
    }

    #[tokio::test]
    async fn record_maker_slice_slash_is_proportional() {
        // sell range order: maker = seller. max fiat = 100, slice fiat = 40,
        // bond = 1000 → slash = round(1000 * 40/100) = 400; node 50% = 200.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;

        record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap();

        let children = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap();
        assert_eq!(children.len(), 1);
        let c = &children[0];
        assert_eq!(c.amount_sats, 400, "proportional slice share");
        assert_eq!(c.node_share_sats, Some(200));
        assert_eq!(c.state, BondState::PendingPayout.to_string());
        assert_eq!(c.parent_bond_id, Some(parent.id));
        assert_eq!(c.child_order_id, Some(root.id));
        assert_eq!(c.order_id, root.id);
        // Maker's slice-side (seller) key, so Phase 3 pays the buyer winner.
        assert_eq!(c.pubkey, maker_pk());
        assert!(c.slashed_at.is_some());
        assert!(c.preimage.is_none(), "child shares the parent HTLC");

        // Parent accumulates the running total but stays Locked (no settle).
        let p = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(p.slashed_share_sats, 400);
        assert_eq!(p.state, BondState::Locked.to_string());
    }

    #[tokio::test]
    async fn record_maker_slice_slash_clamps_cumulative_to_bond() {
        // Two slices that together exceed the bond must clamp so the
        // cumulative slashed share never exceeds `amount_sats`.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 80, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;

        // First slice 80/100 → 800.
        record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.0,
        )
        .await
        .unwrap();
        // Reload parent (slashed_share_sats now 800) and slash a *second*,
        // distinct slice (its own order row) of another 80/100 → raw 800, but
        // only 200 remaining → clamp to 200.
        let parent = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        let slice2 = range_slice(Kind::Sell, maker_pk(), taker_pk(), 80, 10, 100);
        insert_range_order_row(&pool, &slice2).await;
        record_maker_slice_slash(
            &pool,
            &slice2,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.0,
        )
        .await
        .unwrap();

        let children = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap();
        let total: i64 = children.iter().map(|c| c.amount_sats).sum();
        assert_eq!(total, 1000, "cumulative slash clamped to the bond amount");
    }

    #[tokio::test]
    async fn range_close_no_slashes_releases_maker_bond() {
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;

        let stub = StubSettle::new();
        resolve_range_maker_bond_at_close(&pool, &mut stub.clone(), &root)
            .await
            .unwrap();

        assert!(
            stub.calls().is_empty(),
            "no slice was ever slashed → the HTLC must be cancelled, not settled"
        );
        let p = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(p.state, BondState::Released.to_string());
        assert!(find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn range_close_with_one_slash_settles_once_and_refunds_remainder() {
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap();

        let stub = StubSettle::new();
        resolve_range_maker_bond_at_close(&pool, &mut stub.clone(), &root)
            .await
            .unwrap();

        // Settled exactly once, with the parent preimage.
        assert_eq!(stub.calls(), vec![stub_preimage()]);
        let p = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(p.state, BondState::Slashed.to_string());

        let children = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap();
        assert_eq!(children.len(), 2, "slice slash + maker refund row");
        let refund = children
            .iter()
            .find(|c| c.child_order_id.is_none())
            .expect("a maker-refund row");
        assert_eq!(refund.amount_sats, 600, "1000 bond - 400 slashed");
        assert_eq!(refund.node_share_sats, Some(0), "full refund to the maker");
        assert_eq!(refund.pubkey, maker_pk());
        assert_eq!(refund.order_id, root.id);
        assert_eq!(refund.state, BondState::PendingPayout.to_string());

        // Idempotent: a second close (parent now Slashed) is a no-op.
        resolve_range_maker_bond_at_close(&pool, &mut stub.clone(), &root)
            .await
            .unwrap();
        assert_eq!(stub.calls().len(), 1, "no second settle");
        assert_eq!(
            find_child_slashes_for_parent(&pool, parent.id)
                .await
                .unwrap()
                .len(),
            2,
            "no duplicate refund row"
        );
    }

    #[tokio::test]
    async fn range_close_crash_after_settle_is_resumed() {
        // The settle precedes one atomic state+rows transaction. If the HTLC
        // settles but the transaction fails (crash / DB error before commit),
        // the parent must stay `Locked` with NO refund row and NO re-anchor —
        // so the Locked-keyed reconciliation sweep covers the window — and a
        // later retry (mock reports "already settled") completes the close.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap();
        // Snapshot the slice child's pre-close slashed_at to prove it is only
        // re-anchored on a committed close.
        let slice_before = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap()
            .into_iter()
            .find(|c| c.child_order_id.is_some())
            .expect("slice child");
        let original_slashed_at = slice_before.slashed_at;

        // Inject a DB failure mid-transaction: a trigger that aborts the
        // maker-refund INSERT (the row with parent_bond_id set, child_order_id
        // NULL). The slice-slash insert and the CAS/UPDATE are unaffected.
        sqlx::query(
            "CREATE TRIGGER bond_refund_fail BEFORE INSERT ON bonds \
             WHEN NEW.parent_bond_id IS NOT NULL AND NEW.child_order_id IS NULL \
             BEGIN SELECT RAISE(ABORT, 'injected refund insert failure'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Settle succeeds, then the transaction aborts → the whole close errors.
        let stub = StubSettle::new();
        let err = resolve_range_maker_bond_at_close(&pool, &mut stub.clone(), &root).await;
        assert!(
            err.is_err(),
            "a failed close transaction must surface as Err"
        );
        assert_eq!(stub.calls(), vec![stub_preimage()], "settle attempted once");

        // Parent rolled back to Locked; no refund row; slice child NOT re-anchored.
        let p = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(
            p.state,
            BondState::Locked.to_string(),
            "parent must remain Locked so the sweep retries it"
        );
        let children = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap();
        assert_eq!(children.len(), 1, "no refund row was written");
        assert!(children.iter().all(|c| c.child_order_id.is_some()));
        let slice_mid = children
            .iter()
            .find(|c| c.child_order_id.is_some())
            .unwrap();
        assert_eq!(
            slice_mid.slashed_at, original_slashed_at,
            "the slice claim window must not re-anchor until the close commits"
        );

        // Remove the injected failure and re-run the close (the sweep's retry).
        // The HTLC is already settled, so LND reports "already settled".
        sqlx::query("DROP TRIGGER bond_refund_fail")
            .execute(&pool)
            .await
            .unwrap();
        // Backdate the slice child so the close-time re-anchor is observable
        // despite 1-second timestamp granularity.
        sqlx::query(
            "UPDATE bonds SET slashed_at = 1000000 \
             WHERE parent_bond_id = ? AND child_order_id IS NOT NULL",
        )
        .bind(parent.id)
        .execute(&pool)
        .await
        .unwrap();
        let before_close = Utc::now().timestamp();
        stub.fail_next_with("invoice already settled");
        resolve_range_maker_bond_at_close(&pool, &mut stub.clone(), &root)
            .await
            .unwrap();

        // Now fully closed: settle attempted twice, but rows written once.
        assert_eq!(stub.calls().len(), 2, "settle re-attempted on retry");
        let p = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(p.state, BondState::Slashed.to_string());
        let children = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap();
        assert_eq!(children.len(), 2, "exactly one refund row after the retry");
        let refund = children
            .iter()
            .find(|c| c.child_order_id.is_none())
            .expect("maker refund row");
        assert_eq!(refund.amount_sats, 600);
        assert_eq!(refund.node_share_sats, Some(0));
        let slice_after = children
            .iter()
            .find(|c| c.child_order_id.is_some())
            .unwrap();
        assert!(
            slice_after.slashed_at.unwrap() >= before_close,
            "slice claim window re-anchored at close time once committed (got {:?})",
            slice_after.slashed_at
        );
    }

    #[tokio::test]
    async fn settle_already_settled_is_treated_as_success() {
        // A double-settle (LND returns "already settled") is classified as
        // success, so a close after a crashed settle still completes normally.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap();

        let stub = StubSettle::new();
        stub.fail_next_with("invoice already settled");
        resolve_range_maker_bond_at_close(&pool, &mut stub.clone(), &root)
            .await
            .unwrap();

        assert_eq!(stub.calls(), vec![stub_preimage()], "settle attempted once");
        let p = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(p.state, BondState::Slashed.to_string());
        let refund = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap()
            .into_iter()
            .find(|c| c.child_order_id.is_none())
            .expect("maker refund row");
        assert_eq!(refund.amount_sats, 600);
    }

    #[tokio::test]
    async fn apply_range_maker_slash_records_child_without_settling() {
        let pool = setup_pool().await;
        // sell range order: `slash_seller` targets the maker (seller).
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;

        let res = BondResolution {
            slash_seller: true,
            slash_buyer: false,
        };
        let stub = StubSettle::new();
        apply_bond_resolution(
            &pool,
            &mut stub.clone(),
            &root,
            &res,
            BondSlashReason::LostDispute,
        )
        .await
        .unwrap();

        assert!(
            stub.calls().is_empty(),
            "a range maker slash records a child row but must NOT settle inline"
        );
        let p = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(p.state, BondState::Locked.to_string());
        let children = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].amount_sats, 400);
        assert_eq!(children[0].child_order_id, Some(root.id));
    }

    #[tokio::test]
    async fn maker_bond_resolves_from_descendant_slice() {
        // The maker bond lives on the range root; a slash on a descendant
        // slice must still find it by walking `range_parent_id`.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 30, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;

        let mut c1 = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 70);
        c1.range_parent_id = Some(root.id);
        insert_range_order_row(&pool, &c1).await;

        let found = find_maker_bond_for_order(&pool, &c1)
            .await
            .unwrap()
            .expect("maker bond resolved via the range root");
        assert_eq!(found.id, parent.id);

        let resolved_root = find_range_root_order(&pool, c1.clone()).await.unwrap();
        assert_eq!(resolved_root.id, root.id);
    }

    #[tokio::test]
    async fn range_close_reanchors_slice_child_claim_window() {
        // A child's payout claim window must start at *close* time, not at
        // slice-slash time — otherwise a long-open range could forfeit the
        // child the instant it becomes payable.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap();

        // Backdate the slice child's slashed_at to simulate a range that
        // stayed open well past the claim window before closing.
        sqlx::query(
            "UPDATE bonds SET slashed_at = ? WHERE parent_bond_id = ? AND child_order_id IS NOT NULL",
        )
        .bind(1_000_000i64)
        .bind(parent.id)
        .execute(&pool)
        .await
        .unwrap();

        let before_close = Utc::now().timestamp();
        resolve_range_maker_bond_at_close(&pool, &mut StubSettle::new(), &root)
            .await
            .unwrap();

        let children = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap();
        let slice = children
            .iter()
            .find(|c| c.child_order_id.is_some())
            .expect("slice child");
        assert!(
            slice.slashed_at.unwrap() >= before_close,
            "slice child claim window must re-anchor at close time, got {:?}",
            slice.slashed_at
        );
    }

    #[tokio::test]
    async fn record_maker_slice_slash_is_idempotent_per_slice() {
        // Recording the same slice twice (e.g. a retry while the parent HTLC
        // is still Locked) must NOT insert a second child row or double the
        // accumulated share.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;

        record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap();
        // Reload parent (slashed_share_sats now 400) and replay the slash.
        let parent = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap();

        let children = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap();
        assert_eq!(children.len(), 1, "the slice must be slashed exactly once");
        assert_eq!(children[0].amount_sats, 400);
        let p = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(p.slashed_share_sats, 400, "share must not double on replay");
    }

    #[tokio::test]
    async fn record_maker_slice_slash_skipped_once_parent_left_locked() {
        // Race guard: once the parent close wins its `Locked → Slashed` CAS and
        // settles + refunds the single HTLC, a slice slash that lands afterwards
        // must NOT insert a child row — otherwise the scheduler would pay that
        // orphan out on top of the already-distributed HTLC. The INSERT's
        // `EXISTS (parent still Locked)` guard makes it a no-op (rows_affected =
        // 0), independent of the per-slice uniqueness guard.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;

        // Simulate the close having already moved the parent off `Locked`.
        sqlx::query("UPDATE bonds SET state = ? WHERE id = ?")
            .bind(BondState::Slashed.to_string())
            .bind(parent.id)
            .execute(&pool)
            .await
            .unwrap();

        // A slice slash arriving after the close is dropped silently.
        record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap();

        let children = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap();
        assert!(
            children.is_empty(),
            "no child row may be inserted once the parent has left Locked"
        );
    }

    #[tokio::test]
    async fn slice_slash_unique_index_rejects_forced_duplicate() {
        // Item 1: the partial UNIQUE index on (parent_bond_id, child_order_id)
        // enforces "one slash row per slice" at the schema level, even for a
        // caller that bypasses the `INSERT ... WHERE NOT EXISTS` guard. A
        // forced raw duplicate insert must fail with a unique violation.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;

        // First child row via the normal path.
        record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap();

        // A raw insert of a second child row for the same (parent, child) —
        // no `WHERE NOT EXISTS` guard — must be rejected by the index.
        let now = Utc::now().timestamp();
        let forced = sqlx::query(
            "INSERT INTO bonds \
                (id, order_id, parent_bond_id, child_order_id, pubkey, role, \
                 amount_sats, state, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::new_v4())
        .bind(root.id)
        .bind(parent.id)
        .bind(root.id)
        .bind(maker_pk())
        .bind(BondRole::Maker.to_string())
        .bind(123)
        .bind(BondState::PendingPayout.to_string())
        .bind(now)
        .execute(&pool)
        .await;
        let err = forced.expect_err("duplicate child slash must violate the unique index");
        assert!(
            is_unique_violation(&err),
            "expected a unique-constraint violation, got {err:?}"
        );

        // The maker-refund shape (child_order_id NULL) and parent rows are
        // unconstrained: SQLite treats NULLs as distinct, so this succeeds.
        let refund = sqlx::query(
            "INSERT INTO bonds \
                (id, order_id, parent_bond_id, child_order_id, pubkey, role, \
                 amount_sats, state, created_at) \
             VALUES (?, ?, ?, NULL, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::new_v4())
        .bind(root.id)
        .bind(parent.id)
        .bind(maker_pk())
        .bind(BondRole::Maker.to_string())
        .bind(456)
        .bind(BondState::PendingPayout.to_string())
        .bind(now)
        .execute(&pool)
        .await;
        assert!(
            refund.is_ok(),
            "a maker-refund row (child_order_id NULL) must be unconstrained: {refund:?}"
        );
    }

    #[tokio::test]
    async fn reconcile_sweep_retries_stranded_locked_parent_after_failed_close() {
        // Item 2: a transient settle failure on the first close leaves the
        // parent `Locked` even though the range is terminal. The
        // reconciliation sweep must retry and drive it to `Slashed`, unblocking
        // the slice child rows.
        let pool = setup_pool().await;
        let mut root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        // Whole range terminated (cooperatively canceled).
        root.status = Status::CooperativelyCanceled.to_string();
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap();

        // First close: settle fails transiently → parent stays Locked.
        let failing = StubSettle::new();
        failing.fail_next_with("transient lnd transport error");
        resolve_range_maker_bond_at_close(&pool, &mut failing.clone(), &root)
            .await
            .unwrap();
        let p = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(
            p.state,
            BondState::Locked.to_string(),
            "a failed settle must leave the parent retryably Locked"
        );

        // The sweep finds the stranded parent (range tree fully terminal) and
        // retries the close with a healthy LND stub.
        let healthy = StubSettle::new();
        let resolved = reconcile_stranded_range_maker_bonds_with(&pool, &mut healthy.clone()).await;
        assert_eq!(resolved, 1, "exactly one stranded parent resolved");
        assert_eq!(healthy.calls(), vec![stub_preimage()], "HTLC settled once");

        let p = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(
            p.state,
            BondState::Slashed.to_string(),
            "the sweep drives the parent to Slashed"
        );
        // The slice child is now unblocked (parent no longer Locked) and a
        // maker-refund row exists.
        let children = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap();
        assert_eq!(children.len(), 2, "slice slash + maker refund row");
        assert!(children
            .iter()
            .all(|c| c.state == BondState::PendingPayout.to_string()));
    }

    #[tokio::test]
    async fn reconcile_sweep_skips_open_range() {
        // The sweep must never disturb a legitimately-open range whose maker
        // bond is `Locked` by design (a slice can still be taken).
        let pool = setup_pool().await;
        let mut root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        root.status = Status::Active.to_string(); // still on the book
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;

        let stub = StubSettle::new();
        let resolved = reconcile_stranded_range_maker_bonds_with(&pool, &mut stub.clone()).await;
        assert_eq!(resolved, 0, "an open range must not be swept");
        assert!(stub.calls().is_empty(), "no HTLC touched");
        let p = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(p.state, BondState::Locked.to_string());
    }

    #[tokio::test]
    async fn reconcile_sweep_isolates_a_bad_root_and_processes_the_rest() {
        // Per-root isolation (§8.2): a `Locked` maker parent whose range-root
        // order can't be resolved (here: a missing order row → `Order::by_id`
        // returns None) must only skip that root, never abort the tick and
        // starve every other stranded bond. The tree-check error path shares
        // the same `continue`.
        let pool = setup_pool().await;

        // Bad root: a Locked maker parent bond whose order_id has no order row
        // (a corrupt/partially-deleted state). FK enforcement is on by
        // default, so drop it just for this orphan insert to simulate that.
        let orphan_order_id = Uuid::new_v4();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&pool)
            .await
            .unwrap();
        let bad = insert_parent_maker_bond(&pool, orphan_order_id, maker_pk(), 1000).await;
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&pool)
            .await
            .unwrap();

        // Good root: a fully-terminal range with one slashed slice — stranded
        // and genuinely resolvable.
        let mut good = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        good.status = Status::CooperativelyCanceled.to_string();
        insert_range_order_row(&pool, &good).await;
        let good_parent = insert_parent_maker_bond(&pool, good.id, maker_pk(), 1000).await;
        record_maker_slice_slash(
            &pool,
            &good,
            &good,
            &good_parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap();

        let stub = StubSettle::new();
        let resolved = reconcile_stranded_range_maker_bonds_with(&pool, &mut stub.clone()).await;

        // The good root was still processed despite the bad root.
        assert_eq!(resolved, 1, "the valid stranded root must still resolve");
        let gp = find_bond_by_id(&pool, good_parent.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(gp.state, BondState::Slashed.to_string());
        // The bad root's bond is untouched (still Locked, never settled).
        let bp = find_bond_by_id(&pool, bad.id).await.unwrap().unwrap();
        assert_eq!(bp.state, BondState::Locked.to_string());
    }

    #[tokio::test]
    async fn range_close_conserves_sats_across_two_slices() {
        // Item 3: wallet-accounting invariant. With 2 distinct slices slashed
        // (exercising accumulation + rounding), the sum of every child row's
        // amount_sats (slice slashes + maker refund) equals the parent bond
        // exactly, and node retention (Σ node_share_sats) + counterparty
        // payouts (Σ amount - node_share) == the parent bond. The maker refund
        // absorbs any rounding remainder by construction (refund = bond -
        // Σ slice_slashes), so no sat is created or lost.
        let pool = setup_pool().await;
        // max fiat 7, bond 1000: slice fiat 2 → round(1000*2/7)=286,
        // slice fiat 3 → round(1000*3/7)=429. Both round (285.71 / 428.57),
        // so the refund (1000-715=285) must absorb the remainder.
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 2, 1, 7);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        let node_pct = 0.3;

        record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            node_pct,
        )
        .await
        .unwrap();
        // Second, distinct slice (own order row); reload parent for the
        // updated running total.
        let parent = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        let slice2 = range_slice(Kind::Sell, maker_pk(), taker_pk(), 3, 1, 7);
        insert_range_order_row(&pool, &slice2).await;
        record_maker_slice_slash(
            &pool,
            &slice2,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            node_pct,
        )
        .await
        .unwrap();

        resolve_range_maker_bond_at_close(&pool, &mut StubSettle::new(), &root)
            .await
            .unwrap();

        let parent = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        let children = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap();
        // 2 slice slashes + 1 maker refund.
        assert_eq!(children.len(), 3, "two slices + maker refund");

        let total_child_sats: i64 = children.iter().map(|c| c.amount_sats).sum();
        assert_eq!(
            total_child_sats, parent.amount_sats,
            "Σ child amount_sats (slices + refund) must equal the parent bond exactly"
        );

        let node_retention: i64 = children
            .iter()
            .map(|c| c.node_share_sats.unwrap_or(0))
            .sum();
        let counterparty_total: i64 = children
            .iter()
            .map(|c| c.amount_sats - c.node_share_sats.unwrap_or(0))
            .sum();
        assert_eq!(
            node_retention + counterparty_total,
            parent.amount_sats,
            "no sat created or lost: node retention + counterparty payouts == bond"
        );
        // The refund row carries the unslashed remainder (bond minus the two
        // slice slashes), full value to the maker — this is where the rounding
        // remainder lands.
        let refund = children
            .iter()
            .find(|c| c.child_order_id.is_none())
            .expect("maker refund row");
        assert_eq!(refund.node_share_sats, Some(0));
        let slice_slash_total: i64 = children
            .iter()
            .filter(|c| c.child_order_id.is_some())
            .map(|c| c.amount_sats)
            .sum();
        assert_eq!(
            refund.amount_sats,
            parent.amount_sats - slice_slash_total,
            "refund = bond - Σ slice slashes (absorbs the rounding remainder)"
        );
    }

    // ── #768 — dispute-slash forfeiture notice (apply return value) ──────────

    #[tokio::test]
    async fn apply_slash_buyer_returns_confirmed_taker_row() {
        // A confirmed taker-bond slash is returned so the caller can send a
        // BondSlashed notice carrying the full bond amount.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let res = BondResolution {
            slash_seller: false,
            slash_buyer: true,
        };

        let slashed = apply_bond_resolution(
            &pool,
            &mut StubSettle::new(),
            &order,
            &res,
            BondSlashReason::LostDispute,
        )
        .await
        .unwrap();

        assert_eq!(slashed.len(), 1, "exactly the buyer's bond is returned");
        assert_eq!(slashed[0].id, bond.id);
        assert_eq!(
            slashed[0].amount_sats, bond.amount_sats,
            "full bond amount carried for the notice"
        );
        assert_eq!(
            read_bond_state(&pool, bond.id).await,
            BondState::PendingPayout.to_string()
        );
    }

    #[tokio::test]
    async fn apply_slash_both_returns_two_confirmed_rows() {
        // Both bonds slashed → both returned, so both parties are notified.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let maker_bond = insert_bond_with_role(
            &pool,
            order.id,
            maker_pk(),
            BondRole::Maker,
            BondState::Locked,
        )
        .await;
        let taker_bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let res = BondResolution {
            slash_seller: true,
            slash_buyer: true,
        };

        let mut slashed = apply_bond_resolution(
            &pool,
            &mut StubSettle::new(),
            &order,
            &res,
            BondSlashReason::LostDispute,
        )
        .await
        .unwrap();

        slashed.sort_by_key(|b| b.id);
        let mut expected = vec![maker_bond.id, taker_bond.id];
        expected.sort();
        assert_eq!(
            slashed.iter().map(|b| b.id).collect::<Vec<_>>(),
            expected,
            "both slashed bonds are returned"
        );
    }

    #[tokio::test]
    async fn apply_null_payload_returns_no_rows() {
        // No slash directive → nothing to notify; the bond is released.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let res = BondResolution {
            slash_seller: false,
            slash_buyer: false,
        };

        let slashed = apply_bond_resolution(
            &pool,
            &mut StubSettle::new(),
            &order,
            &res,
            BondSlashReason::LostDispute,
        )
        .await
        .unwrap();

        assert!(slashed.is_empty(), "no slash → no notice");
        assert_eq!(
            read_bond_state(&pool, bond.id).await,
            BondState::Released.to_string()
        );
    }

    #[tokio::test]
    async fn apply_settle_failure_records_the_slash_for_retry() {
        // The order leaves `Dispute` right after this call and the solver's
        // directive is stored nowhere else: the slash a failed settle left
        // undone must be recorded on the bond itself, or it is lost.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();
        ln.fail_next_with("code=Unavailable: connection refused");
        let res = BondResolution {
            slash_seller: false,
            slash_buyer: true,
        };

        let slashed =
            apply_bond_resolution(&pool, &mut ln, &order, &res, BondSlashReason::LostDispute)
                .await
                .unwrap();

        assert!(slashed.is_empty(), "unconfirmed slash yields no notice");
        let row: (String, Option<String>, Option<String>, Option<i64>) = sqlx::query_as(
            "SELECT state, slashed_reason, payout_recipient, slashed_at FROM bonds WHERE id = ?",
        )
        .bind(bond.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, "pending-settle", "the slash must stay owed");
        assert_eq!(row.1, Some(BondSlashReason::LostDispute.to_string()));
        assert_eq!(row.2.as_deref(), Some(maker_pk()));
        assert_eq!(row.3, None, "the bond is not slashed until it settles");
    }

    #[tokio::test]
    async fn apply_idempotent_retry_returns_no_row() {
        // Non-range admin retry: the first apply slashes and reports the
        // bond; a second apply finds it already PendingPayout (no longer
        // active), so nothing is returned and the winner is never
        // re-notified.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let res = BondResolution {
            slash_seller: false,
            slash_buyer: true,
        };

        let first = apply_bond_resolution(
            &pool,
            &mut StubSettle::new(),
            &order,
            &res,
            BondSlashReason::LostDispute,
        )
        .await
        .unwrap();
        assert_eq!(first.len(), 1);

        let second = apply_bond_resolution(
            &pool,
            &mut StubSettle::new(),
            &order,
            &res,
            BondSlashReason::LostDispute,
        )
        .await
        .unwrap();
        assert!(
            second.is_empty(),
            "retry on a PendingPayout bond yields no notice"
        );
    }

    #[tokio::test]
    async fn apply_range_maker_slash_returns_child_with_slice_amount() {
        // Phase 6 × #768: a dispute slash of a range maker bond returns the
        // child slice row (slice fiat 40 / max 100 × 1000 = 400), not the
        // full parent bond, and leaves the parent HTLC Locked.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        let res = BondResolution {
            slash_seller: true,
            slash_buyer: false,
        };
        let mut ln = StubSettle::new();

        let slashed =
            apply_bond_resolution(&pool, &mut ln, &root, &res, BondSlashReason::LostDispute)
                .await
                .unwrap();

        assert_eq!(slashed.len(), 1);
        assert_eq!(slashed[0].parent_bond_id, Some(parent.id));
        assert_eq!(slashed[0].child_order_id, Some(root.id));
        assert_eq!(slashed[0].amount_sats, 400, "slice share, not full bond");
        assert_eq!(
            slashed[0].pubkey,
            maker_pk(),
            "the maker is the slashed party"
        );
        assert!(
            ln.calls().is_empty(),
            "parent HTLC is settled only at range close, never inline"
        );
        assert_eq!(
            read_bond_state(&pool, parent.id).await,
            BondState::Locked.to_string()
        );
    }

    #[tokio::test]
    async fn apply_range_maker_slash_idempotent_retry_returns_no_row() {
        // A re-applied dispute resolution (admin retry) must not re-notify:
        // the slice child already exists, so record_maker_slice_slash inserts
        // nothing and no row is returned.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        let res = BondResolution {
            slash_seller: true,
            slash_buyer: false,
        };
        let mut ln = StubSettle::new();

        let first =
            apply_bond_resolution(&pool, &mut ln, &root, &res, BondSlashReason::LostDispute)
                .await
                .unwrap();
        assert_eq!(first.len(), 1, "first apply records and reports the slice");

        let second =
            apply_bond_resolution(&pool, &mut ln, &root, &res, BondSlashReason::LostDispute)
                .await
                .unwrap();
        assert!(second.is_empty(), "retry must not re-notify the maker");
    }

    // ── Coverage: pure-helper / classifier branches ─────────────────────────

    #[tokio::test]
    async fn is_unique_violation_false_for_non_unique_db_error() {
        // The message-based fallback branch only runs when `code()` is not
        // "2067" — a genuine unique-constraint violation on SQLite always
        // carries that code, so the fallback is only reachable from some
        // *other* kind of database error. Drive it with a plain SQL error
        // (unknown column) and confirm it classifies as "not a unique
        // violation" rather than panicking or misclassifying.
        let pool = setup_pool().await;
        let err = sqlx::query("SELECT this_column_does_not_exist FROM bonds")
            .execute(&pool)
            .await
            .expect_err("querying a missing column must fail");
        assert!(
            !is_unique_violation(&err),
            "a non-constraint DB error must not be classified as a unique violation"
        );
    }

    #[tokio::test]
    async fn resolve_slash_target_ignores_range_root_bond_when_not_locked() {
        // The range-root fallback (used for a maker slash landing on a
        // descendant slice) must only resolve a maker bond that is still
        // `Locked`. A root maker bond that already moved on (e.g. a prior
        // close released it) must not be picked up as a slash target.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        insert_bond_with_role(
            &pool,
            root.id,
            maker_pk(),
            BondRole::Maker,
            BondState::Released,
        )
        .await;

        let mut slice = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 70);
        slice.range_parent_id = Some(root.id);
        insert_range_order_row(&pool, &slice).await;

        let bonds = find_active_bonds_for_order(&pool, slice.id).await.unwrap();
        let target = resolve_slash_target(&pool, &slice, &bonds, Side::Seller, true)
            .await
            .unwrap();
        assert!(
            target.is_none(),
            "a non-Locked root maker bond must not resolve as a slash target"
        );
    }

    #[tokio::test]
    async fn timeout_dispatch_on_non_waiting_status_releases_defensively() {
        // The scheduler only calls the timeout dispatch for waiting-state
        // orders, but the dispatch itself must never assume that — any
        // other status (here: `Dispute`, `fixture_order`'s default) falls
        // back to releasing every active bond, never slashing.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, true, BondApplyTo::Both);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert!(result.is_none(), "a non-waiting status must never slash");
        assert!(ln.calls().is_empty());
        assert_eq!(
            read_bond_state(&pool, bond.id).await,
            BondState::Released.to_string()
        );
    }

    #[tokio::test]
    async fn timeout_exempt_taker_without_bond_keeps_maker_bond_on_republish() {
        // #1201: a taker exempt from the bond has no bond row. The slash
        // gate is armed (apply_to=both) and the abandoning taker's timeout
        // republishes the order, so nothing is slashed, no HTLC is settled
        // and the maker bond must stay `Locked`.
        let pool = setup_pool().await;
        let order = waiting_order(
            Kind::Sell,
            maker_pk(),
            taker_pk(),
            Status::WaitingBuyerInvoice,
        );
        insert_order_row(&pool, &order).await;
        let maker_bond = insert_bond_with_role(
            &pool,
            order.id,
            maker_pk(),
            BondRole::Maker,
            BondState::Locked,
        )
        .await;
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, true, BondApplyTo::Both);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert!(
            result.is_none(),
            "a taker with no bond row has nothing to slash"
        );
        assert!(ln.calls().is_empty(), "no HTLC is settled");
        assert_eq!(
            read_bond_state(&pool, maker_bond.id).await,
            BondState::Locked.to_string(),
            "maker bond must stay Locked when the order is republished"
        );
    }

    #[tokio::test]
    async fn timeout_slash_armed_but_no_bond_posted_releases_without_slash() {
        // The gate is armed (enabled, slash_on_waiting_timeout, apply_to
        // covers the responsible taker), but the taker never posted a bond
        // at all (e.g. the feature was enabled after the bond stage ran).
        // No Locked row resolves, so the dispatch must release defensively
        // and report no slash, instead of erroring.
        let pool = setup_pool().await;
        let order = waiting_order(
            Kind::Sell,
            maker_pk(),
            taker_pk(),
            Status::WaitingBuyerInvoice,
        );
        insert_order_row(&pool, &order).await;
        let mut ln = StubSettle::new();

        let cfg = timeout_cfg(true, true, BondApplyTo::Take);
        let result = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert!(
            result.is_none(),
            "an armed gate with no bond to slash must not report a slash"
        );
        assert!(ln.calls().is_empty());
    }

    // ── Coverage: `notify_bond_slashed` error branches ──────────────────────

    #[tokio::test]
    async fn notify_bond_slashed_skips_when_pubkey_unparseable() {
        use crate::config::MESSAGE_QUEUES;
        let order = waiting_order(
            Kind::Sell,
            maker_pk(),
            taker_pk(),
            Status::WaitingBuyerInvoice,
        );
        let mut bond =
            Bond::new_requested(order.id, taker_pk().to_string(), BondRole::Taker, 10_000);
        bond.pubkey = "not-a-valid-pubkey".to_string();

        notify_bond_slashed(&order, &bond).await;

        let has_notice = MESSAGE_QUEUES
            .queue_order_msg
            .read()
            .await
            .iter()
            .any(|(m, _)| {
                let k = m.get_inner_message_kind();
                k.id == Some(order.id) && k.action == Action::BondSlashed
            });
        assert!(
            !has_notice,
            "an unparseable bonded pubkey must skip the BondSlashed notice"
        );
    }

    #[tokio::test]
    async fn notify_bond_slashed_skips_when_order_kind_unparseable() {
        use crate::config::MESSAGE_QUEUES;
        let mut order = waiting_order(
            Kind::Sell,
            maker_pk(),
            taker_pk(),
            Status::WaitingBuyerInvoice,
        );
        order.kind = "not-a-real-kind".to_string();
        let bond = Bond::new_requested(order.id, taker_pk().to_string(), BondRole::Taker, 10_000);

        notify_bond_slashed(&order, &bond).await;

        let has_notice = MESSAGE_QUEUES
            .queue_order_msg
            .read()
            .await
            .iter()
            .any(|(m, _)| {
                let k = m.get_inner_message_kind();
                k.id == Some(order.id) && k.action == Action::BondSlashed
            });
        assert!(
            !has_notice,
            "an unparseable order kind must skip the BondSlashed notice"
        );
    }

    // ── Coverage: `slash_one` edge branches ─────────────────────────────────

    #[tokio::test]
    async fn slash_one_with_no_preimage_leaves_bond_locked_for_review() {
        // A `Locked` bond with no preimage is a corrupt/incomplete row
        // (should never happen in production, but must be handled): the
        // HTLC can never be settled, so the bond must stay Locked for an
        // operator to investigate, and `settle_hold_invoice` must never be
        // called with a bogus preimage.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let mut bond =
            Bond::new_requested(order.id, taker_pk().to_string(), BondRole::Taker, 10_000);
        bond.state = BondState::Locked.to_string();
        // preimage stays None (the `new_requested` default).
        bond.clone().create(&pool).await.unwrap();
        let mut ln = StubSettle::new();

        slash_one(
            &pool,
            &mut ln,
            &bond,
            BondSlashReason::LostDispute,
            0.0,
            None,
        )
        .await
        .unwrap();

        assert!(
            ln.calls().is_empty(),
            "no preimage means settle_hold_invoice must never be invoked"
        );
        assert_eq!(
            read_bond_state(&pool, bond.id).await,
            BondState::Locked.to_string()
        );
    }

    /// MOSTRO-006: a waiting-state timeout slashes the taker and then
    /// clears the taker's pubkeys from the order (`edit_pubkeys_order`),
    /// after which the order alone names no counterparty and the share
    /// forfeited whole to the node. The recipient fixed at slash time
    /// keeps naming the maker.
    #[tokio::test]
    async fn slash_one_fixes_the_payout_recipient_before_the_timeout_clears_the_taker() {
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();
        let recipient = payout_recipient_of(&order, &bond, BondSlashReason::Timeout);
        assert_eq!(recipient.as_deref(), Some(maker_pk()));

        slash_one(
            &pool,
            &mut ln,
            &bond,
            BondSlashReason::Timeout,
            0.5,
            recipient,
        )
        .await
        .unwrap();
        crate::db::edit_pubkeys_order(&pool, &order).await.unwrap();

        let cleared = Order::by_id(&pool, order.id)
            .await
            .unwrap()
            .expect("order row");
        assert!(
            cleared.buyer_pubkey.is_none(),
            "the timeout cleared the taker"
        );
        let slashed: Bond = sqlx::query_as("SELECT * FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(slashed.payout_recipient.as_deref(), Some(maker_pk()));
        let winner = super::super::payout::resolve_payout_recipient(
            &cleared,
            &slashed,
            BondSlashReason::Timeout,
        )
        .unwrap()
        .expect("the maker is still the recipient");
        assert_eq!(winner.to_string(), maker_pk());
    }

    #[tokio::test]
    async fn slash_one_cas_noop_when_bond_already_transitioned_concurrently() {
        // Simulate a concurrent transition: the row moved to PendingPayout
        // (e.g. a duplicate admin call already slashed it) between the
        // active-bonds fetch and this call's CAS. The CAS must match zero
        // rows and log a no-op instead of clobbering the row.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        sqlx::query("UPDATE bonds SET state = ? WHERE id = ?")
            .bind(BondState::PendingPayout.to_string())
            .bind(bond.id)
            .execute(&pool)
            .await
            .unwrap();
        let mut ln = StubSettle::new();

        slash_one(
            &pool,
            &mut ln,
            &bond,
            BondSlashReason::LostDispute,
            0.0,
            None,
        )
        .await
        .unwrap();

        assert!(
            ln.calls().is_empty(),
            "a bond that is no longer Locked is not settled by this call"
        );
        let row: (String, Option<String>) =
            sqlx::query_as("SELECT state, slashed_reason FROM bonds WHERE id = ?")
                .bind(bond.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, BondState::PendingPayout.to_string());
        assert!(
            row.1.is_none(),
            "a CAS no-op must not stamp slashed_reason for this call"
        );
    }

    #[tokio::test]
    async fn slash_one_cas_db_error_is_propagated() {
        // A DB-level failure while recording the slash must surface as
        // `Err`: the row is still `Locked` and says nothing of the slash,
        // so the timeout scheduler has to keep the order eligible and retry
        // instead of treating the slash as handled. Nothing is settled.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        sqlx::query("DROP TABLE bonds")
            .execute(&pool)
            .await
            .unwrap();
        let mut ln = StubSettle::new();

        let result = slash_one(
            &pool,
            &mut ln,
            &bond,
            BondSlashReason::LostDispute,
            0.0,
            None,
        )
        .await;

        assert!(result.is_err(), "a failed CAS must not report success");
        assert!(
            ln.calls().is_empty(),
            "no settle for a slash that could not be recorded"
        );
    }

    // ── Coverage: `record_maker_slice_slash` edge branches ──────────────────

    #[tokio::test]
    async fn record_maker_slice_slash_buy_order_uses_buyer_pubkey() {
        // Every other `record_maker_slice_slash` test uses a sell-order
        // range (maker = seller). A buy-order range's maker is the buyer,
        // so the child row's pubkey must come from `buyer_pubkey`.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Buy, taker_pk(), maker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;

        let inserted = record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.0,
        )
        .await
        .unwrap();

        assert!(inserted);
        let children = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap();
        assert_eq!(
            children[0].pubkey,
            maker_pk(),
            "a buy-order slice's maker-side pubkey is the buyer's"
        );
    }

    /// MOSTRO-006 on the Phase 7 path: a waiting-state timeout slashes the
    /// range maker's slice share and then clears the taker's pubkeys from
    /// the slice order. The child row keeps naming the taker as winner.
    #[tokio::test]
    async fn record_maker_slice_slash_fixes_the_payout_recipient_before_the_timeout_clears_the_taker(
    ) {
        let pool = setup_pool().await;
        let slice = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &slice).await;
        let parent = insert_parent_maker_bond(&pool, slice.id, maker_pk(), 1000).await;

        let inserted = record_maker_slice_slash(
            &pool,
            &slice,
            &slice,
            &parent,
            BondSlashReason::Timeout,
            0.5,
        )
        .await
        .unwrap();
        assert!(inserted);
        crate::db::edit_pubkeys_order(&pool, &slice).await.unwrap();

        let cleared = Order::by_id(&pool, slice.id)
            .await
            .unwrap()
            .expect("slice row");
        assert!(
            cleared.buyer_pubkey.is_none(),
            "the timeout cleared the taker"
        );
        let children = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap();
        let child = &children[0];
        assert_eq!(child.payout_recipient.as_deref(), Some(taker_pk()));
        let winner = super::super::payout::resolve_payout_recipient(
            &cleared,
            child,
            BondSlashReason::Timeout,
        )
        .unwrap()
        .expect("the taker is still the recipient");
        assert_eq!(winner.to_string(), taker_pk());
    }

    /// The repair migration fills `payout_recipient` only where the order
    /// still names exactly one side and that side is not the slashed bond's.
    #[tokio::test]
    async fn payout_recipient_repair_migration_fills_only_unambiguous_rows() {
        let pool = setup_pool().await;
        // Taker slashed on timeout, taker cleared: the maker is the winner.
        let mut repairable = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        repairable.buyer_pubkey = None;
        insert_order_row(&pool, &repairable).await;
        let taker_bond = insert_bond(&pool, repairable.id, taker_pk(), BondState::Locked).await;
        // Maker slashed, taker (the winner) cleared: ambiguous, left manual.
        let mut ambiguous = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        ambiguous.buyer_pubkey = None;
        insert_order_row(&pool, &ambiguous).await;
        let maker_bond = insert_bond(&pool, ambiguous.id, maker_pk(), BondState::Locked).await;
        // Both sides still named: the order-derived resolver already works.
        let intact = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &intact).await;
        let intact_bond = insert_bond(&pool, intact.id, taker_pk(), BondState::Locked).await;
        for id in [taker_bond.id, maker_bond.id, intact_bond.id] {
            sqlx::query("UPDATE bonds SET state = ?, slashed_reason = ? WHERE id = ?")
                .bind(BondState::PendingPayout.to_string())
                .bind(BondSlashReason::Timeout.to_string())
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }

        sqlx::query(include_str!(
            "../../../migrations/20260914120000_bond_payout_recipient_repair.sql"
        ))
        .execute(&pool)
        .await
        .expect("bond_payout_recipient_repair migration");

        let recipient_of = |id: Uuid| {
            let pool = pool.clone();
            async move {
                find_bond_by_id(&pool, id)
                    .await
                    .unwrap()
                    .unwrap()
                    .payout_recipient
            }
        };
        assert_eq!(
            recipient_of(taker_bond.id).await.as_deref(),
            Some(maker_pk())
        );
        assert_eq!(recipient_of(maker_bond.id).await, None, "ambiguous");
        assert_eq!(recipient_of(intact_bond.id).await, None, "not stranded");
    }

    #[tokio::test]
    async fn record_maker_slice_slash_skips_when_slice_missing_maker_pubkey() {
        // A slice row with no maker-side pubkey (corrupt/incomplete row)
        // must be skipped rather than inserting a child with a missing
        // recipient.
        let pool = setup_pool().await;
        let mut root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        root.seller_pubkey = None;
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;

        let inserted = record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap();

        assert!(!inserted);
        assert!(find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn record_maker_slice_slash_skips_when_root_missing_max_amount() {
        // A range root with no positive `max_amount` (corrupt/non-range
        // root passed by mistake) must be skipped, never divide-by-zero or
        // insert a bogus share.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;

        for bad_max in [None, Some(0)] {
            let mut bad_root = root.clone();
            bad_root.max_amount = bad_max;
            let inserted = record_maker_slice_slash(
                &pool,
                &root,
                &bad_root,
                &parent,
                BondSlashReason::LostDispute,
                0.5,
            )
            .await
            .unwrap();
            assert!(!inserted, "max_amount={bad_max:?} must be rejected");
        }
        assert!(find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn record_maker_slice_slash_skips_when_bond_already_fully_slashed() {
        // Once the parent's cumulative slashed share already equals the
        // bond amount, any further slice slash computes a non-positive
        // remaining share and must be dropped instead of over-allocating.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        sqlx::query("UPDATE bonds SET slashed_share_sats = ? WHERE id = ?")
            .bind(1000_i64)
            .bind(parent.id)
            .execute(&pool)
            .await
            .unwrap();
        let parent = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();

        let inserted = record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap();

        assert!(
            !inserted,
            "no remaining bond to slash means the slice is dropped"
        );
        assert!(find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn record_maker_slice_slash_propagates_non_unique_db_error() {
        // A genuine DB error on the child INSERT (not a unique-constraint
        // violation) must propagate as an `Err`, not be swallowed like the
        // idempotent-duplicate case.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        sqlx::query("DROP TABLE bonds")
            .execute(&pool)
            .await
            .unwrap();

        let err = record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap_err();
        assert!(!err.to_string().is_empty());
    }

    // ── Coverage: `resolve_range_maker_bond_at_close` edge branches ─────────

    #[tokio::test]
    async fn range_close_noop_when_no_maker_bond_exists() {
        // No maker bond posted at all for this order → immediate no-op,
        // never touching LND.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let mut ln = StubSettle::new();

        resolve_range_maker_bond_at_close(&pool, &mut ln, &order)
            .await
            .unwrap();

        assert!(ln.calls().is_empty());
    }

    #[tokio::test]
    async fn range_close_releases_non_range_maker_bond() {
        // A non-range order's maker bond (`max_amount = None`) has no slice
        // children by construction — the close path must fall through to a
        // plain release, exactly like the Phase 5 non-range happy path.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let parent = insert_parent_maker_bond(&pool, order.id, maker_pk(), 1000).await;
        let mut ln = StubSettle::new();

        resolve_range_maker_bond_at_close(&pool, &mut ln, &order)
            .await
            .unwrap();

        assert!(
            ln.calls().is_empty(),
            "release (hash=None) must never touch settle_hold_invoice"
        );
        let p = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(p.state, BondState::Released.to_string());
    }

    #[tokio::test]
    async fn range_close_skips_settle_when_parent_preimage_missing() {
        // A parent bond with a slashed slice but a missing preimage
        // (corrupt/incomplete row) must be left Locked for operator review
        // rather than attempting to settle.
        let pool = setup_pool().await;
        let root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE bonds SET preimage = NULL WHERE id = ?")
            .bind(parent.id)
            .execute(&pool)
            .await
            .unwrap();

        let mut ln = StubSettle::new();
        resolve_range_maker_bond_at_close(&pool, &mut ln, &root)
            .await
            .unwrap();

        assert!(
            ln.calls().is_empty(),
            "no preimage means settle must never be attempted"
        );
        let p = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(
            p.state,
            BondState::Locked.to_string(),
            "left Locked for operator review"
        );
    }

    /// `SettleLightning` mock whose `settle_hold_invoice` has a side effect:
    /// it flips the target bond straight to `Slashed` via a direct DB write,
    /// simulating a *concurrent* close winning the `Locked -> Slashed` CAS
    /// race between this call's settle and its own CAS attempt. Used to
    /// deterministically drive `resolve_range_maker_bond_at_close`'s
    /// lost-the-race branch without real concurrency.
    struct RaceWinningSettle {
        pool: Pool<Sqlite>,
        bond_id: Uuid,
    }

    impl SettleLightning for RaceWinningSettle {
        fn settle_hold_invoice<'a>(
            &'a mut self,
            _preimage: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<(), MostroError>> + Send + 'a>> {
            Box::pin(async move {
                sqlx::query("UPDATE bonds SET state = ? WHERE id = ?")
                    .bind(BondState::Slashed.to_string())
                    .bind(self.bond_id)
                    .execute(&self.pool)
                    .await
                    .unwrap();
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn range_close_loses_cas_race_and_skips_refund_row() {
        let pool = setup_pool().await;
        let mut root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        root.status = Status::CooperativelyCanceled.to_string();
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap();

        let mut racer = RaceWinningSettle {
            pool: pool.clone(),
            bond_id: parent.id,
        };
        resolve_range_maker_bond_at_close(&pool, &mut racer, &root)
            .await
            .unwrap();

        // The CAS lost the race (the mock already moved the parent to
        // Slashed as a side effect of "settling") — no refund row may be
        // written, and the parent stays whatever the winner left it as.
        let p = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(p.state, BondState::Slashed.to_string());
        let children = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap();
        assert!(
            children.iter().all(|c| c.child_order_id.is_some()),
            "a lost CAS race must skip the maker-refund row insert"
        );
    }

    #[tokio::test]
    async fn range_close_full_slash_creates_no_refund_row() {
        // When the slashed total exactly equals the bond amount there is
        // nothing left to refund — the maker-refund row insert must be
        // skipped entirely (not inserted with amount 0).
        let pool = setup_pool().await;
        let mut root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 100, 10, 100);
        root.status = Status::CooperativelyCanceled.to_string();
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.0,
        )
        .await
        .unwrap();

        let mut ln = StubSettle::new();
        resolve_range_maker_bond_at_close(&pool, &mut ln, &root)
            .await
            .unwrap();

        let p = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(p.state, BondState::Slashed.to_string());
        let children = find_child_slashes_for_parent(&pool, parent.id)
            .await
            .unwrap();
        assert_eq!(
            children.len(),
            1,
            "only the slice child; no maker-refund row when fully slashed"
        );
        assert!(children[0].child_order_id.is_some());
    }

    // ── Coverage: `resolve_range_maker_bond_at_close_or_warn` ───────────────

    #[tokio::test]
    async fn resolve_at_close_or_warn_noop_when_no_locked_maker_bond() {
        // The cheap pre-check must return without ever attempting to open
        // LND when there is no Locked maker bond to resolve — this must
        // hold even though `MOSTRO_CONFIG` is never initialized in this
        // test binary (an LND attempt would panic on `Settings::get_ln`).
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;

        resolve_range_maker_bond_at_close_or_warn(&pool, &order, "unit_test").await;
    }

    #[tokio::test]
    async fn resolve_at_close_or_warn_logs_when_maker_bond_lookup_errors() {
        // A DB failure on the maker-bond lookup itself must be logged and
        // must return before ever reaching the LND connect step.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        sqlx::query("DROP TABLE bonds")
            .execute(&pool)
            .await
            .unwrap();

        resolve_range_maker_bond_at_close_or_warn(&pool, &order, "unit_test").await;
    }

    // ── Coverage: reconciliation sweep DB-error branches ────────────────────

    #[tokio::test]
    async fn collect_stranded_logs_and_skips_when_order_lookup_errors() {
        // A DB error on the range-root order lookup (not just a missing
        // row) must be logged and skipped, never propagated — one corrupt
        // root must not starve the whole sweep tick.
        let pool = setup_pool().await;
        let mut root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        root.status = Status::CooperativelyCanceled.to_string();
        insert_range_order_row(&pool, &root).await;
        insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;

        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DROP TABLE orders")
            .execute(&pool)
            .await
            .unwrap();

        let stranded = collect_stranded_range_maker_roots(&pool).await.unwrap();
        assert!(
            stranded.is_empty(),
            "an Order::by_id failure must be logged and skipped, not propagated"
        );
    }

    #[tokio::test]
    async fn reconcile_with_returns_zero_when_scan_query_fails() {
        // A DB failure on the very scan for stranded bonds (not a per-root
        // failure) must be logged and yield zero resolved, never panic or
        // propagate.
        let pool = setup_pool().await;
        sqlx::query("DROP TABLE bonds")
            .execute(&pool)
            .await
            .unwrap();
        let stub = StubSettle::new();

        let resolved = reconcile_stranded_range_maker_bonds_with(&pool, &mut stub.clone()).await;

        assert_eq!(resolved, 0);
    }

    #[tokio::test]
    async fn reconcile_with_logs_and_continues_when_a_root_close_errors() {
        // A per-root close failure must be logged and the sweep must move
        // on (report it as not-resolved) rather than propagate — the next
        // tick (or the CLTV safety net) retries.
        let pool = setup_pool().await;
        let mut root = range_slice(Kind::Sell, maker_pk(), taker_pk(), 40, 10, 100);
        root.status = Status::CooperativelyCanceled.to_string();
        insert_range_order_row(&pool, &root).await;
        let parent = insert_parent_maker_bond(&pool, root.id, maker_pk(), 1000).await;
        record_maker_slice_slash(
            &pool,
            &root,
            &root,
            &parent,
            BondSlashReason::LostDispute,
            0.5,
        )
        .await
        .unwrap();

        // Force the close's refund-row insert to fail once it reaches the
        // transaction (mirrors `range_close_crash_after_settle_is_resumed`).
        sqlx::query(
            "CREATE TRIGGER bond_refund_fail_sweep BEFORE INSERT ON bonds \
             WHEN NEW.parent_bond_id IS NOT NULL AND NEW.child_order_id IS NULL \
             BEGIN SELECT RAISE(ABORT, 'injected refund insert failure'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let stub = StubSettle::new();
        let resolved = reconcile_stranded_range_maker_bonds_with(&pool, &mut stub.clone()).await;

        assert_eq!(
            resolved, 0,
            "the erroring root must be logged and skipped, not counted as resolved"
        );
        let p = find_bond_by_id(&pool, parent.id).await.unwrap().unwrap();
        assert_eq!(
            p.state,
            BondState::Locked.to_string(),
            "a failed close leaves the parent Locked for a future retry"
        );
    }

    #[tokio::test]
    async fn reconcile_stranded_range_maker_bonds_returns_early_when_nothing_stranded() {
        // The public entry point's cheap pre-check must return before ever
        // attempting to open LND when there is nothing stranded — this
        // must hold even though `MOSTRO_CONFIG` is never initialized in
        // this test binary.
        let pool = setup_pool().await;
        reconcile_stranded_range_maker_bonds(&pool).await;
    }

    #[tokio::test]
    async fn reconcile_stranded_range_maker_bonds_returns_early_when_scan_fails() {
        // A scan failure must short-circuit before the LND connect step
        // too, for the same MOSTRO_CONFIG-safety reason.
        let pool = setup_pool().await;
        sqlx::query("DROP TABLE bonds")
            .execute(&pool)
            .await
            .unwrap();

        reconcile_stranded_range_maker_bonds(&pool).await;
    }

    // ── Settle retry of recorded slashes ────────────────────────────────────

    fn bond_hash() -> String {
        "ab".repeat(32)
    }

    /// A bond whose slash was recorded but not settled: `PendingSettle`
    /// with the slash reason, the payout recipient and the node share, and
    /// a hold invoice hash for LND to be asked about.
    async fn insert_pending_settle_bond(pool: &Pool<Sqlite>, order_id: Uuid) -> Bond {
        let bond = insert_bond(pool, order_id, taker_pk(), BondState::Locked).await;
        sqlx::query(
            "UPDATE bonds SET state = ?, hash = ?, slashed_reason = ?, payout_recipient = ?, \
             node_share_sats = 0 WHERE id = ?",
        )
        .bind(BondState::PendingSettle.to_string())
        .bind(bond_hash())
        .bind(BondSlashReason::LostDispute.to_string())
        .bind(maker_pk())
        .bind(bond.id)
        .execute(pool)
        .await
        .unwrap();
        bond
    }

    /// `(state, slashed_reason, payout_recipient, slashed_at, released_at)`.
    type SlashColumns = (
        String,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
    );

    async fn read_slash_columns(pool: &Pool<Sqlite>, id: Uuid) -> SlashColumns {
        sqlx::query_as(
            "SELECT state, slashed_reason, payout_recipient, slashed_at, released_at \
             FROM bonds WHERE id = ?",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn settle_retry_settles_an_accepted_htlc() {
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_pending_settle_bond(&pool, order.id).await;
        let mut ln = StubSettle::new();

        let slashed = retry_pending_settles_with(&pool, &mut ln).await;

        assert_eq!(slashed.len(), 1, "the slashed bond is reported once");
        assert_eq!(slashed[0].id, bond.id);
        assert_eq!(ln.lookups(), vec![bond_hash()]);
        assert_eq!(ln.calls(), vec![stub_preimage()]);
        let row = read_slash_columns(&pool, bond.id).await;
        assert_eq!(row.0, BondState::PendingPayout.to_string());
        assert_eq!(row.1, Some(BondSlashReason::LostDispute.to_string()));
        assert_eq!(row.2.as_deref(), Some(maker_pk()));
        assert!(row.3.is_some(), "slashed_at anchors the claim window");

        // A second tick finds nothing left to do.
        assert!(retry_pending_settles_with(&pool, &mut ln).await.is_empty());
        assert_eq!(ln.calls().len(), 1);
    }

    #[tokio::test]
    async fn settle_retry_lands_the_slash_a_failed_settle_left_owed() {
        // The whole path: the dispute resolution cannot settle the bond and
        // reports no slash, the order moves on, and the retry job settles
        // the HTLC later and is the one that reports it — exactly once.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();
        ln.fail_next_with("code=Unavailable: connection refused");
        let res = BondResolution {
            slash_seller: false,
            slash_buyer: true,
        };

        let reported =
            apply_bond_resolution(&pool, &mut ln, &order, &res, BondSlashReason::LostDispute)
                .await
                .unwrap();
        assert!(reported.is_empty());

        let slashed = retry_pending_settles_with(&pool, &mut ln).await;

        assert_eq!(slashed.len(), 1);
        assert_eq!(slashed[0].id, bond.id);
        let row = read_slash_columns(&pool, bond.id).await;
        assert_eq!(row.0, BondState::PendingPayout.to_string());
        assert_eq!(row.1, Some(BondSlashReason::LostDispute.to_string()));
        assert_eq!(row.2.as_deref(), Some(maker_pk()));
        assert!(row.3.is_some());
        assert!(retry_pending_settles_with(&pool, &mut ln).await.is_empty());
    }

    #[tokio::test]
    async fn settle_retry_finishes_an_already_settled_htlc_without_settling_again() {
        // The settle landed but the row was never moved on (a crash, or a
        // DB error right after it): only the row is left to finish.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_pending_settle_bond(&pool, order.id).await;
        let mut ln = StubSettle::new();
        ln.invoice_state_is(Ok(Some(InvoiceState::Settled)));

        let slashed = retry_pending_settles_with(&pool, &mut ln).await;

        assert_eq!(slashed.len(), 1);
        assert!(ln.calls().is_empty(), "a settled HTLC is not settled again");
        assert_eq!(
            read_bond_state(&pool, bond.id).await,
            BondState::PendingPayout.to_string()
        );
    }

    #[tokio::test]
    async fn settle_retry_releases_the_bond_when_lnd_canceled_the_invoice() {
        // LND cancels an accepted hold invoice by itself before its CLTV
        // expiry. The sats are back with the bonded party: nothing is owed
        // to the counterparty and the retries end.
        for gone in [Some(InvoiceState::Canceled), Some(InvoiceState::Open), None] {
            let pool = setup_pool().await;
            let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
            insert_order_row(&pool, &order).await;
            let bond = insert_pending_settle_bond(&pool, order.id).await;
            let mut ln = StubSettle::new();
            ln.invoice_state_is(Ok(gone));

            let slashed = retry_pending_settles_with(&pool, &mut ln).await;

            assert!(slashed.is_empty(), "{gone:?}: no slash, no notice");
            assert!(ln.calls().is_empty(), "{gone:?}: nothing to settle");
            let row = read_slash_columns(&pool, bond.id).await;
            assert_eq!(row.0, BondState::Released.to_string(), "{gone:?}");
            assert_eq!(row.1, None, "{gone:?}: slash reason cleared");
            assert_eq!(row.2, None, "{gone:?}: payout recipient cleared");
            assert_eq!(row.3, None, "{gone:?}: never slashed");
            assert!(row.4.is_some(), "{gone:?}: released_at stamped");
        }
    }

    #[tokio::test]
    async fn settle_retry_waits_when_lnd_cannot_be_asked() {
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_pending_settle_bond(&pool, order.id).await;
        let mut ln = StubSettle::new();
        ln.invoice_state_is(Err("code=Unavailable: connection refused"));

        let slashed = retry_pending_settles_with(&pool, &mut ln).await;

        assert!(slashed.is_empty());
        assert!(ln.calls().is_empty(), "no settle without knowing the state");
        let row = read_slash_columns(&pool, bond.id).await;
        assert_eq!(row.0, BondState::PendingSettle.to_string());
        assert_eq!(row.1, Some(BondSlashReason::LostDispute.to_string()));
    }

    #[tokio::test]
    async fn settle_retry_keeps_trying_after_a_failed_settle() {
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_pending_settle_bond(&pool, order.id).await;
        let mut ln = StubSettle::new();
        ln.fail_next_with("code=Unavailable: connection refused");

        assert!(retry_pending_settles_with(&pool, &mut ln).await.is_empty());
        assert_eq!(
            read_bond_state(&pool, bond.id).await,
            BondState::PendingSettle.to_string(),
            "a failed settle leaves the slash owed"
        );

        // The next tick settles it.
        let slashed = retry_pending_settles_with(&pool, &mut ln).await;
        assert_eq!(slashed.len(), 1);
        assert_eq!(ln.calls().len(), 2);
        assert_eq!(
            read_bond_state(&pool, bond.id).await,
            BondState::PendingPayout.to_string()
        );
    }

    #[tokio::test]
    async fn settle_retry_leaves_the_other_bonds_of_the_order_alone() {
        // A republished order: the taker who walked away has a slash still
        // to settle, and the next taker's bond is locked on the same order.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let owed = insert_pending_settle_bond(&pool, order.id).await;
        let next_taker = "3333333333333333333333333333333333333333333333333333333333333333";
        let locked = insert_bond(&pool, order.id, next_taker, BondState::Locked).await;
        let released = insert_bond(&pool, order.id, taker_pk(), BondState::Released).await;
        let mut ln = StubSettle::new();

        let slashed = retry_pending_settles_with(&pool, &mut ln).await;

        assert_eq!(slashed.len(), 1);
        assert_eq!(slashed[0].id, owed.id);
        assert_eq!(ln.calls().len(), 1, "only the owed slash is settled");
        assert_eq!(
            read_bond_state(&pool, locked.id).await,
            BondState::Locked.to_string()
        );
        assert_eq!(
            read_bond_state(&pool, released.id).await,
            BondState::Released.to_string()
        );
        // The owed slash is no longer an active bond of the order, so it
        // does not stand in the way of the next taker.
        let active = find_active_bonds_for_order(&pool, order.id).await.unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, locked.id);
    }

    #[tokio::test]
    async fn settle_retry_moves_past_a_bond_whose_lookup_hangs() {
        // LND stops answering for one bond's invoice. That retry is cut
        // off, its bond stays owed for the next tick, and the sweep still
        // settles the bonds after it instead of waiting on the hung call.
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let hung = insert_pending_settle_bond(&pool, order.id).await;
        let other = insert_pending_settle_bond(&pool, order.id).await;
        let other_hash = "cd".repeat(32);
        sqlx::query("UPDATE bonds SET hash = ? WHERE id = ?")
            .bind(&other_hash)
            .bind(other.id)
            .execute(&pool)
            .await
            .unwrap();
        let mut ln = StubSettle::new();
        ln.hang_on_lookup_of(&bond_hash());

        let slashed = tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            retry_pending_settles_within(&pool, &mut ln, tokio::time::Duration::from_millis(100)),
        )
        .await
        .expect("a hung lookup must not hold the sweep");

        assert_eq!(slashed.len(), 1);
        assert_eq!(slashed[0].id, other.id);
        assert_eq!(
            read_bond_state(&pool, hung.id).await,
            BondState::PendingSettle.to_string(),
            "the cut-off bond stays owed for the next tick"
        );
        assert_eq!(
            read_bond_state(&pool, other.id).await,
            BondState::PendingPayout.to_string()
        );
        assert_eq!(
            ln.calls(),
            vec![stub_preimage()],
            "only the other bond is settled"
        );
    }

    #[tokio::test]
    async fn settle_retry_without_owed_slashes_never_asks_lnd() {
        let pool = setup_pool().await;
        let order = fixture_order(Kind::Sell, maker_pk(), taker_pk());
        insert_order_row(&pool, &order).await;
        let bond = insert_bond(&pool, order.id, taker_pk(), BondState::Locked).await;
        let mut ln = StubSettle::new();

        assert!(retry_pending_settles_with(&pool, &mut ln).await.is_empty());

        assert!(ln.lookups().is_empty());
        assert!(ln.calls().is_empty());
        assert_eq!(
            read_bond_state(&pool, bond.id).await,
            BondState::Locked.to_string()
        );
    }

    // ── A maker trade-pubkey rotation must not orphan the bond ──

    const ROTATED_MAKER_PK: &str =
        "3333333333333333333333333333333333333333333333333333333333333333";

    /// Sell order (maker = seller) resting in the book with the maker bond
    /// locked under `maker_pk()`. Returns the order with the maker side
    /// moved to [`ROTATED_MAKER_PK`] and the bond row.
    ///
    /// `through_cas` rotates with `cas_rotate_maker_trade_pubkey`; `false`
    /// writes only the order row, as the rotation did before the fix, to
    /// cover orders rotated on a node that has not been upgraded yet.
    async fn rotated_maker_order(pool: &Pool<Sqlite>, through_cas: bool) -> (Order, Bond) {
        let mut order = waiting_order(Kind::Sell, maker_pk(), taker_pk(), Status::Pending);
        insert_order_row(pool, &order).await;
        let bond = insert_bond_with_role(
            pool,
            order.id,
            maker_pk(),
            BondRole::Maker,
            BondState::Locked,
        )
        .await;
        if through_cas {
            assert!(crate::db::cas_rotate_maker_trade_pubkey(
                pool,
                order.id,
                Kind::Sell,
                ROTATED_MAKER_PK
            )
            .await
            .unwrap());
        } else {
            sqlx::query("UPDATE orders SET seller_pubkey = ?2, creator_pubkey = ?2 WHERE id = ?1")
                .bind(order.id)
                .bind(ROTATED_MAKER_PK)
                .execute(pool)
                .await
                .unwrap();
        }
        order.seller_pubkey = Some(ROTATED_MAKER_PK.to_string());
        (order, bond)
    }

    /// The maker (seller) lets `waiting-payment` expire after a rotation.
    async fn rotated_maker_timeout(through_cas: bool) {
        let pool = setup_pool().await;
        let (mut order, bond) = rotated_maker_order(&pool, through_cas).await;
        sqlx::query("UPDATE orders SET status = 'waiting-payment' WHERE id = ?")
            .bind(order.id)
            .execute(&pool)
            .await
            .unwrap();
        order.status = Status::WaitingPayment.to_string();
        let mut ln = StubSettle::new();
        let cfg = timeout_cfg(true, true, BondApplyTo::Both);

        let slashed = slash_or_release_on_timeout(&pool, &mut ln, &order, Some(&cfg))
            .await
            .unwrap();

        assert!(slashed.is_some(), "the rotated maker must still be slashed");
        assert_eq!(
            read_bond_state(&pool, bond.id).await,
            BondState::PendingPayout.to_string()
        );
        let (recipient,): (Option<String>,) =
            sqlx::query_as("SELECT payout_recipient FROM bonds WHERE id = ?")
                .bind(bond.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            recipient.as_deref(),
            Some(taker_pk()),
            "the maker slash pays the taker"
        );
    }

    #[tokio::test]
    async fn rotated_maker_is_still_slashed_on_timeout() {
        rotated_maker_timeout(true).await;
    }

    #[tokio::test]
    async fn maker_bond_with_stale_pubkey_is_still_slashed_on_timeout() {
        rotated_maker_timeout(false).await;
    }

    #[tokio::test]
    async fn rotation_moves_the_maker_bond_to_the_new_trade_key() {
        let pool = setup_pool().await;
        // A prospective taker is mid-bond: the rotation must leave that
        // bond alone.
        let order = waiting_order(Kind::Sell, maker_pk(), taker_pk(), Status::WaitingTakerBond);
        insert_order_row(&pool, &order).await;
        let maker_bond = insert_bond_with_role(
            &pool,
            order.id,
            maker_pk(),
            BondRole::Maker,
            BondState::Locked,
        )
        .await;
        let taker_bond = insert_bond_with_role(
            &pool,
            order.id,
            taker_pk(),
            BondRole::Taker,
            BondState::Requested,
        )
        .await;

        assert!(crate::db::cas_rotate_maker_trade_pubkey(
            &pool,
            order.id,
            Kind::Sell,
            ROTATED_MAKER_PK
        )
        .await
        .unwrap());

        let pubkey_of = |id: Uuid| {
            let pool = pool.clone();
            async move {
                let (pk,): (String,) = sqlx::query_as("SELECT pubkey FROM bonds WHERE id = ?")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                pk
            }
        };
        assert_eq!(pubkey_of(maker_bond.id).await, ROTATED_MAKER_PK);
        assert_eq!(pubkey_of(taker_bond.id).await, taker_pk());
    }

    /// The maker rotates onto the trade key a prospective taker already
    /// bonded with, so both bonds carry the same pubkey. Each side must
    /// still resolve to the bond of its own posting role.
    #[tokio::test]
    async fn slash_target_follows_the_role_when_both_bonds_share_a_key() {
        for (kind, maker_side, taker_side) in [
            (Kind::Sell, Side::Seller, Side::Buyer),
            (Kind::Buy, Side::Buyer, Side::Seller),
        ] {
            let pool = setup_pool().await;
            let order = waiting_order(kind, taker_pk(), taker_pk(), Status::WaitingTakerBond);
            insert_order_row(&pool, &order).await;
            // The maker bond is the older row, so it comes first in the list.
            let maker_bond = insert_bond_with_role(
                &pool,
                order.id,
                maker_pk(),
                BondRole::Maker,
                BondState::Locked,
            )
            .await;
            let taker_bond = insert_bond_with_role(
                &pool,
                order.id,
                taker_pk(),
                BondRole::Taker,
                BondState::Locked,
            )
            .await;
            sqlx::query("UPDATE bonds SET created_at = created_at - 60 WHERE id = ?")
                .bind(maker_bond.id)
                .execute(&pool)
                .await
                .unwrap();
            assert!(
                crate::db::cas_rotate_maker_trade_pubkey(&pool, order.id, kind, taker_pk())
                    .await
                    .unwrap()
            );

            let bonds = find_active_bonds_for_order(&pool, order.id).await.unwrap();
            for (side, expected) in [(taker_side, taker_bond.id), (maker_side, maker_bond.id)] {
                let target = resolve_slash_target(&pool, &order, &bonds, side, false)
                    .await
                    .unwrap()
                    .expect("both sides hold a locked bond");
                assert_eq!(target.id, expected, "{kind} order");
            }
        }
    }

    #[tokio::test]
    async fn rotated_maker_remains_a_valid_dispute_slash_target() {
        for through_cas in [true, false] {
            let pool = setup_pool().await;
            let (mut order, _) = rotated_maker_order(&pool, through_cas).await;
            order.status = Status::Dispute.to_string();
            let res = BondResolution {
                slash_seller: true,
                slash_buyer: false,
            };
            assert!(
                validate_bond_resolution(&pool, &order, &res).await.is_ok(),
                "slash_seller must reach the rotated maker (through_cas = {through_cas})"
            );
        }
    }
}
