//! This module handles dispute-related functionality for the P2P trading system.
//! It provides mechanisms for users to initiate disputes, notify counterparties,
//! and publish dispute events to the network.

use crate::app::context::{AppContext, OrderLockGuard};
use crate::db::{find_dispute_by_order_id, find_optional_dispute_by_order_id};
use crate::nip33::{create_dispute_event_tags, new_dispute_event};
use crate::util::{enqueue_order_msg, get_order};
use mostro_core::prelude::*;
use nostr_sdk::prelude::*;
use std::str::FromStr;

use mostro_core::db::Crud;
use sqlx::{Pool, Sqlite};
use uuid::Uuid;

/// Publishes a dispute event to the Nostr network.
///
/// Creates and publishes a NIP-33 replaceable event containing dispute details,
/// including status, initiator (`buyer` or `seller`), and application metadata.
pub(crate) async fn publish_dispute_event(
    ctx: &AppContext,
    dispute: &Dispute,
    my_keys: &Keys,
    is_buyer_dispute: bool,
) -> Result<(), MostroError> {
    let event = build_dispute_event(ctx, dispute, my_keys, is_buyer_dispute)?;
    send_dispute_event(ctx, &event, dispute.id).await
}

/// Builds the kind-38386 revision for `dispute` without sending it.
///
/// Building is what stamps the revision's `created_at`
/// ([`new_dispute_event`] keeps it strictly increasing per dispute), so
/// between two revisions of one dispute the relays keep the one built last,
/// whatever order they are sent in.
pub(crate) fn build_dispute_event(
    ctx: &AppContext,
    dispute: &Dispute,
    my_keys: &Keys,
    is_buyer_dispute: bool,
) -> Result<Event, MostroError> {
    // Create initiator string
    let initiator = match is_buyer_dispute {
        true => "buyer",
        false => "seller",
    };

    // Create tags for the dispute event (includes SQLite open time as
    // `created_at`; Nostr event.created_at remains "signed now").
    let tags = create_dispute_event_tags(
        dispute.status.as_str(),
        initiator,
        dispute.created_at,
        ctx.settings().mostro.name.as_deref(),
    );

    // Create a new NIP-33 replaceable event (kind 38386 for disputes)
    // Empty content string as the information is in the tags
    new_dispute_event(my_keys, "", dispute.id.to_string(), tags)
        .map_err(|_| MostroInternalErr(ServiceError::DisputeEventError))
}

/// Stamps a kind-38386 revision of a dispute of the order `held` locks.
///
/// [`new_dispute_event`] stamps revisions in call order, and relays keep
/// the newest stamp. A path that commits a transition of a dispute that
/// already exists stamps its revision through here, under the order lock
/// it took before reading the dispute, so stamps follow the order in which
/// the transitions were committed (#1139). Requiring the guard keeps the
/// lock alive from that read to this stamp: the compiler rejects a guard
/// dropped earlier. Send the event after releasing the lock.
pub(crate) fn stamp_dispute_revision(
    held: &OrderLockGuard,
    order_id: Uuid,
    my_keys: &Keys,
    dispute_id: Uuid,
    tags: Tags,
) -> Result<Event, MostroError> {
    debug_assert_eq!(
        held.order_id(),
        order_id,
        "a dispute revision is stamped under its own order's lock"
    );
    new_dispute_event(my_keys, "", dispute_id.to_string(), tags)
        .map_err(|e| MostroInternalErr(ServiceError::NostrError(e.to_string())))
}

/// Sends a kind-38386 revision built by [`build_dispute_event`].
pub(crate) async fn send_dispute_event(
    ctx: &AppContext,
    event: &Event,
    dispute_id: Uuid,
) -> Result<(), MostroError> {
    tracing::info!("Publishing dispute event: {:#?}", event);

    // Get nostr client from context and publish the event
    let client = ctx.nostr_client();
    match client.send_event(event).await {
        Ok(_) => {
            tracing::info!(
                "Successfully published dispute event for dispute ID: {}",
                dispute_id
            );
            Ok(())
        }
        Err(e) => {
            tracing::error!("Failed to send dispute event: {}", e);
            Err(MostroInternalErr(ServiceError::NostrError(e.to_string())))
        }
    }
}

/// Gets information about the counterparty in a dispute.
///
/// Returns:
/// - Ok(true) if the dispute was initiated by the buyer
/// - Ok(false) if initiated by the seller
/// - Err(CantDoReason::InvalidPubkey) if the sender matches neither party
fn get_counterpart_info(sender: &str, buyer: &str, seller: &str) -> Result<bool, CantDoReason> {
    match sender {
        s if s == buyer => Ok(true),   // buyer is initiator
        s if s == seller => Ok(false), // seller is initiator
        _ => Err(CantDoReason::InvalidPubkey),
    }
}

/// Validates and retrieves an order from the database.
///
/// Checks that:
/// - The order exists
/// - The order status allows disputes (Active or FiatSent)
async fn get_valid_order(ctx: &AppContext, msg: &Message) -> Result<Order, MostroError> {
    // Try to fetch the order from the database
    let order = get_order(msg, ctx.pool()).await?;

    // Check if the order status is Active or FiatSent
    if order.check_status(Status::Active).is_err() && order.check_status(Status::FiatSent).is_err()
    {
        return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
    }

    Ok(order)
}

async fn notify_dispute_to_users(
    dispute: &Dispute,
    msg: &Message,
    order_id: Uuid,
    counterpart_pubkey: PublicKey,
    initiator_pubkey: PublicKey,
) -> Result<(), MostroError> {
    // Message to counterpart
    enqueue_order_msg(
        msg.get_inner_message_kind().request_id,
        Some(order_id),
        Action::DisputeInitiatedByPeer,
        Some(Payload::Dispute(dispute.clone().id, None)),
        counterpart_pubkey,
        None,
    )
    .await;

    // Message to dispute initiator
    enqueue_order_msg(
        msg.get_inner_message_kind().request_id,
        Some(order_id),
        Action::DisputeInitiatedByYou,
        Some(Payload::Dispute(dispute.clone().id, None)),
        initiator_pubkey,
        None,
    )
    .await;

    Ok(())
}

/// Persists a new dispute and the order's dispute state in one transaction.
///
/// The dispute row and the order's flag + status land together or not at
/// all: either half alone strands the order (#921).
///
/// Raw sqlx because `Crud::create`/`update` take `&Pool<Sqlite>`, not an
/// executor, so they cannot join a transaction. sqlx-crud, which
/// mostro-core#154 replaced, was generic over the executor; this works
/// around what that rewrite narrowed. The column list mirrors
/// `Crud::create`'s, so a new `disputes` column upstream has to be added
/// here too — until an executor-generic `Crud` makes this call site
/// unnecessary.
pub(crate) async fn persist_dispute(
    pool: &Pool<Sqlite>,
    dispute: &Dispute,
    order: &Order,
) -> Result<(), MostroError> {
    let db_err = |e: sqlx::Error| MostroInternalErr(ServiceError::DbAccessError(e.to_string()));
    let mut tx = pool.begin().await.map_err(db_err)?;
    sqlx::query(
        "INSERT INTO disputes (id, order_id, status, order_previous_status, solver_pubkey, \
         created_at, taken_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(dispute.id)
    .bind(dispute.order_id)
    .bind(&dispute.status)
    .bind(&dispute.order_previous_status)
    .bind(&dispute.solver_pubkey)
    .bind(dispute.created_at)
    .bind(dispute.taken_at)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    // Only what `setup_dispute` changed, not the whole row from a snapshot,
    // and only if the order is still in the status `get_valid_order` admitted
    // — `dispute.order_previous_status` is that status. Another user message
    // cannot commit in between: the event loop awaits each handler before it
    // reads the next event. Two tasks of our own can, and both move an
    // `Active` order to `Canceled` — the scheduler's
    // `enforce_escrow_deadline_pass`, and `hold_invoice_canceled` on the LND
    // invoice subscription once the escrow deadline has passed. Matching on
    // `id` alone would drag such an order back to `Dispute`; a miss rolls the
    // inserted row back with it.
    let updated = sqlx::query(
        "UPDATE orders SET status = ?, buyer_dispute = ?, seller_dispute = ? \
         WHERE id = ? AND status = ?",
    )
    .bind(&order.status)
    .bind(order.buyer_dispute)
    .bind(order.seller_dispute)
    .bind(order.id)
    .bind(&dispute.order_previous_status)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    if updated.rows_affected() != 1 {
        return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
    }
    tx.commit().await.map_err(db_err)?;
    Ok(())
}

/// Move an order into dispute without touching its dispute row, if it is
/// still in `expected_status`: only `status` and the two dispute flags are
/// written, not the whole row.
///
/// For the escrow-deadline guardian resuming a dispute whose row already
/// exists (#1139). The guardian runs in its own task, so a release can
/// commit between its read and this write; a miss returns
/// `NotAllowedByStatus` and writes nothing.
pub(crate) async fn cas_order_dispute_flags(
    pool: &Pool<Sqlite>,
    order: &Order,
    expected_status: &str,
) -> Result<(), MostroError> {
    let updated = sqlx::query(
        "UPDATE orders SET status = ?, buyer_dispute = ?, seller_dispute = ? \
         WHERE id = ? AND status = ?",
    )
    .bind(&order.status)
    .bind(order.buyer_dispute)
    .bind(order.seller_dispute)
    .bind(order.id)
    .bind(expected_status)
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    if updated.rows_affected() != 1 {
        return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
    }
    Ok(())
}

/// Main handler for dispute actions.
///
/// This function:
/// 1. Validates the order and dispute status
/// 2. Atomically persists the new dispute record and the order's dispute
///    state (see `persist_dispute`)
/// 3. Notifies both parties
/// 4. Publishes the dispute event to the network
pub async fn dispute_action(
    ctx: &AppContext,
    msg: Message,
    event: &UnwrappedMessage,
    my_keys: &Keys,
) -> Result<(), MostroError> {
    let pool = ctx.pool();
    let order_id = if let Some(order_id) = msg.get_inner_message_kind().id {
        order_id
    } else {
        return Err(MostroCantDo(CantDoReason::NotFound));
    };
    // The escrow-deadline guardian moves an `active` order to `canceled`
    // from its own task, and refunds the escrow once it has. Hold the order
    // from the reads below until `persist_dispute` commits, so a dispute is
    // never opened on an escrow the guardian is about to refund.
    let Some(_order_lock) = ctx.order_locks().lock_for_handler(order_id).await else {
        tracing::warn!("dispute: order {order_id} stayed locked by a scheduler job; refusing");
        return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
    };
    // Check dispute for this order id is yet present.
    if find_dispute_by_order_id(pool, order_id).await.is_ok() {
        return Err(MostroInternalErr(ServiceError::DisputeAlreadyExists));
    }
    // Get and validate order
    let mut order = get_valid_order(ctx, &msg).await?;
    // Get seller and buyer pubkeys
    let (seller, buyer) = match (&order.seller_pubkey, &order.buyer_pubkey) {
        (Some(seller), Some(buyer)) => (seller.to_owned(), buyer.to_owned()),
        (None, _) => return Err(MostroInternalErr(ServiceError::InvalidPubkey)),
        (_, None) => return Err(MostroInternalErr(ServiceError::InvalidPubkey)),
    };
    // Get message sender
    let message_sender = event.sender.to_string();
    // Get counterpart info
    let is_buyer_dispute = match get_counterpart_info(&message_sender, &buyer, &seller) {
        Ok(is_buyer_dispute) => is_buyer_dispute,
        Err(cause) => return Err(MostroCantDo(cause)),
    };

    // Create new dispute record
    let dispute = Dispute::new(order_id, order.status.clone());

    // Setup dispute. `setup_dispute` leaves `order.status` dirty on `Err`;
    // returning here keeps that out of the database.
    order
        .setup_dispute(is_buyer_dispute)
        .map_err(MostroCantDo)?;

    // The dispute row and the order's flag + status land together or not at
    // all: either half alone strands the order (#921).
    persist_dispute(pool, &dispute, &order).await?;

    // Get pubkeys of initiator and counterpart
    let (initiator_pubkey, counterpart_pubkey) = if is_buyer_dispute {
        (
            &order
                .get_buyer_pubkey()
                .map_err(|_| MostroInternalErr(ServiceError::InvalidPubkey))?,
            &order
                .get_seller_pubkey()
                .map_err(|_| MostroInternalErr(ServiceError::InvalidPubkey))?,
        )
    } else {
        (
            &order
                .get_seller_pubkey()
                .map_err(|_| MostroInternalErr(ServiceError::InvalidPubkey))?,
            &order
                .get_buyer_pubkey()
                .map_err(|_| MostroInternalErr(ServiceError::InvalidPubkey))?,
        )
    };

    notify_dispute_to_users(
        &dispute,
        &msg,
        order_id,
        *counterpart_pubkey,
        *initiator_pubkey,
    )
    .await?;

    // Publish dispute event to network
    publish_dispute_event(ctx, &dispute, my_keys, is_buyer_dispute)
        .await
        .map_err(|_| MostroInternalErr(ServiceError::DisputeEventError))?;

    Ok(())
}

/// Closes a dispute once the order it belongs to has been resolved.
///
/// This is a best-effort operation: if the dispute update or event publishing fails,
/// errors are logged but not propagated, since the primary order operation has already
/// succeeded. That is also why the callers past an irreversible Lightning effect can
/// use it — an early return there would strand the order's bonds and its payout.
/// The solver is notified via DM after a user resolution. Admin settlement
/// notifications are sent by the admin handler, not duplicated here.
///
/// # Arguments
/// * `ctx` - Application context containing the database pool and Nostr client
/// * `order` - The order associated with the dispute
/// * `new_status` - The outcome being recorded: `Released` when the seller
///   releases, `CooperativelyCanceled` after a cooperative cancel, `Settled` when a
///   solver admin-settles. The status is what distinguishes a resolution the
///   users reached themselves from one a solver decided.
/// * `my_keys` - Mostro's keys for signing the dispute event
/// * `context` - Description of the resolution context for logging (e.g., "cooperative cancel")
pub async fn close_dispute_after_resolution(
    ctx: &AppContext,
    order: &Order,
    new_status: DisputeStatus,
    my_keys: &Keys,
    context: &str,
) {
    // The escrow-deadline guardian, the solver take and `admin-cancel`
    // stamp their revisions of this dispute under the order lock (#1139).
    // Waiting for it means this close reads the dispute after them and
    // stamps its own revision later, so the relays keep the resolution.
    // The lock is released before the relay send, since building the
    // event is what stamps it.
    let order_lock = ctx.order_locks().lock(order.id).await;
    let event =
        close_dispute_under_lock(ctx, &order_lock, order, new_status, my_keys, context).await;
    drop(order_lock);
    if let Some(event) = event {
        send_dispute_close_event(ctx, &event).await;
    }
}

/// [`close_dispute_after_resolution`] for a caller that already holds the
/// order lock, such as the cancel handler. The lock is not reentrant, so
/// taking it again here would wait forever; the caller's guard is used
/// instead, and the event is sent while the caller still holds it.
pub(crate) async fn close_dispute_after_resolution_locked(
    ctx: &AppContext,
    held: &OrderLockGuard,
    order: &Order,
    new_status: DisputeStatus,
    my_keys: &Keys,
    context: &str,
) {
    if let Some(event) =
        close_dispute_under_lock(ctx, held, order, new_status, my_keys, context).await
    {
        send_dispute_close_event(ctx, &event).await;
    }
}

async fn send_dispute_close_event(ctx: &AppContext, event: &Event) {
    let client = ctx.nostr_client();
    tracing::info!("Publishing dispute close event: {:#?}", event);
    if let Err(e) = client.send_event(event).await {
        tracing::error!("Failed to publish dispute close event: {}", e);
    }
}

/// Records `new_status` on the order's dispute, queues the solver's notice
/// and stamps the closing revision under `held`. Returns the revision to
/// send, or `None` when there is no dispute or nothing was written.
async fn close_dispute_under_lock(
    ctx: &AppContext,
    held: &OrderLockGuard,
    order: &Order,
    new_status: DisputeStatus,
    my_keys: &Keys,
    context: &str,
) -> Option<Event> {
    let pool = ctx.pool();
    let mut dispute = match find_optional_dispute_by_order_id(pool, order.id).await {
        Ok(dispute) => dispute?,
        Err(e) => {
            tracing::error!(
                "Failed to load the dispute row for order {} after {}: {}",
                order.id,
                context,
                e
            );
            return None;
        }
    };
    let dispute_id = dispute.id;
    let opened_at = dispute.created_at;

    // Clone solver_pubkey before update, as dispute.update() consumes the struct
    let solver_pubkey_opt = dispute.solver_pubkey.clone();

    dispute.status = new_status.to_string();

    if let Err(e) = dispute.update(pool).await {
        tracing::error!(
            "Failed to update dispute {} status after {}: {}",
            dispute_id,
            context,
            e
        );
        return None;
    }
    tracing::info!(
        "Dispute {} closed after {} of order {}",
        dispute_id,
        context,
        order.id
    );

    // Determine who initiated the dispute for the event tag
    let dispute_initiator = match (order.seller_dispute, order.buyer_dispute) {
        (true, false) => "seller",
        (false, true) => "buyer",
        _ => {
            tracing::warn!(
                "Dispute {} for order {} has inconsistent dispute flags (seller={}, buyer={}); \
                publishing initiator as 'unknown'",
                dispute_id,
                order.id,
                order.seller_dispute,
                order.buyer_dispute
            );
            "unknown"
        }
    };

    // Publish updated dispute event to Nostr so admin clients see it as resolved
    let tags = create_dispute_event_tags(
        new_status.to_string(),
        dispute_initiator,
        opened_at,
        ctx.settings().mostro.name.as_deref(),
    );

    // Stamped before the solver is told, like every other revision.
    let event = match stamp_dispute_revision(held, order.id, my_keys, dispute_id, tags) {
        Ok(event) => Some(event),
        Err(e) => {
            tracing::error!(
                "Failed to create dispute close event for dispute {}: {}",
                dispute_id,
                e
            );
            None
        }
    };

    // --- NOTIFY SOLVER ---
    let solver_action = match new_status {
        DisputeStatus::CooperativelyCanceled => Some(Action::CooperativeCancelAccepted),
        DisputeStatus::SellerRefunded => Some(Action::CooperativeCancelAccepted),
        DisputeStatus::Released => Some(Action::Released),
        DisputeStatus::Settled | DisputeStatus::Initiated | DisputeStatus::InProgress => None,
    };

    if let (Some(action), Some(pk_str)) = (solver_action, solver_pubkey_opt.as_ref()) {
        match PublicKey::from_str(pk_str) {
            Ok(solver_pubkey) => {
                enqueue_order_msg(
                    None,
                    Some(order.id),
                    action,
                    Some(Payload::Dispute(dispute_id, None)),
                    solver_pubkey,
                    None,
                )
                .await;
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to parse solver pubkey for dispute {} on order {}: {}",
                    dispute_id,
                    order.id,
                    e
                );
            }
        }
    }

    event
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::context::test_utils::{test_settings, TestContextBuilder};
    use crate::config::MESSAGE_QUEUES;
    use nostr_sdk::prelude::Keys;
    use sqlx::SqlitePool;
    use std::sync::Arc;

    async fn create_test_pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        pool
    }

    fn build_ctx(pool: &SqlitePool) -> AppContext {
        // The publish path reads the global config (event expiration);
        // seed it once, ignoring the error when another test already did.
        let _ = crate::config::MOSTRO_CONFIG.set(test_settings());
        TestContextBuilder::new()
            .with_pool(Arc::new(pool.clone()))
            .with_settings(test_settings())
            .build()
    }

    /// Build an `UnwrappedMessage` whose trade key (rumor author / `sender`)
    /// is `sender`. The identity key is generated separately, mirroring the
    /// dual-key flow used by the cancel tests.
    fn create_event(sender: PublicKey) -> UnwrappedMessage {
        UnwrappedMessage {
            message: Message::new_order(None, Some(1), None, Action::Dispute, None),
            signature: None,
            sender,
            identity: Keys::generate().public_key(),
            created_at: Timestamp::now(),
        }
    }

    fn create_order(buyer: Option<PublicKey>, seller: Option<PublicKey>, status: Status) -> Order {
        Order {
            id: uuid::Uuid::new_v4(),
            status: status.to_string(),
            kind: mostro_core::order::Kind::Sell.to_string(),
            fiat_code: "USD".to_string(),
            creator_pubkey: seller.map(|p| p.to_string()).unwrap_or_default(),
            seller_pubkey: seller.map(|p| p.to_string()),
            buyer_pubkey: buyer.map(|p| p.to_string()),
            amount: 21_000,
            ..Default::default()
        }
    }

    fn dispute_msg_for(order_id: Option<uuid::Uuid>) -> Message {
        Message::new_order(order_id, Some(1), None, Action::Dispute, None)
    }

    #[test]
    fn get_counterpart_info_identifies_initiator_and_rejects_stranger() {
        let buyer = "buyer-pubkey";
        let seller = "seller-pubkey";

        assert_eq!(get_counterpart_info(buyer, buyer, seller), Ok(true));
        assert_eq!(get_counterpart_info(seller, buyer, seller), Ok(false));
        assert_eq!(
            get_counterpart_info("stranger", buyer, seller),
            Err(CantDoReason::InvalidPubkey)
        );
    }

    #[tokio::test]
    async fn dispute_action_without_order_id_returns_not_found() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let sender = Keys::generate().public_key();
        let event = create_event(sender);

        let result = dispute_action(&ctx, dispute_msg_for(None), &event, &Keys::generate()).await;

        assert!(matches!(result, Err(MostroCantDo(CantDoReason::NotFound))));
    }

    #[tokio::test]
    async fn dispute_action_with_unknown_order_id_returns_not_found() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let sender = Keys::generate().public_key();
        let event = create_event(sender);

        let result = dispute_action(
            &ctx,
            dispute_msg_for(Some(uuid::Uuid::new_v4())),
            &event,
            &Keys::generate(),
        )
        .await;

        assert!(matches!(result, Err(MostroCantDo(CantDoReason::NotFound))));
    }

    #[tokio::test]
    async fn dispute_action_rejects_order_that_already_has_a_dispute() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();

        let order = create_order(Some(buyer), Some(seller), Status::Active)
            .create(&pool)
            .await
            .unwrap();
        Dispute::new(order.id, order.status.clone())
            .create(&pool)
            .await
            .unwrap();

        let event = create_event(buyer);
        let result = dispute_action(
            &ctx,
            dispute_msg_for(Some(order.id)),
            &event,
            &Keys::generate(),
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::DisputeAlreadyExists))
        ));
    }

    #[tokio::test]
    async fn dispute_action_rejects_order_with_dispute_flag_but_no_dispute_row() {
        // #848 made a `setup_dispute` failure reach the client instead of
        // being swallowed. That arm needs an order whose dispute flag is
        // already set with no matching `disputes` row: the normal
        // double-dispute path trips the `DisputeAlreadyExists` guard above
        // and never reaches `setup_dispute`.
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();

        let order = create_order(Some(buyer), Some(seller), Status::Active)
            .create(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE orders SET buyer_dispute = 1 WHERE id = ?1")
            .bind(order.id)
            .execute(&pool)
            .await
            .unwrap();

        let event = create_event(buyer);
        let err = dispute_action(
            &ctx,
            dispute_msg_for(Some(order.id)),
            &event,
            &Keys::generate(),
        )
        .await
        .expect_err("inconsistent dispute state must be rejected");

        assert!(matches!(
            err,
            MostroCantDo(CantDoReason::DisputeCreationError)
        ));

        // The behaviour #848 changed: the old code created the row anyway.
        // `find_dispute_by_order_id` uses `fetch_one`, so a missing row is
        // `Err`, not `Ok(None)`.
        assert!(find_dispute_by_order_id(&pool, order.id).await.is_err());

        // Nothing was persisted before the early return.
        let stored = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(stored.status, Status::Active.to_string());
        assert!(stored.buyer_dispute);
        assert!(!stored.seller_dispute);
    }

    #[tokio::test]
    async fn dispute_action_rejects_order_with_non_disputable_status() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();

        let order = create_order(Some(buyer), Some(seller), Status::Pending)
            .create(&pool)
            .await
            .unwrap();

        let event = create_event(buyer);
        let result = dispute_action(
            &ctx,
            dispute_msg_for(Some(order.id)),
            &event,
            &Keys::generate(),
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::NotAllowedByStatus))
        ));
    }

    #[tokio::test]
    async fn dispute_action_rejects_order_missing_seller_pubkey() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();

        let order = create_order(Some(buyer), None, Status::Active)
            .create(&pool)
            .await
            .unwrap();

        let event = create_event(buyer);
        let result = dispute_action(
            &ctx,
            dispute_msg_for(Some(order.id)),
            &event,
            &Keys::generate(),
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::InvalidPubkey))
        ));
    }

    #[tokio::test]
    async fn dispute_action_rejects_order_missing_buyer_pubkey() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let seller = Keys::generate().public_key();

        let order = create_order(None, Some(seller), Status::Active)
            .create(&pool)
            .await
            .unwrap();

        let event = create_event(seller);
        let result = dispute_action(
            &ctx,
            dispute_msg_for(Some(order.id)),
            &event,
            &Keys::generate(),
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::InvalidPubkey))
        ));
    }

    #[tokio::test]
    async fn dispute_action_rejects_sender_that_is_not_a_party() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();

        let order = create_order(Some(buyer), Some(seller), Status::Active)
            .create(&pool)
            .await
            .unwrap();

        let intruder = Keys::generate().public_key();
        let event = create_event(intruder);
        let result = dispute_action(
            &ctx,
            dispute_msg_for(Some(order.id)),
            &event,
            &Keys::generate(),
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidPubkey))
        ));
    }

    /// The escrow-deadline guardian holds the order while it cancels the
    /// trade, before refunding its escrow. A dispute must wait for it, then
    /// be refused: never a dispute over a refunded escrow.
    #[tokio::test]
    async fn dispute_action_waits_for_the_escrow_guardian_and_refuses_its_cancel() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();
        let order = create_order(Some(buyer), Some(seller), Status::Active)
            .create(&pool)
            .await
            .unwrap();

        // The guardian holds the order.
        let guardian_lock = ctx.order_locks().lock(order.id).await;

        let handler = {
            let ctx = ctx.clone();
            tokio::spawn(async move {
                let event = create_event(buyer);
                dispute_action(
                    &ctx,
                    dispute_msg_for(Some(order.id)),
                    &event,
                    &Keys::generate(),
                )
                .await
            })
        };
        let queued = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while ctx.order_locks().contenders(order.id) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(
            queued.is_ok() && !handler.is_finished(),
            "the dispute must wait for the order lock the guardian holds"
        );

        // The guardian stores `canceled`, then lets go.
        sqlx::query("UPDATE orders SET status = 'canceled' WHERE id = ?")
            .bind(order.id)
            .execute(&pool)
            .await
            .unwrap();
        drop(guardian_lock);

        let result = handler.await.unwrap();
        assert!(matches!(result, Err(MostroCantDo(_))), "{result:?}");
        let stored = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(stored.status, Status::Canceled.to_string());
        assert!(find_dispute_by_order_id(&pool, order.id).await.is_err());
    }

    /// Full buyer-initiated flow on an `Active` order. All DB side effects
    /// (order flags/status, dispute row) and both queue notifications happen
    /// before the final Nostr publish, which fails offline (default client
    /// with no relays), so the handler ends in `DisputeEventError`. The
    /// publish-success branch of `publish_dispute_event` is unreachable in
    /// unit tests.
    #[tokio::test]
    async fn dispute_action_buyer_initiated_flow_persists_dispute_and_notifies() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();

        let order = create_order(Some(buyer), Some(seller), Status::Active)
            .create(&pool)
            .await
            .unwrap();

        let event = create_event(buyer);
        let result = dispute_action(
            &ctx,
            dispute_msg_for(Some(order.id)),
            &event,
            &Keys::generate(),
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::DisputeEventError))
        ));

        // Order flags and status were persisted before the publish failed
        let stored_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert!(stored_order.buyer_dispute);
        assert!(!stored_order.seller_dispute);
        assert_eq!(stored_order.status, Status::Dispute.to_string());

        // Dispute row was created preserving the previous order status
        let dispute = find_dispute_by_order_id(&pool, order.id).await.unwrap();
        assert_eq!(dispute.status, DisputeStatus::Initiated.to_string());
        assert_eq!(dispute.order_previous_status, Status::Active.to_string());

        // Both parties were notified (queue is global; filter by order id)
        let queue = MESSAGE_QUEUES.queue_order_msg.read().await;
        let notifications: Vec<_> = queue
            .iter()
            .filter(|(m, _)| m.get_inner_message_kind().id == Some(order.id))
            .collect();
        assert_eq!(notifications.len(), 2);
        assert!(notifications.iter().any(|(m, dest)| {
            m.get_inner_message_kind().action == Action::DisputeInitiatedByPeer && *dest == seller
        }));
        assert!(notifications.iter().any(|(m, dest)| {
            m.get_inner_message_kind().action == Action::DisputeInitiatedByYou && *dest == buyer
        }));
    }

    #[tokio::test]
    async fn dispute_action_seller_initiated_flow_on_fiat_sent_order() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();

        let order = create_order(Some(buyer), Some(seller), Status::FiatSent)
            .create(&pool)
            .await
            .unwrap();

        let event = create_event(seller);
        let result = dispute_action(
            &ctx,
            dispute_msg_for(Some(order.id)),
            &event,
            &Keys::generate(),
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::DisputeEventError))
        ));

        let stored_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert!(stored_order.seller_dispute);
        assert!(!stored_order.buyer_dispute);
        assert_eq!(stored_order.status, Status::Dispute.to_string());

        let dispute = find_dispute_by_order_id(&pool, order.id).await.unwrap();
        assert_eq!(dispute.order_previous_status, Status::FiatSent.to_string());

        let queue = MESSAGE_QUEUES.queue_order_msg.read().await;
        let notifications: Vec<_> = queue
            .iter()
            .filter(|(m, _)| m.get_inner_message_kind().id == Some(order.id))
            .collect();
        assert_eq!(notifications.len(), 2);
        assert!(notifications.iter().any(|(m, dest)| {
            m.get_inner_message_kind().action == Action::DisputeInitiatedByPeer && *dest == buyer
        }));
        assert!(notifications.iter().any(|(m, dest)| {
            m.get_inner_message_kind().action == Action::DisputeInitiatedByYou && *dest == seller
        }));
    }

    #[tokio::test]
    async fn close_dispute_after_resolution_is_noop_without_dispute_row() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();
        let order = create_order(Some(buyer), Some(seller), Status::Active);

        // No dispute row exists: must be a silent no-op
        close_dispute_after_resolution(
            &ctx,
            &order,
            DisputeStatus::Released,
            &Keys::generate(),
            "release",
        )
        .await;

        assert!(find_dispute_by_order_id(&pool, order.id).await.is_err());
    }

    /// Consistent flags (`seller_dispute` only) resolve to the "seller"
    /// initiator branch; the dispute row is updated even though the final
    /// event publish fails offline (error is only logged).
    #[tokio::test]
    async fn close_dispute_after_resolution_updates_dispute_status() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();

        let mut order = create_order(Some(buyer), Some(seller), Status::Dispute);
        order.seller_dispute = true;
        let order = order.create(&pool).await.unwrap();
        Dispute::new(order.id, Status::Active.to_string())
            .create(&pool)
            .await
            .unwrap();

        close_dispute_after_resolution(
            &ctx,
            &order,
            DisputeStatus::CooperativelyCanceled,
            &Keys::generate(),
            "cooperative cancel",
        )
        .await;

        let dispute = find_dispute_by_order_id(&pool, order.id).await.unwrap();
        assert_eq!(
            dispute.status,
            DisputeStatus::CooperativelyCanceled.to_string()
        );
    }

    /// The escrow-deadline guardian announces the dispute it opened while
    /// holding the order lock (#1139). A close must wait for it, so its
    /// kind-38386 revision is built after the announcement's and replaces
    /// it on the relays, never the other way round.
    #[tokio::test]
    async fn close_dispute_after_resolution_waits_for_the_order_lock() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();
        let mut order = create_order(Some(buyer), Some(seller), Status::Dispute);
        order.buyer_dispute = true;
        let order = order.create(&pool).await.unwrap();
        Dispute::new(order.id, Status::FiatSent.to_string())
            .create(&pool)
            .await
            .unwrap();

        let guardian = ctx.order_locks().lock(order.id).await;
        let close = tokio::spawn({
            let (ctx, order) = (ctx.clone(), order.clone());
            async move {
                close_dispute_after_resolution(
                    &ctx,
                    &order,
                    DisputeStatus::Released,
                    &Keys::generate(),
                    "release",
                )
                .await
            }
        });
        let queued = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while ctx.order_locks().contenders(order.id) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(queued.is_ok(), "the close must wait for the order lock");
        assert_eq!(
            find_dispute_by_order_id(&pool, order.id)
                .await
                .unwrap()
                .status,
            DisputeStatus::Initiated.to_string(),
            "nothing is closed while the lock is held"
        );

        drop(guardian);
        close.await.unwrap();
        assert_eq!(
            find_dispute_by_order_id(&pool, order.id)
                .await
                .unwrap()
                .status,
            DisputeStatus::Released.to_string()
        );
    }

    /// Inconsistent flags (both unset) fall into the "unknown" initiator
    /// branch; the dispute status update must still be persisted.
    #[tokio::test]
    async fn close_dispute_after_resolution_handles_inconsistent_flags() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();

        // Neither dispute flag set: inconsistent with an existing dispute row
        let order = create_order(Some(buyer), Some(seller), Status::Dispute)
            .create(&pool)
            .await
            .unwrap();
        Dispute::new(order.id, Status::Active.to_string())
            .create(&pool)
            .await
            .unwrap();

        close_dispute_after_resolution(
            &ctx,
            &order,
            DisputeStatus::Released,
            &Keys::generate(),
            "release",
        )
        .await;

        let dispute = find_dispute_by_order_id(&pool, order.id).await.unwrap();
        assert_eq!(dispute.status, DisputeStatus::Released.to_string());
    }

    /// The `disputes` insert is made to fail deterministically by dropping the
    /// table: the order must not carry the dispute flag (nor the `Dispute`
    /// status) when the row that makes the dispute visible was not written.
    #[tokio::test]
    async fn dispute_action_leaves_the_order_untouched_when_the_dispute_row_fails() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();

        let order = create_order(Some(buyer), Some(seller), Status::Active)
            .create(&pool)
            .await
            .unwrap();

        sqlx::query("DROP TABLE disputes")
            .execute(&pool)
            .await
            .unwrap();

        let result = dispute_action(
            &ctx,
            dispute_msg_for(Some(order.id)),
            &create_event(buyer),
            &Keys::generate(),
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::DbAccessError(_)))
        ));

        let stored_order = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert!(!stored_order.buyer_dispute);
        assert!(!stored_order.seller_dispute);
        assert_eq!(stored_order.status, Status::Active.to_string());
    }

    /// The inverse window: the insert succeeds and the order update fails.
    /// Both writes are one transaction, so the row must roll back with it,
    /// from either status a dispute can be filed in. A trigger aborting any
    /// `orders` update injects the failure deterministically.
    #[tokio::test]
    async fn dispute_action_rolls_back_the_row_when_the_order_update_fails() {
        for status in [Status::Active, Status::FiatSent] {
            let pool = create_test_pool().await;
            let ctx = build_ctx(&pool);
            let buyer = Keys::generate().public_key();
            let seller = Keys::generate().public_key();
            let order = create_order(Some(buyer), Some(seller), status)
                .create(&pool)
                .await
                .unwrap();
            sqlx::query(
                "CREATE TRIGGER fail_order_update BEFORE UPDATE ON orders \
                 BEGIN SELECT RAISE(ABORT, 'injected'); END",
            )
            .execute(&pool)
            .await
            .unwrap();

            let result = dispute_action(
                &ctx,
                dispute_msg_for(Some(order.id)),
                &create_event(buyer),
                &Keys::generate(),
            )
            .await;

            assert!(
                matches!(
                    result,
                    Err(MostroInternalErr(ServiceError::DbAccessError(_)))
                ),
                "{status}: got {result:?}"
            );
            assert!(
                find_dispute_by_order_id(&pool, order.id).await.is_err(),
                "{status}: the dispute row must roll back with the failed order update"
            );
        }
    }

    /// The order update is guarded by the status `get_valid_order` admitted,
    /// so a transition that commits in between cannot be dragged back to
    /// `Dispute` — and the inserted row rolls back with the miss. Injected
    /// with a trigger that moves the order on as soon as the dispute row
    /// lands, inside this very transaction.
    #[tokio::test]
    async fn dispute_action_rolls_back_when_the_order_moved_on() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();

        let order = create_order(Some(buyer), Some(seller), Status::Active)
            .create(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER move_order_on AFTER INSERT ON disputes \
             BEGIN UPDATE orders SET status = 'settled-hold-invoice' WHERE id = NEW.order_id; END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let result = dispute_action(
            &ctx,
            dispute_msg_for(Some(order.id)),
            &create_event(buyer),
            &Keys::generate(),
        )
        .await;

        assert!(
            matches!(result, Err(MostroCantDo(CantDoReason::NotAllowedByStatus))),
            "a concurrent transition must refuse the dispute, got {result:?}"
        );
        assert!(
            find_dispute_by_order_id(&pool, order.id).await.is_err(),
            "the inserted row must roll back with the refused update"
        );
        let stored = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(stored.status, Status::Active.to_string());
        assert!(!stored.buyer_dispute);
    }

    /// When a dispute has a solver assigned and users resolve it via
    /// cooperative cancel (SellerRefunded), the solver must receive
    /// Action::CooperativeCancelAccepted so their client knows the case is closed.
    #[tokio::test]
    async fn close_dispute_after_resolution_notifies_solver() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();
        let solver = Keys::generate();

        let mut order = create_order(Some(buyer), Some(seller), Status::Dispute);
        order.seller_dispute = true;
        let order = order.create(&pool).await.unwrap();

        let mut dispute = Dispute::new(order.id, Status::Active.to_string());
        dispute.solver_pubkey = Some(solver.public_key().to_string());
        dispute.create(&pool).await.unwrap();

        close_dispute_after_resolution(
            &ctx,
            &order,
            DisputeStatus::CooperativelyCanceled,
            &Keys::generate(),
            "cooperative cancel",
        )
        .await;

        let queue = MESSAGE_QUEUES.queue_order_msg.read().await;
        let solver_msgs: Vec<_> = queue
            .iter()
            .filter(|(msg, dest)| {
                *dest == solver.public_key()
                    && msg.get_inner_message_kind().action == Action::CooperativeCancelAccepted
                    && msg.get_inner_message_kind().id == Some(order.id)
            })
            .collect();

        assert_eq!(solver_msgs.len(), 1);

        // Verify the payload contains the dispute_id
        let dispute = find_dispute_by_order_id(&pool, order.id).await.unwrap();
        let (msg, _) = solver_msgs[0];
        assert!(matches!(
            msg.get_inner_message_kind().payload,
            Some(Payload::Dispute(id, None)) if id == dispute.id
        ));
    }

    #[tokio::test]
    async fn close_dispute_after_resolution_does_not_duplicate_admin_settle_notification() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();
        let solver = Keys::generate();

        let mut order = create_order(Some(buyer), Some(seller), Status::Dispute);
        order.seller_dispute = true;
        let order = order.create(&pool).await.unwrap();

        let mut dispute = Dispute::new(order.id, Status::Active.to_string());
        dispute.solver_pubkey = Some(solver.public_key().to_string());
        dispute.create(&pool).await.unwrap();

        close_dispute_after_resolution(
            &ctx,
            &order,
            DisputeStatus::Settled,
            &Keys::generate(),
            "admin settle",
        )
        .await;

        let dispute = find_dispute_by_order_id(&pool, order.id).await.unwrap();
        assert_eq!(dispute.status, DisputeStatus::Settled.to_string());
        let queue = MESSAGE_QUEUES.queue_order_msg.read().await;
        assert!(queue.iter().all(|(msg, dest)| {
            *dest != solver.public_key() || msg.get_inner_message_kind().id != Some(order.id)
        }));
    }

    /// When no solver is assigned (solver_pubkey is None), no DM is queued.
    #[tokio::test]
    async fn close_dispute_after_resolution_skips_notification_without_solver() {
        let pool = create_test_pool().await;
        let ctx = build_ctx(&pool);
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();

        let mut order = create_order(Some(buyer), Some(seller), Status::Dispute);
        order.seller_dispute = true;
        let order = order.create(&pool).await.unwrap();
        Dispute::new(order.id, Status::Active.to_string())
            .create(&pool)
            .await
            .unwrap();

        close_dispute_after_resolution(
            &ctx,
            &order,
            DisputeStatus::SellerRefunded,
            &Keys::generate(),
            "cooperative cancel",
        )
        .await;

        let queue = MESSAGE_QUEUES.queue_order_msg.read().await;
        assert!(
            queue
                .iter()
                .all(|(msg, _)| msg.get_inner_message_kind().id != Some(order.id)),
            "No message should be queued when solver is not assigned"
        );
    }
}
