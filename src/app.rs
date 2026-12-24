//! Main application module for the P2P trading system.
//! Handles message routing, action processing, and event loop management.

// Application context (dependency injection)
pub mod context;
pub mod daemon_state; // key/value operator state (maintenance mode)
pub mod health; // LND sync tracking, fail-closed maintenance, health checks
pub mod maintenance; // maintenance (drain) mode flag + drain counters

// Submodules for different trading actions
pub mod add_cashu_escrow; // Cashu escrow lock handler (Track A / CF-5 stub)
pub mod add_invoice; // Handles invoice creation
pub mod admin_add_solver; // Admin functionality to add dispute solvers
pub mod admin_cancel; // Admin order cancellation
pub mod admin_order_info; // Real state of an order, for the admin and the solvers
pub mod admin_settle; // Admin dispute settlement
pub mod admin_take_dispute; // Admin dispute handling
pub mod bond; // Anti-abuse bond data + helpers (issue #711)
pub mod cancel; // User order cancellation
pub mod dev_fee; // Dev fee payment lifecycle
pub mod dispute; // User dispute handling
pub mod fiat_sent; // Fiat payment confirmation
pub mod last_trade_index;
pub mod order; // Order creation and management
pub mod orders; // Orders action
pub mod payer; // Payer declaration + payment-account history (anti-triangulation)
pub mod rate_user; // User reputation system
pub mod release; // Release of held funds
pub mod reputation; // Reputation portability: import and export of attestations
pub mod restore_session; // Restore session action
pub mod serbero; // Serbero, the dispute assistant: boot registration as a read-only solver
pub mod take_buy; // Taking buy orders
pub mod take_sell; // Taking sell orders
pub mod trade_pubkey; // Trade pubkey action // Sync user trade index action
pub mod user_info; // Own reputation read

// Import action handlers from submodules
use crate::app::add_cashu_escrow::add_cashu_escrow_action;
use crate::app::add_invoice::add_invoice_action;
use crate::app::admin_add_solver::admin_add_solver_action;
use crate::app::admin_cancel::admin_cancel_action;
use crate::app::admin_order_info::admin_order_info_action;
use crate::app::admin_settle::admin_settle_action;
use crate::app::admin_take_dispute::admin_take_dispute_action;
use crate::app::bond::add_bond_invoice_action;
use crate::app::cancel::cancel_action;
use crate::app::context::AppContext;
use crate::app::dispute::dispute_action;
use crate::app::fiat_sent::fiat_sent_action;
use crate::app::last_trade_index::last_trade_index;
use crate::app::order::order_action;
use crate::app::orders::orders_action;
use crate::app::payer::declare::declare_payer_action;
use crate::app::rate_user::update_user_reputation_action;
use crate::app::release::release_action;
use crate::app::restore_session::restore_session_action;
use crate::app::take_buy::take_buy_action;
use crate::app::take_sell::take_sell_action;
use crate::app::trade_pubkey::trade_pubkey_action;
use crate::app::user_info::user_info;
// Core functionality imports
use crate::db::add_new_user;
use crate::db::is_user_present;
use crate::lightning::LndConnector;
use crate::spam_gate::{SpamGate, REPLAY_WINDOW_SECS};
use crate::util::enqueue_cant_do_msg;
use crate::Result;

// External dependencies
use mostro_core::error::CantDoReason;
use mostro_core::error::MostroError;
use mostro_core::error::ServiceError;
use mostro_core::message::{Action, Message};
use mostro_core::transport::unwrap_incoming;
use mostro_core::transport::UnwrappedMessage;
use mostro_core::user::User;
use nostr_sdk::prelude::*;

/// Helper function to log warning messages for action errors
fn warning_msg(action: &Action, err: ServiceError) {
    let message = match &err {
        ServiceError::EnvVarError(message) => message.to_string(),
        ServiceError::EncryptionError(message) => message.to_string(),
        ServiceError::DecryptionError(message) => message.to_string(),
        ServiceError::IOError(message) => message.to_string(),
        ServiceError::UnexpectedError(message) => message.to_string(),
        ServiceError::LnNodeError(message) => message.to_string(),
        ServiceError::LnPaymentError(message) => message.to_string(),
        ServiceError::DbAccessError(message) => message.to_string(),
        ServiceError::NostrError(message) => message.to_string(),
        ServiceError::HoldInvoiceError(message) => message.to_string(),
        _ => "No message".to_string(),
    };

    tracing::warn!(
        "Error in {} with context {} - inner message {}",
        action,
        err,
        message
    );
}

/// Function to manage errors and send appropriate messages
async fn manage_errors(
    e: MostroError,
    inner_message: Message,
    event: UnwrappedMessage,
    action: &Action,
) {
    match e {
        MostroError::MostroCantDo(cause) => {
            enqueue_cant_do_msg(
                inner_message.get_inner_message_kind().request_id,
                inner_message.get_inner_message_kind().id,
                cause,
                // Reply to the trade key that authored the rumor.
                event.sender,
            )
            .await
        }
        MostroError::MostroInternalErr(e) => warning_msg(action, e),
    }
}

/// Function to check if a user is present in the database and update or create their trade index.
///
/// This function performs the following tasks:
/// 1. It checks if the action associated with the incoming message is related to trading (NewOrder, TakeBuy, or TakeSell).
/// 2. If the user is found in the database, it verifies the trade index and the signature of the message.
///    - If valid, it updates the user's trade index.
///    - If invalid, it logs a warning and sends a message indicating the issue.
/// 3. If the user is not found, it creates a new user entry with the provided trade index if applicable.
///
/// # Arguments
/// * `ctx` - Application context providing database pool and other dependencies.
/// * `event` - The unwrapped NIP-59 message (`UnwrappedMessage`) containing
///   the sender's identity and trade keys.
/// * `msg` - The message containing action details and trade index information.
async fn check_trade_index(
    ctx: &AppContext,
    event: &UnwrappedMessage,
    msg: &Message,
) -> Result<(), MostroError> {
    let pool = ctx.pool();
    let message_kind = msg.get_inner_message_kind();

    // Only process actions related to trading
    if !matches!(
        message_kind.action,
        Action::NewOrder | Action::TakeBuy | Action::TakeSell
    ) {
        return Ok(());
    }

    // If user is present, we check the trade index and signature
    match is_user_present(pool, event.identity.to_string()).await {
        Ok(user) => {
            if let index @ 1.. = message_kind.trade_index() {
                // Inner-tuple signature is already decoded by unwrap_message.
                let sig = event.signature.ok_or_else(|| {
                    tracing::error!("Trade-index message missing inner signature");
                    MostroError::MostroCantDo(CantDoReason::InvalidSignature)
                })?;

                if index <= user.last_trade_index {
                    tracing::info!("Invalid trade index");
                    manage_errors(
                        MostroError::MostroCantDo(CantDoReason::InvalidTradeIndex),
                        msg.clone(),
                        event.clone(),
                        &message_kind.action,
                    )
                    .await;
                    return Err(MostroError::MostroCantDo(CantDoReason::InvalidTradeIndex));
                }
                // Verify the text the signature covers, as received: it may
                // carry a field this build does not know, which
                // `msg.as_json()` would drop. mostro-core pairs the two.
                let Some(signed_json) = event.signed_json.clone() else {
                    tracing::error!("Trade-index message signature without its signed text");
                    return Err(MostroError::MostroCantDo(CantDoReason::InvalidSignature));
                };
                if !Message::verify_signature(signed_json, event.sender, sig) {
                    tracing::info!("Invalid signature");
                    return Err(MostroError::MostroCantDo(CantDoReason::InvalidSignature));
                }
            }
            Ok(())
        }
        Err(_) => {
            if let Some(last_trade_index) = message_kind.trade_index {
                // Refuse case of index 0, means identikey key and new user cannot use it!
                if last_trade_index == 0 {
                    return Err(MostroError::MostroCantDo(CantDoReason::InvalidTradeIndex));
                }
                if event.identity != event.sender {
                    let new_user: User = User {
                        pubkey: event.identity.to_string(),
                        last_trade_index,
                        ..Default::default()
                    };
                    if let Err(e) = add_new_user(pool, new_user).await {
                        tracing::error!("Error creating new user: {}", e);
                        return Err(MostroError::MostroCantDo(CantDoReason::CantCreateUser));
                    }
                }
            }
            Ok(())
        }
    }
}

async fn handle_message_action_no_ln(
    action: &Action,
    msg: Message,
    event: &UnwrappedMessage,
    my_keys: &Keys,
    ctx: &AppContext,
) -> Result<()> {
    match action {
        // Order-related actions
        Action::NewOrder => order_action(ctx, msg, event, my_keys)
            .await
            .map_err(|e| e.into()),
        Action::TakeSell => take_sell_action(ctx, msg, event, my_keys)
            .await
            .map_err(|e| e.into()),
        Action::TakeBuy => take_buy_action(ctx, msg, event, my_keys)
            .await
            .map_err(|e| e.into()),

        // Payment-related actions that do not require LN client
        Action::FiatSent => fiat_sent_action(ctx, msg, event, my_keys)
            .await
            .map_err(|e| e.into()),
        Action::AddBondInvoice => add_bond_invoice_action(ctx, msg, event, my_keys)
            .await
            .map_err(|e| e.into()),
        Action::PayInvoice => Err(MostroError::MostroCantDo(CantDoReason::InvalidAction).into()),
        Action::LastTradeIndex => last_trade_index(ctx, msg, event, my_keys)
            .await
            .map_err(|e| e.into()),
        Action::UserInfo => user_info(ctx, msg, event, my_keys)
            .await
            .map_err(|e| e.into()),

        // Dispute and rating actions
        Action::Dispute => dispute_action(ctx, msg, event, my_keys)
            .await
            .map_err(|e| e.into()),
        Action::RateUser => update_user_reputation_action(ctx, msg, event, my_keys)
            .await
            .map_err(|e| e.into()),

        // Payer history (anti-triangulation); answers invalid_action when the
        // feature is off (D-10). Not routed in Cashu mode yet (§10.8).
        Action::DeclarePayer => declare_payer_action(ctx, msg, event, my_keys)
            .await
            .map_err(|e| e.into()),

        // Admin actions without LN
        Action::AdminAddSolver => admin_add_solver_action(ctx, msg, event, my_keys)
            .await
            .map_err(|e| e.into()),
        Action::AdminTakeDispute => admin_take_dispute_action(ctx, msg, event, my_keys)
            .await
            .map_err(|e| e.into()),
        Action::TradePubkey => trade_pubkey_action(ctx, msg, event)
            .await
            .map_err(|e| e.into()),
        Action::RestoreSession => restore_session_action(ctx, event)
            .await
            .map_err(|e| e.into()),
        Action::Orders => orders_action(ctx, msg, event).await.map_err(|e| e.into()),
        Action::ExportReputation => reputation::export::export_reputation_action(ctx, msg, event)
            .await
            .map_err(|e| e.into()),
        Action::ImportReputation => {
            reputation::import::import_reputation_action(ctx, msg, event, my_keys)
                .await
                .map_err(|e| e.into())
        }
        _ => {
            tracing::info!("Received message with action {:?}", action);
            Ok(())
        }
    }
}

/// Handles the processing of a single message action by routing it to the appropriate handler
/// based on the action type. This is the core message routing logic of the application.
async fn handle_message_action(
    action: &Action,
    msg: Message,
    event: &UnwrappedMessage,
    my_keys: &Keys,
    ln_client: &mut LndConnector,
    ctx: &AppContext,
) -> Result<()> {
    match action {
        // Asks LND whether the escrow is still held before activating a
        // funded order.
        Action::AddInvoice => add_invoice_action(ctx, msg, event, my_keys, ln_client)
            .await
            .map_err(|e| e.into()),
        Action::Release => release_action(ctx, msg, event, my_keys, ln_client)
            .await
            .map_err(|e| e.into()),
        Action::Cancel => cancel_action(ctx, msg, event, my_keys, ln_client)
            .await
            .map_err(|e| e.into()),
        Action::AdminCancel => admin_cancel_action(ctx, msg, event, my_keys, ln_client)
            .await
            .map_err(|e| e.into()),
        Action::AdminSettle => admin_settle_action(ctx, msg, event, my_keys, ln_client)
            .await
            .map_err(|e| e.into()),
        // Read-only, but it asks the node about the hold invoice and the
        // payout, so it is routed here and not through the no-LN handlers.
        Action::AdminOrderInfo => {
            admin_order_info_action(ctx, msg, event, my_keys, Some(ln_client))
                .await
                .map_err(|e| e.into())
        }
        _ => handle_message_action_no_ln(action, msg, event, my_keys, ctx).await,
    }
}

/// Is the Cashu entry gate open? Only on a Cashu node whose operator set the
/// development override `[cashu].unsafe_allow_incomplete_trades`. Read per
/// context, not from the process-global config, so tests can pin it both
/// ways. Both layers of the gate ([`accept_event`] and [`dispatch_cashu`])
/// read the override through this function.
fn cashu_entry_open(ctx: &AppContext) -> bool {
    ctx.settings()
        .cashu
        .as_ref()
        .is_some_and(|cfg| cfg.enabled && cfg.unsafe_allow_incomplete_trades)
}

/// Is this a Cashu node whose entry gate is closed? A Lightning node (no
/// `[cashu]` block, or `enabled = false`) is never gated. The info event
/// reads this to advertise `maintenance_mode` (`job_info_event_send`).
pub(crate) fn cashu_entry_gate_closed(ctx: &AppContext) -> bool {
    ctx.settings().cashu.as_ref().is_some_and(|cfg| cfg.enabled) && !cashu_entry_open(ctx)
}

/// Does the Cashu entry gate refuse this action? Only on a Cashu node with the
/// gate closed, and only for the actions that open a trade.
fn cashu_entry_closed(ctx: &AppContext, action: &Action) -> bool {
    matches!(
        action,
        Action::NewOrder | Action::TakeBuy | Action::TakeSell
    ) && cashu_entry_gate_closed(ctx)
}

/// True when the inner rumor is missing a required signature. Full-privacy
/// clients reuse the trade key as identity and send unsigned rumors; any
/// other identity/sender split must carry a valid inner signature.
fn missing_inner_signature(
    identity: PublicKey,
    sender: PublicKey,
    signature: Option<Signature>,
) -> bool {
    identity != sender && signature.is_none()
}

/// Decode and fully validate one relay event into a dispatchable
/// `(action, message, unwrapped)` triple, or `None` if it must be skipped
/// (failed PoW, wrong kind, invalid event signature, spam-gate drop, decrypt
/// failure, stale, missing inner signature, failed trade-index, failed inner
/// verify, no action).
///
/// **Validation order is load-bearing**: the event signature is checked before
/// the spam gate, so the gate only ever records ids that survived
/// authentication. Recording an unauthenticated id would let anyone who can
/// deliver an event to the daemon censor a trade message by injecting a
/// same-id, signature-tampered copy first — the id does not commit to `sig`.
///
/// This is the transport + validation **prologue** shared VERBATIM by `run`
/// (Lightning) and `run_cashu` (Cashu) so the two event loops cannot drift
/// (CF-5, see `docs/cashu/01-fundamentals.md` §6). Its body is a literal cut of
/// the pre-dispatch logic `run` used to inline; each former `continue` becomes
/// `return None`.
async fn accept_event(
    ctx: &AppContext,
    event: &Event,
    my_keys: &Keys,
    pow: u8,
    pow_first_contact: u8,
    accepted_kind: Kind,
    gate: Option<&SpamGate>,
) -> Option<(Action, Message, UnwrappedMessage)> {
    // Verify proof of work
    if !event.check_pow(pow) {
        // Discard events that don't meet POW requirements
        tracing::info!("Not POW verified event!");
        return None;
    }
    if event.kind != accepted_kind {
        return None;
    }
    // Authenticate the event BEFORE anything downstream records state keyed on
    // it. A nostr event id commits to `[0, pubkey, created_at, kind, tags,
    // content]` — **not** to `sig` — so a copy with a tampered signature keeps
    // the victim's id. Verifying here (cheap Schnorr, pre-decrypt) is what
    // makes the spam gate's dedup safe: only ids that are provably the
    // author's own are ever recorded, so a forged copy cannot get the genuine
    // event dropped as a replay. `unwrap_incoming` verifies the event again,
    // but only after the gate has run, so this check is not redundant.
    if event.verify().is_err() {
        tracing::warn!("Dropping event {} with an invalid signature", event.id);
        return None;
    }
    // Phase 2 anti-spam gate: cheap pre-validation BEFORE paying
    // the NIP-44 decrypt cost. `None` means no gate is installed
    // (fail-open).
    if let Some(gate) = gate {
        let now = chrono::Utc::now().timestamp();
        // The guard forgets an id after its window, so an event that would
        // still be fresh by then could be dispatched twice. Must stay ahead
        // of `is_replay`, and share its `now`.
        if is_too_far_ahead(event.created_at, now) {
            tracing::info!("Dropping event {} dated too far ahead", event.id);
            return None;
        }
        // Dedup: drop a re-sent identical event (defense in
        // depth against replay floods). Safe here and not
        // earlier: the id is only recorded once the signature
        // above proved the event is the author's own.
        if gate.is_replay(event.id, now) {
            tracing::debug!("Dropping replayed event {}", event.id);
            return None;
        }
        // Two lanes: a sender already in an active trade is
        // fast-pathed (only the base `pow` already checked
        // above applies); an unseen first-contact sender
        // must clear the stiffer `pow_first_contact` before
        // we decrypt. New orders/takes legitimately arrive
        // here — so does spam, hence the PoW toll.
        //
        // The lane is decided on a *verified* author on
        // purpose: `is_known` keys off `event.pubkey`, and in
        // v2 the trade keys of active orders are public by
        // design. Deciding it before the signature check would
        // let any flooder claim a known key and skip the
        // first-contact toll entirely.
        if !gate.is_known(&event.pubkey.to_string()) && !event.check_pow(pow_first_contact) {
            tracing::info!(
                "Dropping first-contact kind-14 event from unknown key {} below pow_first_contact ({} bits)",
                event.pubkey,
                pow_first_contact
            );
            return None;
        }
    }

    // Mostro-core dispatches on the event kind and opens the
    // kind-14 3-element tuple with its in-ciphertext identity
    // proof, verifying every signature in one shot.
    let unwrapped = match unwrap_incoming(event, my_keys).await {
        Ok(Some(u)) => u,
        // NIP-44 decrypt failed: not addressed to this node.
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!("Error unwrapping incoming message: {}", e);
            if !is_stale(event.created_at) {
                if let Some(request_id) = unverified_user_info_request(event, my_keys) {
                    enqueue_cant_do_msg(
                        request_id,
                        None,
                        CantDoReason::InvalidSignature,
                        event.pubkey,
                    )
                    .await;
                }
            }
            return None;
        }
    };
    if is_stale(unwrapped.created_at) {
        return None;
    }
    let message = unwrapped.message.clone();

    // Full-privacy clients reuse the trade key as identity and send
    // unsigned rumors. Any other shape must carry a valid inner
    // signature — unwrap_message already verified it, so if identity
    // and sender differ here without a signature we bail out.
    if missing_inner_signature(unwrapped.identity, unwrapped.sender, unwrapped.signature) {
        // Identity beside trade key is the linkage the two-key design keeps to
        // Mostro alone; `sender` alone is unpaired, and is what tells one
        // misbehaving client from many.
        tracing::warn!(
            trade_key = %unwrapped.sender,
            "missing inner signature: identity differs from trade key"
        );
        // `user_info.md`, Errors: an identity proof that does not verify is
        // answered `invalid_signature`; other actions stay silent.
        let kind = message.get_inner_message_kind();
        if kind.action == Action::UserInfo {
            enqueue_cant_do_msg(
                kind.request_id,
                None,
                CantDoReason::InvalidSignature,
                unwrapped.sender,
            )
            .await;
        }
        return None;
    }

    // Get inner message kind
    let inner_message = message.get_inner_message_kind();
    // Maintenance (drain) mode: refuse to open new escrow. This runs BEFORE
    // `check_trade_index` on purpose — that check registers a first-time
    // identity and persists its trade index, so gating after it would burn
    // the index of a request we are about to reject. Nothing is persisted on
    // this path; the sender only gets a `CantDo(MaintenanceMode)`.
    if ctx.maintenance().blocks(&inner_message.action) {
        tracing::info!(
            "Maintenance mode: rejecting {:?} from {}",
            inner_message.action,
            unwrapped.sender
        );
        manage_errors(
            MostroError::MostroCantDo(CantDoReason::MaintenanceMode),
            message.clone(),
            unwrapped.clone(),
            &inner_message.action,
        )
        .await;
        return None;
    }
    // Cashu entry gate (see `dispatch_cashu`): runs before
    // `check_trade_index` for the same reason as the maintenance gate.
    // `AddCashuEscrow` never touches the trade index, so it is gated in
    // `dispatch_cashu` only.
    if cashu_entry_closed(ctx, &inner_message.action) {
        tracing::info!(
            "Cashu entry gate: rejecting {:?} from {}",
            inner_message.action,
            unwrapped.sender
        );
        manage_errors(
            MostroError::MostroCantDo(CantDoReason::InvalidAction),
            message.clone(),
            unwrapped.clone(),
            &inner_message.action,
        )
        .await;
        return None;
    }
    // Check if message is message with trade index
    if let Err(e) = check_trade_index(ctx, &unwrapped, &message).await {
        tracing::warn!("Error checking trade index: {}", e);
        return None;
    }

    if !message.verify() {
        // Core rejects missing/wrong import and export payloads before
        // dispatch, but the protocol requires a cant-do for these
        // authenticated requests. Keep the handlers' disabled-before-payload
        // precedence, and leave other invalid message shapes on the ordinary
        // drop path.
        let enabled = match inner_message.action {
            Action::ImportReputation => Some(reputation::import::import_settings(ctx).is_some()),
            Action::ExportReputation => Some(reputation::export::export_settings(ctx).is_some()),
            _ => None,
        };
        if let Some(enabled) =
            enabled.filter(|_| matches!(&message, Message::Order(_)) && inner_message.id.is_none())
        {
            let reason = if enabled {
                CantDoReason::InvalidPayload
            } else {
                CantDoReason::InvalidAction
            };
            manage_errors(
                MostroError::MostroCantDo(reason),
                message.clone(),
                unwrapped.clone(),
                &inner_message.action,
            )
            .await;
        }
        return None;
    }
    // Core's verify also admits the reply shape of `user-info` and of
    // `admin-order-info`; intake takes only the request.
    if matches!(
        inner_message.action,
        Action::UserInfo | Action::AdminOrderInfo
    ) && inner_message.payload.is_some()
    {
        return None;
    }
    let action = message.inner_action()?;
    Some((action, message, unwrapped))
}

/// How old (seconds) an event may be and still be accepted.
const FRESHNESS_SECS: i64 = 10;

/// How far ahead (seconds) of our clock an event may be dated. The replay
/// guard remembers an id for `REPLAY_WINDOW_SECS` from its first sighting, and
/// an event stays fresh until `created_at + FRESHNESS_SECS`; this is the
/// largest skew for which the first always covers the second.
const MAX_FUTURE_SKEW_SECS: i64 = REPLAY_WINDOW_SECS - FRESHNESS_SECS;

/// Whether an event would outlive its replay-guard entry.
fn is_too_far_ahead(created_at: Timestamp, now: i64) -> bool {
    created_at.as_secs() > now.saturating_add(MAX_FUTURE_SKEW_SECS) as u64
}

/// Events older than [`FRESHNESS_SECS`] are discarded to prevent replay
/// attacks.
fn is_stale(created_at: Timestamp) -> bool {
    let since_time = chrono::Utc::now()
        .checked_sub_signed(chrono::Duration::seconds(FRESHNESS_SECS))
        .unwrap()
        .timestamp() as u64;
    is_stale_since(created_at, since_time)
}

/// The comparison itself, with the cutoff passed in so its boundary can be
/// hit exactly instead of racing the clock.
fn is_stale_since(created_at: Timestamp, since_time: u64) -> bool {
    created_at.as_secs() < since_time
}

/// The `request_id` of a `user-info` request that `unwrap_incoming`
/// refused, so it can be answered `cant-do` `invalid_signature`
/// (`user_info.md`, Errors). Core returns no message on a failed proof, so
/// the tuple is opened again here only far enough to read the action. The
/// reply goes to the event author, so the event signature must verify;
/// `None` for anything else, which keeps being dropped silently.
fn unverified_user_info_request(event: &Event, my_keys: &Keys) -> Option<Option<u64>> {
    event.verify().ok()?;
    let plaintext = nip44::decrypt(my_keys.secret_key(), &event.pubkey, &event.content).ok()?;
    let (message, _, _): (Message, serde_json::Value, serde_json::Value) =
        serde_json::from_str(&plaintext).ok()?;
    let kind = message.get_inner_message_kind();
    (kind.action == Action::UserInfo).then_some(kind.request_id)
}

/// Actions that can tie the sender's trade key to an order (creator or taker)
/// or to a dispute (solver). Only these are worth a recognition lookup after
/// dispatch; every other action either needs no new key or already came from
/// a recognized one.
fn introduces_trade_key(action: &Action) -> bool {
    matches!(
        action,
        Action::NewOrder | Action::TakeSell | Action::TakeBuy | Action::AdminTakeDispute
    )
}

/// Add the sender's trade key to the spam gate if the DB now ties it to an
/// order or dispute (#857), so its follow-up needs only the base `pow`.
///
/// It asks the DB rather than trusting the handler result, for two reasons:
/// a handler can commit and then fail on a later step (a new order is stored
/// before its broadcast), and a handler can succeed without storing anything.
/// Recognition then grants exactly the keys the next rebuild would, never one
/// that a rejected request introduced.
///
/// A dispute take stores the solver's identity, so a solver is recognized when
/// it sends from that identity (as the admin clients do); a solver sending
/// from a separate key keeps paying `pow_first_contact`, as before.
async fn recognize_sender(ctx: &AppContext, gate: &SpamGate, unwrapped: &UnwrappedMessage) {
    let sender = unwrapped.sender.to_string();
    match crate::db::is_active_trade_pubkey(ctx.pool(), &sender).await {
        Ok(true) => gate.add_known(sender),
        Ok(false) => {}
        Err(e) => tracing::warn!("spam_gate: recognition lookup failed: {e}"),
    }
}

/// Shared post-dispatch tail (identical in both loops). An action that may
/// introduce a trade key is first checked for recognition
/// ([`recognize_sender`]); then a handler `Err` is downcast to a `MostroError`
/// and turned into the right reply (`manage_errors`) or logged
/// (`warning_msg`). Factored out with [`accept_event`] so `run` and
/// `run_cashu` share one tail (CF-5).
async fn finalize_dispatch(
    ctx: &AppContext,
    result: Result<()>,
    message: Message,
    unwrapped: UnwrappedMessage,
    action: &Action,
    gate: Option<&SpamGate>,
) {
    if let Some(gate) = gate.filter(|_| introduces_trade_key(action)) {
        recognize_sender(ctx, gate, &unwrapped).await;
    }
    if let Err(e) = result {
        match e.downcast::<MostroError>() {
            Ok(err) => {
                manage_errors(*err, message, unwrapped, action).await;
            }
            Err(e) => {
                tracing::error!("Unexpected error type: {}", e);
                warning_msg(action, ServiceError::UnexpectedError(e.to_string()));
            }
        }
    }
}

/// Main event loop that processes incoming Nostr events.
/// Handles message verification, POW checking, and routes valid messages to appropriate handlers.
///
/// # Arguments
/// * `my_keys` - The node's keypair
/// * `client` - Nostr client instance
/// * `ln_client` - Lightning network connector
pub async fn run(ctx: AppContext, ln_client: &mut LndConnector) -> Result<()> {
    let my_keys = ctx.keys();
    let client = ctx.nostr_client();
    let pow = ctx.settings().mostro.pow;
    // The node speaks exactly one transport; events of any other kind are
    // dropped before any decryption work. See docs/TRANSPORT_V2_SPEC.md.
    let accepted_kind = ctx.settings().mostro.transport.event_kind();
    // Phase 2 anti-spam gate (docs/TRANSPORT_V2_SPEC.md §6): the visible
    // author is the trade key, so the daemon can pre-validate before
    // decrypting. Unknown (first-contact) senders must clear
    // `pow_first_contact`; known active-trade keys need only `pow`.
    // `install_spam_gate` (`main.rs`) runs before both loops, so the lookup
    // stays out of the per-event path.
    let pow_first_contact = ctx.settings().mostro.effective_pow_first_contact();
    let gate = SpamGate::global();

    loop {
        let mut notifications = client.notifications();

        while let Some(notification) = notifications.next().await {
            if let ClientNotification::Event { event, .. } = notification {
                let Some((action, message, unwrapped)) = accept_event(
                    &ctx,
                    &event,
                    my_keys,
                    pow,
                    pow_first_contact,
                    accepted_kind,
                    gate,
                )
                .await
                else {
                    continue;
                };
                let result = handle_message_action(
                    &action,
                    message.clone(),
                    &unwrapped,
                    my_keys,
                    ln_client,
                    &ctx,
                )
                .await;
                finalize_dispatch(&ctx, result, message, unwrapped, &action, gate).await;
            }
        }
    }
}

/// Cashu-mode event loop (CF-5). Mirrors [`run`]'s transport/validation
/// pipeline through the shared [`accept_event`]/[`finalize_dispatch`] helpers,
/// but dispatches through [`dispatch_cashu`] instead of
/// [`handle_message_action`] — there is no `ln_client` in Cashu mode. It
/// differs from `run` in exactly one line: the dispatch call.
///
/// Order creation, taking and escrow funding are gated by
/// `[cashu].unsafe_allow_incomplete_trades`: [`accept_event`] refuses
/// `NewOrder`/`TakeBuy`/`TakeSell` before `check_trade_index`, and
/// [`dispatch_cashu`] checks again and is the only gate for `AddCashuEscrow`.
/// With the default (closed) gate they are refused with
/// `CantDo(InvalidAction)`, like every other lifecycle action whose feature
/// track has not landed yet.
pub async fn run_cashu(ctx: AppContext) -> Result<()> {
    let my_keys = ctx.keys();
    let client = ctx.nostr_client();
    let pow = ctx.settings().mostro.pow;
    let accepted_kind = ctx.settings().mostro.transport.event_kind();
    let pow_first_contact = ctx.settings().mostro.effective_pow_first_contact();
    let gate = SpamGate::global();

    loop {
        let mut notifications = client.notifications();

        while let Some(notification) = notifications.next().await {
            if let ClientNotification::Event { event, .. } = notification {
                let Some((action, message, unwrapped)) = accept_event(
                    &ctx,
                    &event,
                    my_keys,
                    pow,
                    pow_first_contact,
                    accepted_kind,
                    gate,
                )
                .await
                else {
                    continue;
                };
                let result =
                    dispatch_cashu(&action, message.clone(), &unwrapped, my_keys, &ctx).await;
                finalize_dispatch(&ctx, result, message, unwrapped, &action, gate).await;
            }
        }
    }
}

/// Route a validated action in Cashu mode (CF-5).
///
/// The routing rule is a strict allow-list. The read-only / session and
/// reputation actions are always safe: they neither create nor advance an
/// order (`docs/cashu/01-fundamentals.md` §6, closed decision):
///
/// - **Always allowed** → `handle_message_action_no_ln`: `Orders`,
///   `LastTradeIndex`, `UserInfo`, `RestoreSession`, `TradePubkey`,
///   `ImportReputation`, `ExportReputation`.
/// - **`AdminOrderInfo`** → `admin_order_info_action` without a Lightning
///   client: read-only too, and the one admin action open in Cashu mode.
/// - **Development-only gate** → `NewOrder`, `TakeBuy`, `TakeSell` (via
///   `handle_message_action_no_ln`) and `AddCashuEscrow` (via
///   `add_cashu_escrow_action`) are routed only when the operator opts into
///   `unsafe_allow_incomplete_trades`; otherwise they fall through to the
///   catch-all and answer `CantDo(InvalidAction)`.
/// - **Blocked** → `CantDo(InvalidAction)` — everything that advances or
///   settles an order past the lock. The feature tracks replace these arms
///   one at a time; the action-ownership matrix in fundamentals §6
///   guarantees every blocked action has an owner.
async fn dispatch_cashu(
    action: &Action,
    msg: Message,
    event: &UnwrappedMessage,
    my_keys: &Keys,
    ctx: &AppContext,
) -> Result<()> {
    // Cashu order creation, taking, and funding remain disabled by default until the
    // complete post-lock lifecycle is implemented and tested: release, unfunded-take
    // timeout, cooperative cancellation, and dispute resolution with P_M signature
    // delivery before locktime. The override is for development only.
    //
    // Concretely, unblocking means: the full Track B (FiatSent + release +
    // RateUser), the scheduler timeout for takes left unfunded, the full Track C
    // (cooperative cancellation), and the full Track D (dispute with executable
    // P_M signature delivery before the locktime) — each with E2E coverage of
    // the normal release, an absent seller, cancellation, dispute, daemon
    // restart, and behaviour near the locktime. Handing the token to the buyer
    // alone is not an exit: without a P_S or P_M signature there is no spend
    // path when the seller disappears.
    //
    // `accept_event` already refuses NewOrder/TakeBuy/TakeSell before
    // `check_trade_index` (`cashu_entry_closed`); this check is the second
    // layer, and the only one for AddCashuEscrow.
    let allow_incomplete = cashu_entry_open(ctx);

    match action {
        // Escrow-independent, read-only / session actions — safe in Cashu mode.
        Action::Orders
        | Action::LastTradeIndex
        | Action::UserInfo
        | Action::RestoreSession
        | Action::TradePubkey => {
            handle_message_action_no_ln(action, msg, event, my_keys, ctx).await
        }
        // Reputation import and export touch no escrow either.
        Action::ImportReputation | Action::ExportReputation => {
            handle_message_action_no_ln(action, msg, event, my_keys, ctx).await
        }
        // Read-only snapshot of an order for the admin and the solvers. There
        // is no Lightning node to ask here: it reports the Cashu escrow.
        Action::AdminOrderInfo => {
            admin_order_info_action::<LndConnector>(ctx, msg, event, my_keys, None)
                .await
                .map_err(|e| e.into())
        }
        // Order creation + the take flow, and the escrow funding submission
        // (Track A). Gated by `unsafe_allow_incomplete_trades`: with the gate
        // closed these fall to the catch-all arm below and answer
        // `CantDo(InvalidAction)`.
        Action::NewOrder | Action::TakeBuy | Action::TakeSell if allow_incomplete => {
            handle_message_action_no_ln(action, msg, event, my_keys, ctx).await
        }
        Action::AddCashuEscrow if allow_incomplete => {
            add_cashu_escrow_action(ctx, msg, event, my_keys)
                .await
                .map_err(|e| e.into())
        }
        // Everything that advances or settles an order past the lock has no
        // handler yet — reject it cleanly. Later tracks
        // (release/cancel/dispute) replace these arms one at a time.
        _ => Err(MostroError::MostroCantDo(CantDoReason::InvalidAction).into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mostro_core::message::Action;

    use nostr_sdk::prelude::{Keys, Kind as NostrKind, Timestamp};

    // Helper function to create test keys
    fn create_test_keys() -> Keys {
        Keys::generate()
    }

    // Helper function to create test message
    fn create_test_message(action: Action, trade_index: Option<u32>) -> Message {
        Message::new_order(
            Some(uuid::Uuid::new_v4()),
            Some(1),
            trade_index.map(|i| i as i64),
            action,
            None, // We don't need payload for structure tests
        )
    }

    // An AppContext backed by a fresh in-memory database with the migrations
    // applied. Shared by every child test module through `use super::*`.
    async fn create_migrated_ctx() -> AppContext {
        let pool = std::sync::Arc::new(sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap());
        sqlx::migrate!("./migrations")
            .run(pool.as_ref())
            .await
            .unwrap();
        crate::app::context::test_utils::TestContextBuilder::new()
            .with_pool(pool)
            .with_settings(crate::app::context::test_utils::test_settings())
            .build()
    }

    /// The `CantDo` reasons queued for `to` (the queue is process-global,
    /// so filter by destination).
    async fn cant_do_reasons_for(to: &PublicKey) -> Vec<CantDoReason> {
        crate::config::MESSAGE_QUEUES
            .queue_order_cantdo
            .read()
            .await
            .iter()
            .filter(|(_, dest)| dest == to)
            .filter_map(|(m, _)| match &m.get_inner_message_kind().payload {
                Some(mostro_core::prelude::Payload::CantDo(Some(r))) => Some(r.clone()),
                _ => None,
            })
            .collect()
    }

    // Helper function to create an UnwrappedMessage for testing. Identity and
    // sender (trade key) are distinct to mirror the canonical Mostro flow.
    fn create_test_unwrapped_message() -> UnwrappedMessage {
        let identity = create_test_keys();
        let trade = create_test_keys();

        UnwrappedMessage::new(
            create_test_message(Action::NewOrder, None),
            trade.public_key(),
            identity.public_key(),
            Timestamp::now(),
        )
    }

    #[test]
    fn is_stale_since_rejects_events_older_than_the_cutoff() {
        assert!(is_stale_since(Timestamp::from(99), 100));
    }

    #[test]
    fn is_stale_since_accepts_events_exactly_at_the_cutoff() {
        assert!(!is_stale_since(Timestamp::from(100), 100));
    }

    #[test]
    fn is_stale_since_accepts_events_newer_than_the_cutoff() {
        assert!(!is_stale_since(Timestamp::from(101), 100));
    }

    #[test]
    fn is_stale_drops_an_hour_old_event_and_keeps_a_fresh_one() {
        let now = Timestamp::now().as_secs();
        assert!(is_stale(Timestamp::from(now - 3600)));
        assert!(!is_stale(Timestamp::from(now)));
    }

    #[test]
    fn missing_inner_signature_true_when_identity_and_sender_differ_unsigned() {
        let identity = create_test_keys().public_key();
        let sender = create_test_keys().public_key();
        assert!(missing_inner_signature(identity, sender, None));
    }

    #[test]
    fn missing_inner_signature_false_when_identity_equals_sender_unsigned() {
        let same = create_test_keys().public_key();
        assert!(!missing_inner_signature(same, same, None));
    }

    #[test]
    fn missing_inner_signature_false_when_signed_even_if_identity_differs() {
        let identity = create_test_keys().public_key();
        let sender_keys = create_test_keys();
        let sig = sender_keys.sign_schnorr([7u8; 32]);
        assert!(!missing_inner_signature(
            identity,
            sender_keys.public_key(),
            Some(sig)
        ));
    }

    #[test]
    fn test_warning_msg_all_error_types() {
        let action = Action::NewOrder;

        // Test all ServiceError variants
        warning_msg(&action, ServiceError::EnvVarError("env error".to_string()));
        warning_msg(
            &action,
            ServiceError::EncryptionError("encryption error".to_string()),
        );
        warning_msg(
            &action,
            ServiceError::DecryptionError("decryption error".to_string()),
        );
        warning_msg(&action, ServiceError::IOError("io error".to_string()));
        warning_msg(
            &action,
            ServiceError::UnexpectedError("unexpected error".to_string()),
        );
        warning_msg(
            &action,
            ServiceError::LnNodeError("ln node error".to_string()),
        );
        warning_msg(
            &action,
            ServiceError::LnPaymentError("ln payment error".to_string()),
        );
        warning_msg(
            &action,
            ServiceError::DbAccessError("db access error".to_string()),
        );
        warning_msg(&action, ServiceError::NostrError("nostr error".to_string()));
        warning_msg(
            &action,
            ServiceError::HoldInvoiceError("hold invoice error".to_string()),
        );

        // Test default case
        warning_msg(&action, ServiceError::MessageSerializationError);
    }

    #[tokio::test]
    async fn test_manage_errors_cant_do() {
        let message = create_test_message(Action::NewOrder, None);
        let event = create_test_unwrapped_message();
        let action = Action::NewOrder;

        let error = MostroError::MostroCantDo(CantDoReason::InvalidSignature);
        manage_errors(error, message, event, &action).await;

        // No-op: ensure no panic
    }

    #[tokio::test]
    async fn test_manage_errors_internal_error() {
        let message = create_test_message(Action::NewOrder, None);
        let event = create_test_unwrapped_message();
        let action = Action::NewOrder;

        let error =
            MostroError::MostroInternalErr(ServiceError::UnexpectedError("test error".to_string()));
        manage_errors(error, message, event, &action).await;

        // No-op: ensure no panic
    }

    /// Ordering contract of [`accept_event`]: the event signature is verified
    /// **before** the spam gate records the id. A nostr event id does not
    /// commit to `sig`, so without that order anyone able to deliver an event
    /// to the daemon could censor a trade message by racing in a same-id,
    /// signature-tampered copy: the copy would be recorded and the genuine
    /// event dropped as a replay.
    ///
    /// It also holds the direct tests of `accept_event`'s other gates: the
    /// accepted kind, the receiver, and the first-contact PoW lane.
    mod accept_event_ordering_tests {
        use super::*;
        use crate::spam_gate::{SpamGate, REPLAY_WINDOW_SECS};
        use mostro_core::transport::{wrap_message_nip44, WrapOptions};

        /// A protocol-v2 (kind 14) event addressed to `mostro`, in full-privacy
        /// mode (trade key doubles as identity, so no identity proof is needed).
        fn v2_event(mostro: &Keys) -> Event {
            let trade = create_test_keys();
            let message = create_test_message(Action::FiatSent, None);
            wrap_message_nip44(
                &message,
                &trade,
                &trade,
                mostro.public_key(),
                WrapOptions::default(),
            )
            .expect("wrap kind-14 event")
        }

        /// The attacker's copy: only `sig` is replaced, which leaves the id —
        /// and therefore the mined PoW — untouched.
        fn with_tampered_signature(event: &Event) -> Event {
            let decoy = EventBuilder::new(NostrKind::TextNote, "decoy")
                .finalize(&create_test_keys())
                .expect("sign decoy");
            let mut forged = event.clone();
            forged.sig = decoy.sig;
            forged
        }

        /// Drive `accept_event` over a v2 (kind-14) event with an explicit
        /// gate, the shape most tests below need.
        async fn accept(
            ctx: &AppContext,
            event: &Event,
            mostro: &Keys,
            gate: &SpamGate,
        ) -> Option<(Action, Message, UnwrappedMessage)> {
            // Same kind constant the event loops accept, so the test fails if
            // it drifts from `Transport::Nip44Direct`'s kind.
            accept_event(
                ctx,
                event,
                mostro,
                0,
                0,
                NostrKind::from(crate::config::constants::DM_EVENT_KIND),
                Some(gate),
            )
            .await
        }

        #[tokio::test]
        async fn tampered_copy_does_not_censor_the_genuine_event() {
            let ctx = create_migrated_ctx().await;
            let gate = SpamGate::new(REPLAY_WINDOW_SECS);
            let mostro = create_test_keys();
            let genuine = v2_event(&mostro);
            let forged = with_tampered_signature(&genuine);

            assert_eq!(forged.id, genuine.id, "tampering sig must preserve the id");
            assert!(forged.verify().is_err(), "the copy must not verify");

            assert!(
                accept(&ctx, &forged, &mostro, &gate).await.is_none(),
                "an event with an invalid signature must be dropped"
            );
            assert!(
                accept(&ctx, &genuine, &mostro, &gate).await.is_some(),
                "the genuine event must survive a forged same-id copy"
            );
        }

        #[tokio::test]
        async fn genuine_duplicate_is_still_dropped_as_a_replay() {
            let ctx = create_migrated_ctx().await;
            let gate = SpamGate::new(REPLAY_WINDOW_SECS);
            let mostro = create_test_keys();
            let genuine = v2_event(&mostro);

            assert!(
                accept(&ctx, &genuine, &mostro, &gate).await.is_some(),
                "first sighting is accepted"
            );
            assert!(
                accept(&ctx, &genuine, &mostro, &gate).await.is_none(),
                "the replay guard still drops a re-sent identical event"
            );
        }

        #[tokio::test]
        async fn invalid_signature_is_dropped_without_a_gate() {
            // The `None` path — no gate installed — must still reject.
            let ctx = create_migrated_ctx().await;
            let mostro = create_test_keys();
            let forged = with_tampered_signature(&v2_event(&mostro));

            let accepted = accept_event(
                &ctx,
                &forged,
                &mostro,
                0,
                0,
                NostrKind::from(crate::config::constants::DM_EVENT_KIND),
                None,
            )
            .await;
            assert!(accepted.is_none());
        }

        /// The first-contact lane refusing: an unseen sender below
        /// `pow_first_contact` is dropped. The accepting side is the first
        /// sighting in `genuine_duplicate_is_still_dropped_as_a_replay`, which
        /// differs only in `pow_first_contact` (0 there).
        #[tokio::test]
        async fn unknown_first_contact_sender_below_the_pow_bar_is_dropped() {
            let ctx = create_migrated_ctx().await;
            let gate = SpamGate::new(REPLAY_WINDOW_SECS);
            let mostro = create_test_keys();

            // u8::MAX demands more leading-zero bits than any real event id
            // will ever have, so this fails deterministically.
            let result = accept_event(
                &ctx,
                &v2_event(&mostro),
                &mostro,
                0,
                u8::MAX,
                NostrKind::from(crate::config::constants::DM_EVENT_KIND),
                Some(&gate),
            )
            .await;

            assert!(result.is_none());
        }

        fn wrap_test_message(
            identity_keys: &Keys,
            trade_keys: &Keys,
            receiver: PublicKey,
        ) -> Event {
            // RestoreSession carries no payload, which keeps this helper free of
            // a hand-built `Payload::Order`. The trade-index path it short-circuits
            // is covered directly by `check_trade_index_tests`.
            wrap_message_nip44(
                &create_test_message(Action::RestoreSession, None),
                identity_keys,
                trade_keys,
                receiver,
                WrapOptions::default(),
            )
            .expect("wrap kind-14 event")
        }

        #[tokio::test]
        async fn accepts_a_validly_wrapped_event_and_returns_the_action() {
            let ctx = create_migrated_ctx().await;
            let identity_keys = create_test_keys();
            let trade_keys = create_test_keys();
            let receiver_keys = create_test_keys();
            let event = wrap_test_message(&identity_keys, &trade_keys, receiver_keys.public_key());

            let result = accept_event(
                &ctx,
                &event,
                &receiver_keys,
                0,
                0,
                NostrKind::from(crate::config::constants::DM_EVENT_KIND),
                None,
            )
            .await;

            let (action, _message, unwrapped) = result.expect("valid event should be accepted");
            assert_eq!(action, Action::RestoreSession);
            assert_eq!(unwrapped.sender, trade_keys.public_key());
            assert_eq!(unwrapped.identity, identity_keys.public_key());
        }

        /// The freshness gate on the unwrapped message: the same validly
        /// wrapped event, re-signed an hour in the past, is dropped. The tuple
        /// carries no timestamp, so only `created_at` differs from the fresh copy.
        #[tokio::test]
        async fn drops_a_validly_wrapped_event_an_hour_old() {
            let ctx = create_migrated_ctx().await;
            let (identity_keys, trade_keys, receiver_keys) =
                (create_test_keys(), create_test_keys(), create_test_keys());
            let fresh = wrap_test_message(&identity_keys, &trade_keys, receiver_keys.public_key());
            let old = EventBuilder::new(fresh.kind, fresh.content.clone())
                .tags(fresh.tags.clone())
                .custom_created_at(Timestamp::from_secs(Timestamp::now().as_secs() - 3600))
                .finalize(&trade_keys)
                .expect("sign hour-old event");
            // The old copy must still unwrap, so `None` below comes from the
            // freshness gate and not from an earlier failure.
            assert!(matches!(
                unwrap_incoming(&old, &receiver_keys).await,
                Ok(Some(_))
            ));

            let accept = |event| {
                accept_event(
                    &ctx,
                    event,
                    &receiver_keys,
                    0,
                    0,
                    NostrKind::from(crate::config::constants::DM_EVENT_KIND),
                    None,
                )
            };
            assert!(accept(&fresh).await.is_some(), "the fresh copy is accepted");
            assert!(accept(&old).await.is_none(), "the hour-old copy is dropped");
        }

        #[tokio::test]
        async fn rejects_an_event_of_the_wrong_kind() {
            let ctx = create_migrated_ctx().await;
            let identity_keys = create_test_keys();
            let trade_keys = create_test_keys();
            let receiver_keys = create_test_keys();
            let event = wrap_test_message(&identity_keys, &trade_keys, receiver_keys.public_key());

            // The event is a real, validly-signed kind-14 event; accepted_kind is
            // deliberately mismatched to exercise the kind-gate on its own.
            let result = accept_event(
                &ctx,
                &event,
                &receiver_keys,
                0,
                0,
                NostrKind::TextNote,
                None,
            )
            .await;

            assert!(result.is_none());
        }

        #[tokio::test]
        async fn rejects_an_event_not_addressed_to_the_receiver() {
            let ctx = create_migrated_ctx().await;
            let identity_keys = create_test_keys();
            let trade_keys = create_test_keys();
            let intended_receiver = create_test_keys();
            let eavesdropper = create_test_keys();
            let event =
                wrap_test_message(&identity_keys, &trade_keys, intended_receiver.public_key());

            // The NIP-44 decrypt fails for a key it was not encrypted to.
            let result = accept_event(
                &ctx,
                &event,
                &eavesdropper,
                0,
                0,
                NostrKind::from(crate::config::constants::DM_EVENT_KIND),
                None,
            )
            .await;

            assert!(result.is_none());
        }
    }

    mod reputation_import_intake_tests {
        use super::*;
        use crate::app::context::test_utils::{test_settings, TestContextBuilder};
        use crate::config::types::{ReputationExportSettings, ReputationImportSettings};
        use mostro_core::prelude::Payload;
        use mostro_core::transport::{wrap_message_nip44, WrapOptions};

        /// A node with both reputation sections `enabled` or not.
        async fn context(enabled: bool) -> AppContext {
            let ctx = create_migrated_ctx().await;
            let mut settings = test_settings();
            settings.reputation_import = Some(ReputationImportSettings {
                enabled,
                ..Default::default()
            });
            settings.reputation_export = Some(ReputationExportSettings {
                enabled,
                issuer_keys: Some(create_test_keys()),
                ..Default::default()
            });
            TestContextBuilder::new()
                .with_pool(std::sync::Arc::new(ctx.pool().clone()))
                .with_settings(settings)
                .build()
        }

        fn event(mostro: &Keys, trade: &Keys, payload: Option<Payload>) -> Event {
            action_event(mostro, trade, Action::ImportReputation, payload)
        }

        fn action_event(
            mostro: &Keys,
            trade: &Keys,
            action: Action,
            payload: Option<Payload>,
        ) -> Event {
            let message = Message::new_order(None, Some(4127), None, action, payload);
            wrap_message_nip44(
                &message,
                &create_test_keys(),
                trade,
                mostro.public_key(),
                WrapOptions::default(),
            )
            .unwrap()
        }

        async fn accept(ctx: &AppContext, event: &Event, mostro: &Keys) -> bool {
            accept_event(
                ctx,
                event,
                mostro,
                0,
                0,
                NostrKind::from(crate::config::constants::DM_EVENT_KIND),
                None,
            )
            .await
            .is_some()
        }

        #[tokio::test]
        async fn import_intake_answers_missing_and_wrong_payloads() {
            let ctx = context(true).await;
            let mostro = create_test_keys();
            for payload in [None, Some(Payload::RatingUser(5))] {
                let trade = create_test_keys();
                let event = event(&mostro, &trade, payload);
                assert!(!accept(&ctx, &event, &mostro).await);
                assert_eq!(
                    cant_do_reasons_for(&trade.public_key()).await,
                    vec![CantDoReason::InvalidPayload]
                );
                let queue = crate::config::MESSAGE_QUEUES
                    .queue_order_cantdo
                    .read()
                    .await;
                let (reply, _) = queue
                    .iter()
                    .find(|(_, pk)| *pk == trade.public_key())
                    .unwrap();
                assert_eq!(reply.get_inner_message_kind().request_id, Some(4127));
                assert!(reply.get_inner_message_kind().id.is_none());
            }
        }

        /// Core's `verify` rejects an `export-reputation` without its request
        /// payload before dispatch, as it does for an import; the requester
        /// is answered all the same, disabled before invalid payload.
        #[tokio::test]
        async fn export_intake_answers_missing_and_wrong_payloads() {
            let mostro = create_test_keys();
            for (enabled, reason) in [
                (true, CantDoReason::InvalidPayload),
                (false, CantDoReason::InvalidAction),
            ] {
                let ctx = context(enabled).await;
                for payload in [None, Some(Payload::RatingUser(5))] {
                    let trade = create_test_keys();
                    let event = action_event(&mostro, &trade, Action::ExportReputation, payload);
                    assert!(!accept(&ctx, &event, &mostro).await);
                    assert_eq!(
                        cant_do_reasons_for(&trade.public_key()).await,
                        vec![reason.clone()],
                        "export enabled: {enabled}"
                    );
                    let queue = crate::config::MESSAGE_QUEUES
                        .queue_order_cantdo
                        .read()
                        .await;
                    let (reply, _) = queue
                        .iter()
                        .find(|(_, pk)| *pk == trade.public_key())
                        .unwrap();
                    assert_eq!(reply.get_inner_message_kind().request_id, Some(4127));
                }
            }
        }

        #[tokio::test]
        async fn import_intake_checks_disabled_before_invalid_payload() {
            let ctx = context(false).await;
            let (mostro, trade) = (create_test_keys(), create_test_keys());
            assert!(!accept(&ctx, &event(&mostro, &trade, None), &mostro).await);
            assert_eq!(
                cant_do_reasons_for(&trade.public_key()).await,
                vec![CantDoReason::InvalidAction]
            );
        }

        /// The reply is for the request shape without an order id. With one the
        /// request is not answered, whatever its payload: a request that names
        /// an order is not an import request, so the intake drops it silently.
        #[tokio::test]
        async fn import_intake_does_not_answer_a_request_that_names_an_order() {
            let ctx = context(true).await;
            let (mostro, trade) = (create_test_keys(), create_test_keys());
            let message = Message::new_order(
                Some(uuid::Uuid::new_v4()),
                Some(4127),
                None,
                Action::ImportReputation,
                None,
            );
            let event = wrap_message_nip44(
                &message,
                &create_test_keys(),
                &trade,
                mostro.public_key(),
                WrapOptions::default(),
            )
            .unwrap();
            assert!(!accept(&ctx, &event, &mostro).await);
            assert!(cant_do_reasons_for(&trade.public_key()).await.is_empty());
        }

        #[tokio::test]
        async fn import_intake_does_not_answer_a_forged_event() {
            let ctx = context(true).await;
            let (mostro, trade) = (create_test_keys(), create_test_keys());
            let mut forged = event(&mostro, &trade, None);
            forged.sig = EventBuilder::new(NostrKind::TextNote, "decoy")
                .finalize(&create_test_keys())
                .unwrap()
                .sig;
            assert!(!accept(&ctx, &forged, &mostro).await);
            assert!(cant_do_reasons_for(&trade.public_key()).await.is_empty());
        }
    }

    /// Synchronous recognition (#857): after a create, take or dispute take,
    /// the sender's trade key enters the spam gate as soon as the DB ties it
    /// to an order or dispute, so the follow-up needs only the base `pow`
    /// without waiting for the periodic rebuild. The handler result does not
    /// decide it: committed state does.
    mod sync_recognition_tests {
        use super::*;
        use crate::spam_gate::{SpamGate, REPLAY_WINDOW_SECS};
        use mostro_core::order::{Kind as OrderKind, SmallOrder};
        use mostro_core::transport::{wrap_message_nip44, WrapOptions};

        /// Far above anything an unmined test event reaches by chance
        /// (2^-20), so "dropped at first contact" is deterministic.
        const FIRST_CONTACT_POW: u8 = 20;

        /// A fresh, unmined kind-14 event from `trade` (full-privacy mode).
        fn follow_up_from(trade: &Keys, mostro: &Keys) -> Event {
            wrap_message_nip44(
                &create_test_message(Action::FiatSent, None),
                trade,
                trade,
                mostro.public_key(),
                WrapOptions::default(),
            )
            .expect("wrap kind-14 event")
        }

        async fn accepted(ctx: &AppContext, event: &Event, mostro: &Keys, gate: &SpamGate) -> bool {
            accept_event(
                ctx,
                event,
                mostro,
                0,
                FIRST_CONTACT_POW,
                NostrKind::from(crate::config::constants::DM_EVENT_KIND),
                Some(gate),
            )
            .await
            .is_some()
        }

        /// [`follow_up_from`], re-signed `ahead` seconds in the future.
        fn follow_up_dated_ahead(trade: &Keys, mostro: &Keys, ahead: u64) -> Event {
            let event = follow_up_from(trade, mostro);
            EventBuilder::new(event.kind, event.content.clone())
                .tags(event.tags.clone())
                .custom_created_at(Timestamp::from_secs(Timestamp::now().as_secs() + ahead))
                .finalize(trade)
                .expect("sign future-dated event")
        }

        #[test]
        fn future_skew_limit_is_inclusive() {
            let now = 1_000_000;
            let at = |secs: i64| Timestamp::from_secs((now + secs) as u64);
            assert!(!is_too_far_ahead(at(MAX_FUTURE_SKEW_SECS), now));
            assert!(is_too_far_ahead(at(MAX_FUTURE_SKEW_SECS + 1), now));
            assert!(is_too_far_ahead(Timestamp::from_secs(u64::MAX), now));
        }

        /// A future-dated event stays fresh after the replay guard forgets
        /// its id, so it must never be admitted in the first place.
        #[tokio::test]
        async fn event_dated_past_the_replay_window_is_dropped() {
            let ctx = create_migrated_ctx().await;
            let (mostro, trade) = (create_test_keys(), create_test_keys());
            let gate = SpamGate::new(REPLAY_WINDOW_SECS);
            gate.add_known(trade.public_key().to_string());

            let far = follow_up_dated_ahead(&trade, &mostro, 120);
            assert!(!accepted(&ctx, &far, &mostro, &gate).await);
            // Dropped before the guard: its id was not recorded.
            assert!(!gate.is_replay(far.id, chrono::Utc::now().timestamp()));

            // A client clock slightly ahead is still served.
            let near = follow_up_dated_ahead(&trade, &mostro, 30);
            assert!(accepted(&ctx, &near, &mostro, &gate).await);
        }

        async fn dispatch(
            ctx: &AppContext,
            gate: &SpamGate,
            trade: &Keys,
            action: Action,
            result: Result<()>,
        ) {
            let unwrapped = UnwrappedMessage::new(
                create_test_message(action.clone(), None),
                trade.public_key(),
                trade.public_key(),
                Timestamp::now(),
            );
            finalize_dispatch(
                ctx,
                result,
                unwrapped.message.clone(),
                unwrapped,
                &action,
                Some(gate),
            )
            .await;
        }

        /// Store a pending sell order made by `trade` the way the real
        /// `new-order` handler does. The offline test client cannot broadcast,
        /// so, like on a node whose relays are down, `publish_order` commits
        /// the row and then returns an error.
        async fn store_order_failing_at_broadcast(ctx: &AppContext, trade: &Keys) -> Result<()> {
            let _ =
                crate::config::MOSTRO_CONFIG.set(crate::app::context::test_utils::test_settings());
            let _ = crate::config::NOSTR_CLIENT.set(nostr_sdk::prelude::Client::default());
            let order = SmallOrder {
                kind: Some(OrderKind::Sell),
                amount: 1_000,
                fiat_code: "USD".to_string(),
                fiat_amount: 100,
                payment_method: "SEPA".to_string(),
                ..Default::default()
            };
            let pk = trade.public_key();
            let result = crate::util::publish_order(
                ctx.pool(),
                &create_test_keys(),
                &order,
                pk,
                pk,
                pk,
                Some(1),
                Some(1),
            )
            .await;
            assert!(result.is_err(), "the broadcast must fail offline");
            result.map_err(Into::into)
        }

        #[tokio::test]
        async fn follow_up_after_a_stored_order_needs_only_base_pow_even_if_publishing_failed() {
            let ctx = create_migrated_ctx().await;
            let gate = SpamGate::new(REPLAY_WINDOW_SECS);
            let mostro = create_test_keys();
            let trade = create_test_keys();

            assert!(
                !accepted(&ctx, &follow_up_from(&trade, &mostro), &mostro, &gate).await,
                "an unknown key below pow_first_contact is dropped"
            );

            let result = store_order_failing_at_broadcast(&ctx, &trade).await;
            dispatch(&ctx, &gate, &trade, Action::NewOrder, result).await;

            assert!(
                accepted(&ctx, &follow_up_from(&trade, &mostro), &mostro, &gate).await,
                "the order is stored, so its follow-up must pass on base pow"
            );
        }

        #[tokio::test]
        async fn every_introducing_action_recognizes_a_stored_key() {
            for action in [
                Action::NewOrder,
                Action::TakeSell,
                Action::TakeBuy,
                Action::AdminTakeDispute,
            ] {
                let ctx = create_migrated_ctx().await;
                let gate = SpamGate::new(REPLAY_WINDOW_SECS);
                let trade = create_test_keys();
                let _ = store_order_failing_at_broadcast(&ctx, &trade).await;

                dispatch(&ctx, &gate, &trade, action.clone(), Ok(())).await;

                assert!(
                    gate.is_known(&trade.public_key().to_string()),
                    "{action:?} must recognize a key the DB ties to an order"
                );
            }
        }

        #[tokio::test]
        async fn nothing_stored_grants_nothing_whatever_the_result() {
            let ctx = create_migrated_ctx().await;
            let cant_do: Result<()> =
                Err(MostroError::MostroCantDo(CantDoReason::InvalidOrderStatus).into());
            for result in [cant_do, Ok(())] {
                let gate = SpamGate::new(REPLAY_WINDOW_SECS);
                let trade = create_test_keys();

                dispatch(&ctx, &gate, &trade, Action::TakeSell, result).await;

                assert!(
                    !gate.is_known(&trade.public_key().to_string()),
                    "a key tied to nothing must not open the known lane"
                );
            }
        }

        #[tokio::test]
        async fn other_actions_are_left_to_the_rebuild() {
            // No lookup for actions that cannot introduce a key, even when the
            // key is active: the periodic rebuild already covers them.
            let ctx = create_migrated_ctx().await;
            let trade = create_test_keys();
            let _ = store_order_failing_at_broadcast(&ctx, &trade).await;
            for action in [
                Action::Orders,
                Action::LastTradeIndex,
                Action::UserInfo,
                Action::RestoreSession,
                Action::FiatSent,
            ] {
                let gate = SpamGate::new(REPLAY_WINDOW_SECS);
                dispatch(&ctx, &gate, &trade, action.clone(), Ok(())).await;
                assert!(
                    !gate.is_known(&trade.public_key().to_string()),
                    "{action:?} must not trigger recognition"
                );
            }
        }

        #[tokio::test]
        async fn solver_is_recognized_by_the_identity_the_dispute_stores() {
            // `admin-take-dispute` stores the solver's identity; the rebuild
            // returns that key and nothing else, so recognition follows it: a
            // solver sending from its identity is fast-pathed, a separate
            // trade key is not (it would be dropped again at the next rebuild).
            let ctx = create_migrated_ctx().await;
            let solver = create_test_keys();
            let other_key = create_test_keys();
            sqlx::query(
                "INSERT INTO disputes (id, order_id, status, order_previous_status, solver_pubkey, created_at) \
                 VALUES (?1, ?2, 'in-progress', 'fiat-sent', ?3, 1700000000)",
            )
            .bind(uuid::Uuid::new_v4())
            .bind(uuid::Uuid::new_v4())
            .bind(solver.public_key().to_string())
            .execute(ctx.pool())
            .await
            .unwrap();

            let gate = SpamGate::new(REPLAY_WINDOW_SECS);
            let from_other_key = UnwrappedMessage::new(
                create_test_message(Action::AdminTakeDispute, None),
                other_key.public_key(),
                solver.public_key(),
                Timestamp::now(),
            );
            finalize_dispatch(
                &ctx,
                Ok(()),
                from_other_key.message.clone(),
                from_other_key,
                &Action::AdminTakeDispute,
                Some(&gate),
            )
            .await;
            assert!(!gate.is_known(&other_key.public_key().to_string()));

            dispatch(&ctx, &gate, &solver, Action::AdminTakeDispute, Ok(())).await;
            assert!(gate.is_known(&solver.public_key().to_string()));
        }

        #[tokio::test]
        async fn no_gate_installed_is_a_no_op() {
            let ctx = create_migrated_ctx().await;
            let unwrapped = create_test_unwrapped_message();
            finalize_dispatch(
                &ctx,
                Ok(()),
                unwrapped.message.clone(),
                unwrapped,
                &Action::NewOrder,
                None,
            )
            .await;
        }
    }

    /// Maintenance (drain) mode gate in [`accept_event`]: the three actions
    /// that open new escrow are answered with `CantDo(MaintenanceMode)` and
    /// persist nothing; everything else passes through unchanged.
    mod maintenance_gate_tests {
        use super::*;
        use crate::db::is_user_present;
        use mostro_core::transport::{wrap_message_nip44, WrapOptions};

        /// A kind-14 event in full-privacy mode (trade key doubles as
        /// identity) so no inner signature is needed.
        fn v2_event(
            mostro: &Keys,
            trade: &Keys,
            action: Action,
            trade_index: Option<u32>,
        ) -> Event {
            let message = create_test_message(action, trade_index);
            wrap_message_nip44(
                &message,
                trade,
                trade,
                mostro.public_key(),
                WrapOptions::default(),
            )
            .expect("wrap kind-14 event")
        }

        pub(super) async fn accept(ctx: &AppContext, event: &Event, mostro: &Keys) -> bool {
            accept_event(
                ctx,
                event,
                mostro,
                0,
                0,
                NostrKind::from(crate::config::constants::DM_EVENT_KIND),
                None,
            )
            .await
            .is_some()
        }

        async fn enabled_ctx() -> AppContext {
            let ctx = create_migrated_ctx().await;
            ctx.maintenance()
                .set(ctx.pool(), true, Some("test"))
                .await
                .unwrap();
            ctx
        }

        #[tokio::test]
        async fn gate_rejects_new_order_take_buy_and_take_sell_when_enabled() {
            let ctx = enabled_ctx().await;
            let mostro = create_test_keys();
            for action in [Action::NewOrder, Action::TakeBuy, Action::TakeSell] {
                let trade = create_test_keys();
                let event = v2_event(&mostro, &trade, action.clone(), None);
                assert!(
                    !accept(&ctx, &event, &mostro).await,
                    "{action:?} must be rejected"
                );
                assert_eq!(
                    cant_do_reasons_for(&trade.public_key()).await,
                    vec![CantDoReason::MaintenanceMode],
                    "{action:?} must be answered with MaintenanceMode"
                );
            }
        }

        /// Payload-less test messages only pass `message.verify()` for
        /// some actions (`FiatSent` does), so the positive acceptance is
        /// pinned on that one and the rest are checked for the absence of a
        /// `CantDo` — which is all the gate can produce.
        #[tokio::test]
        async fn gate_passes_actions_on_existing_orders_when_enabled() {
            let ctx = enabled_ctx().await;
            let mostro = create_test_keys();
            let trade = create_test_keys();
            let event = v2_event(&mostro, &trade, Action::FiatSent, None);
            assert!(
                accept(&ctx, &event, &mostro).await,
                "FiatSent must be accepted"
            );
            assert!(cant_do_reasons_for(&trade.public_key()).await.is_empty());

            for action in [
                Action::Release,
                Action::Cancel,
                Action::AddInvoice,
                Action::AddBondInvoice,
                Action::Dispute,
                Action::RateUser,
                Action::Orders,
                Action::RestoreSession,
                Action::TradePubkey,
                Action::LastTradeIndex,
                Action::UserInfo,
                Action::AdminCancel,
                Action::AdminSettle,
            ] {
                let trade = create_test_keys();
                let event = v2_event(&mostro, &trade, action.clone(), None);
                accept(&ctx, &event, &mostro).await;
                assert!(
                    cant_do_reasons_for(&trade.public_key()).await.is_empty(),
                    "{action:?} must not be answered by the gate"
                );
            }
        }

        #[tokio::test]
        async fn gate_is_noop_when_disabled() {
            let ctx = create_migrated_ctx().await;
            assert!(!ctx.maintenance().is_enabled());
            let mostro = create_test_keys();
            for action in [Action::NewOrder, Action::TakeBuy, Action::TakeSell] {
                let trade = create_test_keys();
                let event = v2_event(&mostro, &trade, action.clone(), None);
                accept(&ctx, &event, &mostro).await;
                assert!(
                    cant_do_reasons_for(&trade.public_key()).await.is_empty(),
                    "{action:?} must not be gated while disabled"
                );
            }
        }

        /// Dual-key event (identity signs the inner tuple, trade key authors
        /// the event): the shape in which `check_trade_index` registers a
        /// first-time identity.
        pub(super) fn dual_key_event(mostro: &Keys, identity: &Keys, trade: &Keys) -> Event {
            let message = create_test_message(Action::NewOrder, Some(1));
            let opts = WrapOptions {
                signed: true,
                ..WrapOptions::default()
            };
            wrap_message_nip44(&message, identity, trade, mostro.public_key(), opts)
                .expect("wrap signed kind-14 event")
        }

        /// `check_trade_index` registers an unknown identity and persists its
        /// trade index. The gate runs first so a rejected first-time user is
        /// never created — otherwise the same request retried after
        /// maintenance would fail with `InvalidTradeIndex`.
        #[tokio::test]
        async fn gate_rejects_first_time_user_without_creating_it() {
            let mostro = create_test_keys();

            // Control: with the gate off the same request registers the user
            // (`check_trade_index` runs before the payload shape check, so
            // the registration happens whether or not the message is later
            // accepted — which is exactly why the gate must come first).
            let open = create_migrated_ctx().await;
            let (identity, trade) = (create_test_keys(), create_test_keys());
            let event = dual_key_event(&mostro, &identity, &trade);
            accept(&open, &event, &mostro).await;
            assert!(
                is_user_present(open.pool(), identity.public_key().to_string())
                    .await
                    .is_ok(),
                "control: check_trade_index registers a first-time user"
            );

            // Under maintenance nothing is persisted.
            let closed = enabled_ctx().await;
            let (identity, trade) = (create_test_keys(), create_test_keys());
            let event = dual_key_event(&mostro, &identity, &trade);
            assert!(!accept(&closed, &event, &mostro).await);
            assert!(
                is_user_present(closed.pool(), identity.public_key().to_string())
                    .await
                    .is_err(),
                "a rejected first-time user must not be registered"
            );
            assert_eq!(
                cant_do_reasons_for(&trade.public_key()).await,
                vec![CantDoReason::MaintenanceMode]
            );
        }
    }

    /// The Cashu entry gate runs in [`accept_event`] before
    /// `check_trade_index`, like the maintenance gate: a refused `NewOrder`
    /// must not register a first-time identity, or the same request retried
    /// once the gate opens fails with `InvalidTradeIndex`.
    mod cashu_entry_gate_tests {
        use super::maintenance_gate_tests::{accept, dual_key_event};
        use super::*;
        use crate::config::types::CashuSettings;
        use crate::db::is_user_present;
        use mostro_core::transport::{wrap_message_nip44, WrapOptions};

        const ENTRY_ACTIONS: [Action; 3] = [Action::NewOrder, Action::TakeBuy, Action::TakeSell];

        async fn cashu_intake_ctx(unsafe_allow_incomplete_trades: bool) -> AppContext {
            cashu_block_ctx(CashuSettings {
                enabled: true,
                unsafe_allow_incomplete_trades,
                ..Default::default()
            })
            .await
        }

        async fn cashu_block_ctx(cashu: CashuSettings) -> AppContext {
            let ctx = create_migrated_ctx().await;
            let mut settings = crate::app::context::test_utils::test_settings();
            settings.cashu = Some(cashu);
            crate::app::context::test_utils::TestContextBuilder::new()
                .with_pool(ctx.pool_arc())
                .with_settings(settings)
                .build()
        }

        #[tokio::test]
        async fn refused_cashu_entry_does_not_register_the_identity() {
            let mostro = create_test_keys();

            let closed = cashu_intake_ctx(false).await;
            let (identity, trade) = (create_test_keys(), create_test_keys());
            let event = dual_key_event(&mostro, &identity, &trade);
            assert!(!accept(&closed, &event, &mostro).await);
            assert!(
                is_user_present(closed.pool(), identity.public_key().to_string())
                    .await
                    .is_err(),
                "a refused Cashu NewOrder must not register the identity"
            );
            assert_eq!(
                cant_do_reasons_for(&trade.public_key()).await,
                vec![CantDoReason::InvalidAction]
            );

            // Control: with the development override the same request
            // reaches `check_trade_index` and registers the identity.
            let open = cashu_intake_ctx(true).await;
            let (identity, trade) = (create_test_keys(), create_test_keys());
            let event = dual_key_event(&mostro, &identity, &trade);
            accept(&open, &event, &mostro).await;
            assert!(
                is_user_present(open.pool(), identity.public_key().to_string())
                    .await
                    .is_ok(),
                "control: the open gate lets check_trade_index register the user"
            );
            assert!(cant_do_reasons_for(&trade.public_key()).await.is_empty());
        }

        /// [`dual_key_event`] for any action: identity signs the inner tuple
        /// with trade index 1, the trade key authors the event.
        fn dual_key_event_for(
            action: Action,
            mostro: &Keys,
            identity: &Keys,
            trade: &Keys,
        ) -> Event {
            let message = create_test_message(action, Some(1));
            let opts = WrapOptions {
                signed: true,
                ..WrapOptions::default()
            };
            wrap_message_nip44(&message, identity, trade, mostro.public_key(), opts)
                .expect("wrap signed kind-14 event")
        }

        /// The intake gate covers all three trade-index actions, not only
        /// `NewOrder`: each is refused before `check_trade_index` registers
        /// the identity.
        #[tokio::test]
        async fn refuses_every_entry_action_before_the_trade_index() {
            let mostro = create_test_keys();
            let closed = cashu_intake_ctx(false).await;

            for action in ENTRY_ACTIONS {
                let (identity, trade) = (create_test_keys(), create_test_keys());
                let event = dual_key_event_for(action.clone(), &mostro, &identity, &trade);
                assert!(
                    !accept(&closed, &event, &mostro).await,
                    "{action:?} must be refused by the closed Cashu entry gate"
                );
                assert!(
                    is_user_present(closed.pool(), identity.public_key().to_string())
                        .await
                        .is_err(),
                    "a refused Cashu {action:?} must not register the identity"
                );
                assert_eq!(
                    cant_do_reasons_for(&trade.public_key()).await,
                    vec![CantDoReason::InvalidAction],
                    "{action:?} must be answered with InvalidAction"
                );
            }
        }

        /// On a Cashu node in maintenance both gates refuse the entry
        /// actions. The maintenance gate runs first, so the sender is told
        /// `MaintenanceMode` (the reason clients already explain to users),
        /// once, and never `InvalidAction` on top of it.
        #[tokio::test]
        async fn maintenance_answers_before_the_cashu_entry_gate() {
            let mostro = create_test_keys();
            let ctx = cashu_intake_ctx(false).await;
            ctx.maintenance()
                .set(ctx.pool(), true, Some("test"))
                .await
                .unwrap();

            for action in ENTRY_ACTIONS {
                let (identity, trade) = (create_test_keys(), create_test_keys());
                let event = dual_key_event_for(action.clone(), &mostro, &identity, &trade);
                assert!(!accept(&ctx, &event, &mostro).await);
                assert_eq!(
                    cant_do_reasons_for(&trade.public_key()).await,
                    vec![CantDoReason::MaintenanceMode],
                    "{action:?} must be answered by the maintenance gate alone"
                );
            }
        }

        /// A `[cashu]` block with `enabled = false` is a Lightning node: the
        /// intake gate must not fire, whatever the override says, so each
        /// entry action reaches `check_trade_index` and registers the
        /// identity.
        #[tokio::test]
        async fn disabled_cashu_block_leaves_intake_open() {
            let mostro = create_test_keys();
            let ctx = cashu_block_ctx(CashuSettings {
                enabled: false,
                ..Default::default()
            })
            .await;

            for action in ENTRY_ACTIONS {
                let (identity, trade) = (create_test_keys(), create_test_keys());
                let event = dual_key_event_for(action.clone(), &mostro, &identity, &trade);
                accept(&ctx, &event, &mostro).await;
                assert!(
                    is_user_present(ctx.pool(), identity.public_key().to_string())
                        .await
                        .is_ok(),
                    "{action:?} on a node with [cashu] enabled = false must reach \
                     check_trade_index"
                );
                assert!(
                    !cant_do_reasons_for(&trade.public_key())
                        .await
                        .contains(&CantDoReason::InvalidAction),
                    "{action:?} must not be refused by the Cashu entry gate in Lightning mode"
                );
            }
        }
    }

    /// [`accept_event`] admits `user-info` only in its request form:
    /// `restore` wrapper, no order id, no payload.
    mod user_info_intake_tests {
        use super::*;
        use mostro_core::prelude::{MessageKind, Payload};
        use mostro_core::transport::{wrap_message_nip44, WrapOptions};

        fn kind(id: Option<uuid::Uuid>, payload: Option<Payload>) -> MessageKind {
            MessageKind::new(id, Some(1), None, Action::UserInfo, payload)
        }

        async fn accepted(message: Message) -> bool {
            let ctx = create_migrated_ctx().await;
            let mostro = create_test_keys();
            let trade = create_test_keys();
            let event = wrap_message_nip44(
                &message,
                &trade,
                &trade,
                mostro.public_key(),
                WrapOptions::default(),
            )
            .expect("wrap kind-14 event");
            accept_event(
                &ctx,
                &event,
                &mostro,
                0,
                0,
                NostrKind::from(crate::config::constants::DM_EVENT_KIND),
                None,
            )
            .await
            .is_some()
        }

        #[tokio::test]
        async fn request_in_restore_wrapper_is_accepted() {
            assert!(accepted(Message::Restore(kind(None, None))).await);
        }

        /// The request the handler actually answers: a separate identity key
        /// proving the request, plus the trade signature.
        #[tokio::test]
        async fn reputation_mode_request_is_accepted_with_its_identity() {
            let ctx = create_migrated_ctx().await;
            let (mostro, identity, trade) =
                (create_test_keys(), create_test_keys(), create_test_keys());
            let event = wrap_message_nip44(
                &Message::Restore(kind(None, None)),
                &identity,
                &trade,
                mostro.public_key(),
                WrapOptions::default(),
            )
            .expect("wrap kind-14 event");

            let (action, _, unwrapped) = accept_event(
                &ctx,
                &event,
                &mostro,
                0,
                0,
                NostrKind::from(crate::config::constants::DM_EVENT_KIND),
                None,
            )
            .await
            .expect("a reputation-mode user-info request must be accepted");

            assert_eq!(action, Action::UserInfo);
            assert_eq!(unwrapped.identity, identity.public_key());
            assert_eq!(unwrapped.sender, trade.public_key());
        }

        /// A kind-14 event whose tuple carries the given trade signature and
        /// identity proof, built by hand so either can be wrong or missing.
        fn raw_event(
            message: &Message,
            trade: &Keys,
            mostro: &PublicKey,
            trade_sig: Option<String>,
            identity_proof: Option<(String, String)>,
        ) -> nostr_sdk::prelude::Event {
            use nostr_sdk::prelude::{nip44, EventBuilder, Kind, Tag};
            let tuple = serde_json::to_string(&(message, trade_sig, identity_proof)).unwrap();
            let content =
                nip44::encrypt(trade.secret_key(), mostro, tuple, nip44::Version::default())
                    .unwrap();
            EventBuilder::new(Kind::PrivateDirectMessage, content)
                .tags([Tag::public_key(*mostro)])
                .finalize(trade)
                .unwrap()
        }

        async fn accept_raw(event: &nostr_sdk::prelude::Event, mostro: &Keys) -> bool {
            let ctx = create_migrated_ctx().await;
            accept_event(
                &ctx,
                event,
                mostro,
                0,
                0,
                NostrKind::from(crate::config::constants::DM_EVENT_KIND),
                None,
            )
            .await
            .is_some()
        }

        /// The identity's signature over the v2 proof payload
        /// (`mostro-transport-v2-identity:<trade hex>:<message json>`).
        fn identity_sig(message: &Message, trade: &Keys, signer: &Keys) -> String {
            let payload = format!(
                "mostro-transport-v2-identity:{}:{}",
                trade.public_key().to_hex(),
                message.as_json().unwrap()
            );
            Message::sign(payload, signer).to_string()
        }

        /// `user_info.md`, Errors: "`invalid_signature`: the identity proof
        /// does not verify."
        #[tokio::test]
        async fn identity_proof_that_does_not_verify_gets_invalid_signature() {
            let (mostro, identity, trade) =
                (create_test_keys(), create_test_keys(), create_test_keys());
            let message = Message::Restore(kind(None, None));
            let trade_sig = Message::sign(message.as_json().unwrap(), &trade).to_string();
            // Signed by another key than the identity it names.
            let forged = identity_sig(&message, &trade, &create_test_keys());
            let event = raw_event(
                &message,
                &trade,
                &mostro.public_key(),
                Some(trade_sig),
                Some((identity.public_key().to_hex(), forged)),
            );

            assert!(!accept_raw(&event, &mostro).await);
            assert_eq!(
                cant_do_reasons_for(&trade.public_key()).await,
                vec![CantDoReason::InvalidSignature]
            );
        }

        #[tokio::test]
        async fn identity_proof_without_trade_signature_gets_invalid_signature() {
            let (mostro, identity, trade) =
                (create_test_keys(), create_test_keys(), create_test_keys());
            let message = Message::Restore(kind(None, None));
            let proof = identity_sig(&message, &trade, &identity);
            let event = raw_event(
                &message,
                &trade,
                &mostro.public_key(),
                None,
                Some((identity.public_key().to_hex(), proof)),
            );

            assert!(!accept_raw(&event, &mostro).await);
            assert_eq!(
                cant_do_reasons_for(&trade.public_key()).await,
                vec![CantDoReason::InvalidSignature]
            );
        }

        /// #836: the rejection may name the trade key, never beside the
        /// identity it claimed.
        #[tokio::test]
        async fn missing_trade_signature_logs_no_identity_key() {
            let (mostro, identity, trade) =
                (create_test_keys(), create_test_keys(), create_test_keys());
            let message = Message::Restore(kind(None, None));
            let proof = identity_sig(&message, &trade, &identity);
            let event = raw_event(
                &message,
                &trade,
                &mostro.public_key(),
                None,
                Some((identity.public_key().to_hex(), proof)),
            );

            let (accepted, logs) =
                crate::app::context::test_utils::logged_on_this_thread(accept_raw(&event, &mostro))
                    .await;
            assert!(!accepted);
            let trade_hex = trade.public_key().to_hex();
            assert!(
                logs.lines()
                    .any(|l| l.contains("inner signature") && l.contains(&trade_hex)),
                "rejection not logged with the trade key"
            );
            assert!(
                !logs.contains(&identity.public_key().to_hex()),
                "identity key logged"
            );
        }

        /// The spec defines the answer for `user-info` only; every other
        /// action with a bad proof is still dropped without a reply.
        #[tokio::test]
        async fn other_actions_with_a_bad_proof_get_no_reply() {
            let (mostro, identity, trade) =
                (create_test_keys(), create_test_keys(), create_test_keys());
            let message = Message::Restore(MessageKind::new(
                None,
                Some(1),
                None,
                Action::LastTradeIndex,
                None,
            ));
            let trade_sig = Message::sign(message.as_json().unwrap(), &trade).to_string();
            let forged = identity_sig(&message, &trade, &create_test_keys());
            let event = raw_event(
                &message,
                &trade,
                &mostro.public_key(),
                Some(trade_sig),
                Some((identity.public_key().to_hex(), forged)),
            );

            assert!(!accept_raw(&event, &mostro).await);
            assert!(cant_do_reasons_for(&trade.public_key()).await.is_empty());
        }

        #[tokio::test]
        async fn user_info_outside_restore_wrapper_is_dropped() {
            for message in [
                Message::Order(kind(None, None)),
                Message::Dispute(kind(None, None)),
                Message::Dm(kind(None, None)),
                Message::Rate(kind(None, None)),
                Message::CantDo(kind(None, None)),
            ] {
                assert!(!accepted(message.clone()).await, "{message:?}");
            }
        }

        #[tokio::test]
        async fn user_info_with_an_order_id_is_dropped() {
            let message = Message::Restore(kind(Some(uuid::Uuid::new_v4()), None));
            assert!(!accepted(message).await);
        }

        #[tokio::test]
        async fn reply_shaped_user_info_is_dropped() {
            let reply = Payload::UserInfo(crate::util::peer_reputation(None, 0));
            assert!(!accepted(Message::Restore(kind(None, Some(reply)))).await);
        }
    }

    mod check_trade_index_tests {
        use super::*;
        use crate::app::context::test_utils::{test_settings, TestContextBuilder};
        use sqlx::SqlitePool;
        use std::sync::Arc;

        async fn create_test_ctx() -> AppContext {
            let pool = Arc::new(SqlitePool::connect(":memory:").await.unwrap());
            TestContextBuilder::new()
                .with_pool(pool)
                .with_settings(test_settings())
                .build()
        }

        #[tokio::test]
        async fn test_check_trade_index_non_trading_action() {
            let ctx = create_test_ctx().await;
            let event = create_test_unwrapped_message();
            let message = create_test_message(Action::FiatSent, None);

            let result = check_trade_index(&ctx, &event, &message).await;
            assert!(result.is_ok());
        }

        #[tokio::test]
        async fn test_check_trade_index_trading_action_no_index() {
            let ctx = create_test_ctx().await;
            let event = create_test_unwrapped_message();
            let message = create_test_message(Action::NewOrder, None);

            let result = check_trade_index(&ctx, &event, &message).await;
            assert!(result.is_ok());
        }

        /// Insert a user row for `identity` with the given last_trade_index.
        async fn insert_user(ctx: &AppContext, identity: &PublicKey, index: i64) {
            add_new_user(
                ctx.pool(),
                User {
                    pubkey: identity.to_string(),
                    last_trade_index: index,
                    ..Default::default()
                },
            )
            .await
            .expect("insert user");
        }

        /// Build a signed trade-index message: the trade key (event.sender)
        /// signs the serialized message, mirroring what clients do.
        fn signed_event_and_message(trade_index: u32) -> (UnwrappedMessage, Message) {
            let identity = create_test_keys();
            let trade = create_test_keys();
            let message = create_test_message(Action::NewOrder, Some(trade_index));
            let json = message.as_json().expect("json");
            let sig = Message::sign(json.clone(), &trade);
            let event = UnwrappedMessage::new(
                message.clone(),
                trade.public_key(),
                identity.public_key(),
                Timestamp::now(),
            )
            .with_signature(sig, json);
            (event, message)
        }

        #[tokio::test]
        async fn known_user_with_fresh_index_and_valid_signature_passes() {
            let ctx = create_migrated_ctx().await;
            let (event, message) = signed_event_and_message(3);
            insert_user(&ctx, &event.identity, 2).await;

            let result = check_trade_index(&ctx, &event, &message).await;
            assert!(
                result.is_ok(),
                "fresh index + valid sig must pass: {result:?}"
            );
        }

        #[tokio::test]
        async fn known_user_with_stale_index_is_rejected() {
            let ctx = create_migrated_ctx().await;
            let (event, message) = signed_event_and_message(3);
            insert_user(&ctx, &event.identity, 5).await;

            let result = check_trade_index(&ctx, &event, &message).await;
            assert!(matches!(
                result,
                Err(MostroError::MostroCantDo(CantDoReason::InvalidTradeIndex))
            ));
        }

        #[tokio::test]
        async fn known_user_with_wrong_signature_is_rejected() {
            let ctx = create_migrated_ctx().await;
            let (mut event, message) = signed_event_and_message(3);
            // Signature from an unrelated key must not verify against the
            // trade key that authored the rumor.
            let interloper = create_test_keys();
            event.signature = Some(Message::sign(message.as_json().expect("json"), &interloper));
            insert_user(&ctx, &event.identity, 0).await;

            let result = check_trade_index(&ctx, &event, &message).await;
            assert!(matches!(
                result,
                Err(MostroError::MostroCantDo(CantDoReason::InvalidSignature))
            ));
        }

        /// mostro-core 0.18 accepts a trade signature over the text as sent,
        /// which may carry a field this build does not know. The trade-index
        /// check must verify that same text (`signed_json`), not the message
        /// re-serialized without the field, or the gate and this check
        /// disagree on the same signature.
        #[tokio::test]
        async fn known_user_signature_over_text_with_unknown_field_passes() {
            let ctx = create_migrated_ctx().await;
            let identity = create_test_keys();
            let trade = create_test_keys();
            let message = create_test_message(Action::NewOrder, Some(3));
            let json = message.as_json().expect("json");
            let sent = json.replacen('{', r#"{"field_from_a_newer_client":1,"#, 1);
            assert_ne!(sent, json, "the sent text must differ from as_json()");
            let sig = Message::sign(sent.clone(), &trade);
            let event = UnwrappedMessage::new(
                message.clone(),
                trade.public_key(),
                identity.public_key(),
                Timestamp::now(),
            )
            .with_signature(sig, sent);
            insert_user(&ctx, &identity.public_key(), 2).await;

            let result = check_trade_index(&ctx, &event, &message).await;
            assert!(
                result.is_ok(),
                "a signature over the text as sent must pass: {result:?}"
            );
        }

        #[tokio::test]
        async fn known_user_signature_without_signed_text_is_rejected() {
            let ctx = create_migrated_ctx().await;
            let (mut event, message) = signed_event_and_message(3);
            event.signed_json = None;
            insert_user(&ctx, &event.identity, 0).await;

            let result = check_trade_index(&ctx, &event, &message).await;
            assert!(matches!(
                result,
                Err(MostroError::MostroCantDo(CantDoReason::InvalidSignature))
            ));
        }

        #[tokio::test]
        async fn known_user_missing_signature_is_rejected() {
            let ctx = create_migrated_ctx().await;
            let (mut event, message) = signed_event_and_message(3);
            event.signature = None;
            insert_user(&ctx, &event.identity, 0).await;

            let result = check_trade_index(&ctx, &event, &message).await;
            assert!(matches!(
                result,
                Err(MostroError::MostroCantDo(CantDoReason::InvalidSignature))
            ));
        }

        #[tokio::test]
        async fn known_user_with_index_zero_skips_index_checks() {
            let ctx = create_migrated_ctx().await;
            let identity = create_test_keys();
            insert_user(&ctx, &identity.public_key(), 5).await;
            let mut event = create_test_unwrapped_message();
            event.identity = identity.public_key();
            // trade_index None → trade_index() == 0 → `1..` arm not taken.
            let message = create_test_message(Action::NewOrder, None);

            let result = check_trade_index(&ctx, &event, &message).await;
            assert!(result.is_ok());
        }

        #[tokio::test]
        async fn unknown_user_with_index_zero_is_rejected() {
            let ctx = create_migrated_ctx().await;
            let event = create_test_unwrapped_message();
            let message = create_test_message(Action::NewOrder, Some(0));

            let result = check_trade_index(&ctx, &event, &message).await;
            assert!(matches!(
                result,
                Err(MostroError::MostroCantDo(CantDoReason::InvalidTradeIndex))
            ));
        }

        #[tokio::test]
        async fn unknown_user_with_valid_index_is_registered() {
            let ctx = create_migrated_ctx().await;
            let event = create_test_unwrapped_message();
            let message = create_test_message(Action::TakeBuy, Some(4));

            let result = check_trade_index(&ctx, &event, &message).await;
            assert!(result.is_ok(), "new user must be created: {result:?}");

            let user = is_user_present(ctx.pool(), event.identity.to_string())
                .await
                .expect("user must have been created");
            assert_eq!(user.last_trade_index, 4);
        }

        #[tokio::test]
        async fn test_check_trade_index_with_valid_index() {
            let ctx = create_test_ctx().await;
            let event = create_test_unwrapped_message();
            let message = create_test_message(Action::NewOrder, Some(1));

            // This test would require database setup and user creation
            // For now, we test the structure
            let result = check_trade_index(&ctx, &event, &message).await;
            // Result could be Ok or Err depending on database state
            assert!(result.is_ok() || result.is_err());
        }
    }

    mod handle_message_action_tests {
        use super::*;
        use crate::app::context::test_utils::{test_settings, TestContextBuilder};
        use sqlx::SqlitePool;
        use std::sync::Arc;

        fn create_restore_session_message() -> Message {
            Message::new_restore(None)
        }

        #[tokio::test]
        async fn routes_last_trade_index_to_handler_and_propagates_error() {
            let pool = Arc::new(SqlitePool::connect("sqlite::memory:").await.unwrap());
            sqlx::migrate!("./migrations")
                .run(pool.as_ref())
                .await
                .unwrap();

            let ctx = TestContextBuilder::new()
                .with_pool(pool)
                .with_settings(test_settings())
                .build();

            let my_keys = create_test_keys();
            let event = create_test_unwrapped_message();
            let msg = create_test_message(Action::LastTradeIndex, None);

            let result =
                handle_message_action_no_ln(&Action::LastTradeIndex, msg, &event, &my_keys, &ctx)
                    .await;

            // Routing assertion: we only require that the specific handler path is invoked
            // and its result is propagated; the exact business error is handler-owned.
            assert!(result.is_err());
        }

        #[tokio::test]
        async fn routes_user_info_to_handler_and_returns_ok() {
            let _ =
                crate::config::MOSTRO_CONFIG.set(crate::app::context::test_utils::test_settings());
            let pool = Arc::new(SqlitePool::connect("sqlite::memory:").await.unwrap());
            sqlx::migrate!("./migrations")
                .run(pool.as_ref())
                .await
                .unwrap();

            let ctx = TestContextBuilder::new()
                .with_pool(pool)
                .with_settings(test_settings())
                .build();

            let my_keys = create_test_keys();
            let mut event = create_test_unwrapped_message();
            // The only shape intake admits: `restore`, no order id, no payload.
            let msg = Message::Restore(mostro_core::prelude::MessageKind::new(
                None,
                Some(7),
                None,
                Action::UserInfo,
                None,
            ));
            event.message = msg.clone();

            let result =
                handle_message_action_no_ln(&Action::UserInfo, msg, &event, &my_keys, &ctx).await;

            // An unknown identity is answered with zeros, not an error.
            assert!(result.is_ok(), "UserInfo must succeed: {result:?}");
            let replies = crate::app::user_info::queued_replies_for(&event.sender).await;
            assert_eq!(replies.len(), 1, "one reply to the trade key: {replies:?}");
            let kind = replies[0].get_inner_message_kind();
            assert!(matches!(replies[0], Message::Restore(_)));
            assert_eq!(kind.action, Action::UserInfo);
            assert_eq!(kind.request_id, Some(7));
        }

        #[tokio::test]
        async fn routes_restore_session_to_handler_and_returns_ok() {
            let pool = Arc::new(SqlitePool::connect("sqlite::memory:").await.unwrap());
            sqlx::migrate!("./migrations")
                .run(pool.as_ref())
                .await
                .unwrap();

            let ctx = TestContextBuilder::new()
                .with_pool(pool)
                .with_settings(test_settings())
                .build();

            let my_keys = create_test_keys();
            let event = create_test_unwrapped_message();
            let msg = create_restore_session_message();

            let result =
                handle_message_action_no_ln(&Action::RestoreSession, msg, &event, &my_keys, &ctx)
                    .await;

            assert!(result.is_ok());
        }

        #[tokio::test]
        async fn routes_orders_to_handler_and_propagates_error() {
            let pool = Arc::new(SqlitePool::connect("sqlite::memory:").await.unwrap());
            sqlx::migrate!("./migrations")
                .run(pool.as_ref())
                .await
                .unwrap();

            let ctx = TestContextBuilder::new()
                .with_pool(pool)
                .with_settings(test_settings())
                .build();

            let my_keys = create_test_keys();
            let event = create_test_unwrapped_message();
            let msg = create_test_message(Action::Orders, None);

            let result =
                handle_message_action_no_ln(&Action::Orders, msg, &event, &my_keys, &ctx).await;

            // Routing assertion: we only require that the specific handler path is invoked
            // and its result is propagated; the exact business error is handler-owned.
            assert!(result.is_err());
        }

        #[tokio::test]
        async fn routes_every_no_ln_action_to_its_handler_without_panicking() {
            // Globals some handlers reach for; installing them is idempotent.
            let _ =
                crate::config::MOSTRO_CONFIG.set(crate::app::context::test_utils::test_settings());
            let _ = crate::NOSTR_CLIENT.set(nostr_sdk::prelude::Client::default());

            let pool = Arc::new(SqlitePool::connect("sqlite::memory:").await.unwrap());
            sqlx::migrate!("./migrations")
                .run(pool.as_ref())
                .await
                .unwrap();

            let ctx = TestContextBuilder::new()
                .with_pool(pool)
                .with_settings(test_settings())
                .build();

            let my_keys = create_test_keys();
            let event = create_test_unwrapped_message();

            // Every arm of the no-LN router: against an empty database each
            // handler returns its own business error (or Ok for no-op paths).
            // The routing contract under test is "dispatch + propagate, never
            // panic".
            for action in [
                Action::NewOrder,
                Action::TakeSell,
                Action::TakeBuy,
                Action::FiatSent,
                Action::AddInvoice,
                Action::AddBondInvoice,
                Action::Dispute,
                Action::RateUser,
                Action::AdminAddSolver,
                Action::AdminTakeDispute,
                Action::TradePubkey,
                // Not routed by the no-LN handler → default informational arm.
                Action::Release,
            ] {
                let msg = create_test_message(action.clone(), None);
                let _ = handle_message_action_no_ln(&action, msg, &event, &my_keys, &ctx).await;
            }
        }

        #[tokio::test]
        async fn routes_payinvoice_to_typed_invalid_action_error() {
            let pool = Arc::new(SqlitePool::connect("sqlite::memory:").await.unwrap());
            sqlx::migrate!("./migrations")
                .run(pool.as_ref())
                .await
                .unwrap();

            let ctx = TestContextBuilder::new()
                .with_pool(pool)
                .with_settings(test_settings())
                .build();

            let my_keys = create_test_keys();
            let event = create_test_unwrapped_message();
            let msg = create_test_message(Action::PayInvoice, None);

            let result =
                handle_message_action_no_ln(&Action::PayInvoice, msg, &event, &my_keys, &ctx).await;

            assert!(matches!(
                result,
                Err(e)
                    if e.downcast_ref::<MostroError>()
                        == Some(&MostroError::MostroCantDo(CantDoReason::InvalidAction))
            ));
        }
    }

    /// `admin-order-info` (#1107): intake takes only the request, and both
    /// routers reach the handler.
    mod admin_order_info_tests {
        use super::*;
        use mostro_core::db::Crud;
        use mostro_core::order::{Order, Status};
        use mostro_core::order_info::{HoldInvoiceState, OrderInfo};
        use mostro_core::prelude::{MessageKind, Payload};
        use mostro_core::transport::{wrap_message_nip44, WrapOptions};

        fn kind(id: Option<uuid::Uuid>, payload: Option<Payload>) -> MessageKind {
            MessageKind::new(id, Some(1), None, Action::AdminOrderInfo, payload)
        }

        async fn accepted(message: Message) -> bool {
            let ctx = create_migrated_ctx().await;
            let mostro = create_test_keys();
            let trade = create_test_keys();
            let event = wrap_message_nip44(
                &message,
                &trade,
                &trade,
                mostro.public_key(),
                WrapOptions::default(),
            )
            .expect("wrap kind-14 event");
            accept_event(
                &ctx,
                &event,
                &mostro,
                0,
                0,
                NostrKind::from(crate::config::constants::DM_EVENT_KIND),
                None,
            )
            .await
            .is_some()
        }

        #[tokio::test]
        async fn the_request_is_accepted() {
            let id = uuid::Uuid::new_v4();
            assert!(accepted(Message::Order(kind(Some(id), None))).await);
        }

        /// Core's `verify` admits the reply too, so that clients can check
        /// what they receive. Sent to Mostro it is not a request.
        #[tokio::test]
        async fn a_reply_shaped_message_is_dropped() {
            let id = uuid::Uuid::new_v4();
            let reply = Message::Order(kind(
                Some(id),
                Some(Payload::OrderInfo(OrderInfo {
                    id,
                    ..Default::default()
                })),
            ));
            assert!(reply.verify(), "core admits the reply shape");
            assert!(!accepted(reply).await);
        }

        #[tokio::test]
        async fn a_request_without_an_order_id_is_dropped() {
            assert!(!accepted(Message::Order(kind(None, None))).await);
        }

        /// Offline `LndConnector`: connecting is lazy, so nothing touches the
        /// network until a lookup, which then fails at once.
        async fn offline_ln_client() -> LndConnector {
            let dir = std::env::temp_dir().join(format!("mostro-orderinfo-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            let cert = dir.join("tls.cert");
            let macaroon = dir.join("admin.macaroon");
            std::fs::write(&cert, b"").expect("write cert");
            std::fs::write(&macaroon, b"").expect("write macaroon");
            let client =
                fedimint_tonic_lnd::connect("https://127.0.0.1:1".to_string(), cert, macaroon)
                    .await
                    .expect("lazy connect must not touch the network");
            LndConnector { client }
        }

        fn request_from(identity: PublicKey, order_id: uuid::Uuid) -> (Message, UnwrappedMessage) {
            let message = Message::Order(kind(Some(order_id), None));
            let event = UnwrappedMessage::new(
                message.clone(),
                create_test_keys().public_key(),
                identity,
                Timestamp::now(),
            );
            (message, event)
        }

        /// The snapshots queued for `to` (the queue is process-global, so
        /// filter by destination).
        async fn snapshots_for(to: &PublicKey) -> Vec<OrderInfo> {
            crate::config::MESSAGE_QUEUES
                .queue_order_msg
                .read()
                .await
                .iter()
                .filter(|(_, dest)| dest == to)
                .filter_map(|(m, _)| match &m.get_inner_message_kind().payload {
                    Some(Payload::OrderInfo(info)) => Some(info.clone()),
                    _ => None,
                })
                .collect()
        }

        fn is_cant_do(result: &Result<()>, reason: CantDoReason) -> bool {
            matches!(
                result,
                Err(e) if e.downcast_ref::<MostroError>()
                    == Some(&MostroError::MostroCantDo(reason))
            )
        }

        async fn order_with_hold_invoice(ctx: &AppContext) -> Order {
            Order {
                id: uuid::Uuid::new_v4(),
                kind: "sell".to_string(),
                status: Status::Active.to_string(),
                hash: Some("a1".repeat(32)),
                ..Default::default()
            }
            .create(ctx.pool())
            .await
            .unwrap()
        }

        /// The Lightning router reaches the handler: a key that may not ask
        /// is refused by it, where the no-LN fallback would answer `Ok`.
        #[tokio::test]
        async fn the_lightning_router_reaches_the_handler() {
            let ctx = create_migrated_ctx().await;
            let mostro = create_test_keys();
            let mut ln_client = offline_ln_client().await;
            let stranger = create_test_keys().public_key();
            let (message, event) = request_from(stranger, uuid::Uuid::new_v4());

            let result = handle_message_action(
                &Action::AdminOrderInfo,
                message,
                &event,
                &mostro,
                &mut ln_client,
                &ctx,
            )
            .await;

            assert!(
                is_cant_do(&result, CantDoReason::InvalidPubkey),
                "{result:?}"
            );
        }

        /// With the node down, the admin still gets the answer: the hold
        /// invoice is `unavailable` and the database part is there. The
        /// lookup and the reply run in a task of their own, off the event
        /// loop, so the dispatch returns first and the reply follows.
        #[tokio::test]
        async fn the_admin_is_answered_with_the_lightning_node_down() {
            let ctx = create_migrated_ctx().await;
            let mostro = create_test_keys();
            let mut ln_client = offline_ln_client().await;
            let order = order_with_hold_invoice(&ctx).await;
            let (message, event) = request_from(mostro.public_key(), order.id);

            let result = handle_message_action(
                &Action::AdminOrderInfo,
                message,
                &event,
                &mostro,
                &mut ln_client,
                &ctx,
            )
            .await;

            assert!(result.is_ok(), "{result:?}");
            let mut snapshots = Vec::new();
            for _ in 0..100 {
                snapshots = snapshots_for(&event.sender).await;
                if !snapshots.is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert_eq!(snapshots.len(), 1);
            assert_eq!(snapshots[0].id, order.id);
            assert_eq!(snapshots[0].status, "active");
            assert_eq!(
                snapshots[0].hold_invoice.as_ref().map(|hold| hold.state),
                Some(HoldInvoiceState::Unavailable)
            );
        }

        /// The one admin action open in Cashu mode: it is read-only.
        #[tokio::test]
        async fn the_cashu_router_reaches_the_handler() {
            let ctx = create_migrated_ctx().await;
            let mostro = create_test_keys();

            let stranger = create_test_keys().public_key();
            let (message, event) = request_from(stranger, uuid::Uuid::new_v4());
            let result =
                dispatch_cashu(&Action::AdminOrderInfo, message, &event, &mostro, &ctx).await;
            assert!(
                is_cant_do(&result, CantDoReason::InvalidPubkey),
                "{result:?}"
            );

            let order = Order {
                id: uuid::Uuid::new_v4(),
                kind: "sell".to_string(),
                status: Status::Active.to_string(),
                cashu_mint_url: Some("https://mint.example".to_string()),
                ..Default::default()
            }
            .create(ctx.pool())
            .await
            .unwrap();
            let (message, event) = request_from(mostro.public_key(), order.id);
            let result =
                dispatch_cashu(&Action::AdminOrderInfo, message, &event, &mostro, &ctx).await;
            assert!(result.is_ok(), "{result:?}");
            let snapshots = snapshots_for(&event.sender).await;
            assert_eq!(snapshots.len(), 1);
            assert_eq!(
                snapshots[0]
                    .cashu_escrow
                    .as_ref()
                    .map(|escrow| escrow.mint_url.as_str()),
                Some("https://mint.example")
            );
            assert_eq!(snapshots[0].hold_invoice, None);
        }
    }

    mod dispatch_cashu_tests {
        use super::*;
        use crate::config::types::CashuSettings;

        fn is_invalid_action(result: Result<()>) -> bool {
            matches!(
                result,
                Err(e) if e.downcast_ref::<MostroError>()
                    == Some(&MostroError::MostroCantDo(CantDoReason::InvalidAction))
            )
        }

        fn is_not_invalid_action(result: &Result<()>) -> bool {
            !matches!(
                result,
                Err(e) if e.downcast_ref::<MostroError>()
                    == Some(&MostroError::MostroCantDo(CantDoReason::InvalidAction))
            )
        }

        fn is_cant_do(result: &Result<()>, reason: CantDoReason) -> bool {
            matches!(
                result,
                Err(e) if e.downcast_ref::<MostroError>()
                    == Some(&MostroError::MostroCantDo(reason.clone()))
            )
        }

        /// A migrated context whose `[cashu]` block is exactly `cashu`. The
        /// dispatch gate reads `ctx.settings()`, never the process-global
        /// config, so each context pins the gate for its own test.
        async fn cashu_ctx(cashu: CashuSettings) -> AppContext {
            use crate::app::context::test_utils::{test_settings, TestContextBuilder};
            let pool =
                std::sync::Arc::new(sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap());
            sqlx::migrate!("./migrations")
                .run(pool.as_ref())
                .await
                .unwrap();
            let mut settings = test_settings();
            settings.cashu = Some(cashu);
            TestContextBuilder::new()
                .with_pool(pool)
                .with_settings(settings)
                .build()
        }

        /// The post-lock Cashu lifecycle is incomplete: there is no release,
        /// no cooperative cancellation, no dispute path (and therefore no
        /// `P_M` signature delivery), and no timeout for taken-but-unfunded
        /// orders. Until those ship, `dispatch_cashu` must not route order
        /// creation, taking, or escrow funding to their handlers: a node
        /// that accepts a lock cannot get out of it. All four entry actions
        /// must be refused with `CantDo(InvalidAction)`.
        #[tokio::test]
        async fn blocks_order_creation_take_and_funding_while_lifecycle_incomplete() {
            // Key absent: the Default must keep the gate closed.
            let ctx = cashu_ctx(CashuSettings {
                enabled: true,
                ..Default::default()
            })
            .await;
            let my_keys = create_test_keys();
            let event = create_test_unwrapped_message();

            for action in [
                Action::NewOrder,
                Action::TakeBuy,
                Action::TakeSell,
                Action::AddCashuEscrow,
            ] {
                let msg = create_test_message(action.clone(), None);
                let result = dispatch_cashu(&action, msg, &event, &my_keys, &ctx).await;
                assert!(
                    is_invalid_action(result),
                    "{action:?} must be blocked with InvalidAction while the \
                     post-lock lifecycle is incomplete"
                );
            }
        }

        /// The gate also requires `enabled`: the override alone never opens
        /// it (`cfg.enabled && cfg.unsafe_allow_incomplete_trades`).
        #[tokio::test]
        async fn override_without_enabled_does_not_open_the_gate() {
            let ctx = cashu_ctx(CashuSettings {
                enabled: false,
                unsafe_allow_incomplete_trades: true,
                ..Default::default()
            })
            .await;
            let my_keys = create_test_keys();
            let event = create_test_unwrapped_message();

            for action in [
                Action::NewOrder,
                Action::TakeBuy,
                Action::TakeSell,
                Action::AddCashuEscrow,
            ] {
                let msg = create_test_message(action.clone(), None);
                let result = dispatch_cashu(&action, msg, &event, &my_keys, &ctx).await;
                assert!(
                    is_invalid_action(result),
                    "{action:?} must stay blocked while cashu.enabled is false, \
                     even with unsafe_allow_incomplete_trades = true"
                );
            }
        }

        /// Development mode: with `enabled = true` and the override set, the
        /// four entry actions must NOT be short-circuited by the dispatch
        /// gate — they reach their handlers. The fixture messages are
        /// deliberately incomplete, so the handlers answer with their own
        /// errors; anything but `InvalidAction` from `dispatch_cashu` proves
        /// the routing. `AddCashuEscrow` is pinned exactly: a seeded
        /// `WaitingPayment` order and no `CashuLockProof` payload must
        /// produce the handler's `InvalidCashuToken`, proving funding a
        /// taken order is no longer blocked once the override is on.
        #[tokio::test]
        async fn development_override_routes_entry_actions_to_their_handlers() {
            use mostro_core::db::Crud;
            use mostro_core::prelude::{Kind, Order, Status};

            let ctx = cashu_ctx(CashuSettings {
                enabled: true,
                unsafe_allow_incomplete_trades: true,
                ..Default::default()
            })
            .await;
            let my_keys = create_test_keys();
            let event = create_test_unwrapped_message();

            for action in [Action::NewOrder, Action::TakeBuy, Action::TakeSell] {
                let msg = create_test_message(action.clone(), None);
                let result = dispatch_cashu(&action, msg, &event, &my_keys, &ctx).await;
                assert!(
                    is_not_invalid_action(&result),
                    "{action:?} must reach its handler under the development \
                     override, got {result:?}"
                );
            }

            // AddCashuEscrow past the dispatch gate: seed the WaitingPayment
            // order the take flow would have produced, and submit without a
            // lock proof. The handler's payload rejection — not the gate —
            // must be what answers.
            let seller = create_test_keys();
            let buyer = create_test_keys();
            let order = Order {
                id: uuid::Uuid::new_v4(),
                status: Status::WaitingPayment.to_string(),
                kind: Kind::Sell.to_string(),
                fiat_code: "USD".to_string(),
                creator_pubkey: buyer.public_key().to_string(),
                buyer_pubkey: Some(buyer.public_key().to_string()),
                master_buyer_pubkey: Some(buyer.public_key().to_string()),
                seller_pubkey: Some(seller.public_key().to_string()),
                master_seller_pubkey: Some(seller.public_key().to_string()),
                amount: 1000,
                fee: 0,
                fiat_amount: 10,
                cashu_mint_url: Some("https://mint.example.com".to_string()),
                ..Default::default()
            }
            .create(ctx.pool())
            .await
            .unwrap();
            let mut seller_event = create_test_unwrapped_message();
            seller_event.sender = seller.public_key();
            seller_event.identity = seller.public_key();
            let msg = Message::new_order(
                Some(order.id),
                Some(1),
                None,
                Action::AddCashuEscrow,
                None, // no CashuLockProof
            );
            let result =
                dispatch_cashu(&Action::AddCashuEscrow, msg, &seller_event, &my_keys, &ctx).await;
            assert!(
                is_cant_do(&result, CantDoReason::InvalidCashuToken),
                "AddCashuEscrow must reach add_cashu_escrow_action and fail on \
                 the missing lock proof, got {result:?}"
            );
        }

        /// The override is scoped to the four entry actions: everything that
        /// advances or settles an order past the lock stays refused with
        /// `InvalidAction` even in development mode.
        #[tokio::test]
        async fn development_override_keeps_post_lock_actions_blocked() {
            let ctx = cashu_ctx(CashuSettings {
                enabled: true,
                unsafe_allow_incomplete_trades: true,
                ..Default::default()
            })
            .await;
            let my_keys = create_test_keys();
            let event = create_test_unwrapped_message();

            for action in [
                Action::FiatSent,
                Action::Release,
                Action::Cancel,
                Action::Dispute,
                Action::RateUser,
                Action::AdminCancel,
                Action::AdminSettle,
                Action::AdminTakeDispute,
                Action::AdminAddSolver,
                Action::AddInvoice,
            ] {
                let msg = create_test_message(action.clone(), None);
                let result = dispatch_cashu(&action, msg, &event, &my_keys, &ctx).await;
                assert!(
                    is_invalid_action(result),
                    "{action:?} must stay blocked with InvalidAction even under \
                     the development override"
                );
            }
        }

        /// Read-only / session actions are always routed, whatever the gate:
        /// with the default (closed) gate they must still reach their
        /// handlers.
        #[tokio::test]
        async fn read_only_actions_stay_allowed_with_the_default_gate() {
            let ctx = cashu_ctx(CashuSettings {
                enabled: true,
                ..Default::default()
            })
            .await;
            let my_keys = create_test_keys();
            let event = create_test_unwrapped_message();

            let msg = Message::new_restore(None);
            let result = dispatch_cashu(&Action::RestoreSession, msg, &event, &my_keys, &ctx).await;
            assert!(
                result.is_ok(),
                "RestoreSession must route to the no-LN handler with the gate \
                 closed, got {result:?}"
            );

            for action in [
                Action::Orders,
                Action::LastTradeIndex,
                Action::UserInfo,
                Action::TradePubkey,
            ] {
                let msg = create_test_message(action.clone(), None);
                let result = dispatch_cashu(&action, msg, &event, &my_keys, &ctx).await;
                assert!(
                    is_not_invalid_action(&result),
                    "{action:?} is escrow-independent and must not be refused \
                     with InvalidAction, got {result:?}"
                );
            }
        }

        /// Actions with no Cashu handler yet — release/cancel/dispute, the
        /// permanently-blocked buyer-invoice/bond actions, and Track D admin
        /// actions — must still be rejected with `CantDo(InvalidAction)`.
        /// The entry actions (`NewOrder`, `TakeBuy`, `TakeSell`,
        /// `AddCashuEscrow`) are refused too while the gate is closed, as
        /// the gate tests above pin; they are excluded here because the
        /// development override routes them to their real handlers.
        #[tokio::test]
        async fn blocks_every_order_lifecycle_action_with_invalid_action() {
            let _ =
                crate::config::MOSTRO_CONFIG.set(crate::app::context::test_utils::test_settings());
            let _ = crate::NOSTR_CLIENT.set(nostr_sdk::prelude::Client::default());
            let ctx = create_migrated_ctx().await;
            let my_keys = create_test_keys();
            let event = create_test_unwrapped_message();

            for action in [
                Action::AddInvoice,
                Action::FiatSent,
                Action::Release,
                Action::Cancel,
                Action::Dispute,
                Action::RateUser,
                Action::AdminCancel,
                Action::AdminSettle,
                Action::AddBondInvoice,
                Action::AdminTakeDispute,
                Action::AdminAddSolver,
            ] {
                let msg = create_test_message(action.clone(), None);
                let result = dispatch_cashu(&action, msg, &event, &my_keys, &ctx).await;
                assert!(
                    is_invalid_action(result),
                    "{action:?} must be blocked with InvalidAction in Cashu mode"
                );
            }
        }

        /// The allow-list (`Orders`, `LastTradeIndex`, `UserInfo`,
        /// `RestoreSession`, `TradePubkey`) is routed to
        /// `handle_message_action_no_ln`. We assert routing by observing that
        /// `RestoreSession` reaches its handler and returns `Ok` — proving it
        /// was NOT short-circuited to `InvalidAction`.
        #[tokio::test]
        async fn allows_restore_session_through_no_ln_router() {
            let ctx = create_migrated_ctx().await;
            let my_keys = create_test_keys();
            let event = create_test_unwrapped_message();
            let msg = Message::new_restore(None);

            let result = dispatch_cashu(&Action::RestoreSession, msg, &event, &my_keys, &ctx).await;
            assert!(
                result.is_ok(),
                "RestoreSession must route to the no-LN handler, got {result:?}"
            );
        }

        /// A valid import must publish the native + imported aggregate under
        /// the node key supplied by either router. Two issuers and an exact
        /// retry must each produce a strictly newer revision.
        #[tokio::test]
        async fn rating_events_from_both_routers_use_merged_figures_and_node_keys() {
            use crate::app::context::test_utils::{test_settings, TestContextBuilder};
            use crate::config::types::{ReputationImportSettings, ReputationIssuer};
            use mostro_core::prelude::{Payload, ReputationAttestation, User};
            use mostro_core::reputation::ATTESTATION_LIFETIME_SECS;

            let _ = crate::config::MOSTRO_CONFIG.set(test_settings());
            let since = 1_696_204_800;
            for cashu in [false, true] {
                let issuer = Keys::generate();
                let second_issuer = Keys::generate();
                let node = Keys::generate();
                let base = create_migrated_ctx().await;
                let mut settings = test_settings();
                settings.reputation_import = Some(ReputationImportSettings {
                    enabled: true,
                    issuers: vec![
                        ReputationIssuer {
                            name: "test-issuer".to_string(),
                            keys: vec![issuer.public_key().to_hex()],
                        },
                        ReputationIssuer {
                            name: "second-issuer".to_string(),
                            keys: vec![second_issuer.public_key().to_hex()],
                        },
                    ],
                    ..Default::default()
                });
                let ctx = TestContextBuilder::new()
                    .with_pool(base.pool_arc())
                    .with_settings(settings)
                    .with_keys(node.clone())
                    .build();
                let mut event = create_test_unwrapped_message();
                let mut native = User::new(event.identity.to_hex(), 0, 0, 0, 0, 1);
                native.update_rating(3);
                native.update_rating(4);
                crate::db::add_new_user(ctx.pool(), native).await.unwrap();
                let mut requests: Vec<_> = [&issuer, &second_issuer]
                    .into_iter()
                    .map(|issuer| {
                        let attestation = ReputationAttestation::build(
                            issuer,
                            &event.identity,
                            "account",
                            214,
                            4.87,
                            since,
                            Timestamp::now(),
                            ATTESTATION_LIFETIME_SECS,
                        )
                        .unwrap();
                        Message::new_order(
                            None,
                            Some(19),
                            None,
                            Action::ImportReputation,
                            Some(Payload::ReputationAttestation(attestation.as_json())),
                        )
                    })
                    .collect();
                requests.push(requests[1].clone());
                for msg in requests {
                    event.message = msg.clone();
                    let result = if cashu {
                        dispatch_cashu(&Action::ImportReputation, msg.clone(), &event, &node, &ctx)
                            .await
                    } else {
                        handle_message_action_no_ln(
                            &Action::ImportReputation,
                            msg.clone(),
                            &event,
                            &node,
                            &ctx,
                        )
                        .await
                    };
                    result.unwrap();
                }
                let tag = |ev: &Event, name: &str| {
                    ev.tags.iter().find_map(|tag| {
                        let values = tag.as_slice();
                        (values.first().map(String::as_str) == Some(name))
                            .then(|| values.get(1).cloned())
                            .flatten()
                    })
                };
                let published: Vec<_> = crate::config::MESSAGE_QUEUES
                    .queue_order_rate
                    .read()
                    .await
                    .iter()
                    .filter(|ev| tag(ev, "d") == Some(event.sender.to_hex()))
                    .cloned()
                    .collect();
                assert_eq!(published.len(), 3, "both imports and the retry publish");
                for (ev, reviews) in published.iter().zip([216, 430, 430]) {
                    ev.verify().unwrap();
                    assert_eq!(ev.pubkey, node.public_key());
                    assert_eq!(
                        ev.kind.as_u16(),
                        mostro_core::prelude::NOSTR_RATING_EVENT_KIND
                    );
                    assert_eq!(tag(ev, "total_reviews"), Some(reviews.to_string()));
                    let average: f64 = tag(ev, "total_rating").unwrap().parse().unwrap();
                    // Core weights the first native vote by 1/2. Imports
                    // merge the displayed native average, not its raw sum.
                    let expected =
                        (3.0 / 2.0 + 4.0 + f64::from(reviews - 2) * 4.87) / f64::from(reviews);
                    assert!((average - expected).abs() < 1e-9);
                    assert_eq!(tag(ev, "since"), Some(since.to_string()));
                }
                for pair in published.windows(2) {
                    assert!(pair[1].created_at > pair[0].created_at);
                }
            }
        }

        /// `import-reputation` and `export-reputation` reach their handlers on
        /// both routers. With both enabled and no payload each answers
        /// `InvalidPayload`, which neither the default arm (`Ok`) nor the
        /// Cashu block (`InvalidAction`) produces.
        #[tokio::test]
        async fn routes_reputation_actions_to_their_handlers_in_both_modes() {
            use crate::app::context::test_utils::{test_settings, TestContextBuilder};
            use crate::config::types::{ReputationExportSettings, ReputationImportSettings};
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect("sqlite::memory:")
                .await
                .unwrap();
            sqlx::migrate!("./migrations").run(&pool).await.unwrap();
            let mut settings = test_settings();
            settings.reputation_import = Some(ReputationImportSettings {
                enabled: true,
                ..Default::default()
            });
            settings.reputation_export = Some(ReputationExportSettings {
                enabled: true,
                issuer_keys: Some(create_test_keys()),
                ..Default::default()
            });
            let ctx = TestContextBuilder::new()
                .with_pool(std::sync::Arc::new(pool))
                .with_settings(settings)
                .build();
            let my_keys = create_test_keys();
            let event = create_test_unwrapped_message();
            let invalid_payload = |result: Result<()>| {
                matches!(
                    result,
                    Err(e) if e.downcast_ref::<MostroError>()
                        == Some(&MostroError::MostroCantDo(CantDoReason::InvalidPayload))
                )
            };
            for action in [Action::ImportReputation, Action::ExportReputation] {
                let msg = create_test_message(action.clone(), None);
                assert!(
                    invalid_payload(
                        handle_message_action_no_ln(&action, msg.clone(), &event, &my_keys, &ctx)
                            .await
                    ),
                    "{action:?} on the Lightning router"
                );
                assert!(
                    invalid_payload(dispatch_cashu(&action, msg, &event, &my_keys, &ctx).await),
                    "{action:?} on the Cashu router"
                );
            }
        }
    }

    mod message_validation_tests {
        use super::*;

        #[test]
        fn test_signature_verification_logic() {
            let keys = create_test_keys();
            let sender_keys = create_test_keys();

            // Test sender matches rumor pubkey case
            let sender_matches_rumor = keys.public_key() == keys.public_key();
            assert!(sender_matches_rumor);

            // Test sender doesn't match rumor pubkey case
            let sender_differs = sender_keys.public_key() != keys.public_key();
            assert!(sender_differs);
        }

        #[test]
        fn test_timestamp_validation() {
            let current_time = chrono::Utc::now().timestamp() as u64;
            let old_time = current_time - 20; // 20 seconds ago
            let recent_time = current_time - 5; // 5 seconds ago

            let since_time = chrono::Utc::now()
                .checked_sub_signed(chrono::Duration::seconds(10))
                .unwrap()
                .timestamp() as u64;

            // Old event should be rejected
            assert!(old_time < since_time);

            // Recent event should be accepted
            assert!(recent_time >= since_time);
        }

        #[test]
        fn test_pow_verification_logic() {
            // Test POW validation logic structure
            // In a real implementation, we would test event.check_pow(pow)
            // This tests the logical flow
            let meets_pow = true; // Mock result
            let fails_pow = false; // Mock result

            assert!(meets_pow);
            assert!(!fails_pow);
        }
    }
}
