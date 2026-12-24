use crate::config::constants::{
    DEV_FEE_AUDIT_EVENT_KIND, DEV_FEE_AUDIT_EXPIRATION_DAYS, DEV_FEE_LIGHTNING_ADDRESS,
    DM_EVENT_KIND,
};
use crate::config::settings::{get_db_pool, Settings};
use crate::config::*;
use crate::db;
use crate::db::{claim_order_status, is_user_present};
use crate::escrow::EscrowBackend;
use crate::flow;
use crate::lightning;
use crate::lightning::invoice::is_valid_invoice;
use crate::messages;
use crate::nip33::{
    create_platform_tag_values, new_order_event_with_created_at, new_rating_event, order_to_tags,
    order_to_tags_for, OrderPublication,
};
use crate::Result;

use chrono::Duration;
use fedimint_tonic_lnd::lnrpc::invoice::InvoiceState;
use mostro_core::db::Crud;
use mostro_core::prelude::*;
use mostro_core::user::day_truncate;
use nostr_sdk::prelude::*;
use sqlx::Pool;
use sqlx::QueryBuilder;
use sqlx::Sqlite;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::fmt::Write;
use std::str::FromStr;
use tokio::sync::mpsc::channel;
use tracing::info;
use uuid::Uuid;

// Redefined for convenience
type OrderKind = mostro_core::order::Kind;

/// `true` only for `http`/`https` — the base scheme allow-list every outbound
/// URL this daemon fetches (LNURL, Cashu mint URLs) should pass. LNURL fetches
/// are stricter: `https` only, `http` just for `.onion` (LUD-01), plus
/// host/IP policy, DNS pin, and timeouts in `src/lnurl.rs`.
pub fn is_http_or_https(url: &reqwest::Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

pub fn get_bitcoin_price(fiat_code: &str) -> Result<f64, MostroError> {
    crate::price::get_bitcoin_price(fiat_code)
}

/// Convert a fiat amount to sats at the current market rate, applying the
/// order premium.
///
/// Phase 4 (spec §6.4, §9 Phase 4): reads the aggregated, multi-source rate
/// from the in-memory price store instead of making a live Yadio `/convert`
/// call per take. The store is refreshed by the scheduler tick, so this is a
/// lock-read with no network I/O. Staleness is enforced upstream by
/// [`crate::price::get_bitcoin_price`]: a rate older than the configured
/// window returns `ServiceError::PriceTooStale` rather than pricing on stale
/// data, which order create/take surface to the user as
/// `CantDoReason::PriceTooStale`.
pub fn get_market_quote(
    fiat_amount: &i64,
    fiat_code: &str,
    premium: i64,
) -> Result<i64, MostroError> {
    // Fiat units per 1 BTC (staleness-enforced).
    let price = get_bitcoin_price(fiat_code)?;
    if price <= 0.0 {
        return Err(MostroError::MostroInternalErr(ServiceError::NoAPIResponse));
    }

    Ok(fiat_to_sats(*fiat_amount, price, premium))
}

/// Sats for `fiat_amount` at `price` fiat units per BTC, less `premium`
/// percent, rounded to the nearest sat.
///
/// Rounding, not truncating: at 10⁸ units per BTC (a BTC-pegged code such
/// as `RBTC`, spec §11.9) the float lands just under the whole number for
/// many amounts, and truncation lost a sat (`fa = 29` gave 28).
pub fn fiat_to_sats(fiat_amount: i64, price: f64, premium: i64) -> i64 {
    // sats = (fiat_amount / fiat_per_btc) × 1e8.
    let mut sats = (fiat_amount as f64 / price) * 100_000_000_f64;

    // Apply the order premium to the sats value.
    if premium != 0 {
        sats -= (premium as f64) / 100_f64 * sats;
    }

    sats.round() as i64
}

pub fn get_fee(amount: i64) -> i64 {
    let mostro_settings = Settings::get_mostro();
    // We calculate the bot fee
    let split_fee = (mostro_settings.fee * amount as f64) / 2.0;
    split_fee.round() as i64
}

/// Calculates the development fee as a percentage of the total Mostro fee.
///
/// This is a pure function that performs the fee calculation without accessing global state.
/// Useful for testing with different percentage values.
///
/// # Arguments
/// * `total_mostro_fee` - The total Mostro fee amount in satoshis
/// * `percentage` - The percentage to apply (e.g., 0.30 for 30%)
///
/// # Returns
/// The calculated development fee, rounded to nearest satoshi
pub fn calculate_dev_fee(total_mostro_fee: i64, percentage: f64) -> i64 {
    let dev_fee = (total_mostro_fee as f64) * percentage;
    dev_fee.round() as i64
}

/// Calculate total development fee from the total Mostro fee
/// Takes the TOTAL Mostro fee (both parties combined) and returns the TOTAL dev fee
/// The returned value should be split 50/50 between buyer and seller
/// Returns the total amount in satoshis for the dev fund
pub fn get_dev_fee(total_mostro_fee: i64) -> i64 {
    let mostro_settings = Settings::get_mostro();
    calculate_dev_fee(total_mostro_fee, mostro_settings.dev_fee_percentage)
}

/// Calculates the expiration timestamp for an order.
///
/// This function computes the expiration time based on the current time and application settings.
/// If an expiration timestamp is provided, it is clamped to a maximum allowed value (the current time plus
/// a configured maximum number of days). If no timestamp is given, a default expiration is calculated as the
/// current time plus a configured number of hours.
///
/// # Returns
///
/// The computed expiration timestamp as a Unix epoch in seconds.
///
/// # Examples
///
/// ```
/// // Calculate a default expiration timestamp.
/// let exp_default = get_expiration_date(None);
/// println!("Default expiration: {}", exp_default);
///
/// // Provide a custom expiration timestamp. The returned value will be clamped
/// // if it exceeds the maximum allowed expiration.
/// let exp_custom = get_expiration_date(Some(exp_default + 10_000));
/// println!("Custom expiration (clamped if necessary): {}", exp_custom);
/// ```
pub fn get_expiration_date(expire: Option<i64>) -> i64 {
    let mostro_settings = Settings::get_mostro();
    // We calculate order expiration
    let expire_date: i64;
    let expires_at_max: i64 = Timestamp::now().as_secs() as i64
        + Duration::days(mostro_settings.max_expiration_days.into()).num_seconds();
    if let Some(mut exp) = expire {
        if exp > expires_at_max {
            exp = expires_at_max;
        };
        expire_date = exp;
    } else {
        expire_date = Timestamp::now().as_secs() as i64
            + Duration::hours(mostro_settings.expiration_hours as i64).num_seconds();
    }
    expire_date
}

/// Get expiration timestamp for an event kind based on expiration configuration
///
/// This function calculates the expiration timestamp for different event kinds
/// using the configured expiration days per kind. Falls back to max_expiration_days
/// if no expiration configuration is available (backward compatibility).
///
/// # Arguments
///
/// * `kind` - The event kind (38383 for orders, 38384 for ratings, 38386 for disputes, 8383 for fee audits)
///
/// # Returns
///
/// * `Some(i64)` - Unix timestamp when the event should expire
/// * `None` - If the event kind should not have expiration
///
/// # Examples
///
/// ```
/// // Get expiration for a dispute event (kind 38386)  
/// let dispute_expiration = get_expiration_timestamp_for_kind(38386);
/// ```
pub fn get_expiration_timestamp_for_kind(kind: u16) -> Option<i64> {
    let now = Timestamp::now().as_secs() as i64;

    // Try to get expiration from new configuration first
    if let Some(exp_config) = Settings::get_expiration() {
        if let Some(days) = exp_config.get_expiration_for_kind(kind) {
            return Some(now + Duration::days(days as i64).num_seconds());
        }
    }

    let max_expiration_days = Settings::get_mostro().max_expiration_days;
    fallback_expiration_days_for_kind(kind, max_expiration_days)
        .map(|days| now + Duration::days(days as i64).num_seconds())
}

/// Retention in days used when no `[expiration]` block is configured.
///
/// Backward-compat fallback for known kinds only. Keep this in sync with
/// `ExpirationSettings::get_expiration_for_kind` in `src/config/types.rs`
/// when adding/removing event kinds.
fn fallback_expiration_days_for_kind(kind: u16, max_expiration_days: u32) -> Option<u32> {
    match kind {
        // Fee audit events are a public payment record, not an order: they
        // keep the same one-year retention as the configured path instead of
        // the far shorter `max_expiration_days` order window.
        DEV_FEE_AUDIT_EVENT_KIND => Some(DEV_FEE_AUDIT_EXPIRATION_DAYS),
        NOSTR_ORDER_EVENT_KIND | NOSTR_RATING_EVENT_KIND | NOSTR_DISPUTE_EVENT_KIND => {
            Some(max_expiration_days)
        }
        // Protocol-v2 direct messages: same 30-day default as
        // `ExpirationSettings::get_expiration_for_kind`.
        DM_EVENT_KIND => Some(30),
        _ => None,
    }
}

/// Checks whether an order qualifies as a full privacy order and returns corresponding event tags.
///
/// This asynchronous function verifies whether the user associated with the order exists in the database.
/// If the user is found, the order is converted to tags including user metadata (total rating, total reviews, and creation date).
/// If not, the function checks that the identity and trade public keys match, and if so, converts the order without user data;
/// otherwise, it returns an error indicating an invalid public key.
///
/// # Errors
///
/// Returns a `MostroInternalErr(ServiceError::InvalidPubkey)` if no user data is found and the identity public key does not match
/// the trade public key.
///
/// # Examples
///
/// ```rust
/// # async fn example() -> Result<(), MostroError> {
/// // Assume proper initialization of the order, pool, and public keys.
/// let order = Order { /* initialize order fields */ };
/// let pool = SqlitePool::connect("sqlite://:memory:").await.unwrap();
/// let identity_pubkey = PublicKey::from_str("02abcdef...").unwrap();
/// let trade_pubkey = identity_pubkey.clone();
///
/// let tags = get_tags_for_new_order(&order, &pool, &identity_pubkey, &trade_pubkey, &keys).await?;
/// // Use `tags` for further event processing.
/// # Ok(())
/// # }
pub async fn get_tags_for_new_order(
    new_order_db: &Order,
    pool: &SqlitePool,
    identity_pubkey: &PublicKey,
    trade_pubkey: &PublicKey,
    mostro_keys: &Keys,
) -> Result<Option<Tags>, MostroError> {
    let mostro_pubkey = mostro_keys.public_key().to_hex();
    match is_user_present(pool, identity_pubkey.to_string()).await {
        Ok(user) => {
            // We transform the order fields to tags to use in the event
            order_to_tags(
                new_order_db,
                Some((user.total_rating, user.total_reviews, user.created_at)),
                Some(&mostro_pubkey),
            )
        }
        Err(_) => {
            // We transform the order fields to tags to use in the event
            if identity_pubkey == trade_pubkey {
                order_to_tags(new_order_db, Some((0.0, 0, 0)), Some(&mostro_pubkey))
            } else {
                Err(MostroInternalErr(ServiceError::InvalidPubkey))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
/// Publishes a new order by preparing its details, saving it to the database, creating a corresponding Nostr event, and sending a confirmation message.
///
/// This asynchronous function performs the following steps:
/// - Prepares a new order record from the provided order data and public keys.
/// - Inserts the new order into the database.
/// - Determines order tags based on privacy settings using `check_full_privacy_order`.
/// - Constructs and publishes a Nostr event representing the order.
/// - Updates the order record with the generated event ID.
/// - Enqueues an acknowledgement message for the order.
///
/// # Examples
///
/// ```rust
/// # async fn example() -> Result<(), MostroError> {
/// # use sqlx::sqlite::SqlitePool;
/// # use nostr::Keys;
/// # use my_crate::{SmallOrder, publish_order};
/// // Initialize the database pool and keys.
/// let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
/// let keys = Keys::generate();
///
/// // Prepare a new order along with associated public keys.
/// let new_order = SmallOrder::default();
/// let initiator_pubkey = /* initiator public key */;
/// let identity_pubkey = /* identity public key */;
/// let trade_pubkey = /* trade public key */;
/// let request_id = Some(100);
/// let trade_index = Some(1);
///
/// publish_order(&pool, &keys, &new_order, initiator_pubkey, identity_pubkey, trade_pubkey, request_id, trade_index).await?;
/// # Ok(())
/// # }
/// ```
pub async fn publish_order(
    pool: &SqlitePool,
    keys: &Keys,
    new_order: &SmallOrder,
    initiator_pubkey: PublicKey,
    identity_pubkey: PublicKey,
    trade_pubkey: PublicKey,
    request_id: Option<u64>,
    trade_index: Option<i64>,
) -> Result<(), MostroError> {
    // Prepare a new default order
    let mut new_order_db = match prepare_new_order(
        new_order,
        initiator_pubkey,
        trade_index,
        identity_pubkey,
        trade_pubkey,
    )
    .await
    {
        Ok(order) => order,
        Err(e) => {
            return Err(e);
        }
    };

    // Phase 5/6: when the maker side is bonded, the order must NOT hit the
    // order book until the maker locks an anti-abuse bond. Park it at
    // `WaitingMakerBond` (no NIP-33 event emitted), request the bond, and
    // defer the publication to `resume_publish_after_maker_bond`, which
    // the bond subscriber calls on `Accepted`. Both fixed-amount (Phase 5)
    // and range (Phase 6) orders take this path; range orders size the
    // bond against `max_amount` (worst-case exposure) and resolve slashes
    // proportionally per taken slice — see `maker_bond_notional_sats`.
    let maker_bond_exempt = crate::app::bond::maker_bond_required()
        && maker_bond_exempt_for(crate::config::Settings::get_bond(), &new_order_db)?;
    if maker_bond_exempt {
        let now = Timestamp::now().as_secs() as i64;
        let capped = exempt_order_expiry(
            new_order_db.expires_at,
            now,
            crate::config::Settings::get_bond().and_then(|b| b.maker_bond_exempt_expiration_hours),
            crate::config::Settings::get_mostro().expiration_hours as i64,
        );
        if capped != new_order_db.expires_at {
            info!(
                "publish_order: exempt order expires_at {} capped to {}",
                new_order_db.expires_at, capped
            );
            new_order_db.expires_at = capped;
        }
    }
    let maker_bond_required = crate::app::bond::maker_bond_required() && !maker_bond_exempt;
    if maker_bond_required {
        let notional = maker_bond_notional_sats(&new_order_db)?;
        new_order_db.status = Status::WaitingMakerBond.to_string();
        let order = new_order_db
            .create(pool)
            .await
            .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
        info!("New order saved (awaiting maker bond) Id: {}", order.id);
        if let Err(e) = crate::app::bond::request_maker_bond(
            pool,
            &order,
            trade_pubkey,
            notional,
            request_id,
            trade_index,
        )
        .await
        {
            // The order was parked at `WaitingMakerBond` but never emitted
            // a NIP-33 event, and `request_maker_bond` already released any
            // bond row it managed to create. Without cleanup the row would
            // sit hidden in `WaitingMakerBond` until the order-expiry job
            // reaps it hours later. Delete the stranded row now (scoped to
            // the parked status so we never touch one that has since
            // advanced) and surface the error to the maker.
            tracing::warn!(
                order_id = %order.id,
                "publish_order: request_maker_bond failed ({}); deleting stranded WaitingMakerBond order",
                e
            );
            if let Err(del) = sqlx::query("DELETE FROM orders WHERE id = ? AND status = ?")
                .bind(order.id)
                .bind(Status::WaitingMakerBond.to_string())
                .execute(pool)
                .await
            {
                tracing::warn!(
                    order_id = %order.id,
                    "publish_order: failed to delete stranded order: {}", del
                );
            }
            return Err(e);
        }
        return Ok(());
    }

    // CRUD order creation
    let order = new_order_db
        .create(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    info!("New order saved Id: {}", order.id);

    finalize_order_publication(
        pool,
        keys,
        order,
        identity_pubkey,
        trade_pubkey,
        request_id,
        trade_index,
    )
    .await
}

/// Caps the expiration of an order exempted from the maker bond (#1201).
/// `cap_hours` absent or `0` leaves `expires_at` untouched; otherwise the
/// result is the smallest of `expires_at`, `now + cap_hours` and, when
/// `default_hours` is positive, `now + default_hours` (the node's default
/// lifetime), so the cap never lengthens what the maker asked for and an
/// exempt order never outlives the node default.
pub(crate) fn exempt_order_expiry(
    expires_at: i64,
    now: i64,
    cap_hours: Option<u32>,
    default_hours: i64,
) -> i64 {
    match cap_hours {
        Some(h) if h > 0 => {
            let cap = now + Duration::hours(h as i64).num_seconds();
            let limit = if default_hours > 0 {
                cap.min(now + Duration::hours(default_hours).num_seconds())
            } else {
                cap
            };
            expires_at.min(limit)
        }
        _ => expires_at,
    }
}

/// Sats notional a maker bond is sized against.
///
/// - **Range orders (Phase 6).** Sized against `max_amount` — the
///   worst-case fiat exposure the maker is advertising — converted at the
///   current cached price. Each taken slice later slashes a proportional
///   share of the resulting bond (`slice.fiat_amount / max_amount`), so
///   the notional must be the range ceiling, not any single slice.
/// - **Fixed-price orders.** Carry their sats `amount` directly.
/// - **Market-priced single orders.** `amount == 0` at creation, so we
///   convert the fiat amount at the current cached price — the same quote
///   `calculate_and_check_quote` validates against at order time.
///
/// The bond is a one-time snapshot and is not repriced if the market moves
/// before the order is taken (spec §10.3).
fn maker_bond_notional_sats(order: &Order) -> Result<i64, MostroError> {
    // Range orders: size against the fiat ceiling (`max_amount`).
    if order.is_range_order() {
        // `is_range_order()` only checks that `min`/`max` are `Some`, not
        // that they are positive, so guard against a zero/negative ceiling
        // here — a non-positive `max_amount` would otherwise size the bond
        // at the floor and later divide-by-zero in the proportional slash
        // (`record_maker_slice_slash`, which carries the matching guard).
        let max_fiat = order.max_amount.filter(|m| *m > 0).ok_or_else(|| {
            MostroInternalErr(ServiceError::UnexpectedError(
                "range order missing positive max_amount".to_string(),
            ))
        })?;
        let price = get_bitcoin_price(&order.fiat_code)?;
        if price <= 0.0 {
            return Err(MostroInternalErr(ServiceError::NoAPIResponse));
        }
        return Ok(fiat_to_sats(max_fiat, price, 0));
    }
    if order.amount > 0 {
        return Ok(order.amount);
    }
    let price = get_bitcoin_price(&order.fiat_code)?;
    if price <= 0.0 {
        return Err(MostroInternalErr(ServiceError::NoAPIResponse));
    }
    Ok(fiat_to_sats(order.fiat_amount, price, 0))
}

/// Publish the NIP-33 event for a freshly-persisted order, persist its
/// `event_id`, ack the maker with [`Action::NewOrder`], and broadcast.
///
/// Shared by the inline `publish_order` path (no maker bond) and the
/// deferred [`resume_publish_after_maker_bond`] path (maker bond locked).
/// The order row must already exist in the DB; on success it is in
/// `Status::Pending` with its `event_id` set.
async fn finalize_order_publication(
    pool: &SqlitePool,
    keys: &Keys,
    mut order: Order,
    identity_pubkey: PublicKey,
    trade_pubkey: PublicKey,
    request_id: Option<u64>,
    trade_index: Option<i64>,
) -> Result<(), MostroError> {
    let order_id = order.id;
    // The maker-bond path parked the order at `WaitingMakerBond`; the
    // no-bond path created it at `Pending`. Either way it goes live now.
    order.status = Status::Pending.to_string();

    // Get tags for new order in case of full privacy or normal order
    // nip33 kind with order fields as tags and order id as identifier (kind 38383 for orders)
    let event = if let Some(tags) =
        get_tags_for_new_order(&order, pool, &identity_pubkey, &trade_pubkey, keys).await?
    {
        // Register the initial `pending` publish in the monotonic registry
        // so a same-second follow-up transition (instant take, maker
        // cancel) is stamped strictly after it and wins NIP-01 ordering.
        let created_at = monotonic_order_event_timestamp(order_id, Timestamp::now());
        new_order_event_with_created_at(keys, "", order_id.to_string(), tags, created_at)
            .map_err(|e| MostroInternalErr(ServiceError::NostrError(e.to_string())))?
    } else {
        return Err(MostroInternalErr(ServiceError::InvalidPubkey));
    };

    info!("Order event to be published: {event:#?}");
    let event_id = event.id.to_string();
    info!("Publishing Event Id: {event_id} for Order Id: {order_id}");
    // We update the order with the new event_id (and Pending status)
    order.event_id = event_id;
    // Build the ack payload before `update` consumes the order row.
    let mut small = order.as_new_order();
    small.id = Some(order_id);
    order
        .update(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    // Send message as ack with small order
    enqueue_order_msg(
        request_id,
        Some(order_id),
        Action::NewOrder,
        Some(Payload::Order(small)),
        trade_pubkey,
        trade_index,
    )
    .await;

    // Resolves on the first relay's `OK` (#991); the per-relay verdict comes
    // later, in the callback. Any relay that did not take the event — a
    // refusal, a timeout, or no relay at all — leaves the book divergent
    // there while the row is already `Pending` in the DB, so the order is
    // queued for the reconciler to republish.
    crate::publish::send_event_first_ack(NOSTR_CLIENT.get().unwrap(), &event, move |report| {
        if !report.failed.is_empty() || report.success.is_empty() {
            tracing::warn!(
                "initial orderbook publish not accepted by {} relay(s) for order {}: {:?}; queued for republish",
                report.failed.len(),
                order_id,
                report.failed
            );
            mark_orderbook_publish_failed(order_id);
        }
    })
    .await
}

/// Finish publishing an order whose maker bond has just locked.
///
/// Called from the bond subscriber (`bond::flow::on_maker_bond_accepted`).
/// Derives the maker's identity and trade pubkeys from the order row —
/// the maker is the seller on a sell order, the buyer on a buy order
/// (§3.1) — and hands off to [`finalize_order_publication`]. Idempotency
/// across redeliveries is enforced by the caller, which only invokes this
/// while the order is still in `WaitingMakerBond`.
///
/// `book_blocks` is how long the order may rest in the book on its maker
/// bond (#1084, [`crate::app::bond::horizon`]), which the caller counts from
/// the bond's HTLC. The order's `expires_at` is clamped to it, so the
/// published expiration is honest and the regular expiry job removes the
/// order, and releases the bond, while the bond can still cover a full
/// trade. `None` leaves `expires_at` as the maker asked.
pub async fn resume_publish_after_maker_bond(
    pool: &SqlitePool,
    keys: &Keys,
    mut order: Order,
    request_id: Option<u64>,
    book_blocks: Option<u32>,
) -> Result<(), MostroError> {
    // Atomically claim the deferred `WaitingMakerBond → Pending`
    // transition. The bond subscriber already re-read the row and saw
    // `WaitingMakerBond`, but that check is not atomic with the publish
    // below: the order-expiry job (`job_expire_pending_older_orders`) can
    // flip the row `WaitingMakerBond → Expired` (and cancel the just-locked
    // bond) in between. Without a CAS the full-row write inside
    // `finalize_order_publication` would blindly resurrect the dead order
    // back to `Pending` and emit a NIP-33 event for it. If the CAS affects
    // 0 rows another path already owns the status, so we skip cleanly.
    let cas = sqlx::query("UPDATE orders SET status = ? WHERE id = ? AND status = ?")
        .bind(Status::Pending.to_string())
        .bind(order.id)
        .bind(Status::WaitingMakerBond.to_string())
        .execute(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    if cas.rows_affected() != 1 {
        info!(
            "resume_publish_after_maker_bond: order {} no longer WaitingMakerBond — skipping deferred publish",
            order.id
        );
        return Ok(());
    }
    // The bond just locked: from here the order may rest in the book only
    // while the bond can still cover a full trade (#1084). The full-row
    // write in `finalize_order_publication` persists the clamp, and the
    // NIP-33 tags and the maker's ack are built from the same row, so the
    // book, the maker and the expiry job all see the same deadline. A range
    // remainder gets a lifetime of its own, clamped to what the bond still
    // leaves (`child_listing_window` in `app::release`).
    if let Some(book_blocks) = book_blocks {
        let now = Timestamp::now().as_secs() as i64;
        let clamped =
            crate::app::bond::horizon::clamp_book_expiry(order.expires_at, now, book_blocks);
        if clamped != order.expires_at {
            info!(
                "resume_publish_after_maker_bond: order {} expires_at {} clamped to {} — its maker bond covers {} blocks in the book",
                order.id, order.expires_at, clamped, book_blocks
            );
            order.expires_at = clamped;
        }
    }
    let kind = order.get_order_kind().map_err(MostroInternalErr)?;
    let (trade_pubkey, identity_pubkey, trade_index) = match kind {
        OrderKind::Sell => (
            order.get_seller_pubkey().map_err(MostroInternalErr)?,
            order
                .get_master_seller_pubkey()
                .map_err(MostroInternalErr)?,
            order.trade_index_seller,
        ),
        OrderKind::Buy => (
            order.get_buyer_pubkey().map_err(MostroInternalErr)?,
            order.get_master_buyer_pubkey().map_err(MostroInternalErr)?,
            order.trade_index_buyer,
        ),
    };
    finalize_order_publication(
        pool,
        keys,
        order,
        identity_pubkey,
        trade_pubkey,
        request_id,
        trade_index,
    )
    .await
}

async fn prepare_new_order(
    new_order: &SmallOrder,
    initiator_pubkey: PublicKey,
    trade_index: Option<i64>,
    identity_pubkey: PublicKey,
    trade_pubkey: PublicKey,
) -> Result<Order, MostroError> {
    let mut fee = 0;
    // dev_fee is always calculated when the order is taken, not at creation time
    // This unifies the behavior for both fixed price and market price orders
    let dev_fee = 0;
    if new_order.amount > 0 {
        fee = get_fee(new_order.amount); // Get split fee (each party's share)
                                         // dev_fee will be calculated in take_buy_action() or take_sell_action()
    }

    // Get expiration time of the order
    let expiry_date = get_expiration_date(new_order.expires_at);

    // Prepare a new default order
    let mut new_order_db = Order {
        id: Uuid::new_v4(),
        kind: OrderKind::Sell.to_string(),
        status: Status::Pending.to_string(),
        creator_pubkey: initiator_pubkey.to_string(),
        payment_method: new_order.payment_method.clone(),
        amount: new_order.amount,
        fee,
        dev_fee,
        dev_fee_paid: false,
        dev_fee_payment_hash: None,
        fiat_code: new_order.fiat_code.clone(),
        min_amount: new_order.min_amount,
        max_amount: new_order.max_amount,
        fiat_amount: new_order.fiat_amount,
        premium: new_order.premium,
        buyer_invoice: new_order.buyer_invoice.clone(),
        created_at: Timestamp::now().as_secs() as i64,
        expires_at: expiry_date,
        cashu_mint_url: new_order.cashu_mint_url.clone(),
        ..Default::default()
    };

    match new_order.kind {
        Some(OrderKind::Buy) => {
            new_order_db.kind = OrderKind::Buy.to_string();
            new_order_db.buyer_pubkey = Some(trade_pubkey.to_string());
            new_order_db.master_buyer_pubkey = Some(identity_pubkey.to_string());
            new_order_db.trade_index_buyer = trade_index;
        }
        Some(OrderKind::Sell) => {
            new_order_db.kind = OrderKind::Sell.to_string();
            new_order_db.seller_pubkey = Some(trade_pubkey.to_string());
            new_order_db.master_seller_pubkey = Some(identity_pubkey.to_string());
            new_order_db.trade_index_seller = trade_index;
        }
        None => {
            return Err(MostroCantDo(CantDoReason::InvalidOrderKind));
        }
    }

    // Request price from API in case amount is 0
    new_order_db.price_from_api = new_order.amount == 0;
    Ok(new_order_db)
}

/// Overwrite the inner protocol version of `message` so it matches the wire
/// `transport`.
///
/// `MessageKind::new` stamps the crate-wide `PROTOCOL_VER`; stamping from the
/// transport instead keeps the kind, the envelope, the inner version and the
/// advertised `protocol_version` tag on one source of truth. That is what let
/// v1 and v2 coexist during their migration (#785), and it is kept for the
/// same reason (docs/TRANSPORT_V2_SPEC.md §8).
fn stamp_protocol_version(message: &mut Message, transport: Transport) {
    let version = transport.protocol_version();
    match message {
        Message::Order(k)
        | Message::Dispute(k)
        | Message::CantDo(k)
        | Message::Rate(k)
        | Message::Dm(k)
        | Message::Restore(k) => k.version = version,
    }
}

/// `relay (category)` for each refusal, for logs.
///
/// The relay's reason text is never logged: it is remote input, and a hostile
/// relay could echo the event back, `p` tag included. Only the relay URL
/// (from the operator's own config) and a category from NIP-01's fixed set of
/// machine-readable prefixes are kept; anything else, such as a timeout or a
/// connection error, is `other`.
fn relay_refusals(failed: &[(RelayUrl, String)]) -> String {
    const PREFIXES: [&str; 8] = [
        "duplicate",
        "pow",
        "blocked",
        "rate-limited",
        "invalid",
        "restricted",
        "auth-required",
        "error",
    ];
    failed
        .iter()
        .map(|(url, reason)| {
            let category = reason
                .split_once(':')
                .and_then(|(prefix, _)| PREFIXES.into_iter().find(|p| *p == prefix.trim()))
                .unwrap_or("other");
            format!("{url} ({category})")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Displays an optional log field, `-` when absent, without allocating.
struct OrDash<T>(Option<T>);

impl<T: std::fmt::Display> std::fmt::Display for OrDash<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(value) => value.fmt(f),
            None => f.write_str("-"),
        }
    }
}

pub async fn send_dm(
    receiver_pubkey: PublicKey,
    sender_keys: &Keys,
    payload: &str,
    expiration: Option<Timestamp>,
) -> Result<(), MostroError> {
    let mut message = Message::from_json(payload)
        .map_err(|_| MostroInternalErr(ServiceError::MessageSerializationError))?;

    // Non-panicking accessor: send_dm sits on every reply path and is
    // exercised by unit tests that don't initialize the global config.
    let transport = Settings::get_transport();

    // Stamp the inner protocol version to match the active wire transport.
    // Done before wrapping so the version is covered by the message/trade
    // signatures.
    stamp_protocol_version(&mut message, transport);

    // Kind-14 events are visible to relays, so they always carry a NIP-40
    // expiration tag (default 30 days via `dm_days`) instead of lingering
    // forever. Callers that pass an explicit expiration keep it.
    let expiration = expiration.or_else(|| {
        get_expiration_timestamp_for_kind(DM_EVENT_KIND)
            .map(|secs| Timestamp::from_secs(secs as u64))
    });

    // Mostro node holds a single keypair: it doubles as identity and trade key.
    // Server-originated messages are unsigned because clients don't track a
    // trade_index for the node.
    let event = wrap_message_with(
        transport,
        &message,
        sender_keys,
        sender_keys,
        receiver_pubkey,
        WrapOptions {
            signed: false,
            expiration,
            ..WrapOptions::default()
        },
    )
    .await?;

    // Allowlisted identifiers only. Never the payload or the receiver:
    // payloads carry invoices, payout addresses, amounts, payer hashes and
    // dispute data, and the receiver is the user's trade pubkey. Logged
    // together they would be a cleartext record of who traded what, outside
    // the encrypted channel. Not the event id either: the kind-14 event is
    // public and carries a `p` tag for the receiver, so a relay lookup by id
    // would recover it.
    let kind = message.get_inner_message_kind();
    let (action, order_id, request_id) = (kind.action.clone(), kind.id, kind.request_id);
    info!(
        action = %action,
        order_id = %OrDash(order_id),
        request_id = %OrDash(request_id),
        "Sending message"
    );

    if let Ok(client) = get_nostr_client() {
        // Resolves on the first relay's `OK`: a relay that never answers must
        // not hold the reply queue for its whole timeout (#991).
        crate::publish::send_event_first_ack(client, &event, move |report| {
            if !report.failed.is_empty() {
                tracing::warn!(
                    action = %action,
                    order_id = %OrDash(order_id),
                    request_id = %OrDash(request_id),
                    failed = report.failed.len(),
                    relays = %relay_refusals(&report.failed),
                    "message not accepted by every relay"
                );
            }
        })
        .await?;
    }

    Ok(())
}

/// Publishes a dev fee payment audit event to Nostr relays
///
/// This function creates and publishes a Nostr event (kind 8383) containing
/// audit information about a successful dev fee payment. The event includes
/// payment details for transparency and third-party verification.
///
/// # Arguments
/// * `order` - The order for which dev fee was paid
/// * `payment_hash` - The Lightning Network payment hash
///
/// # Returns
/// * `Ok(())` if event was published successfully
/// * `Err(MostroError)` if publishing failed
///
/// # Privacy
/// This function does NOT include buyer or seller pubkeys to maintain user privacy.
/// Only aggregate payment data and order metadata are published.
pub async fn publish_dev_fee_audit_event(
    order: &Order,
    payment_hash: &str,
) -> Result<(), MostroError> {
    let ln_network = match LN_STATUS.get() {
        Some(status) => status.networks.join(","),
        None => "unknown".to_string(),
    };
    // Get Mostro keys for signing
    let keys = get_keys()?;

    // Get Nostr client
    let client = get_nostr_client()?;

    // Create tags for queryability
    let mut tag_list = vec![
        Tag::custom("order-id", vec![order.id.to_string()]),
        Tag::custom("amount", vec![order.dev_fee.to_string()]),
        Tag::custom("hash", vec![payment_hash.to_string()]),
        Tag::custom("destination", vec![DEV_FEE_LIGHTNING_ADDRESS.to_string()]),
        Tag::custom("network", vec![ln_network]),
        Tag::custom(
            "y",
            create_platform_tag_values(Settings::get_mostro().name.as_deref()),
        ),
        Tag::custom("z", vec!["dev-fee-payment".to_string()]),
    ];

    // Add expiration tag if configured
    if let Some(expiration_timestamp) = get_expiration_timestamp_for_kind(DEV_FEE_AUDIT_EVENT_KIND)
    {
        tag_list.push(Tag::expiration(Timestamp::from(
            expiration_timestamp as u64,
        )));
    }

    let tags = Tags::from_list(tag_list);

    // Create and sign event
    let event = EventBuilder::new(nostr::event::Kind::Custom(DEV_FEE_AUDIT_EVENT_KIND), "")
        .tags(tags)
        .finalize(keys)
        .map_err(|e| MostroInternalErr(ServiceError::NostrError(e.to_string())))?;

    // Publish event to relays
    client
        .send_event(&event)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::NostrError(e.to_string())))?;

    info!(
        "📡 Published dev fee audit event for order {} - {} sats to relays",
        order.id, order.dev_fee
    );

    Ok(())
}

/// Return Mostro's parsed Nostr signing keys.
///
/// Keys are initialized once at startup by [`crate::config::init_mostro_settings`],
/// which parses the nsec and stores the result in the global `NOSTR_KEYS`
/// slot. Callers must ensure that initialization has completed before invoking
/// this function (normally guaranteed by `settings_init()` in `main`).
///
/// Returns a borrowed `Keys` on success. Returns
/// [`MostroInternalErr`](mostro_core::error::MostroError::MostroInternalErr) with
/// [`ServiceError::NostrError`] when `NOSTR_KEYS` has not been set — for example
/// in unit tests that skip the full configuration bootstrap.
pub fn get_keys() -> Result<&'static Keys, MostroError> {
    crate::config::get_mostro_keys().ok_or_else(|| {
        MostroInternalErr(ServiceError::NostrError(
            "Nostr keys not initialized".to_string(),
        ))
    })
}

/// Build and enqueue a replaceable rating event for `user` (NIP-33 kind 38384).
///
/// Callers must have committed the aggregate user rating and its rating flag
/// or import receipt. This helper queues the Nostr side-effect for the next
/// rating-event tick; it does not change rating flags or persist the queue.
pub async fn update_user_rating_event(
    user: &str,
    tags: Tags,
    keys: &Keys,
) -> Result<(), MostroError> {
    let event = new_rating_event(keys, "", user.to_string(), tags)
        .map_err(|e| MostroInternalErr(ServiceError::NostrError(e.to_string())))?;
    info!("Sending replaceable event: {event:#?}");
    MESSAGE_QUEUES.queue_order_rate.write().await.push(event);
    Ok(())
}

async fn get_ratings_for_pending_order(
    order_updated: &Order,
    status: Status,
) -> Result<Option<(f64, i64, i64)>, MostroError> {
    // Phase 1.5: `WaitingTakerBond` publishes on the wire as `pending`
    // (see `nip33::create_status_tags`), so the maker rating must travel
    // with both buckets — otherwise clients browsing the orderbook would
    // see the order without ratings during the bond window.
    if status == Status::Pending || status == Status::WaitingTakerBond {
        let identity_pubkey = match order_updated.is_sell_order() {
            Ok(_) => order_updated
                .get_master_seller_pubkey()
                .map_err(MostroInternalErr)?,
            Err(_) => order_updated
                .get_master_buyer_pubkey()
                .map_err(MostroInternalErr)?,
        };

        let trade_pubkey = match order_updated.is_sell_order() {
            Ok(_) => order_updated
                .get_seller_pubkey()
                .map_err(MostroInternalErr)?,
            Err(_) => order_updated
                .get_buyer_pubkey()
                .map_err(MostroInternalErr)?,
        };

        match is_user_present(&get_db_pool(), identity_pubkey.to_string()).await {
            Ok(user) => Ok(Some((
                user.total_rating,
                user.total_reviews,
                user.created_at,
            ))),
            Err(_) => {
                if identity_pubkey == trade_pubkey {
                    Ok(Some((0.0, 0, 0)))
                } else {
                    Err(MostroInternalErr(ServiceError::InvalidPubkey))
                }
            }
        }
    } else {
        Ok(None)
    }
}

/// Best-effort repair of the relay view after a pre-trade CAS miss. The
/// caller published its transition via `update_order_event` *before*
/// learning it lost the race, so the newest replaceable event on relays
/// contradicts the database (e.g. relays advertise `waiting-payment` for
/// an order that is actually `canceled`). Republish the state that
/// actually won so the orderbook converges. Never fails the caller: the
/// database is already correct — this is only the advertised view.
pub async fn republish_winning_state_after_cas_miss(
    pool: &Pool<Sqlite>,
    my_keys: &Keys,
    order_id: Uuid,
) {
    republish_winning_state_after_cas_miss_for(
        pool,
        my_keys,
        order_id,
        OrderPublication::Transition,
    )
    .await
}

/// Same as [`republish_winning_state_after_cas_miss`], for a caller whose
/// stale revision was built for `publication`. A take that lost to another
/// take passes [`OrderPublication::Take`]: when the winner left a sell order
/// in `waiting-payment`, an ordinary transition publishes nothing and the
/// loser's `in-progress` revision (its tags, its event id) would stay on
/// relays (issue #1129).
pub async fn republish_winning_state_after_cas_miss_for(
    pool: &Pool<Sqlite>,
    my_keys: &Keys,
    order_id: Uuid,
    publication: OrderPublication,
) {
    let current = match Order::by_id(pool, order_id).await {
        Ok(Some(order)) => order,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!("cas miss repair: could not reload order {order_id}: {e}");
            return;
        }
    };
    match current.get_order_status() {
        Ok(status) => {
            // The stale event was published moments ago, usually within the
            // same Unix second. NIP-01 breaks same-timestamp ties by lowest
            // event id, so stamp the repair strictly after `now` to guarantee
            // it replaces the stale event on relays.
            let repair_created_at = repair_timestamp(Timestamp::now());
            if let Err(e) = update_order_event_stamped(
                my_keys,
                status,
                &current,
                StampPolicy::Always {
                    created_at: Some(repair_created_at),
                },
                publication,
            )
            .await
            {
                tracing::warn!(
                    "cas miss repair: could not republish order {order_id} as {status}: {e}"
                );
            }
        }
        Err(e) => tracing::warn!("cas miss repair: order {order_id} has bad status: {e}"),
    }
}

/// Timestamp for a CAS-miss repair event: strictly after `now`, so the repair
/// wins NIP-01 replaceable-event ordering even against a stale event
/// published in the same Unix second (same-second ties fall back to lowest
/// event id, which the repair could lose).
fn repair_timestamp(now: Timestamp) -> Timestamp {
    Timestamp::from(now.as_secs() + 1)
}

/// Per-order publication state behind one lock: the last `created_at`
/// published per order d-tag, plus a process-wide publication generation
/// counter. Consecutive kind-38383 revisions of the same order never tie
/// on the same Unix second — NIP-01 breaks same-timestamp ties on
/// replaceable events by *lowest* event id, a coin flip that can leave a
/// dead `pending` revision as the winning state on relays (e.g. create +
/// instant take, create + maker cancel).
///
/// The generation counter lives under the same mutex so generation order
/// always matches stamp order: a publication stamped later is guaranteed a
/// larger generation, which is what lets a successful send clear only
/// failures recorded by publications stamped no later than itself.
///
/// Process-local by design: this daemon's key is the only legitimate
/// publisher of its orders' events, so a per-process registry is enough to
/// order its own revisions. Across a restart the map starts empty, but two
/// publishes for the same order on both sides of a restart cannot land in
/// the same second in practice.
struct OrderbookRegistry {
    last_ts: HashMap<Uuid, u64>,
    generation: u64,
}

static ORDERBOOK_REGISTRY: std::sync::LazyLock<std::sync::Mutex<OrderbookRegistry>> =
    std::sync::LazyLock::new(|| {
        std::sync::Mutex::new(OrderbookRegistry {
            last_ts: HashMap::new(),
            generation: 0,
        })
    });

/// Registry entries older than this are pruned once the map grows past
/// [`ORDER_TS_PRUNE_THRESHOLD`]; ties only matter within the same second,
/// so anything published days ago can never tie with a new revision.
const ORDER_TS_MAX_AGE_SECS: u64 = 48 * 3600;
const ORDER_TS_PRUNE_THRESHOLD: usize = 16_384;

/// The `created_at` to stamp on a kind-38383 revision plus the publication
/// generation assigned under the same lock (see [`ORDERBOOK_REGISTRY`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct OrderbookStamp {
    pub created_at: Timestamp,
    pub generation: u64,
}

/// Next `created_at` for a revision of the replaceable event identified by
/// `key`: `candidate`, bumped to strictly after the last revision recorded
/// for the same key (`max(candidate, last + 1)`), then recorded.
///
/// This is the whole NIP-01 tie-break defence in one place: relays resolve
/// two replaceable events sharing `(kind, pubkey, d)` *and* `created_at` by
/// keeping the lowest event id, so consecutive revisions that land in the
/// same Unix second must never tie. Prunes entries too old to ever tie
/// again once the map grows past [`ORDER_TS_PRUNE_THRESHOLD`].
///
/// Generic over the key so the kind-38383 orderbook registry (keyed by
/// order id) and the kind-38386 dispute registry (keyed by `d` tag) share
/// one implementation of the rule.
fn monotonic_created_at<K: std::hash::Hash + Eq>(
    last_ts: &mut HashMap<K, u64>,
    key: K,
    candidate: u64,
) -> u64 {
    let effective = match last_ts.get(&key) {
        Some(&last) => candidate.max(last + 1),
        None => candidate,
    };
    if last_ts.len() >= ORDER_TS_PRUNE_THRESHOLD {
        last_ts.retain(|_, &mut ts| ts + ORDER_TS_MAX_AGE_SECS > effective);
    }
    last_ts.insert(key, effective);
    effective
}

fn stamp_locked(
    registry: &mut OrderbookRegistry,
    order_id: Uuid,
    candidate: u64,
) -> OrderbookStamp {
    let effective = monotonic_created_at(&mut registry.last_ts, order_id, candidate);
    registry.generation += 1;
    OrderbookStamp {
        created_at: Timestamp::from(effective),
        generation: registry.generation,
    }
}

/// Stamp the next kind-38383 revision of `order_id`: the candidate
/// timestamp, bumped to strictly after the last published revision when
/// both land in the same second (`max(candidate, last + 1)`). Records the
/// result and assigns the publication generation atomically.
pub(crate) fn stamp_orderbook_event(order_id: Uuid, candidate: Timestamp) -> OrderbookStamp {
    let mut registry = ORDERBOOK_REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    stamp_locked(&mut registry, order_id, candidate.as_secs())
}

/// Like [`stamp_orderbook_event`], but refuses to stamp when the order was
/// already stamped within the last `quiet_secs` — the reconciler's guard
/// against superseding an in-flight transition. Handlers publish *before*
/// persisting their CAS, so a background republish that reads the DB row
/// and stamps after such a handler would advertise the stale pre-CAS state
/// with a newer `created_at`, and the relay would keep it forever. The
/// check and the stamp share one lock, so the guard is airtight: any
/// transition stamped before this call is visible here (and recent →
/// skip), and any transition stamped after it gets a strictly larger
/// timestamp and wins on relays regardless.
pub(crate) fn try_stamp_orderbook_event_quiescent(
    order_id: Uuid,
    candidate: Timestamp,
    quiet_secs: u64,
) -> Option<OrderbookStamp> {
    let mut registry = ORDERBOOK_REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let candidate = candidate.as_secs();
    if let Some(&last) = registry.last_ts.get(&order_id) {
        if candidate < last.saturating_add(quiet_secs) {
            return None;
        }
    }
    Some(stamp_locked(&mut registry, order_id, candidate))
}

/// Next `created_at` for a kind-38383 revision of `order_id`, for callers
/// that mark publish failures out-of-band (with a fresh generation) and
/// only need the timestamp half of [`stamp_orderbook_event`].
pub(crate) fn monotonic_order_event_timestamp(order_id: Uuid, candidate: Timestamp) -> Timestamp {
    stamp_orderbook_event(order_id, candidate).created_at
}

/// Last `created_at` published per kind-38386 `d` tag (the dispute id).
///
/// Dispute events face the same NIP-01 hazard [`ORDERBOOK_REGISTRY`] solves
/// for orders, and it bites harder: a dispute's transitions are driven by
/// clients reacting to each other, so they routinely land in the *same*
/// Unix second as the event before them — a solver taking a dispute the
/// moment it is opened is two publishes milliseconds apart. On a tie the
/// relay keeps the lowest event id, a coin flip that can leave `initiated`
/// as the state on relays while the daemon's DB already says `in-progress`.
/// The daemon believes it published; clients never see the dispute advance.
///
/// Kept separate from [`ORDERBOOK_REGISTRY`] rather than sharing its map:
/// dispute events carry none of the publication-generation and republish
/// bookkeeping the orderbook reconciler needs, so they only need the
/// timestamp half — and a shared map would let dispute publishes bump the
/// orderbook's generation counter.
///
/// Process-local by design, exactly as for orders: this daemon's key is the
/// only legitimate publisher of its disputes' events, so nothing outside
/// this process can stamp a revision that has to be ordered against these.
///
/// A restart therefore drops the map, and the residual is bounded and
/// accepted rather than persisted: a bump only ever pushes a revision one
/// second past the previous one, so the map is "ahead" of wall clock only
/// while a burst of revisions is being published inside a single second.
/// Losing the state matters only if the daemon dies *and* comes back
/// inside that window — a restart takes far longer than the fraction of a
/// second it lasts. Persisting a value that is stale by construction (the
/// relay may have rejected the revision it records) would buy no ordering
/// guarantee the wall clock does not already give after a restart.
static DISPUTE_EVENT_TIMESTAMPS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, u64>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Next `created_at` for a kind-38386 revision of the dispute identified by
/// `d_tag`: `candidate`, bumped to strictly after the last revision
/// published for that dispute when both land in the same second.
pub(crate) fn monotonic_dispute_event_timestamp(d_tag: &str, candidate: Timestamp) -> Timestamp {
    let mut last_ts = DISPUTE_EVENT_TIMESTAMPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Timestamp::from(monotonic_created_at(
        &mut last_ts,
        d_tag.to_owned(),
        candidate.as_secs(),
    ))
}

/// Same registry for the kind-38385 Mostro info event, keyed by its `d`
/// tag (the node pubkey). Normally one publish per
/// `publish_mostro_info_interval`, but a maintenance-mode flip republishes
/// immediately, and if that lands in the same second as the previous
/// publish the two revisions would tie on `created_at` and the relay would
/// keep the lower event id — possibly the stale `maintenance_mode` value.
static INFO_EVENT_TIMESTAMPS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, u64>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Next `created_at` for a kind-38385 info event revision identified by
/// `d_tag`: `candidate`, bumped to strictly after the last revision
/// published under that tag when both land in the same second.
pub(crate) fn monotonic_info_event_timestamp(d_tag: &str, candidate: Timestamp) -> Timestamp {
    let mut last_ts = INFO_EVENT_TIMESTAMPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Timestamp::from(monotonic_created_at(
        &mut last_ts,
        d_tag.to_owned(),
        candidate.as_secs(),
    ))
}

/// Last kind-38384 revision per node author and trade-key `d` tag. As with
/// info/dispute events, the registry is process-local and bounded by the
/// shared timestamp pruning policy.
static RATING_EVENT_TIMESTAMPS: std::sync::LazyLock<
    std::sync::Mutex<HashMap<(PublicKey, String), u64>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Stamp a rating revision strictly after the previous event at the same
/// Nostr address, so same-second imports/ratings cannot retain a stale total.
pub(crate) fn monotonic_rating_event_timestamp(
    author: PublicKey,
    d_tag: &str,
    candidate: Timestamp,
) -> Timestamp {
    let mut last_ts = RATING_EVENT_TIMESTAMPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Timestamp::from(monotonic_created_at(
        &mut last_ts,
        (author, d_tag.to_owned()),
        candidate.as_secs(),
    ))
}

/// Orders whose latest kind-38383 publish failed (a relay rejected the
/// event, the send errored, or no Nostr client existed), so the DB state
/// and the advertised orderbook diverged. The scheduler's orderbook
/// reconciler drains this map and republishes the current DB state until
/// the wire converges — or until [`MAX_ORDERBOOK_REPUBLISH_ATTEMPTS`] is
/// reached.
///
/// Each entry carries `(generation, attempts, publication)`:
///
/// - the publication generation that recorded the failure (see
///   [`ORDERBOOK_REGISTRY`]). A successful send clears an entry only if
///   the failure is not newer than itself: without the generation, a slow
///   old send completing *after* a newer publication failed would erase
///   that newer failure, and the state the newer publication carried
///   would never be republished;
/// - the number of failed publish attempts recorded for this divergence
///   episode. Without the cap, a single persistently-failing relay (offline,
///   rate-limiting, refusing the kind) would put every touched order into a
///   permanent republish cycle: each retry stamps a fresh `created_at` that
///   the *healthy* relays dutifully replace, churning the public book while
///   converging nothing — the retry cannot reach the relay that failed;
/// - the [`OrderPublication`] the failed revision was built for. A take
///   publishes a sell order in `waiting-payment` as `in-progress`, which an
///   ordinary transition of the same row does not (issue #1129). The retry
///   rebuilds the revision from the DB row, so without the intent a failed
///   take would be retried as a transition that publishes nothing, and the
///   relays would keep advertising the order as `pending`.
static PENDING_ORDERBOOK_REPUBLISH: std::sync::LazyLock<std::sync::Mutex<RepublishQueue>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// `order_id → (generation, attempts, publication)`; see
/// [`PENDING_ORDERBOOK_REPUBLISH`].
type RepublishQueue = HashMap<Uuid, (u64, u8, OrderPublication)>;

/// The intent a queue entry keeps when two failures merge: a take is never
/// downgraded, because the take is the revision that must reach the relays.
fn merged_publication(kept: OrderPublication, new: OrderPublication) -> OrderPublication {
    if kept == OrderPublication::Take || new == OrderPublication::Take {
        OrderPublication::Take
    } else {
        OrderPublication::Transition
    }
}

/// Failed publish attempts after which the reconciler gives up on an
/// order and drops its queue entry. Bounds the churn of a persistent
/// per-relay failure to this many published revisions per episode; the
/// residual divergence is bounded by the event's NIP-40 expiration, the
/// same trade-off the reconciler already accepts for silent relay loss.
/// A later transition that fails again re-queues the order with a fresh
/// attempt budget.
pub(crate) const MAX_ORDERBOOK_REPUBLISH_ATTEMPTS: u8 = 5;

/// Queue `order_id` for republish, recording one more failed publish
/// attempt at `generation`. A newer failure already recorded for the
/// order is never downgraded.
pub(crate) fn mark_orderbook_publish_failed_at(order_id: Uuid, generation: u64) {
    mark_orderbook_publish_failed_at_for(order_id, generation, OrderPublication::Transition);
}

/// [`mark_orderbook_publish_failed_at`] for a revision built for
/// `publication`, so the reconciler retries it with the same intent.
pub(crate) fn mark_orderbook_publish_failed_at_for(
    order_id: Uuid,
    generation: u64,
    publication: OrderPublication,
) {
    let mut queue = PENDING_ORDERBOOK_REPUBLISH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = queue
        .entry(order_id)
        .or_insert((generation, 0, publication));
    entry.0 = entry.0.max(generation);
    entry.1 = entry.1.saturating_add(1);
    entry.2 = merged_publication(entry.2, publication);
}

/// Re-insert a drained entry without consuming an attempt, for reconciler
/// passes that did not publish anything (the quiescence guard refused, or
/// the order row could not be reloaded). Merges with any failure recorded
/// concurrently: neither the generation nor the attempt count is ever
/// downgraded.
pub(crate) fn requeue_orderbook_publish_failure(
    order_id: Uuid,
    generation: u64,
    attempts: u8,
    publication: OrderPublication,
) {
    let mut queue = PENDING_ORDERBOOK_REPUBLISH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = queue
        .entry(order_id)
        .or_insert((generation, attempts, publication));
    entry.0 = entry.0.max(generation);
    entry.1 = entry.1.max(attempts);
    entry.2 = merged_publication(entry.2, publication);
}

/// Queue `order_id` for republish stamped with a fresh generation, for
/// callers whose failure is detected out-of-band from the stamping path
/// (initial order publication, child-order events). A fresh generation is
/// the conservative choice: the entry can only be cleared by a publication
/// stamped after this failure was recorded.
pub(crate) fn mark_orderbook_publish_failed(order_id: Uuid) {
    let generation = {
        let mut registry = ORDERBOOK_REGISTRY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        registry.generation += 1;
        registry.generation
    };
    mark_orderbook_publish_failed_at(order_id, generation);
}

/// Drop `order_id` from the republish queue after a successful publish —
/// but only if the recorded failure is not newer than the publication that
/// succeeded (`generation`). A newer failure means a later publication's
/// event never reached the relay; it must stay queued.
pub(crate) fn clear_orderbook_publish_failure_up_to(order_id: Uuid, generation: u64) {
    let mut queue = PENDING_ORDERBOOK_REPUBLISH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(&(failed_at, _, _)) = queue.get(&order_id) {
        if failed_at <= generation {
            queue.remove(&order_id);
        }
    }
}

/// Take the current set of orders awaiting republish (with the generation
/// that recorded each failure, the attempts consumed so far and the
/// publication intent to retry with), leaving the queue empty. Failed
/// retries re-queue themselves via `update_order_event`.
pub(crate) fn take_failed_orderbook_publishes() -> Vec<(Uuid, u64, u8, OrderPublication)> {
    PENDING_ORDERBOOK_REPUBLISH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain()
        .map(|(order_id, (generation, attempts, publication))| {
            (order_id, generation, attempts, publication)
        })
        .collect()
}

/// `true` when the order's take window has closed (`expires_at` reached,
/// inclusive: the expiry second itself is already closed) but the expiry
/// job has not canceled it yet. The scheduler tick runs every ~60 s, so a
/// `pending` row can outlive its `expires_at` by up to a minute; take
/// paths must reject in that window instead of relying on the tick.
pub(crate) fn is_order_take_window_closed(order: &Order, now: i64) -> bool {
    order.expires_at > 0 && order.expires_at <= now
}

/// Serializes tests that touch the process-global failed-publish queue
/// (util + scheduler test modules share one test binary), so one test's
/// drain cannot race another's enqueue-then-assert sequence.
#[cfg(test)]
pub(crate) static ORDERBOOK_QUEUE_TEST_LOCK: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

/// Test-only visibility into the republish queue.
#[cfg(test)]
pub(crate) fn is_orderbook_publish_queued(order_id: Uuid) -> bool {
    PENDING_ORDERBOOK_REPUBLISH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(&order_id)
}

/// Test-only visibility into an entry's consumed attempt count.
#[cfg(test)]
pub(crate) fn orderbook_publish_attempts(order_id: Uuid) -> Option<u8> {
    PENDING_ORDERBOOK_REPUBLISH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&order_id)
        .map(|&(_, attempts, _)| attempts)
}

/// Test-only visibility into an entry's publication intent.
#[cfg(test)]
pub(crate) fn orderbook_publish_intent(order_id: Uuid) -> Option<OrderPublication> {
    PENDING_ORDERBOOK_REPUBLISH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&order_id)
        .map(|&(_, _, publication)| publication)
}

pub async fn update_order_event(
    keys: &Keys,
    status: Status,
    order: &Order,
) -> Result<Order, MostroError> {
    update_order_event_with_created_at(keys, status, order, None).await
}

/// Same as [`update_order_event`], but allows overriding the published
/// event's `created_at` (used by the CAS-miss repair path, which must stamp
/// its event strictly after the stale one to win NIP-01 ordering).
pub async fn update_order_event_with_created_at(
    keys: &Keys,
    status: Status,
    order: &Order,
    created_at: Option<Timestamp>,
) -> Result<Order, MostroError> {
    update_order_event_stamped(
        keys,
        status,
        order,
        StampPolicy::Always { created_at },
        OrderPublication::Transition,
    )
    .await
    .map(|order| order.expect("StampPolicy::Always always stamps"))
}

/// Same as [`update_order_event`], for a revision built for `publication`.
/// A take passes [`OrderPublication::Take`] so the order goes out as
/// `in-progress` even when the take leaves a sell order in `waiting-payment`
/// (buyer invoice in the take message, or Cashu escrow), which an ordinary
/// transition does not publish (issue #1129).
pub async fn update_order_event_for(
    keys: &Keys,
    status: Status,
    order: &Order,
    publication: OrderPublication,
) -> Result<Order, MostroError> {
    update_order_event_stamped(
        keys,
        status,
        order,
        StampPolicy::Always { created_at: None },
        publication,
    )
    .await
    .map(|order| order.expect("StampPolicy::Always always stamps"))
}

/// Same as [`update_order_event`], but publishes only when the order has
/// not been stamped within the last `quiet_secs` (see
/// [`try_stamp_orderbook_event_quiescent`]). Returns `Ok(None)` when the
/// publish was skipped because another publication is (or may be) in
/// flight. Used by the orderbook reconciler, whose republish must never
/// supersede a live transition that published before persisting its CAS.
pub(crate) async fn update_order_event_if_quiescent(
    keys: &Keys,
    status: Status,
    order: &Order,
    quiet_secs: u64,
    publication: OrderPublication,
) -> Result<Option<Order>, MostroError> {
    update_order_event_stamped(
        keys,
        status,
        order,
        StampPolicy::IfQuiescent { quiet_secs },
        publication,
    )
    .await
}

/// How [`update_order_event_stamped`] obtains its [`OrderbookStamp`].
enum StampPolicy {
    /// Stamp unconditionally, optionally overriding the candidate
    /// `created_at` (CAS-miss repair).
    Always { created_at: Option<Timestamp> },
    /// Stamp only if the order has been quiet for `quiet_secs` (reconciler).
    IfQuiescent { quiet_secs: u64 },
}

async fn update_order_event_stamped(
    keys: &Keys,
    status: Status,
    order: &Order,
    policy: StampPolicy,
    publication: OrderPublication,
) -> Result<Option<Order>, MostroError> {
    let mut order_updated = order.clone();
    // update order.status with new status
    order_updated.status = status.to_string();

    // Include rating tag for pending orders
    let reputation_data = get_ratings_for_pending_order(&order_updated, status).await?;

    // We transform the order fields to tags to use in the event
    let mostro_pubkey = keys.public_key().to_hex();
    if let Some(tags) = order_to_tags_for(
        &order_updated,
        reputation_data,
        Some(&mostro_pubkey),
        publication,
    )? {
        // Every revision of an order's kind-38383 event is stamped through
        // the monotonic registry so two transitions in the same Unix second
        // (create + instant take, create + maker cancel, …) never tie on
        // `created_at` — NIP-01 breaks such ties by lowest event id, which
        // can leave a dead `pending` revision as the winning state.
        let stamp = match policy {
            StampPolicy::Always { created_at } => {
                stamp_orderbook_event(order.id, created_at.unwrap_or_else(Timestamp::now))
            }
            StampPolicy::IfQuiescent { quiet_secs } => {
                match try_stamp_orderbook_event_quiescent(order.id, Timestamp::now(), quiet_secs) {
                    Some(stamp) => stamp,
                    None => return Ok(None),
                }
            }
        };
        let event_created_at = stamp.created_at;
        // nip33 kind with order id as identifier and order fields as tags (kind 38383 for orders)
        let event =
            new_order_event_with_created_at(keys, "", order.id.to_string(), tags, event_created_at)
                .map_err(|e| MostroInternalErr(ServiceError::NostrError(e.to_string())))?;

        info!("Sending replaceable event: {event:#?}");

        // We update the order with the new event_id
        order_updated.event_id = event.id.to_string();

        // A failed (or impossible) publish must not stay invisible: the DB
        // is about to advance while relays keep advertising the previous
        // state. Queue the order so the scheduler's orderbook reconciler
        // republishes the current DB state until the wire converges.
        match get_nostr_client() {
            // Resolves on the first relay's `OK`: the event loop awaits this
            // inline, and a relay that never answers held it — and every
            // request queued behind it — for the relay's whole timeout
            // (#991). The per-relay verdict arrives in the callback, possibly
            // after this function has returned; the reconciler bookkeeping is
            // generation-guarded, so a verdict landing late cannot clear a
            // newer publication's failure.
            Ok(client) => {
                let (order_id, generation) = (order.id, stamp.generation);
                let status = status.to_string();
                let published = crate::publish::send_event_first_ack(client, &event, move |report| {
                    // Only failures recorded by publications stamped no later
                    // than this one may be cleared: a newer concurrent
                    // publication's failure must survive this older success.
                    if report.failed.is_empty() && !report.success.is_empty() {
                        clear_orderbook_publish_failure_up_to(order_id, generation);
                        return;
                    }
                    // Any relay that did not take the event — a refusal, a
                    // timeout, or no relay at all — leaves the book divergent
                    // there, so the publish counts as failed and stays queued
                    // until a republish converges it.
                    tracing::warn!(
                        "orderbook publish not accepted by {} relay(s) for order {} (status {}): {:?}; queued for republish",
                        report.failed.len(),
                        order_id,
                        status,
                        report.failed
                    );
                    mark_orderbook_publish_failed_at_for(order_id, generation, publication);
                })
                .await;
                if let Err(e) = published {
                    tracing::warn!("orderbook publish failed for order {order_id}: {e}");
                }
            }
            Err(e) => {
                tracing::warn!(
                    "orderbook publish skipped for order {} (status {}): no nostr client ({e}); queued for republish",
                    order_updated.id,
                    status
                );
                mark_orderbook_publish_failed_at_for(order.id, stamp.generation, publication);
            }
        }
    };

    info!(
        "Order Id: {} updated Nostr new Status: {}",
        order.id,
        status.to_string()
    );

    Ok(Some(order_updated))
}

pub async fn connect_nostr() -> Result<Client, MostroError> {
    let nostr_settings = Settings::get_nostr();

    // Daemon inbox client: shared size limits, but **no**
    // `verify_subscriptions`. The long-lived `.limit(0)` subscription in
    // `main.rs` must not count pre-EOSE frames against a zero limit — that
    // would drop matching trade messages before dispatch (hermeme, PR #841).
    // Price queries use [`connect_price_nostr`] / [`PRICE_NOSTR_CLIENT`] with
    // verification enabled instead.
    let client = mostro_nostr_client_options().build();

    // Add relays
    for relay in nostr_settings.relays.iter() {
        client
            .add_relay(relay)
            .await
            .map_err(|e| MostroInternalErr(ServiceError::NostrError(e.to_string())))?;
    }

    // Connect to relays and keep connection alive
    client.connect().await;

    Ok(client)
}

/// Build the dedicated price-provider Nostr client (same relays as the
/// daemon client, with [`price_nostr_client_options`]).
pub async fn connect_price_nostr() -> Result<Client, MostroError> {
    let nostr_settings = Settings::get_nostr();
    let client = price_nostr_client_options().build();

    for relay in nostr_settings.relays.iter() {
        client
            .add_relay(relay)
            .await
            .map_err(|e| MostroInternalErr(ServiceError::NostrError(e.to_string())))?;
    }

    client.connect().await;
    Ok(client)
}

/// Observable policy for Mostro Nostr clients. [`ClientBuilder`] is
/// constructed fresh by [`client_options_from_policy`], so production paths
/// go through this struct and tests assert on it directly (hermeme, PR #841).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MostroNostrClientPolicy {
    /// When true, the relay driver rejects non-matching / over-limit events
    /// before they enter the pool's EventId dedup set.
    pub verify_subscriptions: bool,
}

/// Daemon / inbox client: do **not** verify subscriptions (see [`connect_nostr`]).
pub(crate) fn daemon_nostr_client_policy() -> MostroNostrClientPolicy {
    MostroNostrClientPolicy {
        verify_subscriptions: false,
    }
}

/// Price kind-30078 queries: verify subscriptions so a noncompliant relay
/// cannot flood `stream_events`'s pool-side dedup set (ermeme, PR #841).
pub(crate) fn price_nostr_client_policy() -> MostroNostrClientPolicy {
    MostroNostrClientPolicy {
        verify_subscriptions: true,
    }
}

fn mostro_nostr_relay_limits() -> RelayLimits {
    let mut limits = RelayLimits::default();
    // Some specific events can have a bigger size than regular events
    // So we increase the limits for those events
    limits.messages.max_size = Some(6_000);
    limits.events.max_size = Some(6_500);
    limits
}

fn client_options_from_policy(policy: MostroNostrClientPolicy) -> ClientBuilder {
    let mut builder = ClientBuilder::new().relay_limits(mostro_nostr_relay_limits());
    if policy.verify_subscriptions {
        builder = builder.verify_subscriptions(true);
    }
    builder
}

/// Process-wide daemon Nostr [`ClientBuilder`] (inbox / publishing).
pub(crate) fn mostro_nostr_client_options() -> ClientBuilder {
    client_options_from_policy(daemon_nostr_client_policy())
}

/// Price-provider Nostr [`ClientBuilder`]: size limits plus subscription
/// filter verification, scoped away from the daemon inbox client.
pub(crate) fn price_nostr_client_options() -> ClientBuilder {
    client_options_from_policy(price_nostr_client_policy())
}

/// Which caller drove `show_hold_invoice`, and therefore which order
/// statuses its compare-and-swap may still overwrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldInvoiceOrigin {
    /// A take handler: `take_sell`, `take_buy`, or the post-bond resume.
    /// Only the pre-trade statuses may be swapped out, so a take that raced
    /// in behind an already-committed one loses instead of clobbering it.
    Take,
    /// `add_invoice`: the buyer supplied their payout invoice, so the row
    /// legitimately sits at `waiting-buyer-invoice` — and only there, with
    /// that same buyer: a row the timeout job sent back to `pending` must
    /// not be reclaimed by the buyer it timed out.
    BuyerInvoice,
}

impl HoldInvoiceOrigin {
    fn completes_waiting_buyer_invoice(self) -> bool {
        matches!(self, Self::BuyerInvoice)
    }

    /// The take publishes the order as `in-progress`; `add_invoice` follows a
    /// `waiting-buyer-invoice` revision that already did.
    fn publication(self) -> OrderPublication {
        match self {
            Self::Take => OrderPublication::Take,
            Self::BuyerInvoice => OrderPublication::Transition,
        }
    }
}

pub async fn show_hold_invoice(
    my_keys: &Keys,
    payment_request: Option<String>,
    buyer_pubkey: &PublicKey,
    seller_pubkey: &PublicKey,
    mut order: Order,
    request_id: Option<u64>,
    origin: HoldInvoiceOrigin,
) -> Result<(), MostroError> {
    let mut ln_client = lightning::LndConnector::new().await?;
    // Seller pays only the order amount and their Mostro fee
    // Dev fee is NOT charged to seller - it's paid by mostrod from its earnings
    let new_amount = order.amount + order.fee;

    // Now we generate the hold invoice that seller should pay
    let (invoice_response, preimage, hash) = ln_client
        .create_hold_invoice(
            &messages::hold_invoice_description(
                &order.id.to_string(),
                &order.fiat_code,
                &order.fiat_amount.to_string(),
            )
            .map_err(|e| MostroInternalErr(ServiceError::HoldInvoiceError(e.to_string())))?,
            new_amount,
        )
        .await
        .map_err(|e| MostroInternalErr(ServiceError::HoldInvoiceError(e.to_string())))?;
    if let Some(invoice) = payment_request {
        order.buyer_invoice = Some(invoice);
    };

    // Using CRUD to update all fiels
    order.preimage = Some(bytes_to_string(&preimage));
    order.hash = Some(bytes_to_string(&hash));
    order.status = Status::WaitingPayment.to_string();
    // `taken_at` anchors the waiting-state timeout clock
    // (`find_order_by_seconds`), and the blame in
    // `slash_or_release_on_timeout` falls on whoever holds the current
    // waiting duty. Entering `waiting-payment` starts the *seller's* duty,
    // so the clock must restart here: keeping the take-time value would let
    // a buyer who stalled through `waiting-buyer-invoice` eat the seller's
    // window and get the maker's bond wrongly slashed. The CAS below
    // persists this same struct, so the fresh anchor rides the same write.
    order.set_timestamp_now();
    order.buyer_pubkey = Some(buyer_pubkey.to_string());
    order.seller_pubkey = Some(seller_pubkey.to_string());

    // We need to publish a new event with the new status
    let pool = db::connect()
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    let order_updated = update_order_event_for(
        my_keys,
        Status::WaitingPayment,
        &order,
        origin.publication(),
    )
    .await
    .map_err(|e| MostroInternalErr(ServiceError::NostrError(e.to_string())))?;
    // Compare-and-swap the escrow storage: if the order left the pre-trade
    // window while the hold invoice was being created at LND (e.g. a maker
    // cancel committed), persisting this snapshot would resurrect the row
    // and strand the invoice. On a miss, cancel the orphaned invoice and
    // bail instead. The `add_invoice` origin swaps out only
    // `waiting-buyer-invoice` held by the same buyer; a take arriving from
    // there raced in behind a committed take and must lose rather than
    // clobber it, and a buyer invoice arriving after the timeout job
    // republished the order must lose rather than reclaim it.
    let won = db::cas_complete_pretrade_take(
        &pool,
        &order_updated,
        origin.completes_waiting_buyer_invoice(),
    )
    .await?;
    if !won {
        if let Err(e) = ln_client.cancel_hold_invoice(&bytes_to_string(&hash)).await {
            tracing::warn!(
                "Order id {}: best-effort cancel of orphaned hold invoice failed: {e}",
                order.id
            );
        }
        republish_winning_state_after_cas_miss_for(&pool, my_keys, order.id, origin.publication())
            .await;
        return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
    }

    let mut new_order = order.as_new_order();
    new_order.status = Some(Status::WaitingPayment);
    new_order.amount = new_amount;
    // Clear buyer_invoice to avoid leaking buyer's payment info to seller
    new_order.buyer_invoice = None;

    // We create a Message to send the hold invoice to seller
    enqueue_order_msg(
        request_id,
        Some(order.id),
        Action::PayInvoice,
        Some(Payload::PaymentRequest(
            Some(new_order),
            invoice_response.payment_request,
            None,
        )),
        *seller_pubkey,
        order.trade_index_seller,
    )
    .await;

    // We notify the buyer (maker) that their order was taken and seller must pay the hold invoice
    enqueue_order_msg(
        request_id,
        Some(order.id),
        Action::WaitingSellerToPay,
        None,
        *buyer_pubkey,
        order.trade_index_buyer,
    )
    .await;

    let _ = invoice_subscribe(hash, request_id).await;

    Ok(())
}

/// Cashu analogue of [`show_hold_invoice`] (Track A **TA-2**,
/// `docs/cashu/02-track-a-lock.md` §5).
///
/// Instead of creating a Lightning hold invoice, ask the **seller** to lock the
/// trade amount in a 2-of-3 Cashu token: advance the order to `WaitingPayment`
/// (where the CAS in `add_cashu_escrow_action` expects it), record both trade
/// pubkeys, publish the updated order event, and enqueue an escrow request to
/// the seller carrying everything the client needs to build the 2-of-3
/// (`order.amount`, the buyer and seller trade pubkeys). The buyer (taker) gets
/// a "waiting for the seller" notice — the buyer redeems the ecash directly
/// later, so there is **no** buyer payout invoice in Cashu mode.
///
/// The escrow token locks `order.amount` **exactly** — the Mostro fee is a
/// separate token (Option 2, added in TA-1f). The **mint URL** and the
/// **locktime floor** are node policy the daemon enforces authoritatively when
/// the seller submits (`add_cashu_escrow_action` §5/§7), so a client that funds
/// against the wrong mint or with too short a locktime is simply rejected and
/// retries — they are not carried in this request payload (the 0.14.0 protocol
/// has no field for them).
///
/// The request is delivered as `Action::WaitingSellerToPay` carrying a
/// `Payload::Order` whose `buyer_trade_pubkey`/`seller_trade_pubkey` are set;
/// on a Cashu node the seller's client reads that as "lock the escrow" (the
/// Lightning path instead sends `Action::PayInvoice` with a bolt11).
pub async fn show_cashu_escrow_request(
    pool: &Pool<Sqlite>,
    my_keys: &Keys,
    buyer_pubkey: &PublicKey,
    seller_pubkey: &PublicKey,
    mut order: Order,
    request_id: Option<u64>,
) -> Result<(), MostroError> {
    // Claim the transition before writing anything. Two concurrent takes on the
    // same pending order both pass the caller's in-memory `check_status`, and
    // the full-row `update` below is built from a copy read before either ran:
    // the loser would rewrite the status back to `WaitingPayment` with its own
    // trade keys and null every column its stale copy does not carry —
    // including a `cashu_escrow_token` the TA-1 CAS may already have persisted.
    // Only the winner proceeds; the loser aborts having changed nothing.
    //
    // `Pending` is the only reachable pre-state here even though both callers
    // also admit `WaitingTakerBond`: `validate_cashu_settings`
    // (`src/config/util.rs`) rejects `cashu.enabled` together with
    // `anti_abuse_bond.enabled` as a startup-fatal error (§4.5), so a Cashu node
    // never mints a `WaitingTakerBond` order. If that exclusivity is ever
    // relaxed, this claim must accept both statuses — otherwise a legitimate
    // take on a bonded order is refused here with `NotAllowedByStatus`.
    if !claim_order_status(pool, order.id, Status::Pending, Status::WaitingPayment).await? {
        tracing::info!(
            "cashu take: order {} was claimed concurrently or already funded — refusing the take",
            order.id
        );
        return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
    }

    order.status = Status::WaitingPayment.to_string();
    order.buyer_pubkey = Some(buyer_pubkey.to_string());
    order.seller_pubkey = Some(seller_pubkey.to_string());

    // Publish the updated (WaitingPayment) order event, then persist the full
    // row. The full-row write is built from `order`, the copy read before the
    // CAS, so between the two TA-1's lock CAS — which fires on
    // `WaitingPayment` — would be clobbered: the write would null
    // `cashu_escrow_token` / `cashu_escrow_locked_at`, the exact damage the
    // claim above exists to prevent, arriving via the seller instead of a
    // second taker.
    //
    // That window is closed by ordering elsewhere, not by anything in this
    // function: the seller cannot build the 2-of-3 without the buyer's trade
    // pubkey, which only ships in the message enqueued *below* the write, and
    // at this point the row carries no `buyer_pubkey` for the lock handler to
    // validate against. Do not move either `enqueue_order_msg` above the
    // `update` without re-reading the row (or narrowing the write) first.
    //
    // This is the take, so it publishes `in-progress`: nothing after it on
    // the Cashu path (`active`, `fiat-sent`) is published.
    let order_updated = update_order_event_for(
        my_keys,
        Status::WaitingPayment,
        &order,
        OrderPublication::Take,
    )
    .await
    .map_err(|e| MostroInternalErr(ServiceError::NostrError(e.to_string())))?;
    order_updated
        .update(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    // Build the escrow request for the seller.
    let mut new_order = order.as_new_order();
    new_order.status = Some(Status::WaitingPayment);
    new_order.amount = order.amount;
    new_order.buyer_trade_pubkey = Some(buyer_pubkey.to_string());
    new_order.seller_trade_pubkey = Some(seller_pubkey.to_string());
    // No buyer invoice in Cashu mode.
    new_order.buyer_invoice = None;

    enqueue_order_msg(
        request_id,
        Some(order.id),
        Action::WaitingSellerToPay,
        Some(Payload::Order(new_order)),
        *seller_pubkey,
        order.trade_index_seller,
    )
    .await;

    // Notify the buyer (taker) that their order was taken and the seller must
    // lock the escrow.
    enqueue_order_msg(
        request_id,
        Some(order.id),
        Action::WaitingSellerToPay,
        None,
        *buyer_pubkey,
        order.trade_index_buyer,
    )
    .await;

    Ok(())
}

// Create function to reuse in case of resubscription
pub async fn invoice_subscribe(hash: Vec<u8>, request_id: Option<u64>) -> Result<(), MostroError> {
    let mut ln_client_invoices = lightning::LndConnector::new().await?;
    let (tx, mut rx) = channel(100);

    let invoice_task = {
        async move {
            let _ = ln_client_invoices
                .subscribe_invoice(hash, tx)
                .await
                .map_err(|e| e.to_string());
        }
    };
    tokio::spawn(invoice_task);

    // Arc clone db pool to safe use across threads
    let pool = get_db_pool();

    let subs = {
        async move {
            // Receiving msgs from the invoice subscription.
            while let Some(msg) = rx.recv().await {
                let hash = bytes_to_string(msg.hash.as_ref());
                // If this invoice was paid by the seller
                if msg.state == InvoiceState::Accepted {
                    let keys = match get_keys() {
                        Ok(k) => k,
                        Err(e) => {
                            info!("Failed to get keys: {e}");
                            continue;
                        }
                    };
                    if let Err(e) = flow::hold_invoice_paid(&hash, request_id, &pool, keys).await {
                        info!("Invoice flow error {e}");
                    } else {
                        info!("Invoice with hash {hash} accepted!");
                    }
                } else if msg.state == InvoiceState::Settled {
                    // If the payment was settled
                    if let Err(e) = flow::hold_invoice_settlement(&hash, &pool).await {
                        info!("Invoice flow error {e}");
                    }
                } else if msg.state == InvoiceState::Canceled {
                    // If the payment was canceled
                    let keys = match get_keys() {
                        Ok(k) => k,
                        Err(e) => {
                            info!("Failed to get keys: {e}");
                            continue;
                        }
                    };
                    if let Err(e) = flow::hold_invoice_canceled(&hash, &pool, keys).await {
                        info!("Invoice flow error {e}");
                    }
                } else {
                    info!("Invoice with hash: {hash} subscribed!");
                }
            }
        }
    };
    tokio::spawn(subs);
    Ok(())
}

/// Price a market order and compute its Mostro fee in one step.
///
/// Converts `fiat_amount` (denominated in `fiat_code`) to sats through the
/// cache-backed [`get_market_quote`], applying `premium`, then derives the
/// Mostro fee from that amount. Returns `(sats_amount, fee)` — the order
/// amount in sats first, the fee in sats second. Errors bubble up from the
/// quote path: `PriceTooStale` when the cached rate is past the staleness
/// window, `NoAPIResponse` when the currency has no cached price yet.
pub fn get_market_amount_and_fee(
    fiat_amount: i64,
    fiat_code: &str,
    premium: i64,
) -> Result<(i64, i64), MostroError> {
    // Update amount order
    let new_sats_amount = get_market_quote(&fiat_amount, fiat_code, premium)?;
    let fee = get_fee(new_sats_amount);

    Ok((new_sats_amount, fee))
}

/// Set order sats amount, this used when a buyer takes a sell order
pub async fn set_waiting_invoice_status(
    order: &mut Order,
    buyer_pubkey: PublicKey,
    request_id: Option<u64>,
) -> Result<i64> {
    let kind = OrderKind::from_str(&order.kind)
        .map_err(|_| MostroCantDo(CantDoReason::InvalidOrderKind))?;
    let status = Status::WaitingBuyerInvoice;

    // Buyer receives order amount minus only the Mostro fee
    // Dev fee is NOT charged to buyer - it's paid by mostrod from its earnings
    let buyer_final_amount = order.amount.saturating_sub(order.fee);
    // We send this data related to the buyer
    let order_data = SmallOrder::new(
        Some(order.id),
        Some(kind),
        Some(status),
        buyer_final_amount,
        order.fiat_code.clone(),
        order.min_amount,
        order.max_amount,
        order.fiat_amount,
        order.payment_method.clone(),
        order.premium,
        None,
        None,
        None,
        Some(order.created_at),
        None,
    );
    // We create a Message
    enqueue_order_msg(
        request_id,
        Some(order.id),
        Action::AddInvoice,
        Some(Payload::Order(order_data)),
        buyer_pubkey,
        order.trade_index_buyer,
    )
    .await;

    // We notify the seller (maker) that their order was taken and buyer must add invoice
    let seller_pubkey = order.get_seller_pubkey().map_err(MostroInternalErr)?;
    enqueue_order_msg(
        request_id,
        Some(order.id),
        Action::WaitingBuyerInvoice,
        None,
        seller_pubkey,
        order.trade_index_seller,
    )
    .await;

    Ok(order.amount)
}

/// Send message to buyer and seller to vote for counterpart
pub async fn rate_counterpart(
    buyer_pubkey: &PublicKey,
    seller_pubkey: &PublicKey,
    order: &Order,
    request_id: Option<u64>,
) -> Result<()> {
    // Send dm to counterparts
    // to buyer
    enqueue_order_msg(
        request_id,
        Some(order.id),
        Action::Rate,
        None,
        *buyer_pubkey,
        None,
    )
    .await;
    // to seller
    enqueue_order_msg(
        request_id,
        Some(order.id),
        Action::Rate,
        None,
        *seller_pubkey,
        None,
    )
    .await;

    Ok(())
}

/// Settle a seller hold invoice
#[allow(clippy::too_many_arguments)]
pub async fn settle_seller_hold_invoice(
    event: &UnwrappedMessage,
    escrow: &mut dyn EscrowBackend,
    action: Action,
    is_admin: bool,
    order: &Order,
) -> Result<(), MostroError> {
    // Get seller pubkey
    let seller_pubkey = order
        .get_seller_pubkey()
        .map_err(|_| MostroCantDo(CantDoReason::InvalidPubkey))?
        .to_string();
    // Get sender pubkey (trade key that authored the rumor)
    let sender_pubkey = event.sender.to_string();
    // Check if the pubkey is right
    if !is_admin && sender_pubkey != seller_pubkey {
        return Err(MostroCantDo(CantDoReason::InvalidPubkey));
    }

    // Settling the hold invoice
    if let Some(preimage) = order.preimage.as_ref() {
        escrow.settle_hold_invoice(preimage).await?;
        info!("{action}: Order Id {}: hold invoice settled", order.id);
    } else {
        return Err(MostroCantDo(CantDoReason::InvalidInvoice));
    }
    Ok(())
}

/// Nominal seconds per block for CLTV-horizon math (10 min). Bitcoin's
/// long-run average. Time-based deadlines derived from it are only an
/// approximation of the real, block-height-measured CLTV horizon — the
/// escrow-deadline guardian consults the chain height and the accepted
/// HTLC's actual expiry height when LND can answer, and falls back to
/// this nominal clock only when it cannot. The maker-bond book window
/// (`app::bond::horizon`) uses the same clock.
pub(crate) const SECS_PER_BLOCK: i64 = 600;

/// Seconds between the escrow payment and the moment the deadline
/// guardian acts: `(cltv_delta - margin)` blocks. The margin is used as
/// configured, the same value the chain-height check compares against;
/// startup validation guarantees `margin < cltv_delta`. Saturates at 0
/// for settings built without that validation.
pub fn escrow_guard_window_secs(cltv_delta_blocks: u32, margin_blocks: u32) -> i64 {
    i64::from(cltv_delta_blocks.saturating_sub(margin_blocks)) * SECS_PER_BLOCK
}

/// Unix timestamp from which the escrow-deadline guardian acts on an
/// order when no chain view is available: the nominal CLTV horizon minus
/// the safety margin, measured in 10-minute blocks from the moment the
/// escrow was observed (`invoice_held_at`). Only a fallback — the real
/// deadline is the accepted HTLC's expiry height vs the chain tip.
/// `None` when `invoice_held_at` is 0 (escrow never observed).
pub fn escrow_action_deadline_unix(
    invoice_held_at: i64,
    cltv_delta_blocks: u32,
    margin_blocks: u32,
) -> Option<i64> {
    if invoice_held_at == 0 {
        return None;
    }
    Some(invoice_held_at + escrow_guard_window_secs(cltv_delta_blocks, margin_blocks))
}

pub fn bytes_to_string(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut output, b| {
        let _ = write!(output, "{:02x}", b);
        output
    })
}

pub async fn enqueue_cant_do_msg(
    request_id: Option<u64>,
    order_id: Option<Uuid>,
    reason: CantDoReason,
    destination_key: PublicKey,
) {
    // Send message to event creator
    let message = Message::cant_do(order_id, request_id, Some(Payload::CantDo(Some(reason))));
    MESSAGE_QUEUES
        .queue_order_cantdo
        .write()
        .await
        .push((message, destination_key));
}

pub async fn enqueue_restore_session_msg(payload: Option<Payload>, destination_key: PublicKey) {
    // Send message to event creator
    let message = Message::new_restore(payload);
    MESSAGE_QUEUES
        .queue_restore_session_msg
        .write()
        .await
        .push((message, destination_key));
}

pub async fn enqueue_order_msg(
    request_id: Option<u64>,
    order_id: Option<Uuid>,
    action: Action,
    payload: Option<Payload>,
    destination_key: PublicKey,
    trade_index: Option<i64>,
) {
    // Send message to event creator
    let message = Message::new_order(order_id, request_id, trade_index, action, payload);
    MESSAGE_QUEUES
        .queue_order_msg
        .write()
        .await
        .push((message, destination_key));
}

pub fn get_fiat_amount_requested(order: &Order, msg: &Message) -> Option<i64> {
    // Check if order is range and get amount request after checking boundaries
    // set order fiat amount to the value requested preparing for hold invoice
    if order.is_range_order() {
        if let Some(amount_buyer) = msg.get_inner_message_kind().get_amount() {
            info!("amount_buyer: {amount_buyer}");
            match Some(amount_buyer) <= order.max_amount && Some(amount_buyer) >= order.min_amount {
                true => Some(amount_buyer),
                false => None,
            }
        } else {
            None
        }
    } else {
        // If order is not a range order return an Option with fiat amount of the order
        Some(order.fiat_amount)
    }
}

/// Getter function with error management for nostr Client
pub fn get_nostr_client() -> Result<&'static Client, MostroError> {
    if let Some(client) = NOSTR_CLIENT.get() {
        Ok(client)
    } else {
        Err(MostroInternalErr(ServiceError::NostrError(
            "Client not initialized!".to_string(),
        )))
    }
}

/// Lazy getter for the price-provider Nostr client ([`PRICE_NOSTR_CLIENT`]).
///
/// Initialized on first price fetch so operators who disable the Nostr
/// provider never open a second relay pool. Uses [`connect_price_nostr`] —
/// `verify_subscriptions(true)` only on this client.
pub async fn get_price_nostr_client() -> Result<&'static Client, MostroError> {
    if let Some(client) = PRICE_NOSTR_CLIENT.get() {
        return Ok(client);
    }

    let client = connect_price_nostr().await?;
    // Another task may have won the race; drop our duplicate and use theirs.
    let _ = PRICE_NOSTR_CLIENT.set(client);
    PRICE_NOSTR_CLIENT.get().ok_or_else(|| {
        MostroInternalErr(ServiceError::NostrError(
            "Price Nostr client not initialized!".to_string(),
        ))
    })
}

/// Getter function with error management for nostr relays
pub async fn get_nostr_relays() -> Option<HashMap<RelayUrl, Relay>> {
    if let Some(client) = NOSTR_CLIENT.get() {
        Some(client.relays().await)
    } else {
        None
    }
}

pub async fn get_dispute(msg: &Message, pool: &Pool<Sqlite>) -> Result<Dispute, MostroError> {
    let dispute_msg = msg.get_inner_message_kind();
    let dispute_id = dispute_msg
        .id
        .ok_or(MostroInternalErr(ServiceError::InvalidDisputeId))?;
    let dispute = Dispute::by_id(pool, dispute_id)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    if let Some(dispute) = dispute {
        Ok(dispute)
    } else {
        Err(MostroInternalErr(ServiceError::InvalidDisputeId))
    }
}

pub async fn get_order(msg: &Message, pool: &Pool<Sqlite>) -> Result<Order, MostroError> {
    let order_msg = msg.get_inner_message_kind();
    let order_id = order_msg.id.ok_or(MostroCantDo(CantDoReason::NotFound))?;
    let order = Order::by_id(pool, order_id)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    if let Some(order) = order {
        Ok(order)
    } else {
        Err(MostroCantDo(CantDoReason::NotFound))
    }
}

/// Efficiently retrieves multiple orders by their IDs for a specific user
///
/// # Arguments
/// * `pool` - Database connection pool
/// * `orders` - Vector of order IDs as UUIDs
/// * `user_pubkey` - Public key of the user requesting the orders
///
/// # Returns
/// * `Result<Vec<Order>, MostroError>` - Vector of found orders that belong to the user, empty if no orders found or input is empty
///
/// # Behavior
/// - Returns empty vector if input `orders` is empty
/// - Returns only the orders that exist in the database AND belong to the user (as buyer or seller)
/// - Uses a single SQL query with IN clause and user validation for efficiency
/// - Validates that the user has access to the requested orders
pub async fn get_user_orders_by_id(
    pool: &Pool<Sqlite>,
    orders: &[Uuid],
    user_pubkey: &str,
) -> Result<Vec<Order>, MostroError> {
    // Return empty vector if no orders requested
    if orders.is_empty() {
        return Ok(Vec::new());
    }

    let mut query_builder = QueryBuilder::new("SELECT * FROM orders WHERE id IN (");

    {
        let mut separated = query_builder.separated(", ");
        for order_id in orders {
            separated.push_bind(order_id);
        }
    }

    query_builder.push(") AND (");
    query_builder.push("master_buyer_pubkey = ");
    query_builder.push_bind(user_pubkey);
    query_builder.push(" OR master_seller_pubkey = ");
    query_builder.push_bind(user_pubkey);
    query_builder.push(")");

    // Preserve the caller requested order sequence so that response payload matches
    query_builder.push(" ORDER BY CASE id");
    for (index, order_id) in orders.iter().enumerate() {
        query_builder.push(" WHEN ");
        query_builder.push_bind(order_id);
        query_builder.push(" THEN ");
        query_builder.push_bind(index as i64);
    }
    query_builder.push(" END");

    let found_orders = query_builder
        .build_query_as::<Order>()
        .fetch_all(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(found_orders)
}

pub async fn validate_invoice(msg: &Message, order: &Order) -> Result<Option<String>, MostroError> {
    // init payment request to None
    let mut payment_request = None;
    // if payment request is present
    if let Some(pr) = msg.get_inner_message_kind().get_payment_request() {
        // Calculate total buyer fees (only Mostro fee)
        // Dev fee is NOT charged to buyer - it's paid by mostrod from its earnings
        let total_buyer_fees = order.fee;

        // if invoice is valid
        if is_valid_invoice(
            pr.clone(),
            Some(order.amount as u64),
            Some(total_buyer_fees as u64),
        )
        .await
        .is_err()
        {
            return Err(MostroCantDo(CantDoReason::InvalidInvoice));
        }
        // if invoice is valid return it
        else {
            payment_request = Some(pr);
        }
    }
    Ok(payment_request)
}

/// The `since` Mostro publishes for a user whose record was created at
/// `created_at`: the date of their first trade, truncated to its UTC day by
/// core so it cannot link the user's trade pubkeys together.
///
/// `None` when there is no real date (`created_at` unset or corrupt), so the
/// field is omitted instead of reading as 1 January 1970.
pub fn first_trade_since(created_at: i64) -> Option<u64> {
    (created_at > 0).then(|| day_truncate(created_at))
}

/// Reputation as a `UserInfo`: sent to the counterparty in the `Peer`
/// payload, and to the user themself in the `user-info` reply. Zeroed for a
/// user Mostro does not know. `operating_days` stays next to `since` for the
/// deprecation window; both emitters are listed in
/// `docs/REPUTATION_PORTABILITY.md` §6.1 for its removal.
pub(crate) fn peer_reputation(user: Option<&User>, now: u64) -> UserInfo {
    match user {
        Some(user) => UserInfo {
            rating: user.total_rating,
            reviews: user.total_reviews,
            // Same rule as `days` on the published events: no date, no age.
            operating_days: match user.created_at {
                created_at if created_at > 0 => now.saturating_sub(created_at as u64) / 86400,
                _ => 0,
            },
            since: first_trade_since(user.created_at),
        },
        None => UserInfo::default(),
    }
}

pub async fn notify_taker_reputation(
    pool: &Pool<Sqlite>,
    order: &Order,
) -> Result<(), MostroError> {
    // Check if is buy or sell order we need this info to understand the user needed and the receiver of notification
    let is_buy_order = order.is_buy_order().is_ok();
    // Get user needed
    let user = match is_buy_order {
        true => order.master_seller_pubkey.clone(),
        false => order.master_buyer_pubkey.clone(),
    };

    let master_key = match user {
        Some(user) => user.to_string(),
        None => return Err(MostroCantDo(CantDoReason::InvalidPubkey)),
    };

    let user = is_user_present(pool, master_key).await.ok();
    let reputation_data = peer_reputation(user.as_ref(), Timestamp::now().as_secs());

    // Get order status
    let order_status = order.get_order_status().map_err(MostroInternalErr)?;

    // Get action for info message and receiver key
    let (action, receiver) = match order_status {
        Status::WaitingBuyerInvoice => {
            if !is_buy_order {
                (
                    Action::PayInvoice,
                    order.get_seller_pubkey().map_err(MostroInternalErr)?,
                )
            } else {
                //FIX for the case of a buy order and maker is adding invoice
                // just return ok
                return Ok(());
            }
        }
        Status::WaitingPayment => {
            if is_buy_order {
                (
                    Action::AddInvoice,
                    order.get_buyer_pubkey().map_err(MostroInternalErr)?,
                )
            } else {
                return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
            }
        }
        _ => {
            return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));
        }
    };

    enqueue_order_msg(
        None,
        Some(order.id),
        action,
        Some(Payload::Peer(Peer {
            pubkey: "".to_string(),
            reputation: Some(reputation_data),
        })),
        receiver,
        None,
    )
    .await;
    Ok(())
}

/// Whether the maker bond is waived for this new order (issue #1201).
///
/// The bond settings come in as a parameter, not from the global config, so
/// the rule can be tested. See `crate::app::bond::maker_bond_exempt`.
fn maker_bond_exempt_for(
    cfg: Option<&crate::config::AntiAbuseBondSettings>,
    order: &Order,
) -> Result<bool, MostroError> {
    let Some(cfg) = cfg else {
        return Ok(false);
    };
    // Cheap check first: the price lookup behind the notional runs only on
    // a node that turned the exemption on.
    if cfg.maker_bond_exempt_below_sats.is_none_or(|t| t <= 0) {
        return Ok(false);
    }
    let notional = maker_bond_notional_sats(order)?;
    Ok(crate::app::bond::maker_bond_exempt(cfg, notional))
}

#[cfg(test)]
mod tests {
    fn bond_exempt_cfg(threshold: Option<i64>) -> crate::config::AntiAbuseBondSettings {
        crate::config::AntiAbuseBondSettings {
            enabled: true,
            apply_to: crate::config::BondApplyTo::Both,
            maker_bond_exempt_below_sats: threshold,
            ..Default::default()
        }
    }

    fn small_order_of_kind(kind: mostro_core::order::Kind, amount: i64) -> Order {
        Order {
            kind: kind.to_string(),
            amount,
            fiat_code: "USD".to_string(),
            fiat_amount: 10,
            ..Default::default()
        }
    }

    #[test]
    fn maker_bond_exempt_for_waives_a_small_order_of_either_kind() {
        use mostro_core::order::Kind;
        let cfg = bond_exempt_cfg(Some(9000));
        for kind in [Kind::Buy, Kind::Sell] {
            let order = small_order_of_kind(kind, 5000);
            assert!(maker_bond_exempt_for(Some(&cfg), &order).unwrap());
        }
    }

    #[test]
    fn maker_bond_exempt_for_keeps_the_bond_in_every_other_case() {
        use mostro_core::order::Kind;
        let cfg = bond_exempt_cfg(Some(9000));
        let off = bond_exempt_cfg(None);
        let zero = bond_exempt_cfg(Some(0));
        for kind in [Kind::Buy, Kind::Sell] {
            let at_threshold = small_order_of_kind(kind, 9000);
            assert!(!maker_bond_exempt_for(Some(&cfg), &at_threshold).unwrap());
            let small = small_order_of_kind(kind, 5000);
            assert!(!maker_bond_exempt_for(Some(&off), &small).unwrap());
            assert!(!maker_bond_exempt_for(Some(&zero), &small).unwrap());
            assert!(!maker_bond_exempt_for(None, &small).unwrap());
        }
    }

    fn market_order(kind: mostro_core::order::Kind, code: &str) -> Order {
        Order {
            kind: kind.to_string(),
            amount: 0,
            fiat_code: code.to_string(),
            fiat_amount: 10,
            ..Default::default()
        }
    }

    #[test]
    fn maker_bond_exempt_for_sizes_a_range_order_by_its_maximum() {
        use mostro_core::order::Kind;
        // 100_000 fiat per BTC: 1 fiat unit is 1000 sats, so a maximum of 4
        // is 4000 sats (exempt) and a maximum of 20 is 20_000 (bonded) even
        // though the minimum is tiny in both.
        BitcoinPriceManager::set_price_for_test("EXRNG1", 100_000.0);
        let cfg = bond_exempt_cfg(Some(9000));
        for (kind, max, exempt) in [
            (Kind::Buy, 4, true),
            (Kind::Buy, 20, false),
            (Kind::Sell, 4, true),
            (Kind::Sell, 20, false),
        ] {
            let order = Order {
                kind: kind.to_string(),
                amount: 0,
                fiat_code: "EXRNG1".to_string(),
                min_amount: Some(1),
                max_amount: Some(max),
                ..Default::default()
            };
            assert_eq!(maker_bond_exempt_for(Some(&cfg), &order).unwrap(), exempt);
        }
    }

    #[test]
    fn maker_bond_exempt_for_never_waives_when_the_amount_is_unknown() {
        use mostro_core::order::Kind;
        // No price for one code, a zero price for the other: the notional
        // cannot be computed, so the rule errors instead of waiving the bond.
        BitcoinPriceManager::set_price_for_test("EXZERO", 0.0);
        let cfg = bond_exempt_cfg(Some(9000));
        for (kind, code) in [
            (Kind::Buy, "EXNOPRICE"),
            (Kind::Buy, "EXZERO"),
            (Kind::Sell, "EXNOPRICE"),
            (Kind::Sell, "EXZERO"),
        ] {
            let order = market_order(kind, code);
            assert!(maker_bond_exempt_for(Some(&cfg), &order).is_err());
        }
    }

    #[test]
    fn maker_bond_exempt_for_rejects_a_range_without_a_positive_maximum() {
        use mostro_core::order::Kind;
        let cfg = bond_exempt_cfg(Some(9000));
        for (kind, max) in [(Kind::Buy, 0), (Kind::Sell, -5)] {
            let order = Order {
                kind: kind.to_string(),
                amount: 0,
                fiat_code: "EXNOPRICE".to_string(),
                min_amount: Some(1),
                max_amount: Some(max),
                ..Default::default()
            };
            assert!(maker_bond_exempt_for(Some(&cfg), &order).is_err());
        }
    }

    #[test]
    fn maker_bond_exempt_for_skips_the_price_lookup_when_the_exemption_is_off() {
        use mostro_core::order::Kind;
        // A node without the exemption must not depend on the price at all.
        let order = market_order(Kind::Buy, "EXNOPRICE");
        for cfg in [bond_exempt_cfg(None), bond_exempt_cfg(Some(0))] {
            assert!(!maker_bond_exempt_for(Some(&cfg), &order).unwrap());
        }
    }

    use super::*;
    use crate::bitcoin_price::BitcoinPriceManager;
    use mostro_core::message::{Message, MessageKind};
    use mostro_core::order::Order;
    use sqlx::sqlite::SqlitePoolOptions;
    use sqlx::SqlitePool;
    use std::sync::Once;
    use uuid::{uuid, Uuid};
    // Setup function to initialize common settings or data before tests
    static INIT: Once = Once::new();

    fn initialize() {
        INIT.call_once(|| {
            // `send_dm` reads the global config (DM expiration). Set the shared
            // test defaults so these tests don't depend on another module
            // having set it first; a no-op if one already did.
            let _ =
                crate::config::MOSTRO_CONFIG.set(crate::app::context::test_utils::test_settings());
        });
    }

    // ───────────────── outbound DM log line ─────────────────

    /// Sends `payload` through `send_dm` and returns what it logged.
    async fn send_dm_logs(
        action: Action,
        payload: Option<Payload>,
        request_id: Option<u64>,
    ) -> (uuid::Uuid, PublicKey, String) {
        initialize();
        let id = uuid::Uuid::new_v4();
        let receiver = Keys::generate().public_key();
        let message = Message::new_order(Some(id), request_id, None, action, payload);
        let json = message.as_json().unwrap();
        let (_, logs) = crate::app::context::test_utils::logged_on_this_thread(send_dm(
            receiver,
            &Keys::generate(),
            &json,
            None,
        ))
        .await;
        (id, receiver, logs)
    }

    /// The `send_dm` log names the event, action, order and request, and
    /// leaks neither the receiver's trade pubkey nor any of `secrets`.
    async fn assert_send_dm_log_redacts(
        action: Action,
        payload: Payload,
        request_id: Option<u64>,
        secrets: &[&str],
    ) {
        let (id, receiver, logs) = send_dm_logs(action.clone(), Some(payload), request_id).await;
        let line = logs
            .lines()
            .find(|l| l.contains("Sending message"))
            .unwrap_or_else(|| panic!("send_dm logged no message line: {logs}"));

        assert!(
            !line.contains("event_id"),
            "the event id leads to the receiver: {line}"
        );
        assert!(line.contains(&format!("action={action}")), "{line}");
        assert!(line.contains(&format!("order_id={id}")), "{line}");
        let request = request_id.map_or_else(|| "-".to_string(), |r| r.to_string());
        assert!(line.contains(&format!("request_id={request}")), "{line}");
        assert!(
            !logs.contains(&receiver.to_hex()),
            "log leaks the receiver: {logs}"
        );
        for secret in secrets {
            assert!(!logs.contains(secret), "log leaks {secret:?}: {logs}");
        }
    }

    #[tokio::test]
    async fn send_dm_log_omits_the_hold_invoice() {
        let invoice = "lnbcrt500u1p3l8zyapp5nc0ctxjt98xq9tgdgk9m8fepnp0kv6mnj6a83mfsannw46awdp4s";
        assert_send_dm_log_redacts(
            Action::PayInvoice,
            Payload::PaymentRequest(None, invoice.to_string(), None),
            Some(42),
            &[invoice, "lnbcrt"],
        )
        .await;
    }

    #[tokio::test]
    async fn send_dm_log_omits_the_buyer_payout_address() {
        let address = "buyer@wallet.example";
        assert_send_dm_log_redacts(
            Action::AddInvoice,
            Payload::PaymentRequest(None, address.to_string(), None),
            None,
            &[address, "wallet.example"],
        )
        .await;
    }

    #[tokio::test]
    async fn send_dm_log_omits_payer_data() {
        let hash = "a".repeat(64);
        assert_send_dm_log_redacts(
            Action::PayerDeclared,
            Payload::PayerDeclaration(PayerDeclaration::new(hash.clone())),
            Some(7),
            &[&hash],
        )
        .await;
        assert_send_dm_log_redacts(
            Action::PaymentHistory,
            Payload::PaymentHistory(PaymentHistory::unavailable(hash.clone())),
            None,
            &[&hash],
        )
        .await;
    }

    #[test]
    fn relay_refusals_keep_only_the_url_and_a_known_category() {
        let receiver = Keys::generate().public_key().to_hex();
        let url = |u: &str| RelayUrl::parse(u).unwrap();
        let failed = vec![
            (
                url("wss://a.example"),
                "blocked: not on the allowlist".to_string(),
            ),
            (
                url("wss://b.example"),
                "rate-limited: slow down".to_string(),
            ),
            (url("wss://c.example"), "timeout".to_string()),
            // A hostile relay echoing the event back, `p` tag included.
            (
                url("wss://d.example"),
                format!("invalid: [\"p\",\"{receiver}\"] content=Ag..."),
            ),
            (url("wss://e.example"), format!("{receiver}: echoed")),
        ];
        let summary = relay_refusals(&failed);
        assert_eq!(
            summary,
            "wss://a.example (blocked), wss://b.example (rate-limited), \
             wss://c.example (other), wss://d.example (invalid), wss://e.example (other)"
        );
        assert!(!summary.contains(&receiver));
    }

    #[test]
    fn or_dash_prints_the_value_or_a_dash() {
        assert_eq!(OrDash(Some(42)).to_string(), "42");
        assert_eq!(OrDash(None::<u64>).to_string(), "-");
    }

    // ───────────────── first-trade date (`since`) ─────────────────

    #[test]
    fn first_trade_since_truncates_to_the_utc_day() {
        // 2023-11-14 22:13:20 UTC; its UTC day starts at 1_699_920_000.
        assert_eq!(first_trade_since(1_700_000_000), Some(1_699_920_000));
        assert_eq!(first_trade_since(1_699_920_000), Some(1_699_920_000));
    }

    #[test]
    fn first_trade_since_is_none_without_a_real_date() {
        assert_eq!(first_trade_since(0), None);
        assert_eq!(first_trade_since(-1), None);
    }

    #[test]
    fn peer_reputation_fills_since_next_to_operating_days() {
        let user = User {
            total_rating: 4.5,
            total_reviews: 7,
            created_at: 1_700_000_000,
            ..Default::default()
        };
        let now = 1_700_000_000 + 10 * 86_400;
        let info = peer_reputation(Some(&user), now);
        assert_eq!(info.rating, 4.5);
        assert_eq!(info.reviews, 7);
        assert_eq!(info.operating_days, 10);
        assert_eq!(info.since, Some(1_699_920_000));
    }

    #[test]
    fn peer_reputation_of_unknown_user_has_no_since() {
        let info = peer_reputation(None, 1_700_000_000);
        assert_eq!(info.reviews, 0);
        assert_eq!(info.operating_days, 0);
        assert_eq!(info.since, None);
    }

    #[test]
    fn peer_reputation_without_a_first_trade_date_has_no_age() {
        let user = User {
            total_reviews: 2,
            created_at: 0,
            ..Default::default()
        };
        let info = peer_reputation(Some(&user), 1_700_000_000);
        assert_eq!(info.reviews, 2);
        // Not ~19,675 days since the epoch.
        assert_eq!(info.operating_days, 0);
        assert_eq!(info.since, None);
    }

    /// Regression: the CAS-miss repair timestamp must be strictly newer than
    /// `now`, otherwise a repair published in the same Unix second as the
    /// stale event ties on `created_at` and NIP-01's lowest-id tie-breaker
    /// can keep the stale state on relays.
    #[test]
    fn repair_timestamp_is_strictly_after_now() {
        let now = Timestamp::from(1_700_000_000);
        let repair = repair_timestamp(now);
        assert!(repair > now);
        assert_eq!(repair.as_secs(), now.as_secs() + 1);
    }

    // ───────────────── monotonic per-order created_at registry ─────────────────

    /// Two revisions of the same order in the same Unix second must not tie:
    /// NIP-01 breaks same-timestamp ties by lowest event id, which can keep a
    /// dead `pending` revision as the winning state on relays.
    #[test]
    fn info_event_timestamp_bumps_same_second_republish() {
        let d_tag = format!("info-{}", Uuid::new_v4());
        let now = Timestamp::from(1_700_000_000);
        let first = monotonic_info_event_timestamp(&d_tag, now);
        let republish = monotonic_info_event_timestamp(&d_tag, now);
        assert_eq!(first.as_secs(), 1_700_000_000);
        assert_eq!(republish.as_secs(), 1_700_000_001, "must be strictly later");
        let later = monotonic_info_event_timestamp(&d_tag, Timestamp::from(1_700_000_100));
        assert_eq!(later.as_secs(), 1_700_000_100, "wall clock wins once ahead");
    }

    #[test]
    fn monotonic_timestamp_bumps_same_second_revisions() {
        let order_id = Uuid::new_v4();
        let now = Timestamp::from(1_700_000_000);

        let first = monotonic_order_event_timestamp(order_id, now);
        let second = monotonic_order_event_timestamp(order_id, now);
        let third = monotonic_order_event_timestamp(order_id, now);

        assert_eq!(first.as_secs(), 1_700_000_000);
        assert_eq!(second.as_secs(), 1_700_000_001);
        assert_eq!(third.as_secs(), 1_700_000_002);
    }

    /// A later wall-clock candidate wins over `last + 1` — the registry only
    /// bumps when it must, so timestamps track real time whenever possible.
    #[test]
    fn monotonic_timestamp_uses_candidate_when_already_newer() {
        let order_id = Uuid::new_v4();

        let first = monotonic_order_event_timestamp(order_id, Timestamp::from(1_700_000_000));
        let later = monotonic_order_event_timestamp(order_id, Timestamp::from(1_700_000_100));

        assert_eq!(first.as_secs(), 1_700_000_000);
        assert_eq!(later.as_secs(), 1_700_000_100);
    }

    /// Orders are independent d-tags: one order's revisions must not bump
    /// another order's timestamps.
    #[test]
    fn monotonic_timestamp_is_per_order() {
        let now = Timestamp::from(1_700_000_000);
        let order_a = Uuid::new_v4();
        let order_b = Uuid::new_v4();

        let _ = monotonic_order_event_timestamp(order_a, now);
        let b = monotonic_order_event_timestamp(order_b, now);

        assert_eq!(
            b.as_secs(),
            now.as_secs(),
            "order_b must not inherit order_a's bump"
        );
    }

    /// The CAS-miss repair path still wins ordering when routed through the
    /// registry: the repair candidate (`now + 1`) can never be flattened back
    /// onto the stale revision's second.
    #[test]
    fn monotonic_timestamp_keeps_repair_strictly_after_stale() {
        let order_id = Uuid::new_v4();
        let now = Timestamp::from(1_700_000_000);

        let stale = monotonic_order_event_timestamp(order_id, now);
        let repair = monotonic_order_event_timestamp(order_id, repair_timestamp(now));

        assert!(repair > stale, "repair must out-order the stale revision");
    }

    /// The quiescence guard: an order stamped within the quiet window must
    /// not be stamped again by a reconciler republish (it could supersede a
    /// transition that published before persisting its CAS), while an order
    /// quiet for longer than the window stamps normally.
    #[test]
    fn quiescent_stamp_skips_recently_stamped_order() {
        let order_id = Uuid::new_v4();
        let now = Timestamp::from(1_700_000_000);
        let quiet = 120;

        let transition = stamp_orderbook_event(order_id, now);
        assert!(
            try_stamp_orderbook_event_quiescent(order_id, now, quiet).is_none(),
            "a republish racing a just-stamped transition must be refused"
        );
        assert!(
            try_stamp_orderbook_event_quiescent(
                order_id,
                Timestamp::from(now.as_secs() + quiet - 1),
                quiet
            )
            .is_none(),
            "still inside the quiet window"
        );

        let republish = try_stamp_orderbook_event_quiescent(
            order_id,
            Timestamp::from(now.as_secs() + quiet),
            quiet,
        )
        .expect("outside the quiet window the republish must stamp");
        assert!(republish.created_at > transition.created_at);
        assert!(
            republish.generation > transition.generation,
            "generation order must match stamp order"
        );
    }

    /// A never-stamped order (fresh daemon start) has no in-flight
    /// publication to protect; the quiescent stamp must proceed.
    #[test]
    fn quiescent_stamp_allows_never_stamped_order() {
        let order_id = Uuid::new_v4();
        let stamp =
            try_stamp_orderbook_event_quiescent(order_id, Timestamp::from(1_700_000_000), 120)
                .expect("an order with no registry entry must stamp");
        assert_eq!(stamp.created_at.as_secs(), 1_700_000_000);
    }

    /// A slow old send completing after a newer publication failed must not
    /// erase that newer failure: the newer publication's event never reached
    /// the relay, so the entry has to stay queued for the reconciler.
    #[tokio::test]
    async fn newer_failure_survives_older_success() {
        let _guard = ORDERBOOK_QUEUE_TEST_LOCK.lock().await;
        let order_id = Uuid::new_v4();

        mark_orderbook_publish_failed_at(order_id, 10);
        clear_orderbook_publish_failure_up_to(order_id, 9);
        assert!(
            is_orderbook_publish_queued(order_id),
            "an older success must not clear a newer failure"
        );

        // Re-marking with an older generation must not downgrade the entry.
        mark_orderbook_publish_failed_at(order_id, 5);
        clear_orderbook_publish_failure_up_to(order_id, 9);
        assert!(
            is_orderbook_publish_queued(order_id),
            "a stale re-mark must not downgrade the recorded failure"
        );

        clear_orderbook_publish_failure_up_to(order_id, 10);
        assert!(
            !is_orderbook_publish_queued(order_id),
            "a success at least as new as the failure clears it"
        );
    }

    // ───────────────── failed-publish queue (orderbook reconciler) ─────────────────

    /// A publish that cannot reach any relay must leave a trace: the order id
    /// is queued for the orderbook reconciler instead of silently diverging
    /// DB state from the advertised book (the finding's swallowed-publish
    /// defect: pre-fix this was a `warn!` and nothing else).
    #[tokio::test]
    async fn update_order_event_queues_republish_when_publish_fails() {
        init_globals();
        let _guard = ORDERBOOK_QUEUE_TEST_LOCK.lock().await;
        let keys = Keys::generate();

        // A `Canceled` transition emits an event but skips the reputation
        // lookup, so this test never touches the process-global DB pool.
        let order = base_order(OrderKind::Sell, Status::Pending);

        // The test-global Nostr client has no relays, so the send fails.
        let updated = update_order_event(&keys, Status::Canceled, &order)
            .await
            .expect("publish failure must not fail the caller");

        assert!(!updated.event_id.is_empty(), "event must still be built");
        assert!(
            is_orderbook_publish_queued(order.id),
            "failed publish must queue the order for the reconciler"
        );

        // A drained entry stays drained until the next failure.
        let drained = take_failed_orderbook_publishes();
        assert!(drained.iter().any(|(id, ..)| *id == order.id));
        assert!(!is_orderbook_publish_queued(order.id));
    }

    /// Attempt accounting: every recorded failure consumes an attempt, a
    /// requeue never does (and never downgrades), and a success resets the
    /// episode by removing the entry entirely.
    #[tokio::test]
    async fn republish_attempts_count_failures_not_requeues() {
        let _guard = ORDERBOOK_QUEUE_TEST_LOCK.lock().await;
        let order_id = Uuid::new_v4();

        mark_orderbook_publish_failed_at(order_id, 1);
        mark_orderbook_publish_failed_at(order_id, 2);
        assert_eq!(
            orderbook_publish_attempts(order_id),
            Some(2),
            "each recorded failure must consume one attempt"
        );

        // A requeue preserves the count and never downgrades it.
        requeue_orderbook_publish_failure(order_id, 2, 1, OrderPublication::Transition);
        assert_eq!(
            orderbook_publish_attempts(order_id),
            Some(2),
            "a requeue must not downgrade the consumed attempts"
        );
        requeue_orderbook_publish_failure(order_id, 2, 4, OrderPublication::Transition);
        assert_eq!(
            orderbook_publish_attempts(order_id),
            Some(4),
            "a requeue must keep the highest attempt count seen"
        );

        // A success removes the entry: the next episode starts fresh.
        clear_orderbook_publish_failure_up_to(order_id, 2);
        assert_eq!(orderbook_publish_attempts(order_id), None);
        mark_orderbook_publish_failed_at(order_id, 3);
        assert_eq!(
            orderbook_publish_attempts(order_id),
            Some(1),
            "a new failure after a success starts a fresh attempt budget"
        );
        clear_orderbook_publish_failure_up_to(order_id, 3);
    }

    /// A failed take keeps its intent through every merge, so the reconciler
    /// retries it as the take (issue #1129): a later ordinary failure or a
    /// requeue never downgrades it, and an ordinary failure on its own stays
    /// an ordinary transition.
    #[tokio::test]
    async fn republish_queue_never_downgrades_a_failed_take() {
        let _guard = ORDERBOOK_QUEUE_TEST_LOCK.lock().await;
        let take = Uuid::new_v4();
        let transition = Uuid::new_v4();

        mark_orderbook_publish_failed_at_for(take, 1, OrderPublication::Take);
        mark_orderbook_publish_failed_at(take, 2);
        requeue_orderbook_publish_failure(take, 2, 2, OrderPublication::Transition);
        mark_orderbook_publish_failed_at(transition, 1);

        assert_eq!(orderbook_publish_intent(take), Some(OrderPublication::Take));
        assert_eq!(
            orderbook_publish_intent(transition),
            Some(OrderPublication::Transition)
        );
        let drained = take_failed_orderbook_publishes();
        assert!(drained
            .iter()
            .any(|&(id, _, _, publication)| id == take && publication == OrderPublication::Take));
    }

    // ───────────────── take-window gate ─────────────────

    #[test]
    fn take_window_closed_for_expired_order() {
        let mut order = base_order(OrderKind::Sell, Status::Pending);
        let now = order.expires_at + 10;
        assert!(is_order_take_window_closed(&order, now));

        // Equality boundary: the expiry second itself is already closed.
        // Both take paths (`take_buy`, `take_sell`) gate through this
        // function with `Timestamp::now()`, so a take landing exactly at
        // `expires_at` must be rejected.
        assert!(is_order_take_window_closed(&order, order.expires_at));

        // Still-open window: not closed.
        assert!(!is_order_take_window_closed(&order, order.expires_at - 10));

        // Legacy rows without expires_at are exempt.
        order.expires_at = 0;
        assert!(!is_order_take_window_closed(&order, now));
    }

    #[test]
    fn stamp_protocol_version_follows_transport_on_every_variant() {
        use mostro_core::message::Action;

        // Whatever version a message carries, it goes out with the one the
        // transport speaks.
        let mut kind = MessageKind::new(None, Some(1), None, Action::CantDo, None);
        kind.version = 1;
        for mut msg in [
            Message::Order(kind.clone()),
            Message::Dispute(kind.clone()),
            Message::CantDo(kind.clone()),
            Message::Rate(kind.clone()),
            Message::Dm(kind.clone()),
            Message::Restore(kind.clone()),
        ] {
            stamp_protocol_version(&mut msg, Transport::Nip44Direct);
            assert_eq!(
                msg.get_inner_message_kind().version,
                Transport::Nip44Direct.protocol_version()
            );
        }
    }

    async fn setup_orders_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(":memory:")
            .await
            .unwrap();

        sqlx::query(include_str!("../migrations/20221222153301_orders.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(include_str!("../migrations/20251126120000_dev_fee.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(include_str!(
            "../migrations/20260530120000_cashu_escrow_fields.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();

        pool
    }

    async fn insert_order(
        pool: &SqlitePool,
        id: Uuid,
        identity_buyer_pubkey: Option<&str>,
        identity_seller_pubkey: Option<&str>,
        creator_pubkey: &str,
    ) {
        sqlx::query(
            r#"
            INSERT INTO orders (
                id,
                kind,
                event_id,
                creator_pubkey,
                status,
                premium,
                payment_method,
                amount,
                fiat_code,
                fiat_amount,
                created_at,
                expires_at,
                master_buyer_pubkey,
                master_seller_pubkey
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        "#,
        )
        .bind(id)
        .bind("buy")
        .bind(id.simple().to_string())
        .bind(creator_pubkey)
        .bind("active")
        .bind(0_i64)
        .bind("ln")
        .bind(1_000_i64)
        .bind("USD")
        .bind(1_000_i64)
        .bind(1_000_i64)
        .bind(2_000_i64)
        .bind(identity_buyer_pubkey)
        .bind(identity_seller_pubkey)
        .execute(pool)
        .await
        .unwrap();
    }

    #[test]
    fn test_bytes_to_string() {
        initialize();
        let bytes = vec![0xde, 0xad, 0xbe, 0xef];
        let result = bytes_to_string(&bytes);
        assert_eq!(result, "deadbeef");
    }

    /// `NOSTR_CLIENT` is a process-wide `OnceLock` that `initialize()` and
    /// every other test's `init_globals()` also install into, so the two
    /// halves of this used to live in separate tests: one asserted
    /// `get_nostr_client()` errors while the lock reads `None`, the other
    /// asserted it succeeds once set.
    ///
    /// That split was racy. Reading `NOSTR_CLIENT.get()` and then asserting
    /// on `get_nostr_client()` is a check-then-act on shared state: a
    /// concurrent test can install the client in between and flip the result
    /// from `Err` to `Ok`. Serializing just these two wouldn't fix it either,
    /// since any `init_globals()` caller sets the same lock.
    ///
    /// A `OnceLock` is monotonic — once installed it never reverts — so the
    /// post-set direction is the only one that holds no matter who wins the
    /// race. Assert that, and only that. The uninitialized branch is not
    /// deterministically reachable in a shared-process test binary.
    #[tokio::test]
    async fn get_nostr_client_succeeds_once_the_global_is_installed() {
        initialize();
        // Idempotent: whoever won the race already installed an equivalent
        // client, and `set` on an initialized `OnceLock` is a no-op.
        let _ = NOSTR_CLIENT.set(Client::default());

        assert!(
            NOSTR_CLIENT.get().is_some(),
            "the global must be installed after set()"
        );
        assert!(
            get_nostr_client().is_ok(),
            "an installed global must be readable"
        );
        // Monotonic: a second read cannot regress to Err.
        assert!(get_nostr_client().is_ok(), "OnceLock must not revert");
    }

    #[test]
    fn test_bytes_to_string_empty() {
        initialize();
        let bytes: Vec<u8> = vec![];
        let result = bytes_to_string(&bytes);
        assert_eq!(result, "");
    }

    /// The valid path is covered by the `send_dm_log_*` tests; whether a
    /// send then succeeds depends on the global Nostr client, so only the
    /// deterministic refusal is asserted here.
    #[tokio::test]
    async fn send_dm_rejects_an_unparseable_payload() {
        initialize();
        let result = send_dm(
            Keys::generate().public_key(),
            &Keys::generate(),
            "not a mostro message",
            None,
        )
        .await;
        assert!(matches!(
            result,
            Err(MostroInternalErr(ServiceError::MessageSerializationError))
        ));
    }

    #[tokio::test]
    async fn test_get_fiat_amount_requested() {
        initialize();
        let uuid = uuid!("308e1272-d5f4-47e6-bd97-3504baea9c23");
        let order = Order {
            amount: 1000,
            min_amount: Some(500),
            max_amount: Some(2000),
            ..Default::default()
        };
        let message = Message::Order(MessageKind::new(
            Some(uuid),
            Some(1),
            Some(1),
            Action::TakeSell,
            Some(Payload::Amount(order.amount)),
        ));
        let amount = get_fiat_amount_requested(&order, &message);
        assert_eq!(amount, Some(1000));
    }

    #[tokio::test]
    async fn test_get_user_orders_by_id_filters_and_preserves_order() {
        initialize();
        let pool = setup_orders_pool().await;
        let user_pubkey = "a".repeat(64);
        let other_pubkey = "b".repeat(64);

        let first_id = Uuid::new_v4();
        let second_id = Uuid::new_v4();
        let third_id = Uuid::new_v4();

        insert_order(
            &pool,
            first_id,
            Some(&user_pubkey),
            Some(&other_pubkey),
            &user_pubkey,
        )
        .await;
        insert_order(
            &pool,
            second_id,
            Some(&other_pubkey),
            Some(&user_pubkey),
            &user_pubkey,
        )
        .await;
        insert_order(
            &pool,
            third_id,
            Some(&other_pubkey),
            Some(&other_pubkey),
            &other_pubkey,
        )
        .await;

        let requested = vec![second_id, first_id, third_id];

        let orders = get_user_orders_by_id(&pool, &requested, &user_pubkey)
            .await
            .unwrap();

        assert_eq!(orders.len(), 2);
        assert_eq!(orders[0].id, second_id);
        assert_eq!(orders[1].id, first_id);
    }

    #[tokio::test]
    async fn test_get_user_orders_by_id_empty_input() {
        initialize();
        let pool = setup_orders_pool().await;
        let user_pubkey = "a".repeat(64);

        let orders = get_user_orders_by_id(&pool, &[], &user_pubkey)
            .await
            .unwrap();

        assert!(orders.is_empty());
    }

    #[tokio::test]
    async fn test_get_order_returns_not_found_when_id_missing() {
        initialize();
        let pool = setup_orders_pool().await;
        let message = Message::Order(MessageKind::new(
            None,
            None,
            None,
            Action::AdminSettle,
            None,
        ));

        let err = get_order(&message, &pool).await.unwrap_err();
        assert!(matches!(
            err,
            MostroError::MostroCantDo(CantDoReason::NotFound)
        ));
    }

    #[tokio::test]
    async fn test_get_order_returns_not_found_when_order_absent() {
        initialize();
        let pool = setup_orders_pool().await;
        let missing_id = Uuid::new_v4();
        let message = Message::Order(MessageKind::new(
            Some(missing_id),
            None,
            None,
            Action::AdminSettle,
            None,
        ));

        let err = get_order(&message, &pool).await.unwrap_err();
        assert!(matches!(
            err,
            MostroError::MostroCantDo(CantDoReason::NotFound)
        ));
    }

    #[tokio::test]
    async fn test_get_order_returns_order_when_found() {
        initialize();
        let pool = setup_orders_pool().await;
        let user_pubkey = "a".repeat(64);
        let order_id = Uuid::new_v4();
        insert_order(&pool, order_id, Some(&user_pubkey), None, &user_pubkey).await;

        let message = Message::Order(MessageKind::new(
            Some(order_id),
            None,
            None,
            Action::AdminSettle,
            None,
        ));

        let order = get_order(&message, &pool).await.unwrap();
        assert_eq!(order.id, order_id);
    }

    #[test]
    fn test_get_dev_fee_basic() {
        // 1000 sats Mostro fee at 30% -> 300 sats
        let fee = calculate_dev_fee(1_000, 0.30);
        assert_eq!(fee, 300);
    }

    #[test]
    fn test_get_dev_fee_rounding() {
        // 333 * 0.30 = 99.9 -> rounds to 100
        let fee = calculate_dev_fee(333, 0.30);
        assert_eq!(fee, 100);
    }

    #[test]
    fn test_get_dev_fee_zero() {
        let fee = calculate_dev_fee(0, 0.30);
        assert_eq!(fee, 0);
    }

    #[test]
    fn test_get_dev_fee_tiny_amounts() {
        // With 30%, 1 * 0.30 = 0.3 -> 0
        let fee = calculate_dev_fee(1, 0.30);
        assert_eq!(fee, 0);
    }

    #[test]
    fn maker_bond_notional_uses_fixed_amount_directly() {
        // Phase 5: a fixed-price order carries its sats `amount`, so the
        // maker-bond notional is exactly that — no price lookup, no API
        // dependency in this path.
        let order = Order {
            amount: 50_000,
            fiat_code: "USD".to_string(),
            fiat_amount: 25,
            ..Default::default()
        };
        assert_eq!(maker_bond_notional_sats(&order).unwrap(), 50_000);
    }

    #[test]
    fn maker_bond_notional_range_sizes_against_max_at_price() {
        // Phase 6: a range order sizes the notional against `max_amount`
        // converted at the cached price: 100 fiat / 60_000 * 1e8 = 166_666.67,
        // rounded to 166_667 sats. Unique fiat_code avoids clobbering the
        // shared price cache.
        BitcoinPriceManager::set_price_for_test("T6RANGE", 60_000.0);
        let order = Order {
            amount: 0,
            min_amount: Some(10),
            max_amount: Some(100),
            fiat_code: "T6RANGE".to_string(),
            fiat_amount: 0,
            ..Default::default()
        };
        assert!(order.is_range_order());
        assert_eq!(maker_bond_notional_sats(&order).unwrap(), 166_667);
    }

    #[test]
    fn maker_bond_notional_rounds_to_the_nearest_sat() {
        // Spec §11.9 (R1): at 10⁸ units per BTC, 29 fiat units are 29 sats
        // in both the market and the range branch; truncation gave 28.
        BitcoinPriceManager::set_price_for_test("T6PEG", 100_000_000.0);
        let market = Order {
            amount: 0,
            fiat_code: "T6PEG".to_string(),
            fiat_amount: 29,
            ..Default::default()
        };
        assert_eq!(maker_bond_notional_sats(&market).unwrap(), 29);
        let range = Order {
            amount: 0,
            min_amount: Some(10),
            max_amount: Some(29),
            fiat_code: "T6PEG".to_string(),
            fiat_amount: 0,
            ..Default::default()
        };
        assert_eq!(maker_bond_notional_sats(&range).unwrap(), 29);
    }

    #[test]
    fn maker_bond_notional_range_rejects_non_positive_max() {
        // `is_range_order()` only checks `Some`-ness, so a `max_amount` of 0
        // still enters the range branch and must be rejected before bond
        // sizing (it would divide-by-zero in the proportional slash). A
        // `None` max can't reach here — `is_range_order()` would be false.
        let order = Order {
            amount: 0,
            min_amount: Some(10),
            max_amount: Some(0),
            fiat_code: "T6ZERO".to_string(),
            fiat_amount: 0,
            ..Default::default()
        };
        assert!(order.is_range_order());
        let err = maker_bond_notional_sats(&order).unwrap_err();
        assert!(
            matches!(err, MostroInternalErr(ServiceError::UnexpectedError(_))),
            "expected UnexpectedError for non-positive max_amount, got {err:?}"
        );
    }

    // ───────────────── shared helpers for the coverage tests below ─────────────────

    /// Install the process-wide globals handlers reach for. Idempotent —
    /// whichever test wins the OnceLock race, values stay consistent.
    fn init_globals() {
        let _ = MOSTRO_CONFIG.set(crate::app::context::test_utils::test_settings());
        let _ = NOSTR_CLIENT.set(Client::default());
    }

    /// In-memory pool with the full production schema.
    async fn migrated_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(":memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    async fn insert_user_row(pool: &SqlitePool, pubkey: &str, last_trade_index: i64) {
        sqlx::query(
            "INSERT INTO users (pubkey, last_trade_index, created_at, total_rating, total_reviews) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(pubkey)
        .bind(last_trade_index)
        .bind(Timestamp::now().as_secs() as i64 - 86_400)
        .bind(4.5_f64)
        .bind(3_i64)
        .execute(pool)
        .await
        .unwrap();
    }

    fn base_order(kind: OrderKind, status: Status) -> Order {
        Order {
            id: Uuid::new_v4(),
            kind: kind.to_string(),
            status: status.to_string(),
            payment_method: "SEPA".to_string(),
            amount: 1_000,
            fee: 10,
            fiat_code: "USD".to_string(),
            fiat_amount: 100,
            created_at: Timestamp::now().as_secs() as i64,
            expires_at: Timestamp::now().as_secs() as i64 + 3_600,
            ..Default::default()
        }
    }

    /// Ensure the process-wide DB pool exists (migrated, in-memory).
    ///
    /// `DB_POOL` is a set-once global shared by every test in the binary, so
    /// whichever test runs first wins the race and installs its pool. That
    /// winner may have set up a different (or partial) schema, so we run our
    /// migrations against the live pool unconditionally — they are idempotent
    /// (tracked in `_sqlx_migrations`) and guarantee the tables these tests
    /// need exist regardless of who won.
    /// Serializes global-pool initialization: two tests racing through this
    /// helper could interleave `set` + migration runs on the winning pool,
    /// leaving one of them querying tables that are not applied yet.
    static GLOBAL_POOL_INIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn ensure_global_db_pool() -> std::sync::Arc<SqlitePool> {
        let _guard = GLOBAL_POOL_INIT.lock().await;
        if DB_POOL.get().is_none() {
            let pool = migrated_pool().await;
            let _ = DB_POOL.set(std::sync::Arc::new(pool));
        }
        let pool = get_db_pool();
        // Surface a migration failure instead of discarding it. Swallowing it
        // would hand back a pool with a partial schema, and the tests built on
        // it would fail much later with a confusing "no such table" instead of
        // the real cause. The migrator is idempotent (tracked in
        // `_sqlx_migrations`) and every `CREATE TABLE` in `migrations/` is
        // `IF NOT EXISTS`, so re-running it against an already-migrated pool
        // is a no-op — a failure here means a genuinely broken global pool.
        sqlx::migrate!("./migrations")
            .run(pool.as_ref())
            .await
            .expect("the process-global test pool must be fully migrated");
        pool
    }

    /// Freshly-signed BOLT11 invoice built locally (no network, no LND).
    fn build_test_invoice(amount_msat: u64, expiry_secs: u64) -> String {
        use bitcoin::hashes::{sha256, Hash};
        use bitcoin::secp256k1::{Secp256k1, SecretKey};
        use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};
        use std::time::Duration;

        let secp = Secp256k1::new();
        let private_key = SecretKey::from_slice(&[0x42; 32]).expect("valid secret key");
        let payment_hash = sha256::Hash::hash(&[0u8; 32]);
        InvoiceBuilder::new(Currency::Bitcoin)
            .description("mostro util coverage invoice".into())
            .payment_hash(payment_hash)
            .payment_secret(PaymentSecret([42u8; 32]))
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .expiry_time(Duration::from_secs(expiry_secs))
            .amount_milli_satoshis(amount_msat)
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &private_key))
            .expect("valid signed invoice")
            .to_string()
    }

    // ───────────────────────── market quote & fees ─────────────────────────

    #[test]
    fn market_quote_converts_fiat_and_applies_premium() {
        BitcoinPriceManager::set_price_for_test("UTILQ1", 50_000.0);
        // 100 / 50_000 * 1e8 = 200_000 sats without premium…
        assert_eq!(get_market_quote(&100, "UTILQ1", 0).unwrap(), 200_000);
        // …and 10% premium knocks 10% off the sats value.
        assert_eq!(get_market_quote(&100, "UTILQ1", 10).unwrap(), 180_000);
    }

    #[test]
    fn market_quote_at_one_to_one_returns_every_amount() {
        // Spec §11.9 (R1): at 10⁸ units per BTC, a BTC-pegged code's `fa`
        // is its sats. Truncating `(fa / 1e8) × 1e8` lost a sat whenever
        // the float landed just under the whole number (`fa = 29` gave 28).
        BitcoinPriceManager::set_price_for_test("UTILQPEG", 100_000_000.0);
        for fa in 1..=200_000 {
            assert_eq!(
                get_market_quote(&fa, "UTILQPEG", 0).unwrap(),
                fa,
                "fa = {fa}"
            );
        }
        // The premium still comes off the sats: 1% of 100_000.
        assert_eq!(get_market_quote(&100_000, "UTILQPEG", 1).unwrap(), 99_000);
    }

    #[test]
    fn market_quote_rejects_non_positive_price() {
        BitcoinPriceManager::set_price_for_test("UTILQ2", 0.0);
        let err = get_market_quote(&100, "UTILQ2", 0).unwrap_err();
        assert!(matches!(
            err,
            MostroError::MostroInternalErr(ServiceError::NoAPIResponse)
        ));
    }

    #[test]
    fn market_amount_and_fee_returns_quote_and_fee() {
        init_globals();
        BitcoinPriceManager::set_price_for_test("UTILQ3", 50_000.0);
        let (sats, fee) = get_market_amount_and_fee(100, "UTILQ3", 0).unwrap();
        assert_eq!(sats, 200_000);
        // Both candidate global configs carry fee = 0.
        assert_eq!(fee, 0);
        assert_eq!(get_fee(1_000), 0);
    }

    #[test]
    fn dev_fee_uses_configured_percentage() {
        init_globals();
        // Both candidate global configs carry dev_fee_percentage = 0.30.
        assert_eq!(get_dev_fee(1_000), 300);
    }

    #[test]
    fn maker_bond_notional_market_path_converts_at_cached_price() {
        BitcoinPriceManager::set_price_for_test("UTILQ4", 40_000.0);
        let order = Order {
            amount: 0,
            fiat_code: "UTILQ4".to_string(),
            fiat_amount: 100,
            ..Default::default()
        };
        // 100 / 40_000 * 1e8 = 250_000 sats.
        assert_eq!(maker_bond_notional_sats(&order).unwrap(), 250_000);
    }

    #[test]
    fn maker_bond_notional_rejects_non_positive_price() {
        BitcoinPriceManager::set_price_for_test("UTILQ5", 0.0);
        // Market-priced single order.
        let order = Order {
            amount: 0,
            fiat_code: "UTILQ5".to_string(),
            fiat_amount: 100,
            ..Default::default()
        };
        assert!(matches!(
            maker_bond_notional_sats(&order).unwrap_err(),
            MostroInternalErr(ServiceError::NoAPIResponse)
        ));
        // Range order against a non-positive price.
        let range = Order {
            amount: 0,
            min_amount: Some(10),
            max_amount: Some(100),
            fiat_code: "UTILQ5".to_string(),
            ..Default::default()
        };
        assert!(matches!(
            maker_bond_notional_sats(&range).unwrap_err(),
            MostroInternalErr(ServiceError::NoAPIResponse)
        ));
    }

    // ───────────────────────── expiration helpers ─────────────────────────

    #[test]
    fn expiration_date_defaults_and_clamps() {
        init_globals();
        let now = Timestamp::now().as_secs() as i64;
        // Both candidate global configs: 24h default, 15d max.
        let default_exp = get_expiration_date(None);
        assert!((default_exp - now - 86_400).abs() <= 2);

        // A user-supplied value inside the window is kept…
        let wanted = now + 100;
        assert_eq!(get_expiration_date(Some(wanted)), wanted);

        // …and one beyond the max is clamped to now + 15 days.
        let clamped = get_expiration_date(Some(now + 90 * 86_400));
        assert!((clamped - now - 15 * 86_400).abs() <= 2);
    }

    #[test]
    fn expiration_timestamp_by_kind_uses_config_and_ignores_unknown_kinds() {
        init_globals();
        let now = Timestamp::now().as_secs() as i64;
        // Known kinds resolve through the expiration configuration.
        let order_exp = get_expiration_timestamp_for_kind(NOSTR_ORDER_EVENT_KIND)
            .expect("order events always expire");
        assert!(order_exp > now);
        assert!(get_expiration_timestamp_for_kind(DM_EVENT_KIND).is_some());
        // Unknown kinds never get an expiration.
        assert!(get_expiration_timestamp_for_kind(12_345).is_none());
    }

    /// Dev fee audit events are a public payment record: they must carry a
    /// one-year NIP-40 expiration, never the 15-day `max_expiration_days`
    /// order window.
    #[test]
    fn dev_fee_audit_events_expire_after_one_year() {
        init_globals();
        let now = Timestamp::now().as_secs() as i64;
        let audit_exp = get_expiration_timestamp_for_kind(DEV_FEE_AUDIT_EVENT_KIND)
            .expect("fee audit events always expire");
        let expected = now + Duration::days(DEV_FEE_AUDIT_EXPIRATION_DAYS.into()).num_seconds();
        assert!(
            (audit_exp - expected).abs() <= 2,
            "fee audit events must expire ~365 days out, got {audit_exp} (expected {expected})"
        );
    }

    /// The `[expiration]`-less fallback used to stamp fee audit events with
    /// `max_expiration_days` (15 days). Orders still follow that window; fee
    /// audits keep their full year.
    #[test]
    fn fallback_expiration_keeps_fee_audits_at_one_year() {
        const MAX_EXPIRATION_DAYS: u32 = 15;
        assert_eq!(
            fallback_expiration_days_for_kind(DEV_FEE_AUDIT_EVENT_KIND, MAX_EXPIRATION_DAYS),
            Some(DEV_FEE_AUDIT_EXPIRATION_DAYS)
        );
        assert_eq!(
            fallback_expiration_days_for_kind(NOSTR_ORDER_EVENT_KIND, MAX_EXPIRATION_DAYS),
            Some(MAX_EXPIRATION_DAYS)
        );
        assert_eq!(
            fallback_expiration_days_for_kind(DM_EVENT_KIND, MAX_EXPIRATION_DAYS),
            Some(30)
        );
        assert_eq!(
            fallback_expiration_days_for_kind(12_345, MAX_EXPIRATION_DAYS),
            None
        );
    }

    // ───────────────────────── order tags & publication ─────────────────────────

    #[tokio::test]
    async fn get_tags_for_new_order_covers_user_and_privacy_paths() {
        init_globals();
        let pool = migrated_pool().await;
        let keys = Keys::generate();
        let identity = Keys::generate().public_key();
        let trade = Keys::generate().public_key();
        let order = base_order(OrderKind::Sell, Status::Pending);

        // Known user → reputation-tagged event.
        insert_user_row(&pool, &identity.to_string(), 1).await;
        let tags = get_tags_for_new_order(&order, &pool, &identity, &trade, &keys)
            .await
            .unwrap();
        assert!(tags.is_some());

        // Unknown user in full-privacy shape (identity == trade) → zeroed reputation.
        let privacy = Keys::generate().public_key();
        let tags = get_tags_for_new_order(&order, &pool, &privacy, &privacy, &keys)
            .await
            .unwrap();
        assert!(tags.is_some());

        // Unknown user with mismatched keys → invalid pubkey.
        let stranger = Keys::generate().public_key();
        let err = get_tags_for_new_order(&order, &pool, &stranger, &trade, &keys)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            MostroInternalErr(ServiceError::InvalidPubkey)
        ));
    }

    #[tokio::test]
    async fn publish_order_persists_row_and_fails_only_at_broadcast() {
        init_globals();
        let pool = migrated_pool().await;
        let keys = Keys::generate();
        let trade = Keys::generate().public_key();
        let new_order = SmallOrder {
            kind: Some(OrderKind::Sell),
            amount: 1_000,
            fiat_code: "USD".to_string(),
            fiat_amount: 100,
            payment_method: "SEPA".to_string(),
            ..Default::default()
        };

        // Full-privacy maker (identity == trade). The offline client cannot
        // broadcast, so the pipeline must fail at the very last step…
        let res = publish_order(
            &pool,
            &keys,
            &new_order,
            trade,
            trade,
            trade,
            Some(1),
            Some(1),
        )
        .await;
        assert!(matches!(
            res,
            Err(MostroInternalErr(ServiceError::NostrError(_)))
        ));

        // …with the order row already persisted as pending.
        let (status, event_id, seller): (String, String, Option<String>) =
            sqlx::query_as("SELECT status, event_id, seller_pubkey FROM orders LIMIT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "pending");
        assert!(!event_id.is_empty());
        assert_eq!(seller.as_deref(), Some(trade.to_string().as_str()));
    }

    #[tokio::test]
    async fn publish_order_buy_kind_market_priced_sets_buyer_fields() {
        init_globals();
        let pool = migrated_pool().await;
        let keys = Keys::generate();
        let identity = Keys::generate().public_key();
        let trade = Keys::generate().public_key();
        insert_user_row(&pool, &identity.to_string(), 1).await;
        let new_order = SmallOrder {
            kind: Some(OrderKind::Buy),
            amount: 0, // market priced → price_from_api = true
            fiat_code: "USD".to_string(),
            fiat_amount: 100,
            payment_method: "SEPA".to_string(),
            ..Default::default()
        };

        let res = publish_order(
            &pool,
            &keys,
            &new_order,
            trade,
            identity,
            trade,
            Some(1),
            Some(2),
        )
        .await;
        assert!(matches!(
            res,
            Err(MostroInternalErr(ServiceError::NostrError(_)))
        ));

        let (kind, buyer, price_from_api): (String, Option<String>, bool) =
            sqlx::query_as("SELECT kind, buyer_pubkey, price_from_api FROM orders LIMIT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(kind, "buy");
        assert_eq!(buyer.as_deref(), Some(trade.to_string().as_str()));
        assert!(price_from_api);
    }

    #[tokio::test]
    async fn publish_order_without_kind_is_rejected() {
        init_globals();
        let pool = migrated_pool().await;
        let keys = Keys::generate();
        let trade = Keys::generate().public_key();
        let new_order = SmallOrder {
            kind: None,
            amount: 1_000,
            fiat_code: "USD".to_string(),
            fiat_amount: 100,
            ..Default::default()
        };

        let res = publish_order(&pool, &keys, &new_order, trade, trade, trade, None, None).await;
        assert!(matches!(
            res,
            Err(MostroCantDo(CantDoReason::InvalidOrderKind))
        ));
    }

    #[tokio::test]
    async fn resume_publish_after_maker_bond_claims_and_publishes() {
        init_globals();
        let pool = migrated_pool().await;
        let keys = Keys::generate();
        let trade = Keys::generate().public_key();

        // Sell order parked at WaitingMakerBond, full-privacy maker.
        let mut order = base_order(OrderKind::Sell, Status::WaitingMakerBond);
        order.seller_pubkey = Some(trade.to_string());
        order.master_seller_pubkey = Some(trade.to_string());
        order.trade_index_seller = Some(1);
        let order = order.create(&pool).await.unwrap();

        let res = resume_publish_after_maker_bond(&pool, &keys, order, Some(1), None).await;
        // Offline broadcast failure — but the CAS must have flipped the row.
        assert!(matches!(
            res,
            Err(MostroInternalErr(ServiceError::NostrError(_)))
        ));
        let (status,): (String,) = sqlx::query_as("SELECT status FROM orders LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "pending");
    }

    #[tokio::test]
    async fn resume_publish_after_maker_bond_buy_kind() {
        init_globals();
        let pool = migrated_pool().await;
        let keys = Keys::generate();
        let trade = Keys::generate().public_key();

        let mut order = base_order(OrderKind::Buy, Status::WaitingMakerBond);
        order.buyer_pubkey = Some(trade.to_string());
        order.master_buyer_pubkey = Some(trade.to_string());
        order.trade_index_buyer = Some(1);
        let order = order.create(&pool).await.unwrap();

        let res = resume_publish_after_maker_bond(&pool, &keys, order, None, None).await;
        assert!(matches!(
            res,
            Err(MostroInternalErr(ServiceError::NostrError(_)))
        ));
    }

    #[tokio::test]
    async fn resume_publish_after_maker_bond_skips_when_status_moved_on() {
        init_globals();
        let pool = migrated_pool().await;
        let keys = Keys::generate();

        // Already pending → CAS affects 0 rows → clean skip.
        let order = base_order(OrderKind::Sell, Status::Pending)
            .create(&pool)
            .await
            .unwrap();
        let res = resume_publish_after_maker_bond(&pool, &keys, order, None, None).await;
        assert!(res.is_ok(), "stale deferred publish must skip: {res:?}");
    }

    /// Sell order parked at `WaitingMakerBond` with the `expires_at` its
    /// maker asked for (full-privacy maker).
    async fn parked_maker_order(pool: &SqlitePool, expires_at: i64) -> Order {
        let trade = Keys::generate().public_key();
        let mut order = base_order(OrderKind::Sell, Status::WaitingMakerBond);
        order.seller_pubkey = Some(trade.to_string());
        order.master_seller_pubkey = Some(trade.to_string());
        order.trade_index_seller = Some(1);
        order.expires_at = expires_at;
        order.create(pool).await.unwrap()
    }

    async fn stored_expires_at(pool: &SqlitePool, order_id: Uuid) -> i64 {
        let (expires_at,): (i64,) = sqlx::query_as("SELECT expires_at FROM orders WHERE id = ?")
            .bind(order_id)
            .fetch_one(pool)
            .await
            .unwrap();
        expires_at
    }

    #[tokio::test]
    async fn resume_publish_after_maker_bond_clamps_a_long_expiration_to_the_book_window() {
        init_globals();
        let pool = migrated_pool().await;
        let keys = Keys::generate();
        let now = Timestamp::now().as_secs() as i64;
        // 15 days requested; the bond leaves 144 blocks (~24 h) in the book.
        let order = parked_maker_order(&pool, now + 15 * 86_400).await;

        let res =
            resume_publish_after_maker_bond(&pool, &keys, order.clone(), None, Some(144)).await;
        // Offline broadcast failure, after the row was written.
        assert!(matches!(
            res,
            Err(MostroInternalErr(ServiceError::NostrError(_)))
        ));

        // The persisted row is what the expiry job and the published event
        // both read, so the clamp must be on it.
        let expires_at = stored_expires_at(&pool, order.id).await;
        let window_end = now + 144 * SECS_PER_BLOCK;
        assert!(
            (window_end..=window_end + 60).contains(&expires_at),
            "expires_at {expires_at} must be clamped to ~{window_end}"
        );
    }

    #[tokio::test]
    async fn resume_publish_after_maker_bond_keeps_an_expiration_inside_the_book_window() {
        init_globals();
        let pool = migrated_pool().await;
        let keys = Keys::generate();
        let requested = Timestamp::now().as_secs() as i64 + 3_600;
        let order = parked_maker_order(&pool, requested).await;

        let res =
            resume_publish_after_maker_bond(&pool, &keys, order.clone(), None, Some(144)).await;
        assert!(matches!(
            res,
            Err(MostroInternalErr(ServiceError::NostrError(_)))
        ));

        assert_eq!(stored_expires_at(&pool, order.id).await, requested);
    }

    // ───────────────────── order event updates & ratings ─────────────────────

    #[tokio::test]
    async fn update_order_event_covers_reputation_paths() {
        init_globals();
        let gpool = ensure_global_db_pool().await;
        let keys = Keys::generate();
        let trade = Keys::generate().public_key();

        // Full privacy (master == trade, no user row) → zeroed reputation.
        let mut order = base_order(OrderKind::Sell, Status::Pending);
        order.seller_pubkey = Some(trade.to_string());
        order.master_seller_pubkey = Some(trade.to_string());
        let updated = update_order_event(&keys, Status::Pending, &order)
            .await
            .unwrap();
        assert_eq!(updated.status, Status::Pending.to_string());
        assert!(!updated.event_id.is_empty(), "a NIP-33 event must be built");

        // Known user → reputation from the users table.
        let master = Keys::generate().public_key();
        insert_user_row(&gpool, &master.to_string(), 1).await;
        let mut order2 = base_order(OrderKind::Sell, Status::Pending);
        order2.seller_pubkey = Some(trade.to_string());
        order2.master_seller_pubkey = Some(master.to_string());
        let updated2 = update_order_event(&keys, Status::Pending, &order2)
            .await
            .unwrap();
        assert!(!updated2.event_id.is_empty());

        // Buy order resolves the buyer-side keys.
        let mut order3 = base_order(OrderKind::Buy, Status::Pending);
        order3.buyer_pubkey = Some(trade.to_string());
        order3.master_buyer_pubkey = Some(trade.to_string());
        assert!(update_order_event(&keys, Status::Pending, &order3)
            .await
            .is_ok());

        // Unknown master ≠ trade → invalid pubkey.
        let stranger = Keys::generate().public_key();
        let mut order4 = base_order(OrderKind::Sell, Status::Pending);
        order4.seller_pubkey = Some(trade.to_string());
        order4.master_seller_pubkey = Some(stranger.to_string());
        let err = update_order_event(&keys, Status::Pending, &order4)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            MostroInternalErr(ServiceError::InvalidPubkey)
        ));

        // Non-pending status → no reputation lookup, no event emitted.
        let order5 = base_order(OrderKind::Sell, Status::Active);
        let updated5 = update_order_event(&keys, Status::Active, &order5)
            .await
            .unwrap();
        assert!(updated5.event_id.is_empty());
    }

    // ───────────────────────── cashu escrow request (TA-2) ─────────────────────────

    /// `show_cashu_escrow_request` advances the order to `WaitingPayment`,
    /// records both trade pubkeys, and enqueues the escrow request to the
    /// seller (carrying the trade pubkeys + bare amount) plus a "wait" notice
    /// to the buyer — no buyer invoice, no Lightning.
    #[tokio::test]
    async fn show_cashu_escrow_request_advances_status_and_notifies_both_parties() {
        init_globals();
        let pool = migrated_pool().await;
        let keys = Keys::generate();
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();
        let mut order = base_order(OrderKind::Sell, Status::Pending);
        order.trade_index_seller = Some(2);
        order.trade_index_buyer = Some(3);
        let order = order.create(&pool).await.unwrap();

        show_cashu_escrow_request(&pool, &keys, &buyer, &seller, order.clone(), Some(7))
            .await
            .expect("escrow request must succeed offline");

        // Status advanced + both trade pubkeys recorded.
        let db = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(db.status, Status::WaitingPayment.to_string());
        assert_eq!(db.buyer_pubkey, Some(buyer.to_string()));
        assert_eq!(db.seller_pubkey, Some(seller.to_string()));

        // Collect our order's queued messages (the queue is shared across tests).
        let msgs: Vec<(Message, PublicKey)> = MESSAGE_QUEUES
            .queue_order_msg
            .read()
            .await
            .iter()
            .filter(|(m, _)| m.get_inner_message_kind().id == Some(order.id))
            .cloned()
            .collect();

        // The seller gets the escrow request carrying the 2-of-3 build inputs.
        let (seller_msg, _) = msgs
            .iter()
            .find(|(_, pk)| *pk == seller)
            .expect("seller escrow request");
        assert_eq!(
            seller_msg.get_inner_message_kind().action,
            Action::WaitingSellerToPay
        );
        match seller_msg.get_inner_message_kind().get_payload() {
            Some(Payload::Order(so)) => {
                assert_eq!(so.buyer_trade_pubkey, Some(buyer.to_string()));
                assert_eq!(so.seller_trade_pubkey, Some(seller.to_string()));
                assert_eq!(so.amount, order.amount);
                assert!(so.buyer_invoice.is_none());
            }
            other => panic!("expected Order payload for the seller, got {other:?}"),
        }

        // The buyer gets a bare "waiting for the seller" notice.
        let (buyer_msg, _) = msgs
            .iter()
            .find(|(_, pk)| *pk == buyer)
            .expect("buyer notice");
        assert_eq!(
            buyer_msg.get_inner_message_kind().action,
            Action::WaitingSellerToPay
        );
        assert!(buyer_msg.get_inner_message_kind().get_payload().is_none());
    }

    /// A Cashu take leaves a sell order in `WaitingPayment`, and nothing after
    /// it (`active`, `fiat-sent`) is published, so the take itself must
    /// publish the order as `in-progress`. Without that the order goes from
    /// `pending` straight to `success` on the wire (issue #1129). A published
    /// revision is the only way the persisted `event_id` changes.
    #[tokio::test]
    async fn show_cashu_escrow_request_publishes_the_take_as_in_progress() {
        init_globals();
        let pool = migrated_pool().await;
        let keys = Keys::generate();
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();
        let mut order = base_order(OrderKind::Sell, Status::Pending);
        order.event_id = "pending-revision".to_string();
        let order = order.create(&pool).await.unwrap();

        show_cashu_escrow_request(&pool, &keys, &buyer, &seller, order.clone(), Some(11))
            .await
            .expect("escrow request must succeed offline");

        let db = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(db.status, Status::WaitingPayment.to_string());
        assert_ne!(
            db.event_id, "pending-revision",
            "the take must publish a new kind-38383 revision"
        );
    }

    /// Two concurrent takes on the same pending order: the second one holds a
    /// stale `Pending` copy, and without the status claim its full-row write
    /// would drag the order back and null the columns it does not carry. It
    /// must be refused instead, leaving the first taker's state intact.
    #[tokio::test]
    async fn show_cashu_escrow_request_refuses_a_second_concurrent_take() {
        init_globals();
        let pool = migrated_pool().await;
        let keys = Keys::generate();
        let first_buyer = Keys::generate().public_key();
        let second_buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();
        let order = base_order(OrderKind::Sell, Status::Pending)
            .create(&pool)
            .await
            .unwrap();

        // The stale copy the loser carries: still Pending, read before the
        // winner ran.
        let stale = order.clone();

        show_cashu_escrow_request(&pool, &keys, &first_buyer, &seller, order.clone(), Some(1))
            .await
            .expect("the first take must win");

        let result =
            show_cashu_escrow_request(&pool, &keys, &second_buyer, &seller, stale, Some(2)).await;
        assert!(
            matches!(result, Err(MostroCantDo(CantDoReason::NotAllowedByStatus))),
            "the second take must be refused, got {result:?}"
        );

        // The winner's taker is still on the order.
        let db = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(db.status, Status::WaitingPayment.to_string());
        assert_eq!(db.buyer_pubkey, Some(first_buyer.to_string()));
    }

    /// An order whose escrow is already funded must never be dragged back by a
    /// late take, whatever its status.
    #[tokio::test]
    async fn show_cashu_escrow_request_refuses_a_take_on_a_funded_order() {
        init_globals();
        let pool = migrated_pool().await;
        let keys = Keys::generate();
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();
        let order = base_order(OrderKind::Sell, Status::Pending)
            .create(&pool)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE orders SET cashu_escrow_token = ?1, cashu_escrow_locked_at = ?2 WHERE id = ?3",
        )
        .bind("cashuAtoken")
        .bind(1700000100_i64)
        .bind(order.id)
        .execute(&pool)
        .await
        .unwrap();

        let result =
            show_cashu_escrow_request(&pool, &keys, &buyer, &seller, order.clone(), Some(3)).await;
        assert!(
            matches!(result, Err(MostroCantDo(CantDoReason::NotAllowedByStatus))),
            "a funded order must not be re-taken, got {result:?}"
        );

        let db = Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(db.cashu_escrow_token.as_deref(), Some("cashuAtoken"));
        assert_eq!(db.cashu_escrow_locked_at, Some(1700000100));
    }

    // ───────────────────────── nostr client plumbing ─────────────────────────

    #[tokio::test]
    async fn connect_nostr_builds_client_with_configured_relays() {
        init_globals();
        let client = connect_nostr().await.expect("client must build offline");
        assert!(
            !client.relays().await.is_empty(),
            "configured relays must be registered"
        );
    }

    #[test]
    fn nostr_client_policies_scope_verify_to_price_only() {
        // Daemon inbox must not enable verify_subscriptions (main.rs limit(0)).
        assert!(
            !daemon_nostr_client_policy().verify_subscriptions,
            "daemon client must leave verify_subscriptions off"
        );
        assert!(
            price_nostr_client_policy().verify_subscriptions,
            "price client must enable verify_subscriptions"
        );
        // Helpers remain constructible (SDK copies the flag into RelayOptions).
        let _daemon = mostro_nostr_client_options().build();
        let _price = price_nostr_client_options().build();
    }

    #[tokio::test]
    async fn price_client_rejects_mismatched_events_before_pool() {
        use futures::StreamExt;
        use nostr_sdk::local_relay::{LocalRelayTestOptions, MockRelay};
        use std::time::Duration;

        // Noncompliant relay floods random events that do not match the REQ.
        let mock = MockRelay::run_with_opts(LocalRelayTestOptions {
            unresponsive_connection: None,
            send_random_events: true,
        })
        .await
        .expect("mock relay");
        let url = mock.url().await;

        let price_client = price_nostr_client_options().build();
        price_client
            .add_relay(url.clone())
            .await
            .expect("add_relay");
        price_client.connect().await;

        let filter = Filter::new().kind(nostr::event::Kind::Metadata).limit(3);
        let mut stream = price_client
            .stream_events(filter)
            .timeout(Duration::from_secs(3))
            .await
            .expect("stream");
        let mut received = 0usize;
        while stream.next().await.is_some() {
            received += 1;
        }
        assert_eq!(
            received, 0,
            "price verify_subscriptions must drop mismatched frames before delivery"
        );
    }

    #[tokio::test]
    async fn daemon_client_limit_zero_still_delivers_live_after_eose() {
        use futures::StreamExt;
        use nostr_sdk::local_relay::MockRelay;
        use std::time::Duration;

        // Clean mock (no random flood): mirrors main.rs `.limit(0)` inbox —
        // history is skipped, but live matching events after EOSE must arrive.
        // Daemon options intentionally omit verify_subscriptions so pre-EOSE
        // frames are not counted against limit 0 (hermeme, PR #841).
        let mock = MockRelay::run().await.expect("mock relay");
        let url = mock.url().await;

        let daemon = mostro_nostr_client_options().build();
        daemon.add_relay(url.clone()).await.expect("add_relay");
        daemon.connect().await;

        let publisher = ClientBuilder::default().build();
        publisher.add_relay(url).await.expect("add_relay");
        publisher.connect().await;

        // Take the notification channel before subscribe so we cannot miss
        // the live event.
        let mut notifications = daemon.notifications();

        let filter = Filter::new().kind(nostr::event::Kind::TextNote).limit(0);
        daemon.subscribe(filter).await.expect("subscribe");

        // Empty relay ⇒ EOSE quickly; then publish a matching live event.
        tokio::time::sleep(Duration::from_millis(500)).await;

        let keys = Keys::generate();
        let live = EventBuilder::new(nostr::event::Kind::TextNote, "live-after-eose")
            .finalize(&keys)
            .expect("sign");
        let live_id = live.id;
        publisher
            .send_event(&live)
            .await
            .expect("publish live event");

        let got = tokio::time::timeout(Duration::from_secs(8), async {
            while let Some(notification) = notifications.next().await {
                if let ClientNotification::Event { event, .. } = notification {
                    if event.id == live_id {
                        return true;
                    }
                }
            }
            false
        })
        .await
        .expect("timed out waiting for live event after EOSE");
        assert!(
            got,
            "daemon limit(0) subscription must deliver live post-EOSE events"
        );
    }

    #[tokio::test]
    async fn price_client_enforces_filter_limit_before_pool() {
        use futures::StreamExt;
        use nostr_sdk::local_relay::MockRelay;
        use std::time::Duration;

        let mock = MockRelay::run().await.expect("mock relay");
        let url = mock.url().await;

        // Seed more matching events than the REQ limit.
        let seeder = ClientBuilder::default().build();
        seeder.add_relay(url.clone()).await.expect("add_relay");
        seeder.connect().await;
        let keys = Keys::generate();
        for i in 0..10 {
            let event = EventBuilder::new(nostr::event::Kind::TextNote, format!("seed-{i}"))
                .finalize(&keys)
                .expect("sign");
            seeder.send_event(&event).await.expect("seed");
        }

        let price_client = price_nostr_client_options().build();
        price_client.add_relay(url).await.expect("add_relay");
        price_client.connect().await;

        let filter = Filter::new().kind(nostr::event::Kind::TextNote).limit(3);
        let mut stream = price_client
            .stream_events(filter)
            .timeout(Duration::from_secs(5))
            .await
            .expect("stream");
        let mut received = 0usize;
        while stream.next().await.is_some() {
            received += 1;
        }
        assert!(
            received <= 3,
            "price verify_subscriptions must enforce REQ limit before pool forwarding; got {received}"
        );
        assert!(
            received > 0,
            "matching events under the limit must still be delivered"
        );
    }

    #[tokio::test]
    async fn get_nostr_relays_returns_map_when_client_installed() {
        init_globals();
        assert!(get_nostr_relays().await.is_some());
    }

    #[tokio::test]
    async fn get_keys_follows_global_config() {
        init_globals();
        match get_keys() {
            Ok(keys) => assert_eq!(keys.public_key().to_hex().len(), 64),
            // The settings template carries a placeholder nsec — whichever
            // config won the global OnceLock race, behaviour must be typed.
            Err(MostroInternalErr(ServiceError::NostrError(_))) => {}
            Err(e) => panic!("unexpected error kind: {e:?}"),
        }
    }

    #[tokio::test]
    async fn publish_dev_fee_audit_event_fails_offline() {
        init_globals();
        let order = base_order(OrderKind::Sell, Status::Success);
        // Either the placeholder nsec fails key parsing (template config) or
        // the offline client fails the broadcast — both are typed errors.
        assert!(publish_dev_fee_audit_event(&order, "deadbeef")
            .await
            .is_err());
    }

    /// A sell order taken with the buyer's invoice in the take message goes
    /// straight to `waiting-payment`; its take must publish `in-progress`
    /// (issue #1129). `add_invoice` follows a `waiting-buyer-invoice`
    /// revision that already published it, so it stays an ordinary
    /// transition.
    #[test]
    fn only_the_take_publishes_the_hold_invoice_revision_as_the_take() {
        assert_eq!(
            HoldInvoiceOrigin::Take.publication(),
            OrderPublication::Take
        );
        assert_eq!(
            HoldInvoiceOrigin::BuyerInvoice.publication(),
            OrderPublication::Transition
        );
    }

    /// Regression: `show_hold_invoice` used to hardcode
    /// `allow_waiting_buyer_invoice = true` for every caller, so a take that
    /// raced in behind an already-committed no-invoice take (row at
    /// `waiting-buyer-invoice`, first taker recorded) still won the CAS and
    /// clobbered that taker. Only the `add_invoice` caller may treat
    /// `waiting-buyer-invoice` as a legitimate source.
    #[test]
    fn only_the_buyer_invoice_caller_may_swap_out_waiting_buyer_invoice() {
        assert!(
            !HoldInvoiceOrigin::Take.completes_waiting_buyer_invoice(),
            "take paths must lose against an already-committed take"
        );
        assert!(
            HoldInvoiceOrigin::BuyerInvoice.completes_waiting_buyer_invoice(),
            "add_invoice legitimately arrives from waiting-buyer-invoice"
        );
    }

    /// The take-path scope must actually be refused by the CAS it feeds, so
    /// the mapping above is wired to real database behaviour rather than
    /// just asserting an enum against itself.
    #[tokio::test]
    async fn take_origin_cas_scope_cannot_clobber_a_committed_take() {
        use mostro_core::db::Crud;

        let pool = SqlitePoolOptions::new().connect(":memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();

        // First taker already committed: row waits for their invoice.
        let mut committed = base_order(OrderKind::Sell, Status::WaitingBuyerInvoice);
        committed.id = Uuid::new_v4();
        committed.buyer_pubkey = Some("aa".repeat(32));
        let stored = committed.create(&pool).await.unwrap();

        // Second taker, racing in from a stale `pending` read, reaches
        // show_hold_invoice and tries to store its own escrow.
        let mut racer = stored.clone();
        racer.status = Status::WaitingPayment.to_string();
        racer.buyer_pubkey = Some("bb".repeat(32));

        let won = db::cas_complete_pretrade_take(
            &pool,
            &racer,
            HoldInvoiceOrigin::Take.completes_waiting_buyer_invoice(),
        )
        .await
        .unwrap();

        assert!(!won, "the racing take must lose");
        let after = Order::by_id(&pool, stored.id).await.unwrap().unwrap();
        assert_eq!(after.status, Status::WaitingBuyerInvoice.to_string());
        assert_eq!(
            after.buyer_pubkey,
            Some("aa".repeat(32)),
            "the first taker must survive"
        );
    }

    /// A take that loses the pre-trade CAS has already published its own
    /// `in-progress` revision (issue #1129). When the winning take left a
    /// sell order in `waiting-payment`, the repair must republish the winner
    /// as the take: an ordinary transition publishes nothing for that
    /// status, which would leave the loser's tags and event id on relays.
    #[tokio::test]
    async fn cas_miss_repair_republishes_a_winning_sell_take_as_the_take() {
        use mostro_core::db::Crud;

        init_globals();
        let _guard = ORDERBOOK_QUEUE_TEST_LOCK.lock().await;
        let pool = migrated_pool().await;
        let mut winner = base_order(OrderKind::Sell, Status::WaitingPayment);
        winner.buyer_pubkey = Some("aa".repeat(32));
        winner.seller_pubkey = Some("bb".repeat(32));
        let winner = winner.create(&pool).await.unwrap();

        // The test client has no relays, so the republish is queued for the
        // reconciler with the intent it was built for.
        republish_winning_state_after_cas_miss_for(
            &pool,
            &Keys::generate(),
            winner.id,
            OrderPublication::Take,
        )
        .await;

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while orderbook_publish_intent(winner.id).is_none()
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let intent = orderbook_publish_intent(winner.id);
        clear_orderbook_publish_failure_up_to(winner.id, u64::MAX);
        assert_eq!(
            intent,
            Some(OrderPublication::Take),
            "the winning sell take must be republished as in-progress"
        );
    }

    // ───────────────────────── LND-dependent early failures ─────────────────────────

    #[tokio::test]
    async fn show_hold_invoice_fails_fast_without_lnd() {
        init_globals();
        let keys = Keys::generate();
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();
        let order = base_order(OrderKind::Sell, Status::WaitingPayment);

        let res = show_hold_invoice(
            &keys,
            None,
            &buyer,
            &seller,
            order,
            None,
            HoldInvoiceOrigin::Take,
        )
        .await;
        assert!(res.is_err(), "no LND reachable in unit tests");
    }

    #[tokio::test]
    async fn invoice_subscribe_fails_fast_without_lnd() {
        init_globals();
        assert!(invoice_subscribe(vec![0u8; 32], None).await.is_err());
    }

    // ───────────────────────── messaging helpers ─────────────────────────

    #[tokio::test]
    async fn set_waiting_invoice_status_notifies_both_parties() {
        let seller = Keys::generate().public_key();
        let buyer = Keys::generate().public_key();
        let mut order = base_order(OrderKind::Sell, Status::Active);
        order.seller_pubkey = Some(seller.to_string());

        let amount = set_waiting_invoice_status(&mut order, buyer, Some(1))
            .await
            .unwrap();
        assert_eq!(amount, 1_000);
    }

    #[tokio::test]
    async fn rate_counterpart_enqueues_rate_requests() {
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();
        let order = base_order(OrderKind::Sell, Status::Success);
        assert!(rate_counterpart(&buyer, &seller, &order, None)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn enqueue_helpers_push_into_global_queues() {
        // The queues are process-wide and concurrently drained by the
        // scheduler flush-job tests, so asserting on queue contents here
        // would race. The contract under test is "enqueue completes and
        // never panics"; delivery is covered by the scheduler tests.
        let key = Keys::generate().public_key();
        enqueue_cant_do_msg(Some(1), None, CantDoReason::NotFound, key).await;
        enqueue_restore_session_msg(None, key).await;
        enqueue_order_msg(Some(1), None, Action::Rate, None, key, None).await;
    }

    // ───────────────────────── escrow settlement ─────────────────────────

    struct FakeEscrow {
        settle_ok: bool,
    }

    #[async_trait::async_trait]
    impl crate::escrow::EscrowBackend for FakeEscrow {
        async fn create_hold_invoice(
            &mut self,
            _description: &str,
            _amount: i64,
        ) -> Result<(String, Vec<u8>, Vec<u8>), MostroError> {
            Ok((String::new(), vec![], vec![]))
        }

        async fn settle_hold_invoice(&mut self, _preimage: &str) -> Result<(), MostroError> {
            if self.settle_ok {
                Ok(())
            } else {
                Err(MostroInternalErr(ServiceError::HoldInvoiceError(
                    "forced failure".to_string(),
                )))
            }
        }

        async fn cancel_hold_invoice(&mut self, _hash: &str) -> Result<(), MostroError> {
            Ok(())
        }
    }

    fn unwrapped_from(trade: &Keys) -> UnwrappedMessage {
        UnwrappedMessage::new(
            Message::new_order(None, None, None, Action::Release, None),
            trade.public_key(),
            trade.public_key(),
            Timestamp::now(),
        )
    }

    #[test]
    fn escrow_deadline_math_matches_the_cltv_horizon() {
        // 10-minute blocks: (144 - 24) * 600.
        assert_eq!(escrow_guard_window_secs(144, 24), 72_000);
        // The margin is not clamped: the window matches the chain-height
        // check. Startup validation rejects these values; unvalidated
        // settings saturate at 0 instead of underflowing.
        assert_eq!(escrow_guard_window_secs(144, 143), 600);
        assert_eq!(escrow_guard_window_secs(144, 144), 0);
        assert_eq!(escrow_guard_window_secs(144, 1_000), 0);
        assert_eq!(escrow_action_deadline_unix(0, 144, 24), None);
        assert_eq!(
            escrow_action_deadline_unix(1_000, 144, 24),
            Some(1_000 + 72_000)
        );
    }

    #[tokio::test]
    async fn settle_seller_hold_invoice_success_and_error_paths() {
        let seller = Keys::generate();
        let mut order = base_order(OrderKind::Sell, Status::Active);
        order.seller_pubkey = Some(seller.public_key().to_string());
        order.preimage = Some("00".repeat(32));

        // Seller with matching key and a preimage settles fine.
        let mut escrow = FakeEscrow { settle_ok: true };
        let event = unwrapped_from(&seller);
        assert!(
            settle_seller_hold_invoice(&event, &mut escrow, Action::Release, false, &order)
                .await
                .is_ok()
        );

        // A non-seller sender is rejected unless admin.
        let interloper = Keys::generate();
        let event = unwrapped_from(&interloper);
        let err = settle_seller_hold_invoice(&event, &mut escrow, Action::Release, false, &order)
            .await
            .unwrap_err();
        assert!(matches!(err, MostroCantDo(CantDoReason::InvalidPubkey)));

        // Admin without a stored preimage → invalid invoice.
        let mut no_preimage = order.clone();
        no_preimage.preimage = None;
        let event = unwrapped_from(&interloper);
        let err = settle_seller_hold_invoice(
            &event,
            &mut escrow,
            Action::AdminSettle,
            true,
            &no_preimage,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, MostroCantDo(CantDoReason::InvalidInvoice)));

        // Escrow backend failures propagate.
        let mut failing = FakeEscrow { settle_ok: false };
        let event = unwrapped_from(&seller);
        assert!(
            settle_seller_hold_invoice(&event, &mut failing, Action::Release, false, &order)
                .await
                .is_err()
        );
    }

    // ───────────────────────── dispute & invoice lookups ─────────────────────────

    #[tokio::test]
    async fn get_dispute_resolves_or_rejects() {
        let pool = migrated_pool().await;

        // No id in the message.
        let msg = Message::Dispute(MessageKind::new(None, None, None, Action::Dispute, None));
        assert!(get_dispute(&msg, &pool).await.is_err());

        // Unknown id.
        let msg = Message::Dispute(MessageKind::new(
            Some(Uuid::new_v4()),
            None,
            None,
            Action::Dispute,
            None,
        ));
        assert!(get_dispute(&msg, &pool).await.is_err());

        // Known dispute row resolves.
        let dispute_id = Uuid::new_v4();
        let order_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO disputes (id, order_id, status, order_previous_status, created_at) \
             VALUES (?, ?, 'initiated', 'active', ?)",
        )
        .bind(dispute_id)
        .bind(order_id)
        .bind(Timestamp::now().as_secs() as i64)
        .execute(&pool)
        .await
        .unwrap();
        let msg = Message::Dispute(MessageKind::new(
            Some(dispute_id),
            None,
            None,
            Action::Dispute,
            None,
        ));
        let dispute = get_dispute(&msg, &pool).await.unwrap();
        assert_eq!(dispute.order_id, order_id);
    }

    #[tokio::test]
    async fn validate_invoice_paths() {
        init_globals();
        let mut order = base_order(OrderKind::Sell, Status::Active);
        order.amount = 1_100;
        order.fee = 100;

        // No payment request in the message → nothing to validate.
        let msg = Message::new_order(None, None, None, Action::AddInvoice, None);
        assert_eq!(validate_invoice(&msg, &order).await.unwrap(), None);

        // Garbage payment request → invalid invoice.
        let msg = Message::new_order(
            None,
            None,
            None,
            Action::AddInvoice,
            Some(Payload::PaymentRequest(
                None,
                "notaninvoice".to_string(),
                None,
            )),
        );
        let err = validate_invoice(&msg, &order).await.unwrap_err();
        assert!(matches!(err, MostroCantDo(CantDoReason::InvalidInvoice)));

        // Freshly-built invoice for amount - fee = 1000 sats validates.
        let pr = build_test_invoice(1_000_000, 86_400);
        let msg = Message::new_order(
            None,
            None,
            None,
            Action::AddInvoice,
            Some(Payload::PaymentRequest(None, pr.clone(), None)),
        );
        assert_eq!(validate_invoice(&msg, &order).await.unwrap(), Some(pr));
    }

    // ───────────────────────── taker reputation notification ─────────────────────────

    #[tokio::test]
    async fn notify_taker_reputation_covers_all_branches() {
        init_globals();
        let pool = migrated_pool().await;
        let buyer = Keys::generate().public_key();
        let seller = Keys::generate().public_key();
        let master = Keys::generate().public_key();

        // Sell order without master buyer key → invalid pubkey.
        let order = base_order(OrderKind::Sell, Status::WaitingBuyerInvoice);
        let err = notify_taker_reputation(&pool, &order).await.unwrap_err();
        assert!(matches!(err, MostroCantDo(CantDoReason::InvalidPubkey)));

        // Sell + WaitingBuyerInvoice → PayInvoice to seller (unknown taker →
        // zeroed reputation).
        let mut order = base_order(OrderKind::Sell, Status::WaitingBuyerInvoice);
        order.master_buyer_pubkey = Some(master.to_string());
        order.seller_pubkey = Some(seller.to_string());
        assert!(notify_taker_reputation(&pool, &order).await.is_ok());

        // Known taker → reputation loaded from the users table.
        insert_user_row(&pool, &master.to_string(), 1).await;
        assert!(notify_taker_reputation(&pool, &order).await.is_ok());

        // Buy + WaitingBuyerInvoice → maker is adding the invoice → no-op Ok.
        let mut order = base_order(OrderKind::Buy, Status::WaitingBuyerInvoice);
        order.master_seller_pubkey = Some(master.to_string());
        assert!(notify_taker_reputation(&pool, &order).await.is_ok());

        // Buy + WaitingPayment → AddInvoice to buyer.
        let mut order = base_order(OrderKind::Buy, Status::WaitingPayment);
        order.master_seller_pubkey = Some(master.to_string());
        order.buyer_pubkey = Some(buyer.to_string());
        assert!(notify_taker_reputation(&pool, &order).await.is_ok());

        // Sell + WaitingPayment → not allowed.
        let mut order = base_order(OrderKind::Sell, Status::WaitingPayment);
        order.master_buyer_pubkey = Some(master.to_string());
        let err = notify_taker_reputation(&pool, &order).await.unwrap_err();
        assert!(matches!(
            err,
            MostroCantDo(CantDoReason::NotAllowedByStatus)
        ));

        // Any other status → not allowed.
        let mut order = base_order(OrderKind::Sell, Status::Active);
        order.master_buyer_pubkey = Some(master.to_string());
        let err = notify_taker_reputation(&pool, &order).await.unwrap_err();
        assert!(matches!(
            err,
            MostroCantDo(CantDoReason::NotAllowedByStatus)
        ));
    }

    // ───────────────────────── fiat amount extraction ─────────────────────────

    #[test]
    fn fiat_amount_requested_covers_range_and_fixed_orders() {
        // Fixed order → always its own fiat amount.
        let order = base_order(OrderKind::Sell, Status::Pending);
        let msg = Message::new_order(None, None, None, Action::TakeSell, None);
        assert_eq!(get_fiat_amount_requested(&order, &msg), Some(100));

        // Range order with an out-of-bounds request → None.
        let mut range = base_order(OrderKind::Sell, Status::Pending);
        range.min_amount = Some(50);
        range.max_amount = Some(200);
        let msg = Message::new_order(
            None,
            None,
            None,
            Action::TakeSell,
            Some(Payload::Amount(1_000)),
        );
        assert_eq!(get_fiat_amount_requested(&range, &msg), None);

        // Range order without any requested amount → None.
        let msg = Message::new_order(None, None, None, Action::TakeSell, None);
        assert_eq!(get_fiat_amount_requested(&range, &msg), None);
    }
}

#[cfg(test)]
mod exempt_expiry_tests {
    use super::*;

    #[test]
    fn unchanged_without_cap() {
        assert_eq!(exempt_order_expiry(1_000_000, 0, None, 24), 1_000_000);
        assert_eq!(exempt_order_expiry(1_000_000, 0, Some(0), 24), 1_000_000);
    }

    #[test]
    fn capped_when_longer_than_cap() {
        let now = 1_000;
        let day = Duration::hours(24).num_seconds();
        assert_eq!(
            exempt_order_expiry(now + day, now, Some(4), 24),
            now + Duration::hours(4).num_seconds()
        );
    }

    #[test]
    fn never_exceeds_the_node_default() {
        let now = 1_000;
        let long = now + Duration::hours(72).num_seconds();
        assert_eq!(
            exempt_order_expiry(long, now, Some(48), 24),
            now + Duration::hours(24).num_seconds()
        );
        assert_eq!(
            exempt_order_expiry(long, now, Some(48), 0),
            now + Duration::hours(48).num_seconds()
        );
    }

    #[test]
    fn keeps_shorter_request() {
        let now = 1_000;
        let one_hour = now + Duration::hours(1).num_seconds();
        assert_eq!(exempt_order_expiry(one_hour, now, Some(4), 24), one_hour);
    }
}
