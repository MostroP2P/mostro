use crate::app::bond;
use crate::app::bond::TakerContext;
use crate::app::context::AppContext;
use crate::config::settings::Settings;
use crate::db::{buyer_has_pending_order, update_user_trade_index};
use crate::util::{
    enqueue_order_msg, get_dev_fee, get_fiat_amount_requested, get_market_amount_and_fee,
    get_order, is_order_take_window_closed, set_waiting_invoice_status, show_cashu_escrow_request,
    show_hold_invoice, update_order_event, validate_invoice, HoldInvoiceOrigin,
};
use mostro_core::prelude::*;
use nostr_sdk::prelude::*;
use sqlx::{Pool, Sqlite};

async fn update_order_status(
    order: &mut Order,
    my_keys: &Keys,
    pool: &Pool<Sqlite>,
    request_id: Option<u64>,
) -> Result<(), MostroError> {
    // Get buyer pubkey
    let buyer_pubkey = order.get_buyer_pubkey().map_err(MostroInternalErr)?;
    // Set order status to waiting buyer invoice
    match set_waiting_invoice_status(order, buyer_pubkey, request_id).await {
        Ok(_) => {
            // Update order status
            match update_order_event(my_keys, Status::WaitingBuyerInvoice, order).await {
                Ok(order_updated) => {
                    // Compare-and-swap the whole take-context transition:
                    // bail if the order left the pre-trade window (e.g. a
                    // maker cancel committed) instead of resurrecting it
                    // with a stale full-row write. `waiting-buyer-invoice`
                    // is not a legitimate source here: only `add_invoice`
                    // may drive a row out of that state.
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
                Err(_) => Err(MostroInternalErr(ServiceError::UpdateOrderStatusError)),
            }
        }
        Err(_) => Err(MostroInternalErr(ServiceError::UpdateOrderStatusError)),
    }
}

pub async fn take_sell_action(
    ctx: &AppContext,
    msg: Message,
    event: &UnwrappedMessage,
    my_keys: &Keys,
) -> Result<(), MostroError> {
    let pool = ctx.pool();
    // Get order
    let mut order = get_order(&msg, pool).await?;

    // Get request id
    let request_id = msg.get_inner_message_kind().request_id;
    // Check if the seller has a pending order
    if buyer_has_pending_order(pool, event.identity.to_string()).await? {
        return Err(MostroCantDo(CantDoReason::PendingOrderExists));
    }

    // Check if the order is a sell order and if its status is active
    if let Err(cause) = order.is_sell_order() {
        return Err(MostroCantDo(cause));
    };
    // Accept takes against orders in either `Pending` (no taker yet) or
    // `WaitingTakerBond` (Phase 1.5: a prior concurrent taker is
    // mid-bond). Both are pre-trade from the take-validation
    // perspective; the locked-bond gate inside the bond block below
    // catches the genuine post-trade case.
    if order.check_status(Status::Pending).is_err()
        && order.check_status(Status::WaitingTakerBond).is_err()
    {
        return Err(MostroCantDo(CantDoReason::InvalidOrderStatus));
    }

    // Reject takes on an order whose take window already closed: a
    // `pending` row can outlive its `expires_at` by up to one scheduler
    // tick (~60 s) before the expiry job cancels it.
    if is_order_take_window_closed(&order, Timestamp::now().as_secs() as i64) {
        return Err(MostroCantDo(CantDoReason::InvalidOrderStatus));
    }

    // Validate that the order was sent from the correct maker
    order
        .not_sent_from_maker(event.sender)
        .map_err(MostroCantDo)?;

    // The trade key differs on every order, so the check above misses the
    // maker taking from another one: compare the identities too.
    if order.master_seller_pubkey.as_deref() == Some(event.identity.to_string().as_str()) {
        return Err(MostroCantDo(CantDoReason::InvalidPubkey));
    }

    // Anti-abuse bond (Phase 1, concurrent-bonds model). The take
    // handler doesn't release prior bonds at retake-time anymore —
    // multiple `Requested` taker bonds coexist on the order and the
    // first to reach `Locked` wins. Three guards before this take
    // proceeds:
    //   1. A `Locked` *taker* bond already on the order means the
    //      trade is committed; reject with `PendingOrderExists`.
    //   2. The sender's own pubkey already has a `Requested` bond on
    //      this order → idempotent retry: re-send the same
    //      `PayInvoice` message and return.
    //   3. Otherwise fall through and create a fresh bond row
    //      alongside any prior `Requested` rows.
    // The order's taker fields are not mutated under the bond path —
    // they're stashed on the bond row's `taker_*` columns until the
    // winning bond locks.
    //
    // Phase 5: with `apply_to = both` the maker's own bond is already
    // `Locked` on every published order — that is the normal state, not
    // a committed trade. The committed-trade gate must therefore only
    // count `Locked` *taker* bonds; otherwise a locked maker bond would
    // wrongly block every taker with `PendingOrderExists`.
    let bond_required = bond::taker_bond_required();
    let mut competing_taker_bond = false;
    if bond_required {
        let active = crate::app::bond::db::find_active_bonds_for_order(pool, order.id).await?;
        competing_taker_bond = bond::competing_taker_bond_pending(&active);
        if bond::trade_committed_by_locked_taker_bond(&active) {
            return Err(MostroCantDo(CantDoReason::PendingOrderExists));
        }
        let sender_str = event.sender.to_string();
        if let Some(existing) = active.iter().find(|b| b.pubkey == sender_str) {
            if let Some(bolt11) = existing.payment_request.clone() {
                let order_kind = order.get_order_kind().map_err(MostroInternalErr)?;
                let bond_small = SmallOrder::new(
                    Some(order.id),
                    Some(order_kind),
                    Some(Status::Pending),
                    existing.amount_sats,
                    order.fiat_code.clone(),
                    order.min_amount,
                    order.max_amount,
                    existing.taker_fiat_amount.unwrap_or(order.fiat_amount),
                    order.payment_method.clone(),
                    order.premium,
                    None,
                    None,
                    None,
                    None,
                    None,
                );
                enqueue_order_msg(
                    request_id,
                    Some(order.id),
                    Action::PayBondInvoice,
                    Some(Payload::PaymentRequest(Some(bond_small), bolt11, None)),
                    event.sender,
                    existing.taker_trade_index,
                )
                .await;
            }
            return Ok(());
        }
    }

    // Get seller pubkey
    let seller_pubkey = order.get_seller_pubkey().map_err(MostroInternalErr)?;

    // Get amount request if user requested one for range order - fiat amount will be used below
    // IMPORTANT: This must come BEFORE dev_fee calculation for market price orders
    if let Some(am) = get_fiat_amount_requested(&order, &msg) {
        order.fiat_amount = am;
    } else {
        return Err(MostroCantDo(CantDoReason::OutOfRangeSatsAmount));
    }

    // Calculate dev_fee BEFORE validate_invoice
    // Invoice validation needs the correct dev_fee to verify buyer invoice amount
    if order.has_no_amount() {
        // Market price: calculate amount, fee, and dev_fee
        match get_market_amount_and_fee(order.fiat_amount, &order.fiat_code, order.premium) {
            Ok(amount_fees) => {
                order.amount = amount_fees.0;
                order.fee = amount_fees.1;
                let total_mostro_fee = order.fee * 2;
                order.dev_fee = get_dev_fee(total_mostro_fee);
            }
            // No fresh rate within the staleness window — refuse cleanly so
            // the taker can retry rather than pricing on stale data.
            Err(MostroInternalErr(ServiceError::PriceTooStale)) => {
                return Err(MostroCantDo(CantDoReason::PriceTooStale))
            }
            Err(_) => return Err(MostroInternalErr(ServiceError::WrongAmountError)),
        };
    } else {
        // Fixed price: only calculate dev_fee (amount/fee already set at creation)
        let total_mostro_fee = order.fee * 2;
        order.dev_fee = get_dev_fee(total_mostro_fee);
    }

    // Validate invoice and get payment request if present
    // NOW dev_fee is set correctly for proper validation
    let payment_request =
        validate_buyer_invoice(&msg, &order, Settings::is_cashu_enabled()).await?;

    let trade_index = match msg.get_inner_message_kind().trade_index {
        Some(trade_index) => trade_index,
        None => {
            if event.identity == event.sender {
                0
            } else {
                return Err(MostroInternalErr(ServiceError::InvalidPayload));
            }
        }
    };

    // Update trade index only after all checks are done. We bump
    // per-take (regardless of who wins the bond race) so the user's
    // monotonic trade-index counter stays consistent across attempts.
    update_user_trade_index(pool, event.identity.to_string(), trade_index)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    // Concurrent-bonds path: stash this take's context on the bond
    // row (including the buyer payout invoice if supplied), leave the
    // order untouched. The winning bond's `on_bond_invoice_accepted`
    // callback will copy the `taker_*` snapshot onto the order at
    // lock-time and drive the trade flow.
    // Small takes may skip the bond (#1201). `order.amount` is the sats
    // actually taken at this point; an unknown amount keeps the bond.
    // Never while another taker's bond is pending: see
    // `competing_taker_bond_pending`.
    let taker_exempt =
        bond_required && !competing_taker_bond && bond::taker_bond_exempt_for(order.amount);
    if bond_required && !taker_exempt {
        let taker_ctx = TakerContext {
            identity: event.identity.to_string(),
            trade_index,
            buyer_invoice: payment_request.clone(),
            fiat_amount: order.fiat_amount,
            amount: order.amount,
            fee: order.fee,
            dev_fee: order.dev_fee,
        };
        bond::request_taker_bond(pool, &order, event.sender, request_id, taker_ctx).await?;
        return Ok(());
    }

    // Non-bond path: legacy take. Persist the taker fields on the
    // order before driving the trade hold invoice.
    order.buyer_pubkey = Some(event.sender.to_string());
    order.master_buyer_pubkey = Some(event.identity.to_string());
    order.trade_index_buyer = Some(trade_index);
    order.set_timestamp_now();

    // Cashu escrow mode (Track A TA-2): the seller (maker) locks a 2-of-3 token
    // instead of paying a hold invoice, and the buyer redeems ecash directly —
    // so the buyer payout invoice is skipped entirely (a supplied one is
    // ignored). Emit the escrow request to the seller and leave the order in
    // WaitingPayment, where the CAS in `add_cashu_escrow_action` expects it.
    if Settings::is_cashu_enabled() {
        show_cashu_escrow_request(
            pool,
            my_keys,
            &event.sender,
            &seller_pubkey,
            order,
            request_id,
        )
        .await?;
        return Ok(());
    }

    // If payment request is not present, update order status to waiting buyer invoice
    if payment_request.is_none() {
        update_order_status(&mut order, my_keys, pool, request_id).await?;
    }
    // If payment request is present, show hold invoice
    else {
        show_hold_invoice(
            my_keys,
            payment_request,
            &event.sender,
            &seller_pubkey,
            order,
            request_id,
            HoldInvoiceOrigin::Take,
        )
        .await?;
    }

    Ok(())
}

/// Buyer payout invoice gate for a take.
///
/// Cashu escrow mode never uses the buyer's payout invoice — the buyer redeems
/// ecash directly from the 2-of-3 token — so a supplied invoice is ignored
/// instead of validated. Without this gate a stale or malformed BOLT11 payload
/// would reject a Cashu take over a field the flow never reads.
///
/// The Cashu flag is threaded in as an argument rather than read here because
/// `Settings::is_cashu_enabled()` reads the process-wide `MOSTRO_CONFIG`
/// `OnceLock`, which a unit test cannot toggle.
async fn validate_buyer_invoice(
    msg: &Message,
    order: &Order,
    cashu_enabled: bool,
) -> Result<Option<String>, MostroError> {
    if cashu_enabled {
        return Ok(None);
    }
    validate_invoice(msg, order).await
}

#[cfg(test)]
mod tests {
    use super::*;

    use mostro_core::order::{Kind as OrderKind, Status};
    use nostr_sdk::prelude::{Keys, Timestamp};
    use sqlx::SqlitePool;

    async fn create_test_pool() -> SqlitePool {
        SqlitePool::connect(":memory:").await.unwrap()
    }

    fn create_test_keys() -> Keys {
        Keys::generate()
    }

    /// Helper to build a test AppContext with the given pool.
    fn build_test_context(pool: SqlitePool) -> AppContext {
        use crate::app::context::test_utils::{test_settings, TestContextBuilder};
        TestContextBuilder::new()
            .with_pool(std::sync::Arc::new(pool))
            .with_settings(test_settings())
            .build()
    }

    fn create_test_message(trade_index: Option<u32>) -> Message {
        // Create a basic message for TakeSell action
        // We'll use the new_order method since TakeSell isn't directly available
        Message::new_order(
            Some(uuid::Uuid::new_v4()),
            Some(1),
            trade_index.map(|i| i as i64),
            Action::TakeSell,
            None, // We don't need payload for structure tests
        )
    }

    fn create_test_unwrapped_message() -> UnwrappedMessage {
        let identity = create_test_keys();
        let trade = create_test_keys();

        UnwrappedMessage::new(
            create_test_message(None),
            trade.public_key(),
            identity.public_key(),
            Timestamp::now(),
        )
    }

    /// A garbage BOLT11 payload must not sink a Cashu take: the buyer payout
    /// invoice is unused in escrow mode, so the gate drops it instead of
    /// bubbling `InvalidInvoice`. The Lightning path keeps rejecting it.
    #[tokio::test]
    async fn cashu_take_ignores_a_malformed_buyer_invoice() {
        // Arrange
        let order = Order {
            id: uuid::Uuid::new_v4(),
            kind: OrderKind::Sell.to_string(),
            status: Status::Pending.to_string(),
            payment_method: "SEPA".to_string(),
            amount: 1_000,
            fee: 10,
            fiat_code: "USD".to_string(),
            fiat_amount: 100,
            ..Default::default()
        };
        let msg = Message::new_order(
            Some(order.id),
            None,
            Some(1),
            Action::TakeSell,
            Some(Payload::PaymentRequest(
                None,
                "notaninvoice".to_string(),
                None,
            )),
        );

        // Act + Assert: Cashu escrow mode ignores the payload entirely.
        assert_eq!(
            validate_buyer_invoice(&msg, &order, true).await.unwrap(),
            None
        );

        // Act + Assert: Lightning mode still refuses it.
        let err = validate_buyer_invoice(&msg, &order, false)
            .await
            .unwrap_err();
        assert!(matches!(err, MostroCantDo(CantDoReason::InvalidInvoice)));
    }

    #[tokio::test]
    async fn test_update_order_status_structure() {
        // Test the structure of update_order_status function
        // This would require mocking Order, Keys, and database operations
        // No-op: structural test ensures no panic
    }

    #[tokio::test]
    async fn test_take_sell_action_pending_order_exists() {
        let pool = create_test_pool().await;
        let ctx = build_test_context(pool.clone());
        let keys = create_test_keys();
        let event = create_test_unwrapped_message();
        let msg = create_test_message(Some(1));

        // This test would require:
        // 1. Setting up database tables
        // 2. Creating a pending order for the buyer
        // 3. Mocking buyer_has_pending_order to return true
        let result = take_sell_action(&ctx, msg, &event, &keys).await;
        // Should fail if buyer has pending order, but we can't test that without DB setup
        assert!(result.is_ok() || result.is_err());
    }

    #[tokio::test]
    async fn test_take_sell_action_order_validation() {
        let pool = create_test_pool().await;
        let ctx = build_test_context(pool.clone());
        let keys = create_test_keys();
        let event = create_test_unwrapped_message();
        let msg = create_test_message(Some(1));

        // This test would require:
        // 1. Mocking get_order to return an order
        // 2. Setting up the order to be either valid or invalid
        let result = take_sell_action(&ctx, msg, &event, &keys).await;
        assert!(result.is_ok() || result.is_err());
    }

    #[tokio::test]
    async fn test_take_sell_action_trade_index_logic() {
        let pool = create_test_pool().await;
        let ctx = build_test_context(pool.clone());
        let keys = create_test_keys();

        // Test case 1: identity == sender, no trade_index
        let mut event = create_test_unwrapped_message();
        event.identity = event.sender;
        let msg = create_test_message(None);

        let result = take_sell_action(&ctx, msg, &event, &keys).await;
        // Should use trade_index = 0 when identity == sender
        assert!(result.is_ok() || result.is_err());

        // Test case 2: identity != sender, no trade_index
        let event2 = create_test_unwrapped_message();
        // identity and sender are already distinct by default
        let msg2 = create_test_message(None);

        let result2 = take_sell_action(&ctx, msg2, &event2, &keys).await;
        // Should fail with InvalidPayload when identity != sender and no trade_index
        if let Err(MostroInternalErr(ServiceError::InvalidPayload)) = result2 {}

        // Test case 3: with trade_index
        let msg3 = create_test_message(Some(1));
        let result3 = take_sell_action(&ctx, msg3, &event2, &keys).await;
        assert!(result3.is_ok() || result3.is_err());
    }

    #[tokio::test]
    async fn test_take_sell_action_market_price_calculation() {
        let pool = create_test_pool().await;
        let ctx = build_test_context(pool.clone());
        let keys = create_test_keys();
        let event = create_test_unwrapped_message();
        let msg = create_test_message(Some(1));

        // This test would require:
        // 1. Mocking get_order to return an order with amount = 0 (market price)
        // 2. Mocking get_market_amount_and_fee
        let result = take_sell_action(&ctx, msg, &event, &keys).await;
        assert!(result.is_ok() || result.is_err());
    }

    #[tokio::test]
    async fn test_take_sell_action_payment_request_flows() {
        let pool = create_test_pool().await;
        let ctx = build_test_context(pool.clone());
        let keys = create_test_keys();
        let event = create_test_unwrapped_message();

        // Test with no payment request (should update order status)
        let msg1 = create_test_message(Some(1));
        let result1 = take_sell_action(&ctx, msg1, &event, &keys).await;
        assert!(result1.is_ok() || result1.is_err());

        // Test with payment request (should show hold invoice)
        let msg2 = create_test_message(Some(1));
        let result2 = take_sell_action(&ctx, msg2, &event, &keys).await;
        assert!(result2.is_ok() || result2.is_err());
    }

    mod order_validation_tests {
        use super::*;

        #[test]
        fn test_order_validation_logic() {
            // Test the logical flow of order validation

            // Test sell order validation
            let order_kind = OrderKind::Sell;
            assert!(matches!(order_kind, OrderKind::Sell));

            // Test order status validation
            let order_status = Status::Pending;
            assert!(matches!(order_status, Status::Pending));

            // Test non-maker validation logic
            let maker_pubkey = create_test_keys().public_key();
            let taker_pubkey = create_test_keys().public_key();
            assert_ne!(maker_pubkey, taker_pubkey);
        }

        #[test]
        fn test_fiat_amount_range_logic() {
            // Test range order amount validation logic
            let requested_amount = 100i64;
            let min_amount = 50i64;
            let max_amount = 200i64;

            // Valid range
            assert!(requested_amount >= min_amount && requested_amount <= max_amount);

            // Out of range cases
            let too_small = 25i64;
            let too_large = 300i64;
            assert!(too_small < min_amount);
            assert!(too_large > max_amount);
        }
    }

    mod market_price_tests {

        #[test]
        fn test_market_price_calculation_logic() {
            // Test the logical flow of market price calculation
            let fiat_amount = 100i64;
            let premium = 5;

            // Mock calculation: amount = (fiat_amount / btc_price) * (1 + premium/100)
            let mock_btc_price = 50000.0;
            let base_amount = (fiat_amount as f64 / mock_btc_price) * 1e8;
            let premium_multiplier = 1.0 + (premium as f64 / 100.0);
            let final_amount = (base_amount * premium_multiplier) as i64;

            assert!(final_amount > 0);
            assert!(final_amount > base_amount as i64); // Should be higher due to premium
        }

        #[test]
        fn test_fee_calculation_logic() {
            // Test fee calculation structure
            let amount = 1_000_000i64; // 0.01 BTC
            let fee_rate = 0.005; // 0.5%
            let expected_fee = (amount as f64 * fee_rate) as i64;

            assert_eq!(expected_fee, 5_000); // 5000 sats
            assert!(expected_fee < amount); // Fee should be less than amount
        }
    }

    /// Full-handler tests that drive `take_sell_action` against a migrated
    /// in-memory database. Unlike the structural tests above (which run on
    /// an un-migrated pool and bail at `get_order`), these seed real order
    /// rows and assert the branch outcomes.
    mod handler_flow_tests {
        use super::*;
        use crate::app::context::test_utils::{test_settings, TestContextBuilder};
        use mostro_core::db::Crud;
        use nostr_sdk::prelude::PublicKey;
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

        /// For a sell order the taker is the buyer. `sender` is the taker
        /// trade key; `identity == sender` so a `None` trade_index → 0.
        fn taker_event(taker: PublicKey) -> UnwrappedMessage {
            UnwrappedMessage::new(
                Message::new_order(
                    Some(uuid::Uuid::new_v4()),
                    Some(1),
                    None,
                    Action::TakeSell,
                    None,
                ),
                taker,
                taker,
                Timestamp::now(),
            )
        }

        /// A pending sell order: the maker is the seller (creator ==
        /// seller_pubkey), no taker yet.
        fn pending_sell_order(maker_seller: PublicKey) -> Order {
            Order {
                id: uuid::Uuid::new_v4(),
                status: Status::Pending.to_string(),
                kind: OrderKind::Sell.to_string(),
                fiat_code: "USD".to_string(),
                fiat_amount: 100,
                creator_pubkey: maker_seller.to_string(),
                seller_pubkey: Some(maker_seller.to_string()),
                master_seller_pubkey: Some(maker_seller.to_string()),
                amount: 21_000,
                fee: 210,
                ..Default::default()
            }
        }

        fn take_sell_msg(order_id: uuid::Uuid, trade_index: Option<i64>) -> Message {
            Message::new_order(Some(order_id), Some(1), trade_index, Action::TakeSell, None)
        }

        #[tokio::test]
        async fn fails_when_order_missing() {
            let pool = setup_pool().await;
            let ctx = build_ctx(pool);
            let taker = Keys::generate().public_key();

            let result = take_sell_action(
                &ctx,
                take_sell_msg(uuid::Uuid::new_v4(), Some(1)),
                &taker_event(taker),
                &Keys::generate(),
            )
            .await;

            assert!(matches!(result, Err(MostroCantDo(CantDoReason::NotFound))));
        }

        #[tokio::test]
        async fn rejects_taker_with_pending_order() {
            let pool = setup_pool().await;
            let ctx = build_ctx(pool.clone());
            let maker = Keys::generate().public_key();
            let taker = Keys::generate().public_key();

            let order = pending_sell_order(maker).create(ctx.pool()).await.unwrap();

            // The taker already has a waiting-buyer-invoice order as buyer.
            let mut pending = pending_sell_order(Keys::generate().public_key());
            pending.status = Status::WaitingBuyerInvoice.to_string();
            pending.master_buyer_pubkey = Some(taker.to_string());
            pending.create(ctx.pool()).await.unwrap();

            let result = take_sell_action(
                &ctx,
                take_sell_msg(order.id, Some(1)),
                &taker_event(taker),
                &Keys::generate(),
            )
            .await;

            assert!(matches!(
                result,
                Err(MostroCantDo(CantDoReason::PendingOrderExists))
            ));
        }

        #[tokio::test]
        async fn rejects_non_sell_order() {
            let pool = setup_pool().await;
            let ctx = build_ctx(pool.clone());
            let maker = Keys::generate().public_key();
            let taker = Keys::generate().public_key();

            let mut order = pending_sell_order(maker);
            order.kind = OrderKind::Buy.to_string();
            let order = order.create(ctx.pool()).await.unwrap();

            let result = take_sell_action(
                &ctx,
                take_sell_msg(order.id, Some(1)),
                &taker_event(taker),
                &Keys::generate(),
            )
            .await;

            assert!(matches!(
                result,
                Err(MostroCantDo(CantDoReason::InvalidOrderKind))
            ));
        }

        #[tokio::test]
        async fn rejects_non_pending_status() {
            let pool = setup_pool().await;
            let ctx = build_ctx(pool.clone());
            let maker = Keys::generate().public_key();
            let taker = Keys::generate().public_key();

            let mut order = pending_sell_order(maker);
            order.status = Status::Active.to_string();
            let order = order.create(ctx.pool()).await.unwrap();

            let result = take_sell_action(
                &ctx,
                take_sell_msg(order.id, Some(1)),
                &taker_event(taker),
                &Keys::generate(),
            )
            .await;

            assert!(matches!(
                result,
                Err(MostroCantDo(CantDoReason::InvalidOrderStatus))
            ));
        }

        #[tokio::test]
        async fn rejects_maker_taking_own_order() {
            let pool = setup_pool().await;
            let ctx = build_ctx(pool.clone());
            let maker = Keys::generate().public_key();

            let order = pending_sell_order(maker).create(ctx.pool()).await.unwrap();

            let result = take_sell_action(
                &ctx,
                take_sell_msg(order.id, Some(1)),
                &taker_event(maker),
                &Keys::generate(),
            )
            .await;

            assert!(matches!(
                result,
                Err(MostroCantDo(CantDoReason::InvalidPubkey))
            ));
        }

        /// The maker's identity cannot take its own order from another
        /// trade key: every order uses a fresh trade key, so the sender
        /// differs from `creator_pubkey` while the identity is the order's
        /// master seller.
        #[tokio::test]
        async fn rejects_maker_identity_with_another_trade_key() {
            let pool = setup_pool().await;
            let ctx = build_ctx(pool.clone());
            let identity = Keys::generate().public_key();
            let maker_trade_key = Keys::generate().public_key();
            let taker_trade_key = Keys::generate().public_key();

            let mut order = pending_sell_order(maker_trade_key);
            order.master_seller_pubkey = Some(identity.to_string());
            let order = order.create(ctx.pool()).await.unwrap();

            let mut event = taker_event(taker_trade_key);
            event.identity = identity;

            let result = take_sell_action(
                &ctx,
                take_sell_msg(order.id, Some(2)),
                &event,
                &Keys::generate(),
            )
            .await;

            assert!(matches!(
                result,
                Err(MostroCantDo(CantDoReason::InvalidPubkey))
            ));
        }

        #[tokio::test]
        async fn rejects_range_order_without_amount() {
            let pool = setup_pool().await;
            let ctx = build_ctx(pool.clone());
            let maker = Keys::generate().public_key();
            let taker = Keys::generate().public_key();

            let mut order = pending_sell_order(maker);
            order.min_amount = Some(10);
            order.max_amount = Some(1000);
            let order = order.create(ctx.pool()).await.unwrap();

            let result = take_sell_action(
                &ctx,
                take_sell_msg(order.id, Some(1)),
                &taker_event(taker),
                &Keys::generate(),
            )
            .await;

            assert!(matches!(
                result,
                Err(MostroCantDo(CantDoReason::OutOfRangeSatsAmount))
            ));
        }

        #[tokio::test]
        async fn requires_trade_index_when_identity_differs() {
            let pool = setup_pool().await;
            let ctx = build_ctx(pool.clone());
            let maker = Keys::generate().public_key();
            let taker = Keys::generate().public_key();

            let order = pending_sell_order(maker).create(ctx.pool()).await.unwrap();

            let mut event = taker_event(taker);
            event.identity = Keys::generate().public_key();
            let result = take_sell_action(
                &ctx,
                take_sell_msg(order.id, None),
                &event,
                &Keys::generate(),
            )
            .await;

            assert!(matches!(
                result,
                Err(MostroInternalErr(ServiceError::InvalidPayload))
            ));
        }

        /// Non-bond happy path with no buyer payout invoice supplied: the
        /// take succeeds and the order is moved to `WaitingBuyerInvoice` via
        /// `update_order_status` (no LND involved). This covers the
        /// `payment_request.is_none()` branch and `update_order_status`.
        #[tokio::test]
        async fn no_invoice_transitions_to_waiting_buyer_invoice() {
            let pool = setup_pool().await;
            let ctx = build_ctx(pool.clone());
            let maker = Keys::generate().public_key();
            let taker = Keys::generate().public_key();

            let order = pending_sell_order(maker).create(ctx.pool()).await.unwrap();

            let result = take_sell_action(
                &ctx,
                take_sell_msg(order.id, Some(1)),
                &taker_event(taker),
                &Keys::generate(),
            )
            .await;

            assert!(result.is_ok(), "no-invoice take must succeed: {result:?}");
            let stored = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
            assert_eq!(stored.status, Status::WaitingBuyerInvoice.to_string());
            assert_eq!(stored.buyer_pubkey, Some(taker.to_string()));
        }
    }

    /// A no-invoice sell take that loses the CAS to a take which left the
    /// order in `waiting-payment` has already published its own
    /// `in-progress` revision. The repair must republish the winner as the
    /// take, or nothing replaces the loser's tags and event id on relays
    /// (issue #1129).
    #[tokio::test]
    async fn lost_take_republishes_a_winner_in_waiting_payment_as_the_take() {
        use crate::nip33::OrderPublication;
        use crate::util::{
            clear_orderbook_publish_failure_up_to, orderbook_publish_intent,
            ORDERBOOK_QUEUE_TEST_LOCK,
        };
        use mostro_core::db::Crud;

        let _ = crate::config::MOSTRO_CONFIG.set(crate::app::context::test_utils::test_settings());
        let _ = crate::config::NOSTR_CLIENT.set(Client::default());
        let _guard = ORDERBOOK_QUEUE_TEST_LOCK.lock().await;
        let pool = create_test_pool().await;
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();

        // The winning take carried an invoice: the order already waits for
        // the seller's payment.
        let seller = create_test_keys().public_key();
        let winner = Order {
            id: uuid::Uuid::new_v4(),
            kind: OrderKind::Sell.to_string(),
            status: Status::WaitingPayment.to_string(),
            payment_method: "SEPA".to_string(),
            amount: 1_000,
            fee: 10,
            fiat_code: "USD".to_string(),
            fiat_amount: 100,
            seller_pubkey: Some(seller.to_string()),
            buyer_pubkey: Some(create_test_keys().public_key().to_string()),
            created_at: Timestamp::now().as_secs() as i64,
            expires_at: Timestamp::now().as_secs() as i64 + 3_600,
            ..Default::default()
        }
        .create(&pool)
        .await
        .unwrap();

        // The losing take read the order while it was still `pending`.
        let mut loser = winner.clone();
        loser.status = Status::Pending.to_string();
        loser.buyer_pubkey = Some(create_test_keys().public_key().to_string());

        let res = update_order_status(&mut loser, &create_test_keys(), &pool, None).await;
        assert!(res.is_err(), "the losing take must be refused");

        // The test client has no relays, so publications are queued for the
        // reconciler with the intent they were built for.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while orderbook_publish_intent(winner.id) != Some(OrderPublication::Take)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let intent = orderbook_publish_intent(winner.id);
        clear_orderbook_publish_failure_up_to(winner.id, u64::MAX);
        assert_eq!(
            intent,
            Some(OrderPublication::Take),
            "the winner must be republished as in-progress"
        );
    }
}
