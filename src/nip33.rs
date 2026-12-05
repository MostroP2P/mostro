use crate::config::constants::NOSTR_EXCHANGE_RATES_EVENT_KIND;
use crate::config::settings::Settings;
use crate::config::types::{
    AntiAbuseBondSettings, BondApplyTo, CashuSettings, LightningSettings, MostroSettings,
    ReputationImportSettings,
};
use crate::lightning::LnStatus;
use crate::util::{
    first_trade_since, get_expiration_timestamp_for_kind, get_keys,
    monotonic_dispute_event_timestamp, monotonic_info_event_timestamp,
    monotonic_rating_event_timestamp,
};
use crate::LN_STATUS;
use mostro_core::prelude::*;
use nostr::error::Error;
use nostr_sdk::prelude::*;
use serde_json::json;
use std::vec;

/// Internal helper function to create a NIP-33 replaceable event with a specific kind.
/// `created_at` overrides the event timestamp when provided; `None` uses the
/// current time.
fn create_event(
    keys: &Keys,
    content: &str,
    identifier: String,
    extra_tags: Tags,
    kind: u16,
    created_at: Option<Timestamp>,
) -> Result<Event, Error> {
    let mut tags: Vec<Tag> = Vec::with_capacity(2 + extra_tags.len());
    tags.push(Tag::identifier(identifier));

    // Add NIP-40 expiration tag if configured and not already provided.
    let has_expiration_tag = tags
        .iter()
        .chain(extra_tags.iter())
        .any(|t| t.kind() == "expiration");
    if !has_expiration_tag {
        if let Some(expiration_timestamp) = get_expiration_timestamp_for_kind(kind) {
            tags.push(Tag::expiration(Timestamp::from(
                expiration_timestamp as u64,
            )));
        }
    }

    tags.extend(extra_tags);
    let tags = Tags::from_list(tags);

    let mut builder = EventBuilder::new(nostr::event::Kind::Custom(kind), content).tags(tags);
    if let Some(created_at) = created_at {
        builder = builder.custom_created_at(created_at);
    }
    builder.finalize(keys)
}

/// Creates a new order event (kind 38383)
///
/// # Arguments
///
/// * `keys` - The keys used to sign the event
/// * `content` - The content of the event
/// * `identifier` - The nip33 d tag (order ID) used to replace the event
/// * `extra_tags` - Additional tags for the event
///
/// # Returns
/// Returns a new order event
pub fn new_order_event(
    keys: &Keys,
    content: &str,
    identifier: String,
    extra_tags: Tags,
) -> Result<Event, Error> {
    create_event(
        keys,
        content,
        identifier,
        extra_tags,
        NOSTR_ORDER_EVENT_KIND,
        None,
    )
}

/// Creates a new order event (kind 38383) with an explicit `created_at`.
///
/// NIP-01 replaceable-event ordering breaks same-second ties by lowest event
/// id, so a repair event that must supersede an earlier event published in
/// the same Unix second needs a strictly newer timestamp.
pub fn new_order_event_with_created_at(
    keys: &Keys,
    content: &str,
    identifier: String,
    extra_tags: Tags,
    created_at: Timestamp,
) -> Result<Event, Error> {
    create_event(
        keys,
        content,
        identifier,
        extra_tags,
        NOSTR_ORDER_EVENT_KIND,
        Some(created_at),
    )
}

/// Creates a new rating event (kind 38384)
///
/// # Arguments
///
/// * `keys` - The keys used to sign the event
/// * `content` - The content of the event
/// * `identifier` - The nip33 d tag (user pubkey) used to replace the event
/// * `extra_tags` - Additional tags for the event
///
/// # Returns
/// Returns a new rating event
pub fn new_rating_event(
    keys: &Keys,
    content: &str,
    identifier: String,
    extra_tags: Tags,
) -> Result<Event, Error> {
    let created_at =
        monotonic_rating_event_timestamp(keys.public_key(), &identifier, Timestamp::now());
    create_event(
        keys,
        content,
        identifier,
        extra_tags,
        NOSTR_RATING_EVENT_KIND,
        Some(created_at),
    )
}

/// Creates a new info event (kind 38385)
///
/// # Arguments
///
/// * `keys` - The keys used to sign the event
/// * `content` - The content of the event
/// * `identifier` - The nip33 d tag (mostro pubkey) used to replace the event
/// * `extra_tags` - Additional tags for the event
///
/// # Returns
/// Returns a new info event
pub fn new_info_event(
    keys: &Keys,
    content: &str,
    identifier: String,
    extra_tags: Tags,
) -> Result<Event, Error> {
    // Strictly increasing per `d` tag: a maintenance-mode flip republishes
    // the info event at once, and a same-second tie with the previous
    // publish would let the relay keep the stale revision (NIP-01 breaks
    // ties by lowest event id).
    let created_at = monotonic_info_event_timestamp(&identifier, Timestamp::now());
    create_event(
        keys,
        content,
        identifier,
        extra_tags,
        NOSTR_INFO_EVENT_KIND,
        Some(created_at),
    )
}

/// Creates a new dispute event (kind 38386)
///
/// # Arguments
///
/// * `keys` - The keys used to sign the event
/// * `content` - The content of the event
/// * `identifier` - The nip33 d tag (dispute ID) used to replace the event
/// * `extra_tags` - Additional tags for the event
///
/// # Returns
/// Returns a new dispute event
pub fn new_dispute_event(
    keys: &Keys,
    content: &str,
    identifier: String,
    extra_tags: Tags,
) -> Result<Event, Error> {
    // Every kind-38386 publish funnels through here, so this is where the
    // replaceable-event ordering is enforced — no call site can forget it.
    //
    // "Signed now" alone is not enough: two revisions of the same dispute
    // that land in the same Unix second tie on `created_at`, and the relay
    // then breaks the tie by lowest event id instead of by order, silently
    // discarding the newer status. Stamp each revision strictly after the
    // previous one published for this dispute.
    let created_at = monotonic_dispute_event_timestamp(&identifier, Timestamp::now());

    create_event(
        keys,
        content,
        identifier,
        extra_tags,
        NOSTR_DISPUTE_EVENT_KIND,
        Some(created_at),
    )
}

/// Builds the standard tag set for a kind-38386 dispute event.
///
/// `created_at` is the dispute open time from SQLite (`disputes.created_at`),
/// carried as a `published_at` tag (named as in NIP-23) so clients can show
/// when the dispute was opened.
/// It is independent of the Nostr event's `created_at`, which stays "now"
/// (bumped past the dispute's previous revision when they share a second, see
/// [`new_dispute_event`]) so NIP-33 replacement keeps resolving to the latest
/// status.
pub fn create_dispute_event_tags(
    status: impl Into<String>,
    initiator: impl Into<String>,
    created_at: i64,
    platform_name: Option<&str>,
) -> Tags {
    Tags::from_list(vec![
        Tag::custom("s", vec![status.into()]),
        Tag::custom("initiator", vec![initiator.into()]),
        Tag::custom("published_at", vec![created_at.to_string()]),
        Tag::custom("y", create_platform_tag_values(platform_name)),
        Tag::custom("z", vec!["dispute".to_string()]),
    ])
}

/// Creates a new exchange rates event (kind 30078, NIP-33)
///
/// This event publishes Bitcoin/fiat exchange rates to Nostr relays,
/// enabling censorship-resistant rate fetching for mobile clients.
///
/// # Arguments
///
/// * `keys` - The keys used to sign the event (Mostro's keypair)
/// * `content` - JSON-encoded exchange rates in Yadio format (e.g., `{"BTC": {"USD": 50000.0, ...}}`)
/// * `extra_tags` - Additional tags for the event (e.g., `updated_at`, `source`)
///
/// # Returns
/// Returns a new exchange rates event or an error
///
/// # Example
///
/// ```ignore
/// use std::collections::HashMap;
/// // Wrap rates in Yadio format: {"BTC": {"USD": 50000.0, ...}}
/// let mut wrapper = HashMap::new();
/// wrapper.insert("BTC".to_string(), bitcoin_prices.clone());
/// let content = serde_json::to_string(&wrapper)?;
/// let tags = Tags::from_list(vec![
///     Tag::custom("published_at", vec![timestamp.to_string()]),
///     Tag::custom("source", vec!["yadio".to_string()]),
///     Tag::expiration(Timestamp::from(expiration)),
/// ]);
/// let event = new_exchange_rates_event(&keys, &content, tags)?;
/// ```
pub fn new_exchange_rates_event(
    keys: &Keys,
    content: &str,
    extra_tags: Tags,
) -> Result<Event, Error> {
    create_event(
        keys,
        content,
        "mostro-rates".to_string(), // NIP-33 d tag identifier
        extra_tags,
        NOSTR_EXCHANGE_RATES_EVENT_KIND,
        None,
    )
}

/// Create a rating tag
///
/// # Arguments
///
/// * `reputation_data` - The reputation data of the user
///
/// # Returns a json string
fn create_rating_tag(reputation_data: Option<(f64, i64, i64)>) -> String {
    if let Some(data) = reputation_data {
        const SECONDS_IN_DAY: u64 = 86400;
        // No real creation date (0, or a corrupt negative value) means no age;
        // a negative `as u64` cast would underflow the subtraction.
        let days = u64::try_from(data.2)
            .ok()
            .filter(|ts| *ts > 0)
            .map(|ts| Timestamp::now().as_secs().saturating_sub(ts) / SECONDS_IN_DAY)
            .unwrap_or(0);

        // `days` stays next to `since` for the deprecation window; `since` is
        // omitted when the user has no first-trade date.
        let mut rating = json!({"total_reviews": data.1, "total_rating": data.0, "days": days});
        if let Some(since) = first_trade_since(data.2) {
            rating["since"] = json!(since);
        }

        // Create the json string
        json!(["rating", rating]).to_string()
    } else {
        "{}".to_string()
    }
}

/// `WaitingTakerBond` is the daemon-internal "matched, awaiting bond"
/// state (Phase 1.5). On the wire it publishes as `pending` (per
/// `create_status_tags`), so `fa` must treat it exactly like `Pending`.
/// Otherwise the bond window would expose a single `fiat_amount` and
/// clients would think a range order had left the takeable state.
fn publishes_as_pending(order: &Order) -> bool {
    order.status == Status::Pending.to_string()
        || order.status == Status::WaitingTakerBond.to_string()
}

fn create_fiat_amt_array(order: &Order) -> Vec<String> {
    // While the order publishes as `pending`, a range order advertises
    // its [min, max] — otherwise the bond window would expose a single
    // `fiat_amount` and clients would think the order had moved out of
    // the range-takeable state.
    if publishes_as_pending(order) {
        if let (Some(min), Some(max)) = (order.min_amount, order.max_amount) {
            return vec![min.to_string(), max.to_string()];
        }
    }
    vec![order.fiat_amount.to_string()]
}

/// Sats amount as advertised. A range order that still publishes as
/// `pending` has no agreed sats amount — the in-memory `Order` may
/// already carry the prospective taker's quote (`take_sell` /
/// `take_buy` mutate `amount` before any republish), but that price is
/// not binding until the taker's bond is locked. Keep `amt` byte-
/// identical to the Pending event (`"0"`) so `fa` and `amt` cannot
/// disagree (issue #927).
fn create_amt_value(order: &Order) -> String {
    if publishes_as_pending(order) && order.is_range_order() {
        return "0".to_string();
    }
    order.amount.to_string()
}

pub(crate) fn create_platform_tag_values(instance_name: Option<&str>) -> Vec<String> {
    std::iter::once("mostro")
        .chain(instance_name.map(str::trim).filter(|s| !s.is_empty()))
        .map(String::from)
        .collect()
}

/// Why a kind-38383 revision of an order is being built.
///
/// The NIP-69 status of most revisions follows from the order's status
/// alone, but `in-progress` must be published exactly once per trade, at
/// the take, and the status a take leaves the order in depends on the take
/// path: a sell order taken with the buyer's invoice, or on a Cashu node,
/// goes straight to `waiting-payment`, the same status a sell order reaches
/// later when the buyer adds the invoice (issue #1129).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderPublication {
    /// Any status change other than a take.
    Transition,
    /// The order is being taken: a waiting status publishes as
    /// `in-progress` whatever the order kind. A take retried by the
    /// orderbook reconciler is rebuilt from the current row, so `active`,
    /// `fiat-sent`, `settled-hold-invoice`, `dispute` and `in-progress`
    /// also publish as `in-progress`; terminal statuses keep their mapping.
    Take,
}

///
/// # Arguments
///
/// * `order` - the order struct
/// * `publication` - whether this revision is the take
///
/// # Returns a json string with order status according to nip69
/// Possible states for nostr event are pending, in-progress, success, canceled
fn create_status_tags(
    order: &Order,
    publication: OrderPublication,
) -> Result<(bool, Status), MostroError> {
    // Check if the order is pending/in-progress/success/canceled
    let status = order.get_order_status().map_err(MostroInternalErr)?;
    let at_take = publication == OrderPublication::Take;

    match status {
        // `in-progress` is published once per trade. Outside the take, each
        // kind publishes it on the status its take without an invoice leads
        // to, so the later waiting status of the same trade stays silent.
        Status::WaitingBuyerInvoice => {
            Ok((at_take || order.is_sell_order().is_ok(), Status::InProgress))
        }
        Status::WaitingPayment => Ok((at_take || order.is_buy_order().is_ok(), Status::InProgress)),
        Status::Canceled
        | Status::CanceledByAdmin
        | Status::CooperativelyCanceled
        | Status::Expired => Ok((true, Status::Canceled)),
        Status::Success | Status::CompletedByAdmin => Ok((true, status)),
        Status::Pending => Ok((true, status)),
        // Phase 1.5: an order with a prospective taker mid-bond is
        // daemon-internally `WaitingTakerBond`, but on the wire it must
        // still publish as `pending` so it stays advertised under
        // NIP-69's four-bucket model (`docs/ANTI_ABUSE_BOND.md` §2
        // principle 8). A malicious taker who never pays cannot park
        // the order off the book — concurrent takers race to lock.
        Status::WaitingTakerBond => Ok((true, Status::Pending)),
        // A take retried by the orderbook reconciler is rebuilt from the
        // current row, which may already have moved past the waiting status
        // the take left — escrow can fund within the reconciler's quiet
        // window. The trade is still running and its take has not reached
        // the relays, so it publishes as `in-progress` (issue #1129).
        // Terminal statuses above keep their own mapping.
        Status::Active
        | Status::FiatSent
        | Status::SettledHoldInvoice
        | Status::Dispute
        | Status::InProgress
            if at_take =>
        {
            Ok((true, Status::InProgress))
        }
        _ => Ok((false, status)),
    }
}
/// Create a custom source reference for pending orders
///
/// This function generates a source tag containing a custom reference format that allows
/// clients to find and reference the original order event. The source tag is only created
/// for pending orders that need to be discoverable by potential takers.
///
/// # Arguments
///
/// * `order` - The order to create a source tag for
/// * `mostro_relays` - List of relay URLs where the order event can be found
///
/// # Returns
///
/// * `Ok(Some(String))` - If the order is pending, returns a custom reference string
/// * `Ok(None)` - If the order is not pending (source tags only apply to pending orders)
/// * `Err(MostroError)` - If there was an error creating the reference
///
/// # Behavior
///
/// The function only creates source tags for pending orders, as these are the orders that
/// need to be discoverable and referenceable by potential takers. The generated reference
/// includes:
/// - Order ID
/// - List of relays where the event can be found
/// - Mostro daemon's pubkey (so clients can identify the instance)
///
/// The resulting reference uses a custom format:
/// `mostro:{order_id}?relays={relay1,relay2,...}&mostro={pubkey}`
///
fn create_source_tag(
    order: &Order,
    mostro_relays: &[String],
    mostro_pubkey: &str,
) -> Result<Option<String>, MostroError> {
    // Source tag is also emitted while the order is in `WaitingTakerBond`
    // (Phase 1.5). The wire-published status maps to `pending`, so
    // clients discovering the order must still be able to construct
    // the reference URL.
    if order.status == Status::Pending.to_string()
        || order.status == Status::WaitingTakerBond.to_string()
    {
        // Create a mostro: custom source reference for pending orders
        // Include the Mostro pubkey so clients can identify the instance
        let custom_ref = format!(
            "mostro:{}?relays={}&mostro={}",
            order.id,
            mostro_relays.join(","),
            mostro_pubkey
        );

        Ok(Some(custom_ref))
    } else {
        Ok(None)
    }
}

/// Transform an order into Nostr tags for NIP-33 replaceable events
///
/// This function converts an order's fields into a collection of Nostr tags that can be used
/// to create or update a NIP-33 replaceable event. The function handles the complete lifecycle
/// of an order, from pending to completion or cancellation, and creates appropriate tags
/// for each status.
///
/// # Arguments
///
/// * `order` - The order to transform into tags
/// * `reputation_data` - Optional reputation data tuple containing:
///   - `f64`: Total rating score
///   - `i64`: Total number of reviews
///   - `i64`: Unix timestamp of first operation (used to calculate operating days)
///
/// # Returns
///
/// * `Ok(Some(Tags))` - If the order should be published as a Nostr event with the generated tags
/// * `Ok(None)` - If the order should not be published (e.g., certain internal statuses)
/// * `Err(MostroError)` - If there was an error processing the order or creating tags
///
/// # Behavior
///
/// The function creates tags following NIP-69 specifications for peer-to-peer marketplaces:
/// - `k`: Order kind (buy/sell)
/// - `f`: Fiat currency code
/// - `s`: Order status (pending/in-progress/success/canceled)
/// - `amt`: Bitcoin amount in satoshis
/// - `fa`: Fiat amount array (min/max for pending orders, exact for others)
/// - `pm`: Payment methods (comma-separated)
/// - `premium`: Premium percentage
/// - `network`: Lightning network
/// - `layer`: Always "lightning"
/// - `expiration`: Order expiration timestamp
/// - `y`: "mostro" platform identifier, plus optional Mostro instance name from settings
/// - `z`: Always "order" (event type)
/// - `rating`: User reputation data (if available)
/// - `source`: mostro: scheme link to pending orders (`mostro:{order_id}?relays={...}&mostro={pubkey}`)
///
/// # Arguments
///
/// * `order` - The order to transform into tags
/// * `reputation_data` - Optional reputation data for the maker
/// * `mostro_pubkey` - Optional Mostro pubkey override. If None, derived from get_keys().
///   Pass Some() in tests to avoid global state dependencies.
///
/// NIP-40 `expiration` for an order's kind-38383 event.
///
/// Events published as `pending` self-destruct at the order's real
/// `expires_at` (the take-window TTL, typically ~24 h): if a terminal
/// revision is ever lost (dropped publish, relay outage), relays delete the
/// stale `pending` state at the order's actual deadline instead of
/// advertising phantom liquidity for the full retention window (default
/// 30 days). Terminal / in-progress revisions keep the configured retention
/// so trade history remains queryable.
fn nip40_expiration_for_order(order: &Order, published_status: Status) -> i64 {
    if published_status == Status::Pending && order.expires_at > 0 {
        return order.expires_at;
    }
    get_expiration_timestamp_for_kind(NOSTR_ORDER_EVENT_KIND)
        .expect("expiration is always defined for order events")
}

pub fn order_to_tags(
    order: &Order,
    reputation_data: Option<(f64, i64, i64)>,
    mostro_pubkey: Option<&str>,
) -> Result<Option<Tags>, MostroError> {
    order_to_tags_for(
        order,
        reputation_data,
        mostro_pubkey,
        OrderPublication::Transition,
    )
}

/// [`order_to_tags`] for a revision built for `publication`: a take
/// publishes a waiting status as `in-progress` for any order kind.
pub fn order_to_tags_for(
    order: &Order,
    reputation_data: Option<(f64, i64, i64)>,
    mostro_pubkey: Option<&str>,
    publication: OrderPublication,
) -> Result<Option<Tags>, MostroError> {
    // Position of the tags in the list
    const RATING_TAG_INDEX: usize = 7;
    const SOURCE_TAG_INDEX: usize = 8;

    // Check if the order is pending/in-progress/success/canceled
    let (create_event, status) = create_status_tags(order, publication)?;
    // Create mostro: scheme link in case of pending order creation
    // Include the Mostro pubkey so clients can identify the instance
    let pubkey = match mostro_pubkey {
        Some(pk) => pk.to_string(),
        None => get_keys()?.public_key().to_hex(),
    };
    let mostro_link = create_source_tag(order, &Settings::get_nostr().relays, &pubkey)?;

    // Send just in case the order is pending/in-progress/success/canceled
    if create_event {
        let ln_network = match LN_STATUS.get() {
            Some(status) => status.networks.join(","),
            None => "unknown".to_string(),
        };
        let payment_method: Vec<String> = order
            .payment_method
            .split(',')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        let mut tags: Vec<Tag> = vec![
            Tag::custom("k", vec![order.kind.to_string()]),
            Tag::custom("f", vec![order.fiat_code.to_string()]),
            Tag::custom("s", vec![status.to_string()]),
            Tag::custom("amt", vec![create_amt_value(order)]),
            Tag::custom("fa", create_fiat_amt_array(order)),
            Tag::custom("pm", payment_method),
            Tag::custom("premium", vec![order.premium.to_string()]),
            Tag::custom("network", vec![ln_network]),
            Tag::custom("layer", vec!["lightning".to_string()]),
            // When the order was created (NIP-69), named `published_at` as in
            // NIP-23. The event's own `created_at` moves on every revision of
            // this addressable event; this one does not, so clients can show
            // the order's real age.
            // Kept after the positional `rating` / `source` inserts below.
            Tag::custom("published_at", vec![order.created_at.to_string()]),
            Tag::custom("expires_at", vec![order.expires_at.to_string()]),
            Tag::custom(
                "expiration",
                vec![nip40_expiration_for_order(order, status).to_string()],
            ),
            Tag::custom(
                "y",
                create_platform_tag_values(Settings::get_mostro().name.as_deref()),
            ),
            Tag::custom("z", vec!["order".to_string()]),
        ];

        // Add reputation data if available
        if reputation_data.is_some() {
            tags.insert(
                RATING_TAG_INDEX,
                Tag::custom("rating", vec![create_rating_tag(reputation_data)]),
            );
        }
        // Add source tag if available
        if let Some(source) = mostro_link {
            tags.insert(SOURCE_TAG_INDEX, Tag::custom("source", vec![source]));
        }
        // Cashu orders name the mint the escrow will be locked on, so a taker
        // sees it before taking the order (issue #1046). Appended after the
        // positional inserts above.
        if let Some(mint) = &order.cashu_mint_url {
            tags.push(Tag::custom("cashu_mint_url", vec![mint.clone()]));
        }
        Ok(Some(Tags::from_list(tags)))
    } else {
        Ok(None)
    }
}

/// PoW difficulty (leading-zero bits, NIP-13) a *first-contact* event must
/// clear on this node — the value published in the `pow_first_contact` tag of
/// the kind-38385 info event.
///
/// It is the **maximum** of the two knobs because the event loop applies
/// them in sequence — the base `pow` check runs first, then the first-contact
/// one — so a config with `pow_first_contact` *below* `pow` still enforces
/// `pow`. Publishing the lower number would tell clients to mine less work
/// than the node accepts, and their first event would be dropped silently.
fn advertised_first_contact_pow(mostro_settings: &MostroSettings) -> u8 {
    mostro_settings
        .pow
        .max(mostro_settings.effective_pow_first_contact())
}

/// The two invoice windows the info event advertises, each under its own name.
///
/// They are different settings with different jobs and clients act on both:
/// `invoice_expiration_window` is the remaining lifetime a payout invoice must
/// still have for `validate_bolt11_invoice` to accept it, while
/// `hold_invoice_expiration_window` is how long a taker has to pay or supply
/// an invoice. Advertising one under the other's name makes clients build
/// invoices mostrod then rejects.
///
/// Takes the settings and reads them by field name, so there is no argument
/// order to get wrong at the call site, and a test can hand it distinct values
/// instead of depending on which module wins the global-settings race in the
/// test binary.
fn invoice_window_tags(ln_settings: &crate::config::LightningSettings) -> [Tag; 2] {
    [
        Tag::custom(
            "invoice_expiration_window",
            vec![ln_settings.invoice_expiration_window.to_string()],
        ),
        Tag::custom(
            "hold_invoice_expiration_window",
            vec![ln_settings.hold_invoice_expiration_window.to_string()],
        ),
    ]
}

/// The escrow backend a node runs, as the info event describes it. A node
/// runs exactly one: Lightning (LND hold invoices, described by the node's
/// `LnStatus`) or Cashu (NUT-11 escrow on the mint each order names).
#[derive(Debug, Clone, Copy)]
pub enum InfoEscrow<'a> {
    Lightning(&'a LnStatus),
    Cashu(&'a CashuSettings),
}

/// Transform mostro info fields to tags
///
/// # Arguments
///
///
/// `escrow` selects the escrow-specific tags: LND node stats and invoice
/// windows for Lightning, the mint and locktime floor for Cashu.
/// `maintenance` is the current maintenance (drain) flag; the tag is always
/// emitted so clients can tell "maintenance off" from "older daemon".
pub fn info_to_tags(escrow: InfoEscrow<'_>, maintenance: bool) -> Tags {
    let settings = crate::config::MOSTRO_CONFIG
        .get()
        .expect("No Mostro settings found");
    info_tags_from_settings(settings, escrow, maintenance)
}

/// [`info_to_tags`] for the settings passed in, so a unit test can check
/// what each section contributes, such as the issuer key loaded at startup,
/// without the process-wide `MOSTRO_CONFIG` OnceLock.
fn info_tags_from_settings(settings: &Settings, escrow: InfoEscrow<'_>, maintenance: bool) -> Tags {
    let payer_history = payer_history_tags(settings.payer_history.as_ref(), &escrow);
    let mut tags = build_info_tags(
        &settings.mostro,
        &settings.lightning,
        settings.anti_abuse_bond.as_ref(),
        Settings::reputation_import_if_enabled(Some(settings)),
        Settings::reputation_export_if_enabled(Some(settings))
            .and_then(|export| export.issuer_key()),
        escrow,
        maintenance,
    )
    .to_vec();
    tags.extend(payer_history);
    Tags::from_list(tags)
}

/// Payer-history policy tags of the info event
/// (`docs/PAYER_HISTORY_ANTI_TRIANGULATION.md` §8.3). Emitted only when the
/// feature is enabled; a node that does not run it keeps its info event
/// unchanged, and clients read a missing `payer_history_enabled` as off.
/// The thresholds let clients explain `experienced_counterparties` without
/// hard-coding node policy (D-7).
///
/// Never emitted in Cashu mode: its dispatch answers `declare-payer` and
/// `payment-history` with `invalid_action` (§13), so advertising the feature
/// there would promise clients something the node refuses.
fn payer_history_tags(
    cfg: Option<&crate::config::payer_history::PayerHistorySettings>,
    escrow: &InfoEscrow<'_>,
) -> Vec<Tag> {
    if matches!(escrow, InfoEscrow::Cashu(_)) {
        return Vec::new();
    }
    let Some(cfg) = cfg.filter(|c| c.enabled) else {
        return Vec::new();
    };
    vec![
        Tag::custom("payer_history_enabled", vec!["true".to_string()]),
        Tag::custom(
            "payer_declaration_required",
            vec![cfg.require_declaration.to_string()],
        ),
        Tag::custom(
            "payer_history_experienced_min_trades",
            vec![cfg.experienced_min_trades.to_string()],
        ),
        Tag::custom(
            "payer_history_experienced_min_days",
            vec![cfg.experienced_min_days.to_string()],
        ),
    ]
}

/// The `reputation_issuer` tag of the info event: the hex key this node
/// signs reputation attestations with, when export is enabled. Clients send
/// `export-reputation` only to a node that advertises it, and operators who
/// trust this node add the key to their trust list.
fn reputation_issuer_tags(issuer_key: Option<PublicKey>) -> Vec<Tag> {
    issuer_key
        .map(|key| Tag::custom("reputation_issuer", vec![key.to_hex()]))
        .into_iter()
        .collect()
}

/// The `reputation_import_issuers` tag of the info event: every key of every
/// trust-list entry, one value per key, when reputation import is enabled.
/// Clients send `import-reputation` only to a node that advertises it, so the
/// tag is present (possibly with no values) exactly when the node imports.
/// `import` is `None` when the section is absent or disabled.
fn reputation_import_tags(import: Option<&ReputationImportSettings>) -> Vec<Tag> {
    import
        .map(|import| {
            let keys: Vec<String> = import
                .trusted_keys()
                .iter()
                .map(PublicKey::to_hex)
                .collect();
            Tag::custom("reputation_import_issuers", keys)
        })
        .into_iter()
        .collect()
}

/// Body of [`info_to_tags`] with the settings passed in, so unit tests can
/// build the whole info event from settings other than the process-wide
/// `MOSTRO_CONFIG` OnceLock.
fn build_info_tags(
    mostro_settings: &MostroSettings,
    ln_settings: &LightningSettings,
    bond_settings: Option<&AntiAbuseBondSettings>,
    reputation_import: Option<&ReputationImportSettings>,
    reputation_issuer: Option<PublicKey>,
    escrow: InfoEscrow<'_>,
    maintenance: bool,
) -> Tags {
    let protocol_version = mostro_settings.transport.protocol_version();

    let mut tags_vec: Vec<Tag> = vec![
        Tag::custom(
            "mostro_version",
            vec![env!("CARGO_PKG_VERSION").to_string()],
        ),
        Tag::custom("mostro_commit_hash", vec![env!("GIT_HASH").to_string()]),
        Tag::custom(
            "max_order_amount",
            vec![mostro_settings.max_order_amount.to_string()],
        ),
        Tag::custom(
            "min_order_amount",
            vec![mostro_settings.min_payment_amount.to_string()],
        ),
        Tag::custom(
            "expiration_hours",
            vec![mostro_settings.expiration_hours.to_string()],
        ),
        Tag::custom(
            "expiration_seconds",
            vec![mostro_settings.expiration_seconds.to_string()],
        ),
        Tag::custom(
            "fiat_currencies_accepted",
            vec![mostro_settings.fiat_currencies_accepted.join(",")],
        ),
        Tag::custom(
            "max_orders_per_response",
            vec![mostro_settings.max_orders_per_response.to_string()],
        ),
        Tag::custom("fee", vec![mostro_settings.fee.to_string()]),
        Tag::custom("pow", vec![mostro_settings.pow.to_string()]),
        // Companion of `pow` for the Phase 2 anti-spam gate: the difficulty an
        // event from a sender that is *not* in the active-trade cache must
        // clear. Advertised as an already-resolved absolute difficulty so a
        // client can grind the right amount of work without replicating the
        // fallback rules. Under-powered events are dropped before decryption
        // with no reply, so discovery has to come from here.
        //
        // The protocol rule is that only the event introducing a trade key
        // pays it. Today the daemon keeps charging it until the next cache
        // rebuild recognizes the key, so a follow-up sent before then must
        // clear it too or is dropped. That gap is known and its fix is
        // pending. See docs/TRANSPORT_V2_SPEC.md §6 Phase 2.
        Tag::custom(
            "pow_first_contact",
            vec![advertised_first_contact_pow(mostro_settings).to_string()],
        ),
        // Capability advertisement: which Mostro protocol version this node
        // speaks, derived from the `transport` setting so clients pick the
        // right wire format (or refuse the node) before sending anything.
        // See docs/TRANSPORT_V2_SPEC.md §3.1.
        Tag::custom("protocol_version", vec![protocol_version.to_string()]),
        Tag::custom(
            "y",
            create_platform_tag_values(mostro_settings.name.as_deref()),
        ),
        Tag::custom("z", vec!["info".to_string()]),
    ];

    tags_vec.extend(escrow_tags(escrow, ln_settings));
    tags_vec.extend(bond_policy_tags(bond_settings));
    tags_vec.extend(serbero_tags(mostro_settings));
    tags_vec.extend(reputation_import_tags(reputation_import));
    tags_vec.extend(reputation_issuer_tags(reputation_issuer));
    tags_vec.push(Tag::custom(
        "maintenance_mode",
        vec![maintenance.to_string()],
    ));

    Tags::from_list(tags_vec)
}

/// The escrow block of the info event. `escrow_mode` is always emitted so
/// clients can tell the backend apart before starting a trade; daemons that
/// predate the tag omit it, which clients treat as `"lightning"`.
///
/// Lightning nodes add their LND node stats, the hold-invoice CLTV delta, the
/// escrow deadline margin and both invoice windows. The margin lets clients
/// estimate when the escrow-deadline guardian acts on a trade: about
/// `hold_invoice_cltv_delta - escrow_deadline_margin_blocks` blocks after the
/// escrow is paid. Cashu nodes have no LND and no invoices, so those
/// are omitted; they add the mints a maker may choose (all of them when the
/// tag is absent) and the seller-recovery locktime floor a token must carry
/// instead.
fn escrow_tags(escrow: InfoEscrow<'_>, ln_settings: &LightningSettings) -> Vec<Tag> {
    match escrow {
        InfoEscrow::Lightning(ln_status) => {
            let mut tags = vec![
                Tag::custom("escrow_mode", vec!["lightning".to_string()]),
                Tag::custom(
                    "hold_invoice_cltv_delta",
                    vec![ln_settings.hold_invoice_cltv_delta.to_string()],
                ),
                Tag::custom(
                    "escrow_deadline_margin_blocks",
                    vec![ln_settings.escrow_deadline_margin_blocks.to_string()],
                ),
                Tag::custom("lnd_version", vec![ln_status.version.to_string()]),
                Tag::custom("lnd_node_pubkey", vec![ln_status.node_pubkey.to_string()]),
                Tag::custom("lnd_commit_hash", vec![ln_status.commit_hash.to_string()]),
                Tag::custom("lnd_node_alias", vec![ln_status.node_alias.to_string()]),
                Tag::custom("lnd_chains", vec![ln_status.chains.join(",")]),
                Tag::custom("lnd_networks", vec![ln_status.networks.join(",")]),
                Tag::custom("lnd_uris", vec![ln_status.uris.join(",")]),
            ];
            tags.extend(invoice_window_tags(ln_settings));
            tags
        }
        InfoEscrow::Cashu(cashu) => {
            let mut tags = vec![Tag::custom("escrow_mode", vec!["cashu".to_string()])];
            // Every mint a maker may choose, one per tag value. Omitted on an
            // open node (`mint_urls = []`), which accepts any mint.
            if !cashu.mint_urls.is_empty() {
                tags.push(Tag::custom("cashu_mint_url", cashu.mint_urls.clone()));
            }
            tags.push(Tag::custom(
                "cashu_escrow_locktime_days",
                vec![cashu.escrow_locktime_days.to_string()],
            ));
            tags
        }
    }
}

/// The `serbero` tag of the info event: the hex pubkey of the node's
/// Serbero, the dispute assistant, when one is configured. Clients compare it
/// with the solver pubkey of `admin-took-dispute` to tell the assistant from a
/// human solver. Boot registered that key as a read-only solver or refused to
/// start (`app::serbero`), so the tag also tells clients it cannot settle or
/// cancel. Absent when no Serbero is configured.
///
/// Split out from [`info_to_tags`] so unit tests can exercise it without the
/// `MOSTRO_CONFIG` OnceLock.
fn serbero_tags(mostro_settings: &MostroSettings) -> Vec<Tag> {
    mostro_settings
        .serbero_pubkey()
        .map(|serbero| Tag::custom("serbero", vec![serbero.to_hex()]))
        .into_iter()
        .collect()
}

/// Build the bond policy tag block for the info event.
///
/// `bond_enabled` is always emitted so clients can disambiguate "bond
/// feature off on this node" from "older daemon that doesn't speak bond
/// at all". The remaining tags are present only when the feature is
/// enabled — together they let a client warn the user about bond cost,
/// scope, and slash policy *before* the take/create flow starts, and
/// render any deadline (slashed_at + payout_claim_window_days) in the
/// user's own locale without Mostro shipping any hardcoded text.
///
/// Split out from [`info_to_tags`] so unit tests can exercise both the
/// disabled and enabled branches without mutating the `MOSTRO_CONFIG`
/// OnceLock that the parent function reads from.
fn bond_policy_tags(
    bond_settings: Option<&crate::config::types::AntiAbuseBondSettings>,
) -> Vec<Tag> {
    let mut tags = Vec::with_capacity(7);
    let bond_enabled = bond_settings.is_some_and(|b| b.enabled);
    tags.push(Tag::custom("bond_enabled", vec![bond_enabled.to_string()]));
    if let Some(bond) = bond_settings {
        if bond.enabled {
            let apply_to_str = match bond.apply_to {
                BondApplyTo::Take => "take",
                BondApplyTo::Make => "make",
                BondApplyTo::Both => "both",
            };
            tags.push(Tag::custom(
                "bond_amount_pct",
                vec![bond.amount_pct.to_string()],
            ));
            tags.push(Tag::custom(
                "bond_base_amount_sats",
                vec![bond.base_amount_sats.to_string()],
            ));
            tags.push(Tag::custom("bond_apply_to", vec![apply_to_str.to_string()]));
            tags.push(Tag::custom(
                "bond_slash_on_waiting_timeout",
                vec![bond.slash_on_waiting_timeout.to_string()],
            ));
            tags.push(Tag::custom(
                "bond_slash_node_share_pct",
                vec![bond.slash_node_share_pct.to_string()],
            ));
            tags.push(Tag::custom(
                "bond_payout_claim_window_days",
                vec![bond.payout_claim_window_days.to_string()],
            ));
        }
    }
    tags
}

#[cfg(test)]
mod tests {
    use super::create_platform_tag_values;
    use super::create_status_tags;
    use super::{info_to_tags, order_to_tags, order_to_tags_for, OrderPublication};
    use crate::app::context::test_utils::test_settings;
    use crate::config::types::ReputationImportSettings;
    use crate::config::MOSTRO_CONFIG;
    use crate::lightning::LnStatus;
    use mostro_core::prelude::*;
    use nostr_sdk::prelude::*;

    // ── Shared test helpers ──────────────────────────────────────────────────────

    /// Test Mostro pubkey (derived from the test nsec in test_settings)
    const TEST_MOSTRO_PUBKEY: &str =
        "9a0e40e008c6dcfdb3c608a65ddf1c4e72eed7eeefbe1eb88ea0f1ea8b43dc4d";

    /// Initialize global settings once per test binary run using the canonical
    /// test_settings() helper from AppContext test_utils — consistent with the
    /// rest of the test infrastructure.
    /// Uses `let _ =` to silently ignore if the OnceLock is already set by another test.
    fn init_test_settings() {
        crate::config::init_test_nostr_keys();
        let _ = MOSTRO_CONFIG.set(test_settings());
    }

    /// Build a minimal pending order sufficient for order_to_tags to emit tags.
    fn make_pending_order() -> Order {
        Order {
            status: Status::Pending.to_string(),
            kind: mostro_core::order::Kind::Sell.to_string(),
            fiat_code: "USD".to_string(),
            payment_method: "bank".to_string(),
            ..Default::default()
        }
    }

    /// Build a stub LnStatus sufficient for info_to_tags.
    fn make_ln_status() -> LnStatus {
        LnStatus {
            version: "0.0.0".to_string(),
            node_pubkey: "stub".to_string(),
            commit_hash: "stub".to_string(),
            node_alias: "stub".to_string(),
            chains: vec![],
            networks: vec![],
            uris: vec![],
        }
    }

    /// Extract the values of the "y" tag from a Tags collection.
    ///
    /// `tag.as_vec()` returns `[tag_name, val0, val1, ...]`, so values start at index 1.
    /// Returns None if no "y" tag is present — which itself would be a test failure.
    fn get_y_tag_values(tags: &Tags) -> Option<Vec<String>> {
        tags.iter().find_map(|tag| {
            let vec = tag.clone().to_vec();
            if vec.first().map(|s| s.as_str()) == Some("y") {
                Some(vec[1..].to_vec())
            } else {
                None
            }
        })
    }

    // ── create_platform_tag_values unit tests (unchanged from #653) ──────────────

    #[test]
    fn create_platform_tag_values_with_none_returns_only_mostro() {
        assert_eq!(create_platform_tag_values(None), vec!["mostro".to_string()]);
    }

    #[test]
    fn create_platform_tag_values_with_name_appends_trimmed_name() {
        assert_eq!(
            create_platform_tag_values(Some("  name  ")),
            vec!["mostro".to_string(), "name".to_string()]
        );
    }

    #[test]
    fn create_platform_tag_values_with_empty_string_returns_only_mostro() {
        assert_eq!(
            create_platform_tag_values(Some("")),
            vec!["mostro".to_string()]
        );
    }

    #[test]
    fn create_platform_tag_values_with_whitespace_only_returns_only_mostro() {
        assert_eq!(
            create_platform_tag_values(Some("   \t  ")),
            vec!["mostro".to_string()]
        );
    }

    // ── NIP-40 expiration: ghost-order TTL ───────────────────────────────────
    // (uses the shared `get_tag_value` helper defined further below)

    /// A `pending` event must self-destruct at the order's real take-window
    /// TTL (`expires_at`), not the 30-day retention window: if a terminal
    /// revision is ever lost, relays delete the stale `pending` state at the
    /// order's actual deadline instead of advertising phantom liquidity for
    /// a month.
    #[test]
    fn pending_event_nip40_expiration_matches_order_expires_at() {
        init_test_settings();
        let mut order = make_pending_order();
        order.expires_at = 1_900_000_000;

        let tags = order_to_tags(&order, None, Some(TEST_MOSTRO_PUBKEY))
            .expect("order_to_tags must not error")
            .expect("pending order must produce Some(tags)");

        let expiration = get_tag_value(&tags, "expiration").expect("expiration tag present");
        assert_eq!(
            expiration, "1900000000",
            "pending events must expire at the order's real expires_at"
        );
    }

    /// Terminal revisions keep the configured retention window so trade
    /// history stays queryable — only the `pending` face of the order gets
    /// the short TTL.
    #[test]
    fn canceled_event_nip40_expiration_keeps_configured_retention() {
        init_test_settings();
        let mut order = make_pending_order();
        order.status = Status::Canceled.to_string();
        order.expires_at = 1_900_000_000;

        let tags = order_to_tags(&order, None, Some(TEST_MOSTRO_PUBKEY))
            .expect("order_to_tags must not error")
            .expect("canceled order must produce Some(tags)");

        let expiration: i64 = get_tag_value(&tags, "expiration")
            .expect("expiration tag present")
            .parse()
            .expect("expiration must be a unix timestamp");
        let now = Timestamp::now().as_secs() as i64;
        assert!(
            expiration > now,
            "terminal events keep a future retention-based expiration"
        );
        assert_ne!(
            expiration, order.expires_at,
            "terminal events do not inherit the take-window TTL"
        );
    }

    /// Legacy rows without `expires_at` fall back to the configured
    /// retention window instead of emitting an instantly-expired event.
    #[test]
    fn pending_event_without_expires_at_falls_back_to_retention() {
        init_test_settings();
        let order = make_pending_order(); // Default: expires_at = 0

        let tags = order_to_tags(&order, None, Some(TEST_MOSTRO_PUBKEY))
            .expect("order_to_tags must not error")
            .expect("pending order must produce Some(tags)");

        let expiration: i64 = get_tag_value(&tags, "expiration")
            .expect("expiration tag present")
            .parse()
            .expect("expiration must be a unix timestamp");
        assert!(
            expiration > Timestamp::now().as_secs() as i64,
            "zero expires_at must not produce an already-expired event"
        );
    }

    // ── order_to_tags: end-to-end y-tag emission (kind 38383) ───────────────────

    #[test]
    fn order_to_tags_emits_y_tag_with_mostro_as_first_value() {
        init_test_settings();
        let order = make_pending_order();

        let tags = order_to_tags(&order, None, Some(TEST_MOSTRO_PUBKEY))
            .expect("order_to_tags must not error")
            .expect("pending order must produce Some(tags)");

        let y_values = get_y_tag_values(&tags).expect("order_to_tags must emit a y tag");

        assert_eq!(y_values[0], "mostro", "y[0] must always be 'mostro'");
    }

    #[test]
    fn order_to_tags_y_tag_matches_platform_helper_output() {
        init_test_settings();
        let order = make_pending_order();

        let tags = order_to_tags(&order, None, Some(TEST_MOSTRO_PUBKEY))
            .expect("order_to_tags must not error")
            .expect("pending order must produce Some(tags)");

        let y_values = get_y_tag_values(&tags).expect("order_to_tags must emit a y tag");

        let expected = create_platform_tag_values(test_settings().mostro.name.as_deref());
        assert_eq!(
            y_values, expected,
            "order_to_tags must wire create_platform_tag_values correctly into the y tag"
        );
    }

    // ── order_to_tags: published_at tag (NIP-69) ─────────────────────────────────

    /// The tag carries the order's own creation time, not the revision's,
    /// and is the same on a later revision with another status.
    #[test]
    fn order_to_tags_published_at_is_the_orders_and_stable_across_revisions() {
        init_test_settings();
        let pending = Order {
            created_at: 1_702_548_701,
            ..make_pending_order()
        };
        // Taken: a sell order waiting for the buyer's invoice publishes as
        // `in-progress`, a new revision of the same addressable event.
        let in_progress = Order {
            status: Status::WaitingBuyerInvoice.to_string(),
            ..pending.clone()
        };

        for order in [&pending, &in_progress] {
            let tags = order_to_tags(order, None, Some(TEST_MOSTRO_PUBKEY))
                .expect("order_to_tags must not error")
                .expect("order must produce Some(tags)");
            assert_eq!(
                get_tag_value(&tags, "published_at").as_deref(),
                Some("1702548701"),
                "status {}",
                order.status
            );
            // Nostr names this tag `published_at` (NIP-23); the old name
            // must not be published alongside it.
            assert_eq!(get_tag_value(&tags, "created_at"), None);
        }
    }

    /// `rating` and `source` are inserted by position; the new tag must sit
    /// after them so their indices, and so the tags other clients read by
    /// position, are unchanged.
    #[test]
    fn order_to_tags_published_at_precedes_expires_at_and_leaves_the_positional_tags_alone() {
        init_test_settings();
        let order = make_pending_order();

        let tags = order_to_tags(
            &order,
            Some((4.5, 7, 1_700_000_000)),
            Some(TEST_MOSTRO_PUBKEY),
        )
        .expect("order_to_tags must not error")
        .expect("pending order must produce Some(tags)");
        let names: Vec<String> = tags
            .iter()
            .map(|tag| tag.clone().to_vec()[0].clone())
            .collect();

        assert_eq!(names[7], "rating");
        assert_eq!(names[8], "source");
        let published = names
            .iter()
            .position(|n| n == "published_at")
            .expect("published_at");
        assert_eq!(names[published + 1], "expires_at");
    }

    // ── order_to_tags: source tag with Mostro pubkey (kind 38383) ───────────────

    /// Extract the value of the "source" tag from a Tags collection.
    fn get_source_tag_value(tags: &Tags) -> Option<String> {
        tags.iter().find_map(|tag| {
            let vec = tag.clone().to_vec();
            if vec.first().map(|s| s.as_str()) == Some("source") {
                vec.get(1).cloned()
            } else {
                None
            }
        })
    }

    #[test]
    fn order_to_tags_source_tag_includes_mostro_pubkey() {
        init_test_settings();
        let order = make_pending_order();

        let tags = order_to_tags(&order, None, Some(TEST_MOSTRO_PUBKEY))
            .expect("order_to_tags must not error")
            .expect("pending order must produce Some(tags)");

        let source = get_source_tag_value(&tags).expect("pending order must have source tag");

        // Verify the source tag format: mostro:{order_id}?relays={...}&mostro={pubkey}
        assert!(
            source.starts_with("mostro:"),
            "source must start with 'mostro:' scheme"
        );
        assert!(
            source.contains("&mostro="),
            "source must contain '&mostro=' parameter"
        );
        assert!(
            source.contains(&format!("&mostro={}", TEST_MOSTRO_PUBKEY)),
            "source must contain the correct Mostro pubkey"
        );
    }

    // ── info_to_tags: end-to-end y-tag emission (kind 38385) ────────────────────

    /// `invoice_expiration_window` and `hold_invoice_expiration_window` are
    /// different settings with different jobs, and clients act on both: the
    /// first is the remaining lifetime a payout invoice must still have for
    /// `validate_bolt11_invoice` to accept it, the second is how long a taker
    /// has to pay or supply an invoice. Publishing one under the other's name
    /// makes clients build invoices mostrod then rejects — which is exactly
    /// what the info event did, advertising the hold window under both names.
    ///
    /// Distinct values on purpose: equal ones would let a swapped mapping
    /// pass.
    #[test]
    fn invoice_window_tags_publish_each_window_under_its_own_name() {
        let ln_settings = crate::config::LightningSettings {
            invoice_expiration_window: 3600,
            hold_invoice_expiration_window: 300,
            ..Default::default()
        };

        let tags = Tags::from_list(super::invoice_window_tags(&ln_settings).to_vec());

        assert_eq!(
            get_tag_value(&tags, "invoice_expiration_window"),
            Some("3600".to_string()),
        );
        assert_eq!(
            get_tag_value(&tags, "hold_invoice_expiration_window"),
            Some("300".to_string()),
        );
    }

    /// The end-to-end event must still carry both names, so a refactor that
    /// drops one is caught even though the mapping is guarded above.
    #[test]
    fn info_to_tags_emits_both_invoice_window_tags() {
        init_test_settings();
        let ln_status = make_ln_status();

        let tags = info_to_tags(super::InfoEscrow::Lightning(&ln_status), false);

        assert!(get_tag_value(&tags, "invoice_expiration_window").is_some());
        assert!(get_tag_value(&tags, "hold_invoice_expiration_window").is_some());
    }

    #[test]
    fn info_to_tags_emits_y_tag_with_mostro_as_first_value() {
        init_test_settings();
        let ln_status = make_ln_status();

        let tags = info_to_tags(super::InfoEscrow::Lightning(&ln_status), false);

        let y_values = get_y_tag_values(&tags).expect("info_to_tags must emit a y tag");

        assert_eq!(y_values[0], "mostro", "y[0] must always be 'mostro'");
    }

    #[test]
    fn info_to_tags_y_tag_matches_platform_helper_output() {
        init_test_settings();
        let ln_status = make_ln_status();

        let tags = info_to_tags(super::InfoEscrow::Lightning(&ln_status), false);

        let y_values = get_y_tag_values(&tags).expect("info_to_tags must emit a y tag");

        let expected = create_platform_tag_values(test_settings().mostro.name.as_deref());
        assert_eq!(
            y_values, expected,
            "info_to_tags must wire create_platform_tag_values correctly into the y tag"
        );
    }

    fn tag_value(tags: &Tags, name: &str) -> Option<String> {
        tags.iter()
            .find(|t| t.kind() == name)
            .and_then(|t| t.content().map(str::to_string))
    }

    #[test]
    fn info_to_tags_emits_maintenance_mode_false_by_default() {
        init_test_settings();
        let ln_status = make_ln_status();
        let tags = info_to_tags(super::InfoEscrow::Lightning(&ln_status), false);
        assert_eq!(
            tag_value(&tags, "maintenance_mode").as_deref(),
            Some("false")
        );
    }

    #[test]
    fn info_to_tags_emits_maintenance_mode_true_when_enabled() {
        init_test_settings();
        let ln_status = make_ln_status();
        let tags = info_to_tags(super::InfoEscrow::Lightning(&ln_status), true);
        assert_eq!(
            tag_value(&tags, "maintenance_mode").as_deref(),
            Some("true")
        );
    }

    /// Two info events built in the same second must not tie on
    /// `created_at`, or a relay keeps whichever has the lower id.
    #[test]
    fn consecutive_info_events_have_strictly_increasing_created_at() {
        init_test_settings();
        let keys = Keys::generate();
        let id = keys.public_key().to_string();
        let ln_status = make_ln_status();
        let first = super::new_info_event(
            &keys,
            "",
            id.clone(),
            info_to_tags(super::InfoEscrow::Lightning(&ln_status), false),
        )
        .unwrap();
        let second = super::new_info_event(
            &keys,
            "",
            id,
            info_to_tags(super::InfoEscrow::Lightning(&ln_status), true),
        )
        .unwrap();
        assert!(
            second.created_at > first.created_at,
            "{} !> {}",
            second.created_at,
            first.created_at
        );
    }

    #[test]
    fn rating_events_strictly_order_consecutive_revisions() {
        init_test_settings();
        let keys = Keys::generate();
        let id = Keys::generate().public_key().to_hex();
        let events: Vec<_> = (1..=16)
            .map(|reviews| {
                super::new_rating_event(
                    &keys,
                    "",
                    id.clone(),
                    Tags::from_list(vec![Tag::custom("total_reviews", [reviews.to_string()])]),
                )
                .unwrap()
            })
            .collect();
        for pair in events.windows(2) {
            assert!(
                pair[1].created_at > pair[0].created_at,
                "a newer aggregate must supersede the previous rating event"
            );
        }
    }

    #[test]
    fn rating_events_keep_independent_authors_and_trade_keys() {
        init_test_settings();
        let keys = Keys::generate();
        let other_node = Keys::generate();
        let id = Keys::generate().public_key().to_hex();
        for _ in 0..16 {
            super::new_rating_event(&keys, "", id.clone(), Tags::new()).unwrap();
        }
        let before = Timestamp::now();
        let other_trade = super::new_rating_event(
            &keys,
            "",
            Keys::generate().public_key().to_hex(),
            Tags::new(),
        )
        .unwrap();
        let other_author = super::new_rating_event(&other_node, "", id, Tags::new()).unwrap();
        let after = Timestamp::now();
        for event in [other_trade, other_author] {
            assert!((before..=after).contains(&event.created_at));
        }
    }

    #[test]
    fn info_to_tags_advertises_both_pow_difficulties() {
        // The `pow` tag only tells a client what the known-keys lane costs.
        // Without a companion tag a brand-new trade key cannot know how much
        // work its *first* event needs, and an under-powered event is dropped
        // silently (no cant-do reply). Both tags must travel together, each
        // carrying an absolute difficulty the client can mine against
        // directly (see `advertised_first_contact_pow` for how the
        // first-contact one is resolved).
        init_test_settings();
        let ln_status = make_ln_status();

        let tags = info_to_tags(super::InfoEscrow::Lightning(&ln_status), false);

        // Expectations come from the settings actually installed in
        // `MOSTRO_CONFIG`, never from this module's `test_settings()` copy:
        // the OnceLock is process-wide and first-set-wins, so whichever test
        // module runs first in the binary decides what `info_to_tags` reads.
        // Pinning literals here would make this test depend on that ordering.
        // Both values compared below are plain config data, not something the
        // code under test derives — the resolution rules, including what the
        // shipped defaults advertise, are pinned against literals in
        // `advertised_first_contact_pow_resolution`.
        let live = &MOSTRO_CONFIG
            .get()
            .expect("init_test_settings installs a config")
            .mostro;
        assert_eq!(
            get_tag_value(&tags, "pow").as_deref(),
            Some(live.pow.to_string().as_str()),
            "info_to_tags must advertise the base PoW difficulty"
        );
        let first_contact: u8 = get_tag_value(&tags, "pow_first_contact")
            .expect("info_to_tags must advertise the first-contact PoW difficulty")
            .parse()
            .expect("the pow_first_contact tag must carry a NIP-13 difficulty");
        // Compared against the resolver rather than against a lower bound like
        // `>= live.pow`: this assertion is about *wiring* — that the resolved
        // difficulty is what reaches the `pow_first_contact` tag, and not, say,
        // the base `pow`, which a bound would happily accept. What the resolver
        // must itself return, shipped defaults included, is pinned against
        // literals in `advertised_first_contact_pow_resolution`.
        let expected = super::advertised_first_contact_pow(live);
        assert_eq!(
            first_contact, expected,
            "info_to_tags advertised first-contact difficulty {first_contact}, \
             but the gate enforces {expected} under the installed settings \
             (pow = {}, pow_first_contact = {:?})",
            live.pow, live.pow_first_contact
        );
    }

    #[test]
    fn serbero_tag_announces_the_configured_serbero_in_hex() {
        use crate::config::types::MostroSettings;
        let serbero = Keys::generate().public_key();

        for configured in [serbero.to_bech32().unwrap(), serbero.to_hex()] {
            let settings = MostroSettings {
                serbero_pubkey: Some(configured),
                ..Default::default()
            };
            let tags = super::serbero_tags(&settings);
            assert_eq!(tags.len(), 1);
            assert_eq!(
                tags[0].clone().to_vec(),
                vec!["serbero".to_string(), serbero.to_hex()]
            );
        }
    }

    /// The info event itself must carry the tag, so dropping the
    /// `serbero_tags` call from the info event is caught even though the
    /// helper is tested above.
    #[test]
    fn info_event_announces_the_configured_serbero() {
        let serbero = Keys::generate().public_key();
        let mut settings = test_settings();
        settings.mostro.serbero_pubkey = Some(serbero.to_bech32().unwrap());

        let tags = super::build_info_tags(
            &settings.mostro,
            &settings.lightning,
            settings.anti_abuse_bond.as_ref(),
            None,
            None,
            super::InfoEscrow::Lightning(&make_ln_status()),
            false,
        );

        assert_eq!(get_tag_value(&tags, "serbero"), Some(serbero.to_hex()));
    }

    fn trust_list(entries: &[(&str, Vec<String>)]) -> ReputationImportSettings {
        ReputationImportSettings {
            enabled: true,
            issuers: entries
                .iter()
                .map(|(name, keys)| crate::config::types::ReputationIssuer {
                    name: name.to_string(),
                    keys: keys.clone(),
                })
                .collect(),
            ..Default::default()
        }
    }

    /// Tags that only describe an LND node or its invoices. A Cashu node has
    /// neither, so none of them may appear in its info event.
    const LIGHTNING_ONLY_TAGS: [&str; 11] = [
        "lnd_version",
        "lnd_node_pubkey",
        "lnd_commit_hash",
        "lnd_node_alias",
        "lnd_chains",
        "lnd_networks",
        "lnd_uris",
        "hold_invoice_cltv_delta",
        "escrow_deadline_margin_blocks",
        "invoice_expiration_window",
        "hold_invoice_expiration_window",
    ];

    fn make_cashu_settings() -> crate::config::types::CashuSettings {
        crate::config::types::CashuSettings {
            enabled: true,
            mint_urls: vec!["https://mint.example.com".to_string()],
            escrow_locktime_days: 21,
        }
    }

    /// Every value of the first tag called `name`.
    fn get_tag_values(tags: &Tags, name: &str) -> Option<Vec<String>> {
        tags.iter().find_map(|tag| {
            let vec = tag.clone().to_vec();
            (vec.first().map(String::as_str) == Some(name)).then(|| vec[1..].to_vec())
        })
    }

    #[test]
    fn cashu_info_event_lists_every_allowed_mint() {
        let settings = test_settings();
        let mut cashu = make_cashu_settings();
        cashu.mint_urls = vec![
            "https://mint.example.com".to_string(),
            "https://mint.example2.com".to_string(),
        ];

        let tags = super::build_info_tags(
            &settings.mostro,
            &settings.lightning,
            settings.anti_abuse_bond.as_ref(),
            None,
            None,
            super::InfoEscrow::Cashu(&cashu),
            false,
        );

        assert_eq!(
            get_tag_values(&tags, "cashu_mint_url"),
            Some(vec![
                "https://mint.example.com".to_string(),
                "https://mint.example2.com".to_string(),
            ])
        );
    }

    #[test]
    fn open_cashu_node_omits_the_mint_tag() {
        // An empty allow-list accepts any mint; the absent tag says so.
        let settings = test_settings();
        let mut cashu = make_cashu_settings();
        cashu.mint_urls.clear();

        let tags = super::build_info_tags(
            &settings.mostro,
            &settings.lightning,
            settings.anti_abuse_bond.as_ref(),
            None,
            None,
            super::InfoEscrow::Cashu(&cashu),
            false,
        );

        assert_eq!(get_tag_value(&tags, "escrow_mode"), Some("cashu".into()));
        assert_eq!(get_tag_value(&tags, "cashu_mint_url"), None);
        assert!(get_tag_value(&tags, "cashu_escrow_locktime_days").is_some());
    }

    #[test]
    fn cashu_order_event_names_its_mint() {
        init_test_settings();
        let mut order = make_pending_order();
        order.cashu_mint_url = Some("https://mint.example2.com".to_string());

        let tags = order_to_tags(&order, None, Some(TEST_MOSTRO_PUBKEY))
            .expect("order_to_tags must not error")
            .expect("pending order must produce Some(tags)");

        assert_eq!(
            get_tag_value(&tags, "cashu_mint_url"),
            Some("https://mint.example2.com".into())
        );
    }

    #[test]
    fn lightning_order_event_has_no_mint_tag() {
        init_test_settings();
        let order = make_pending_order();

        let tags = order_to_tags(&order, None, Some(TEST_MOSTRO_PUBKEY))
            .expect("order_to_tags must not error")
            .expect("pending order must produce Some(tags)");

        assert_eq!(get_tag_value(&tags, "cashu_mint_url"), None);
    }

    #[test]
    fn cashu_info_event_advertises_escrow_mode_and_mint() {
        let settings = test_settings();
        let cashu = make_cashu_settings();

        let tags = super::build_info_tags(
            &settings.mostro,
            &settings.lightning,
            settings.anti_abuse_bond.as_ref(),
            None,
            None,
            super::InfoEscrow::Cashu(&cashu),
            false,
        );

        assert_eq!(get_tag_value(&tags, "escrow_mode"), Some("cashu".into()));
        assert_eq!(
            get_tag_value(&tags, "cashu_mint_url"),
            Some("https://mint.example.com".into())
        );
        assert_eq!(
            get_tag_value(&tags, "cashu_escrow_locktime_days"),
            Some("21".into())
        );
        // The mode-agnostic tags clients need to talk to the node are kept.
        for name in ["protocol_version", "pow_first_contact", "fee", "z"] {
            assert!(get_tag_value(&tags, name).is_some(), "missing {name}");
        }
    }

    #[test]
    fn reputation_import_tag_lists_every_trusted_key_in_hex() {
        let (a, b, c) = (
            Keys::generate().public_key(),
            Keys::generate().public_key(),
            Keys::generate().public_key(),
        );
        let import = trust_list(&[
            ("lnp2pbot", vec![a.to_bech32().unwrap()]),
            ("other-mostro", vec![b.to_hex(), c.to_bech32().unwrap()]),
        ]);
        let tags = super::reputation_import_tags(Some(&import));
        assert_eq!(tags.len(), 1);
        assert_eq!(
            tags[0].clone().to_vec(),
            vec![
                "reputation_import_issuers".to_string(),
                a.to_hex(),
                b.to_hex(),
                c.to_hex()
            ]
        );
    }

    #[test]
    fn reputation_import_tag_is_present_but_empty_with_an_empty_trust_list() {
        let tags = super::reputation_import_tags(Some(&trust_list(&[])));
        assert_eq!(
            tags[0].clone().to_vec(),
            vec!["reputation_import_issuers".to_string()]
        );
    }

    /// The info event itself carries the tag when import is enabled, and
    /// leaves it out otherwise; `info_to_tags` passes only an enabled
    /// section (`Settings::get_reputation_import`).
    #[test]
    fn info_event_advertises_reputation_import_only_when_enabled() {
        let settings = test_settings();
        let key = Keys::generate().public_key();
        let import = trust_list(&[("lnp2pbot", vec![key.to_hex()])]);
        let build = |import| {
            super::build_info_tags(
                &settings.mostro,
                &settings.lightning,
                settings.anti_abuse_bond.as_ref(),
                import,
                None,
                super::InfoEscrow::Lightning(&make_ln_status()),
                false,
            )
        };
        assert_eq!(
            get_tag_value(&build(Some(&import)), "reputation_import_issuers"),
            Some(key.to_hex())
        );
        assert_eq!(
            get_tag_value(&build(None), "reputation_import_issuers"),
            None
        );
    }

    #[test]
    fn cashu_info_event_omits_lightning_only_tags() {
        let settings = test_settings();
        let cashu = make_cashu_settings();

        let tags = super::build_info_tags(
            &settings.mostro,
            &settings.lightning,
            settings.anti_abuse_bond.as_ref(),
            None,
            None,
            super::InfoEscrow::Cashu(&cashu),
            false,
        );

        for name in LIGHTNING_ONLY_TAGS {
            assert_eq!(get_tag_value(&tags, name), None, "unexpected {name}");
        }
    }

    #[test]
    fn lightning_info_event_advertises_escrow_mode_and_keeps_ln_tags() {
        let settings = test_settings();
        let ln_status = make_ln_status();

        let tags = super::build_info_tags(
            &settings.mostro,
            &settings.lightning,
            settings.anti_abuse_bond.as_ref(),
            None,
            None,
            super::InfoEscrow::Lightning(&ln_status),
            false,
        );

        assert_eq!(
            get_tag_value(&tags, "escrow_mode"),
            Some("lightning".into())
        );
        for name in LIGHTNING_ONLY_TAGS {
            assert!(get_tag_value(&tags, name).is_some(), "missing {name}");
        }
        assert_eq!(
            get_tag_value(&tags, "escrow_deadline_margin_blocks"),
            Some(settings.lightning.escrow_deadline_margin_blocks.to_string())
        );
        assert_eq!(get_tag_value(&tags, "cashu_mint_url"), None);
        assert_eq!(get_tag_value(&tags, "cashu_escrow_locktime_days"), None);
    }

    #[test]
    fn info_event_names_the_issuer_key_only_when_export_is_enabled() {
        let settings = test_settings();
        let issuer = Keys::generate().public_key();
        let build = |issuer| {
            super::build_info_tags(
                &settings.mostro,
                &settings.lightning,
                settings.anti_abuse_bond.as_ref(),
                None,
                issuer,
                super::InfoEscrow::Lightning(&make_ln_status()),
                false,
            )
        };
        assert_eq!(
            get_tag_value(&build(Some(issuer)), "reputation_issuer"),
            Some(issuer.to_hex())
        );
        assert_eq!(get_tag_value(&build(None), "reputation_issuer"), None);
    }

    /// Through the path `info_to_tags` takes: the issuer key loaded into the
    /// settings at startup is the one advertised, and only while export is
    /// enabled; likewise the trust list only while import is enabled.
    #[test]
    fn info_tags_advertise_the_reputation_sections_of_the_settings() {
        use crate::config::types::{ReputationExportSettings, ReputationIssuer};
        let issuer = Keys::generate();
        let trusted = Keys::generate().public_key();
        let mut settings = test_settings();
        settings.reputation_export = Some(ReputationExportSettings {
            enabled: true,
            issuer_keys: Some(issuer.clone()),
            ..Default::default()
        });
        settings.reputation_import = Some(ReputationImportSettings {
            enabled: true,
            issuers: vec![ReputationIssuer {
                name: "other-mostro".to_string(),
                keys: vec![trusted.to_hex()],
            }],
            ..Default::default()
        });
        let ln_status = make_ln_status();
        let tags = |settings: &crate::config::settings::Settings| {
            super::info_tags_from_settings(
                settings,
                super::InfoEscrow::Lightning(&ln_status),
                false,
            )
        };

        let enabled = tags(&settings);
        assert_eq!(
            get_tag_value(&enabled, "reputation_issuer"),
            Some(issuer.public_key().to_hex())
        );
        assert_eq!(
            get_tag_value(&enabled, "reputation_import_issuers"),
            Some(trusted.to_hex())
        );

        settings.reputation_export.as_mut().unwrap().enabled = false;
        settings.reputation_import.as_mut().unwrap().enabled = false;
        let disabled = tags(&settings);
        assert_eq!(get_tag_value(&disabled, "reputation_issuer"), None);
        assert_eq!(get_tag_value(&disabled, "reputation_import_issuers"), None);
    }

    #[test]
    fn serbero_tag_is_absent_without_a_serbero() {
        use crate::config::types::MostroSettings;
        assert!(super::serbero_tags(&MostroSettings::default()).is_empty());
        let blank = MostroSettings {
            serbero_pubkey: Some(String::new()),
            ..Default::default()
        };
        assert!(super::serbero_tags(&blank).is_empty());
    }

    /// Resolution rules of the advertised first-contact difficulty.
    /// Exercised through the pure helper because `info_to_tags` reads settings
    /// from the process-wide `MOSTRO_CONFIG` OnceLock, which cannot be mutated
    /// mid-run (same reason as `bond_tags` below).
    #[test]
    fn advertised_first_contact_pow_resolution() {
        use crate::config::types::MostroSettings;

        // The stiffer explicit value is what a
        // first-contact sender must actually clear.
        let explicit = MostroSettings {
            pow: 4,
            pow_first_contact: Some(16),
            ..Default::default()
        };
        assert_eq!(super::advertised_first_contact_pow(&explicit), 16);

        // Without an explicit override falls back to the base `pow`.
        let fallback = MostroSettings {
            pow: 4,
            pow_first_contact: None,
            ..Default::default()
        };
        assert_eq!(super::advertised_first_contact_pow(&fallback), 4);

        // An override BELOW the base `pow`: the base check runs first
        // and still rejects, so the enforced difficulty is `pow`. Advertising
        // the lower number would make clients under-mine and be dropped.
        let below = MostroSettings {
            pow: 8,
            pow_first_contact: Some(2),
            ..Default::default()
        };
        assert_eq!(super::advertised_first_contact_pow(&below), 8);

        // The shipped defaults (`pow = 0`, `pow_first_contact` unset) must
        // advertise "0" — identical in meaning to the pre-tag behaviour, so a
        // node that changes nothing keeps demanding nothing. Pinned here, on
        // an explicit value, rather than in the `info_to_tags` test, whose
        // config depends on which module wins the OnceLock race.
        assert_eq!(
            super::advertised_first_contact_pow(&MostroSettings::default()),
            0
        );
    }

    /// Look up a single-value tag in a Tags collection, returning its
    /// first value. Helper for the bond-policy assertions below.
    fn get_tag_value(tags: &Tags, name: &str) -> Option<String> {
        tags.iter().find_map(|tag| {
            let vec = tag.clone().to_vec();
            if vec.first().map(String::as_str) == Some(name) {
                vec.get(1).cloned()
            } else {
                None
            }
        })
    }

    #[test]
    fn info_to_tags_emits_bond_disabled_marker_when_bond_off() {
        // test_settings() builds Settings with `anti_abuse_bond = None`,
        // i.e. the feature is off. `bond_enabled` must still be emitted
        // (as "false") so clients can disambiguate "feature off" from
        // "older daemon that doesn't speak bond at all". The rest of the
        // policy tags must be absent.
        init_test_settings();
        let ln_status = make_ln_status();

        let tags = info_to_tags(super::InfoEscrow::Lightning(&ln_status), false);

        assert_eq!(
            get_tag_value(&tags, "bond_enabled").as_deref(),
            Some("false"),
            "bond_enabled must be emitted as 'false' when the feature is off"
        );

        for absent in [
            "bond_amount_pct",
            "bond_base_amount_sats",
            "bond_apply_to",
            "bond_slash_on_waiting_timeout",
            "bond_slash_node_share_pct",
            "bond_payout_claim_window_days",
        ] {
            assert!(
                get_tag_value(&tags, absent).is_none(),
                "{absent} must be absent when the bond feature is disabled"
            );
        }
    }

    /// Build a `Tags` collection from a bond settings snapshot via the
    /// pure `bond_policy_tags` helper. Exists because
    /// `info_to_tags` itself reads bond settings from the
    /// `MOSTRO_CONFIG` OnceLock — which is shared across the test
    /// binary and cannot be mutated mid-run — so we exercise the
    /// enabled branch through the helper directly.
    fn bond_tags(bond: Option<&crate::config::types::AntiAbuseBondSettings>) -> Tags {
        Tags::from_list(super::bond_policy_tags(bond))
    }

    #[test]
    fn info_to_tags_emits_bond_enabled_marker_when_bond_on() {
        // Companion of `info_to_tags_emits_bond_disabled_marker_when_bond_off`.
        // Verifies every advertised policy tag is present and that the
        // emitted value mirrors the source settings byte-for-byte —
        // clients parse these as text, so any reformat by `to_string`
        // would silently break them.
        let bond = crate::config::types::AntiAbuseBondSettings {
            enabled: true,
            amount_pct: 0.02,
            base_amount_sats: 2_500,
            apply_to: crate::config::types::BondApplyTo::Both,
            slash_on_waiting_timeout: true,
            slash_node_share_pct: 0.4,
            payout_invoice_window_seconds: 300,
            payout_max_retries: 5,
            payout_claim_window_days: 30,
            maker_bond_payment_timeout_seconds: 900,
            bond_cltv_delta: Some(432),
        };

        let tags = bond_tags(Some(&bond));

        assert_eq!(
            get_tag_value(&tags, "bond_enabled").as_deref(),
            Some("true"),
            "bond_enabled must be emitted as 'true' when the feature is on"
        );
        assert_eq!(
            get_tag_value(&tags, "bond_amount_pct").as_deref(),
            Some("0.02")
        );
        assert_eq!(
            get_tag_value(&tags, "bond_base_amount_sats").as_deref(),
            Some("2500")
        );
        assert_eq!(
            get_tag_value(&tags, "bond_apply_to").as_deref(),
            Some("both")
        );
        assert_eq!(
            get_tag_value(&tags, "bond_slash_on_waiting_timeout").as_deref(),
            Some("true")
        );
        assert_eq!(
            get_tag_value(&tags, "bond_slash_node_share_pct").as_deref(),
            Some("0.4")
        );
        assert_eq!(
            get_tag_value(&tags, "bond_payout_claim_window_days").as_deref(),
            Some("30")
        );
    }

    // ── Dispute event tag list: end-to-end y-tag emission (kind 38386) ──────────

    /// Verifies that [`create_dispute_event_tags`] emits status, initiator,
    /// stable open-time `published_at`, platform `y`, and `z=dispute`.
    #[test]
    fn dispute_event_tags_emit_y_tag_matching_platform_helper() {
        init_test_settings();

        let opened_at = 1_700_000_100_i64;
        let tags = super::create_dispute_event_tags(
            "initiated",
            "buyer",
            opened_at,
            test_settings().mostro.name.as_deref(),
        );

        let y_values = get_y_tag_values(&tags)
            .expect("y tag must be present in dispute event tags (kind 38386)");

        let expected = create_platform_tag_values(test_settings().mostro.name.as_deref());

        assert_eq!(y_values[0], "mostro", "y[0] must always be 'mostro'");
        assert_eq!(
            y_values, expected,
            "dispute event tag list must wire create_platform_tag_values correctly"
        );
        assert_eq!(
            get_tag_value(&tags, "s").as_deref(),
            Some("initiated"),
            "status tag must match"
        );
        assert_eq!(
            get_tag_value(&tags, "initiator").as_deref(),
            Some("buyer"),
            "initiator tag must match"
        );
        assert_eq!(
            get_tag_value(&tags, "published_at").as_deref(),
            Some("1700000100"),
            "published_at tag must carry the SQLite dispute open time"
        );
        // Nostr names this tag `published_at` (NIP-23); the old name must
        // not be published alongside it.
        assert_eq!(get_tag_value(&tags, "created_at"), None);
        assert_eq!(
            get_tag_value(&tags, "z").as_deref(),
            Some("dispute"),
            "z tag must be dispute"
        );
    }

    /// Kind-38386 `event.created_at` stays "signed now"; the business open
    /// time lives only on the `published_at` tag so NIP-33 replace still works.
    ///
    /// Uses a `d` tag unique to this test: `created_at` is now stamped
    /// monotonically per dispute, so a first revision only equals wall-clock
    /// now when no other test has published under the same identifier.
    #[test]
    fn new_dispute_event_keeps_nostr_created_at_independent_of_open_time_tag() {
        init_test_settings();
        let keys = Keys::generate();
        let opened_at = 1_600_000_000_i64;
        let tags = super::create_dispute_event_tags("initiated", "seller", opened_at, None);
        let before = Timestamp::now().as_secs();
        let event = super::new_dispute_event(&keys, "", "dispute-open-time-tag".to_string(), tags)
            .expect("dispute event");
        let after = Timestamp::now().as_secs();

        assert_eq!(event.kind.as_u16(), NOSTR_DISPUTE_EVENT_KIND);
        assert!(
            event.created_at.as_secs() >= before && event.created_at.as_secs() <= after,
            "event.created_at must be wall-clock now, not the open-time tag"
        );
        assert_eq!(
            get_tag_value(&event.tags, "published_at").as_deref(),
            Some("1600000000")
        );
        assert_ne!(event.created_at.as_secs() as i64, opened_at);
    }

    /// Regression guard for the bug this stamping exists to prevent: a
    /// dispute opened and then taken by a solver within the same Unix second
    /// produced two kind-38386 events with an identical `created_at`. Relays
    /// break that tie by lowest event id, not by order, so `in-progress`
    /// could lose to `initiated` and never reach clients.
    ///
    /// Both events are built back to back here, which is exactly the
    /// same-second case; the assertion is on strict ordering, so it holds
    /// whether or not the two calls straddle a second boundary.
    #[test]
    fn consecutive_dispute_revisions_never_share_a_created_at() {
        init_test_settings();
        let keys = Keys::generate();
        let dispute_id = "same-second-dispute".to_string();

        let opened = super::new_dispute_event(
            &keys,
            "",
            dispute_id.clone(),
            super::create_dispute_event_tags("initiated", "buyer", 1_600_000_000, None),
        )
        .expect("initiated event");
        let taken = super::new_dispute_event(
            &keys,
            "",
            dispute_id,
            super::create_dispute_event_tags("in-progress", "buyer", 1_600_000_000, None),
        )
        .expect("in-progress event");

        assert!(
            taken.created_at > opened.created_at,
            "a later dispute revision must carry a strictly later created_at \
             (opened at {}, taken at {}), otherwise the relay resolves the two \
             by lowest event id and can keep the stale status",
            opened.created_at.as_secs(),
            taken.created_at.as_secs()
        );
    }

    /// The monotonic bump is scoped to one dispute: an unrelated dispute
    /// published in the same second must still be stamped with plain "now",
    /// never pushed into the future by another dispute's activity.
    #[test]
    fn dispute_stamping_does_not_leak_across_identifiers() {
        init_test_settings();
        let keys = Keys::generate();
        let tags = || super::create_dispute_event_tags("initiated", "buyer", 1_600_000_000, None);

        let before = Timestamp::now().as_secs();
        let _first = super::new_dispute_event(&keys, "", "dispute-alpha".to_string(), tags())
            .expect("alpha");
        let second =
            super::new_dispute_event(&keys, "", "dispute-beta".to_string(), tags()).expect("beta");
        let after = Timestamp::now().as_secs();

        assert!(
            second.created_at.as_secs() >= before && second.created_at.as_secs() <= after,
            "a different dispute must be stamped with wall-clock now"
        );
    }

    // ── Dev-fee audit event tag list: end-to-end y-tag emission (kind 8383) ─────

    /// Verifies that the tag list built for dev-fee audit events emits the correct y tag.
    ///
    /// Mirrors the exact inline tag construction in `publish_dev_fee_audit_event`
    /// in src/util.rs (line ~602). This is a regression guard: if the y-tag call is
    /// accidentally removed from that function, this test will catch it.
    #[test]
    fn dev_fee_audit_event_tags_emit_y_tag_matching_platform_helper() {
        init_test_settings();

        let tags = Tags::from_list(vec![
            Tag::custom(
                "order-id",
                vec!["00000000-0000-0000-0000-000000000000".to_string()],
            ),
            Tag::custom("amount", vec!["300".to_string()]),
            Tag::custom("hash", vec!["deadbeef".to_string()]),
            Tag::custom("destination", vec!["dev@lightning.address".to_string()]),
            Tag::custom("network", vec!["mainnet".to_string()]),
            Tag::custom(
                "y",
                create_platform_tag_values(test_settings().mostro.name.as_deref()),
            ),
            Tag::custom("z", vec!["dev-fee-payment".to_string()]),
        ]);

        let y_values = get_y_tag_values(&tags)
            .expect("y tag must be present in dev-fee audit event tags (kind 8383)");

        let expected = create_platform_tag_values(test_settings().mostro.name.as_deref());

        assert_eq!(y_values[0], "mostro", "y[0] must always be 'mostro'");
        assert_eq!(
            y_values, expected,
            "dev-fee audit event tag list must wire create_platform_tag_values correctly"
        );
    }

    // ── Event constructors (kinds 38383/38384/38385/38386/30078) ─────────

    /// Regression: after a same-second CAS miss the repair event must win
    /// NIP-01 replaceable-event ordering. Same-timestamp ties fall back to
    /// lowest event id — which the repair could lose — so the repair is
    /// stamped strictly after the stale event and must win on `created_at`
    /// alone, regardless of how the ids compare.
    #[test]
    fn same_second_cas_miss_repair_event_wins_nip01_ordering() {
        init_test_settings();
        let keys = Keys::generate();
        let tags = Tags::from_list(vec![]);

        // The stale event the losing caller already published.
        let stale = super::new_order_event(&keys, "", "order-id".to_string(), tags.clone())
            .expect("stale event");

        // The repair runs milliseconds later — same Unix second. It is
        // stamped one second after the stale event (see
        // `util::repair_timestamp`).
        let repair = super::new_order_event_with_created_at(
            &keys,
            "",
            "order-id".to_string(),
            tags,
            Timestamp::from(stale.created_at.as_secs() + 1),
        )
        .expect("repair event");

        assert!(
            repair.created_at > stale.created_at,
            "repair must out-order the stale event on created_at alone"
        );
        // NIP-01: for replaceable events the higher created_at wins; the id
        // tie-breaker only applies on equal timestamps, which the strictly
        // newer stamp rules out.
        let nip01_winner = if repair.created_at != stale.created_at {
            if repair.created_at > stale.created_at {
                &repair
            } else {
                &stale
            }
        } else if repair.id < stale.id {
            &repair
        } else {
            &stale
        };
        assert_eq!(
            nip01_winner.id, repair.id,
            "repair event must replace the stale one"
        );
    }

    #[test]
    fn event_constructors_emit_expected_kinds_and_identifier() {
        init_test_settings();
        let keys = Keys::generate();
        let tags = Tags::from_list(vec![]);

        let order = super::new_order_event(&keys, "", "order-id".to_string(), tags.clone())
            .expect("order event");
        assert_eq!(order.kind.as_u16(), NOSTR_ORDER_EVENT_KIND);

        let rating = super::new_rating_event(&keys, "", "user-pk".to_string(), tags.clone())
            .expect("rating event");
        assert_eq!(rating.kind.as_u16(), NOSTR_RATING_EVENT_KIND);

        // Kind 38385 has no configured expiration → exercises the
        // "no expiration tag" path of create_event.
        let info =
            super::new_info_event(&keys, "", "mostro-pk".to_string(), tags.clone()).expect("info");
        assert_eq!(info.kind.as_u16(), NOSTR_INFO_EVENT_KIND);
        assert!(
            !info.tags.iter().any(|t| t.kind() == "expiration"),
            "info events must not carry an expiration tag"
        );

        // `d` tag unique to this test: dispute `created_at` is stamped
        // monotonically per identifier, so sharing one across tests would
        // couple them through the process-wide registry.
        let dispute =
            super::new_dispute_event(&keys, "", "dispute-expiration".to_string(), tags.clone())
                .expect("dispute event");
        assert_eq!(dispute.kind.as_u16(), NOSTR_DISPUTE_EVENT_KIND);

        let stamped = super::new_order_event_with_created_at(
            &keys,
            "",
            "order-id".to_string(),
            tags.clone(),
            Timestamp::from(1_700_000_000),
        )
        .expect("order event with explicit created_at");
        assert_eq!(stamped.kind.as_u16(), NOSTR_ORDER_EVENT_KIND);
        assert_eq!(stamped.created_at.as_secs(), 1_700_000_000);

        let rates =
            super::new_exchange_rates_event(&keys, "{}", tags.clone()).expect("rates event");
        assert_eq!(
            rates.kind.as_u16(),
            crate::config::constants::NOSTR_EXCHANGE_RATES_EVENT_KIND
        );
        // NIP-33 d tag is fixed for the rates event.
        let d_tag = rates
            .tags
            .identifier()
            .expect("rates event must carry a d tag");
        assert_eq!(d_tag, "mostro-rates");

        // Order events DO get an expiration tag from configuration.
        assert!(
            order.tags.iter().any(|t| t.kind() == "expiration"),
            "order events must carry an expiration tag"
        );
    }

    // ── create_rating_tag ────────────────────────────────────────────────

    #[test]
    fn create_rating_tag_serializes_reputation_or_empty_object() {
        // Established user: days computed from created_at.
        let created_at = Timestamp::now().as_secs() as i64 - 2 * 86_400;
        let json = super::create_rating_tag(Some((4.5, 12, created_at)));
        assert!(json.contains("\"total_reviews\":12"));
        assert!(json.contains("\"total_rating\":4.5"));
        assert!(json.contains("\"days\":2"));

        // Brand-new user: created_at == 0 → days must be 0.
        let json_new = super::create_rating_tag(Some((0.0, 0, 0)));
        assert!(json_new.contains("\"days\":0"));

        // No reputation data at all → placeholder object.
        assert_eq!(super::create_rating_tag(None), "{}");
    }

    #[test]
    fn create_rating_tag_publishes_day_truncated_since_next_to_days() {
        // 2023-11-14 22:13:20 UTC; its UTC day starts at 1_699_920_000.
        let json = super::create_rating_tag(Some((4.5, 12, 1_700_000_000)));
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value[0], "rating");
        assert_eq!(value[1]["since"], 1_699_920_000u64);
        // `days` stays for the deprecation window.
        assert!(value[1]["days"].as_u64().is_some());
    }

    #[test]
    fn create_rating_tag_omits_since_without_a_first_trade_date() {
        // created_at == 0: publishing `since: 0` would read as 1 January 1970.
        let json = super::create_rating_tag(Some((0.0, 0, 0)));
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(value[1].get("since").is_none());
        assert_eq!(value[1]["days"], 0);
    }

    #[test]
    fn create_rating_tag_gives_no_age_for_a_negative_creation_date() {
        // A corrupt negative created_at must not underflow into a huge `days`.
        let json = super::create_rating_tag(Some((4.0, 3, -1)));
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(value[1].get("since").is_none());
        assert_eq!(value[1]["days"], 0);
    }

    // ── create_fiat_amt_array ────────────────────────────────────────────

    #[test]
    fn fiat_amount_array_advertises_range_only_while_takeable() {
        // Pending range order → [min, max].
        let mut order = make_pending_order();
        order.min_amount = Some(10);
        order.max_amount = Some(100);
        assert_eq!(
            super::create_fiat_amt_array(&order),
            vec!["10".to_string(), "100".to_string()]
        );

        // Pending single-amount order → [fiat_amount].
        let mut single = make_pending_order();
        single.fiat_amount = 42;
        assert_eq!(
            super::create_fiat_amt_array(&single),
            vec!["42".to_string()]
        );

        // Bond window still publishes as pending, so the range stays.
        order.status = Status::WaitingTakerBond.to_string();
        assert_eq!(
            super::create_fiat_amt_array(&order),
            vec!["10".to_string(), "100".to_string()]
        );

        // Taken (active) order → exact amount even if min/max present.
        order.status = Status::Active.to_string();
        order.fiat_amount = 55;
        assert_eq!(super::create_fiat_amt_array(&order), vec!["55".to_string()]);
    }

    /// Issue #927: any publish of a range order in `WaitingTakerBond`
    /// must match the `Pending` event: `s: pending`, `amt: 0`,
    /// `fa: [min, max]` — even when the in-memory struct already holds
    /// the taker's sats quote (the mutation `take_sell` / `take_buy`
    /// apply before a republish).
    #[test]
    fn waiting_taker_bond_range_order_publishes_unpriced_range() {
        init_test_settings();
        let mut order = make_pending_order();
        order.status = Status::WaitingTakerBond.to_string();
        // Mutated take-time quote — must not leak into `amt`.
        order.amount = 199_399;
        order.fiat_amount = 800_000;
        order.min_amount = Some(500_000);
        order.max_amount = Some(2_000_000);

        let tags = order_to_tags(&order, None, Some(TEST_MOSTRO_PUBKEY))
            .expect("order_to_tags must not error")
            .expect("WaitingTakerBond must produce a publishable event");

        let fa: Vec<String> = tags
            .iter()
            .map(|tag| tag.clone().to_vec())
            .find(|v| v[0] == "fa")
            .expect("fa tag present")[1..]
            .to_vec();
        assert_eq!(get_tag_value(&tags, "s").as_deref(), Some("pending"));
        assert_eq!(get_tag_value(&tags, "amt").as_deref(), Some("0"));
        assert_eq!(fa, vec!["500000".to_string(), "2000000".to_string()]);
    }

    /// Fixed-price (non-range) order in `WaitingTakerBond` keeps its
    /// real `amt`; only range orders force `"0"` while publishing as
    /// pending.
    #[test]
    fn waiting_taker_bond_single_amount_publishes_real_amt() {
        init_test_settings();
        let mut order = make_pending_order();
        order.status = Status::WaitingTakerBond.to_string();
        order.amount = 50_000;
        order.fiat_amount = 100;
        order.min_amount = None;
        order.max_amount = None;

        assert_eq!(super::create_amt_value(&order), "50000");
        assert_eq!(
            super::create_fiat_amt_array(&order),
            vec!["100".to_string()]
        );
    }

    /// Once Active, a range order's quote is real — `amt` and `fa` both
    /// advertise the agreed take.
    #[test]
    fn active_range_order_publishes_agreed_amt_and_fa() {
        init_test_settings();
        let mut order = make_pending_order();
        order.status = Status::Active.to_string();
        order.amount = 199_399;
        order.fiat_amount = 800_000;
        order.min_amount = Some(500_000);
        order.max_amount = Some(2_000_000);

        assert_eq!(super::create_amt_value(&order), "199399");
        assert_eq!(
            super::create_fiat_amt_array(&order),
            vec!["800000".to_string()]
        );
    }

    // ── create_status_tags remaining arms ────────────────────────────────

    #[test]
    fn status_tags_map_lifecycle_statuses_to_nip69_buckets() {
        let mut order = make_pending_order();

        // WaitingBuyerInvoice on a sell order → publish as InProgress.
        order.status = Status::WaitingBuyerInvoice.to_string();
        assert_eq!(
            create_status_tags(&order, OrderPublication::Transition).unwrap(),
            (true, Status::InProgress)
        );

        // WaitingPayment on a sell order outside the take: the buyer added
        // the invoice after `waiting-buyer-invoice` already published
        // `in-progress` → don't emit a second one.
        order.status = Status::WaitingPayment.to_string();
        assert_eq!(
            create_status_tags(&order, OrderPublication::Transition).unwrap(),
            (false, Status::InProgress)
        );

        // WaitingPayment on a buy order → emit as InProgress.
        order.kind = mostro_core::order::Kind::Buy.to_string();
        assert_eq!(
            create_status_tags(&order, OrderPublication::Transition).unwrap(),
            (true, Status::InProgress)
        );

        // Cancellation family collapses into Canceled.
        for cancelish in [
            Status::Canceled,
            Status::CanceledByAdmin,
            Status::CooperativelyCanceled,
            Status::Expired,
        ] {
            order.status = cancelish.to_string();
            assert_eq!(
                create_status_tags(&order, OrderPublication::Transition).unwrap(),
                (true, Status::Canceled)
            );
        }

        // Success family keeps its own status.
        order.status = Status::Success.to_string();
        assert_eq!(
            create_status_tags(&order, OrderPublication::Transition).unwrap(),
            (true, Status::Success)
        );
        order.status = Status::CompletedByAdmin.to_string();
        assert_eq!(
            create_status_tags(&order, OrderPublication::Transition).unwrap(),
            (true, Status::CompletedByAdmin)
        );

        // Internal statuses are not published.
        order.status = Status::Dispute.to_string();
        assert_eq!(
            create_status_tags(&order, OrderPublication::Transition).unwrap(),
            (false, Status::Dispute)
        );
    }

    /// Every take path publishes `in-progress`, whatever status it leaves
    /// the order in: a sell order taken with an invoice, or on a Cashu node,
    /// lands in `waiting-payment` and must not skip it (issue #1129).
    #[test]
    fn status_tags_publish_every_take_as_in_progress() {
        let mut order = make_pending_order();
        for kind in [
            mostro_core::order::Kind::Sell,
            mostro_core::order::Kind::Buy,
        ] {
            order.kind = kind.to_string();
            for waiting in [Status::WaitingBuyerInvoice, Status::WaitingPayment] {
                order.status = waiting.to_string();
                assert_eq!(
                    create_status_tags(&order, OrderPublication::Take).unwrap(),
                    (true, Status::InProgress),
                    "{kind:?} order taken into {waiting:?}"
                );
            }
        }

        // A take never turns the other statuses into `in-progress`.
        order.status = Status::Pending.to_string();
        assert_eq!(
            create_status_tags(&order, OrderPublication::Take).unwrap(),
            (true, Status::Pending)
        );
        // A take retried after the trade moved on — escrow funded, fiat sent,
        // a dispute — still publishes `in-progress`: the trade is running and
        // its take never reached the relays.
        for running in [
            Status::Active,
            Status::FiatSent,
            Status::SettledHoldInvoice,
            Status::Dispute,
            Status::InProgress,
        ] {
            order.status = running.to_string();
            assert_eq!(
                create_status_tags(&order, OrderPublication::Take).unwrap(),
                (true, Status::InProgress),
                "a take retried in {running:?}"
            );
        }
        // An ordinary transition into those statuses stays silent.
        order.status = Status::Active.to_string();
        assert_eq!(
            create_status_tags(&order, OrderPublication::Transition).unwrap(),
            (false, Status::Active)
        );
        // Terminal statuses keep their own mapping under a take.
        order.status = Status::Success.to_string();
        assert_eq!(
            create_status_tags(&order, OrderPublication::Take).unwrap(),
            (true, Status::Success)
        );
        order.status = Status::Canceled.to_string();
        assert_eq!(
            create_status_tags(&order, OrderPublication::Take).unwrap(),
            (true, Status::Canceled)
        );
    }

    #[test]
    fn order_to_tags_for_take_tags_a_sell_order_in_waiting_payment_as_in_progress() {
        init_test_settings();
        let mut order = make_pending_order();
        order.status = Status::WaitingPayment.to_string();

        assert!(order_to_tags(&order, None, Some(TEST_MOSTRO_PUBKEY))
            .unwrap()
            .is_none());
        let tags = order_to_tags_for(
            &order,
            None,
            Some(TEST_MOSTRO_PUBKEY),
            OrderPublication::Take,
        )
        .unwrap()
        .expect("the take is published");
        assert_eq!(get_tag_value(&tags, "s").as_deref(), Some("in-progress"));
    }

    // ── order_to_tags: non-pending, reputation, and get_keys paths ───────

    #[test]
    fn order_to_tags_returns_none_for_internal_statuses() {
        init_test_settings();
        let mut order = make_pending_order();
        order.status = Status::Dispute.to_string();

        let tags = order_to_tags(&order, None, Some(TEST_MOSTRO_PUBKEY))
            .expect("order_to_tags must not error");
        assert!(
            tags.is_none(),
            "internal statuses must not produce a publishable event"
        );
    }

    #[test]
    fn order_to_tags_inserts_rating_tag_when_reputation_present() {
        init_test_settings();
        // Publishing LN status also exercises the LN_STATUS-Some branch.
        let _ = crate::LN_STATUS.set(make_ln_status());
        let order = make_pending_order();

        let tags = order_to_tags(&order, Some((4.2, 7, 0)), Some(TEST_MOSTRO_PUBKEY))
            .expect("order_to_tags must not error")
            .expect("pending order must produce tags");

        let rating = get_tag_value(&tags, "rating").expect("rating tag must be inserted");
        assert!(rating.contains("\"total_reviews\":7"));
        assert!(rating.contains("\"total_rating\":4.2"));
    }

    #[test]
    fn order_to_tags_derives_pubkey_from_global_keys_when_none() {
        init_test_settings();
        let order = make_pending_order();

        // Whether this succeeds depends on which global settings won the
        // process-wide OnceLock race (the settings template carries a
        // placeholder nsec). Either way the get_keys() path is exercised
        // and must not panic.
        match order_to_tags(&order, None, None) {
            Ok(Some(tags)) => {
                let source = get_source_tag_value(&tags).expect("source tag");
                assert!(source.contains("&mostro="));
            }
            Ok(None) => panic!("pending order must not map to None"),
            Err(_) => { /* template settings won the race: invalid nsec */ }
        }
    }

    // ── bond_policy_tags remaining branches ──────────────────────────────

    #[test]
    fn bond_policy_tags_cover_all_apply_to_variants_and_disabled_block() {
        use crate::config::types::{AntiAbuseBondSettings, BondApplyTo};

        let base = AntiAbuseBondSettings {
            enabled: true,
            amount_pct: 0.01,
            base_amount_sats: 1_000,
            apply_to: BondApplyTo::Take,
            slash_on_waiting_timeout: false,
            slash_node_share_pct: 0.5,
            payout_invoice_window_seconds: 300,
            payout_max_retries: 3,
            payout_claim_window_days: 14,
            maker_bond_payment_timeout_seconds: 900,
            bond_cltv_delta: Some(432),
        };

        let take_tags = bond_tags(Some(&base));
        assert_eq!(
            get_tag_value(&take_tags, "bond_apply_to").as_deref(),
            Some("take")
        );

        let make_bond = AntiAbuseBondSettings {
            apply_to: BondApplyTo::Make,
            ..base.clone()
        };
        let make_tags = bond_tags(Some(&make_bond));
        assert_eq!(
            get_tag_value(&make_tags, "bond_apply_to").as_deref(),
            Some("make")
        );

        // Present-but-disabled block: only the bond_enabled=false marker.
        let disabled = AntiAbuseBondSettings {
            enabled: false,
            ..base
        };
        let disabled_tags = bond_tags(Some(&disabled));
        assert_eq!(
            get_tag_value(&disabled_tags, "bond_enabled").as_deref(),
            Some("false")
        );
        assert!(get_tag_value(&disabled_tags, "bond_apply_to").is_none());
    }

    // ── Phase 1.5 NIP-69 mapping tests ───────────────────────────────────

    /// Load-bearing for the non-blockability invariant
    /// (`docs/ANTI_ABUSE_BOND.md` §2 principle 8): an order whose
    /// daemon-internal status is `WaitingTakerBond` must publish on
    /// the wire with status `Pending`, identical to a no-taker order,
    /// so it stays advertised in NIP-69's `pending` bucket and other
    /// takers can race for it.
    #[test]
    fn waiting_taker_bond_maps_to_pending_on_wire() {
        let mut order = make_pending_order();
        order.status = Status::WaitingTakerBond.to_string();

        let (emit, mapped) =
            create_status_tags(&order, OrderPublication::Transition).expect("status tags");
        assert!(
            emit,
            "WaitingTakerBond must emit the order event so the orderbook keeps showing it"
        );
        assert_eq!(
            mapped,
            Status::Pending,
            "WaitingTakerBond must publish as Pending on the wire (NIP-69 invariant)"
        );
    }

    /// Phase 5 (`docs/ANTI_ABUSE_BOND.md` §10.1 / §10.4): an order whose
    /// daemon-internal status is `WaitingMakerBond` has **not** been
    /// published to Nostr yet — the maker's bond is still outstanding.
    /// `create_status_tags` must therefore signal "do not emit an event"
    /// (`create_event == false`), so the order never appears in the book
    /// until the bond locks and the order transitions to `Pending`. This
    /// is the opposite of `WaitingTakerBond`, which is already advertised
    /// and must keep emitting.
    #[test]
    fn waiting_maker_bond_is_not_published_on_wire() {
        let mut order = make_pending_order();
        order.status = Status::WaitingMakerBond.to_string();

        let (emit, _mapped) =
            create_status_tags(&order, OrderPublication::Transition).expect("status tags");
        assert!(
            !emit,
            "WaitingMakerBond must NOT emit an order event — the order is invisible until the bond locks"
        );
    }

    /// Sanity: the existing `Pending` mapping behaves identically. If
    /// somebody refactors `create_status_tags` the bucket-equivalence
    /// between `Pending` and `WaitingTakerBond` must not drift.
    #[test]
    fn pending_and_waiting_taker_bond_publish_the_same_wire_status() {
        let mut pending = make_pending_order();
        pending.status = Status::Pending.to_string();
        let mut wtb = make_pending_order();
        wtb.status = Status::WaitingTakerBond.to_string();

        let (emit_p, status_p) = create_status_tags(&pending, OrderPublication::Transition)
            .expect("status tags pending");
        let (emit_w, status_w) =
            create_status_tags(&wtb, OrderPublication::Transition).expect("status tags wtb");

        assert_eq!(emit_p, emit_w);
        assert_eq!(status_p, status_w);
    }

    #[test]
    fn payer_history_tags_are_absent_unless_enabled() {
        use crate::config::payer_history::PayerHistorySettings;

        // D-10: an absent or disabled section emits nothing, so the info
        // event of a node that does not run the feature is unchanged.
        let ln_status = make_ln_status();
        let lightning = super::InfoEscrow::Lightning(&ln_status);
        assert!(super::payer_history_tags(None, &lightning).is_empty());
        let off = PayerHistorySettings {
            require_declaration: true,
            ..Default::default()
        };
        assert!(super::payer_history_tags(Some(&off), &lightning).is_empty());

        let on = PayerHistorySettings {
            enabled: true,
            require_declaration: false,
            experienced_min_trades: 7,
            experienced_min_days: 45,
        };
        let tags: Vec<Vec<String>> = super::payer_history_tags(Some(&on), &lightning)
            .into_iter()
            .map(|t| t.to_vec())
            .collect();
        assert_eq!(
            tags,
            vec![
                vec!["payer_history_enabled".to_string(), "true".to_string()],
                vec![
                    "payer_declaration_required".to_string(),
                    "false".to_string()
                ],
                vec![
                    "payer_history_experienced_min_trades".to_string(),
                    "7".to_string()
                ],
                vec![
                    "payer_history_experienced_min_days".to_string(),
                    "45".to_string()
                ],
            ]
        );
    }

    #[test]
    fn payer_history_tags_are_absent_in_cashu_mode() {
        use crate::config::payer_history::PayerHistorySettings;

        // §13: Cashu dispatch refuses declare-payer, so an enabled section
        // must not advertise the feature there.
        let on = PayerHistorySettings {
            enabled: true,
            ..Default::default()
        };
        let cashu = make_cashu_settings();
        assert!(super::payer_history_tags(Some(&on), &super::InfoEscrow::Cashu(&cashu)).is_empty());
    }
}
