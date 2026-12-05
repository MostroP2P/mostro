//! Cashu escrow lock handler — Track A **TA-1**
//! (see `docs/cashu/02-track-a-lock.md` §4).
//!
//! The Cashu analogue of "the seller funds the escrow": accept the seller's
//! `AddCashuEscrow`, **fully validate** the 2-of-3 token against the mint and
//! the order's trade keys, **atomically** persist it and advance the order
//! (`WaitingPayment → Active`), then notify the buyer to send fiat.
//!
//! Validation ordering matters: **validate fully before mutating any state**,
//! then commit atomically — the same discipline `release_action` applies
//! (compute/verify first, persist second, notify last). All notifications
//! happen **after** the successful compare-and-set, so a validation or
//! persistence failure leaves the order exactly as it was and the seller can
//! retry.
//!
//! The seller-funded fee token (Option 2, §4A) is validated and persisted here
//! (TA-1f); collecting it at the mint is a follow-up.

use crate::app::context::AppContext;
use crate::cashu::mint_policy::normalize_mint_url;
use crate::cashu::{cashu_pubkey_from_xonly_hex, escrow_proof_ys, Error as CashuError};
use crate::config::settings::Settings;
use crate::db::{
    cashu_escrow_token_in_use, update_order_cashu_escrow, update_order_cashu_escrow_with_fee,
    CashuFeeLock, CashuLockOutcome,
};
use crate::util::{enqueue_order_msg, get_order, update_order_event};
use chrono::Utc;
use mostro_core::db::Crud;
use mostro_core::prelude::*;
use nostr_sdk::prelude::*;
use sqlx::SqlitePool;

/// Seconds in a day — the escrow locktime floor is configured in days
/// (`cashu.escrow_locktime_days`, §4B) and enforced here in seconds.
const SECONDS_PER_DAY: u64 = 86_400;

/// Map a [`CashuError`] onto the wire-level [`CantDoReason`] the seller sees.
/// A mint that is unreachable/timing out is `CashuMintUnavailable` (retryable);
/// a malformed/mis-valued/wrong-condition token is `InvalidCashuToken`; a bad
/// mint URL is `InvalidMintUrl`.
fn cashu_reason(e: &CashuError) -> CantDoReason {
    match e {
        CashuError::InvalidMintUrl(_) => CantDoReason::InvalidMintUrl,
        CashuError::MintConnection(_) | CashuError::Client(_) => CantDoReason::CashuMintUnavailable,
        CashuError::Token(_) | CashuError::Condition(_) => CantDoReason::InvalidCashuToken,
    }
}

/// Tell both parties the escrow is live: the buyer learns it can send fiat,
/// the seller gets an ack carrying its request id.
///
/// Shared by the happy path (step 10) and the replay-recovery path (step 3b),
/// which is the whole point of factoring it out — a retry after a lost
/// notification must produce exactly the same pair of messages as the original
/// lock.
async fn notify_escrow_locked(
    order_id: uuid::Uuid,
    buyer_pubkey: PublicKey,
    seller_pubkey: PublicKey,
    request_id: Option<u64>,
) {
    enqueue_order_msg(
        None,
        Some(order_id),
        Action::CashuEscrowLocked,
        None,
        buyer_pubkey,
        None,
    )
    .await;
    enqueue_order_msg(
        request_id,
        Some(order_id),
        Action::CashuEscrowLocked,
        None,
        seller_pubkey,
        None,
    )
    .await;
}

/// Decide what a compare-and-set that matched zero rows actually means.
///
/// Three causes reach here and they do **not** share an outcome:
/// - the token was locked onto a *different* order concurrently (the step-6b
///   race, lost) — this order can never be funded by it ⇒ reject;
/// - a concurrent submission locked *this* order with a **different** token in
///   the window since step 1 — this submission was not the one accepted, and
///   answering `Ok(())` would let the seller believe an untouched, unspent
///   token is escrowed ⇒ reject;
/// - anything else — the same token already locked (a duplicate delivery), or
///   the status simply moved on ⇒ benign no-op.
///
/// `Ok(())` therefore means "safe idempotent no-op", never "accepted".
async fn classify_zero_row_cas(
    pool: &SqlitePool,
    order_id: uuid::Uuid,
    token: &str,
) -> Result<(), MostroError> {
    if cashu_escrow_token_in_use(pool, token, order_id).await? {
        tracing::warn!(
            "cashu lock: escrow token for order {order_id} was locked to another order concurrently — rejected"
        );
        return Err(MostroCantDo(CantDoReason::InvalidCashuToken));
    }

    match Order::by_id(pool, order_id).await {
        Ok(Some(fresh))
            if fresh.cashu_escrow_locked_at.is_some()
                && fresh.cashu_escrow_token.as_deref() != Some(token) =>
        {
            tracing::warn!(
                "cashu lock: order {order_id} was locked with a different token concurrently — rejected"
            );
            Err(MostroCantDo(CantDoReason::InvalidCashuToken))
        }
        // Unclassifiable: nothing of ours was written, so fall back to the
        // conservative no-op rather than inventing a rejection.
        Err(e) => {
            tracing::error!("cashu lock: refetch after a zero-row CAS failed for {order_id}: {e}");
            Ok(())
        }
        _ => Ok(()),
    }
}

/// [`classify_zero_row_cas`] for a lock that carries a fee token.
///
/// The fee token is a 1-of-1 to `P_M` with no refund path, so once the seller
/// built it only Mostro can spend it. A zero-row result is therefore a no-op
/// only when this very submission is what the order holds (a duplicate
/// delivery of the lock that won). Anything else is reported to the seller:
/// - the escrow token is stored with a different fee token ⇒ the one sent
///   here was not accepted;
/// - the order moved on unlocked (expired, canceled) or is gone ⇒ the lock
///   failed, rather than the silent success the plain lock answers.
async fn classify_zero_row_fee_cas(
    pool: &SqlitePool,
    order_id: uuid::Uuid,
    token: &str,
    fee_token: &str,
) -> Result<(), MostroError> {
    classify_zero_row_cas(pool, order_id, token).await?;

    let stored: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT cashu_escrow_token, cashu_fee_token FROM orders WHERE id = ?1")
            .bind(order_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    match stored {
        Some((Some(escrow), Some(fee))) if escrow == token && fee == fee_token => Ok(()),
        Some((Some(escrow), _)) if escrow == token => {
            tracing::warn!(
                "cashu lock: order {order_id} holds this escrow with another fee token — rejected"
            );
            Err(MostroCantDo(CantDoReason::InvalidCashuToken))
        }
        _ => {
            tracing::warn!(
                "cashu lock: fee-bearing lock for order {order_id} was not persisted — rejected"
            );
            Err(MostroCantDo(CantDoReason::NotAllowedByStatus))
        }
    }
}

/// Handle a seller's `AddCashuEscrow` submission (Track A §4).
///
/// On success the order advances `WaitingPayment → Active` in one atomic write
/// and both parties are notified with `CashuEscrowLocked` (the buyer's cue to
/// send fiat). Every rejection path returns the matching `CantDoReason` and
/// leaves the order unchanged.
///
/// Replays never write twice. A concurrent submission matches zero rows in the
/// compare-and-set and is a safe no-op; a *sequential* retry of an escrow this
/// handler already locked re-sends the notifications and returns (step 3b), so
/// a crash between the commit and the send queue cannot strand the trade with
/// a funded escrow and an uninformed buyer.
pub async fn add_cashu_escrow_action(
    ctx: &AppContext,
    msg: Message,
    event: &UnwrappedMessage,
    my_keys: &Keys,
) -> Result<(), MostroError> {
    let pool = ctx.pool();

    // 1. Resolve the order (and the request id for the seller's ack).
    let order = get_order(&msg, pool).await?;
    let request_id = msg.get_inner_message_kind().request_id;

    // 2. Authorise the sender: only the order's seller trade key may fund the
    //    escrow (same identity-check shape as `release_action`).
    let seller_pubkey = order.get_seller_pubkey().map_err(MostroInternalErr)?;
    if seller_pubkey != event.sender {
        return Err(MostroCantDo(CantDoReason::InvalidPeer));
    }
    let buyer_pubkey = order.get_buyer_pubkey().map_err(MostroInternalErr)?;

    // 3. The order must be waiting for the seller to fund it — with exactly one
    //    exception, handled in 3b below: an order this handler already locked
    //    (escrow stored, status `Active`) is a *replay*, not a stray request.
    //    Rejecting it here would make the documented idempotent retry
    //    unreachable and strand a trade whose notifications were lost between
    //    the commit and the send queue. Any other status — including an
    //    `Active` order with no escrow, or a locked order that has since moved
    //    past `Active` — still falls through to the normal rejection, so a
    //    stale "escrow locked, send fiat" is never replayed onto a trade that
    //    has advanced.
    let replayable =
        order.cashu_escrow_locked_at.is_some() && order.status == Status::Active.to_string();
    if !replayable {
        order
            .check_status(Status::WaitingPayment)
            .map_err(MostroCantDo)?;
    }

    // 4. Extract the lock proof. `MessageKind::verify()` already guarantees the
    //    payload shape; re-check defensively.
    let proof = match msg.get_inner_message_kind().get_payload() {
        Some(Payload::CashuLockProof(p)) => p.clone(),
        _ => return Err(MostroCantDo(CantDoReason::InvalidCashuToken)),
    };

    // 3b. Replay recovery. The order is already locked and `Active`: if this
    //     submission carries the very token we stored, re-send the post-commit
    //     notifications and stop — no mint round-trip, no second write, and the
    //     buyer finally gets its cue to send fiat. A *different* token on an
    //     already-locked order is a second funding attempt, which the escrow
    //     can never honour, so it is rejected outright. The fee token must
    //     match the stored one too (none on a fee-free order): a different one
    //     is spendable by `P_M` alone and would never be stored, so the seller
    //     must learn it was refused. Only the seller trade key (checked in
    //     step 2) can reach this path.
    if replayable {
        if order.cashu_escrow_token.as_deref() != Some(proof.token.as_str())
            || stored_fee_token(pool, order.id).await? != proof.fee_token
        {
            return Err(MostroCantDo(CantDoReason::InvalidCashuToken));
        }
        tracing::info!(
            "cashu lock: replayed AddCashuEscrow for already-locked order {} — re-notifying both parties",
            order.id
        );
        notify_escrow_locked(order.id, buyer_pubkey, seller_pubkey, request_id).await;
        return Ok(());
    }

    // 4b. An order with no fee takes no fee token. The fee-free path stores
    //     none, so a supplied token, spendable by `P_M` alone, would be dropped
    //     while the seller hears the lock succeeded. Rejected before any mint
    //     round-trip.
    if fee_token_amount(&order).is_none() && proof.fee_token.is_some() {
        return Err(MostroCantDo(CantDoReason::InvalidCashuToken));
    }

    // 5. Bind the mint: the escrow goes on the mint the maker chose and the
    //    node accepted when the order was created (issue #1046), never on one
    //    the seller picks now — even another mint the node allows. An order
    //    keeps its mint if the operator later drops it from `mint_urls`. This
    //    is a cheap field pre-check; `verify_escrow_token` (step 7) enforces
    //    the authoritative binding (the token's mint == the order's mint).
    let order_mint = order
        .cashu_mint_url
        .clone()
        .ok_or(MostroCantDo(CantDoReason::InvalidMintUrl))?;
    let same_mint = normalize_mint_url(&proof.mint_url)
        .is_ok_and(|proof_mint| normalize_mint_url(&order_mint).is_ok_and(|m| m == proof_mint));
    if !same_mint {
        return Err(MostroCantDo(CantDoReason::InvalidMintUrl));
    }

    // 6. Bind the pubkeys to THIS order. The 2-of-3 must lock to the keys
    //    Mostro already holds for this order, never attacker-chosen keys. We
    //    both reject a proof whose stated keys disagree with the order (a cheap
    //    offline check) AND derive the authoritative `{P_B, P_S, P_M}` from the
    //    order — never from the proof — to hand to the mint validation.
    let mostro_pubkey = my_keys.public_key();
    if proof.buyer_pubkey != buyer_pubkey.to_string()
        || proof.seller_pubkey != seller_pubkey.to_string()
        || proof.mostro_pubkey != mostro_pubkey.to_string()
    {
        return Err(MostroCantDo(CantDoReason::InvalidCashuToken));
    }
    let to_cashu = |hex: String| {
        cashu_pubkey_from_xonly_hex(&hex).map_err(|_| MostroCantDo(CantDoReason::InvalidCashuToken))
    };
    let p_b = to_cashu(buyer_pubkey.to_string())?;
    let p_s = to_cashu(seller_pubkey.to_string())?;
    let p_m = to_cashu(mostro_pubkey.to_string())?;

    // Amount: the escrow token locks the order amount exactly (Option 2 — the
    // Mostro fee is a separate token handled in TA-1f).
    let expected_amount =
        u64::try_from(order.amount).map_err(|_| MostroCantDo(CantDoReason::InvalidAmount))?;
    if expected_amount == 0 {
        return Err(MostroCantDo(CantDoReason::InvalidAmount));
    }

    // 6b. Reject a token already escrowed by another order. The 2-of-3 commits
    //     to `{P_B, P_S, P_M}` — trade keys, not an order id — so the checks
    //     above cannot tell this order apart from another one sharing the same
    //     trade keys, and the mint reports the proofs unspent until the first
    //     redeem: without this guard both orders would validate the same token
    //     and go `Active` against a single redeemable escrow. Checked before
    //     the mint round-trip so the seller gets a clear reason cheaply; the
    //     CAS in step 8 repeats it atomically for the concurrent case.
    //     A token that does not even parse has no proofs to compare, so it is
    //     refused here instead of slipping past the proof-level check.
    escrow_proof_ys(&proof.token).map_err(|_| MostroCantDo(CantDoReason::InvalidCashuToken))?;
    if cashu_escrow_token_in_use(pool, &proof.token, order.id).await? {
        tracing::warn!(
            "cashu lock: escrow token for order {} is already locked to another order — rejected",
            order.id
        );
        return Err(MostroCantDo(CantDoReason::InvalidCashuToken));
    }

    // 7. Validate the token against the mint: 2-of-3 condition + seller-recovery
    //    locktime floor + mint binding + amount + DLEQ (NUT-12) + unspent
    //    (NUT-07). The floor is `now + cashu.escrow_locktime_days`; the seller
    //    may set a longer locktime, never a shorter one (§4B).
    let cashu_client = ctx
        .cashu_mints()
        .ok_or_else(|| {
            MostroInternalErr(ServiceError::UnexpectedError(
                "cashu mints not attached".to_string(),
            ))
        })?
        .client_for(&order_mint)
        .await
        .map_err(|e| MostroCantDo(cashu_reason(&e)))?;
    let now = Utc::now().timestamp();
    let locktime_days = Settings::get_cashu()
        .map(|c| c.escrow_locktime_days)
        .unwrap_or(15) as u64;
    let min_locktime = (now as u64).saturating_add(locktime_days.saturating_mul(SECONDS_PER_DAY));
    cashu_client
        .verify_escrow_token(&proof.token, p_b, p_s, p_m, expected_amount, min_locktime)
        .await
        .map_err(|e| MostroCantDo(cashu_reason(&e)))?;

    // 7A. Fee token (Option 2, §4A). An order that carries a fee needs the
    //     seller to fund the WHOLE Mostro fee (`2 * order.fee`) as a separate
    //     P2PK-1-of-1 token locked to `P_M`, on the order's mint, submitted in
    //     the same message. Validated alongside the escrow token: both must be
    //     valid before any state changes.
    let fee_ctx = match fee_token_amount(&order) {
        Some(expected_fee) => {
            let fee_token = proof
                .fee_token
                .clone()
                .ok_or(MostroCantDo(CantDoReason::CashuSignatureMissing))?;
            cashu_client
                .verify_fee_token(&fee_token, p_m, expected_fee)
                .await
                .map_err(|e| MostroCantDo(cashu_reason(&e)))?;
            let fee_ys = escrow_proof_ys(&fee_token).map_err(|e| MostroCantDo(cashu_reason(&e)))?;
            Some((fee_token, fee_ys))
        }
        None => None,
    };

    // 8. Atomically persist the escrow (+ fee token and anti-reuse guard when
    //    the order carries a fee) and advance the status in one write. A
    //    zero-row result is classified by `classify_zero_row_cas`: a benign
    //    no-op returns `Ok(())` without notifying (idempotent; same shape as
    //    the `rows_affected() == 0` guard in `release_action`), while a race
    //    that left this submission's token unaccepted is rejected. With a fee
    //    token, `classify_zero_row_fee_cas` is stricter: only a duplicate of
    //    the stored submission is a no-op, so the seller always learns that a
    //    fee token it can no longer spend was not accepted.
    let locked = match &fee_ctx {
        Some((fee_token, fee_ys)) => {
            match update_order_cashu_escrow_with_fee(
                pool,
                order.id,
                CashuFeeLock {
                    mint_url: &order_mint,
                    token: &proof.token,
                    fee_token,
                    fee_proof_ys: fee_ys,
                    locked_at: now,
                },
                Status::WaitingPayment,
                Status::Active,
            )
            .await?
            {
                CashuLockOutcome::Locked => true,
                CashuLockOutcome::StatusMismatch => false,
                CashuLockOutcome::FeeReuse => {
                    tracing::warn!(
                        "cashu lock: fee token reused across orders for {} — rejected",
                        order.id
                    );
                    return Err(MostroCantDo(CantDoReason::InvalidCashuToken));
                }
            }
        }
        None => {
            update_order_cashu_escrow(
                pool,
                order.id,
                &order_mint,
                &proof.token,
                now,
                Status::WaitingPayment,
                Status::Active,
            )
            .await?
        }
    };
    if !locked {
        match &fee_ctx {
            Some((fee_token, _)) => {
                classify_zero_row_fee_cas(pool, order.id, &proof.token, fee_token).await?
            }
            None => classify_zero_row_cas(pool, order.id, &proof.token).await?,
        }
        tracing::info!(
            "cashu lock: compare-and-set matched zero rows for order {} (replay or status moved on) — no-op",
            order.id
        );
        return Ok(());
    }

    // 9. Publish the updated (Active) order event so the public state stays
    //    consistent, mirroring the LN funding path. Best-effort: the lock is
    //    already committed, and a retry would hit the zero-row CAS guard, so a
    //    failure here is logged, never returned.
    match Order::by_id(pool, order.id).await {
        Ok(Some(fresh)) => match update_order_event(my_keys, Status::Active, &fresh).await {
            Ok(updated) => {
                if let Err(e) = updated.update(pool).await {
                    tracing::error!(
                        "cashu lock: failed to persist order event for {}: {e}",
                        order.id
                    );
                }
            }
            Err(e) => tracing::error!(
                "cashu lock: failed to publish order event for {}: {e}",
                order.id
            ),
        },
        Ok(None) => tracing::error!("cashu lock: order {} vanished after lock", order.id),
        Err(e) => tracing::error!("cashu lock: refetch failed for {}: {e}", order.id),
    }

    // 10. Notify both parties. The buyer learns the escrow is live and can send
    //     fiat; the seller gets an ack carrying the request id. If this send is
    //     lost (crash, dropped queue), the seller's retry replays it via 3b.
    notify_escrow_locked(order.id, buyer_pubkey, seller_pubkey, request_id).await;

    Ok(())
}

/// Sats the seller must fund as the fee token, `None` when the order carries
/// no fee. Read from the stored `order.fee`, the value the parties agreed to:
/// the live `[mostro].fee` can have changed since, and a small order can round
/// down to no fee at all.
fn fee_token_amount(order: &Order) -> Option<u64> {
    u64::try_from(order.fee.saturating_mul(2))
        .ok()
        .filter(|fee| *fee > 0)
}

/// The fee token stored with the order's lock. `Order` (mostro-core) does not
/// carry the column, so the replay path reads it here.
async fn stored_fee_token(
    pool: &SqlitePool,
    order_id: uuid::Uuid,
) -> Result<Option<String>, MostroError> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT cashu_fee_token FROM orders WHERE id = ?1")
            .bind(order_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    Ok(row.and_then(|(fee,)| fee))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::context::test_utils::{test_settings, TestContextBuilder};
    use nostr_sdk::prelude::{Keys, Timestamp};
    use sqlx::SqlitePool;
    use std::sync::Arc;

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

    #[test]
    fn fee_token_amount_follows_the_stored_order_fee() {
        let with_fee = |fee| Order {
            fee,
            ..Default::default()
        };

        assert_eq!(fee_token_amount(&with_fee(0)), None);
        assert_eq!(fee_token_amount(&with_fee(21)), Some(42));
    }

    /// A `WaitingPayment` sell order — the state a taken Cashu order sits in
    /// while it waits for the seller to lock the escrow (§2).
    fn waiting_payment_order(seller: PublicKey, buyer: PublicKey) -> Order {
        Order {
            id: uuid::Uuid::new_v4(),
            status: Status::WaitingPayment.to_string(),
            kind: mostro_core::order::Kind::Sell.to_string(),
            fiat_code: "USD".to_string(),
            creator_pubkey: seller.to_string(),
            seller_pubkey: Some(seller.to_string()),
            master_seller_pubkey: Some(seller.to_string()),
            buyer_pubkey: Some(buyer.to_string()),
            master_buyer_pubkey: Some(buyer.to_string()),
            amount: 21_000,
            fee: 21,
            fiat_amount: 40,
            ..Default::default()
        }
    }

    /// Stamp the escrow columns straight onto a row, standing in for a lock
    /// this handler already committed (the state a replay arrives against).
    async fn mark_locked(pool: &SqlitePool, id: uuid::Uuid, token: &str, status: Status) {
        sqlx::query(
            "UPDATE orders SET cashu_mint_url = ?1, cashu_escrow_token = ?2,
             cashu_escrow_locked_at = ?3, status = ?4 WHERE id = ?5",
        )
        .bind("https://mint.example.com")
        .bind(token)
        .bind(1700000100_i64)
        .bind(status.to_string())
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    /// The escrow columns as stored, to assert a rejected or replayed
    /// submission rewrote nothing.
    async fn escrow_columns(pool: &SqlitePool, id: uuid::Uuid) -> (Option<String>, Option<i64>) {
        sqlx::query_as(
            "SELECT cashu_escrow_token, cashu_escrow_locked_at FROM orders WHERE id = ?1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    fn lock_proof(token: &str, buyer: PublicKey, seller: PublicKey, mostro: PublicKey) -> Payload {
        Payload::CashuLockProof(CashuLockProof::new(
            token.to_string(),
            "https://mint.example.com".to_string(),
            buyer.to_string(),
            seller.to_string(),
            mostro.to_string(),
        ))
    }

    fn unwrapped_from(sender: PublicKey) -> UnwrappedMessage {
        UnwrappedMessage {
            message: Message::new_order(None, Some(1), None, Action::AddCashuEscrow, None),
            signature: None,
            sender,
            identity: Keys::generate().public_key(),
            created_at: Timestamp::now(),
        }
    }

    fn lock_message(order_id: uuid::Uuid, payload: Option<Payload>) -> Message {
        Message::new_order(
            Some(order_id),
            Some(1),
            None,
            Action::AddCashuEscrow,
            payload,
        )
    }

    /// `cashu_reason` maps each `CashuError` onto the reason the seller sees:
    /// unreachable mint ⇒ retryable `CashuMintUnavailable`; bad token/condition
    /// ⇒ `InvalidCashuToken`; bad URL ⇒ `InvalidMintUrl`.
    #[test]
    fn cashu_reason_maps_every_error_variant() {
        assert_eq!(
            cashu_reason(&CashuError::InvalidMintUrl("x".into())),
            CantDoReason::InvalidMintUrl
        );
        assert_eq!(
            cashu_reason(&CashuError::MintConnection("x".into())),
            CantDoReason::CashuMintUnavailable
        );
        assert_eq!(
            cashu_reason(&CashuError::Token("x".into())),
            CantDoReason::InvalidCashuToken
        );
        assert_eq!(
            cashu_reason(&CashuError::Condition("x".into())),
            CantDoReason::InvalidCashuToken
        );
    }

    /// Step 2: only the seller trade key may fund the escrow. A submission from
    /// anyone else is rejected with `InvalidPeer` before any mint contact.
    #[tokio::test]
    async fn rejects_sender_that_is_not_the_seller() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let order = waiting_payment_order(seller, buyer)
            .create(&pool)
            .await
            .unwrap();
        // The buyer (not the seller) tries to lock.
        let event = unwrapped_from(buyer);
        let msg = lock_message(order.id, None);
        let my_keys = Keys::generate();

        let result = add_cashu_escrow_action(&ctx, msg, &event, &my_keys).await;
        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidPeer))
        ));
    }

    /// Step 3: the order must be `WaitingPayment`. A lock against any other
    /// status is rejected (the CAS would also refuse it, but we fail early).
    #[tokio::test]
    async fn rejects_order_that_is_not_waiting_payment() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = waiting_payment_order(seller, buyer);
        order.status = Status::Active.to_string();
        let order = order.create(&pool).await.unwrap();
        let event = unwrapped_from(seller);
        let msg = lock_message(order.id, None);
        let my_keys = Keys::generate();

        let result = add_cashu_escrow_action(&ctx, msg, &event, &my_keys).await;
        assert!(matches!(result, Err(MostroCantDo(_))));
    }

    /// Step 4: a message without a `CashuLockProof` payload is rejected with
    /// `InvalidCashuToken` (the seller sent no token to validate).
    #[tokio::test]
    async fn rejects_missing_lock_proof_payload() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let order = waiting_payment_order(seller, buyer)
            .create(&pool)
            .await
            .unwrap();
        let event = unwrapped_from(seller);
        // A non-CashuLockProof payload (rating) must not be accepted.
        let msg = lock_message(order.id, Some(Payload::RatingUser(5)));
        let my_keys = Keys::generate();

        let result = add_cashu_escrow_action(&ctx, msg, &event, &my_keys).await;
        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidCashuToken))
        ));
        // The order is untouched.
        let db = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(db.status, Status::WaitingPayment.to_string());
        assert!(db.cashu_escrow_token.is_none());
    }

    // ── Step 5: the escrow goes on the order's mint (issue #1046) ─────────

    /// A `WaitingPayment` order on `mint`, with the proof's keys bound to it.
    async fn order_on_mint(
        pool: &SqlitePool,
        mint: Option<&str>,
    ) -> (Order, PublicKey, PublicKey, Keys) {
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let order = Order {
            cashu_mint_url: mint.map(str::to_string),
            ..waiting_payment_order(seller, buyer)
        }
        .create(pool)
        .await
        .unwrap();
        (order, seller, buyer, Keys::generate())
    }

    fn proof_on_mint(
        mint: &str,
        buyer: PublicKey,
        seller: PublicKey,
        mostro: PublicKey,
    ) -> Payload {
        Payload::CashuLockProof(CashuLockProof::new(
            "cashuBnotarealtoken".to_string(),
            mint.to_string(),
            buyer.to_string(),
            seller.to_string(),
            mostro.to_string(),
        ))
    }

    #[tokio::test]
    async fn rejects_a_proof_on_another_mint_than_the_orders() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (order, seller, buyer, my_keys) =
            order_on_mint(&pool, Some("https://mint-a.example.com")).await;
        let proof = proof_on_mint(
            "https://mint-b.example.com",
            buyer,
            seller,
            my_keys.public_key(),
        );
        let msg = lock_message(order.id, Some(proof));

        let result = add_cashu_escrow_action(&ctx, msg, &unwrapped_from(seller), &my_keys).await;
        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidMintUrl))
        ));
        let db = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert!(db.cashu_escrow_token.is_none());
    }

    #[tokio::test]
    async fn rejects_a_lock_on_an_order_without_a_mint() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (order, seller, buyer, my_keys) = order_on_mint(&pool, None).await;
        let proof = proof_on_mint(
            "https://mint-a.example.com",
            buyer,
            seller,
            my_keys.public_key(),
        );
        let msg = lock_message(order.id, Some(proof));

        let result = add_cashu_escrow_action(&ctx, msg, &unwrapped_from(seller), &my_keys).await;
        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidMintUrl))
        ));
    }

    #[tokio::test]
    async fn validates_the_token_on_the_orders_mint() {
        // A proof on the order's mint, spelled differently, passes step 5 and
        // reaches token validation on that mint's client, which rejects the
        // bogus token.
        let pool = create_test_pool().await;
        let mints = crate::cashu::mints::CashuMints::new(false);
        mints
            .insert(crate::cashu::CashuClient::offline(
                "https://mint-a.example.com",
            ))
            .await;
        let ctx = build_ctx(&pool).with_cashu_mints(Arc::new(mints));
        let (order, seller, buyer, my_keys) =
            order_on_mint(&pool, Some("https://mint-a.example.com")).await;
        let proof = proof_on_mint(
            "https://MINT-A.example.com/",
            buyer,
            seller,
            my_keys.public_key(),
        );
        let msg = lock_message(order.id, Some(proof));

        let result = add_cashu_escrow_action(&ctx, msg, &unwrapped_from(seller), &my_keys).await;
        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidCashuToken))
        ));
    }

    #[tokio::test]
    async fn an_unreadable_token_is_refused_before_any_mint_round_trip() {
        // No mints are attached: reaching step 7 would be an internal error,
        // so a `CantDo` proves the token was refused at the proof check.
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let (order, seller, buyer, my_keys) =
            order_on_mint(&pool, Some("https://mint-a.example.com")).await;
        let proof = proof_on_mint(
            "https://mint-a.example.com",
            buyer,
            seller,
            my_keys.public_key(),
        );
        let msg = lock_message(order.id, Some(proof));

        let result = add_cashu_escrow_action(&ctx, msg, &unwrapped_from(seller), &my_keys).await;
        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidCashuToken))
        ));
    }

    /// Step 3b: a seller retrying after the lock committed but the
    /// notifications were lost gets the notifications replayed, not a status
    /// rejection — otherwise the escrow is funded and the buyer never learns
    /// to send fiat. The retry must not touch state or contact the mint (this
    /// test runs with no mint and no `[cashu]` settings; reaching step 5 would
    /// fail).
    #[tokio::test]
    async fn replayed_lock_on_locked_order_renotifies_without_rewriting_state() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let my_keys = Keys::generate();
        let order = waiting_payment_order(seller, buyer)
            .create(&pool)
            .await
            .unwrap();
        mark_locked(&pool, order.id, "cashuAlockedtoken", Status::Active).await;

        let event = unwrapped_from(seller);
        let msg = lock_message(
            order.id,
            Some(lock_proof(
                "cashuAlockedtoken",
                buyer,
                seller,
                my_keys.public_key(),
            )),
        );

        let result = add_cashu_escrow_action(&ctx, msg, &event, &my_keys).await;
        assert!(result.is_ok(), "a replay of our own lock must be a no-op");

        let (token, locked_at) = escrow_columns(&pool, order.id).await;
        assert_eq!(token.as_deref(), Some("cashuAlockedtoken"));
        assert_eq!(locked_at, Some(1700000100), "the original lock must stand");
    }

    /// A *different* token on an already-locked order is a second funding
    /// attempt the escrow can never honour — rejected, and the stored escrow
    /// is left alone.
    #[tokio::test]
    async fn rejects_a_second_token_on_an_already_locked_order() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let my_keys = Keys::generate();
        let order = waiting_payment_order(seller, buyer)
            .create(&pool)
            .await
            .unwrap();
        mark_locked(&pool, order.id, "cashuAlockedtoken", Status::Active).await;

        let event = unwrapped_from(seller);
        let msg = lock_message(
            order.id,
            Some(lock_proof(
                "cashuAdifferent",
                buyer,
                seller,
                my_keys.public_key(),
            )),
        );

        let result = add_cashu_escrow_action(&ctx, msg, &event, &my_keys).await;
        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidCashuToken))
        ));

        let (token, locked_at) = escrow_columns(&pool, order.id).await;
        assert_eq!(token.as_deref(), Some("cashuAlockedtoken"));
        assert_eq!(locked_at, Some(1700000100));
    }

    /// Step 3b: a replay must carry the fee token Mostro stored, not only the
    /// escrow token. A different fee token is locked to `P_M` alone and would
    /// never be stored, so acknowledging it would silently strand it. The
    /// stored fee token itself still replays.
    #[tokio::test]
    async fn replay_rejects_a_fee_token_other_than_the_stored_one() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let my_keys = Keys::generate();
        let order = waiting_payment_order(seller, buyer)
            .create(&pool)
            .await
            .unwrap();
        mark_locked(&pool, order.id, "cashuAlockedtoken", Status::Active).await;
        sqlx::query("UPDATE orders SET cashu_fee_token = ?1 WHERE id = ?2")
            .bind("cashuAfeestored")
            .bind(order.id)
            .execute(&pool)
            .await
            .unwrap();

        let replay_with_fee = |fee: &str| {
            let proof = CashuLockProof::new(
                "cashuAlockedtoken".to_string(),
                "https://mint.example.com".to_string(),
                buyer.to_string(),
                seller.to_string(),
                my_keys.public_key().to_string(),
            )
            .with_fee_token(fee.to_string());
            lock_message(order.id, Some(Payload::CashuLockProof(proof)))
        };
        let event = unwrapped_from(seller);

        let result =
            add_cashu_escrow_action(&ctx, replay_with_fee("cashuAfeeother"), &event, &my_keys)
                .await;
        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidCashuToken))
        ));

        let result =
            add_cashu_escrow_action(&ctx, replay_with_fee("cashuAfeestored"), &event, &my_keys)
                .await;
        assert!(result.is_ok(), "the stored fee token must still replay");
    }

    /// Step 4b: an order with no fee takes no fee token. The fee-free path
    /// stores none, so a supplied token, spendable by `P_M` alone, would be
    /// dropped while the seller is told the lock succeeded. Rejected before
    /// any mint contact (this test runs with no mint attached).
    #[tokio::test]
    async fn rejects_a_fee_token_on_a_fee_free_order() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let my_keys = Keys::generate();
        let mut order = waiting_payment_order(seller, buyer);
        order.fee = 0;
        order.cashu_mint_url = Some("https://mint.example.com".to_string());
        let order = order.create(&pool).await.unwrap();

        let proof = CashuLockProof::new(
            "cashuAescrow".to_string(),
            "https://mint.example.com".to_string(),
            buyer.to_string(),
            seller.to_string(),
            my_keys.public_key().to_string(),
        )
        .with_fee_token("cashuAfee".to_string());
        let msg = lock_message(order.id, Some(Payload::CashuLockProof(proof)));

        let result = add_cashu_escrow_action(&ctx, msg, &unwrapped_from(seller), &my_keys).await;
        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidCashuToken))
        ));
        let (token, locked_at) = escrow_columns(&pool, order.id).await;
        assert_eq!((token, locked_at), (None, None), "nothing may be locked");
    }

    /// Step 8, cause (b): a concurrent submission locked THIS order with a
    /// different token, so this submission was never accepted. Answering
    /// `Ok(())` would let the seller believe an untouched, still-unspent token
    /// is escrowed.
    #[tokio::test]
    async fn zero_row_cas_rejects_when_the_order_was_locked_with_another_token() {
        let pool = create_test_pool().await;
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let order = waiting_payment_order(seller, buyer)
            .create(&pool)
            .await
            .unwrap();
        mark_locked(&pool, order.id, "cashuAwinner", Status::Active).await;

        let result = classify_zero_row_cas(&pool, order.id, "cashuAloser").await;
        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidCashuToken))
        ));
    }

    /// Step 8, cause (a): the token itself went to a different order.
    #[tokio::test]
    async fn zero_row_cas_rejects_when_the_token_went_to_another_order() {
        let pool = create_test_pool().await;
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mine = waiting_payment_order(seller, buyer)
            .create(&pool)
            .await
            .unwrap();
        let theirs = waiting_payment_order(seller, buyer)
            .create(&pool)
            .await
            .unwrap();
        mark_locked(&pool, theirs.id, "cashuAtoken", Status::Active).await;

        let result = classify_zero_row_cas(&pool, mine.id, "cashuAtoken").await;
        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidCashuToken))
        ));
    }

    /// The benign causes stay no-ops: a duplicate delivery of the token that
    /// actually won, and an order whose status simply moved on unlocked.
    #[tokio::test]
    async fn zero_row_cas_is_a_noop_for_duplicate_delivery_and_moved_status() {
        let pool = create_test_pool().await;
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        // (b') Locked with the very token we submitted — a duplicate.
        let duplicate = waiting_payment_order(seller, buyer)
            .create(&pool)
            .await
            .unwrap();
        mark_locked(&pool, duplicate.id, "cashuAtoken", Status::Active).await;
        assert!(classify_zero_row_cas(&pool, duplicate.id, "cashuAtoken")
            .await
            .is_ok());

        // (c) Never locked, status moved on under us. A token of its own: the
        // one above is legitimately taken, and reusing it here would trip the
        // cross-order guard instead of exercising this branch.
        let moved = waiting_payment_order(seller, buyer)
            .create(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE orders SET status = ?1 WHERE id = ?2")
            .bind(Status::Canceled.to_string())
            .bind(moved.id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(classify_zero_row_cas(&pool, moved.id, "cashuAmoved")
            .await
            .is_ok());

        // A vanished order is unclassifiable, never a rejection.
        assert!(
            classify_zero_row_cas(&pool, uuid::Uuid::new_v4(), "cashuAvanished")
                .await
                .is_ok()
        );
    }

    /// A fee-bearing lock that matched zero rows must not answer success
    /// unless this very submission (escrow AND fee token) is what is stored:
    /// the fee token is spendable only by `P_M`, so the seller has to learn
    /// that it was not accepted.
    #[tokio::test]
    async fn fee_zero_row_cas_rejects_unless_this_submission_is_stored() {
        let pool = create_test_pool().await;
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        // Duplicate delivery of the submission that won: a no-op.
        let duplicate = waiting_payment_order(seller, buyer)
            .create(&pool)
            .await
            .unwrap();
        mark_locked(&pool, duplicate.id, "cashuAdup", Status::Active).await;
        sqlx::query("UPDATE orders SET cashu_fee_token = ?1 WHERE id = ?2")
            .bind("cashuAfeedup")
            .bind(duplicate.id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            classify_zero_row_fee_cas(&pool, duplicate.id, "cashuAdup", "cashuAfeedup")
                .await
                .is_ok()
        );

        // Same escrow token stored with another fee token: ours was not kept.
        assert!(matches!(
            classify_zero_row_fee_cas(&pool, duplicate.id, "cashuAdup", "cashuAfeeother").await,
            Err(MostroCantDo(CantDoReason::InvalidCashuToken))
        ));

        // The order moved on unlocked (expired, canceled): the lock failed.
        let moved = waiting_payment_order(seller, buyer)
            .create(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE orders SET status = ?1 WHERE id = ?2")
            .bind(Status::Expired.to_string())
            .bind(moved.id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            classify_zero_row_fee_cas(&pool, moved.id, "cashuAmoved", "cashuAfeemoved").await,
            Err(MostroCantDo(CantDoReason::NotAllowedByStatus))
        ));

        // A vanished order is never reported as a success either.
        assert!(matches!(
            classify_zero_row_fee_cas(&pool, uuid::Uuid::new_v4(), "cashuAgone", "cashuAfeegone")
                .await,
            Err(MostroCantDo(CantDoReason::NotAllowedByStatus))
        ));
    }

    /// The replay path is scoped to `Active`: a locked order whose trade has
    /// moved on must NOT get a stale "escrow locked, send fiat" replayed onto
    /// it — it falls through to the ordinary status rejection.
    #[tokio::test]
    async fn does_not_replay_notifications_for_a_locked_order_past_active() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let my_keys = Keys::generate();
        let order = waiting_payment_order(seller, buyer)
            .create(&pool)
            .await
            .unwrap();
        mark_locked(&pool, order.id, "cashuAlockedtoken", Status::FiatSent).await;

        let event = unwrapped_from(seller);
        let msg = lock_message(
            order.id,
            Some(lock_proof(
                "cashuAlockedtoken",
                buyer,
                seller,
                my_keys.public_key(),
            )),
        );

        let result = add_cashu_escrow_action(&ctx, msg, &event, &my_keys).await;
        assert!(
            matches!(result, Err(MostroCantDo(_))),
            "a locked order past Active must be rejected, not re-notified"
        );
    }
}
