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
//! Fee collection (Option 2, §4A) is **not** handled here — it lands in TA-1f.

use crate::app::context::AppContext;
use crate::cashu::mint_policy::normalize_mint_url;
use crate::cashu::{cashu_pubkey_from_xonly_hex, CashuClient, Error as CashuError};
use crate::config::settings::Settings;
use crate::db::{cashu_escrow_token_in_use, update_order_cashu_escrow};
use crate::util::{enqueue_order_msg, get_order, update_order_event};
use cdk::nuts::PublicKey as CashuPublicKey;
use chrono::Utc;
use mostro_core::db::Crud;
use mostro_core::prelude::*;
use nostr_sdk::prelude::*;
use sqlx::SqlitePool;
use std::sync::Arc;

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

/// What the seller is told when the mint could not verify its token, and what
/// happens to the mint. A mint that is not answering (a timeout, a dropped
/// connection, a 5xx, a 429) costs the next lock the same wait, so it is left alone
/// for a while. A mint that answered and said no refused what the seller sent,
/// so the token is rejected and the mint stays available.
async fn reject_failed_verification(
    mints: Option<&crate::cashu::mints::CashuMints>,
    order_mint: &str,
    e: CashuError,
) -> CantDoReason {
    if e.mint_is_not_answering() {
        if let Some(mints) = mints {
            mints.mark_unreachable(order_mint).await;
        }
        return cashu_reason(&e);
    }
    match e {
        // A bare HTTP status (a 404, a 403 from a proxy) or a body that does
        // not decode (a maintenance page served as a 200) is not a Cashu
        // `ErrorResponse`: it says nothing about the token, so it keeps the
        // mint-side mapping. Only a structured refusal blames the token.
        // Nor does a mint asking the node to authenticate.
        CashuError::Client(
            cdk::error::Error::HttpError(Some(_), _)
            | cdk::error::Error::SerdeJsonError(_)
            | cdk::error::Error::ClearAuthRequired
            | cdk::error::Error::ClearAuthFailed
            | cdk::error::Error::BlindAuthRequired
            | cdk::error::Error::BlindAuthFailed
            | cdk::error::Error::InsufficientBlindAuthTokens,
        ) => cashu_reason(&e),
        CashuError::Client(_) => CantDoReason::InvalidCashuToken,
        other => cashu_reason(&other),
    }
}

/// A locked order still `Active`: the one state outside `WaitingPayment` that
/// accepts `AddCashuEscrow`, to replay its notifications (step 3b).
pub(crate) fn is_replayable(order: &Order) -> bool {
    order.cashu_escrow_locked_at.is_some() && order.status == Status::Active.to_string()
}

/// Steps 1-3 of a lock: the order exists, the sender is its seller and its
/// status accepts the message. Database reads only, so the event loop runs it
/// before giving a lock a place in the line.
pub(crate) async fn authorize_escrow_lock(
    ctx: &AppContext,
    msg: &Message,
    event: &UnwrappedMessage,
) -> Result<Order, MostroError> {
    // 1. Resolve the order.
    let order = get_order(msg, ctx.pool()).await?;

    // 2. Authorise the sender: only the order's seller trade key may fund the
    //    escrow (same identity-check shape as `release_action`).
    let seller_pubkey = order.get_seller_pubkey().map_err(MostroInternalErr)?;
    if seller_pubkey != event.sender {
        return Err(MostroCantDo(CantDoReason::InvalidPeer));
    }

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
    if !is_replayable(&order) {
        order
            .check_status(Status::WaitingPayment)
            .map_err(MostroCantDo)?;
    }
    Ok(order)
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
    lock_escrow(ctx, msg, event, my_keys, None).await
}

/// The outcome of connecting a lock's mint before the lock took a slot.
pub(crate) type MintAhead = Result<Arc<CashuClient>, CashuError>;

/// Connect the mint of a lock that passes the checks made before reaching for a
/// mint client (`check_offline`). `None` when one fails: the handler repeats it and tells the seller.
pub(crate) async fn connect_ahead(
    ctx: &AppContext,
    msg: &Message,
    event: &UnwrappedMessage,
    my_keys: &Keys,
) -> Option<MintAhead> {
    let order = authorize_escrow_lock(ctx, msg, event).await.ok()?;
    if is_replayable(&order) {
        return None;
    }
    let proof = lock_proof_of(msg).ok()?;
    let terms = check_offline(ctx.pool(), &order, &proof, my_keys)
        .await
        .ok()?;
    Some(ctx.cashu_mints()?.client_for(&terms.mint_url).await)
}

/// The lock proof a message carries. `MessageKind::verify()` already
/// guarantees the payload shape; this re-checks defensively.
fn lock_proof_of(msg: &Message) -> Result<CashuLockProof, MostroError> {
    match msg.get_inner_message_kind().get_payload() {
        Some(Payload::CashuLockProof(p)) => Ok(p.clone()),
        _ => Err(MostroCantDo(CantDoReason::InvalidCashuToken)),
    }
}

/// What a lock's token must satisfy, all taken from the order.
struct LockTerms {
    mint_url: String,
    p_b: CashuPublicKey,
    p_s: CashuPublicKey,
    p_m: CashuPublicKey,
    amount: u64,
}

/// Steps 5-6b of a lock, made from the order and the database before reaching
/// for a mint client. The token's spending condition, locktime and amount are
/// checked with the mint client, in `verify_escrow_token`.
async fn check_offline(
    pool: &SqlitePool,
    order: &Order,
    proof: &CashuLockProof,
    my_keys: &Keys,
) -> Result<LockTerms, MostroError> {
    let buyer_pubkey = order.get_buyer_pubkey().map_err(MostroInternalErr)?;
    let seller_pubkey = order.get_seller_pubkey().map_err(MostroInternalErr)?;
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
    crate::cashu::escrow_proof_ys(&proof.token)
        .map_err(|_| MostroCantDo(CantDoReason::InvalidCashuToken))?;
    if cashu_escrow_token_in_use(pool, &proof.token, order.id).await? {
        tracing::warn!(
            "cashu lock: escrow token for order {} is already locked to another order — rejected",
            order.id
        );
        return Err(MostroCantDo(CantDoReason::InvalidCashuToken));
    }

    Ok(LockTerms {
        mint_url: order_mint,
        p_b,
        p_s,
        p_m,
        amount: expected_amount,
    })
}

/// [`add_cashu_escrow_action`], with the mint already connected (or not) when
/// the caller did that ahead.
pub(crate) async fn lock_escrow(
    ctx: &AppContext,
    msg: Message,
    event: &UnwrappedMessage,
    my_keys: &Keys,
    ahead: Option<MintAhead>,
) -> Result<(), MostroError> {
    let pool = ctx.pool();

    // 1-3. The order, the sender and the status (`authorize_escrow_lock`). The
    //      loop checked them before queueing this lock; the order is read again
    //      because it may have changed while the lock waited.
    let order = authorize_escrow_lock(ctx, &msg, event).await?;
    let request_id = msg.get_inner_message_kind().request_id;
    let seller_pubkey = order.get_seller_pubkey().map_err(MostroInternalErr)?;
    let buyer_pubkey = order.get_buyer_pubkey().map_err(MostroInternalErr)?;
    let replayable = is_replayable(&order);

    // 4. Extract the lock proof.
    let proof = lock_proof_of(&msg)?;

    // 3b. Replay recovery. The order is already locked and `Active`: if this
    //     submission carries the very token we stored, re-send the post-commit
    //     notifications and stop — no mint round-trip, no second write, and the
    //     buyer finally gets its cue to send fiat. A *different* token on an
    //     already-locked order is a second funding attempt, which the escrow
    //     can never honour, so it is rejected outright. Only the seller trade
    //     key (checked in step 2) can reach this path.
    if replayable {
        if order.cashu_escrow_token.as_deref() != Some(proof.token.as_str()) {
            return Err(MostroCantDo(CantDoReason::InvalidCashuToken));
        }
        tracing::info!(
            "cashu lock: replayed AddCashuEscrow for already-locked order {} — re-notifying both parties",
            order.id
        );
        notify_escrow_locked(order.id, buyer_pubkey, seller_pubkey, request_id).await;
        return Ok(());
    }

    // 5-6b. The checks that come before the mint client (`check_offline`).
    let LockTerms {
        mint_url: order_mint,
        p_b,
        p_s,
        p_m,
        amount: expected_amount,
    } = check_offline(pool, &order, &proof, my_keys).await?;

    // 7. Validate the token against the mint: 2-of-3 condition + seller-recovery
    //    locktime floor + mint binding + amount + DLEQ (NUT-12) + unspent
    //    (NUT-07). The floor is `cashu.escrow_locktime_days` after the lock was
    //    sent; the seller may set a longer locktime, never a shorter one (§4B).
    let mints = ctx.cashu_mints().ok_or_else(|| {
        MostroInternalErr(ServiceError::UnexpectedError(
            "cashu mints not attached".to_string(),
        ))
    })?;
    // A connection made ahead is used as it came out: a failure is not retried
    // here, holding a slot.
    let connected = match ahead {
        Some(Ok(client)) => mints.unless_resting(&order_mint, client).await,
        Some(Err(e)) => Err(e),
        None => mints.client_for(&order_mint).await,
    };
    let cashu_client = connected.map_err(|e| MostroCantDo(cashu_reason(&e)))?;
    let now = Utc::now().timestamp();
    let locktime_days = Settings::get_cashu()
        .map(|c| c.escrow_locktime_days)
        .unwrap_or(15) as u64;
    // The floor counts from when the seller sent the lock, which may be well
    // before it reached the front of the line. The event loop already refused
    // stale events, so `created_at` cannot pull it back far.
    let sent_at = event.created_at.as_secs().min(now as u64);
    let min_locktime = sent_at.saturating_add(locktime_days.saturating_mul(SECONDS_PER_DAY));
    if let Err(e) = cashu_client
        .verify_escrow_token(&proof.token, p_b, p_s, p_m, expected_amount, min_locktime)
        .await
    {
        return Err(MostroCantDo(
            reject_failed_verification(ctx.cashu_mints().map(|v| &**v), &order_mint, e).await,
        ));
    }

    // 8. Atomically persist the escrow and advance the status in one write. A
    //    `false` return is classified by `classify_zero_row_cas`: a benign
    //    no-op returns `Ok(())` without notifying (idempotent; same shape as
    //    the `rows_affected() == 0` guard in `release_action`), while a race
    //    that left this submission's token unaccepted is rejected.
    let locked = update_order_cashu_escrow(
        pool,
        order.id,
        &order_mint,
        &proof.token,
        now,
        Status::WaitingPayment,
        Status::Active,
    )
    .await?;
    if !locked {
        classify_zero_row_cas(pool, order.id, &proof.token).await?;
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
        // The development override is on: with it off `dispatch_cashu` never
        // routes a lock (see `a_closed_entry_gate_spawns_no_lock`).
        let mut settings = test_settings();
        settings.cashu = Some(crate::config::types::CashuSettings {
            enabled: true,
            unsafe_allow_incomplete_trades: true,
            ..Default::default()
        });
        TestContextBuilder::new()
            .with_pool(Arc::new(pool.clone()))
            .with_settings(settings)
            .build()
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

    /// A token that parses (one proof, a random secret), so a lock gets past
    /// any check of the token's shape and reaches the mint round trip these
    /// tests are about. Its proof is not signed by any mint.
    fn parseable_token() -> String {
        use cdk::mint_url::MintUrl;
        use cdk::nuts::nut00::{Proof, Token};
        use cdk::nuts::nut01::PublicKey as CashuPublicKey;
        use cdk::nuts::nut02::Id;
        use cdk::nuts::CurrencyUnit;
        use cdk::secret::Secret;
        use cdk::Amount;
        use std::str::FromStr;
        let proof = Proof {
            keyset_id: Id::from_str("009a1f293253e41e").unwrap(),
            amount: Amount::from(1u64),
            secret: Secret::generate(),
            c: CashuPublicKey::from_str(
                "02698c4e2b5f9534cd0687d87513c759790cf829aa5739184a3e3735471fbda904",
            )
            .unwrap(),
            witness: None,
            dleq: None,
            p2pk_e: None,
        };
        Token::new(
            MintUrl::from_str("https://mint.example.com").unwrap(),
            vec![proof],
            None,
            CurrencyUnit::Sat,
        )
        .to_string()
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

    /// Like [`proof_on_mint`], with a token that parses, so the lock gets
    /// past any check of the token's shape and reaches the mint round trip.
    fn readable_proof_on_mint(
        mint: &str,
        buyer: PublicKey,
        seller: PublicKey,
        mostro: PublicKey,
    ) -> Payload {
        Payload::CashuLockProof(CashuLockProof::new(
            parseable_token(),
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

    /// Only a mint that does not answer is left alone for the cooldown. A
    /// structured answer from the mint (4xx) or a bad token never rests it:
    /// the seller controls what the mint is asked.
    #[test]
    fn only_a_mint_that_does_not_answer_is_left_alone() {
        use cdk::error::Error as Cdk;
        let client = |e: Cdk| CashuError::from(e);
        assert!(CashuError::MintConnection("timed out".into()).mint_is_not_answering());
        assert!(client(Cdk::Timeout).mint_is_not_answering());
        assert!(client(Cdk::HttpError(None, "connection reset".into())).mint_is_not_answering());
        assert!(client(Cdk::HttpError(Some(503), "down".into())).mint_is_not_answering());
        // A mint that answers with an error the seller's token can cause.
        assert!(!client(Cdk::UnknownErrorResponse("too many Ys".into())).mint_is_not_answering());
        assert!(!client(Cdk::HttpError(Some(400), "bad".into())).mint_is_not_answering());
        assert!(!client(Cdk::HttpError(Some(404), "gone".into())).mint_is_not_answering());
        // A mint asking us to slow down is not worth another round trip yet.
        assert!(client(Cdk::HttpError(Some(429), "slow".into())).mint_is_not_answering());
        assert!(!CashuError::Token("bad token".into()).mint_is_not_answering());
        assert!(!CashuError::Condition("bad shape".into()).mint_is_not_answering());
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

    /// `url` is refused by the cooldown itself. Any error would not do: nothing
    /// listens there, so a mint that is not resting fails too.
    async fn assert_resting(mints: &crate::cashu::mints::CashuMints, url: &str, why: &str) {
        let Err(refused) = mints.client_for(url).await else {
            panic!("{why}: the mint was served");
        };
        assert!(
            refused.to_string().contains("not trying again"),
            "{why}: {refused}"
        );
    }

    /// The seller can make the mint answer with an error (a token with too
    /// many proofs, say), so that answer rejects the token and leaves the mint
    /// available; only a mint that does not answer is put to rest.
    #[tokio::test]
    async fn a_mint_that_refuses_the_token_is_not_put_to_rest() {
        use cdk::error::Error as Cdk;
        let url = "http://127.0.0.1:1";
        let mints = crate::cashu::mints::CashuMints::new(false);
        mints.insert(crate::cashu::CashuClient::offline(url)).await;

        let refused = CashuError::Client(Cdk::UnknownErrorResponse("too many Ys".into()));
        let reason = reject_failed_verification(Some(&mints), url, refused).await;
        assert_eq!(reason, CantDoReason::InvalidCashuToken);
        // Still cached: the next seller does not wait.
        assert!(mints.client_for(url).await.is_ok());

        let server_error = CashuError::Client(Cdk::HttpError(Some(503), "down".into()));
        let reason = reject_failed_verification(Some(&mints), url, server_error).await;
        assert_eq!(reason, CantDoReason::CashuMintUnavailable);
        // Forgotten and cooling: the next seller is turned away at once.
        assert_resting(&mints, url, "a mint that did not answer must rest").await;
    }

    /// A bare 4xx status carries no Cashu `ErrorResponse`, so it is not the
    /// token's fault: the seller is told the mint is unavailable. The mint is
    /// put to rest only for a 429 asking us to slow down.
    #[tokio::test]
    async fn a_bare_http_status_from_the_mint_is_not_blamed_on_the_token() {
        use cdk::error::Error as Cdk;
        let url = "http://127.0.0.1:1";
        let mints = crate::cashu::mints::CashuMints::new(false);
        mints.insert(crate::cashu::CashuClient::offline(url)).await;

        let status = CashuError::Client(Cdk::HttpError(Some(404), "gone".into()));
        let reason = reject_failed_verification(Some(&mints), url, status).await;
        assert_eq!(reason, CantDoReason::CashuMintUnavailable);
        assert!(mints.client_for(url).await.is_ok());

        let rate_limited = CashuError::Client(Cdk::HttpError(Some(429), "slow".into()));
        let reason = reject_failed_verification(Some(&mints), url, rate_limited).await;
        assert_eq!(reason, CantDoReason::CashuMintUnavailable);
        assert_resting(&mints, url, "a rate-limited mint must rest").await;
    }

    /// A 200 whose body does not decode says nothing about the token: the
    /// seller is told the mint is unavailable.
    #[tokio::test]
    async fn an_undecodable_mint_answer_is_not_blamed_on_the_token() {
        let body = serde_json::from_str::<serde_json::Value>("<html>maintenance</html>")
            .expect_err("not JSON");
        let e = CashuError::Client(cdk::error::Error::SerdeJsonError(body));
        let reason = reject_failed_verification(None, "http://127.0.0.1:1", e).await;
        assert_eq!(reason, CantDoReason::CashuMintUnavailable);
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

    /// A mint that accepts the connection and never answers.
    async fn silent_mint() -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let held = tokio::spawn(async move {
            let mut sockets = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                sockets.push(socket);
            }
        });
        (url, held)
    }

    /// The Cashu event loop handles one message at a time, so a lock that
    /// waits on a mint holds up every other message. Dispatching an
    /// `AddCashuEscrow` for an order on a silent mint must hand control back
    /// at once instead of waiting out the mint's timeout.
    #[tokio::test]
    async fn a_silent_mint_does_not_hold_up_the_message_loop() {
        let (mint, held) = silent_mint().await;
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool)
            .with_cashu_mints(Arc::new(crate::cashu::mints::CashuMints::new(false)));
        let (order, seller, buyer, my_keys) = order_on_mint(&pool, Some(&mint)).await;
        let proof = readable_proof_on_mint(&mint, buyer, seller, my_keys.public_key());
        let msg = lock_message(order.id, Some(proof));

        let dispatched = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            crate::app::dispatch_cashu(
                &Action::AddCashuEscrow,
                msg,
                &unwrapped_from(seller),
                &my_keys,
                &ctx,
            ),
        )
        .await;
        held.abort();
        assert!(
            dispatched.is_ok(),
            "dispatching a lock must not wait for the mint to answer"
        );
    }

    /// With the entry gate closed (`unsafe_allow_incomplete_trades` off) a
    /// lock is refused in the loop with `InvalidAction`: no task is spawned
    /// and no place in the line is taken, whatever the order's state.
    #[tokio::test]
    async fn a_closed_entry_gate_spawns_no_lock() {
        let pool = create_test_pool().await;
        let mut settings = test_settings();
        settings.cashu = Some(crate::config::types::CashuSettings {
            enabled: true,
            unsafe_allow_incomplete_trades: false,
            ..Default::default()
        });
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool.clone()))
            .with_settings(settings)
            .build();
        let (order, seller, buyer, my_keys) =
            order_on_mint(&pool, Some("http://127.0.0.1:1")).await;
        let proof = forged_proof_on_mint(
            "http://127.0.0.1:1",
            order.amount as u64,
            buyer,
            seller,
            my_keys.public_key(),
        );
        let refused = crate::app::dispatch_cashu(
            &Action::AddCashuEscrow,
            lock_message(order.id, Some(proof)),
            &unwrapped_from(seller),
            &my_keys,
            &ctx,
        )
        .await
        .expect_err("a closed gate must refuse the lock");
        assert!(matches!(
            refused.downcast_ref::<MostroError>(),
            Some(MostroError::MostroCantDo(CantDoReason::InvalidAction))
        ));
    }

    /// The seller's rejection is sent by the task that ran the lock, and a
    /// lock waits for a free slot when every slot is busy: it neither blocks
    /// the loop nor gets lost.
    #[tokio::test]
    async fn a_lock_waits_for_a_free_slot_and_still_reports_its_failure() {
        let pool = create_test_pool().await;
        // A connected mint where nothing listens: the lock needs a slot to
        // find that out.
        let mint = "http://127.0.0.1:1";
        let mints = Arc::new(crate::cashu::mints::CashuMints::new(false));
        mints.insert(crate::cashu::CashuClient::offline(mint)).await;
        let ctx = build_ctx(&pool).with_cashu_mints(mints);
        let (order, seller, buyer, my_keys) = order_on_mint(&pool, Some(mint)).await;
        let proof = forged_proof_on_mint(
            mint,
            order.amount as u64,
            buyer,
            seller,
            my_keys.public_key(),
        );
        let msg = lock_message(order.id, Some(proof));
        let reasons = || async {
            crate::config::MESSAGE_QUEUES
                .queue_order_cantdo
                .read()
                .await
                .iter()
                .filter(|(_, to)| *to == seller)
                .filter_map(|(m, _)| match &m.get_inner_message_kind().payload {
                    Some(Payload::CantDo(Some(r))) => Some(r.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        // A gate of its own: taking every slot of the shared `ESCROW_LOCKS`
        // would stall any other test that goes through it.
        let gate: &'static crate::app::EscrowLockGate =
            Box::leak(Box::new(crate::app::EscrowLockGate::new(16, 64)));
        // Every slot busy: the spawn still returns, and nothing is sent yet.
        let busy = gate.acquire_all_slots_for_test().await;
        crate::app::spawn_escrow_lock(gate, &ctx, msg, &unwrapped_from(seller), &my_keys)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            reasons().await.is_empty(),
            "no slot free: the lock must wait"
        );

        // A slot frees up: the lock runs and the seller hears why it failed.
        drop(busy);
        let mut heard = Vec::new();
        for _ in 0..50 {
            heard = reasons().await;
            if !heard.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(heard, vec![CantDoReason::CashuMintUnavailable]);
    }

    /// The line of locks has a size: past `max_pending` running or waiting
    /// locks a new one is refused at once with `TooManyRequests`, and a place
    /// frees up when a lock ends.
    #[tokio::test]
    async fn locks_past_the_pending_limit_are_refused_at_once() {
        let gate: &'static crate::app::EscrowLockGate =
            Box::leak(Box::new(crate::app::EscrowLockGate::new(1, 2)));
        let (mint, held) = silent_mint().await;
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool)
            .with_cashu_mints(Arc::new(crate::cashu::mints::CashuMints::new(false)));
        let mut locks = Vec::new();
        for _ in 0..3 {
            let (order, seller, buyer, my_keys) = order_on_mint(&pool, Some(&mint)).await;
            let proof = readable_proof_on_mint(&mint, buyer, seller, my_keys.public_key());
            locks.push((
                lock_message(order.id, Some(proof)),
                unwrapped_from(seller),
                my_keys,
            ));
        }
        let send = |n: usize| {
            let (msg, event, my_keys) = &locks[n];
            crate::app::spawn_escrow_lock(gate, &ctx, msg.clone(), event, my_keys)
        };

        send(0).await.expect("first lock takes a place");
        send(1).await.expect("second lock takes the last place");
        let refused = send(2).await.expect_err("a third lock has no place");
        assert!(matches!(
            refused.downcast_ref::<MostroError>(),
            Some(MostroCantDo(CantDoReason::TooManyRequests))
        ));
        held.abort();
    }

    /// One mint server cannot fill the line: past half of it, its locks are
    /// refused while another server's still get a place.
    #[test]
    fn one_mint_server_cannot_fill_the_line() {
        let gate: &'static crate::app::EscrowLockGate =
            Box::leak(Box::new(crate::app::EscrowLockGate::new(16, 64)));
        let enter = |server: &str| gate.enter(uuid::Uuid::new_v4(), server.to_string());
        let mut places = Vec::new();
        for _ in 0..32 {
            places.push(enter("slow.example.com").expect("a place for the slow mint"));
        }
        assert!(
            enter("slow.example.com").is_none(),
            "one server takes at most half of the line"
        );
        assert!(enter("good.example.com").is_some(), "others still get in");
    }

    /// Another port is another server: a port that hangs must not take the
    /// turns of a mint on the same host. Paths still share them.
    #[test]
    fn another_port_is_another_mint_server() {
        let server = |url| crate::app::mint_server(Some(url));
        assert_ne!(
            server("https://mint.example.com:8443"),
            server("https://mint.example.com")
        );
        assert_eq!(
            server("https://mint.example.com/a"),
            server("https://mint.example.com:443/b")
        );
    }

    /// A mint that is already cached, so a lock goes straight to its keys, and
    /// then never answers. Counts the connections it holds open.
    async fn cached_silent_mint(
        mints: &crate::cashu::mints::CashuMints,
        paths: &[&str],
    ) -> (
        Vec<String>,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let held = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = held.clone();
        let server = tokio::spawn(async move {
            let mut sockets = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                sockets.push(socket);
            }
        });
        let urls: Vec<String> = paths.iter().map(|path| format!("{base}{path}")).collect();
        for url in &urls {
            mints.insert(crate::cashu::CashuClient::offline(url)).await;
        }
        (urls, held, server)
    }

    /// A lock proof that passes every offline check: the right 2-of-3
    /// condition and amount, with no mint signature behind it.
    fn forged_proof_on_mint(
        mint: &str,
        amount: u64,
        buyer: PublicKey,
        seller: PublicKey,
        mostro: PublicKey,
    ) -> Payload {
        forged_proof_with_locktime(mint, amount, buyer, seller, mostro, 4_000_000_000)
    }

    fn forged_proof_with_locktime(
        mint: &str,
        amount: u64,
        buyer: PublicKey,
        seller: PublicKey,
        mostro: PublicKey,
        locktime: u64,
    ) -> Payload {
        use cdk::mint_url::MintUrl;
        use cdk::nuts::nut00::{Proof, Token};
        use cdk::nuts::nut01::PublicKey as CashuPublicKey;
        use cdk::nuts::nut02::Id;
        use cdk::nuts::nut10::{Conditions, Secret as Nut10Secret};
        use cdk::nuts::{CurrencyUnit, SigFlag, SpendingConditions};
        use std::str::FromStr;

        let key = |k: PublicKey| cashu_pubkey_from_xonly_hex(&k.to_string()).unwrap();
        let conditions = Conditions::new(
            Some(locktime),
            Some(vec![key(seller), key(mostro)]),
            Some(vec![key(seller)]),
            Some(2),
            Some(SigFlag::SigInputs),
            Some(1),
        )
        .unwrap();
        let secret: Nut10Secret = SpendingConditions::new_p2pk(key(buyer), Some(conditions)).into();
        let proof = Proof {
            keyset_id: Id::from_str("009a1f293253e41e").unwrap(),
            amount: cdk::Amount::from(amount),
            secret: secret.try_into().unwrap(),
            c: CashuPublicKey::from_str(
                "02698c4e2b5f9534cd0687d87513c759790cf829aa5739184a3e3735471fbda904",
            )
            .unwrap(),
            witness: None,
            dleq: None,
            p2pk_e: None,
        };
        let token = Token::new(
            MintUrl::from_str(mint).unwrap(),
            vec![proof],
            None,
            CurrencyUnit::Sat,
        )
        .to_string();
        Payload::CashuLockProof(CashuLockProof::new(
            token,
            mint.to_string(),
            buyer.to_string(),
            seller.to_string(),
            mostro.to_string(),
        ))
    }

    /// A place in the line is only for the order's seller: anyone else is
    /// refused by the loop, before the lock takes room from real ones.
    #[tokio::test]
    async fn a_stranger_gets_no_place_in_the_line() {
        let (mint, held) = silent_mint().await;
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool)
            .with_cashu_mints(Arc::new(crate::cashu::mints::CashuMints::new(false)));
        let (order, seller, buyer, my_keys) = order_on_mint(&pool, Some(&mint)).await;
        let msg = lock_message(
            order.id,
            Some(readable_proof_on_mint(
                &mint,
                buyer,
                seller,
                my_keys.public_key(),
            )),
        );

        let dispatched = crate::app::dispatch_cashu(
            &Action::AddCashuEscrow,
            msg,
            &unwrapped_from(Keys::generate().public_key()),
            &my_keys,
            &ctx,
        )
        .await;
        held.abort();
        let refused = dispatched.expect_err("a stranger's lock must not be queued");
        assert!(matches!(
            refused.downcast_ref::<MostroError>(),
            Some(MostroCantDo(CantDoReason::InvalidPeer))
        ));
    }

    /// One order has one lock in flight: repeating it takes no more room.
    #[tokio::test]
    async fn a_second_lock_for_the_same_order_is_refused_while_the_first_runs() {
        let (mint, held) = silent_mint().await;
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool)
            .with_cashu_mints(Arc::new(crate::cashu::mints::CashuMints::new(false)));
        let (order, seller, buyer, my_keys) = order_on_mint(&pool, Some(&mint)).await;
        let msg = lock_message(
            order.id,
            Some(readable_proof_on_mint(
                &mint,
                buyer,
                seller,
                my_keys.public_key(),
            )),
        );
        let event = unwrapped_from(seller);
        let send = || {
            crate::app::dispatch_cashu(&Action::AddCashuEscrow, msg.clone(), &event, &my_keys, &ctx)
        };

        send().await.expect("the first lock is queued");
        let second = send().await;
        held.abort();
        let refused = second.expect_err("the order already has a lock in flight");
        assert!(matches!(
            refused.downcast_ref::<MostroError>(),
            Some(MostroCantDo(CantDoReason::TooManyRequests))
        ));
    }

    /// A cached mint that goes silent holds a few slots, not all of them,
    /// however many orders name it and whatever path they spell it with.
    #[tokio::test]
    async fn one_mint_server_holds_only_a_few_slots() {
        use std::sync::atomic::Ordering::SeqCst;
        let pool = create_test_pool().await;
        let mints = Arc::new(crate::cashu::mints::CashuMints::new(false));
        let (urls, held, server) =
            cached_silent_mint(&mints, &["/a", "/b", "/c", "/d", "/e", "/f"]).await;
        let ctx = build_ctx(&pool).with_cashu_mints(mints);
        for url in &urls {
            let (order, seller, buyer, my_keys) = order_on_mint(&pool, Some(url)).await;
            let proof = forged_proof_on_mint(
                url,
                order.amount as u64,
                buyer,
                seller,
                my_keys.public_key(),
            );
            crate::app::dispatch_cashu(
                &Action::AddCashuEscrow,
                lock_message(order.id, Some(proof)),
                &unwrapped_from(seller),
                &my_keys,
                &ctx,
            )
            .await
            .expect("each order's lock is queued");
        }

        for _ in 0..50 {
            if held.load(SeqCst) >= 4 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        server.abort();
        assert_eq!(
            held.load(SeqCst),
            4,
            "locks running against one mint server"
        );
    }

    /// A replay only re-sends the notifications of a committed lock and never
    /// talks to a mint, so a full line does not hold it back.
    #[tokio::test]
    async fn a_replay_does_not_wait_in_the_line() {
        let gate: &'static crate::app::EscrowLockGate =
            Box::leak(Box::new(crate::app::EscrowLockGate::new(1, 0)));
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
        let msg = lock_message(
            order.id,
            Some(lock_proof(
                "cashuAlockedtoken",
                buyer,
                seller,
                my_keys.public_key(),
            )),
        );

        crate::app::spawn_escrow_lock(gate, &ctx, msg, &unwrapped_from(seller), &my_keys)
            .await
            .expect("a replay needs no place in the line");
    }

    /// The keys request carries nothing of the seller's, so a refusal of it is
    /// the mint's problem, whatever shape it takes: the token is not blamed.
    #[tokio::test]
    async fn a_refused_keys_request_is_not_blamed_on_the_token() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0u8; 2048];
                let _ = socket.read(&mut request).await;
                let body = r#"{"code":30001,"detail":"auth required"}"#;
                let answer = format!(
                    "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(answer.as_bytes()).await;
            }
        });
        let pool = create_test_pool().await;
        let mints = Arc::new(crate::cashu::mints::CashuMints::new(false));
        mints
            .insert(crate::cashu::CashuClient::offline(&mint))
            .await;
        let ctx = build_ctx(&pool).with_cashu_mints(mints);
        let (order, seller, buyer, my_keys) = order_on_mint(&pool, Some(&mint)).await;
        let proof = forged_proof_on_mint(
            &mint,
            order.amount as u64,
            buyer,
            seller,
            my_keys.public_key(),
        );

        let result = add_cashu_escrow_action(
            &ctx,
            lock_message(order.id, Some(proof)),
            &unwrapped_from(seller),
            &my_keys,
        )
        .await;
        server.abort();
        assert!(
            matches!(
                result,
                Err(MostroCantDo(CantDoReason::CashuMintUnavailable))
            ),
            "{result:?}"
        );
    }

    /// The locktime floor counts from when the seller sent the lock, so time
    /// spent waiting in the line does not turn a good token into a short one.
    #[tokio::test]
    async fn waiting_in_the_line_does_not_shorten_a_locktime() {
        let pool = create_test_pool().await;
        // Nothing listens on port 1: reaching the mint means the floor passed.
        let mint = "http://127.0.0.1:1";
        let mints = Arc::new(crate::cashu::mints::CashuMints::new(false));
        mints.insert(crate::cashu::CashuClient::offline(mint)).await;
        let ctx = build_ctx(&pool).with_cashu_mints(mints);
        let (order, seller, buyer, my_keys) = order_on_mint(&pool, Some(mint)).await;
        let sent = Timestamp::now().as_secs() - 120;
        let proof = forged_proof_with_locktime(
            mint,
            order.amount as u64,
            buyer,
            seller,
            my_keys.public_key(),
            sent + 15 * SECONDS_PER_DAY + 30,
        );
        let event = UnwrappedMessage {
            created_at: Timestamp::from_secs(sent),
            ..unwrapped_from(seller)
        };

        let result =
            add_cashu_escrow_action(&ctx, lock_message(order.id, Some(proof)), &event, &my_keys)
                .await;
        assert!(
            matches!(
                result,
                Err(MostroCantDo(CantDoReason::CashuMintUnavailable))
            ),
            "{result:?}"
        );
    }

    /// A lock on a mint that is still being connected holds no slot: with a
    /// single one, a lock on a connected mint runs meanwhile.
    #[tokio::test]
    async fn a_lock_waiting_for_a_connection_holds_no_slot() {
        let gate: &'static crate::app::EscrowLockGate =
            Box::leak(Box::new(crate::app::EscrowLockGate::new(1, 8)));
        let (silent, held) = silent_mint().await;
        // Nothing listens on port 1: a lock that runs is answered at once.
        let cached = "http://127.0.0.1:1";
        let pool = create_test_pool().await;
        let mints = Arc::new(crate::cashu::mints::CashuMints::new(false));
        mints
            .insert(crate::cashu::CashuClient::offline(cached))
            .await;
        let ctx = build_ctx(&pool).with_cashu_mints(mints);

        let (order, seller, buyer, my_keys) = order_on_mint(&pool, Some(&silent)).await;
        let proof = readable_proof_on_mint(&silent, buyer, seller, my_keys.public_key());
        crate::app::spawn_escrow_lock(
            gate,
            &ctx,
            lock_message(order.id, Some(proof)),
            &unwrapped_from(seller),
            &my_keys,
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let (order, seller, buyer, my_keys) = order_on_mint(&pool, Some(cached)).await;
        let proof = forged_proof_on_mint(
            cached,
            order.amount as u64,
            buyer,
            seller,
            my_keys.public_key(),
        );
        crate::app::spawn_escrow_lock(
            gate,
            &ctx,
            lock_message(order.id, Some(proof)),
            &unwrapped_from(seller),
            &my_keys,
        )
        .await
        .unwrap();

        let mut answered = false;
        for _ in 0..20 {
            answered = crate::config::MESSAGE_QUEUES
                .queue_order_cantdo
                .read()
                .await
                .iter()
                .any(|(_, to)| *to == seller);
            if answered {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        held.abort();
        assert!(answered, "the only slot was held by a connection");
    }

    /// Whether anything was sent to `to` as a `CantDo` within two seconds.
    async fn hears_a_refusal(to: PublicKey) -> bool {
        for _ in 0..20 {
            let queue = crate::config::MESSAGE_QUEUES
                .queue_order_cantdo
                .read()
                .await;
            if queue.iter().any(|(_, pk)| *pk == to) {
                return true;
            }
            drop(queue);
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        false
    }

    /// The connection made ahead of the slot is the one the lock uses: with no
    /// room to cache it, the mint is still connected only once.
    #[tokio::test]
    async fn a_lock_does_not_connect_its_mint_twice() {
        let gate: &'static crate::app::EscrowLockGate =
            Box::leak(Box::new(crate::app::EscrowLockGate::new(1, 1)));
        let (mint, accepted) =
            crate::cashu::mints::tests::slow_mint(std::time::Duration::ZERO, true).await;
        let pool = create_test_pool().await;
        let mints = Arc::new(crate::cashu::mints::CashuMints::new(false));
        crate::cashu::mints::tests::fill_cache(&mints).await;
        let ctx = build_ctx(&pool).with_cashu_mints(mints);
        let (order, seller, buyer, my_keys) = order_on_mint(&pool, Some(&mint)).await;
        let proof = forged_proof_on_mint(
            &mint,
            order.amount as u64,
            buyer,
            seller,
            my_keys.public_key(),
        );
        crate::app::spawn_escrow_lock(
            gate,
            &ctx,
            lock_message(order.id, Some(proof)),
            &unwrapped_from(seller),
            &my_keys,
        )
        .await
        .unwrap();
        assert!(hears_a_refusal(seller).await);
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "info, keysets and keys"
        );
    }

    /// A mint that could not be connected needs no slot to say so: the seller
    /// hears it, and the place frees up, while every slot is busy.
    #[tokio::test]
    async fn a_failed_connection_is_reported_without_a_slot() {
        let gate: &'static crate::app::EscrowLockGate =
            Box::leak(Box::new(crate::app::EscrowLockGate::new(1, 1)));
        let busy = gate.acquire_all_slots_for_test().await;
        // Nothing listens on port 1: the connection is refused at once.
        let mint = "http://127.0.0.1:1";
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool)
            .with_cashu_mints(Arc::new(crate::cashu::mints::CashuMints::new(false)));
        let (order, seller, buyer, my_keys) = order_on_mint(&pool, Some(mint)).await;
        let proof = readable_proof_on_mint(mint, buyer, seller, my_keys.public_key());
        crate::app::spawn_escrow_lock(
            gate,
            &ctx,
            lock_message(order.id, Some(proof)),
            &unwrapped_from(seller),
            &my_keys,
        )
        .await
        .unwrap();
        assert!(
            hears_a_refusal(seller).await,
            "the report waited for a slot"
        );
        drop(busy);
    }

    /// A lock the offline checks refuse never reaches a mint.
    #[tokio::test]
    async fn a_lock_refused_offline_does_not_connect_its_mint() {
        let gate: &'static crate::app::EscrowLockGate =
            Box::leak(Box::new(crate::app::EscrowLockGate::new(1, 1)));
        let (mint, accepted) =
            crate::cashu::mints::tests::slow_mint(std::time::Duration::ZERO, true).await;
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool)
            .with_cashu_mints(Arc::new(crate::cashu::mints::CashuMints::new(false)));
        let (order, seller, buyer, my_keys) = order_on_mint(&pool, Some(&mint)).await;
        let proof = readable_proof_on_mint(
            "https://another.example.com",
            buyer,
            seller,
            my_keys.public_key(),
        );
        crate::app::spawn_escrow_lock(
            gate,
            &ctx,
            lock_message(order.id, Some(proof)),
            &unwrapped_from(seller),
            &my_keys,
        )
        .await
        .unwrap();
        assert!(hears_a_refusal(seller).await);
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// A mint that asks the node to authenticate refuses the node, not the
    /// seller's token.
    #[tokio::test]
    async fn a_mint_asking_for_authentication_does_not_blame_the_token() {
        use cdk::error::Error as Cdk;
        for refusal in [
            Cdk::ClearAuthRequired,
            Cdk::ClearAuthFailed,
            Cdk::BlindAuthRequired,
            Cdk::BlindAuthFailed,
            Cdk::InsufficientBlindAuthTokens,
        ] {
            let name = format!("{refusal:?}");
            let reason =
                reject_failed_verification(None, "http://127.0.0.1:1", CashuError::from(refusal))
                    .await;
            assert_eq!(reason, CantDoReason::CashuMintUnavailable, "{name}");
        }
    }

    /// A place in the line frees up as soon as its lock ends.
    #[test]
    fn a_place_in_the_line_frees_up_when_its_lock_ends() {
        let gate: &'static crate::app::EscrowLockGate =
            Box::leak(Box::new(crate::app::EscrowLockGate::new(1, 1)));
        let enter = |order| gate.enter(order, "mint.example.com".to_string());
        let order = uuid::Uuid::new_v4();
        let place = enter(order).expect("the only place");
        assert!(
            enter(uuid::Uuid::new_v4()).is_none(),
            "no second place while one is held"
        );
        drop(place);
        assert!(enter(order).is_some(), "the place is free again");
        assert!(
            gate.line().servers.is_empty(),
            "no server outlives its locks"
        );
    }
}
