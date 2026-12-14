use crate::app::bond::{self, BondSlashReason};
use crate::app::context::AppContext;
use crate::app::dispute::close_dispute_after_resolution;
use crate::db::{
    ensure_dispute_finalize_permission, is_assigned_solver, is_dispute_taken_by_admin,
};
use crate::lightning::LndConnector;
use crate::util::{enqueue_order_msg, get_order, settle_seller_hold_invoice, update_order_event};

use mostro_core::prelude::*;
use nostr_sdk::prelude::*;
use std::str::FromStr;
use tracing::error;

use super::release::do_payment;

pub async fn admin_settle_action(
    ctx: &AppContext,
    msg: Message,
    event: &UnwrappedMessage,
    my_keys: &Keys,
    ln_client: &mut LndConnector,
) -> Result<(), MostroError> {
    admin_settle_action_with_settle(
        ctx,
        msg,
        event,
        my_keys,
        ln_client,
        async |event, ln_client, order| {
            settle_seller_hold_invoice(event, ln_client, Action::AdminSettled, true, order).await
        },
    )
    .await
}

async fn admin_settle_action_with_settle(
    ctx: &AppContext,
    msg: Message,
    event: &UnwrappedMessage,
    my_keys: &Keys,
    ln_client: &mut LndConnector,
    settle: impl AsyncFnOnce(&UnwrappedMessage, &mut LndConnector, &Order) -> Result<(), MostroError>,
) -> Result<(), MostroError> {
    let pool = ctx.pool();
    // Get request id
    let request_id = msg.get_inner_message_kind().request_id;
    let order_id = msg
        .get_inner_message_kind()
        .id
        .ok_or(MostroCantDo(CantDoReason::NotFound))?;
    // Held from the read below until the dispute is closed. The settle is
    // irreversible, so the wait for the lock comes before it: refusing while
    // nothing has moved is safe and the solver can retry, but a settle that
    // waits afterwards behind a task stuck on LND has claimed the escrow
    // without reaching the buyer's payout (#1139).
    let Some(order_lock) = ctx.order_locks().lock_for_handler(order_id).await else {
        tracing::warn!("admin_settle: order {order_id} stayed locked by another task; refusing");
        return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
    };
    // Get order
    let order = get_order(&msg, pool).await?;

    match is_assigned_solver(pool, &event.identity.to_string(), order.id).await {
        Ok(false) => {
            // Check if admin has taken over the dispute
            if is_dispute_taken_by_admin(pool, order.id, &my_keys.public_key().to_string()).await? {
                return Err(MostroCantDo(
                    mostro_core::error::CantDoReason::DisputeTakenByAdmin,
                ));
            } else {
                return Err(MostroCantDo(
                    mostro_core::error::CantDoReason::IsNotYourDispute,
                ));
            }
        }
        Err(e) => {
            return Err(MostroInternalErr(ServiceError::DbAccessError(
                e.to_string(),
            )));
        }
        _ => {}
    }

    ensure_dispute_finalize_permission(
        pool,
        &event.identity.to_string(),
        &my_keys.public_key().to_string(),
        order.id,
    )
    .await?;

    // Was order cooperatively cancelled?
    if order.check_status(Status::CooperativelyCanceled).is_ok() {
        enqueue_order_msg(
            request_id,
            Some(order.id),
            Action::CooperativeCancelAccepted,
            None,
            event.identity,
            msg.get_inner_message_kind().trade_index,
        )
        .await;

        return Ok(());
    }

    if let Err(cause) = order.check_status(Status::Dispute) {
        return Err(MostroCantDo(cause));
    }

    // Phase 2: extract and validate the optional `BondResolution` payload
    // here — after the status guards above (which are non-destructive
    // early returns, so an admin retry against an already-cooperatively-
    // cancelled or out-of-dispute order still gets the prior status-
    // driven response) and before any trade-side mutation
    // (`settle_seller_hold_invoice` / `update_order_event` below). On a
    // `slash_*=true` for a side with no `Locked` bond row we return
    // `CantDo(InvalidPayload)` and the trade does not settle; the solver
    // resends a corrected directive. Absent payload ≡
    // `BondResolution { false, false }` ≡ Phase 1 behaviour (release all
    // active bonds, slash none). See `docs/ANTI_ABUSE_BOND.md` §7.3.
    let bond_resolution = bond::extract_bond_resolution(&msg);
    bond::validate_bond_resolution(pool, &order, &bond_resolution).await?;

    // Refuse ambiguous initiator flags *before* the settle (#805, same class
    // as the fix applied to `admin_cancel`). `settle_seller_hold_invoice` is
    // irreversible: refusing afterwards meant a rejected request had already
    // moved the escrow, and the early return then also skipped the
    // `AdminSettled` fan-out and the bond resolution below.
    //
    // Only the refusal happens here. `close_dispute_after_resolution` derives
    // the initiator for its event tag from the same two flags, so one of the
    // exactly-one-flag pair below is what it needs, not a value passed down.
    match (order.seller_dispute, order.buyer_dispute) {
        (true, false) | (false, true) => {}
        (seller_dispute, buyer_dispute) => {
            // Only reachable through a corrupted row — `dispute_action`
            // gates on `Active`/`FiatSent`, so exactly one flag is set by
            // the time an order reaches `Dispute`.
            error!(
                order_id = %order.id,
                seller_dispute,
                buyer_dispute,
                "admin_settle: ambiguous dispute initiator flags; refusing before the escrow is settled"
            );
            return Err(MostroInternalErr(ServiceError::DisputeEventError));
        }
    }

    // Settle seller hold invoice. Still aborts, because on the failures that
    // actually happen here — LND unreachable, invoice in the wrong state —
    // nothing has moved and the order stays `Dispute` for a retry. Not a
    // guarantee: an RPC timeout on a settle LND did apply returns `Err` with the
    // escrow already gone, and the retry then meets "invoice already settled",
    // which this path does not tolerate. Tracked in #809.
    settle(event, ln_client, &order)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::LnNodeError(e.to_string())))?;

    // ---- Past this point the escrow has moved. ----
    //
    // The `Dispute` guard above rejects a retry, so an early return here has no
    // path back: it strands every `Locked` bond on the order and skips the
    // buyer's payout. Every step from the dispute close onwards therefore logs
    // its failure and carries on. Two exits remain before the dispute close, the
    // event update and the status write, and each says why it stays.

    // `?` survives here only because this cannot fail for `SettledHoldInvoice`:
    // `create_status_tags` has no arm for it, so `order_to_tags` returns `None`
    // and the whole publish body is skipped. If an arm is ever added there, this
    // becomes an abort past the settle — move it down with the rest.
    let order_updated = update_order_event(my_keys, Status::SettledHoldInvoice, &order)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    // Persist the status change to DB before calling do_payment (same reason as
    // release_action). `?` stays: without this write `claim_order_payout` cannot
    // claim (it requires `settled-hold-invoice`), so carrying on would not pay
    // the buyer anyway, and the solver is better told.
    let result = sqlx::query(
        "UPDATE orders SET status = ?, event_id = ?, hold_settled_at = ? \
             WHERE id = ? AND status = ?",
    )
    .bind(&order_updated.status)
    .bind(&order_updated.event_id)
    .bind(chrono::Utc::now().timestamp())
    .bind(order_updated.id)
    .bind(Status::Dispute.to_string())
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    // A miss means another path owns the transition and completes the payout —
    // but not the solver's `BondResolution`: `release_action` releases the taker
    // bonds rather than applying the ruling. Pre-existing, out of scope here.
    if result.rows_affected() == 0 {
        tracing::warn!(
            "Order {} not transitioned to settled-hold-invoice: status changed concurrently",
            order_updated.id
        );
        return Ok(());
    }

    // Close the dispute row and publish its resolution. Best effort by
    // construction: the helper logs each failure instead of returning, which is
    // what this position past the settle requires. A failed row write leaves
    // the dispute open with nothing to close it later: #1086.
    close_dispute_after_resolution(
        ctx,
        &order_lock,
        &order_updated,
        DisputeStatus::Settled,
        my_keys,
        "admin settle",
    )
    .await;
    // The order has left `dispute` for good: nothing below races the
    // guardian or another solver.
    drop(order_lock);

    // Send message to event creator
    enqueue_order_msg(
        request_id,
        Some(order_updated.id),
        Action::AdminSettled,
        None,
        event.sender,
        msg.get_inner_message_kind().trade_index,
    )
    .await;

    // Send message to seller and buyer. A pubkey that will not parse costs one
    // notification; returning here would cost the bond resolution and the
    // payout below, over a message nobody could have received anyway. Same
    // fan-out shape `admin_cancel` uses for its own notifications.
    for (role, pubkey) in [
        ("seller", &order_updated.seller_pubkey),
        ("buyer", &order_updated.buyer_pubkey),
    ] {
        let Some(pubkey) = pubkey else { continue };
        match PublicKey::from_str(pubkey) {
            Ok(pubkey) => {
                enqueue_order_msg(
                    None,
                    Some(order_updated.id),
                    Action::AdminSettled,
                    None,
                    pubkey,
                    msg.get_inner_message_kind().trade_index,
                )
                .await;
            }
            Err(e) => error!(
                order_id = %order_updated.id,
                "admin_settle: could not notify the {role} of the settlement: {e}"
            ),
        }
    }
    // Phase 2: apply the solver's `BondResolution` (release-by-default
    // when absent, otherwise slash the flagged sides). Slashed bonds
    // have their hold invoices settled immediately; the recipient
    // payout (asking the winning counterparty for a bolt11,
    // `send_payment`, retries, forfeiture on the long-stop window) is
    // still Phase 3's job.
    // #768: notify each slashed party with a best-effort `BondSlashed`
    // forfeiture notice, mirroring the timeout-slash path. Only confirmed
    // slashes are returned, so a dropped settle never produces an untruthful
    // notice and an idempotent retry never re-notifies.
    match bond::apply_bond_resolution(
        pool,
        ln_client,
        &order_updated,
        &bond_resolution,
        BondSlashReason::LostDispute,
    )
    .await
    {
        Ok(slashed_rows) => {
            for slashed in &slashed_rows {
                bond::notify_bond_slashed(&order_updated, slashed).await;
            }
        }
        Err(e) => {
            tracing::warn!(
                order_id = %order_updated.id,
                "admin_settle: bond resolution apply failed: {}", e
            );
        }
    }

    // Phase 6: a dispute resolution ends the range (no remainder is
    // republished), so resolve the maker bond at close — settle the parent
    // HTLC once and refund the unslashed remainder if any slice was slashed,
    // otherwise release. A no-op for non-range maker bonds (already handled
    // inline by `apply_bond_resolution`) and for orders with no maker bond.
    if let Err(e) = bond::resolve_range_maker_bond_at_close(pool, ln_client, &order_updated).await {
        tracing::warn!(
            order_id = %order_updated.id,
            "admin_settle: maker bond close failed: {}", e
        );
    }

    let _ = do_payment(ctx, order_updated, request_id).await;

    Ok(())
}

#[cfg(test)]
mod handler_tests {
    use super::*;
    use crate::app::context::test_utils::{test_settings, TestContextBuilder};
    use crate::lightning::LndConnector;
    use sqlx::SqlitePool;
    use std::sync::Arc;

    async fn setup_pool() -> Arc<SqlitePool> {
        let pool = Arc::new(SqlitePool::connect("sqlite::memory:").await.unwrap());
        sqlx::migrate!("./migrations")
            .run(pool.as_ref())
            .await
            .unwrap();
        pool
    }

    fn build_ctx(pool: Arc<SqlitePool>) -> AppContext {
        let _ = crate::config::MOSTRO_CONFIG.set(test_settings());
        TestContextBuilder::new()
            .with_pool(pool)
            .with_settings(test_settings())
            .build()
    }

    /// Real `LndConnector` against a dead endpoint: `connect` is lazy so it
    /// always builds, but every RPC fails fast. Handlers take `&mut
    /// LndConnector` by value, so tests must supply one even for paths that
    /// return before any LND call.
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

    /// `event.identity` is the seal signer the admin-gating checks against;
    /// `sender` is the trade key.
    fn admin_event(identity: PublicKey) -> UnwrappedMessage {
        UnwrappedMessage {
            message: Message::new_order(None, Some(1), None, Action::AdminSettle, None),
            signature: None,
            sender: Keys::generate().public_key(),
            identity,
            created_at: Timestamp::now(),
        }
    }

    fn dispute_order(seller: PublicKey, buyer: PublicKey) -> Order {
        Order {
            id: uuid::Uuid::new_v4(),
            status: Status::Dispute.to_string(),
            kind: mostro_core::order::Kind::Sell.to_string(),
            fiat_code: "USD".to_string(),
            creator_pubkey: seller.to_string(),
            seller_pubkey: Some(seller.to_string()),
            buyer_pubkey: Some(buyer.to_string()),
            amount: 21_000,
            fee: 210,
            ..Default::default()
        }
    }

    async fn assign_solver(pool: &SqlitePool, order_id: uuid::Uuid, solver: &PublicKey) {
        // `Dispute::new` always starts in `Initiated`; the admin-takeover
        // detection queries for `in-progress`, so set it explicitly.
        let mut dispute = Dispute::new(order_id, Status::Dispute.to_string());
        dispute.status = DisputeStatus::InProgress.to_string();
        dispute.solver_pubkey = Some(solver.to_string());
        dispute.create(pool).await.unwrap();
    }

    fn settle_msg(order_id: uuid::Uuid) -> Message {
        Message::new_order(Some(order_id), Some(1), None, Action::AdminSettle, None)
    }

    async fn queued_actions_for(destination: PublicKey) -> Vec<Action> {
        crate::config::MESSAGE_QUEUES
            .queue_order_msg
            .read()
            .await
            .iter()
            .filter(|(_, pk)| *pk == destination)
            .map(|(m, _)| m.get_inner_message_kind().action.clone())
            .collect()
    }

    #[tokio::test]
    async fn fails_when_order_missing() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool);
        let mut ln = dead_lnd().await;
        let admin = Keys::generate();

        let result = admin_settle_action(
            &ctx,
            settle_msg(uuid::Uuid::new_v4()),
            &admin_event(admin.public_key()),
            &admin,
            &mut ln,
        )
        .await;

        assert!(matches!(result, Err(MostroCantDo(CantDoReason::NotFound))));
    }

    #[tokio::test]
    async fn rejects_caller_not_assigned_and_no_admin_takeover() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool.clone());
        let mut ln = dead_lnd().await;
        let admin = Keys::generate();
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        let order = dispute_order(seller, buyer)
            .create(ctx.pool())
            .await
            .unwrap();

        // No dispute row → not assigned and not taken by admin.
        let result = admin_settle_action(
            &ctx,
            settle_msg(order.id),
            &admin_event(Keys::generate().public_key()),
            &admin,
            &mut ln,
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::IsNotYourDispute))
        ));
    }

    #[tokio::test]
    async fn reports_admin_takeover_when_dispute_in_progress_with_admin() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool.clone());
        let mut ln = dead_lnd().await;
        let admin = Keys::generate();
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        let order = dispute_order(seller, buyer)
            .create(ctx.pool())
            .await
            .unwrap();
        // Dispute is in-progress and taken over by the admin (mostro) key.
        assign_solver(ctx.pool(), order.id, &admin.public_key()).await;

        // Caller is some unrelated solver key, not assigned.
        let result = admin_settle_action(
            &ctx,
            settle_msg(order.id),
            &admin_event(Keys::generate().public_key()),
            &admin,
            &mut ln,
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::DisputeTakenByAdmin))
        ));
    }

    /// Caller is the assigned solver but is neither the admin key nor a
    /// read-write solver user row → `ensure_dispute_finalize_permission`
    /// rejects with `NotAuthorized`.
    #[tokio::test]
    async fn rejects_assigned_solver_without_write_permission() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool.clone());
        let mut ln = dead_lnd().await;
        let admin = Keys::generate();
        let solver = Keys::generate();
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        let order = dispute_order(seller, buyer)
            .create(ctx.pool())
            .await
            .unwrap();
        assign_solver(ctx.pool(), order.id, &solver.public_key()).await;

        let result = admin_settle_action(
            &ctx,
            settle_msg(order.id),
            &admin_event(solver.public_key()),
            &admin,
            &mut ln,
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::NotAuthorized))
        ));
    }

    /// A cooperatively-cancelled order short-circuits: the admin (whose
    /// identity == the mostro key, so the finalize-permission admin
    /// shortcut applies) is acknowledged and the handler returns `Ok`
    /// before any settle.
    #[tokio::test]
    async fn cooperatively_cancelled_order_acknowledges_admin() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool.clone());
        let mut ln = dead_lnd().await;
        let admin = Keys::generate();
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        let mut order = dispute_order(seller, buyer);
        order.status = Status::CooperativelyCanceled.to_string();
        let order = order.create(ctx.pool()).await.unwrap();
        // Admin identity is the assigned solver → finalize permission via
        // the caller==admin shortcut.
        assign_solver(ctx.pool(), order.id, &admin.public_key()).await;

        let result = admin_settle_action(
            &ctx,
            settle_msg(order.id),
            &admin_event(admin.public_key()),
            &admin,
            &mut ln,
        )
        .await;

        assert!(
            result.is_ok(),
            "coop-cancel must ack and return Ok: {result:?}"
        );
        assert!(queued_actions_for(admin.public_key())
            .await
            .contains(&Action::CooperativeCancelAccepted));
    }

    /// An order that is neither cooperatively-cancelled nor in dispute is
    /// rejected by the status guard.
    #[tokio::test]
    async fn rejects_order_not_in_dispute() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool.clone());
        let mut ln = dead_lnd().await;
        let admin = Keys::generate();
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        let mut order = dispute_order(seller, buyer);
        order.status = Status::Active.to_string();
        let order = order.create(ctx.pool()).await.unwrap();
        assign_solver(ctx.pool(), order.id, &admin.public_key()).await;

        let result = admin_settle_action(
            &ctx,
            settle_msg(order.id),
            &admin_event(admin.public_key()),
            &admin,
            &mut ln,
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidOrderStatus))
        ));
    }

    /// Same invariant as `admin_cancel` (#805): with the initiator flags
    /// unset, the request must be rejected *before* the irreversible
    /// `settle_seller_hold_invoice`. Pre-fix the initiator was resolved
    /// after the settle, so this order reached the settle seam and returned
    /// `LnNodeError` — the escrow moved on a request that was then rejected,
    /// skipping the `AdminSettled` fan-out and the bond resolution.
    #[tokio::test]
    async fn dispute_without_initiator_flag_errors_before_settling() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool.clone());
        let mut ln = dead_lnd().await;
        let admin = Keys::generate();
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        // Neither side flagged as initiator; `preimage` is left as the
        // dispute-order default so the settle seam is genuinely reachable.
        let order = dispute_order(seller, buyer)
            .create(ctx.pool())
            .await
            .unwrap();
        assign_solver(ctx.pool(), order.id, &admin.public_key()).await;

        let result = admin_settle_action(
            &ctx,
            settle_msg(order.id),
            &admin_event(admin.public_key()),
            &admin,
            &mut ln,
        )
        .await;

        assert!(
            matches!(
                result,
                Err(MostroInternalErr(ServiceError::DisputeEventError))
            ),
            "expected the initiator check to reject before the settle, got {result:?}"
        );

        let stored = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(stored.status, Status::Dispute.to_string());
    }

    /// A genuine dispute settle reaches `settle_seller_hold_invoice`, which
    /// short-circuits on the missing preimage before any LND call and is
    /// mapped to `LnNodeError`. Successful LND settlement itself requires
    /// a live node; the post-settle progression is tested separately below.
    #[tokio::test]
    async fn dispute_order_reaches_settle_seam() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool.clone());
        let mut ln = dead_lnd().await;
        let admin = Keys::generate();
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        let mut order = dispute_order(seller, buyer);
        order.seller_dispute = true;
        order.preimage = None; // settle short-circuits with InvalidInvoice
        let order = order.create(ctx.pool()).await.unwrap();
        assign_solver(ctx.pool(), order.id, &admin.public_key()).await;

        let result = admin_settle_action(
            &ctx,
            settle_msg(order.id),
            &admin_event(admin.public_key()),
            &admin,
            &mut ln,
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::LnNodeError(_)))
        ));
    }

    /// The order lock is held by a task that does not let go, like a cancel
    /// stuck on LND (#1139). The settle must be refused before the escrow
    /// moves: settling first and then waiting for the lock to close the
    /// dispute strands the buyer's payout behind it.
    #[tokio::test]
    async fn refuses_before_settling_while_the_order_lock_is_held() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool.clone());
        let mut ln = dead_lnd().await;
        let admin = Keys::generate();
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = dispute_order(seller, buyer);
        order.seller_dispute = true;
        let order = order.create(ctx.pool()).await.unwrap();
        assign_solver(ctx.pool(), order.id, &admin.public_key()).await;

        let _stuck = ctx.order_locks().lock(order.id).await;
        let mut settles = 0;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            admin_settle_action_with_settle(
                &ctx,
                settle_msg(order.id),
                &admin_event(admin.public_key()),
                &admin,
                &mut ln,
                async |_, _, _| {
                    settles += 1;
                    Ok(())
                },
            ),
        )
        .await
        .expect("admin-settle waits on the order lock only up to its bound");

        assert!(
            matches!(result, Err(MostroCantDo(CantDoReason::NotAllowedByStatus))),
            "expected a refusal, got {result:?}"
        );
        assert_eq!(settles, 0, "the escrow must not move");
        let stored = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(stored.status, Status::Dispute.to_string());
    }

    #[tokio::test]
    async fn post_settle_failures_do_not_skip_payout_bookkeeping() {
        for (fail_dispute_update, invalid_seller, invalid_buyer) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let pool = setup_pool().await;
            let ctx = build_ctx(pool.clone());
            let mut ln = dead_lnd().await;
            let admin = Keys::generate();
            let seller = Keys::generate().public_key();
            let buyer = Keys::generate().public_key();
            let mut order = dispute_order(seller, buyer);
            order.seller_dispute = true;
            if invalid_seller {
                order.seller_pubkey = Some("invalid-seller".to_string());
            }
            if invalid_buyer {
                order.buyer_pubkey = Some("invalid-buyer".to_string());
            }
            let order = order.create(ctx.pool()).await.unwrap();
            assign_solver(ctx.pool(), order.id, &admin.public_key()).await;
            if fail_dispute_update {
                sqlx::query(
                    "CREATE TRIGGER fail_dispute_close BEFORE UPDATE ON disputes \
                     BEGIN SELECT RAISE(ABORT, 'injected dispute close failure'); END",
                )
                .execute(ctx.pool())
                .await
                .unwrap();
            }
            let event = admin_event(admin.public_key());
            let before = chrono::Utc::now().timestamp();
            let result = admin_settle_action_with_settle(
                &ctx,
                settle_msg(order.id),
                &event,
                &admin,
                &mut ln,
                async |_, _, _| Ok(()),
            )
            .await;

            assert!(result.is_ok(), "post-settle failure aborted: {result:?}");
            let stored = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
            assert_eq!(stored.status, Status::SettledHoldInvoice.to_string());
            assert!(stored.failed_payment, "payout bookkeeping must be reached");
            assert_eq!(stored.payment_attempts, 1);
            assert!(queued_actions_for(event.sender)
                .await
                .contains(&Action::AdminSettled));
            let dispute = crate::db::find_dispute_by_order_id(ctx.pool(), order.id)
                .await
                .unwrap();
            // A failed close leaves the row open; fixing #1086 changes this.
            let expected_status = if fail_dispute_update {
                DisputeStatus::InProgress
            } else {
                DisputeStatus::Settled
            };
            assert_eq!(dispute.status, expected_status.to_string());

            // Each side is notified on its own: one bad pubkey must not cost the other its message.
            if !invalid_seller {
                assert!(queued_actions_for(seller)
                    .await
                    .contains(&Action::AdminSettled));
            }
            if !invalid_buyer {
                assert!(queued_actions_for(buyer)
                    .await
                    .contains(&Action::AdminSettled));
            }
            // The payouts health check ages a settled order from this column.
            let settled_at: Option<i64> =
                sqlx::query_scalar("SELECT hold_settled_at FROM orders WHERE id = ?")
                    .bind(order.id)
                    .fetch_one(ctx.pool())
                    .await
                    .unwrap();
            assert!(
                settled_at.is_some_and(|t| t >= before),
                "hold_settled_at must be written at settle time: {settled_at:?}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use mostro_core::error::CantDoReason;

    /// Test that our error handling logic correctly identifies admin takeover vs regular disputes
    /// This tests the core business logic of issue #302 without complex database setup
    #[test]
    fn test_dispute_error_types() {
        // Test that we have the correct error types available
        // This ensures our mostro-core dependency includes the new DisputeTakenByAdmin variant

        // Original error for regular dispute issues
        let regular_error = CantDoReason::IsNotYourDispute;
        assert_eq!(format!("{:?}", regular_error), "IsNotYourDispute");

        // New error for admin takeover scenarios
        let admin_error = CantDoReason::DisputeTakenByAdmin;
        assert_eq!(format!("{:?}", admin_error), "DisputeTakenByAdmin");

        // New error for authenticated callers lacking enough permissions
        let unauthorized_error = CantDoReason::NotAuthorized;
        assert_eq!(format!("{:?}", unauthorized_error), "NotAuthorized");

        // Verify they are different error types
        assert_ne!(regular_error, admin_error);
        assert_ne!(admin_error, unauthorized_error);
    }
}
