use crate::app::cancel::CancelLightning;
use crate::app::context::AppContext;
use crate::util::{
    enqueue_order_msg, get_order, notify_taker_reputation, republish_winning_state_after_cas_miss,
    show_hold_invoice, update_order_event, validate_invoice, HoldInvoiceOrigin,
};
use fedimint_tonic_lnd::lnrpc::invoice::InvoiceState;
use mostro_core::prelude::*;
use nostr_sdk::prelude::*;
use sqlx::{Pool, Sqlite};

/// Persist a replacement buyer invoice on a `SettledHoldInvoice` order and reset
/// `payment_attempts` and the no-route streak (`payout_no_route_streak`, #1163):
/// a new invoice restarts the routing fee escalation.
///
/// Uses a status-guarded targeted `UPDATE` (`WHERE status = settled-hold-invoice`)
/// so a stale full-row write cannot resurrect payment state after
/// `payment_success` has already moved the order to `Success`. The
/// `payout_payment_hash IS NULL` guard additionally rejects the swap while a
/// prior payout for the order is still in flight: without it, swapping to a
/// fresh invoice and resetting `payment_attempts` re-arms a new payout on top of
/// an already-dispatched one (the invoice-swap re-arm drain). When the CAS
/// misses, returns `CantDo(NotAllowedByStatus)` and does not enqueue
/// `InvoiceUpdated`.
pub async fn pay_new_invoice(
    order: &mut Order,
    pool: &Pool<Sqlite>,
    msg: &Message,
) -> Result<(), MostroError> {
    let result = sqlx::query(
        "UPDATE orders SET buyer_invoice = ?, payment_attempts = 0, payout_no_route_streak = 0 \
         WHERE id = ? AND status = ? AND payout_payment_hash IS NULL",
    )
    .bind(&order.buyer_invoice)
    .bind(order.id)
    .bind(Status::SettledHoldInvoice.to_string())
    .execute(pool)
    .await
    .map_err(|cause| MostroInternalErr(ServiceError::DbAccessError(cause.to_string())))?;

    if result.rows_affected() == 0 {
        tracing::warn!(
            "Ignoring buyer invoice update for order {}: not in settled-hold-invoice or a payout is already in flight",
            order.id
        );
        return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
    }

    order.payment_attempts = 0;
    enqueue_order_msg(
        msg.get_inner_message_kind().request_id,
        Some(order.id),
        Action::InvoiceUpdated,
        None,
        order.get_buyer_pubkey().map_err(MostroInternalErr)?,
        None,
    )
    .await;
    Ok(())
}

/// How long `add_invoice` waits for an order held by the waiting-state
/// timeout job before refusing. Kept short: the handler runs on the serial
/// main loop, so no other message is handled meanwhile, and the job's own
/// LND calls are unbounded — a buyer repeating `add-invoice` while LND hangs
/// must not stall the daemon for long each time. The job holds an order
/// only while timing it out, which normally takes far less; refusing is
/// safe, and the buyer can retry.
const HANDLER_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Bound on the escrow lookup at LND before activating a funded order; the
/// handler holds the order lock and runs on the main loop meanwhile.
const ESCROW_LOOKUP_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Refuse to activate a funded order whose escrow is no longer held at LND.
///
/// The waiting-state timeout job cancels the escrow at LND *before* it
/// persists the order, and a tick that fails in between (a bond or database
/// error) leaves the row at `waiting-buyer-invoice`, unchanged, over a
/// refunded escrow, until the next tick retries. The database cannot tell
/// that row from a live one; LND can. The caller holds the order lock, so
/// no timeout job cancels the escrow between this check and the activation.
async fn ensure_escrow_held<L: CancelLightning + Send + ?Sized>(
    ln_client: &mut L,
    order: &Order,
) -> Result<(), MostroError> {
    let Some(hash) = order.hash.as_deref() else {
        tracing::warn!(
            "add_invoice: funded order {} has no escrow hash; not activating",
            order.id
        );
        return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
    };
    match tokio::time::timeout(ESCROW_LOOKUP_WAIT, ln_client.lookup_invoice_state(hash)).await {
        Ok(Ok(Some(InvoiceState::Accepted))) => Ok(()),
        Ok(Ok(state)) => {
            tracing::warn!(
                "add_invoice: escrow of order {} is no longer held at LND ({state:?}); not activating",
                order.id
            );
            Err(MostroCantDo(CantDoReason::NotAllowedByStatus))
        }
        Ok(Err(e)) => Err(e),
        Err(_) => Err(MostroInternalErr(ServiceError::LnNodeError(format!(
            "escrow lookup for order {} timed out after {ESCROW_LOOKUP_WAIT:?}",
            order.id
        )))),
    }
}

pub async fn add_invoice_action<L: CancelLightning + Send + ?Sized>(
    ctx: &AppContext,
    msg: Message,
    event: &UnwrappedMessage,
    my_keys: &Keys,
    ln_client: &mut L,
) -> Result<(), MostroError> {
    let pool = ctx.pool();
    // Get order
    let order = get_order(&msg, pool).await?;
    // Check order kind
    order.get_order_kind().map_err(MostroInternalErr)?;
    // Only the buyer can add an invoice
    if order.get_buyer_pubkey().map_err(MostroInternalErr)? != event.sender {
        return Err(MostroCantDo(CantDoReason::InvalidPeer));
    }
    // Validated before taking the order lock: for a Lightning address or
    // LNURL this is an outbound request to a host the buyer chooses, and the
    // timeout job must not wait on it.
    let buyer_invoice = validate_invoice(&msg, &order).await?;

    // The waiting-state timeout job (`job_cancel_orders`) moves this same
    // order out of `waiting-buyer-invoice` from its own task, canceling the
    // escrow at LND before it persists. Hold the order lock from the
    // re-read below until our write commits, so the two cannot interleave:
    // either the timeout finished first and we see its result, or it waits
    // and finds the order no longer waiting.
    let _order_lock =
        match tokio::time::timeout(HANDLER_LOCK_WAIT, ctx.order_locks().lock(order.id)).await {
            Ok(guard) => guard,
            Err(_) => {
                // The timeout job holds an order only while timing it out,
                // so the status the buyer is refused for is about to change
                // (canceled, or back to the book). Should the job fail and
                // leave it waiting, the buyer's retry goes through.
                tracing::warn!(
                    "add_invoice: order {} stayed locked by the timeout job for {:?}; refusing",
                    order.id,
                    HANDLER_LOCK_WAIT
                );
                return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
            }
        };
    // Re-read under the lock: the snapshot above may predate a timeout.
    let mut order = get_order(&msg, pool).await?;
    let ord_status = order.get_order_status().map_err(MostroInternalErr)?;
    let buyer_pubkey = order.get_buyer_pubkey().map_err(MostroInternalErr)?;
    if buyer_pubkey != event.sender {
        return Err(MostroCantDo(CantDoReason::InvalidPeer));
    }
    // We save the invoice on db
    order.buyer_invoice = buyer_invoice;
    // Buyer can add invoice orders with WaitingBuyerInvoice status
    match ord_status {
        Status::SettledHoldInvoice => {
            pay_new_invoice(&mut order, pool, &msg).await?;
            return Ok(());
        }
        Status::WaitingBuyerInvoice => {}
        _ => {
            return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
        }
    }

    // Notify taker reputation
    tracing::info!("Notifying taker reputation to maker");
    notify_taker_reputation(pool, &order).await?;

    // Get seller pubkey
    let seller_pubkey = order.get_seller_pubkey().map_err(MostroInternalErr)?;
    // Check if the order has a preimage
    if order.preimage.is_some() {
        ensure_escrow_held(ln_client, &order).await?;
        // We publish a new replaceable kind nostr event with the status updated
        // and update on local database the status and new event id
        let active_order = update_order_event(my_keys, Status::Active, &order).await?;
        // Targeted, guarded write: only the transition's own columns, and
        // only while the row still waits for this buyer's invoice over this
        // escrow. A full-row write of the snapshot could resurrect an order
        // whose escrow was already canceled.
        if !crate::db::cas_activate_after_buyer_invoice(pool, &active_order).await? {
            tracing::warn!(
                "add_invoice: order {} left waiting-buyer-invoice before activation; not activating",
                active_order.id
            );
            // The `active` revision is already on relays: republish the
            // state that actually won.
            republish_winning_state_after_cas_miss(pool, my_keys, active_order.id).await;
            return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
        }

        // We send a confirmation message to seller
        let mut seller_order = SmallOrder::from(active_order.clone());
        seller_order.amount = active_order.amount.saturating_add(active_order.fee);
        // Clear buyer_invoice to avoid leaking buyer's payment info to seller
        seller_order.buyer_invoice = None;
        enqueue_order_msg(
            None,
            Some(active_order.id),
            Action::BuyerTookOrder,
            Some(Payload::Order(seller_order)),
            seller_pubkey,
            None,
        )
        .await;
        // We send a message to buyer saying seller paid
        let mut buyer_order = SmallOrder::from(active_order.clone());
        buyer_order.amount = active_order.amount.saturating_sub(active_order.fee);
        enqueue_order_msg(
            msg.get_inner_message_kind().request_id,
            Some(active_order.id),
            Action::HoldInvoicePaymentAccepted,
            Some(Payload::Order(buyer_order)),
            buyer_pubkey,
            None,
        )
        .await;
    } else if let Err(cause) = show_hold_invoice(
        my_keys,
        None,
        &buyer_pubkey,
        &seller_pubkey,
        order,
        msg.get_inner_message_kind().request_id,
        // The buyer just supplied their payout invoice, so this order
        // legitimately sits at `waiting-buyer-invoice`.
        HoldInvoiceOrigin::BuyerInvoice,
    )
    .await
    {
        return Err(MostroInternalErr(ServiceError::HoldInvoiceError(
            cause.to_string(),
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::context::test_utils::{test_settings, TestContextBuilder};
    use mostro_core::db::Crud;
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
        // update_order_event reads the global config (expiration/nostr);
        // seeding it is idempotent and safe under concurrent tests.
        let _ = crate::config::MOSTRO_CONFIG.set(test_settings());
        TestContextBuilder::new()
            .with_pool(pool)
            .with_settings(test_settings())
            .build()
    }

    /// `event.sender` is the buyer trade key (only the buyer may add an
    /// invoice); `identity` is an unrelated key so tests reflect the
    /// dual-key flow.
    fn buyer_event(buyer: PublicKey) -> UnwrappedMessage {
        UnwrappedMessage {
            message: Message::new_order(
                Some(uuid::Uuid::new_v4()),
                Some(1),
                None,
                Action::AddInvoice,
                None,
            ),
            signature: None,
            sender: buyer,
            identity: Keys::generate().public_key(),
            created_at: Timestamp::now(),
        }
    }

    /// A sell order where the buyer is the taker adding a payout invoice.
    fn waiting_invoice_sell_order(seller: PublicKey, buyer: PublicKey) -> Order {
        Order {
            id: uuid::Uuid::new_v4(),
            status: Status::WaitingBuyerInvoice.to_string(),
            kind: mostro_core::order::Kind::Sell.to_string(),
            fiat_code: "USD".to_string(),
            creator_pubkey: seller.to_string(),
            seller_pubkey: Some(seller.to_string()),
            master_seller_pubkey: Some(seller.to_string()),
            buyer_pubkey: Some(buyer.to_string()),
            master_buyer_pubkey: Some(buyer.to_string()),
            amount: 21_000,
            fee: 210,
            ..Default::default()
        }
    }

    fn add_invoice_msg(order_id: uuid::Uuid) -> Message {
        Message::new_order(Some(order_id), Some(1), None, Action::AddInvoice, None)
    }

    /// LND stand-in that reports a fixed escrow state and cancels nothing.
    struct EscrowAt(Option<InvoiceState>);

    impl CancelLightning for EscrowAt {
        fn cancel_hold_invoice<'a>(
            &'a mut self,
            _hash: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), MostroError>> + Send + 'a>>
        {
            Box::pin(async { panic!("add_invoice must never cancel an escrow") })
        }

        fn lookup_invoice_state<'a>(
            &'a mut self,
            _hash: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Option<InvoiceState>, MostroError>>
                    + Send
                    + 'a,
            >,
        > {
            let state = self.0;
            Box::pin(async move { Ok(state) })
        }
    }

    /// The seller's payment is held at LND, as on every funded order.
    fn escrow_held() -> EscrowAt {
        EscrowAt(Some(InvoiceState::Accepted))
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
    async fn add_invoice_action_fails_when_order_missing() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool);
        let buyer = Keys::generate();
        let event = buyer_event(buyer.public_key());

        let result = add_invoice_action(
            &ctx,
            add_invoice_msg(uuid::Uuid::new_v4()),
            &event,
            &Keys::generate(),
            &mut escrow_held(),
        )
        .await;

        assert!(matches!(result, Err(MostroCantDo(CantDoReason::NotFound))));
    }

    #[tokio::test]
    async fn add_invoice_action_rejects_non_buyer_sender() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool.clone());
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        let order = waiting_invoice_sell_order(seller, buyer)
            .create(ctx.pool())
            .await
            .unwrap();

        // The event is authored by an intruder, not the buyer.
        let event = buyer_event(Keys::generate().public_key());
        let result = add_invoice_action(
            &ctx,
            add_invoice_msg(order.id),
            &event,
            &Keys::generate(),
            &mut escrow_held(),
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidPeer))
        ));
    }

    #[tokio::test]
    async fn add_invoice_action_rejects_disallowed_status() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool.clone());
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        let mut order = waiting_invoice_sell_order(seller, buyer);
        order.status = Status::Active.to_string();
        let order = order.create(ctx.pool()).await.unwrap();

        let event = buyer_event(buyer);
        let result = add_invoice_action(
            &ctx,
            add_invoice_msg(order.id),
            &event,
            &Keys::generate(),
            &mut escrow_held(),
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::NotAllowedByStatus))
        ));
    }

    /// A stale `SettledHoldInvoice` write must be rejected when the order has
    /// already moved on to a new status. This is the race behind the double-pay
    /// issue: a late full-row write must not overwrite newer state.
    #[tokio::test]
    async fn pay_new_invoice_rejects_stale_settled_hold_invoice_update() {
        let pool = setup_pool().await;
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        let mut order = waiting_invoice_sell_order(seller, buyer);
        order.status = Status::Active.to_string();
        order.payment_attempts = 7;
        order.buyer_invoice = Some("lnbc-old".to_string());
        let order = order.create(&pool).await.unwrap();

        let mut stale_order = order.clone();
        stale_order.status = Status::SettledHoldInvoice.to_string();
        stale_order.buyer_invoice = Some("lnbc-stale".to_string());
        stale_order.payment_attempts = 0;

        let result = pay_new_invoice(
            &mut stale_order,
            &pool,
            &Message::new_order(Some(order.id), Some(1), None, Action::AddInvoice, None),
        )
        .await;

        assert!(
            matches!(result, Err(MostroCantDo(CantDoReason::NotAllowedByStatus))),
            "stale write must be rejected as NotAllowedByStatus: {result:?}"
        );
        let stored = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(stored.status, Status::Active.to_string());
        assert_eq!(stored.payment_attempts, 7, "newer state must remain intact");
        assert_eq!(stored.buyer_invoice.as_deref(), Some("lnbc-old"));
        assert!(!queued_actions_for(buyer)
            .await
            .contains(&Action::InvoiceUpdated));
    }

    /// A swap must be rejected while a payout for the order is already in
    /// flight (`payout_payment_hash` set): otherwise a fresh invoice would reset
    /// `payment_attempts` on top of a pending payout and re-arm a second one.
    #[tokio::test]
    async fn pay_new_invoice_rejects_swap_while_payout_in_flight() {
        let pool = setup_pool().await;
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        let mut order = waiting_invoice_sell_order(seller, buyer);
        order.status = Status::SettledHoldInvoice.to_string();
        order.payment_attempts = 2;
        order.buyer_invoice = Some("lnbc-current".to_string());
        let order = order.create(&pool).await.unwrap();

        // A payout is already in flight for this order.
        crate::db::claim_order_payout(&pool, order.id, &"a".repeat(64))
            .await
            .unwrap();

        let mut swap = order.clone();
        swap.buyer_invoice = Some("lnbc-new".to_string());
        let result = pay_new_invoice(
            &mut swap,
            &pool,
            &Message::new_order(Some(order.id), Some(1), None, Action::AddInvoice, None),
        )
        .await;

        assert!(
            matches!(result, Err(MostroCantDo(CantDoReason::NotAllowedByStatus))),
            "swap must be rejected while a payout is in flight: {result:?}"
        );
        // Neither the invoice nor the attempts counter changed.
        let stored = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(stored.buyer_invoice.as_deref(), Some("lnbc-current"));
        assert_eq!(stored.payment_attempts, 2);
        assert!(!queued_actions_for(buyer)
            .await
            .contains(&Action::InvoiceUpdated));
    }

    /// A `SettledHoldInvoice` order routes through `pay_new_invoice`: the
    /// payment-attempts counter is reset and the buyer is told the invoice
    /// was updated. No LND is involved so the handler returns `Ok`.
    #[tokio::test]
    async fn add_invoice_action_settled_hold_invoice_resets_and_notifies_buyer() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool.clone());
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        let mut order = waiting_invoice_sell_order(seller, buyer);
        order.status = Status::SettledHoldInvoice.to_string();
        order.payment_attempts = 3;
        let order = order.create(ctx.pool()).await.unwrap();

        let event = buyer_event(buyer);
        let result = add_invoice_action(
            &ctx,
            add_invoice_msg(order.id),
            &event,
            &Keys::generate(),
            &mut escrow_held(),
        )
        .await;

        assert!(
            result.is_ok(),
            "settled-hold-invoice path must succeed: {result:?}"
        );
        let stored = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(stored.payment_attempts, 0, "attempts must be reset");
        assert!(queued_actions_for(buyer)
            .await
            .contains(&Action::InvoiceUpdated));
    }

    /// Happy path for a `WaitingBuyerInvoice` order that already has a
    /// preimage (seller paid the hold invoice first): the order is
    /// promoted to `Active`, the seller is told the buyer took the order,
    /// and the buyer is told the hold invoice payment was accepted. The
    /// buyer's invoice is stripped from the seller-facing message.
    #[tokio::test]
    async fn add_invoice_action_with_preimage_activates_and_notifies_both() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool.clone());
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        let mut order = waiting_invoice_sell_order(seller, buyer);
        order.preimage = Some("deadbeef".to_string());
        // A funded escrow always carries its hash with the preimage.
        order.hash = Some("cafebabe".to_string());
        let order = order.create(ctx.pool()).await.unwrap();

        let event = buyer_event(buyer);
        let result = add_invoice_action(
            &ctx,
            add_invoice_msg(order.id),
            &event,
            &Keys::generate(),
            &mut escrow_held(),
        )
        .await;

        assert!(result.is_ok(), "preimage path must succeed: {result:?}");
        let stored = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(stored.status, Status::Active.to_string());
        assert!(queued_actions_for(seller)
            .await
            .contains(&Action::BuyerTookOrder));
        assert!(queued_actions_for(buyer)
            .await
            .contains(&Action::HoldInvoicePaymentAccepted));
    }

    /// The waiting-state timeout job holds the order while it cancels the
    /// escrow and persists `canceled`. A buyer invoice arriving meanwhile
    /// must wait for it and then refuse — not revive the order as `active`
    /// over a refunded escrow and tell the buyer to send fiat.
    #[tokio::test]
    async fn add_invoice_waits_for_the_timeout_job_and_keeps_its_cancel() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool.clone());
        let keys = Keys::generate();
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        // Funded buy order: the seller (taker) paid, the buyer (maker) owes
        // the invoice.
        let mut order = waiting_invoice_sell_order(seller, buyer);
        order.kind = mostro_core::order::Kind::Buy.to_string();
        order.creator_pubkey = buyer.to_string();
        order.hash = Some("aa".repeat(32));
        order.preimage = Some("bb".repeat(32));
        let order = order.create(ctx.pool()).await.unwrap();

        // Timeout job: takes the order and re-confirms it.
        let job_lock = ctx.order_locks().lock(order.id).await;

        // The buyer's add-invoice arrives and reads the order.
        let handler = {
            let ctx = ctx.clone();
            let keys = keys.clone();
            let event = buyer_event(buyer);
            let msg = add_invoice_msg(order.id);
            tokio::spawn(async move {
                add_invoice_action(&ctx, msg, &event, &keys, &mut escrow_held()).await
            })
        };
        while ctx.order_locks().contenders(order.id) < 2 {
            tokio::task::yield_now().await;
        }

        // Timeout job: escrow canceled at LND, then the cancel is persisted.
        let edited = crate::db::edit_pubkeys_order(ctx.pool(), &order)
            .await
            .unwrap();
        let canceled = update_order_event(&keys, Status::Canceled, &edited)
            .await
            .unwrap();
        canceled.update(ctx.pool()).await.unwrap();
        drop(job_lock);

        let result = handler.await.unwrap();
        assert!(
            matches!(result, Err(MostroCantDo(CantDoReason::NotAllowedByStatus))),
            "late add-invoice must be refused: {result:?}"
        );
        let stored = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(stored.status, Status::Canceled.to_string());
        assert!(stored.seller_pubkey.is_none());
        assert!(!queued_actions_for(buyer)
            .await
            .contains(&Action::HoldInvoicePaymentAccepted));
        assert!(!queued_actions_for(seller)
            .await
            .contains(&Action::BuyerTookOrder));
    }

    /// A timeout tick canceled the escrow at LND and then failed before
    /// persisting (e.g. a bond error), so the row still reads
    /// `waiting-buyer-invoice` with the same buyer and hash. The buyer's
    /// invoice must not activate a trade over the refunded escrow.
    #[tokio::test]
    async fn add_invoice_refuses_to_activate_over_a_canceled_escrow() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool.clone());
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        for state in [Some(InvoiceState::Canceled), Some(InvoiceState::Open), None] {
            let mut order = waiting_invoice_sell_order(seller, buyer);
            order.kind = mostro_core::order::Kind::Buy.to_string();
            order.creator_pubkey = buyer.to_string();
            order.hash = Some("aa".repeat(32));
            order.preimage = Some("bb".repeat(32));
            let order = order.create(ctx.pool()).await.unwrap();

            let result = add_invoice_action(
                &ctx,
                add_invoice_msg(order.id),
                &buyer_event(buyer),
                &Keys::generate(),
                &mut EscrowAt(state),
            )
            .await;

            assert!(
                matches!(result, Err(MostroCantDo(CantDoReason::NotAllowedByStatus))),
                "escrow {state:?} must not be activated: {result:?}"
            );
            let stored = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
            assert_eq!(stored.status, Status::WaitingBuyerInvoice.to_string());
        }
        assert!(!queued_actions_for(buyer)
            .await
            .contains(&Action::HoldInvoicePaymentAccepted));
        assert!(!queued_actions_for(seller)
            .await
            .contains(&Action::BuyerTookOrder));
    }

    /// Without a preimage the handler falls through to `show_hold_invoice`,
    /// which calls `LndConnector::new()` and fails offline. Everything up to
    /// that LND seam is covered; the hold-invoice creation itself is
    /// exercised by integration tests against a live LND.
    #[tokio::test]
    async fn add_invoice_action_without_preimage_hits_hold_invoice_seam() {
        let pool = setup_pool().await;
        let ctx = build_ctx(pool.clone());
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();

        let order = waiting_invoice_sell_order(seller, buyer)
            .create(ctx.pool())
            .await
            .unwrap();

        let event = buyer_event(buyer);
        let result = add_invoice_action(
            &ctx,
            add_invoice_msg(order.id),
            &event,
            &Keys::generate(),
            &mut escrow_held(),
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::HoldInvoiceError(_)))
        ));
    }
}
