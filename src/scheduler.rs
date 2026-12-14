use crate::app::bond;
use crate::app::cancel::{
    cancel_escrow_idempotent, decide_escrow_cancel, CancelLightning, EscrowCancelDecision,
};
use crate::app::context::AppContext;
use crate::app::dev_fee::{dev_fee_payments_enabled, run_dev_fee_cycle};
use crate::app::release::{do_payment, reconcile_inflight_payout};
use crate::config;
use crate::db::*;
use crate::escrow::EscrowBackend;
use crate::lightning::LndConnector;
use crate::price::PriceManager;
use crate::util;
use crate::LN_STATUS;
use crate::{Keys, PublicKey};
use fedimint_tonic_lnd::lnrpc::invoice::InvoiceState;

use chrono::{TimeDelta, Utc};
use config::*;
use mostro_core::db::Crud;
use mostro_core::prelude::*;
use nostr_sdk::prelude::EventBuilder;
use nostr_sdk::prelude::{FinalizeEvent, Kind as NostrKind, Nip65Tag, Tag};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{error, info, warn};
use util::{enqueue_order_msg, get_nostr_relays, send_dm, update_order_event};

pub async fn start_scheduler(ctx: AppContext) {
    info!("Creating scheduler");

    // Mode-agnostic jobs run in both Lightning and Cashu mode.
    job_expire_pending_older_orders(ctx.clone()).await;
    job_update_rate_events(ctx.clone()).await;

    // Lightning-only jobs: they settle/cancel hold invoices, retry LN
    // payments, pay the dev fee over LN, and service anti-abuse bonds — all of
    // which require an LND node that Cashu mode never initialises (CF-5).
    // Bonds are additionally mutually exclusive with Cashu mode (CF-1). Gating
    // the spawns here keeps them from calling `LndConnector::new()` on a node
    // that has no LND. Lightning mode is unaffected (`is_cashu_enabled()` is
    // `false`, so every job below still starts exactly as before).
    if !Settings::is_cashu_enabled() {
        job_lnd_sync_monitor(ctx.clone()).await;
        job_cancel_orders(ctx.clone()).await;
        job_enforce_escrow_deadline(ctx.clone()).await;
        // Maker bonds only exist with bonds on for the maker side, which
        // Cashu mode excludes (CF-1).
        if bond::maker_bond_required() {
            job_enforce_maker_bond_deadline(ctx.clone()).await;
        }
        job_retry_failed_payments(ctx.clone()).await;
        job_reconcile_inflight_payouts(ctx.clone()).await;
        job_process_dev_fee_payment(ctx.clone()).await;
        job_process_bond_payouts(ctx.clone()).await;
        job_reconcile_stranded_maker_bonds(ctx.clone()).await;
        job_reconcile_stranded_taker_bonds(ctx.clone()).await;
        job_retry_pending_bond_settles(ctx.clone()).await;
        job_expire_unpaid_maker_bonds(ctx.clone()).await;
    }

    // Mode-agnostic jobs.
    job_orderbook_reconciler(ctx.clone()).await;
    job_info_event_send(ctx.clone()).await;
    job_health_event_send(ctx.clone()).await;
    job_relay_list(ctx.clone()).await;
    job_update_bitcoin_prices().await;
    job_flush_messages_queue(ctx.clone()).await;
    job_refresh_active_pubkeys(ctx.clone()).await;

    info!("Scheduler Started");
}

/// Periodically rebuild the protocol-v2 anti-spam gate's active-trade-pubkey
/// cache from the DB (spec §6 Phase 2). Status mutations are scattered across
/// many handlers with no single choke-point, so a periodic full reload is the
/// robust, low-coupling refresh strategy. The event loop also adds a key the
/// moment it accepts a create or take (#857); this rebuild is what prunes keys
/// whose orders have gone terminal.
async fn job_refresh_active_pubkeys(ctx: AppContext) {
    let interval = ctx.settings().mostro.active_pubkeys_refresh_interval.max(1);
    tokio::spawn(async move {
        loop {
            let gate = crate::spam_gate::SpamGate::global();
            // Before the DB read, so keys the event loop adds while it runs
            // survive this snapshot (#857).
            let mark = gate.map(|gate| gate.begin_rebuild());
            match find_active_trade_pubkeys(ctx.pool()).await {
                Ok(keys) => {
                    if let (Some(gate), Some(mark)) = (gate, mark) {
                        let n = keys.len();
                        gate.finish_rebuild(mark, keys);
                        tracing::debug!(
                            "spam_gate: refreshed active-trade-pubkey cache ({n} keys)"
                        );
                    }
                }
                Err(e) => {
                    warn!("spam_gate: failed to refresh active-trade-pubkey cache: {e}")
                }
            }
            tokio::time::sleep(tokio::time::Duration::from_secs(interval)).await;
        }
    });
}

async fn job_flush_messages_queue(ctx: AppContext) {
    // Clone for closure owning with Arc
    let order_msg_list = MESSAGE_QUEUES.queue_order_msg.clone();
    // Clone for closure owning with Arc
    let cantdo_msg_list = MESSAGE_QUEUES.queue_order_cantdo.clone();
    // Clone for closure owning with Arc
    let restore_session_msg_list = MESSAGE_QUEUES.queue_restore_session_msg.clone();
    let sender_keys = ctx.keys().clone();

    // Helper function to send messages
    async fn send_messages(
        msg_list: Arc<RwLock<Vec<(Message, PublicKey)>>>,
        sender_keys: Keys,
        retries: &mut usize,
    ) {
        if !msg_list.read().await.is_empty() {
            let (message, destination_key) = msg_list.read().await[0].clone();
            match message.as_json() {
                Ok(msg) => {
                    if let Err(e) = send_dm(destination_key, &sender_keys, &msg, None).await {
                        error!("Failed to send message: {}", e);
                        *retries += 1;
                    } else {
                        *retries = 0;
                        msg_list.write().await.remove(0);
                    }
                }
                Err(e) => error!("Failed to parse message: {}", e),
            }
            if *retries > 3 {
                *retries = 0; // Reset retries after removing message
                msg_list.write().await.remove(0);
            }
        }
    }

    // Spawn a new task to flush the messages queue
    tokio::spawn(async move {
        let mut retries_messages = 0;
        let mut retries_cantdo_messages = 0;
        let mut retries_restore_session_messages = 0;

        loop {
            send_messages(
                order_msg_list.clone(),
                sender_keys.clone(),
                &mut retries_messages,
            )
            .await;
            send_messages(
                cantdo_msg_list.clone(),
                sender_keys.clone(),
                &mut retries_cantdo_messages,
            )
            .await;
            send_messages(
                restore_session_msg_list.clone(),
                sender_keys.clone(),
                &mut retries_restore_session_messages,
            )
            .await;

            tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;
        }
    });
}

async fn job_relay_list(ctx: AppContext) {
    let mostro_keys = ctx.keys().clone();
    let client = ctx.nostr_client().clone();
    let interval = ctx.settings().mostro.publish_relays_interval as u64;

    tokio::spawn(async move {
        loop {
            info!("Sending Mostro relay list");
            if let Some(relays) = get_nostr_relays().await {
                let mut relay_tags: Vec<Tag> = vec![];

                for (_, r) in relays.iter() {
                    if r.status().is_connected() {
                        relay_tags.push(
                            Nip65Tag::RelayMetadata {
                                relay_url: r.url().clone(),
                                metadata: None,
                            }
                            .into(),
                        )
                    }
                }
                if let Ok(relay_ev) = EventBuilder::new(NostrKind::RelayList, "")
                    .tags(relay_tags)
                    .finalize(&mostro_keys)
                {
                    let _ = client.send_event(&relay_ev).await;
                }
            }
            tokio::time::sleep(tokio::time::Duration::from_secs(interval)).await;
        }
    });
}

/// Why the info-event job woke up: the regular interval elapsed, or the
/// maintenance flag changed and the `maintenance_mode` tag must go out now.
#[derive(Debug, PartialEq, Eq)]
enum InfoWake {
    Interval,
    MaintenanceChanged,
}

/// Wait for whichever comes first: the publish interval or a maintenance
/// flag change. Split out of `job_info_event_send` so the wake-up rule is
/// unit-testable without a nostr client.
async fn wait_for_info_wake(
    interval: tokio::time::Duration,
    maintenance: &crate::app::maintenance::MaintenanceState,
) -> InfoWake {
    tokio::select! {
        _ = tokio::time::sleep(interval) => InfoWake::Interval,
        _ = maintenance.changed() => InfoWake::MaintenanceChanged,
    }
}

/// The value of the info event's `maintenance_mode` tag: whether the node
/// refuses `NewOrder`, `TakeBuy` and `TakeSell` right now. That is the
/// operator's maintenance flag, or a Cashu node whose entry gate is closed
/// (`[cashu].unsafe_allow_incomplete_trades` off): it refuses the same three
/// actions, so clients must be able to warn users the same way.
fn info_maintenance_tag(ctx: &AppContext) -> bool {
    ctx.maintenance().is_enabled() || crate::app::cashu_entry_gate_closed(ctx)
}

/// Build the info event (kind 38385) the node publishes right now. The one
/// place `job_info_event_send` gets its event from, so the tags it carries
/// (`maintenance_mode` among them) are the ones the tests pin.
fn build_info_event(
    ctx: &AppContext,
    escrow: crate::nip33::InfoEscrow<'_>,
) -> Result<nostr_sdk::prelude::Event, nostr::error::Error> {
    let keys = ctx.keys();
    let tags = crate::nip33::info_to_tags(escrow, info_maintenance_tag(ctx));
    crate::nip33::new_info_event(keys, "", keys.public_key().to_string(), tags)
}

async fn job_info_event_send(ctx: AppContext) {
    let client = ctx.nostr_client().clone();
    let maintenance = ctx.maintenance().clone();
    let tag_ctx = ctx.clone();
    let interval = ctx.settings().mostro.publish_mostro_info_interval as u64;
    // A node runs exactly one escrow backend; the info event advertises it.
    // Cashu mode has no LND, so it describes the mint instead of `LN_STATUS`.
    let escrow = match Settings::get_cashu().filter(|cashu| cashu.enabled) {
        Some(cashu) => crate::nip33::InfoEscrow::Cashu(cashu),
        None => match LN_STATUS.get() {
            Some(ln_status) => crate::nip33::InfoEscrow::Lightning(ln_status),
            None => {
                warn!("Skipping mostro info event: Lightning mode without LN status");
                return;
            }
        },
    };
    tokio::spawn(async move {
        loop {
            // The operator's flag is worth a warning at every publish. The
            // closed Cashu entry gate is the default state of a Cashu node
            // and `main.rs` already warned about it at startup.
            if maintenance.is_enabled() {
                warn!("Sending info about mostro (maintenance mode ON: new orders and takes are rejected)");
            } else if crate::app::cashu_entry_gate_closed(&tag_ctx) {
                info!(
                    "Sending info about mostro (Cashu entry gate closed: maintenance_mode = true)"
                );
            } else {
                info!("Sending info about mostro");
            }

            let info_ev = match build_info_event(&tag_ctx, escrow) {
                Ok(info) => info,
                Err(e) => return error!("{e}"),
            };

            let _ = client.send_event(&info_ev).await;

            if wait_for_info_wake(tokio::time::Duration::from_secs(interval), &maintenance).await
                == InfoWake::MaintenanceChanged
            {
                info!("Maintenance flag changed: republishing mostro info now");
            }
        }
    });
}

/// Poll LND's `GetInfo` every `LND_SYNC_POLL_SECS` into `ctx.lnd_sync()`,
/// and apply the fail-closed maintenance rule (#1063). See
/// [`crate::app::health::lnd_sync`].
#[mutants::skip]
async fn job_lnd_sync_monitor(ctx: AppContext) {
    use crate::app::health::lnd_sync::{
        apply_auto_maintenance, log_transition, record_deferral_transition, LndObservation,
        LND_SYNC_POLL_SECS,
    };
    // Bounded so a hung LND counts as unreachable instead of stalling the
    // monitor (and with it, the deferral of outgoing payments).
    const GET_INFO_TIMEOUT: tokio::time::Duration = tokio::time::Duration::from_secs(10);

    tokio::spawn(async move {
        let mut ln_client: Option<LndConnector> = None;
        // Whether payments were deferred at the previous poll; `false` at
        // start so a spell already open (seeded at startup) is persisted.
        let mut was_deferring = false;
        loop {
            if ln_client.is_none() {
                match LndConnector::new().await {
                    Ok(client) => ln_client = Some(client),
                    Err(e) => warn!("LND sync monitor: cannot connect to LND: {e}"),
                }
            }
            let info = match ln_client.as_mut() {
                Some(client) => {
                    match tokio::time::timeout(GET_INFO_TIMEOUT, client.get_node_info()).await {
                        Ok(Ok(info)) => Some(info),
                        Ok(Err(e)) => {
                            warn!("LND sync monitor: GetInfo failed: {e}");
                            None
                        }
                        Err(_) => {
                            warn!(
                                "LND sync monitor: GetInfo did not answer within {}s",
                                GET_INFO_TIMEOUT.as_secs()
                            );
                            None
                        }
                    }
                }
                None => None,
            };

            let now = Utc::now().timestamp();
            let transition = match &info {
                Some(info) => ctx.lnd_sync().observe(LndObservation::from(info), now),
                None => {
                    // Reconnect on the next poll: a broken channel must not
                    // leave the monitor reporting "unreachable" forever.
                    ln_client = None;
                    ctx.lnd_sync().observe_unreachable(now)
                }
            };
            let snapshot = ctx.lnd_sync().snapshot();
            if let Some(transition) = transition {
                log_transition(transition, &snapshot);
            }
            // The spell's start and end are persisted so a restart does not
            // forget it (#1065 review): on failure, keep the last known value
            // and try again at the next transition.
            match record_deferral_transition(ctx.pool(), &snapshot, was_deferring, now).await {
                Ok(is_deferring) => was_deferring = is_deferring,
                Err(e) => warn!("LND sync monitor: could not persist the deferral history: {e}"),
            }

            if let Err(e) = apply_auto_maintenance(&ctx, now).await {
                error!("Automatic maintenance on LND sync failed: {e}");
            }

            tokio::time::sleep(tokio::time::Duration::from_secs(LND_SYNC_POLL_SECS)).await;
        }
    });
}

/// Publish the health event (kind 38389) every `[health].interval`, and at
/// once on a state change. See [`crate::app::health::publisher`].
#[mutants::skip]
async fn job_health_event_send(ctx: AppContext) {
    tokio::spawn(crate::app::health::publisher::run_health_publisher(ctx));
}

async fn job_retry_failed_payments(ctx: AppContext) {
    let ln_settings = &ctx.settings().lightning;
    let retries_number = ln_settings.payment_attempts as i64;
    let interval = ln_settings.payment_retries_interval as u64;

    tokio::spawn(async move {
        loop {
            info!(
                "I run async every {} seconds - checking for failed lightning payment",
                interval
            );

            // While our own node cannot pay, a retry would only fail and burn
            // the buyer's attempts (#1063). `do_payment` defers too; skipping
            // the whole pass here just keeps the logs quiet.
            if ctx
                .lnd_sync()
                .defers_outgoing_payments(Utc::now().timestamp())
            {
                warn!(
                    "Skipping failed payment retries: LND is not synced to chain or not reachable"
                );
                tokio::time::sleep(tokio::time::Duration::from_secs(interval)).await;
                continue;
            }

            if let Ok(payment_failed_list) = crate::db::find_failed_payment(ctx.pool()).await {
                for payment_failed in payment_failed_list.into_iter() {
                    if payment_failed.payment_attempts < retries_number {
                        if let Err(e) = do_payment(&ctx, payment_failed.clone(), None).await {
                            error!("{e}");
                        }
                    }
                }
            }
            tokio::time::sleep(tokio::time::Duration::from_secs(interval)).await;
        }
    });
}

/// Floor of the payout-reconcile grace window, in seconds.
///
/// `LightningSettings::default()` has `payment_retries_interval = 0`, and a
/// 1s grace would be narrower than the claim→register window it guards,
/// re-opening the reconcile-vs-dispatch race the grace exists to close.
/// `release::PAYOUT_QUEUE_HEARTBEAT` is derived from this so a claim queued
/// for a send permit is always re-stamped before it becomes eligible for
/// reconciliation — keep that relation in mind before lowering it.
pub(crate) const MIN_GRACE_SECS: u32 = 30;

/// Reconcile buyer payouts left in flight (`payout_payment_hash` set) against
/// LND. Complements `job_retry_failed_payments`: that job only dispatches fresh
/// payouts (marker NULL), while this one resolves the durable marker so a
/// held/stranded payout — or one whose in-process watcher was lost across a
/// restart — is finalized, re-armed, or left pending based on LND's real state,
/// instead of blocking the order forever. Runs at startup and every tick.
async fn job_reconcile_inflight_payouts(ctx: AppContext) {
    // Reconcile poll cadence. Deliberately a fixed value and NOT derived from
    // `payment_retries_interval`: it only bounds how quickly a stranded payout
    // is noticed (a liveness knob), not correctness, so it stays independent of
    // the operator's retry tuning.
    const RECONCILE_INTERVAL_SECS: u64 = 60;
    // Grace window: a payout claimed less than this many seconds ago is not
    // reconciled yet, so LND has surely registered it before we ever act on a
    // `None`/`Failed` lookup. Tied to the retry cadence — comfortably larger
    // than the sub-second claim→register window.
    let grace_secs = ctx
        .settings()
        .lightning
        .payment_retries_interval
        .max(MIN_GRACE_SECS) as i64;

    tokio::spawn(async move {
        // Same capped-backoff LndConnector bootstrap as the bond payout job: a
        // transient LND outage at boot must not permanently halt reconciliation.
        let mut backoff_secs: u64 = 2;
        let mut ln_client = loop {
            match LndConnector::new().await {
                Ok(client) => break client,
                Err(e) => {
                    error!("payout reconcile: LndConnector::new failed: {e} — retrying in {backoff_secs}s");
                    tokio::time::sleep(tokio::time::Duration::from_secs(backoff_secs)).await;
                    backoff_secs = (backoff_secs * 2).min(60);
                }
            }
        };

        let pool = ctx.pool();
        loop {
            let claimed_before = Utc::now().timestamp() - grace_secs;
            match crate::db::find_inflight_payouts(pool, claimed_before).await {
                Ok(inflight) => {
                    for (order_id, payout_hash, payout_claimed_at) in inflight.into_iter() {
                        if let Err(e) = reconcile_inflight_payout(
                            &ctx,
                            &mut ln_client,
                            order_id,
                            &payout_hash,
                            payout_claimed_at,
                        )
                        .await
                        {
                            error!("payout reconcile for order {order_id}: {e}");
                        }
                    }
                }
                Err(e) => error!("payout reconcile: find_inflight_payouts failed: {e}"),
            }
            tokio::time::sleep(tokio::time::Duration::from_secs(RECONCILE_INTERVAL_SECS)).await;
        }
    });
}

/// Publish one rating-event batch. The callback keeps queue concurrency
/// testable independently of relay timing and connectivity.
async fn flush_rating_events<F, Fut>(queue: &RwLock<Vec<nostr_sdk::prelude::Event>>, mut send: F)
where
    F: FnMut(nostr_sdk::prelude::Event) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    // Detach this batch before any network await. A producer can enqueue
    // the next batch while sends are in progress, without a later clear()
    // deleting events that this cycle never sent.
    let batch = std::mem::take(&mut *queue.write().await);
    for event in batch {
        send(event).await;
    }
}

async fn job_update_rate_events(ctx: AppContext) {
    // Clone for closure owning with Arc
    let queue_order_rate = MESSAGE_QUEUES.queue_order_rate.clone();
    let mostro_settings = &ctx.settings().mostro;
    let interval = mostro_settings.user_rates_sent_interval_seconds as u64;
    let client = ctx.nostr_client().clone();

    tokio::spawn(async move {
        loop {
            info!(
                "I run async every {} minutes - update rate event of users",
                interval / 60
            );

            flush_rating_events(&queue_order_rate, |ev| {
                let client = &client;
                async move {
                    let _ = client.send_event(&ev).await;
                }
            })
            .await;

            let now = Utc::now();
            if let Some(next_tick) = now.checked_add_signed(
                TimeDelta::try_seconds(interval as i64).expect("Wrong seconds value"),
            ) {
                info!(
                    "Next tick for update users rating is {}",
                    next_tick.format("%a %b %e %T %Y")
                );
            }

            tokio::time::sleep(tokio::time::Duration::from_secs(interval)).await;
        }
    });
}

pub(crate) async fn notify_users_canceled_order(
    updated_order: &Order,
    old_order: &Order,
    maker_action: Option<Action>,
) {
    // Taker pubkey
    let taker_pubkey = if let Ok(kind) = old_order.get_order_kind() {
        match kind {
            Kind::Buy => old_order.get_seller_pubkey().map_err(MostroInternalErr),
            Kind::Sell => old_order.get_buyer_pubkey().map_err(MostroInternalErr),
        }
    } else {
        tracing::warn!("Error getting order kind in order {} cancel", old_order.id);
        return;
    };

    // get maker and taker pubkey
    let (maker_pubkey, taker_pubkey) = match (old_order.get_creator_pubkey(), taker_pubkey) {
        (Ok(maker_pubkey), Ok(taker_pubkey)) => (maker_pubkey, taker_pubkey),
        (Err(_), _) | (_, Err(_)) => {
            tracing::warn!(
                "Error getting maker and taker pubkey in order {} cancel",
                old_order.id
            );
            return;
        }
    };

    // Neutral wording on purpose: this helper serves several closure paths
    // (waiting-state timeout, hold-invoice cancel, actual cancels), so the
    // specific cause is logged by each caller, not here.
    tracing::info!(
        "Notifying maker {} and taker {} that order {} was not completed",
        maker_pubkey.to_string(),
        taker_pubkey.to_string(),
        old_order.id
    );

    // get payload
    // if maker action is NewOrder, we send the order to the maker
    let (payload, maker_action) = if maker_action == Some(Action::NewOrder) {
        (
            Some(Payload::Order(SmallOrder::from(updated_order.clone()))),
            Action::NewOrder,
        )
    } else {
        (None, Action::Canceled) // if maker action is Canceled, payload is None
    };

    // notify maker that taker that the maker did not proceed with the order
    let _ = enqueue_order_msg(
        None,
        Some(updated_order.id),
        maker_action,
        payload,
        maker_pubkey,
        None,
    )
    .await;

    // notify taker that maker did not proceed with the order
    let _ = enqueue_order_msg(
        None,
        Some(updated_order.id),
        Action::Canceled,
        None,
        taker_pubkey,
        None,
    )
    .await;
}

/// Re-read a timeout candidate and confirm it is *still* eligible before
/// the scheduler acts on it.
///
/// `job_cancel_orders` selects its candidates once per tick
/// (`find_order_by_seconds`) and then works through them sequentially with
/// LND round-trips in between, so by the time an order is reached its
/// snapshot can be arbitrarily stale. Acting on the snapshot is not
/// harmless: the tick cancels the escrow hold invoice, assigns bond blame
/// from the waiting status, and cancels/republishes the order — all of
/// which would hit the wrong party or the wrong state if the order moved
/// on in the meantime (a duty handoff re-anchored `taken_at` via
/// `show_hold_invoice` / `hold_invoice_paid`, the trade activated, or a
/// cancel landed).
///
/// Returns the fresh row only when it still holds a waiting status and its
/// `taken_at` is still past the expiration window — the same predicate as
/// `find_order_by_seconds`, evaluated on current data. Anything else
/// (transitioned, re-anchored, missing, or a read error) returns `None`
/// and the caller must skip; skipping never loses a genuine timeout
/// because the next tick re-selects it.
async fn reconfirm_timeout_eligibility(
    pool: &sqlx::Pool<sqlx::Sqlite>,
    order_id: uuid::Uuid,
    exp_seconds: u32,
) -> Option<Order> {
    let fresh = match Order::by_id(pool, order_id).await {
        Ok(Some(fresh)) => fresh,
        Ok(None) => return None,
        Err(e) => {
            warn!(
                "scheduler_timeout: could not re-read order {} to reconfirm eligibility ({e}); skipping so next tick retries",
                order_id
            );
            return None;
        }
    };
    let still_waiting = fresh.status == Status::WaitingBuyerInvoice.to_string()
        || fresh.status == Status::WaitingPayment.to_string();
    let still_expired = fresh.taken_at < Utc::now().timestamp() - exp_seconds as i64;
    (still_waiting && still_expired).then_some(fresh)
}

/// How long a scheduler job (the waiting-state timeout, the escrow-deadline
/// guardian) waits for an order a handler holds before leaving it to the
/// next tick. Longer than the handlers' own wait: the job runs in its own
/// task, so waiting stalls no one but this sweep.
const JOB_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// One iteration of [`job_cancel_orders`]: time out the waiting order
/// `order_id` if it is still eligible — cancel or refund its escrow,
/// resolve the bonds, then cancel or republish it. Holds the order lock
/// throughout (see below). Every early `return` leaves the order eligible,
/// so the next tick retries it.
async fn timeout_waiting_order<L: CancelLightning + bond::slash::SettleLightning + Send>(
    ctx: &AppContext,
    ln_client: &mut L,
    keys: &Keys,
    order_id: uuid::Uuid,
    exp_seconds: u32,
) {
    let pool = ctx.pool();
    // `add_invoice` moves the same order out of
    // `waiting-buyer-invoice` from the main loop. Without
    // this lock its stale write could land after ours —
    // reviving the order over the escrow canceled below —
    // or ours after its own, canceling a trade the buyer was
    // just told is active. Held from the re-read below until
    // the iteration ends, i.e. through the final persist.
    // The wait is bounded: `add_invoice` holds the lock
    // across its own LND calls, and one stuck order must not
    // stall the sweep of every other expired order. The next
    // tick retries a skipped one.
    let Ok(_order_lock) =
        tokio::time::timeout(JOB_LOCK_WAIT, ctx.order_locks().lock(order_id)).await
    else {
        warn!(
            "scheduler_timeout: order {} stayed locked by a handler for {:?}; skipping so next tick retries",
            order_id, JOB_LOCK_WAIT
        );
        return;
    };
    // The tick-start snapshot may be stale by the time this
    // iteration is reached — re-read and re-confirm before
    // acting, so the hold-invoice cancel, the bond blame,
    // and the cancel/republish below all run against the
    // order's *current* duty rather than the snapshot's.
    let Some(order) = reconfirm_timeout_eligibility(pool, order_id, exp_seconds).await else {
        return;
    };
    // Check if order is a sell order and Buyer is not sending the invoice for too much time.
    // Same if seller is not paying hold invoice
    if order.status == Status::WaitingBuyerInvoice.to_string()
        || order.status == Status::WaitingPayment.to_string()
    {
        // Resolved before touching the escrow: an order whose
        // status or kind cannot be parsed must not have its
        // hold invoice canceled either, and the escrow guard
        // below needs the status.
        let (order_status, order_kind) = match (order.get_order_status(), order.get_order_kind()) {
            (Ok(status), Ok(kind)) => (status, kind),
            _ => {
                tracing::warn!(
                    "Error getting order status or kind in order {} cancel",
                    order.id
                );
                return;
            }
        };
        // If hold invoice is paid return funds to seller
        // We return funds to seller
        if let Some(hash) = order.hash.as_ref() {
            // The seller may have paid in the gap between
            // `reconfirm_timeout_eligibility` above and this
            // moment — the timeout boundary is public, so this
            // is also where a seller can aim deliberately.
            // Canceling then refunds their live escrow while
            // `hold_invoice_paid` tells the buyer to send
            // fiat, so ask LND first and leave a paid escrow
            // alone: the next tick sees the order active (or
            // re-anchored) and skips it on its own.
            match decide_escrow_cancel(&mut *ln_client, order_status, hash).await {
                EscrowCancelDecision::Cancel => {}
                EscrowCancelDecision::SkipPaid => {
                    warn!(
                        "scheduler_timeout: order {} has a funded escrow — the seller paid at the timeout boundary; leaving it for the trade to advance",
                        order.id
                    );
                    return;
                }
                EscrowCancelDecision::SkipUnknown(cause) => {
                    warn!(
                        "scheduler_timeout: could not read the escrow state for order {} ({cause}); skipping so next tick retries",
                        order.id
                    );
                    return;
                }
            }
            // The cancel must succeed before we clear the
            // order. Falling through on error would take the
            // order out of `find_order_by_seconds`'s
            // waiting-state eligibility window — and log
            // "funds returned" — while the hold invoice is
            // still encumbered, with no later tick to fix it.
            // Same reasoning as the bond slash/release below:
            // stay eligible and retry rather than persist a
            // state that doesn't match the HTLC.
            if let Err(e) = cancel_escrow_idempotent(&mut *ln_client, order.id, hash).await {
                error!(
                    "scheduler_timeout: cancel_hold_invoice failed for order {} ({e}); skipping cancel/republish so next tick retries",
                    order.id
                );
                return;
            }
            // A hash exists in both waiting states, but they
            // mean different things: in `waiting-payment` the
            // hold invoice was never paid (canceling voids
            // it), while in `waiting-buyer-invoice` the
            // seller already paid it and gets their funds
            // back.
            if order.status == Status::WaitingPayment.to_string() {
                info!(
                    "Order Id {}: Hold invoice canceled - seller did not pay it in time",
                    &order.id
                );
            } else {
                info!("Order Id {}: Funds returned to seller - buyer did not send their invoice in time", &order.id);
            }
        };
        let mut order = order.clone();
        // dev_fee should be reset unconditionally
        order.dev_fee = 0;
        // We re-publish the event with Pending status
        // and update on local database
        if order.price_from_api {
            order.amount = 0;
            order.fee = 0;
        }

        // Phase 4: run the bond slash/release **before** any
        // DB mutation that takes the order out of
        // `find_order_by_seconds`'s
        // `status ∈ {WaitingBuyerInvoice, WaitingPayment}`
        // eligibility window — both `update_order_to_initial_state`
        // (republish path) and `order_updated.update`
        // (cancel path) below are such mutations, and
        // `order` is the pre-mutation snapshot: its
        // waiting status and trade pubkeys are intact,
        // which the §3.1 buyer/seller → bond mapping needs.
        // The order does not wait for the bond's HTLC,
        // though. `slash_one` records the slash on the
        // bond row (`pending-settle`) before it asks LND
        // to settle, so a `settle_hold_invoice` failure
        // returns `Ok(None)` here and the cancel/republish
        // goes ahead: `job_retry_pending_bond_settles`
        // owns the settle from then on and notifies the
        // slashed user when it lands. The notification
        // fires immediately when the settle succeeds
        // inline, so a later persist failure doesn't lose
        // it — by next tick `slash_or_release_on_timeout`
        // sees no `Locked` bond and returns `Ok(None)`,
        // so the notice never duplicates either.
        match bond::slash_or_release_on_timeout(pool, &mut *ln_client, &order, Settings::get_bond())
            .await
        {
            Ok(Some(slashed)) => {
                bond::notify_bond_slashed(&order, &slashed).await;
            }
            Ok(None) => {}
            Err(e) => {
                // `Err` from `slash_or_release_on_timeout` is a DB
                // failure (e.g. `find_active_bonds_for_order`
                // couldn't read the bond rows, or the slash
                // couldn't be recorded on its row), so we don't
                // yet know whether the slash applies. Falling through to cancel/republish
                // would persist the order out of
                // `find_order_by_seconds`'s waiting-state
                // eligibility window, and the next tick would
                // never re-evaluate it — losing the slash whose
                // applicability we couldn't even determine.
                // returning keeps the order eligible so the
                // next tick re-runs the full path (the slash
                // primitive is idempotent on a settled HTLC and
                // a `PendingPayout` bond, so a retry that
                // finds the work already done is a no-op).
                tracing::warn!(
                    "scheduler_timeout: bond slash/release errored for {} ({}); skipping cancel/republish so next tick retries",
                    order.id, e
                );
                return;
            }
        }

        let (maker_action, new_status, edited_order) = match (order_status, order_kind) {
            (Status::WaitingBuyerInvoice, Kind::Sell) | (Status::WaitingPayment, Kind::Buy) => {
                // Update order status
                let _ = update_order_to_initial_state(
                    pool,
                    order.id,
                    order.amount,
                    order.fee,
                    order.dev_fee,
                )
                .await;
                info!(
                    "Republishing order Id {}, {}",
                    order.id,
                    if order_status == Status::WaitingPayment {
                        "taker (seller) did not pay the hold invoice in time"
                    } else {
                        "taker (buyer) did not send their invoice in time"
                    }
                );
                (
                    Some(Action::NewOrder),
                    Status::Pending,
                    edit_pubkeys_order(pool, &order).await,
                )
            }
            (Status::WaitingBuyerInvoice, Kind::Buy) | (Status::WaitingPayment, Kind::Sell) => {
                // Update order status
                info!(
                    "Canceled order Id {}, {}",
                    order.id,
                    if order_status == Status::WaitingPayment {
                        "maker (seller) did not pay the hold invoice in time"
                    } else {
                        "maker (buyer) did not send their invoice in time"
                    }
                );
                (
                    Some(Action::Canceled),
                    Status::Canceled,
                    edit_pubkeys_order(pool, &order).await,
                )
            }
            _ => {
                tracing::info!("Order Id {} not available for cancel", &order.id);
                return;
            }
        };

        // Get edited order to use for update_order_event
        let edited_order = if let Ok(edited_order) = edited_order {
            println!("Edited order: {:?}", edited_order);
            edited_order
        } else {
            tracing::warn!("Error editing pubkeys in order {} cancel", order.id);
            return;
        };

        // Update order status
        if let Ok(order_updated) = update_order_event(keys, new_status, &edited_order).await {
            // Notify users about order status changes - here order is updated
            notify_users_canceled_order(&order_updated, &order, maker_action).await;
            // trace new status
            tracing::info!(
                "Order Id {}: Reset to status {:?}",
                &order_updated.id,
                new_status
            );
            let order_id = order_updated.id;
            // Persist the new status. The bond slash/release
            // has already run above (before any DB mutation
            // that strips eligibility) — on persist failure
            // the next tick retries this branch only; the
            // slash is durable in `bonds.slashed_reason` and
            // a re-entry sees no `Locked` bond (or an
            // already-recorded slice child), so it is a
            // no-op (no duplicate notify).
            match order_updated.update(pool).await {
                Ok(_) => {
                    // Phase 7: a maker-responsible timeout
                    // cancels the order outright, terminating
                    // its range chain — resolve the range
                    // maker bond at close (settle + per-slice
                    // payouts + maker refund when a slice was
                    // slashed; plain release otherwise). The
                    // close helper is idempotent and a cheap
                    // no-op for non-range / already-resolved
                    // bonds; on transient failure the
                    // reconciliation sweep retries. The
                    // republish branch must NOT close: the
                    // order returns to the book with the
                    // maker still committed.
                    if matches!(new_status, Status::Canceled) {
                        bond::resolve_range_maker_bond_at_close_or_warn(
                            pool,
                            &order,
                            "scheduler_timeout",
                        )
                        .await;
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "scheduler_timeout: persist failed for order {} ({}); will retry next tick",
                        order_id,
                        e
                    );
                }
            }
        }
    }
}

async fn job_cancel_orders(ctx: AppContext) {
    info!("Create a pool to connect to db");

    let keys = ctx.keys().clone();

    let mut ln_client = if let Ok(client) = LndConnector::new().await {
        client
    } else {
        return error!("Failed to create LND client");
    };
    let mostro_settings = &ctx.settings().mostro;
    let exp_seconds = mostro_settings.expiration_seconds;

    tokio::spawn(async move {
        let pool = ctx.pool();
        loop {
            info!("Check for order to republish for late actions of users");

            if let Ok(older_orders_list) = crate::db::find_order_by_seconds(pool).await {
                for order in older_orders_list.into_iter() {
                    timeout_waiting_order(&ctx, &mut ln_client, &keys, order.id, exp_seconds).await;
                }
            }
            let now = Utc::now();
            if let Some(next_tick) = now.checked_add_signed(
                TimeDelta::try_seconds(exp_seconds as i64).expect("Wrong seconds value"),
            ) {
                info!(
                    "Next tick for late action users check is {}",
                    next_tick.format("%a %b %e %T %Y")
                );
            }
            tokio::time::sleep(tokio::time::Duration::from_secs(60)).await;
        }
    });
}

/// Guardian for the trade escrow's CLTV lifetime.
///
/// A trade's escrow is a hold invoice whose HTLC LND auto-cancels
/// `invoices.holdexpirydelta` blocks (default
/// [`LND_DEFAULT_HOLD_EXPIRY_DELTA`](crate::config::constants::LND_DEFAULT_HOLD_EXPIRY_DELTA))
/// before its CLTV expiry,
/// refunding the seller — while the order still reads `active` /
/// `fiat-sent` and the buyer may still send (or already sent) the fiat
/// leg. No other job covers those states, so without this pass the escrow
/// silently evaporates ~`hold_invoice_cltv_delta - holdexpirydelta` blocks after the
/// seller paid (~22 h on defaults) and the trade can no longer settle:
/// the buyer loses the fiat and the seller keeps both the fiat and the
/// refunded sats.
///
/// Each tick, orders whose accepted HTLC is within
/// `escrow_deadline_margin_blocks` of its CLTV expiry height — measured
/// against the actual chain tip, with the nominal 10-minute clock
/// ([`util::escrow_action_deadline_unix`]) only as a fallback when LND
/// cannot answer — are resolved while the escrow still exists:
///
/// - `active` — nobody claims the fiat moved: move the order to
///   `canceled`, notify both parties, then cancel the hold invoice
///   proactively (a clean, observed refund instead of LND's silent one).
///   The order is stored `canceled` *before* the escrow is refunded, so no
///   handler can ever advance a trade whose escrow is gone; if the cancel
///   RPC fails, LND's own auto-cancel still refunds the seller.
/// - `fiat-sent` — the buyer says the fiat moved: open a dispute so a
///   solver can settle or cancel *while the escrow is still settleable*.
///   The hold invoice is deliberately NOT canceled here.
async fn job_enforce_escrow_deadline(ctx: AppContext) {
    let mut ln_client = if let Ok(client) = LndConnector::new().await {
        client
    } else {
        return error!("Failed to create LND client");
    };

    tokio::spawn(async move {
        loop {
            if let Err(e) = enforce_escrow_deadline_pass(&ctx, &mut ln_client).await {
                error!("escrow deadline pass failed: {e}");
            }
            tokio::time::sleep(tokio::time::Duration::from_secs(300)).await;
        }
    });
}

/// Bound on the guardian's cancel RPC. The order is already `canceled` by
/// then, so a timeout only means the seller is refunded by LND's own
/// auto-cancel instead; it must not stall the sweep of the other orders.
#[cfg(not(test))]
const ESCROW_CANCEL_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
#[cfg(test)]
const ESCROW_CANCEL_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

/// LND's answer to canceling an invoice that was already settled
/// (`ErrInvoiceAlreadySettled`, "invoice already settled").
fn is_already_settled_error(err: &MostroError) -> bool {
    err.to_string().to_lowercase().contains("already settled")
}

/// One guardian tick, split out for testing. See
/// [`job_enforce_escrow_deadline`] for the semantics.
///
/// The escrows near their CLTV horizon come first: the announcements the
/// guardian still owes can wait on relays that do not answer, and a backlog
/// of them must not cost an escrow its protection window. They run after,
/// within a budget, also when the sweep failed.
async fn enforce_escrow_deadline_pass(
    ctx: &AppContext,
    escrow: &mut dyn EscrowBackend,
) -> Result<(), MostroError> {
    let swept = protect_due_escrows(ctx, escrow).await;
    announce_owed_disputes(ctx, ctx.keys()).await;
    swept
}

/// Cancel the due `active` orders and move the due `fiat-sent` ones to
/// `dispute`. The disputes opened here are announced afterwards, by
/// [`announce_owed_disputes`].
async fn protect_due_escrows(
    ctx: &AppContext,
    escrow: &mut dyn EscrowBackend,
) -> Result<(), MostroError> {
    let pool = ctx.pool();
    let keys = ctx.keys().clone();
    let now = Utc::now().timestamp();
    let ln_settings = &ctx.settings().lightning;
    let cltv = ln_settings.hold_invoice_cltv_delta;
    let margin = ln_settings.escrow_deadline_margin_blocks;

    // Candidate prefilter only — real due-ness is decided from chain
    // height below. CLTV expiry is measured in blocks, not seconds, so a
    // stretch of fast blocks shortens the wall-clock window; half the
    // nominal window keeps escrows in view even at twice the 10-minute
    // average block rate.
    let cutoff = now - util::escrow_guard_window_secs(cltv, margin) / 2;
    let due_orders = find_escrow_deadline_orders(pool, cutoff).await?;

    // One probe per tick; per-order lookups below reuse it.
    let chain_height = match escrow.chain_height().await {
        Ok(height) => Some(height),
        Err(e) => {
            warn!("escrow_deadline: chain height unavailable ({e}); falling back to nominal block time");
            None
        }
    };

    for order in due_orders {
        let status = match order.get_order_status() {
            Ok(status) => status,
            Err(e) => {
                warn!(
                    "escrow_deadline: unparseable status on order {} ({e}); skipping",
                    order.id
                );
                continue;
            }
        };
        let hash = match order.hash.as_ref() {
            Some(hash) => hash.clone(),
            None => continue, // query guarantees one; defensive
        };

        // Real deadline: the accepted HTLC's expiry height vs the chain
        // tip. `Some(due)` when LND could answer, `None` to fall back to
        // the nominal clock.
        let due = match chain_height {
            Some(chain) => match escrow.hold_invoice_expiry_height(&hash).await {
                Ok(Some(expiry)) => Some(chain.saturating_add(margin) >= expiry),
                // No accepted HTLC: the invoice was canceled, settled or
                // never paid. Only its state tells them apart, and a
                // settled one must never be read as a refund.
                Ok(None) => match escrow.hold_invoice_state(&hash).await {
                    Ok(Some(InvoiceState::Canceled)) | Ok(None) => Some(true),
                    Ok(Some(InvoiceState::Settled)) => {
                        // The row is still `active`/`fiat-sent` in the
                        // tick's snapshot, but the escrow was claimed:
                        // another task is mid-release. Leave it alone.
                        error!(
                            "escrow_deadline: order {} is {status} in this tick's snapshot but its hold invoice is settled at LND; leaving it to the release in progress",
                            order.id
                        );
                        continue;
                    }
                    // `Open` (or `Accepted` with no accepted HTLC): nothing
                    // is held, but nothing proves a refund either.
                    Ok(Some(state)) => {
                        if status == Status::FiatSent {
                            // The fiat may already be with the seller and
                            // no escrow backs the claim: that is exactly
                            // what the dispute below is for. Opening it
                            // never touches the invoice.
                            warn!(
                                "escrow_deadline: fiat-sent order {} has no accepted HTLC and its hold invoice is {state:?}; opening a dispute",
                                order.id
                            );
                            Some(true)
                        } else {
                            // An `active` order has nothing to cancel and
                            // no evidence to fix its state on.
                            warn!(
                                "escrow_deadline: order {} has no accepted HTLC but its hold invoice is {state:?}; skipping",
                                order.id
                            );
                            continue;
                        }
                    }
                    Err(e) => {
                        warn!(
                            "escrow_deadline: hold invoice state lookup failed for order {} ({e}); falling back to nominal block time",
                            order.id
                        );
                        None
                    }
                },
                Err(e) => {
                    warn!(
                        "escrow_deadline: HTLC expiry lookup failed for order {} ({e}); falling back to nominal block time",
                        order.id
                    );
                    None
                }
            },
            None => None,
        };
        let due = due.unwrap_or_else(|| {
            // Nominal-time fallback (10-minute blocks).
            util::escrow_action_deadline_unix(order.invoice_held_at, cltv, margin)
                .map(|deadline| now >= deadline)
                .unwrap_or(false)
        });
        if !due {
            continue;
        }

        match status {
            Status::Active => {
                // Order of operations: store `canceled`, then refund. The
                // refund is irreversible, so it comes last: once the row
                // reads `canceled`, no handler can advance the trade, and
                // a failure or a restart before the refund only leaves an
                // escrow that LND auto-cancels near its expiry anyway.
                //
                // `fiat-sent` and `dispute` move this same order out of
                // `active` from the main loop. Hold the order from the
                // re-read below through the status write; those handlers
                // take the same lock before reading the order. The wait is
                // bounded so one busy order cannot stall the sweep; the
                // next tick retries it.
                let Ok(order_lock) =
                    tokio::time::timeout(JOB_LOCK_WAIT, ctx.order_locks().lock(order.id)).await
                else {
                    warn!(
                        "escrow_deadline: order {} stayed locked by a handler for {:?}; retrying next tick",
                        order.id, JOB_LOCK_WAIT
                    );
                    continue;
                };
                // The snapshot is as old as the tick, and every order
                // before this one spent LND and relay round trips: a
                // handler may have moved this one to `fiat-sent` or
                // `dispute` since. Re-read under the lock.
                match Order::by_id(pool, order.id).await {
                    Ok(Some(current)) if current.status == Status::Active.to_string() => {}
                    Ok(Some(current)) => {
                        info!(
                            "escrow_deadline: order {} moved to {} since the tick started; skipping",
                            order.id, current.status
                        );
                        continue;
                    }
                    Ok(None) => continue,
                    Err(e) => {
                        warn!(
                            "escrow_deadline: could not re-read order {} ({e}); retrying next tick",
                            order.id
                        );
                        continue;
                    }
                }

                let updated = match update_order_event(&keys, Status::Canceled, &order).await {
                    Ok(updated) => updated,
                    Err(e) => {
                        warn!(
                            "escrow_deadline: could not publish cancel for order {} ({e}); retrying next tick",
                            order.id
                        );
                        continue;
                    }
                };
                // Status + event id only, and only from `active`: a full-row
                // write from the snapshot would overwrite a `fiat-sent` or
                // `dispute` committed by a writer outside the lock.
                let persisted = cas_order_status(
                    pool,
                    order.id,
                    Status::Active,
                    Status::Canceled,
                    &updated.event_id,
                )
                .await;
                let stored = match persisted {
                    Ok(true) => true,
                    Ok(false) => {
                        info!(
                            "escrow_deadline: order {} left active before its cancel was stored; leaving the escrow to the new state",
                            order.id
                        );
                        false
                    }
                    Err(e) => {
                        warn!(
                            "escrow_deadline: persist failed for order {} ({e}); retrying next tick",
                            order.id
                        );
                        false
                    }
                };
                if !stored {
                    // Nothing irreversible happened: the escrow is
                    // untouched. But our `canceled` event is already on
                    // relays, so put the stored state back in front of it.
                    // `Take`, not `Transition`: an ordinary transition
                    // publishes nothing for `active`, `fiat-sent` or
                    // `dispute`. Still under the lock: the republish stamps
                    // a revision, and a transition committed after the lock
                    // (a cooperative cancel) must stamp after it.
                    util::republish_winning_state_after_cas_miss_for(
                        pool,
                        &keys,
                        order.id,
                        crate::nip33::OrderPublication::Take,
                    )
                    .await;
                    drop(order_lock);
                    continue;
                }
                drop(order_lock);
                info!(
                    "escrow_deadline: order {} canceled — trade escrow reached its CLTV lifetime",
                    order.id
                );
                notify_users_canceled_order(&updated, &order, Some(Action::Canceled)).await;
                // Refund the seller proactively rather than wait for LND's
                // silent auto-cancel. Best effort: the order is already
                // `canceled`, so any failure here leaves the refund to LND.
                // Before the bond releases below: those call LND without a
                // bound of their own, and a stuck one must not keep this
                // bounded refund from being attempted.
                match tokio::time::timeout(ESCROW_CANCEL_WAIT, escrow.cancel_hold_invoice(&hash))
                    .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) if is_already_settled_error(&e) => {
                        // Unreachable by design: a settle needs `fiat-sent`
                        // or `dispute`, which the lock and the re-read ruled
                        // out. If it happens anyway, the escrow was claimed
                        // under a `canceled` order.
                        error!(
                            order_id = %order.id,
                            "escrow_deadline: hold invoice of a canceled order is settled at LND ({e}) — manual intervention required"
                        );
                    }
                    Ok(Err(e)) => match bond::flow::classify_cancel_error(&e) {
                        bond::flow::CancelOutcome::AlreadyDone => info!(
                            "escrow_deadline: order {} hold invoice already canceled at LND",
                            order.id
                        ),
                        bond::flow::CancelOutcome::Transient => warn!(
                            "escrow_deadline: cancel_hold_invoice failed for canceled order {} ({e}); LND auto-cancels it near its expiry",
                            order.id
                        ),
                    },
                    Err(_) => warn!(
                        "escrow_deadline: cancel_hold_invoice for canceled order {} timed out after {:?}; LND auto-cancels it near its expiry",
                        order.id, ESCROW_CANCEL_WAIT
                    ),
                }

                // The trade is over with nobody at fault, so the taker's
                // bond goes back. The order is `canceled` from here on and
                // no other path would release it: it would stay locked
                // until LND refunds it at the bond's own CLTV expiry.
                bond::release_taker_bonds_for_order_or_warn(pool, order.id, "escrow_deadline")
                    .await;
                // Idempotent close of any range maker bond, mirroring the
                // waiting-state timeout path.
                bond::resolve_range_maker_bond_at_close_or_warn(pool, &order, "escrow_deadline")
                    .await;
            }
            Status::FiatSent => {
                // The fiat leg may already be with the seller — only a
                // human can resolve this, and only while the escrow still
                // exists. Open the dispute now; do NOT cancel the hold
                // invoice, it is the solver's only leverage.
                // Its announcement is owed from the transition on, and
                // goes out once every due escrow of this pass is protected.
                if open_escrow_deadline_dispute(pool, &order).await.is_some() {
                    info!(
                        "escrow_deadline: order {} moved to dispute — fiat claimed sent and the escrow is near its CLTV horizon",
                        order.id
                    );
                }
            }
            _ => {} // the query only returns active / fiat-sent
        }
    }

    Ok(())
}

/// Move a due `fiat-sent` order to `dispute` for the escrow-deadline
/// guardian, and return the dispute it now carries. `None` when nothing
/// was written: the order left `fiat-sent` meanwhile, its dispute row is
/// terminal, or the write failed (the next tick retries).
///
/// Every write is a compare-and-set on `fiat-sent` (#1139). The order was
/// read at the start of the pass and LND was consulted since, so a release
/// or a cooperative cancel may have committed in between; a full-row write
/// from that snapshot would move a settled order back to `dispute`.
async fn open_escrow_deadline_dispute(pool: &sqlx::SqlitePool, order: &Order) -> Option<Dispute> {
    let fiat_sent = Status::FiatSent.to_string();
    match find_dispute_by_order_id(pool, order.id).await {
        Ok(dispute)
            if matches!(
                dispute.status.parse(),
                Ok(DisputeStatus::Initiated | DisputeStatus::InProgress)
            ) =>
        {
            // The query only returns `fiat-sent` orders, so a live dispute
            // row here means a previous pass (or a user-filed dispute) died
            // between writing the row and flipping the order. Finish the
            // flip and keep the row: skipping would strand the order in
            // `fiat-sent` with nobody notified.
            let mut disputed = order.clone();
            if disputed.buyer_dispute {
                disputed.status = Status::Dispute.to_string();
            } else if let Err(e) = disputed.setup_dispute(true) {
                warn!(
                    "escrow_deadline: could not move order {} to dispute ({e:?}); retrying next tick",
                    order.id
                );
                return None;
            }
            match crate::app::dispute::cas_order_dispute_flags(
                pool, &disputed, &fiat_sent, dispute.id,
            )
            .await
            {
                Ok(()) => Some(dispute),
                Err(MostroCantDo(CantDoReason::NotAllowedByStatus)) => {
                    info!(
                        "escrow_deadline: order {} left fiat-sent during the pass; leaving it alone",
                        order.id
                    );
                    None
                }
                Err(e) => {
                    warn!(
                        "escrow_deadline: could not move order {} to dispute ({e}); retrying next tick",
                        order.id
                    );
                    None
                }
            }
        }
        Ok(dispute) => {
            // A resolved dispute row on an order that is still `fiat-sent`
            // has no known cause: every resolution moves the order on.
            // Reopening it could undo a recorded resolution, so both rows
            // are left as they are for the operator. Raised at `error!` on
            // every pass until someone looks, since the escrow is close to
            // its CLTV horizon and the guardian cannot protect it.
            error!(
                order_id = %order.id,
                dispute_id = %dispute.id,
                dispute_status = %dispute.status,
                "escrow_deadline: resolved dispute on a fiat-sent order, not reopening; \
                 the escrow is near its CLTV horizon — operator intervention required"
            );
            None
        }
        Err(_) => {
            // The buyer's claim is the one at stake, so the dispute is
            // filed as buyer-initiated. Row and order flip land in one
            // transaction, the order's under a CAS, as for a user-filed
            // dispute.
            let dispute = Dispute::new(order.id, order.status.clone());
            let mut disputed = order.clone();
            if disputed.buyer_dispute {
                // Flag already set with no row: `setup_dispute` refuses
                // that, so just move the status and file the missing row.
                disputed.status = Status::Dispute.to_string();
            } else if let Err(e) = disputed.setup_dispute(true) {
                warn!(
                    "escrow_deadline: could not move order {} to dispute ({e:?}); retrying next tick",
                    order.id
                );
                return None;
            }
            match crate::app::dispute::persist_guardian_dispute(pool, &dispute, &disputed).await {
                Ok(()) => Some(dispute),
                Err(MostroCantDo(CantDoReason::NotAllowedByStatus)) => {
                    info!(
                        "escrow_deadline: order {} left fiat-sent during the pass; leaving it alone",
                        order.id
                    );
                    None
                }
                Err(e) => {
                    warn!(
                        "escrow_deadline: could not create dispute for order {} ({e}); retrying next tick",
                        order.id
                    );
                    None
                }
            }
        }
    }
}

/// How many times the announcement reads the order and its dispute before
/// it leaves them to a later pass on a database error.
const ANNOUNCE_READ_ATTEMPTS: u64 = 3;

/// Bound on the announcement's wait for the order lock. Handlers hold it
/// across LND calls (the cancel handler, an RPC admin cancel), and a stuck
/// holder must not stall this pass and every later one.
#[cfg(not(test))]
const ANNOUNCE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
#[cfg(test)]
const ANNOUNCE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

/// Bound on how long the announcement keeps the order lock while the
/// parties' notices wait for a relay. Below `HANDLER_LOCK_WAIT`, so a
/// release or `admin-settle` that waits for the lock still gets it.
#[cfg(not(test))]
const ANNOUNCE_NOTICE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
#[cfg(test)]
const ANNOUNCE_NOTICE_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// Outcome of [`announce_escrow_deadline_dispute`].
#[derive(Debug, PartialEq, Eq)]
enum Announcement {
    /// Announced and accepted by a relay, or no longer needed: the trade
    /// moved on or a solver took the dispute. Nothing is owed any more.
    Done,
    /// Still owed: the lock or the reads were unavailable, or no relay
    /// accepted the event. A later pass retries it.
    Pending,
}

/// How many owed announcements run at once. Each can wait out the relays'
/// `OK` timeout, so a backlog is worked off in parallel rather than one row
/// at a time.
#[cfg(not(test))]
const ANNOUNCE_CONCURRENCY: usize = 8;
#[cfg(test)]
const ANNOUNCE_CONCURRENCY: usize = 2;

/// Time a pass spends on owed announcements. Whatever is left waits for the
/// next pass, so a relay outage cannot hold back the next sweep of the due
/// escrows.
#[cfg(not(test))]
const ANNOUNCE_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);
#[cfg(test)]
const ANNOUNCE_BUDGET: std::time::Duration = std::time::Duration::from_secs(1);

/// Announce the disputes the guardian still owes an announcement. They are
/// kept in `dispute_announcements`, written with the transition to
/// `dispute`, since nothing else would find these orders again: they are no
/// longer `fiat-sent` candidates. Being in the database, they survive a
/// restart.
///
/// [`ANNOUNCE_CONCURRENCY`] at a time, for at most [`ANNOUNCE_BUDGET`]. The
/// least recently attempted rows go first (never attempted, then oldest),
/// and each attempt is stamped before it starts, so a pass that runs out of
/// budget leaves the rows it did not reach at the front of the next one,
/// and rows that keep failing cannot starve the others. An attempt cut off
/// by the budget loses nothing: what a relay accepted is recorded as it
/// happens, and the rest stays owed.
async fn announce_owed_disputes(ctx: &AppContext, keys: &Keys) {
    use futures::StreamExt;

    let pool = ctx.pool();
    let owed: Vec<(uuid::Uuid, uuid::Uuid)> = match sqlx::query_as(
        "SELECT order_id, dispute_id FROM dispute_announcements \
         ORDER BY attempted_at, created_at",
    )
    .fetch_all(pool)
    .await
    {
        Ok(owed) => owed,
        Err(e) => {
            warn!("escrow_deadline: could not read the owed dispute announcements ({e}); retrying next pass");
            return;
        }
    };
    if owed.is_empty() {
        return;
    }
    let total = owed.len();
    let attempts = futures::stream::iter(owed)
        .map(|(order_id, dispute_id)| async move {
            if let Err(e) = sqlx::query(
                "UPDATE dispute_announcements SET attempted_at = ? WHERE dispute_id = ?",
            )
            .bind(Utc::now().timestamp())
            .bind(dispute_id)
            .execute(pool)
            .await
            {
                warn!("escrow_deadline: could not stamp the attempt on dispute {dispute_id} ({e})");
            }
            announce_escrow_deadline_dispute(ctx, order_id, dispute_id, keys).await
        })
        .buffer_unordered(ANNOUNCE_CONCURRENCY)
        .collect::<Vec<_>>();
    if tokio::time::timeout(ANNOUNCE_BUDGET, attempts)
        .await
        .is_err()
    {
        warn!(
            "escrow_deadline: {total} owed dispute announcement(s) did not finish within {ANNOUNCE_BUDGET:?}; \
             the rest is retried next pass"
        );
    }
}

/// Which parties of `dispute_id` a relay has already taken a notice for,
/// as `(buyer, seller)`, or `None` when no announcement is owed for it.
async fn owed_announcement(
    pool: &sqlx::SqlitePool,
    dispute_id: uuid::Uuid,
) -> Result<Option<(bool, bool)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT buyer_notified, seller_notified FROM dispute_announcements WHERE dispute_id = ?",
    )
    .bind(dispute_id)
    .fetch_optional(pool)
    .await
}

/// Which party's notice [`mark_notified`] records.
#[derive(Clone, Copy, Debug)]
enum Party {
    Buyer,
    Seller,
}

/// Record that a relay accepted `party`'s notice of `dispute_id`, so no
/// later pass sends it again. `false` when the write failed: the notice is
/// then sent again on the next pass, a repeat rather than a loss.
async fn mark_notified(pool: &sqlx::SqlitePool, dispute_id: uuid::Uuid, party: Party) -> bool {
    let query = match party {
        Party::Buyer => "UPDATE dispute_announcements SET buyer_notified = 1 WHERE dispute_id = ?",
        Party::Seller => {
            "UPDATE dispute_announcements SET seller_notified = 1 WHERE dispute_id = ?"
        }
    };
    match sqlx::query(query).bind(dispute_id).execute(pool).await {
        Ok(_) => true,
        Err(e) => {
            warn!("escrow_deadline: could not record the {party:?} notice of dispute {dispute_id} ({e}); it may be sent again");
            false
        }
    }
}

/// The announcement of `dispute_id` is settled once a relay has accepted
/// the revision built with the dispute at `published` status, but only if
/// that is still its status. A transition can land between the build and
/// the ACK (a solver take, a close), and it persists before it publishes;
/// if it then fails to publish, the row is all that is left to retry it.
/// The status alone identifies the revision: a kind-38386 event carries no
/// solver, so a takeover's revision has the same content.
async fn settle_announcement_if_current(
    pool: &sqlx::SqlitePool,
    dispute_id: uuid::Uuid,
    published: &str,
) -> Announcement {
    match sqlx::query(
        "DELETE FROM dispute_announcements WHERE dispute_id = ? \
         AND EXISTS (SELECT 1 FROM disputes WHERE id = ? AND status = ?)",
    )
    .bind(dispute_id)
    .bind(dispute_id)
    .bind(published)
    .execute(pool)
    .await
    {
        Ok(done) if done.rows_affected() == 1 => Announcement::Done,
        Ok(_) => {
            info!(
                "escrow_deadline: dispute {dispute_id} left {published} before a relay accepted that revision; \
                 its current one is published next pass"
            );
            Announcement::Pending
        }
        Err(e) => {
            warn!("escrow_deadline: could not clear the announcement of dispute {dispute_id} ({e}); the next pass checks it again");
            Announcement::Pending
        }
    }
}

/// The announcement of `dispute_id` is no longer owed. A failed delete is
/// only logged: the next pass re-validates the dispute and ends here again.
async fn settle_announcement(pool: &sqlx::SqlitePool, dispute_id: uuid::Uuid) -> Announcement {
    if let Err(e) = sqlx::query("DELETE FROM dispute_announcements WHERE dispute_id = ?")
        .bind(dispute_id)
        .execute(pool)
        .await
    {
        warn!("escrow_deadline: could not clear the announcement of dispute {dispute_id} ({e}); the next pass checks it again");
    }
    Announcement::Done
}

/// Tell both parties and the solvers about a dispute the escrow-deadline
/// guardian opened, if it still owes that announcement.
///
/// The guardian runs in its own task, so between its CAS and this call the
/// seller may have released: `release_action` accepts `dispute`, settles
/// the order and closes the dispute as `released` (#1139). Announcing after
/// that would tell the parties a dispute is open on a finished trade, and
/// an `initiated` kind-38386 revision built after the `released` one would
/// replace it on the relays.
///
/// So the order and its dispute are re-read under the order lock, which
/// the dispute closes, the solver take and `admin-cancel` also take, and
/// the parties are not told about a dispute that is closed or whose order
/// has left `dispute`. The event is built under the lock, before the
/// notices go out; building stamps it, so a transition that runs after the
/// lock is released stamps a later revision, and the event is sent without
/// the lock.
///
/// `release_action` and `admin-settle` take the same lock before they read
/// the order and hold it through their dispute close. The notices are sent
/// while the lock is still held, because a direct message cannot be taken
/// back: a release either finished before the announcement (and nobody is
/// told a dispute opened) or starts once the notices are accepted. The
/// hold is bounded by [`ANNOUNCE_NOTICE_WAIT`], below the handlers' own
/// wait, so a relay that does not answer keeps a release waiting for at
/// most that long. A notice cut off by the bound is not recorded as
/// delivered, and the next attempt re-validates under the lock, so it is
/// not sent again once the dispute is closed. The one case left is a relay
/// that accepts a notice after the bound, just as a release lands.
///
/// The event carries the dispute's current status: `initiated`,
/// `in-progress` (a resumed dispute a solver already took) or the status a
/// close left it in. A take and a close persist their status before they
/// publish, once and best effort, so the status alone is no proof that
/// their revision reached a relay. While the row exists it is the only
/// record that the relays may still hold an older revision, so a closed
/// dispute's revision is published too, without the parties' notices: no
/// one is told a dispute opened once it is over. The one exception is a
/// live dispute on an order that has left `dispute`, which only a failed
/// close write leaves behind: announcing it would advertise a dispute on a
/// finished trade, so the row is dropped instead.
///
/// What is owed lives in `dispute_announcements`, so nothing here is lost
/// when it cannot finish: the wait for the lock is bounded
/// ([`ANNOUNCE_LOCK_WAIT`]), and when it runs out, the reads keep failing
/// or no relay accepts the event, the row stays and the next pass, also
/// after a restart, tries again with a freshly stamped revision. Each
/// party's notice is sent the same way, directly rather than through the
/// in-memory reply queue, and recorded on the row once a relay has
/// accepted it, so it is neither lost nor sent again after that. The row
/// goes once the event and both notices are accepted, and only if the
/// dispute's status is still the one published
/// ([`settle_announcement_if_current`]).
async fn announce_escrow_deadline_dispute(
    ctx: &AppContext,
    order_id: uuid::Uuid,
    dispute_id: uuid::Uuid,
    keys: &Keys,
) -> Announcement {
    let pool = ctx.pool();
    let (event, notices, revision, order_lock) = {
        let Ok(order_lock) =
            tokio::time::timeout(ANNOUNCE_LOCK_WAIT, ctx.order_locks().lock(order_id)).await
        else {
            warn!(
                "escrow_deadline: order {order_id} stayed locked for {ANNOUNCE_LOCK_WAIT:?}; \
                 dispute {dispute_id} is announced on a later pass"
            );
            return Announcement::Pending;
        };
        let (buyer_notified, seller_notified) = match owed_announcement(pool, dispute_id).await {
            Ok(Some(notified)) => notified,
            Ok(None) => return Announcement::Done,
            Err(e) => {
                warn!(
                    "escrow_deadline: could not read the announcement of dispute {dispute_id} ({e}); \
                     it is announced on a later pass"
                );
                return Announcement::Pending;
            }
        };
        let Some((order, dispute_now)) = read_for_announcement(pool, order_id).await else {
            // Never announced from the pass's own snapshot: it predates the
            // CAS and could be stale by now.
            warn!(
                "escrow_deadline: order {order_id} could not be re-read; \
                 dispute {dispute_id} is announced on a later pass"
            );
            return Announcement::Pending;
        };
        let dispute = match dispute_now {
            Some(dispute_now) if dispute_now.id == dispute_id => dispute_now,
            _ => {
                info!(
                    "escrow_deadline: dispute {} of order {} is gone before it was announced; not announcing",
                    dispute_id, order_id
                );
                return settle_announcement(pool, dispute_id).await;
            }
        };
        let live = match dispute.status.parse() {
            Ok(DisputeStatus::Initiated | DisputeStatus::InProgress) => true,
            Ok(_) => false,
            Err(_) => {
                warn!(
                    "escrow_deadline: dispute {} of order {} has an unknown status {}; not announcing",
                    dispute_id, order_id, dispute.status
                );
                return settle_announcement(pool, dispute_id).await;
            }
        };
        if live && order.status != Status::Dispute.to_string() {
            info!(
                "escrow_deadline: order {} left dispute ({}) before its dispute was announced; not announcing",
                order_id, order.status
            );
            return settle_announcement(pool, dispute_id).await;
        }
        if !live {
            info!(
                "escrow_deadline: dispute {} of order {} is {} before it was announced; \
                 publishing that revision instead",
                dispute_id, order_id, dispute.status
            );
        }
        // Stamp the revision first, right after the read that validated it
        // and before anything carrying the dispute id goes out: from then on
        // a solver can take it, and its revision must be stamped later. The
        // take waits for this lock as well.
        //
        // The current status is published, `in-progress` too: a take
        // persists it before it publishes its own revision, so a crash in
        // between leaves this row as the only record of it. Every revision
        // of a dispute is stamped under this lock, so this one cannot
        // replace a later transition on the relays.
        let event = match crate::app::dispute::build_dispute_event(
            ctx,
            &dispute,
            keys,
            !order.seller_dispute,
        ) {
            Ok(event) => Some(event),
            Err(e) => {
                error!(
                        "escrow_deadline: could not build the dispute event for order {} ({e}); retrying next pass",
                        order_id
                    );
                None
            }
        };
        // The notices a relay has not taken yet. A party whose key does not
        // parse can never be told; it is recorded as done so it does not
        // hold the row forever, and must not mute the other party's notice
        // (as in `flow::hold_invoice_canceled`).
        let mut notices = Vec::new();
        for (party, done, key, action) in [
            (
                Party::Buyer,
                buyer_notified,
                order.get_buyer_pubkey(),
                Action::DisputeInitiatedByYou,
            ),
            (
                Party::Seller,
                seller_notified,
                order.get_seller_pubkey(),
                Action::DisputeInitiatedByPeer,
            ),
        ] {
            if done || !live {
                continue;
            }
            match key {
                Ok(key) => notices.push((party, key, action)),
                Err(e) => {
                    warn!(
                        "escrow_deadline: could not resolve the {party:?} key of order {order_id} ({e}); that party is not notified"
                    );
                    mark_notified(pool, dispute_id, party).await;
                }
            }
        }
        (event, notices, dispute.status, order_lock)
    };
    // The event is sent without the lock: it is stamped, and a later
    // transition replaces it on the relays. The notices keep the lock, for a
    // bounded time, since nothing replaces them. The solvers learn about the
    // dispute from the event and the parties from their notices, so each
    // stays owed until a relay has accepted it, not merely until it was sent.
    let publish = async {
        let Some(event) = event else {
            return false;
        };
        info!("Publishing dispute event: {:#?}", event);
        match crate::publish::send_event_first_ack(ctx.nostr_client(), &event, move |report| {
            for (relay, reason) in report.failed {
                warn!("escrow_deadline: relay {relay} did not take the event of dispute {dispute_id}: {reason}");
            }
        })
        .await
        {
            Ok(()) => true,
            Err(e) => {
                warn!(
                    "escrow_deadline: no relay accepted the event of dispute {dispute_id} for order {order_id} ({e}); \
                     published again next pass"
                );
                false
            }
        }
    };
    let notices = futures::future::join_all(notices.into_iter().map(|(party, key, action)| async move {
        let message = Message::new_order(
            Some(order_id),
            None,
            None,
            action,
            Some(Payload::Dispute(dispute_id, None)),
        );
        let sent = match message.as_json() {
            Ok(json) => {
                crate::util::send_dm_on(Some(ctx.nostr_client()), key, keys, &json, None).await
            }
            Err(e) => {
                error!("escrow_deadline: could not serialize the {party:?} notice of dispute {dispute_id}: {e}");
                Err(MostroInternalErr(ServiceError::MessageSerializationError))
            }
        };
        match sent {
            Ok(()) => mark_notified(ctx.pool(), dispute_id, party).await,
            Err(e) => {
                warn!(
                    "escrow_deadline: no relay accepted the {party:?} notice of dispute {dispute_id} ({e}); sent again next pass"
                );
                false
            }
        }
    }));
    let notify = async move {
        let sent = tokio::time::timeout(ANNOUNCE_NOTICE_WAIT, notices).await;
        drop(order_lock);
        match sent {
            Ok(delivered) => delivered.into_iter().all(|done| done),
            Err(_) => {
                warn!(
                    "escrow_deadline: no relay accepted the notices of dispute {dispute_id} within \
                     {ANNOUNCE_NOTICE_WAIT:?}; the order lock is released and they are sent again next pass"
                );
                false
            }
        }
    };
    let (published, notified) = tokio::join!(publish, notify);
    if published && notified {
        let outcome = settle_announcement_if_current(pool, dispute_id, &revision).await;
        if outcome == Announcement::Done {
            info!("escrow_deadline: dispute {dispute_id} of order {order_id} announced");
        }
        outcome
    } else {
        Announcement::Pending
    }
}

/// The order and its dispute as they are now, for the announcement. Retries
/// a database error a few times; `None` when the reads keep failing.
async fn read_for_announcement(
    pool: &sqlx::SqlitePool,
    order_id: uuid::Uuid,
) -> Option<(Order, Option<Dispute>)> {
    for attempt in 1..=ANNOUNCE_READ_ATTEMPTS {
        let order = Order::by_id(pool, order_id).await;
        let dispute = find_optional_dispute_by_order_id(pool, order_id).await;
        match (order, dispute) {
            (Ok(Some(order)), Ok(dispute)) => return Some((order, dispute)),
            (order, dispute) => {
                warn!(
                    "escrow_deadline: re-reading order {order_id} before its announcement failed \
                     (attempt {attempt}/{ANNOUNCE_READ_ATTEMPTS}): order {:?}, dispute {:?}",
                    order.map(|o| o.map(|o| o.status)),
                    dispute.map(|d| d.map(|d| d.status))
                );
                if attempt < ANNOUNCE_READ_ATTEMPTS {
                    tokio::time::sleep(std::time::Duration::from_millis(200 * attempt)).await;
                }
            }
        }
    }
    None
}

/// Guardian for a maker bond's CLTV horizon (#1084).
///
/// A maker bond locks before its order is published and has to last while
/// the order rests in the book and then through a full trade.
/// `resume_publish_after_maker_bond` clamps the order's `expires_at` to the
/// book window the bond leaves
/// ([`maker_bond_book_blocks`](bond::horizon::maker_bond_book_blocks)), but
/// counts it in 10-minute blocks: a stretch of fast blocks brings the
/// bond's HTLC closer to its expiry than the clock says, and near it LND
/// cancels the bond while the order still advertises a bonded maker.
///
/// Each tick, for every `Locked` maker bond whose range tree still has
/// orders in the book (`pending` / `waiting-taker-bond`), the bond HTLC's
/// expiry height is read from LND. When it is within
/// `hold_invoice_cltv_delta + BOND_TRADE_MARGIN_BLOCKS` blocks of the chain
/// tip, or no accepted HTLC backs the bond anymore, their take window closes
/// now ([`close_book_window`](bond::db::close_book_window)) and the regular
/// expiry job ends them, releasing the bond. Orders already in a trade are
/// left alone: their escrow has its own guardian
/// ([`job_enforce_escrow_deadline`]).
async fn job_enforce_maker_bond_deadline(ctx: AppContext) {
    let mut ln_client = if let Ok(client) = LndConnector::new().await {
        client
    } else {
        return error!("Failed to create LND client");
    };

    tokio::spawn(async move {
        loop {
            if let Err(e) = enforce_maker_bond_deadline_pass(&ctx, &mut ln_client).await {
                error!("maker bond deadline pass failed: {e}");
            }
            tokio::time::sleep(tokio::time::Duration::from_secs(300)).await;
        }
    });
}

/// One guardian tick, split out for testing. See
/// [`job_enforce_maker_bond_deadline`] for the semantics.
async fn enforce_maker_bond_deadline_pass(
    ctx: &AppContext,
    escrow: &mut dyn EscrowBackend,
) -> Result<(), MostroError> {
    if ctx.settings().anti_abuse_bond.is_none() {
        return Ok(());
    }
    let pool = ctx.pool();
    let hold_cltv = ctx.settings().lightning.hold_invoice_cltv_delta;
    // Every locked maker bond, whatever its age: how close an HTLC is to
    // its expiry depends on the CLTV it was created with (144 for a bond
    // locked before #1084, or a `bond_cltv_delta` the operator has since
    // raised) and on how fast blocks came, not on the bond's age. A bond
    // with nothing in the book costs one query and no LND call.
    let candidates = bond::db::find_locked_maker_parent_bonds(pool).await?;

    // Probed on the first bond that still has orders in the book, then
    // reused: one probe per tick, and none when there is nothing to check.
    let mut chain_tip = None;
    for maker_bond in candidates {
        let lookup = bond::db::find_book_orders_in_range_tree(pool, maker_bond.order_id).await;
        let book_orders = match lookup {
            // Nothing in the book: the order is in a trade (the escrow
            // guardian's), or the range is closing.
            Ok(orders) if orders.is_empty() => continue,
            Ok(orders) => orders,
            Err(e) => {
                warn!(
                    "maker_bond_deadline: book lookup failed for maker bond {} ({e}); skipping it this tick",
                    maker_bond.id
                );
                continue;
            }
        };
        let tip = match chain_tip {
            Some(tip) => tip,
            None => match escrow.chain_height().await {
                Ok(tip) => *chain_tip.insert(tip),
                Err(e) => {
                    // The clamped `expires_at` still ends these orders on
                    // the nominal clock, through the regular expiry job.
                    warn!("maker_bond_deadline: chain height unavailable ({e}); leaving the book to the regular expiry job");
                    return Ok(());
                }
            },
        };
        let Some(hash) = maker_bond.hash.as_deref() else {
            continue; // a locked bond always has one; defensive
        };
        let expiry = match escrow.hold_invoice_expiry_height(hash).await {
            Ok(expiry) => expiry,
            Err(e) => {
                warn!(
                    "maker_bond_deadline: HTLC expiry lookup failed for maker bond {} ({e}); skipping it this tick",
                    maker_bond.id
                );
                continue;
            }
        };
        if !bond::horizon::maker_bond_horizon_due(tip, expiry, hold_cltv) {
            continue;
        }
        let horizon = match expiry {
            Some(height) => format!("HTLC expiry height {height}"),
            None => "no accepted HTLC".to_string(),
        };
        // Close the take window instead of expiring here: a take can land
        // between reading `book_orders` and now, and the CAS skips an order
        // that left the book. Takes refuse an order past `expires_at`, and
        // the regular expiry job ends it on its next tick, releasing the
        // bonds the same way it does at the order's own expiration.
        let now = Utc::now().timestamp();
        for order in &book_orders {
            match bond::db::close_book_window(pool, order.id, now).await {
                Ok(true) => info!(
                    "maker_bond_deadline: order {} leaves the book — maker bond {} can no longer cover a trade (chain tip {tip}, {horizon})",
                    order.id, maker_bond.id
                ),
                Ok(false) => {} // taken or ended meanwhile
                Err(e) => warn!(
                    "maker_bond_deadline: could not close the take window of order {} ({e}); retrying next tick",
                    order.id
                ),
            }
        }
    }

    Ok(())
}

/// How often the orderbook reconciler drains the failed-publish queue.
const ORDERBOOK_RECONCILE_INTERVAL_SECS: u64 = 60;

/// A reconciler republish only proceeds when the order has not been
/// stamped for this long. Handlers publish their kind-38383 revision
/// *before* persisting the CAS, so a background republish that reads the
/// DB row inside that window could re-advertise the pre-CAS state with a
/// newer timestamp and the relay would keep it forever. The window only
/// needs to outlast a handler's publish→persist gap (relay send timeout +
/// one DB write); anything recently stamped is retried on a later pass.
const ORDERBOOK_QUIESCENT_SECS: u64 = 120;

/// One reconciler pass: republish every order whose last kind-38383
/// publish failed (`util::take_failed_orderbook_publishes`).
///
/// Every publish goes through `update_order_event_if_quiescent`: an order
/// stamped within the last [`ORDERBOOK_QUIESCENT_SECS`] is skipped (queue
/// entries are kept for the next pass), so a republish can never supersede
/// a transition that published before persisting its CAS. On publish
/// failure the order re-queues itself, so a relay outage self-heals on a
/// later pass — up to [`util::MAX_ORDERBOOK_REPUBLISH_ATTEMPTS`] failed
/// attempts, after which the entry is dropped: a persistently-failing
/// relay cannot be converged by republishing (each retry only rewrites
/// the healthy relays' copies with a fresh `created_at`), so the cap
/// trades the retry loop for a residual divergence bounded by NIP-40.
/// The returned order (fresh `event_id`) is deliberately not persisted,
/// matching the CAS-miss repair path: the DB row's status is the source
/// of truth being re-advertised, not mutated.
async fn reconcile_orderbook_once(pool: &sqlx::SqlitePool, keys: &Keys) {
    for (order_id, generation, attempts, publication) in util::take_failed_orderbook_publishes() {
        if attempts >= util::MAX_ORDERBOOK_REPUBLISH_ATTEMPTS {
            warn!(
                "orderbook reconciler: giving up on order {order_id} after {attempts} failed \
                 publish attempts — check the relay list; the residual divergence is bounded \
                 by the event's NIP-40 expiration"
            );
            continue;
        }
        match Order::by_id(pool, order_id).await {
            Ok(Some(order)) => match order.get_order_status() {
                Ok(status) => {
                    // Re-seed the drained entry *before* attempting the
                    // republish: the send path records its own failures via
                    // `mark_orderbook_publish_failed_at`, which must
                    // increment on top of the consumed attempts — against
                    // an absent entry it would restart the count at 1 and
                    // the attempt cap would never trip. A full success
                    // clears the entry (its stamp generation is newer), a
                    // quiescent skip leaves it untouched for the next pass.
                    util::requeue_orderbook_publish_failure(
                        order_id,
                        generation,
                        attempts,
                        publication,
                    );
                    match util::update_order_event_if_quiescent(
                        keys,
                        status,
                        &order,
                        ORDERBOOK_QUIESCENT_SECS,
                        // A failed take is retried as the take: rebuilt as a
                        // transition, a sell order in `waiting-payment`
                        // publishes nothing (issue #1129).
                        publication,
                    )
                    .await
                    {
                        Ok(Some(_)) => {}
                        // Stamped too recently — another publication may be
                        // in flight; the re-seeded entry keeps the failure
                        // queued without consuming an attempt.
                        Ok(None) => {}
                        // Pre-send failure (tags/ratings/event build):
                        // consume an attempt so a permanently broken order
                        // cannot occupy the queue forever.
                        Err(e) => {
                            warn!(
                                "orderbook reconciler: republish of order {order_id} failed: {e}"
                            );
                            util::mark_orderbook_publish_failed_at_for(
                                order_id,
                                generation,
                                publication,
                            );
                        }
                    }
                }
                Err(e) => warn!("orderbook reconciler: order {order_id} has bad status: {e}"),
            },
            // Row vanished — nothing to advertise; drop the queue entry.
            Ok(None) => {}
            Err(e) => {
                warn!("orderbook reconciler: could not reload order {order_id}: {e}");
                // Transient DB error: keep it queued for the next pass
                // without consuming an attempt — nothing was published.
                util::requeue_orderbook_publish_failure(
                    order_id,
                    generation,
                    attempts,
                    publication,
                );
            }
        }
    }
}

/// Keeps the public NIP-33 orderbook converged with the DB: drains the
/// failed-publish queue every minute. Without this job a single dropped
/// publish leaves a dead order advertised as `pending` until its NIP-40
/// expiration. Orders whose publishes succeeded are never re-sent: a
/// kind-38383 revision is published once, when the order actually
/// transitions.
///
/// Accepted trade-off: the queue is process-local and only records
/// failures the daemon observed. An entry queued right before a restart
/// is lost, and a relay that silently drops an event (or restores from a
/// backup) is never healed — periodic re-assertion of the whole book was
/// deliberately removed as unintended behavior. NIP-40 expiration bounds
/// any such divergence to the order's real take window.
async fn job_orderbook_reconciler(ctx: AppContext) {
    let keys = ctx.keys().clone();
    tokio::spawn(async move {
        let pool = ctx.pool();
        loop {
            // Sleep first: the queue is process-local, so at startup it is
            // always empty and an immediate pass could only be a no-op.
            tokio::time::sleep(tokio::time::Duration::from_secs(
                ORDERBOOK_RECONCILE_INTERVAL_SECS,
            ))
            .await;
            reconcile_orderbook_once(pool, &keys).await;
        }
    });
}

async fn job_expire_pending_older_orders(ctx: AppContext) {
    let keys = ctx.keys().clone();

    tokio::spawn(async move {
        let pool = ctx.pool();
        loop {
            info!("Check older orders and mark them Expired - check is done every minute");
            if let Ok(older_orders_list) = crate::db::find_order_by_date(pool).await {
                for order in older_orders_list.iter() {
                    tracing::info!(
                        "Order id {} - created at {} is expired",
                        order.id,
                        order.created_at
                    );

                    // Phase 5: a `WaitingMakerBond` order was never
                    // published to Nostr (the maker abandoned the bond
                    // invoice), so there is no NIP-33 event to replace.
                    // Going through `update_order_event` would publish a
                    // brand-new Expired/Canceled event for an order that
                    // never appeared in the book — a ghost entry the
                    // §10.4 acceptance forbids. The shared close marks it
                    // Expired in the DB only, releases the bond and tells
                    // the maker (#942). Bonds are Lightning-only (CF-1), and
                    // the close skips the release on a cashu node.
                    if order.status == Status::WaitingMakerBond.to_string() {
                        if let Err(e) = bond::close_unpublished_maker_order(
                            pool,
                            order.id,
                            Status::Expired,
                            Action::Canceled,
                            None,
                        )
                        .await
                        {
                            tracing::warn!(
                                "maker_bond_expiry: close failed for order {} ({}); will retry next tick",
                                order.id, e
                            );
                        }
                        continue;
                    }

                    // We update the order id with the new event_id
                    if let Ok(order_updated) =
                        crate::util::update_order_event(&keys, Status::Expired, order).await
                    {
                        let order_id = order_updated.id;
                        // Snapshot before `update` consumes the row — the
                        // Phase 6 close hook below needs an `&Order`.
                        let order_snapshot = order_updated.clone();
                        // Same gate as the timeout job: only release
                        // bonds when the Expired status was actually
                        // persisted. On persist failure the next tick
                        // reprocesses the still-Pending order; CLTV
                        // expiry is the eventual safety net.
                        match order_updated.update(pool).await {
                            Ok(_) => {
                                // Bonds are Lightning-only and mutually exclusive
                                // with Cashu mode (CF-1); the release helpers open
                                // `LndConnector::new()`, which a cashu node has
                                // not initialised. Skip them — a cashu node
                                // carries no bond rows by construction.
                                if !Settings::is_cashu_enabled() {
                                    // Phase 1: a Pending order may be
                                    // carrying a still-active taker bond
                                    // (Phase 1 keeps the order in `Pending`
                                    // while the taker funds the bond hold
                                    // invoice). Without this hook the bond
                                    // stays in `Requested`/`Locked` and
                                    // the HTLC sits in LND until CLTV
                                    // expiry — Phase 1 promises "always
                                    // release" on every exit path,
                                    // expiry included.
                                    bond::release_taker_bonds_for_order_or_warn(
                                        pool,
                                        order_id,
                                        "pending_expiry",
                                    )
                                    .await;
                                    // Phase 6: an expiring Pending order may be a
                                    // range remainder (or the range root) — resolve
                                    // the maker bond at range close (release when no
                                    // slice was slashed; settle-at-close otherwise).
                                    // Also covers the non-range maker bond via the
                                    // close helper's non-range release branch.
                                    bond::resolve_range_maker_bond_at_close_or_warn(
                                        pool,
                                        &order_snapshot,
                                        "pending_expiry",
                                    )
                                    .await;
                                }
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "pending_expiry: persist failed for order {} ({}); skipping bond release — will retry next tick",
                                    order_id, e
                                );
                            }
                        }
                    }
                }
            }
            let now = Utc::now();
            if let Some(next_tick) =
                now.checked_add_signed(TimeDelta::try_minutes(1).expect("Wrong minutes value"))
            {
                info!(
                    "Next tick for removal of older orders is {}",
                    next_tick.format("%a %b %e %T %Y")
                );
            }
            tokio::time::sleep(tokio::time::Duration::from_secs(60)).await;
        }
    });
}

/// Phase 6 hardening: periodically retry the settle-at-close for any range
/// maker bond left `Locked` after a terminal hook's close failed (transient
/// LND/DB error). The order's terminal-state commit is never gated on close
/// success (best-effort bond design, §8.2), so without this sweep a stranded
/// parent HTLC would sit `Locked` — blocking every slashed slice's payout —
/// until the LND CLTV safety net. The close is idempotent (CAS), so the
/// retry is safe; a parent is only touched once its whole range tree is
/// terminal, so a legitimately-open range is never disturbed. Runs every
/// 5 minutes — far below the CLTV horizon, far above any useful churn.
async fn job_reconcile_stranded_maker_bonds(ctx: AppContext) {
    let interval = 300u64;

    tokio::spawn(async move {
        let pool = ctx.pool();
        loop {
            bond::reconcile_stranded_range_maker_bonds(pool).await;
            tokio::time::sleep(tokio::time::Duration::from_secs(interval)).await;
        }
    });
}

/// Finish the bond slashes that were recorded but not settled: a slash
/// moves its bond to `pending-settle` before asking LND to settle the hold
/// invoice, and the order goes on whether or not that settle succeeds. This
/// job retries the settle until it lands or LND no longer holds the HTLC,
/// which LND itself bounds by canceling the invoice shortly before its CLTV
/// expiry. Not gated on the bond feature being enabled: a bond left over
/// from an enabled period must still be resolved. Runs every minute.
async fn job_retry_pending_bond_settles(ctx: AppContext) {
    let interval = 60u64;

    tokio::spawn(async move {
        let pool = ctx.pool();
        loop {
            bond::retry_pending_settles(pool).await;
            tokio::time::sleep(tokio::time::Duration::from_secs(interval)).await;
        }
    });
}

/// Bound the taker-bond window (issue #927 part 2). LND cancels the bond
/// hold invoice at `hold_invoice_expiration_window` (#990 / #999); this
/// job is the belt-and-braces path when that cancel signal is missed. It
/// releases stale `Requested` taker bonds after the window plus grace and
/// drops the order back to `Pending`.
///
/// Sleeps one interval before the first tick so startup
/// `resubscribe_active_bonds` can deliver replayed `Accepted` events and
/// lock paid bonds before the sweep runs (otherwise a still-`Requested`
/// row with an accepted HTLC is cancelled — grunch on #986).
async fn job_reconcile_stranded_taker_bonds(ctx: AppContext) {
    let interval = 300u64;

    tokio::spawn(async move {
        let pool = ctx.pool();
        loop {
            tokio::time::sleep(tokio::time::Duration::from_secs(interval)).await;
            bond::reconcile_stranded_taker_bonds(pool).await;
        }
    });
}

/// #942: give the maker a deadline to pay the maker bond. Every minute,
/// orders whose maker bond is still unpaid past
/// `maker_bond_payment_timeout_seconds` are closed as `expired` (DB only,
/// they were never published) and the maker is told. Before this, nothing
/// but LND's 24 h default invoice expiry and the order's own `expires_at`
/// ended them.
async fn job_expire_unpaid_maker_bonds(ctx: AppContext) {
    tokio::spawn(async move {
        let pool = ctx.pool();
        loop {
            if let Err(e) = bond::expire_unpaid_maker_bonds(pool, Utc::now().timestamp()).await {
                warn!("expire_unpaid_maker_bonds: {e}");
            }
            tokio::time::sleep(tokio::time::Duration::from_secs(60)).await;
        }
    });
}

async fn job_update_bitcoin_prices() {
    tokio::spawn(async {
        let Some(manager) = PriceManager::global() else {
            // Defensive: `main` installs the manager before the scheduler
            // is started. If that ever changes (or an embedding binary
            // skips installation) this job must not panic — every other
            // job keeps running.
            error!("price: PriceManager not installed; skipping bitcoin price job");
            return;
        };
        let configured_interval = manager.settings().update_interval_seconds;

        // Validate interval: minimum 60 seconds to avoid API rate limits.
        // Keeps the legacy guard's behaviour now that the interval moves
        // from `[mostro].exchange_rates_update_interval_seconds` to
        // `[price].update_interval_seconds` (spec §10.1).
        const MIN_INTERVAL: u64 = 60;
        let update_interval = if configured_interval < MIN_INTERVAL {
            error!(
                "price: update_interval_seconds too low: {}s (minimum: {}s). Using minimum.",
                configured_interval, MIN_INTERVAL
            );
            MIN_INTERVAL
        } else {
            configured_interval
        };

        info!(
            "Starting Bitcoin price update job (interval: {}s)",
            update_interval
        );

        loop {
            info!("Updating Bitcoin prices");
            let report = manager.update_all().await;
            // PriceManager already logs each provider's outcome per tick.
            // The scheduler only surfaces the **outage** condition — every
            // provider failed — because that's the moment ops cares about:
            // the store is now reading last-known-good across the board.
            if report.successes.is_empty() && !report.failures.is_empty() {
                let failed: Vec<String> = report
                    .failures
                    .iter()
                    .map(|(id, msg)| format!("{id}={msg}"))
                    .collect();
                error!(
                    "price: all {} providers failed this tick — serving last-known-good [{}]",
                    report.failures.len(),
                    failed.join(", ")
                );
            } else if !report.failures.is_empty() {
                // Partial outage: at least one provider failed but others
                // covered. A summary at warn is enough; per-provider info
                // is already in the manager's per-provider logs.
                warn!(
                    "price: {}/{} providers failed this tick ({} currencies still servable)",
                    report.failures.len(),
                    report.failures.len() + report.successes.len(),
                    report.servable_currencies
                );
            }
            tokio::time::sleep(tokio::time::Duration::from_secs(update_interval)).await;
        }
    });
}

/// Processes unpaid development fees for completed orders.
///
/// Spawns a background task that runs [`run_dev_fee_cycle`] every 60 seconds.
/// All state-machine logic lives in [`crate::app::dev_fee`].
#[mutants::skip]
async fn job_process_dev_fee_payment(ctx: AppContext) {
    let interval = 60u64;

    let networks = LN_STATUS
        .get()
        .map(|status| status.networks.clone())
        .unwrap_or_default();
    if !dev_fee_payments_enabled(&networks) {
        return info!(
            "Lightning node is not on mainnet (networks: {:?}); dev fee payments are disabled",
            networks
        );
    }

    let mut ln_client = if let Ok(client) = LndConnector::new().await {
        client
    } else {
        return error!("Failed to create LND client for dev fee payment job");
    };

    // On daemon restart both sets are empty so each order gets re-checked
    // once. `unverifiable` parks paid dev fees the connected node has never
    // seen (paid by a previous node after a migration) so they are not
    // re-queried every cycle (#946).
    let mut confirmed: HashSet<uuid::Uuid> = HashSet::new();
    let mut unverifiable: HashSet<uuid::Uuid> = HashSet::new();

    tokio::spawn(async move {
        let pool = ctx.pool();
        let keys = ctx.keys();
        loop {
            if ctx
                .lnd_sync()
                .defers_outgoing_payments(Utc::now().timestamp())
            {
                warn!("Skipping dev fee cycle: LND is not synced to chain or not reachable");
                tokio::time::sleep(tokio::time::Duration::from_secs(interval)).await;
                continue;
            }
            run_dev_fee_cycle(
                pool,
                &mut ln_client,
                &mut confirmed,
                &mut unverifiable,
                keys,
                ctx.lnd_sync(),
            )
            .await;
            tokio::time::sleep(tokio::time::Duration::from_secs(interval)).await;
        }
    });
}

/// Processes bonds left in `PendingPayout` by Phase 2 / 4 / 5+.
///
/// Spawns a background task that runs
/// [`bond::run_bond_payout_cycle`] every 60 seconds, mirroring the
/// dev-fee scheduler. Not gated on `Settings::is_bond_enabled()`:
/// bonds left over from a prior enabled period must still drain when
/// an operator flips the feature off, otherwise their HTLCs sit in
/// LND with no driver. The cycle is a single indexed SELECT on
/// `bonds.state = 'pending-payout'`, which is empty for any node
/// that never enabled the feature, so the constant overhead is
/// negligible.
#[mutants::skip]
async fn job_process_bond_payouts(ctx: AppContext) {
    let interval = 60u64;

    tokio::spawn(async move {
        // Retry LndConnector::new() with capped exponential backoff so a
        // transient LND startup failure (e.g. LND not yet listening when
        // mostrod boots, or a brief restart) does not permanently halt
        // PendingPayout draining. Without this, every bond stuck in
        // PendingPayout would sit there until the operator restarts
        // mostrod — losing any chance of forfeit / payout for the
        // duration. Backoff caps at 60s to keep retry pressure modest.
        let mut backoff_secs: u64 = 2;
        let mut ln_client = loop {
            match LndConnector::new().await {
                Ok(client) => break client,
                Err(e) => {
                    error!(
                        "bond payout: LndConnector::new failed: {e} — retrying in {backoff_secs}s"
                    );
                    tokio::time::sleep(tokio::time::Duration::from_secs(backoff_secs)).await;
                    backoff_secs = (backoff_secs * 2).min(60);
                }
            }
        };

        let pool = ctx.pool();
        loop {
            if ctx
                .lnd_sync()
                .defers_outgoing_payments(Utc::now().timestamp())
            {
                warn!("Skipping bond payout cycle: LND is not synced to chain or not reachable");
                tokio::time::sleep(tokio::time::Duration::from_secs(interval)).await;
                continue;
            }
            bond::run_bond_payout_cycle(pool, &mut ln_client, ctx.lnd_sync()).await;
            tokio::time::sleep(tokio::time::Duration::from_secs(interval)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::context::test_utils::{
        logged_on_this_thread, test_settings, TestContextBuilder,
    };
    use crate::config::MOSTRO_CONFIG;
    use uuid::Uuid;

    fn init_test_settings() {
        crate::config::init_test_nostr_keys();
        let _ = MOSTRO_CONFIG.set(test_settings());
    }

    async fn migrated_ctx() -> AppContext {
        init_test_settings();
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        TestContextBuilder::new()
            .with_pool(Arc::new(pool))
            .with_settings(test_settings())
            .build()
    }

    fn hex_key() -> String {
        nostr_sdk::prelude::Keys::generate().public_key().to_hex()
    }

    fn order_for_cancel(kind: Kind, with_pubkeys: bool) -> Order {
        let (buyer, seller, creator) = if with_pubkeys {
            (Some(hex_key()), Some(hex_key()), hex_key())
        } else {
            (None, None, String::new())
        };
        Order {
            id: Uuid::new_v4(),
            kind: kind.to_string(),
            status: Status::WaitingBuyerInvoice.to_string(),
            buyer_pubkey: buyer,
            seller_pubkey: seller,
            creator_pubkey: creator,
            fiat_code: "USD".to_string(),
            payment_method: "bank".to_string(),
            ..Default::default()
        }
    }

    async fn queued_actions_for(order_id: Uuid) -> Vec<Action> {
        MESSAGE_QUEUES
            .queue_order_msg
            .read()
            .await
            .iter()
            .filter(|(msg, _)| msg.get_inner_message_kind().id == Some(order_id))
            .map(|(msg, _)| msg.get_inner_message_kind().action.clone())
            .collect()
    }

    // ── reconfirm_timeout_eligibility ────────────────────────────────────

    /// A waiting order whose duty clock is genuinely past the window stays
    /// eligible on the re-read: the guard must not swallow real timeouts.
    #[tokio::test]
    async fn reconfirm_timeout_eligibility_keeps_still_stale_waiting_order() {
        let ctx = migrated_ctx().await;
        let pool = ctx.pool();
        let mut order = order_for_cancel(Kind::Sell, true);
        order.taken_at = Utc::now().timestamp() - 10_000;
        let stored = order.create(pool).await.unwrap();

        let fresh = reconfirm_timeout_eligibility(pool, stored.id, 900).await;
        assert!(
            fresh.is_some(),
            "a genuinely expired waiting order must stay eligible"
        );
    }

    /// The wrongful-slash race: the tick snapshot says `waiting-buyer-invoice`
    /// with an expired clock, but before this order's turn comes up the buyer
    /// hands off — status flips to `waiting-payment` and the per-duty clock
    /// re-anchors. Acting on the snapshot would cancel the fresh escrow and
    /// blame (slash) the seller seconds into their duty.
    #[tokio::test]
    async fn reconfirm_timeout_eligibility_skips_after_duty_handoff() {
        let ctx = migrated_ctx().await;
        let pool = ctx.pool();
        let mut order = order_for_cancel(Kind::Sell, true);
        order.taken_at = Utc::now().timestamp() - 10_000;
        let stored = order.create(pool).await.unwrap();

        sqlx::query("UPDATE orders SET status = ?1, taken_at = ?2 WHERE id = ?3")
            .bind(Status::WaitingPayment.to_string())
            .bind(Utc::now().timestamp())
            .bind(stored.id)
            .execute(pool)
            .await
            .unwrap();

        assert!(
            reconfirm_timeout_eligibility(pool, stored.id, 900)
                .await
                .is_none(),
            "a just-started duty must not inherit the snapshot's expiry"
        );
    }

    /// Same status but a re-anchored clock is equally ineligible: the guard
    /// re-evaluates the `find_order_by_seconds` predicate, not just the state.
    #[tokio::test]
    async fn reconfirm_timeout_eligibility_skips_reanchored_clock() {
        let ctx = migrated_ctx().await;
        let pool = ctx.pool();
        let mut order = order_for_cancel(Kind::Sell, true);
        order.taken_at = Utc::now().timestamp() - 10_000;
        let stored = order.create(pool).await.unwrap();

        sqlx::query("UPDATE orders SET taken_at = ?1 WHERE id = ?2")
            .bind(Utc::now().timestamp())
            .bind(stored.id)
            .execute(pool)
            .await
            .unwrap();

        assert!(
            reconfirm_timeout_eligibility(pool, stored.id, 900)
                .await
                .is_none(),
            "a re-anchored clock is no longer expired"
        );
    }

    /// Orders that left the waiting window entirely — or vanished — are
    /// skipped, never acted on from the stale snapshot.
    #[tokio::test]
    async fn reconfirm_timeout_eligibility_skips_terminal_and_missing_orders() {
        let ctx = migrated_ctx().await;
        let pool = ctx.pool();
        let mut order = order_for_cancel(Kind::Sell, true);
        order.status = Status::Canceled.to_string();
        order.taken_at = Utc::now().timestamp() - 10_000;
        let stored = order.create(pool).await.unwrap();

        assert!(
            reconfirm_timeout_eligibility(pool, stored.id, 900)
                .await
                .is_none(),
            "a terminal order is not timeout-eligible however stale its clock"
        );
        assert!(
            reconfirm_timeout_eligibility(pool, Uuid::new_v4(), 900)
                .await
                .is_none(),
            "a missing row is skipped"
        );
    }

    // ── orderbook reconciler ─────────────────────────────────────────────

    /// A queue entry whose order row vanished is dropped, not retried
    /// forever: there is nothing left to advertise.
    #[tokio::test]
    async fn reconciler_drops_queue_entry_for_missing_order() {
        let ctx = migrated_ctx().await;
        let keys = ctx.keys().clone();
        let _guard = crate::util::ORDERBOOK_QUEUE_TEST_LOCK.lock().await;

        let ghost = Uuid::new_v4();
        crate::util::mark_orderbook_publish_failed(ghost);

        reconcile_orderbook_once(ctx.pool(), &keys).await;

        assert!(
            !crate::util::is_orderbook_publish_queued(ghost),
            "queue entry without a DB row must be dropped"
        );
    }

    /// While relays stay unreachable the order re-queues itself through
    /// `update_order_event`, so a later reconciler pass retries — the
    /// finding's swallowed-publish defect self-heals instead of diverging.
    #[tokio::test]
    async fn reconciler_requeues_order_while_relays_unreachable() {
        let ctx = migrated_ctx().await;
        let keys = ctx.keys().clone();
        let _guard = crate::util::ORDERBOOK_QUEUE_TEST_LOCK.lock().await;

        // A `Canceled` row still publishes a kind-38383 revision but skips
        // the reputation lookup, keeping this test off the process-global
        // DB pool.
        let order = Order {
            id: Uuid::new_v4(),
            kind: Kind::Sell.to_string(),
            status: Status::Canceled.to_string(),
            fiat_code: "USD".to_string(),
            payment_method: "bank".to_string(),
            expires_at: nostr_sdk::prelude::Timestamp::now().as_secs() as i64 + 3_600,
            ..Default::default()
        };
        let order = order.create(ctx.pool()).await.unwrap();
        crate::util::mark_orderbook_publish_failed(order.id);

        reconcile_orderbook_once(ctx.pool(), &keys).await;

        assert!(
            crate::util::is_orderbook_publish_queued(order.id),
            "unreachable relays must keep the order queued for the next pass"
        );
        // Leave the shared queue clean for other tests.
        let _ = crate::util::take_failed_orderbook_publishes();
    }

    /// An order stamped moments ago may belong to a transition that
    /// published before persisting its CAS: the reconciler must skip it
    /// this pass (keeping the queue entry) instead of re-advertising the
    /// possibly-stale DB row with a newer timestamp.
    #[tokio::test]
    async fn reconciler_skips_recently_stamped_order_but_keeps_it_queued() {
        let ctx = migrated_ctx().await;
        let keys = ctx.keys().clone();
        let _guard = crate::util::ORDERBOOK_QUEUE_TEST_LOCK.lock().await;

        let order = Order {
            id: Uuid::new_v4(),
            kind: Kind::Sell.to_string(),
            status: Status::Canceled.to_string(),
            fiat_code: "USD".to_string(),
            payment_method: "bank".to_string(),
            expires_at: nostr_sdk::prelude::Timestamp::now().as_secs() as i64 + 3_600,
            ..Default::default()
        };
        let order = order.create(ctx.pool()).await.unwrap();

        // Simulate an in-flight transition: stamp the order now, then fail
        // its publish (mark it for the reconciler).
        let _ = crate::util::stamp_orderbook_event(order.id, nostr_sdk::prelude::Timestamp::now());
        crate::util::mark_orderbook_publish_failed(order.id);

        reconcile_orderbook_once(ctx.pool(), &keys).await;

        assert!(
            crate::util::is_orderbook_publish_queued(order.id),
            "a recently stamped order must stay queued, not be republished over a possible in-flight transition"
        );
        // Leave the shared queue clean for other tests.
        let _ = crate::util::take_failed_orderbook_publishes();
    }

    /// Pins the invariant the reconciler now promises: an order whose
    /// publishes all succeeded is never re-sent. A live `pending` order
    /// that is not in the failed-publish queue must come out of a pass
    /// untouched — nothing queued and, crucially, no kind-38383 revision
    /// stamped for it.
    #[tokio::test]
    async fn reconciler_never_republishes_order_without_failed_publish() {
        let ctx = migrated_ctx().await;
        let keys = ctx.keys().clone();
        let _guard = crate::util::ORDERBOOK_QUEUE_TEST_LOCK.lock().await;

        let order = Order {
            id: Uuid::new_v4(),
            kind: Kind::Sell.to_string(),
            status: Status::Pending.to_string(),
            fiat_code: "USD".to_string(),
            payment_method: "bank".to_string(),
            expires_at: nostr_sdk::prelude::Timestamp::now().as_secs() as i64 + 3_600,
            ..Default::default()
        };
        let order = order.create(ctx.pool()).await.unwrap();

        reconcile_orderbook_once(ctx.pool(), &keys).await;

        assert!(
            !crate::util::is_orderbook_publish_queued(order.id),
            "a healthy order must not end up queued by a reconciler pass"
        );
        // If the pass had stamped (republished) the order, the monotonic
        // registry would hold an entry near `now` and bump this past
        // candidate to `last + 1`. Getting the candidate back unchanged
        // proves no stamp was created for the order during the pass.
        let probe = crate::util::stamp_orderbook_event(
            order.id,
            nostr_sdk::prelude::Timestamp::from(1_700_000_000),
        );
        assert_eq!(
            probe.created_at.as_secs(),
            1_700_000_000,
            "a reconciler pass must not stamp an order that has no failed publish"
        );
    }

    /// A sell order taken into `waiting-payment` is published as
    /// `in-progress` only by the take itself (issue #1129). When that publish
    /// fails, the reconciler must retry it as the take; retried as an
    /// ordinary transition it would publish nothing, and the relays would keep
    /// advertising the order as `pending`. A queued ordinary transition of the
    /// same row (`add_invoice` after `waiting-buyer-invoice`) stays silent.
    #[tokio::test]
    async fn reconciler_retries_a_failed_take_as_the_take() {
        use crate::nip33::OrderPublication;

        let ctx = migrated_ctx().await;
        let keys = ctx.keys().clone();
        let _guard = crate::util::ORDERBOOK_QUEUE_TEST_LOCK.lock().await;

        let taken_sell = || Order {
            id: Uuid::new_v4(),
            kind: Kind::Sell.to_string(),
            status: Status::WaitingPayment.to_string(),
            fiat_code: "USD".to_string(),
            payment_method: "bank".to_string(),
            expires_at: nostr_sdk::prelude::Timestamp::now().as_secs() as i64 + 3_600,
            ..Default::default()
        };
        let take = taken_sell().create(ctx.pool()).await.unwrap();
        let transition = taken_sell().create(ctx.pool()).await.unwrap();
        crate::util::mark_orderbook_publish_failed_at_for(take.id, 1, OrderPublication::Take);
        crate::util::mark_orderbook_publish_failed_at(transition.id, 1);

        reconcile_orderbook_once(ctx.pool(), &keys).await;

        // A republish stamps the order through the monotonic registry, which
        // bumps a past candidate to `last + 1`; an untouched order gets the
        // candidate back unchanged.
        let probe = |id| {
            crate::util::stamp_orderbook_event(
                id,
                nostr_sdk::prelude::Timestamp::from(1_700_000_000),
            )
            .created_at
            .as_secs()
        };
        assert_ne!(
            probe(take.id),
            1_700_000_000,
            "a failed take must be republished, as in-progress"
        );
        assert_eq!(
            probe(transition.id),
            1_700_000_000,
            "an ordinary sell transition into waiting-payment must stay silent"
        );
        // Leave the shared queue clean for other tests.
        let _ = crate::util::take_failed_orderbook_publishes();
    }

    /// Escrow can fund within the reconciler's quiet window, so a failed take
    /// may be retried when the order is already `active`. The trade is still
    /// running and its take never reached the relays: the retry must publish
    /// `in-progress`, not skip the order (issue #1129).
    #[tokio::test]
    async fn reconciler_retries_a_failed_take_after_the_order_went_active() {
        use crate::nip33::OrderPublication;

        let ctx = migrated_ctx().await;
        let keys = ctx.keys().clone();
        let _guard = crate::util::ORDERBOOK_QUEUE_TEST_LOCK.lock().await;

        let order = Order {
            id: Uuid::new_v4(),
            kind: Kind::Sell.to_string(),
            status: Status::Active.to_string(),
            fiat_code: "USD".to_string(),
            payment_method: "bank".to_string(),
            expires_at: nostr_sdk::prelude::Timestamp::now().as_secs() as i64 + 3_600,
            ..Default::default()
        };
        let order = order.create(ctx.pool()).await.unwrap();
        crate::util::mark_orderbook_publish_failed_at_for(order.id, 1, OrderPublication::Take);

        reconcile_orderbook_once(ctx.pool(), &keys).await;

        let probe = crate::util::stamp_orderbook_event(
            order.id,
            nostr_sdk::prelude::Timestamp::from(1_700_000_000),
        );
        assert_ne!(
            probe.created_at.as_secs(),
            1_700_000_000,
            "a failed take retried in active must be republished, as in-progress"
        );
        // Leave the shared queue clean for other tests.
        let _ = crate::util::take_failed_orderbook_publishes();
    }

    /// The drained entry is re-seeded before the republish attempt, so a
    /// failed send increments the consumed-attempt count instead of
    /// restarting it at 1 — and a quiescence skip consumes nothing.
    #[tokio::test]
    async fn reconciler_failed_retry_consumes_exactly_one_attempt() {
        let ctx = migrated_ctx().await;
        let keys = ctx.keys().clone();
        let _guard = crate::util::ORDERBOOK_QUEUE_TEST_LOCK.lock().await;

        let order = Order {
            id: Uuid::new_v4(),
            kind: Kind::Sell.to_string(),
            status: Status::Canceled.to_string(),
            fiat_code: "USD".to_string(),
            payment_method: "bank".to_string(),
            expires_at: nostr_sdk::prelude::Timestamp::now().as_secs() as i64 + 3_600,
            ..Default::default()
        };
        let order = order.create(ctx.pool()).await.unwrap();
        crate::util::mark_orderbook_publish_failed(order.id);
        assert_eq!(crate::util::orderbook_publish_attempts(order.id), Some(1));

        // No reachable relays in tests: the republish is attempted and
        // fails, which must cost exactly one more attempt.
        reconcile_orderbook_once(ctx.pool(), &keys).await;
        assert_eq!(
            crate::util::orderbook_publish_attempts(order.id),
            Some(2),
            "a failed republish must increment the consumed attempts, not reset them"
        );

        // The republish just stamped the order, so the next pass hits the
        // quiescence guard: requeued without consuming an attempt.
        reconcile_orderbook_once(ctx.pool(), &keys).await;
        assert_eq!(
            crate::util::orderbook_publish_attempts(order.id),
            Some(2),
            "a quiescence skip must not consume an attempt"
        );

        // Leave the shared queue clean for other tests.
        let _ = crate::util::take_failed_orderbook_publishes();
    }

    /// Once an entry has consumed its attempt budget the reconciler drops
    /// it instead of republishing again: the retry cannot converge a relay
    /// that keeps failing — each extra cycle would only rewrite the healthy
    /// relays' copies with a fresh `created_at`. The residual divergence is
    /// bounded by the event's NIP-40 expiration.
    #[tokio::test]
    async fn reconciler_drops_entry_after_max_attempts() {
        let ctx = migrated_ctx().await;
        let keys = ctx.keys().clone();
        let _guard = crate::util::ORDERBOOK_QUEUE_TEST_LOCK.lock().await;

        let order = Order {
            id: Uuid::new_v4(),
            kind: Kind::Sell.to_string(),
            status: Status::Canceled.to_string(),
            fiat_code: "USD".to_string(),
            payment_method: "bank".to_string(),
            expires_at: nostr_sdk::prelude::Timestamp::now().as_secs() as i64 + 3_600,
            ..Default::default()
        };
        let order = order.create(ctx.pool()).await.unwrap();
        crate::util::requeue_orderbook_publish_failure(
            order.id,
            1,
            crate::util::MAX_ORDERBOOK_REPUBLISH_ATTEMPTS,
            crate::nip33::OrderPublication::Transition,
        );

        reconcile_orderbook_once(ctx.pool(), &keys).await;

        assert!(
            !crate::util::is_orderbook_publish_queued(order.id),
            "an entry at the attempt cap must be dropped, not retried"
        );
        // No stamp may have been created for the dropped entry: probing
        // with a past candidate must return it unchanged.
        let probe = crate::util::stamp_orderbook_event(
            order.id,
            nostr_sdk::prelude::Timestamp::from(1_700_000_000),
        );
        assert_eq!(
            probe.created_at.as_secs(),
            1_700_000_000,
            "a dropped entry must not be republished"
        );
    }

    // ── notify_users_canceled_order ──────────────────────────────────────

    #[tokio::test]
    async fn notify_cancel_enqueues_republish_for_maker_and_cancel_for_taker() {
        init_test_settings();
        // Sell order: taker is the buyer.
        let order = order_for_cancel(Kind::Sell, true);
        notify_users_canceled_order(&order, &order, Some(Action::NewOrder)).await;

        let actions = queued_actions_for(order.id).await;
        assert_eq!(actions.len(), 2, "maker and taker must both be notified");
        assert!(actions.contains(&Action::NewOrder));
        assert!(actions.contains(&Action::Canceled));
    }

    #[tokio::test]
    async fn notify_cancel_enqueues_two_cancel_notices_when_order_dies() {
        init_test_settings();
        // Buy order: taker is the seller; maker action is Canceled.
        let order = order_for_cancel(Kind::Buy, true);
        notify_users_canceled_order(&order, &order, Some(Action::Canceled)).await;

        let actions = queued_actions_for(order.id).await;
        assert_eq!(actions.len(), 2);
        assert!(actions.iter().all(|a| *a == Action::Canceled));
    }

    #[tokio::test]
    async fn notify_cancel_bails_out_on_unparseable_kind() {
        init_test_settings();
        let mut order = order_for_cancel(Kind::Sell, true);
        order.kind = "swap".to_string();
        notify_users_canceled_order(&order, &order, None).await;
        assert!(queued_actions_for(order.id).await.is_empty());
    }

    #[tokio::test]
    async fn notify_cancel_bails_out_when_pubkeys_are_missing() {
        init_test_settings();
        let order = order_for_cancel(Kind::Sell, false);
        notify_users_canceled_order(&order, &order, None).await;
        assert!(queued_actions_for(order.id).await.is_empty());
    }

    // ── enforce_escrow_deadline_pass ─────────────────────────────────────

    struct StubEscrow {
        cancel_error: Option<&'static str>,
        canceled: std::sync::Mutex<Vec<String>>,
        /// `(chain tip, HTLC expiry lookup result)`. `None` = no chain
        /// view (both probes error), driving the nominal-time fallback.
        heights: Option<(u32, Option<u32>)>,
        /// Calls to `chain_height` and `hold_invoice_expiry_height`, so a
        /// test can tell LND was not consulted at all.
        probes: usize,
        /// A release that lands while the guardian asks LND about the
        /// escrow: after the pass read its candidates, before it writes.
        /// Moves this order from `fiat-sent` to `settled-hold-invoice`,
        /// as `release_action`'s own CAS does.
        settle_on_probe: Option<(sqlx::SqlitePool, Uuid)>,
        /// What `hold_invoice_state` answers when no accepted HTLC backs
        /// the invoice. `Canceled` unless a test says otherwise.
        invoice_state: Option<InvoiceState>,
    }

    /// `event_id` written by the concurrent release in `settle_on_probe`.
    const CONCURRENT_RELEASE_EVENT_ID: &str = "concurrent-release-event";

    impl StubEscrow {
        fn ok() -> Self {
            Self {
                cancel_error: None,
                canceled: std::sync::Mutex::new(Vec::new()),
                heights: None,
                probes: 0,
                settle_on_probe: None,
                invoice_state: Some(InvoiceState::Canceled),
            }
        }

        fn failing(msg: &'static str) -> Self {
            Self {
                cancel_error: Some(msg),
                canceled: std::sync::Mutex::new(Vec::new()),
                heights: None,
                probes: 0,
                settle_on_probe: None,
                invoice_state: Some(InvoiceState::Canceled),
            }
        }

        fn with_invoice_state(mut self, state: Option<InvoiceState>) -> Self {
            self.invoice_state = state;
            self
        }

        fn with_heights(mut self, chain: u32, expiry: Option<u32>) -> Self {
            self.heights = Some((chain, expiry));
            self
        }

        fn settling_on_probe(mut self, pool: &sqlx::SqlitePool, order_id: Uuid) -> Self {
            self.settle_on_probe = Some((pool.clone(), order_id));
            self
        }

        fn canceled(&self) -> Vec<String> {
            self.canceled.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl EscrowBackend for StubEscrow {
        async fn create_hold_invoice(
            &mut self,
            _description: &str,
            _amount: i64,
        ) -> Result<(String, Vec<u8>, Vec<u8>), MostroError> {
            unreachable!("the guardian never creates invoices")
        }

        async fn settle_hold_invoice(&mut self, _preimage: &str) -> Result<(), MostroError> {
            unreachable!("the guardian never settles")
        }

        async fn cancel_hold_invoice(&mut self, hash: &str) -> Result<(), MostroError> {
            self.canceled.lock().unwrap().push(hash.to_string());
            match self.cancel_error {
                Some(msg) => Err(MostroInternalErr(ServiceError::LnNodeError(
                    msg.to_string(),
                ))),
                None => Ok(()),
            }
        }

        async fn chain_height(&mut self) -> Result<u32, MostroError> {
            self.probes += 1;
            self.heights.map(|(chain, _)| chain).ok_or_else(|| {
                MostroInternalErr(ServiceError::LnNodeError("no chain view".to_string()))
            })
        }

        async fn hold_invoice_expiry_height(
            &mut self,
            _hash: &str,
        ) -> Result<Option<u32>, MostroError> {
            self.probes += 1;
            if let Some((pool, order_id)) = self.settle_on_probe.take() {
                let settled = sqlx::query(
                    "UPDATE orders SET status = ?, event_id = ? WHERE id = ? AND status = ?",
                )
                .bind(Status::SettledHoldInvoice.to_string())
                .bind(CONCURRENT_RELEASE_EVENT_ID)
                .bind(order_id)
                .bind(Status::FiatSent.to_string())
                .execute(&pool)
                .await
                .unwrap();
                assert_eq!(settled.rows_affected(), 1, "the release must land");
            }
            self.heights.map(|(_, expiry)| expiry).ok_or_else(|| {
                MostroInternalErr(ServiceError::LnNodeError("no chain view".to_string()))
            })
        }

        async fn hold_invoice_state(
            &mut self,
            _hash: &str,
        ) -> Result<Option<InvoiceState>, MostroError> {
            Ok(self.invoice_state)
        }
    }

    /// Escrow stub that plays a concurrent handler: when the
    /// guardian asks LND for the HTLC expiry, `race_sql` commits first —
    /// the status change a user message lands while the tick runs.
    struct RacingEscrow {
        pool: sqlx::SqlitePool,
        race_sql: &'static str,
        chain: u32,
        expiry: Option<u32>,
        invoice_state: Option<InvoiceState>,
        cancel_error: Option<&'static str>,
        cancel_calls: usize,
    }

    #[async_trait::async_trait]
    impl EscrowBackend for RacingEscrow {
        async fn create_hold_invoice(
            &mut self,
            _description: &str,
            _amount: i64,
        ) -> Result<(String, Vec<u8>, Vec<u8>), MostroError> {
            unreachable!("the guardian never creates invoices")
        }

        async fn settle_hold_invoice(&mut self, _preimage: &str) -> Result<(), MostroError> {
            unreachable!("the guardian never settles")
        }

        async fn cancel_hold_invoice(&mut self, _hash: &str) -> Result<(), MostroError> {
            self.cancel_calls += 1;
            match self.cancel_error {
                Some(msg) => Err(MostroInternalErr(ServiceError::LnNodeError(
                    msg.to_string(),
                ))),
                None => Ok(()),
            }
        }

        async fn chain_height(&mut self) -> Result<u32, MostroError> {
            Ok(self.chain)
        }

        async fn hold_invoice_expiry_height(
            &mut self,
            _hash: &str,
        ) -> Result<Option<u32>, MostroError> {
            sqlx::query(self.race_sql)
                .execute(&self.pool)
                .await
                .unwrap();
            Ok(self.expiry)
        }

        async fn hold_invoice_state(
            &mut self,
            _hash: &str,
        ) -> Result<Option<InvoiceState>, MostroError> {
            Ok(self.invoice_state)
        }
    }

    async fn escrow_guardian_ctx(cltv: u32, margin: u32) -> AppContext {
        init_test_settings();
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        escrow_guardian_ctx_on(pool, cltv, margin)
    }

    /// A guardian context on an existing database, as after a restart.
    fn escrow_guardian_ctx_on(pool: sqlx::SqlitePool, cltv: u32, margin: u32) -> AppContext {
        let mut settings = test_settings();
        settings.lightning.hold_invoice_cltv_delta = cltv;
        settings.lightning.escrow_deadline_margin_blocks = margin;
        TestContextBuilder::new()
            .with_pool(Arc::new(pool))
            .with_settings(settings)
            .build()
    }

    fn escrow_backed_order(status: Status, held_at: i64) -> Order {
        Order {
            id: Uuid::new_v4(),
            kind: Kind::Sell.to_string(),
            status: status.to_string(),
            buyer_pubkey: Some(hex_key()),
            seller_pubkey: Some(hex_key()),
            creator_pubkey: hex_key(),
            fiat_code: "USD".to_string(),
            payment_method: "bank".to_string(),
            hash: Some("ab".repeat(32)),
            preimage: Some("cd".repeat(32)),
            invoice_held_at: held_at,
            ..Default::default()
        }
    }

    /// Kind-38386 publishes attempted while `logs` were captured. Logged
    /// before the client call; the test client has no relays.
    fn dispute_publish_attempts(logs: &str) -> usize {
        logs.matches("Publishing dispute event:").count()
    }

    /// A due `fiat-sent` order is released while the guardian is asking LND
    /// about its escrow (#1139). The guardian's snapshot is stale by the
    /// time it writes: it must not move the settled order back to
    /// `dispute`, touch its dispute row, notify anyone or publish.
    /// `resume`: a live dispute row already exists, so the guardian takes
    /// its resume path instead of filing a new dispute.
    async fn check_release_during_the_tick_wins(resume: bool) {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::FiatSent, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let existing_dispute = if resume {
            let mut dispute = Dispute::new(order.id, order.status.clone());
            dispute.status = DisputeStatus::InProgress.to_string();
            dispute.solver_pubkey = Some(hex_key());
            dispute.taken_at = now - 100;
            Some(dispute.create(ctx.pool()).await.unwrap())
        } else {
            None
        };
        let mut escrow = StubEscrow::ok()
            .with_heights(80, Some(100))
            .settling_on_probe(ctx.pool(), order.id);

        let (result, logs) =
            logged_on_this_thread(enforce_escrow_deadline_pass(&ctx, &mut escrow)).await;
        result.unwrap();
        assert!(
            escrow.settle_on_probe.is_none(),
            "the release must land during the pass"
        );

        let stored = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(stored.status, Status::SettledHoldInvoice.to_string());
        assert_eq!(stored.event_id, CONCURRENT_RELEASE_EVENT_ID);
        assert_eq!(
            (stored.buyer_dispute, stored.seller_dispute),
            (order.buyer_dispute, order.seller_dispute)
        );
        let dispute = sqlx::query_as::<_, Dispute>("SELECT * FROM disputes WHERE order_id = ?")
            .bind(order.id)
            .fetch_optional(ctx.pool())
            .await
            .unwrap();
        assert_eq!(dispute, existing_dispute);
        assert_eq!(
            owed_announcements(ctx.pool()).await,
            0,
            "a lost transition owes no announcement"
        );
        assert!(queued_actions_for(order.id).await.is_empty());
        assert_eq!(
            (
                dm_attempts(&logs, order.id, Action::DisputeInitiatedByYou),
                dm_attempts(&logs, order.id, Action::DisputeInitiatedByPeer),
            ),
            (0, 0),
            "no dispute notice: {logs}"
        );
        assert_eq!(dispute_publish_attempts(&logs), 0);
        assert!(escrow.canceled().is_empty());
    }

    /// How many dispute announcements the guardian still owes.
    async fn owed_announcements(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM dispute_announcements")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn escrow_deadline_new_dispute_loses_to_a_release_during_the_tick() {
        check_release_during_the_tick_wins(false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn escrow_deadline_resumed_dispute_loses_to_a_release_during_the_tick() {
        check_release_during_the_tick_wins(true).await;
    }

    /// The guardian won its CAS, then a release settled the order before
    /// the guardian announced the dispute (#1139). `release_action` accepts
    /// `dispute`, so this is a legal sequence. The announcement must be
    /// dropped: an `initiated` kind-38386 revision built after the release's
    /// `released` one would replace it on the relays while the trade is
    /// over. `closed`: the release also got through its dispute close, and
    /// the row now owes the `released` revision instead: the close publishes
    /// it once and best effort, and the test client has no relay to take it.
    /// Otherwise the order is settled and its dispute still open, which a
    /// release no longer leaves behind (it holds the order lock from before
    /// the settle through the close) but a crash between the two writes
    /// does; that announcement is simply dropped.
    async fn check_announcement_after_a_release(closed: bool) {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let order = escrow_backed_order(Status::FiatSent, Utc::now().timestamp() - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let dispute = open_escrow_deadline_dispute(ctx.pool(), &order)
            .await
            .expect("the guardian wins the CAS");

        // The release: its own CAS from `dispute`, then the dispute close.
        let settled = sqlx::query("UPDATE orders SET status = ? WHERE id = ? AND status = ?")
            .bind(Status::SettledHoldInvoice.to_string())
            .bind(order.id)
            .bind(Status::Dispute.to_string())
            .execute(ctx.pool())
            .await
            .unwrap();
        assert_eq!(settled.rows_affected(), 1);
        if closed {
            let order = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
            crate::app::dispute::close_dispute_after_resolution(
                &ctx,
                &ctx.order_locks().lock(order.id).await,
                &order,
                DisputeStatus::Released,
                ctx.keys(),
                "release",
            )
            .await;
        }

        let (outcome, logs) = logged_on_this_thread(announce_escrow_deadline_dispute(
            &ctx,
            order.id,
            dispute.id,
            ctx.keys(),
        ))
        .await;
        if closed {
            assert_eq!(
                outcome,
                Announcement::Pending,
                "the closing revision is owed until a relay accepts it"
            );
            assert_eq!(owed_announcements(ctx.pool()).await, 1);
            assert_eq!(dispute_publish_attempts(&logs), 1);
            assert!(
                logs.contains(r#""s", "released""#),
                "the closing revision is the one published: {logs}"
            );
        } else {
            assert_eq!(outcome, Announcement::Done, "nothing left to announce");
            assert_eq!(owed_announcements(ctx.pool()).await, 0);
            assert_eq!(dispute_publish_attempts(&logs), 0);
        }

        assert!(
            dm_attempts(&logs, order.id, Action::DisputeInitiatedByYou) == 0
                && dm_attempts(&logs, order.id, Action::DisputeInitiatedByPeer) == 0,
            "no dispute notice after the release: {logs}"
        );
        let expected = if closed {
            DisputeStatus::Released
        } else {
            DisputeStatus::Initiated
        };
        assert_eq!(
            find_dispute_by_order_id(ctx.pool(), order.id)
                .await
                .unwrap()
                .status,
            expected.to_string()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn escrow_deadline_owes_the_closing_revision_of_a_dispute_a_release_closed() {
        check_announcement_after_a_release(true).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn escrow_deadline_drops_the_announcement_once_the_order_is_settled() {
        check_announcement_after_a_release(false).await;
    }

    /// A due `fiat-sent` order already flagged `buyer_dispute` but with no
    /// dispute row: `setup_dispute(true)` refuses an order whose buyer flag
    /// is set, so the guardian must flip the status itself and still file
    /// the row, as `main` did, instead of failing on every tick.
    #[tokio::test(flavor = "current_thread")]
    async fn escrow_deadline_files_the_missing_row_of_a_buyer_flagged_order() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let mut order = escrow_backed_order(Status::FiatSent, Utc::now().timestamp() - 80_000);
        order.buyer_dispute = true;
        let order = order.create(ctx.pool()).await.unwrap();
        let mut escrow = StubEscrow::ok().with_heights(80, Some(100));

        let (result, logs) =
            logged_on_this_thread(enforce_escrow_deadline_pass(&ctx, &mut escrow)).await;
        result.unwrap();

        let stored = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(stored.status, Status::Dispute.to_string());
        assert!(stored.buyer_dispute && !stored.seller_dispute);
        let dispute = find_dispute_by_order_id(ctx.pool(), order.id)
            .await
            .expect("the missing row is filed");
        assert_eq!(dispute.status, DisputeStatus::Initiated.to_string());
        assert_notices_sent(&logs, order.id);
    }

    /// A handler can hold the order lock across an LND call (the cancel
    /// handler, an RPC admin cancel), so the announcement must not wait for
    /// it without a bound: a stuck holder would stall this pass and every
    /// later one. The dispute stays pending, and the next pass announces it
    /// once the lock is free, even though the order is no longer a
    /// `fiat-sent` candidate.
    #[tokio::test(flavor = "current_thread")]
    async fn escrow_deadline_retries_an_announcement_the_lock_held_up() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let order = escrow_backed_order(Status::FiatSent, Utc::now().timestamp() - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = StubEscrow::ok().with_heights(80, Some(100));

        let held = ctx.order_locks().lock(order.id).await;
        let (pass, logs) = logged_on_this_thread(tokio::time::timeout(
            std::time::Duration::from_secs(5),
            enforce_escrow_deadline_pass(&ctx, &mut escrow),
        ))
        .await;
        pass.expect("the pass must not wait for the order lock without a bound")
            .unwrap();
        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::Dispute.to_string()
        );
        assert_eq!(
            (
                dm_attempts(&logs, order.id, Action::DisputeInitiatedByYou),
                dm_attempts(&logs, order.id, Action::DisputeInitiatedByPeer),
            ),
            (0, 0),
            "no dispute notice: {logs}"
        );

        drop(held);
        let (result, logs) =
            logged_on_this_thread(enforce_escrow_deadline_pass(&ctx, &mut escrow)).await;
        result.unwrap();
        assert_notices_sent(&logs, order.id);
        assert_eq!(dispute_publish_attempts(&logs), 1);
    }

    /// A pending announcement is re-validated before it goes out: once the
    /// dispute is closed meanwhile, nobody is told a dispute opened. The
    /// close published its revision once and best effort, so until a relay
    /// takes the closing revision the row is the only record that the
    /// relays may still hold an older one: each pass publishes it again, and
    /// the row goes once a relay accepts it.
    #[tokio::test(flavor = "current_thread")]
    async fn escrow_deadline_publishes_the_closing_revision_of_a_pending_announcement() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let order = escrow_backed_order(Status::FiatSent, Utc::now().timestamp() - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = StubEscrow::ok().with_heights(80, Some(100));

        let held = ctx.order_locks().lock(order.id).await;
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            enforce_escrow_deadline_pass(&ctx, &mut escrow),
        )
        .await
        .expect("the pass must not wait for the order lock without a bound")
        .unwrap();
        // The holder closes the dispute, as a cooperative cancel would.
        sqlx::query("UPDATE orders SET status = 'cooperatively-canceled' WHERE id = ?")
            .bind(order.id)
            .execute(ctx.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE disputes SET status = 'cooperatively-canceled' WHERE order_id = ?")
            .bind(order.id)
            .execute(ctx.pool())
            .await
            .unwrap();
        drop(held);

        for pass in 1..=2 {
            let (result, logs) =
                logged_on_this_thread(enforce_escrow_deadline_pass(&ctx, &mut escrow)).await;
            result.unwrap();
            assert_eq!(
                dispute_publish_attempts(&logs),
                1,
                "pass {pass} publishes the closing revision again"
            );
            assert!(
                logs.contains(r#""s", "cooperatively-canceled""#),
                "the closing revision is the one published: {logs}"
            );
            assert_eq!(
                (
                    dm_attempts(&logs, order.id, Action::DisputeInitiatedByYou),
                    dm_attempts(&logs, order.id, Action::DisputeInitiatedByPeer),
                ),
                (0, 0),
                "no dispute notice for a closed dispute: {logs}"
            );
        }
        assert_eq!(owed_announcements(ctx.pool()).await, 1);

        let relay = nostr_sdk::local_relay::MockRelay::run()
            .await
            .expect("mock relay");
        ctx.nostr_client()
            .add_relay(relay.url().await)
            .await
            .unwrap();
        ctx.nostr_client()
            .connect()
            .and_wait(std::time::Duration::from_secs(5))
            .await;
        let (result, logs) =
            logged_on_this_thread(enforce_escrow_deadline_pass(&ctx, &mut escrow)).await;
        result.unwrap();
        assert_eq!(dispute_publish_attempts(&logs), 1);
        assert_eq!(owed_announcements(ctx.pool()).await, 0);
        assert!(queued_actions_for(order.id).await.is_empty());
    }

    /// The solvers learn about a guardian dispute only from its kind-38386
    /// event, and a disputed order is no longer a `fiat-sent` candidate, so
    /// nothing else would find it again. Until a relay accepts the event,
    /// every pass publishes it again (the parties' notices are covered by
    /// `escrow_deadline_retries_the_parties_notices_until_a_relay_accepts_them`).
    /// The test client starts with no relay, so nothing is accepted until
    /// one is added.
    #[tokio::test(flavor = "current_thread")]
    async fn escrow_deadline_republishes_the_announcement_until_a_relay_accepts_it() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let order = escrow_backed_order(Status::FiatSent, Utc::now().timestamp() - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = StubEscrow::ok().with_heights(80, Some(100));

        for pass in 1..=2 {
            let (result, logs) =
                logged_on_this_thread(enforce_escrow_deadline_pass(&ctx, &mut escrow)).await;
            result.unwrap();
            assert_eq!(
                dispute_publish_attempts(&logs),
                1,
                "pass {pass} publishes the unaccepted announcement"
            );
        }
        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::Dispute.to_string()
        );

        let relay = nostr_sdk::local_relay::MockRelay::run()
            .await
            .expect("mock relay");
        ctx.nostr_client()
            .add_relay(relay.url().await)
            .await
            .unwrap();
        ctx.nostr_client()
            .connect()
            .and_wait(std::time::Duration::from_secs(5))
            .await;
        let (result, logs) =
            logged_on_this_thread(enforce_escrow_deadline_pass(&ctx, &mut escrow)).await;
        result.unwrap();
        assert_eq!(dispute_publish_attempts(&logs), 1);

        let (result, logs) =
            logged_on_this_thread(enforce_escrow_deadline_pass(&ctx, &mut escrow)).await;
        result.unwrap();
        assert_eq!(
            dispute_publish_attempts(&logs),
            0,
            "an accepted announcement is not published again"
        );
        assert_eq!(owed_announcements(ctx.pool()).await, 0);
    }

    /// Both parties' dispute notices were sent once while `logs` were
    /// captured.
    fn assert_notices_sent(logs: &str, order_id: Uuid) {
        assert_eq!(
            (
                dm_attempts(logs, order_id, Action::DisputeInitiatedByYou),
                dm_attempts(logs, order_id, Action::DisputeInitiatedByPeer),
            ),
            (1, 1),
            "both parties are notified: {logs}"
        );
    }

    /// Direct-message sends of `action` for `order_id` attempted while
    /// `logs` were captured, delivered or not.
    fn dm_attempts(logs: &str, order_id: Uuid, action: Action) -> usize {
        let (order_id, action) = (order_id.to_string(), format!("action={action}"));
        logs.lines()
            .filter(|line| {
                line.contains("Sending message")
                    && line.contains(&action)
                    && line.contains(&order_id)
            })
            .count()
    }

    /// The parties' notices are owed like the solvers' event. Queued in
    /// memory they were lost on a crash or after the flusher's retries, with
    /// the row already saying they went out. Each is sent until a relay
    /// accepts it, and never again after that.
    #[tokio::test(flavor = "current_thread")]
    async fn escrow_deadline_retries_the_parties_notices_until_a_relay_accepts_them() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let order = escrow_backed_order(Status::FiatSent, Utc::now().timestamp() - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = StubEscrow::ok().with_heights(80, Some(100));
        let attempts = |logs: &str| {
            (
                dm_attempts(logs, order.id, Action::DisputeInitiatedByYou),
                dm_attempts(logs, order.id, Action::DisputeInitiatedByPeer),
            )
        };

        for pass in 1..=2 {
            let (result, logs) =
                logged_on_this_thread(enforce_escrow_deadline_pass(&ctx, &mut escrow)).await;
            result.unwrap();
            assert_eq!(
                attempts(&logs),
                (1, 1),
                "pass {pass} sends both notices again"
            );
        }

        let relay = nostr_sdk::local_relay::MockRelay::run()
            .await
            .expect("mock relay");
        ctx.nostr_client()
            .add_relay(relay.url().await)
            .await
            .unwrap();
        ctx.nostr_client()
            .connect()
            .and_wait(std::time::Duration::from_secs(5))
            .await;
        let (result, logs) =
            logged_on_this_thread(enforce_escrow_deadline_pass(&ctx, &mut escrow)).await;
        result.unwrap();
        assert_eq!(attempts(&logs), (1, 1));

        let (result, logs) =
            logged_on_this_thread(enforce_escrow_deadline_pass(&ctx, &mut escrow)).await;
        result.unwrap();
        assert_eq!(
            attempts(&logs),
            (0, 0),
            "delivered notices are not sent again"
        );
        assert_eq!(owed_announcements(ctx.pool()).await, 0);
    }

    /// An order the guardian already moved to `dispute`, whose announcement
    /// is still owed.
    async fn owe_announcement(pool: &sqlx::SqlitePool) -> Dispute {
        let mut order = escrow_backed_order(Status::Dispute, Utc::now().timestamp() - 80_000);
        order.buyer_dispute = true;
        let order = order.create(pool).await.unwrap();
        let dispute = Dispute::new(order.id, Status::FiatSent.to_string())
            .create(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO dispute_announcements (dispute_id, order_id, created_at) VALUES (?, ?, ?)",
        )
        .bind(dispute.id)
        .bind(order.id)
        .bind(Utc::now().timestamp())
        .execute(pool)
        .await
        .unwrap();
        dispute
    }

    /// Connect the context's client to a relay that never answers an
    /// `EVENT`, so every publish waits out nostr-sdk's own `OK` timeout.
    async fn connect_silent_relay(ctx: &AppContext) -> nostr_sdk::local_relay::LocalRelay {
        let silent = crate::publish::tests::silent_relay().await;
        ctx.nostr_client()
            .add_relay(silent.url().await)
            .await
            .unwrap();
        ctx.nostr_client()
            .connect()
            .and_wait(std::time::Duration::from_secs(5))
            .await;
        silent
    }

    /// Owed announcements persist, so a relay outage can leave a backlog,
    /// and each of its publishes then waits out the relays' timeout. The
    /// guardian's first job is the escrows near their CLTV horizon: those
    /// are handled before the backlog, and the backlog is bounded so it
    /// cannot hold the next pass back either.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn escrow_deadline_protects_due_escrows_before_announcing_a_backlog() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        for _ in 0..3 {
            owe_announcement(ctx.pool()).await;
        }
        let due = escrow_backed_order(Status::FiatSent, Utc::now().timestamp() - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let _silent = connect_silent_relay(&ctx).await;

        let pass = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                let mut escrow = StubEscrow::ok().with_heights(80, Some(100));
                enforce_escrow_deadline_pass(&ctx, &mut escrow).await
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while status_of(ctx.pool(), due.id).await != Status::Dispute.to_string() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the due escrow is protected before the backlog is announced");
        tokio::time::timeout(std::time::Duration::from_secs(5), pass)
            .await
            .expect("the backlog does not hold the pass for a relay timeout per row")
            .unwrap()
            .unwrap();
        assert_eq!(
            owed_announcements(ctx.pool()).await,
            4,
            "nothing a relay did not take is dropped"
        );
    }

    /// A backlog larger than one pass can announce is worked off oldest
    /// attempt first: a pass starts with the rows the previous one did not
    /// reach, so rows that keep failing cannot starve the others.
    #[tokio::test(flavor = "current_thread")]
    async fn escrow_deadline_announces_the_backlog_it_did_not_reach_first() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let mut owed = Vec::new();
        for _ in 0..4 {
            owed.push(owe_announcement(ctx.pool()).await.id);
        }
        let _silent = connect_silent_relay(&ctx).await;
        let mut escrow = StubEscrow::ok().with_heights(80, Some(100));
        let attempted = |logs: &str| -> Vec<Uuid> {
            owed.iter()
                .copied()
                .filter(|id| logs.contains(&id.to_string()))
                .collect()
        };

        let (result, first) = logged_on_this_thread(tokio::time::timeout(
            std::time::Duration::from_secs(5),
            enforce_escrow_deadline_pass(&ctx, &mut escrow),
        ))
        .await;
        result.expect("a pass is bounded").unwrap();
        let (result, second) = logged_on_this_thread(tokio::time::timeout(
            std::time::Duration::from_secs(5),
            enforce_escrow_deadline_pass(&ctx, &mut escrow),
        ))
        .await;
        result.expect("a pass is bounded").unwrap();

        let (first, second) = (attempted(&first), attempted(&second));
        // Two at a time in tests, and each waits out the silent relay well
        // past the pass's budget: a pass reaches exactly one round.
        assert_eq!(first.len(), 2, "one round per pass: {first:?}");
        assert!(
            second.iter().all(|id| !first.contains(id)),
            "the next pass starts with the rows the last one did not reach: {first:?} then {second:?}"
        );
    }

    /// An announcement the order lock held up is still owed after a restart:
    /// a new context on the same database announces it on its first pass.
    #[tokio::test(flavor = "current_thread")]
    async fn escrow_deadline_announces_a_held_up_dispute_after_a_restart() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let order = escrow_backed_order(Status::FiatSent, Utc::now().timestamp() - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = StubEscrow::ok().with_heights(80, Some(100));

        let held = ctx.order_locks().lock(order.id).await;
        let (pass, logs) = logged_on_this_thread(tokio::time::timeout(
            std::time::Duration::from_secs(5),
            enforce_escrow_deadline_pass(&ctx, &mut escrow),
        ))
        .await;
        pass.expect("the pass must not wait for the order lock without a bound")
            .unwrap();
        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::Dispute.to_string()
        );
        assert_eq!(
            (
                dm_attempts(&logs, order.id, Action::DisputeInitiatedByYou),
                dm_attempts(&logs, order.id, Action::DisputeInitiatedByPeer),
            ),
            (0, 0),
            "no dispute notice: {logs}"
        );
        drop(held);

        // The daemon restarts: same database, fresh context.
        let restarted = escrow_guardian_ctx_on(ctx.pool().clone(), 144, 24);
        let (result, logs) =
            logged_on_this_thread(enforce_escrow_deadline_pass(&restarted, &mut escrow)).await;
        result.unwrap();
        assert_eq!(dispute_publish_attempts(&logs), 1);
        assert_notices_sent(&logs, order.id);
    }

    /// Resuming a dispute a solver already took. `InProgress` is no proof
    /// that the take's revision reached a relay: the take persists it before
    /// it publishes, and a crash in between leaves this row as the only
    /// record. The guardian publishes the current `in-progress` revision,
    /// stamped under the order lock like every other revision, and keeps the
    /// row until a relay accepts it.
    #[tokio::test(flavor = "current_thread")]
    async fn escrow_deadline_republishes_the_revision_of_a_dispute_a_solver_took() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::FiatSent, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut taken = Dispute::new(order.id, order.status.clone());
        taken.status = DisputeStatus::InProgress.to_string();
        taken.solver_pubkey = Some(hex_key());
        taken.taken_at = now - 100;
        taken.create(ctx.pool()).await.unwrap();
        let mut escrow = StubEscrow::ok().with_heights(80, Some(100));

        let (result, logs) =
            logged_on_this_thread(enforce_escrow_deadline_pass(&ctx, &mut escrow)).await;
        result.unwrap();

        let stored = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(stored.status, Status::Dispute.to_string());
        assert_notices_sent(&logs, order.id);
        assert_eq!(dispute_publish_attempts(&logs), 1);
        assert!(
            logs.contains("in-progress"),
            "the current revision is the one published: {logs}"
        );
        assert_eq!(
            owed_announcements(ctx.pool()).await,
            1,
            "owed until a relay accepts it"
        );
    }

    /// A relay that holds one kind of event until the test lets it through:
    /// the kind-38386 dispute events ([`Self::dispute_events`]) or the
    /// parties' notices ([`Self::notices`]). It records the `s` tag of every
    /// dispute event that arrives. The other kind is accepted at once.
    #[derive(Debug, Clone)]
    struct GatedDisputeEvents {
        holds_dispute_events: bool,
        arrived: Arc<tokio::sync::Notify>,
        gate: Arc<tokio::sync::Semaphore>,
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl GatedDisputeEvents {
        fn holding(holds_dispute_events: bool) -> Self {
            Self {
                holds_dispute_events,
                arrived: Arc::new(tokio::sync::Notify::new()),
                gate: Arc::new(tokio::sync::Semaphore::new(0)),
                seen: Arc::default(),
            }
        }

        fn dispute_events() -> Self {
            Self::holding(true)
        }

        fn notices() -> Self {
            Self::holding(false)
        }

        /// Run a relay with this policy and connect the context's client.
        async fn connect(&self, ctx: &AppContext) -> nostr_sdk::local_relay::LocalRelay {
            let relay = nostr_sdk::local_relay::LocalRelay::builder()
                .write_policy(self.clone())
                .build();
            relay.run().await.expect("run gated relay");
            ctx.nostr_client()
                .add_relay(relay.url().await)
                .await
                .unwrap();
            ctx.nostr_client()
                .connect()
                .and_wait(std::time::Duration::from_secs(5))
                .await;
            relay
        }
    }

    impl nostr_sdk::local_relay::WritePolicy for GatedDisputeEvents {
        fn admit_event<'a>(
            &'a self,
            event: &'a nostr_sdk::prelude::Event,
            _addr: &'a std::net::SocketAddr,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = nostr_sdk::local_relay::WritePolicyResult>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                let dispute_event = event.kind == nostr_sdk::prelude::Kind::Custom(38386);
                if dispute_event {
                    let status = event
                        .tags
                        .iter()
                        .find_map(|tag| match tag.as_slice() {
                            [name, value, ..] if name == "s" => Some(value.clone()),
                            _ => None,
                        })
                        .unwrap_or_default();
                    self.seen.lock().unwrap().push(status);
                }
                if dispute_event == self.holds_dispute_events {
                    self.arrived.notify_one();
                    self.gate.acquire().await.expect("gate open").forget();
                }
                nostr_sdk::local_relay::WritePolicyResult::Accept
            })
        }
    }

    /// The row is cleared on the ACK of a revision built before the order
    /// lock was released. A solver can take the dispute in that window,
    /// persisting and stamping `in-progress`, and stop before it publishes
    /// it. The late ACK of the `initiated` revision must not clear the row
    /// then: the next attempt publishes the newer revision.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn escrow_deadline_keeps_owing_a_revision_that_landed_before_the_ack() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let dispute = owe_announcement(ctx.pool()).await;
        let relay_policy = GatedDisputeEvents::dispute_events();
        let _relay = relay_policy.connect(&ctx).await;

        let announce = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                announce_escrow_deadline_dispute(&ctx, dispute.order_id, dispute.id, ctx.keys())
                    .await
            }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            relay_policy.arrived.notified(),
        )
        .await
        .expect("the initiated revision reaches the relay");
        // A solver takes the dispute while that revision waits for its ACK,
        // and stops before publishing its own.
        {
            let _take = ctx.order_locks().lock(dispute.order_id).await;
            sqlx::query("UPDATE disputes SET status = ?, solver_pubkey = ? WHERE id = ?")
                .bind(DisputeStatus::InProgress.to_string())
                .bind(hex_key())
                .bind(dispute.id)
                .execute(ctx.pool())
                .await
                .unwrap();
        }
        relay_policy.gate.add_permits(1);
        assert_eq!(
            announce.await.unwrap(),
            Announcement::Pending,
            "the accepted revision is no longer the current one"
        );
        assert_eq!(owed_announcements(ctx.pool()).await, 1);

        relay_policy.gate.add_permits(16);
        assert_eq!(
            announce_escrow_deadline_dispute(&ctx, dispute.order_id, dispute.id, ctx.keys()).await,
            Announcement::Done
        );
        assert_eq!(owed_announcements(ctx.pool()).await, 0);
        assert_eq!(
            *relay_policy.seen.lock().unwrap(),
            vec![
                DisputeStatus::Initiated.to_string(),
                DisputeStatus::InProgress.to_string()
            ]
        );
    }

    /// The parties' notices are decided under the order lock, and a release
    /// or `admin-settle` closes the dispute under the same lock. Sent after
    /// the lock is released, a notice can reach a party after the trade was
    /// closed, and a direct message cannot be taken back. The lock is held
    /// until the notices are accepted, so a close waits for them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn escrow_deadline_holds_the_order_lock_while_the_notices_are_in_flight() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let dispute = owe_announcement(ctx.pool()).await;
        let relay_policy = GatedDisputeEvents::notices();
        let _relay = relay_policy.connect(&ctx).await;

        let announce = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                announce_escrow_deadline_dispute(&ctx, dispute.order_id, dispute.id, ctx.keys())
                    .await
            }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            relay_policy.arrived.notified(),
        )
        .await
        .expect("a notice reaches the relay");
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                ctx.order_locks().lock(dispute.order_id),
            )
            .await
            .is_err(),
            "a close must not run while the dispute's opening notices are in flight"
        );

        relay_policy.gate.add_permits(16);
        assert_eq!(announce.await.unwrap(), Announcement::Done);
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            ctx.order_locks().lock(dispute.order_id),
        )
        .await
        .expect("the lock is free once the notices are accepted");
    }

    /// Holding the lock across the notices is bounded: with a relay that
    /// never answers them, a close waits at most `ANNOUNCE_NOTICE_WAIT`. The
    /// notices are not recorded as delivered, and the next attempt, which
    /// finds the dispute closed, does not send them again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn escrow_deadline_bounds_the_lock_hold_on_notices_no_relay_accepts() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let dispute = owe_announcement(ctx.pool()).await;
        let relay_policy = GatedDisputeEvents::notices();
        let _relay = relay_policy.connect(&ctx).await;

        let started = std::time::Instant::now();
        let announce = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                announce_escrow_deadline_dispute(&ctx, dispute.order_id, dispute.id, ctx.keys())
                    .await
            }
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            relay_policy.arrived.notified(),
        )
        .await
        .expect("a notice reaches the relay");
        // A release that waits for the lock, then closes the dispute.
        let release = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            ctx.order_locks().lock(dispute.order_id),
        )
        .await
        .expect("the hold on the lock is bounded");
        sqlx::query("UPDATE orders SET status = ? WHERE id = ?")
            .bind(Status::SettledHoldInvoice.to_string())
            .bind(dispute.order_id)
            .execute(ctx.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE disputes SET status = ? WHERE id = ?")
            .bind(DisputeStatus::Released.to_string())
            .bind(dispute.id)
            .execute(ctx.pool())
            .await
            .unwrap();
        drop(release);
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), announce)
                .await
                .expect("the attempt does not wait out the relay")
                .unwrap(),
            Announcement::Pending,
            "unaccepted notices are still owed"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(3));

        // The test relay handles a connection's messages in order, so the
        // held notices would also hold the next event. Let them through:
        // what matters is that no new notice is sent.
        relay_policy.gate.add_permits(16);
        let (outcome, logs) = logged_on_this_thread(announce_escrow_deadline_dispute(
            &ctx,
            dispute.order_id,
            dispute.id,
            ctx.keys(),
        ))
        .await;
        assert_eq!(
            (
                dm_attempts(&logs, dispute.order_id, Action::DisputeInitiatedByYou),
                dm_attempts(&logs, dispute.order_id, Action::DisputeInitiatedByPeer),
            ),
            (0, 0),
            "no opening notice once the dispute is closed: {logs}"
        );
        assert_eq!(outcome, Announcement::Done);
        assert_eq!(owed_announcements(ctx.pool()).await, 0);
        assert_eq!(
            relay_policy.seen.lock().unwrap().last().map(String::as_str),
            Some("released")
        );
    }

    /// A terminal dispute row on a `fiat-sent` order has no known cause
    /// (#1139). Reopening it could undo a recorded resolution, so the
    /// guardian leaves both rows alone and raises it at `error!` for the
    /// operator, once per pass.
    #[tokio::test(flavor = "current_thread")]
    async fn escrow_deadline_reports_a_terminal_dispute_on_a_fiat_sent_order() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::FiatSent, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut prior = Dispute::new(order.id, order.status.clone());
        prior.status = DisputeStatus::Settled.to_string();
        prior.solver_pubkey = Some(hex_key());
        prior.taken_at = now - 90_000;
        let prior = prior.create(ctx.pool()).await.unwrap();
        let mut escrow = StubEscrow::ok().with_heights(80, Some(100));

        let (result, logs) =
            logged_on_this_thread(enforce_escrow_deadline_pass(&ctx, &mut escrow)).await;
        result.unwrap();

        let order_id = order.id.to_string();
        let reports: Vec<_> = logs
            .lines()
            .filter(|line| line.contains(&order_id) && line.contains("not reopening"))
            .collect();
        assert_eq!(reports.len(), 1, "one report per pass: {logs}");
        assert!(reports[0].contains("ERROR"), "error level: {logs}");
        assert!(reports[0].contains("operator intervention required"));

        let stored = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(stored.status, Status::FiatSent.to_string());
        assert_eq!(stored.event_id, order.event_id);
        assert_eq!(
            (stored.buyer_dispute, stored.seller_dispute),
            (order.buyer_dispute, order.seller_dispute)
        );
        assert_eq!(
            find_dispute_by_order_id(ctx.pool(), order.id)
                .await
                .unwrap(),
            prior
        );
        assert!(queued_actions_for(order.id).await.is_empty());
        assert_eq!(dispute_publish_attempts(&logs), 0);
        assert!(escrow.canceled().is_empty());
    }

    #[tokio::test]
    async fn escrow_deadline_cancels_due_active_order_and_refunds_seller() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        // Guard window is (144 - 24) * 600 = 72_000s; this escrow was
        // observed 80_000s ago, so it is due.
        let order = escrow_backed_order(Status::Active, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = StubEscrow::ok();

        enforce_escrow_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        let updated = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(updated.status, Status::Canceled.to_string());
        assert_eq!(
            escrow.canceled(),
            vec![order.hash.clone().unwrap()],
            "the hold invoice must be canceled proactively, before LND does it"
        );
        let actions = queued_actions_for(order.id).await;
        assert_eq!(actions.len(), 2, "both parties must be told: {actions:?}");
        assert!(actions.iter().all(|a| *a == Action::Canceled));
    }

    /// The `Locked` taker bond of `order`, posted by its buyer. No hash,
    /// so the release needs no LND.
    async fn locked_taker_bond(pool: &sqlx::SqlitePool, order: &Order) -> bond::Bond {
        let mut taker_bond = bond::Bond::new_requested(
            order.id,
            order.buyer_pubkey.clone().unwrap(),
            bond::BondRole::Taker,
            1_000,
        );
        taker_bond.state = bond::BondState::Locked.to_string();
        taker_bond.hash = None;
        bond::db::create_bond(pool, taker_bond).await.unwrap()
    }

    async fn bond_state(pool: &sqlx::SqlitePool, bond_id: Uuid) -> String {
        bond::Bond::by_id(pool, bond_id)
            .await
            .unwrap()
            .unwrap()
            .state
    }

    #[tokio::test]
    async fn escrow_deadline_releases_the_taker_bond_of_the_order_it_cancels() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::Active, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let taker_bond = locked_taker_bond(ctx.pool(), &order).await;
        let mut escrow = StubEscrow::ok();

        enforce_escrow_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::Canceled.to_string()
        );
        assert_eq!(
            bond_state(ctx.pool(), taker_bond.id).await,
            bond::BondState::Released.to_string(),
            "a canceled order must not keep the taker's bond locked"
        );
    }

    /// The order is stored `canceled` before the refund, so a failed cancel
    /// RPC no longer keeps the trade alive: the order is canceled, both
    /// parties are told, the taker's bond goes back, and the seller's
    /// refund is left to LND's auto-cancel near the HTLC expiry. Same with
    /// and without a chain view.
    #[tokio::test]
    async fn escrow_deadline_leaves_a_failed_cancel_to_lnd() {
        for escrow in [
            // Accepted HTLC 10 blocks from expiry: due on chain evidence.
            StubEscrow::failing("transport: connection refused")
                .with_heights(900_000, Some(900_010)),
            // No chain view: due on the nominal clock.
            StubEscrow::failing("transport: connection refused"),
        ] {
            let ctx = escrow_guardian_ctx(144, 24).await;
            let now = Utc::now().timestamp();
            let order = escrow_backed_order(Status::Active, now - 90_000)
                .create(ctx.pool())
                .await
                .unwrap();
            let taker_bond = locked_taker_bond(ctx.pool(), &order).await;
            let mut escrow = escrow;

            enforce_escrow_deadline_pass(&ctx, &mut escrow)
                .await
                .unwrap();

            assert_eq!(
                escrow.canceled(),
                vec![order.hash.clone().unwrap()],
                "the refund is still attempted"
            );
            assert_eq!(
                status_of(ctx.pool(), order.id).await,
                Status::Canceled.to_string()
            );
            let actions = queued_actions_for(order.id).await;
            assert_eq!(actions.len(), 2, "{actions:?}");
            assert!(actions.iter().all(|a| *a == Action::Canceled));
            assert_eq!(
                bond_state(ctx.pool(), taker_bond.id).await,
                bond::BondState::Released.to_string()
            );
        }
    }

    #[tokio::test]
    async fn escrow_deadline_opening_a_dispute_keeps_the_taker_bond() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::FiatSent, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let taker_bond = locked_taker_bond(ctx.pool(), &order).await;
        let mut escrow = StubEscrow::ok();

        enforce_escrow_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        // The order is open for a solver, who may still slash the bond.
        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::Dispute.to_string()
        );
        assert_eq!(
            bond_state(ctx.pool(), taker_bond.id).await,
            bond::BondState::Locked.to_string()
        );
    }

    #[tokio::test]
    async fn escrow_deadline_fixes_state_when_lnd_already_canceled() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::Active, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = StubEscrow::failing("invoice already canceled");

        enforce_escrow_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        let updated = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(
            updated.status,
            Status::Canceled.to_string(),
            "the HTLC is verifiably gone — the order must not keep looking live"
        );
    }

    #[tokio::test]
    async fn escrow_deadline_opens_dispute_on_fiat_sent_without_touching_escrow() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::FiatSent, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = StubEscrow::ok();

        let (result, logs) =
            logged_on_this_thread(enforce_escrow_deadline_pass(&ctx, &mut escrow)).await;
        result.unwrap();

        let updated = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(updated.status, Status::Dispute.to_string());
        assert!(
            find_dispute_by_order_id(ctx.pool(), order.id).await.is_ok(),
            "a solver must be able to pick up the dispute"
        );
        assert!(
            escrow.canceled().is_empty(),
            "the escrow is the solver's only leverage — never canceled here"
        );
        assert_notices_sent(&logs, order.id);
    }

    #[tokio::test]
    async fn escrow_deadline_resumes_a_half_completed_dispute_transition() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::FiatSent, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        // An `initiated` dispute row on a still-`fiat-sent` order can only
        // mean a previous pass (or a user dispute) died between the two
        // writes: the pass must finish the transition, not skip it.
        let prior = Dispute::new(order.id, order.status.clone())
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = StubEscrow::ok();

        let (result, logs) =
            logged_on_this_thread(enforce_escrow_deadline_pass(&ctx, &mut escrow)).await;
        result.unwrap();

        let updated = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(updated.status, Status::Dispute.to_string());
        let dispute = find_dispute_by_order_id(ctx.pool(), order.id)
            .await
            .unwrap();
        assert_eq!(dispute.id, prior.id, "the existing row is reused");
        assert_eq!(dispute.status, DisputeStatus::Initiated.to_string());
        assert!(escrow.canceled().is_empty());
        assert_notices_sent(&logs, order.id);
    }

    #[tokio::test]
    async fn escrow_deadline_acts_on_chain_height_when_blocks_run_fast() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        // Only 40_000s elapsed — inside the nominal 72_000s window — but
        // the chain says the HTLC is within the 24-block margin of its
        // expiry: blocks came in fast, and the guardian must act now.
        let order = escrow_backed_order(Status::Active, now - 40_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = StubEscrow::ok().with_heights(900_000, Some(900_010));

        enforce_escrow_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        let updated = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(updated.status, Status::Canceled.to_string());
        assert_eq!(escrow.canceled(), vec![order.hash.clone().unwrap()]);
    }

    #[tokio::test]
    async fn escrow_deadline_trusts_a_live_htlc_over_the_nominal_clock() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        // The nominal clock says long overdue, but the chain shows the
        // HTLC still 100 blocks from expiry (slow blocks, or a payer that
        // chose a larger final CLTV delta): nothing to do yet.
        let order = escrow_backed_order(Status::Active, now - 200_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = StubEscrow::ok().with_heights(900_000, Some(900_100));

        enforce_escrow_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        let updated = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(updated.status, Status::Active.to_string());
        assert!(escrow.canceled().is_empty());
    }

    #[tokio::test]
    async fn escrow_deadline_fixes_state_when_no_htlc_backs_the_invoice() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        // LND reports no accepted HTLC behind the invoice: the escrow is
        // verifiably gone, so even a transient cancel error must not keep
        // the order looking live.
        let order = escrow_backed_order(Status::Active, now - 40_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow =
            StubEscrow::failing("transport: connection refused").with_heights(900_000, None);

        enforce_escrow_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        let updated = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(updated.status, Status::Canceled.to_string());
    }

    /// `fiat-sent` and `release` land between the tick's snapshot and its
    /// LND lookup: the invoice is settled, so no accepted HTLC backs it.
    /// That is a claimed escrow, not a refunded one — the order must reach
    /// the payout path, not `canceled`.
    #[tokio::test]
    async fn escrow_deadline_leaves_an_order_whose_escrow_was_just_settled() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::Active, now - 40_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let taker_bond = locked_taker_bond(ctx.pool(), &order).await;
        let mut escrow = RacingEscrow {
            pool: ctx.pool().clone(),
            // What `release_action` persists after settling the invoice.
            race_sql: "UPDATE orders SET status = 'settled-hold-invoice', hold_settled_at = 1",
            chain: 800_000,
            expiry: None,
            invoice_state: Some(InvoiceState::Settled),
            cancel_error: Some("code=Unknown message=invoice already settled"),
            cancel_calls: 0,
        };

        enforce_escrow_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::SettledHoldInvoice.to_string()
        );
        assert_eq!(escrow.cancel_calls, 0, "a settled escrow is never canceled");
        assert!(queued_actions_for(order.id).await.is_empty());
        assert_eq!(
            bond_state(ctx.pool(), taker_bond.id).await,
            bond::BondState::Locked.to_string()
        );
    }

    /// LND already reports the invoice settled while the row is still
    /// `active` / `fiat-sent`: the release handler settled it and has not
    /// stored its transition yet. The re-read cannot save the order here —
    /// only the invoice state can. A settled escrow is never canceled and
    /// never turned into a dispute.
    #[tokio::test]
    async fn escrow_deadline_leaves_a_settled_invoice_before_the_release_is_stored() {
        for status in [Status::Active, Status::FiatSent] {
            let ctx = escrow_guardian_ctx(144, 24).await;
            let now = Utc::now().timestamp();
            let order = escrow_backed_order(status, now - 80_000)
                .create(ctx.pool())
                .await
                .unwrap();
            let mut escrow = StubEscrow::ok()
                .with_heights(900_000, None)
                .with_invoice_state(Some(InvoiceState::Settled));

            enforce_escrow_deadline_pass(&ctx, &mut escrow)
                .await
                .unwrap();

            assert_eq!(status_of(ctx.pool(), order.id).await, status.to_string());
            assert!(
                escrow.canceled().is_empty(),
                "{status}: a settled escrow is never canceled"
            );
            assert!(
                queued_actions_for(order.id).await.is_empty(),
                "{status}: nobody is told anything"
            );
            assert!(
                find_dispute_by_order_id(ctx.pool(), order.id)
                    .await
                    .is_err(),
                "{status}: no dispute is opened"
            );
        }
    }

    /// No accepted HTLC and an invoice still `Open`: nothing is held, but
    /// nothing proves a refund either. Leave the order alone.
    #[tokio::test]
    async fn escrow_deadline_skips_an_order_whose_invoice_is_open() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::Active, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = StubEscrow::ok()
            .with_heights(900_000, None)
            .with_invoice_state(Some(InvoiceState::Open));

        enforce_escrow_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::Active.to_string()
        );
        assert!(escrow.canceled().is_empty());
    }

    /// A `fiat-sent` order whose invoice is `Open` with no accepted HTLC
    /// has a fiat claim no escrow backs: it must still reach the dispute,
    /// not be skipped on every tick.
    #[tokio::test]
    async fn escrow_deadline_disputes_a_fiat_sent_order_whose_invoice_is_open() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::FiatSent, now - 40_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = StubEscrow::ok()
            .with_heights(900_000, None)
            .with_invoice_state(Some(InvoiceState::Open));

        let (result, logs) =
            logged_on_this_thread(enforce_escrow_deadline_pass(&ctx, &mut escrow)).await;
        result.unwrap();

        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::Dispute.to_string()
        );
        assert!(escrow.canceled().is_empty(), "a dispute never cancels");
        assert_notices_sent(&logs, order.id);
    }

    async fn due_tick_race(race_sql: &'static str) -> (String, usize, Vec<Action>) {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::Active, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = RacingEscrow {
            pool: ctx.pool().clone(),
            race_sql,
            chain: 800_000,
            // HTLC still accepted, 10 blocks from expiry: inside the margin.
            expiry: Some(800_010),
            invoice_state: Some(InvoiceState::Accepted),
            cancel_error: None,
            cancel_calls: 0,
        };
        enforce_escrow_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();
        (
            status_of(ctx.pool(), order.id).await,
            escrow.cancel_calls,
            queued_actions_for(order.id).await,
        )
    }

    /// The buyer's `fiat-sent` (or a dispute) commits while the tick is
    /// running: the escrow must stay, it is what the dispute is about.
    #[tokio::test]
    async fn escrow_deadline_keeps_the_escrow_of_an_order_that_just_became_fiat_sent_or_dispute() {
        let (status, cancels, actions) =
            due_tick_race("UPDATE orders SET status = 'fiat-sent'").await;
        assert_eq!(status, Status::FiatSent.to_string());
        assert_eq!(cancels, 0, "the escrow must not be refunded");
        assert!(actions.is_empty(), "{actions:?}");

        let (status, cancels, actions) =
            due_tick_race("UPDATE orders SET status = 'dispute', buyer_dispute = 1").await;
        assert_eq!(status, Status::Dispute.to_string());
        assert_eq!(cancels, 0, "the escrow must not be refunded");
        assert!(actions.is_empty(), "{actions:?}");
    }

    /// Wait for the republish the guardian queues for `order_id` (the test
    /// client has no relays, so it lands in the reconciler's queue with the
    /// intent it was built for), then clear it.
    async fn queued_republish_intent(order_id: Uuid) -> Option<crate::nip33::OrderPublication> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while util::orderbook_publish_intent(order_id) != Some(crate::nip33::OrderPublication::Take)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let intent = util::orderbook_publish_intent(order_id);
        util::clear_orderbook_publish_failure_up_to(order_id, u64::MAX);
        intent
    }

    /// Escrow stub that records the order's stored status when the guardian
    /// cancels its hold invoice, optionally never answering.
    struct ObservingEscrow {
        pool: sqlx::SqlitePool,
        order_id: Uuid,
        hang: bool,
        status_at_cancel: Option<String>,
        /// A taker bond whose state is recorded at the cancel.
        bond_id: Option<Uuid>,
        bond_state_at_cancel: Option<String>,
    }

    #[async_trait::async_trait]
    impl EscrowBackend for ObservingEscrow {
        async fn create_hold_invoice(
            &mut self,
            _d: &str,
            _a: i64,
        ) -> Result<(String, Vec<u8>, Vec<u8>), MostroError> {
            unreachable!()
        }
        async fn settle_hold_invoice(&mut self, _p: &str) -> Result<(), MostroError> {
            unreachable!()
        }
        async fn cancel_hold_invoice(&mut self, _hash: &str) -> Result<(), MostroError> {
            if self.status_at_cancel.is_none() {
                self.status_at_cancel = Some(status_of(&self.pool, self.order_id).await);
                if let Some(bond_id) = self.bond_id {
                    self.bond_state_at_cancel = Some(bond_state(&self.pool, bond_id).await);
                }
            }
            if self.hang {
                std::future::pending::<()>().await;
            }
            Ok(())
        }
        async fn chain_height(&mut self) -> Result<u32, MostroError> {
            Ok(800_000)
        }
        async fn hold_invoice_expiry_height(
            &mut self,
            _hash: &str,
        ) -> Result<Option<u32>, MostroError> {
            Ok(Some(800_010))
        }
    }

    /// The refund is irreversible, so it comes last: by the time the
    /// guardian cancels the hold invoice, the order is already stored
    /// `canceled` and no handler can advance the trade, even if the daemon
    /// stops before the refund.
    #[tokio::test]
    async fn escrow_deadline_stores_the_cancel_before_the_refund() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::Active, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = ObservingEscrow {
            pool: ctx.pool().clone(),
            order_id: order.id,
            hang: false,
            status_at_cancel: None,
            bond_id: None,
            bond_state_at_cancel: None,
        };

        enforce_escrow_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        assert_eq!(
            escrow.status_at_cancel,
            Some(Status::Canceled.to_string()),
            "the order must be canceled before its escrow is refunded"
        );
    }

    /// The bond releases call LND without a bound of their own, so a stuck
    /// one must not keep the seller's refund from being attempted: the
    /// bounded refund goes first, right after the stored cancel, and the
    /// taker's bond is still locked when it is attempted.
    #[tokio::test]
    async fn escrow_deadline_refunds_the_seller_before_releasing_the_bonds() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::Active, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let taker_bond = locked_taker_bond(ctx.pool(), &order).await;
        let mut escrow = ObservingEscrow {
            pool: ctx.pool().clone(),
            order_id: order.id,
            hang: false,
            status_at_cancel: None,
            bond_id: Some(taker_bond.id),
            bond_state_at_cancel: None,
        };

        enforce_escrow_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        assert_eq!(
            escrow.bond_state_at_cancel,
            Some(bond::BondState::Locked.to_string()),
            "the refund must be attempted before the taker's bond is released"
        );
        assert_eq!(
            bond_state(ctx.pool(), taker_bond.id).await,
            bond::BondState::Released.to_string(),
            "the bond is still released afterwards"
        );
    }

    /// An LND that never answers the cancel must not stall the sweep: the
    /// order is already canceled, and LND's auto-cancel refunds the seller.
    #[tokio::test]
    async fn escrow_deadline_bounds_a_hung_cancel() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::Active, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = ObservingEscrow {
            pool: ctx.pool().clone(),
            order_id: order.id,
            hang: true,
            status_at_cancel: None,
            bond_id: None,
            bond_state_at_cancel: None,
        };

        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            enforce_escrow_deadline_pass(&ctx, &mut escrow),
        )
        .await
        .expect("a hung cancel RPC must not stall the pass")
        .unwrap();

        assert!(
            escrow.status_at_cancel.is_some(),
            "the refund was attempted"
        );
        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::Canceled.to_string()
        );
    }

    /// A writer outside the order lock moves the order to `fiat-sent` right
    /// as the guardian stores its cancel. The guardian's write must lose
    /// cleanly: the escrow stays (it now backs a fiat claim), nobody is told
    /// `canceled`, the bond stays, and relays get the live trade back.
    #[tokio::test]
    async fn escrow_deadline_leaves_the_escrow_when_its_cancel_loses_the_cas() {
        let _queue = util::ORDERBOOK_QUEUE_TEST_LOCK.lock().await;
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::Active, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let taker_bond = locked_taker_bond(ctx.pool(), &order).await;
        // The concurrent writer: when the guardian's `canceled` lands, the
        // row turns `fiat-sent` instead and the guardian's update matches
        // nothing.
        sqlx::query(
            "CREATE TRIGGER fiat_sent_wins BEFORE UPDATE OF status ON orders \
             WHEN NEW.status = 'canceled' BEGIN \
               UPDATE orders SET status = 'fiat-sent' WHERE id = OLD.id; \
               SELECT RAISE(IGNORE); \
             END",
        )
        .execute(ctx.pool())
        .await
        .unwrap();
        let mut escrow = StubEscrow::ok().with_heights(800_000, Some(800_010));

        enforce_escrow_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::FiatSent.to_string()
        );
        assert!(
            escrow.canceled().is_empty(),
            "the escrow must not be refunded"
        );
        assert!(queued_actions_for(order.id).await.is_empty());
        assert_eq!(
            bond_state(ctx.pool(), taker_bond.id).await,
            bond::BondState::Locked.to_string()
        );
        assert_eq!(
            queued_republish_intent(order.id).await,
            Some(crate::nip33::OrderPublication::Take),
            "the live trade must be republished as in-progress"
        );
    }

    /// A handler holds the order while it commits `fiat-sent`. The guardian
    /// must wait for it, then leave the now-claimed trade alone: no escrow
    /// cancel at LND, no overwrite of `fiat-sent`.
    #[tokio::test]
    async fn escrow_deadline_waits_for_a_handler_holding_the_order() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::Active, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();

        // The handler holds the order.
        let handler_lock = ctx.order_locks().lock(order.id).await;

        let job = {
            let ctx = ctx.clone();
            tokio::spawn(async move {
                // Due: the accepted HTLC is inside the margin.
                let mut escrow = StubEscrow::ok().with_heights(900_000, Some(900_010));
                enforce_escrow_deadline_pass(&ctx, &mut escrow)
                    .await
                    .unwrap();
                escrow
            })
        };
        let queued = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while ctx.order_locks().contenders(order.id) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(
            queued.is_ok() && !job.is_finished(),
            "the guardian must wait for the order lock the handler holds"
        );

        // The handler stores `fiat-sent`, then releases the order.
        sqlx::query("UPDATE orders SET status = 'fiat-sent' WHERE id = ?")
            .bind(order.id)
            .execute(ctx.pool())
            .await
            .unwrap();
        drop(handler_lock);

        let escrow = job.await.unwrap();
        assert!(
            escrow.canceled().is_empty(),
            "the escrow of a fiat-sent trade must not be refunded"
        );
        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::FiatSent.to_string()
        );
        assert!(queued_actions_for(order.id).await.is_empty());
    }

    /// The guardian's `canceled` cannot be stored. Nothing irreversible may
    /// have happened yet: the escrow stays, the order stays `active` for the
    /// next tick, nobody is told anything, and relays get the stored state
    /// back over the `canceled` event that already went out.
    #[tokio::test]
    async fn escrow_deadline_leaves_the_escrow_when_its_cancel_cannot_be_stored() {
        let _queue = util::ORDERBOOK_QUEUE_TEST_LOCK.lock().await;
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::Active, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER refuse_cancel BEFORE UPDATE OF status ON orders \
             WHEN NEW.status = 'canceled' BEGIN SELECT RAISE(ABORT, 'busy'); END",
        )
        .execute(ctx.pool())
        .await
        .unwrap();
        let mut escrow = StubEscrow::ok().with_heights(800_000, Some(800_010));

        enforce_escrow_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::Active.to_string()
        );
        assert!(
            escrow.canceled().is_empty(),
            "the escrow must not be refunded"
        );
        assert!(queued_actions_for(order.id).await.is_empty());
        assert_eq!(
            queued_republish_intent(order.id).await,
            Some(crate::nip33::OrderPublication::Take)
        );
    }

    /// After a lost CAS the guardian republishes the stored state over its
    /// own `canceled` event. That republish stamps a revision, so it must
    /// happen before the order lock is released: a transition that commits
    /// after the lock (a cooperative cancel) has to stamp after it, or the
    /// stale snapshot replaces the newer status on relays.
    ///
    /// A contender queues for the lock while the guardian holds it. By the
    /// time it gets the lock, the repair must already be queued.
    #[tokio::test(flavor = "current_thread")]
    async fn escrow_deadline_repairs_a_lost_cas_before_releasing_the_lock() {
        let _queue = util::ORDERBOOK_QUEUE_TEST_LOCK.lock().await;
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        let order = escrow_backed_order(Status::Active, now - 80_000)
            .create(ctx.pool())
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER refuse_cancel BEFORE UPDATE OF status ON orders \
             WHEN NEW.status = 'canceled' BEGIN SELECT RAISE(ABORT, 'busy'); END",
        )
        .execute(ctx.pool())
        .await
        .unwrap();

        let contender = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                while ctx.order_locks().contenders(order.id) == 0 {
                    tokio::task::yield_now().await;
                }
                let _next = ctx.order_locks().lock(order.id).await;
                util::orderbook_publish_intent(order.id)
            }
        });
        let mut escrow = StubEscrow::ok().with_heights(800_000, Some(800_010));
        enforce_escrow_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        assert_eq!(
            contender.await.unwrap(),
            Some(crate::nip33::OrderPublication::Take),
            "the repair must be stamped before the next holder gets the lock"
        );
        util::clear_orderbook_publish_failure_up_to(order.id, u64::MAX);
    }

    #[tokio::test]
    async fn escrow_deadline_ignores_orders_inside_the_window() {
        let ctx = escrow_guardian_ctx(144, 24).await;
        let now = Utc::now().timestamp();
        // Only 1_000s into the 72_000s guard window: not due.
        let order = escrow_backed_order(Status::Active, now - 1_000)
            .create(ctx.pool())
            .await
            .unwrap();
        let mut escrow = StubEscrow::ok();

        enforce_escrow_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        let updated = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(updated.status, Status::Active.to_string());
        assert!(escrow.canceled().is_empty());
    }

    // ── enforce_maker_bond_deadline_pass ─────────────────────────────────

    /// Chain tip the maker-bond guardian tests run at.
    const TIP: u32 = 900_000;

    /// Bonds on for the maker with the shipped CLTVs: hold 144, bond 432,
    /// so 144 blocks (86 400 s) of book time. The horizon is due once the
    /// bond HTLC is 288 blocks or less from expiry.
    async fn maker_bond_guardian_ctx() -> AppContext {
        init_test_settings();
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        let mut settings = test_settings();
        settings.lightning.hold_invoice_cltv_delta = 144;
        settings.anti_abuse_bond = Some(AntiAbuseBondSettings {
            enabled: true,
            apply_to: BondApplyTo::Both,
            bond_cltv_delta: Some(432),
            ..Default::default()
        });
        TestContextBuilder::new()
            .with_pool(Arc::new(pool))
            .with_settings(settings)
            .build()
    }

    /// A sell order of a bonded maker, persisted with `status`. `parent`
    /// makes it a range remainder of that order.
    async fn maker_order(pool: &sqlx::SqlitePool, status: Status, parent: Option<Uuid>) -> Order {
        let maker = hex_key();
        Order {
            id: Uuid::new_v4(),
            kind: Kind::Sell.to_string(),
            status: status.to_string(),
            seller_pubkey: Some(maker.clone()),
            master_seller_pubkey: Some(maker.clone()),
            creator_pubkey: maker,
            fiat_code: "USD".to_string(),
            fiat_amount: 10,
            payment_method: "bank".to_string(),
            range_parent_id: parent,
            expires_at: Utc::now().timestamp() + 86_400,
            ..Default::default()
        }
        .create(pool)
        .await
        .unwrap()
    }

    /// The `Locked` maker bond of `order_id`, created and locked
    /// `locked_secs_ago` seconds ago.
    async fn locked_maker_bond(pool: &sqlx::SqlitePool, order_id: Uuid, locked_secs_ago: i64) {
        maker_bond_locked_after(pool, order_id, locked_secs_ago, locked_secs_ago).await;
    }

    /// The `Locked` maker bond of `order_id`, created `created_secs_ago`
    /// and locked `locked_secs_ago` seconds ago.
    async fn maker_bond_locked_after(
        pool: &sqlx::SqlitePool,
        order_id: Uuid,
        created_secs_ago: i64,
        locked_secs_ago: i64,
    ) {
        let now = Utc::now().timestamp();
        let mut maker_bond =
            bond::Bond::new_requested(order_id, hex_key(), bond::BondRole::Maker, 1_000);
        maker_bond.state = bond::BondState::Locked.to_string();
        maker_bond.hash = Some(hex_key());
        maker_bond.preimage = Some(hex_key());
        maker_bond.created_at = now - created_secs_ago;
        maker_bond.locked_at = Some(now - locked_secs_ago);
        bond::db::create_bond(pool, maker_bond).await.unwrap();
    }

    async fn status_of(pool: &sqlx::SqlitePool, order_id: Uuid) -> String {
        Order::by_id(pool, order_id).await.unwrap().unwrap().status
    }

    /// Whether takes now refuse `order_id`: the guardian closed its take
    /// window, and the regular expiry job ends it on its next tick.
    async fn take_window_closed(pool: &sqlx::SqlitePool, order_id: Uuid) -> bool {
        let order = Order::by_id(pool, order_id).await.unwrap().unwrap();
        crate::util::is_order_take_window_closed(&order, Utc::now().timestamp())
    }

    #[tokio::test]
    async fn maker_bond_deadline_closes_the_take_window_once_the_bond_cannot_cover_a_trade() {
        let ctx = maker_bond_guardian_ctx().await;
        let order = maker_order(ctx.pool(), Status::Pending, None).await;
        locked_maker_bond(ctx.pool(), order.id, 50_000).await;
        // 288 blocks left: exactly a trade plus the margin, no book time.
        let mut escrow = StubEscrow::ok().with_heights(TIP, Some(TIP + 288));

        enforce_maker_bond_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        assert!(take_window_closed(ctx.pool(), order.id).await);
        // Still in the book: the regular expiry job ends it and releases
        // the bonds, as at the order's own expiration.
        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::Pending.to_string()
        );
    }

    #[tokio::test]
    async fn maker_bond_deadline_leaves_an_order_whose_bond_still_covers_a_trade() {
        let ctx = maker_bond_guardian_ctx().await;
        let order = maker_order(ctx.pool(), Status::Pending, None).await;
        locked_maker_bond(ctx.pool(), order.id, 50_000).await;
        let mut escrow = StubEscrow::ok().with_heights(TIP, Some(TIP + 289));

        enforce_maker_bond_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::Pending.to_string()
        );
        assert!(!take_window_closed(ctx.pool(), order.id).await);
    }

    #[tokio::test]
    async fn maker_bond_deadline_closes_the_take_window_when_no_accepted_htlc_backs_the_bond() {
        // LND already canceled (or settled) the bond: the order must not
        // keep advertising a bonded maker.
        let ctx = maker_bond_guardian_ctx().await;
        let order = maker_order(ctx.pool(), Status::Pending, None).await;
        locked_maker_bond(ctx.pool(), order.id, 50_000).await;
        let mut escrow = StubEscrow::ok().with_heights(TIP, None);

        enforce_maker_bond_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        assert!(take_window_closed(ctx.pool(), order.id).await);
        // Still in the book: the regular expiry job ends it and releases
        // the bonds, as at the order's own expiration.
        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::Pending.to_string()
        );
    }

    #[tokio::test]
    async fn maker_bond_deadline_without_a_chain_view_leaves_the_book_alone() {
        // No chain tip: the clamped `expires_at` and the regular expiry job
        // are the fallback, so the guardian does nothing.
        let ctx = maker_bond_guardian_ctx().await;
        let order = maker_order(ctx.pool(), Status::Pending, None).await;
        locked_maker_bond(ctx.pool(), order.id, 200_000).await;
        let mut escrow = StubEscrow::ok();

        enforce_maker_bond_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::Pending.to_string()
        );
        assert!(!take_window_closed(ctx.pool(), order.id).await);
    }

    #[tokio::test]
    async fn maker_bond_deadline_leaves_a_recent_bond_that_still_covers_a_trade() {
        // Created 1 000 s ago and still 289 blocks from expiry: LND is
        // asked (tip and HTLC expiry), and the order stays in the book.
        let ctx = maker_bond_guardian_ctx().await;
        let order = maker_order(ctx.pool(), Status::Pending, None).await;
        locked_maker_bond(ctx.pool(), order.id, 1_000).await;
        let mut escrow = StubEscrow::ok().with_heights(TIP, Some(TIP + 289));

        enforce_maker_bond_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::Pending.to_string()
        );
        assert!(!take_window_closed(ctx.pool(), order.id).await);
        assert_eq!(escrow.probes, 2);
    }

    #[tokio::test]
    async fn maker_bond_deadline_ignores_the_age_of_a_bond_that_cannot_cover_a_trade() {
        // An HTLC 100 blocks from expiry, as a bond locked with the
        // pre-upgrade 144-block CLTV has, cannot cover a trade at any age
        // (43 200 s is half the 86 400 s book window): its order leaves
        // the book on the first pass.
        for locked_secs_ago in [1, 1_000, 43_199, 50_000] {
            let ctx = maker_bond_guardian_ctx().await;
            let order = maker_order(ctx.pool(), Status::Pending, None).await;
            locked_maker_bond(ctx.pool(), order.id, locked_secs_ago).await;
            let mut escrow = StubEscrow::ok().with_heights(TIP, Some(TIP + 100));

            enforce_maker_bond_deadline_pass(&ctx, &mut escrow)
                .await
                .unwrap();

            assert!(
                take_window_closed(ctx.pool(), order.id).await,
                "a bond locked {locked_secs_ago} s ago must be checked"
            );
        }
    }

    #[tokio::test]
    async fn maker_bond_deadline_checks_a_bond_whose_lock_was_processed_late() {
        // Arrange: the maker paid 50 000 s ago while the daemon was down;
        // the restart resubscriber locked the bond just now (#1084). Its
        // HTLC is as old as the payment, so the guardian must look at it.
        let ctx = maker_bond_guardian_ctx().await;
        let order = maker_order(ctx.pool(), Status::Pending, None).await;
        maker_bond_locked_after(ctx.pool(), order.id, 50_000, 0).await;
        let mut escrow = StubEscrow::ok().with_heights(TIP, Some(TIP + 288));

        // Act
        enforce_maker_bond_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        // Assert
        assert!(take_window_closed(ctx.pool(), order.id).await);
        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::Pending.to_string()
        );
    }

    #[tokio::test]
    async fn maker_bond_deadline_closes_the_take_window_of_an_order_waiting_for_a_taker_bond() {
        // `waiting-taker-bond` publishes as `pending`: still in the book.
        let ctx = maker_bond_guardian_ctx().await;
        let order = maker_order(ctx.pool(), Status::WaitingTakerBond, None).await;
        locked_maker_bond(ctx.pool(), order.id, 50_000).await;
        let mut escrow = StubEscrow::ok().with_heights(TIP, Some(TIP + 100));

        enforce_maker_bond_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        assert!(take_window_closed(ctx.pool(), order.id).await);
        // Still in the book: the regular expiry job ends it and releases
        // the bonds, as at the order's own expiration.
        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::WaitingTakerBond.to_string()
        );
    }

    #[tokio::test]
    async fn maker_bond_deadline_closes_only_the_book_remainder_of_a_range() {
        // The bond lives on the range root, which is in a trade; its
        // remainder rests in the book. Only the remainder leaves.
        let ctx = maker_bond_guardian_ctx().await;
        let root = maker_order(ctx.pool(), Status::Active, None).await;
        let remainder = maker_order(ctx.pool(), Status::Pending, Some(root.id)).await;
        locked_maker_bond(ctx.pool(), root.id, 50_000).await;
        let mut escrow = StubEscrow::ok().with_heights(TIP, Some(TIP + 100));

        enforce_maker_bond_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        assert_eq!(
            status_of(ctx.pool(), root.id).await,
            Status::Active.to_string()
        );
        assert!(!take_window_closed(ctx.pool(), root.id).await);
        assert!(take_window_closed(ctx.pool(), remainder.id).await);
        // Still in the book: the regular expiry job ends it and releases
        // the bonds, as at the order's own expiration.
        assert_eq!(
            status_of(ctx.pool(), remainder.id).await,
            Status::Pending.to_string()
        );
    }

    #[tokio::test]
    async fn maker_bond_deadline_never_touches_an_order_in_a_trade() {
        // A due bond whose only order is in a trade: nothing in the book,
        // so LND is not asked and the trade is left to the escrow guardian.
        let ctx = maker_bond_guardian_ctx().await;
        let order = maker_order(ctx.pool(), Status::Active, None).await;
        locked_maker_bond(ctx.pool(), order.id, 50_000).await;
        let mut escrow = StubEscrow::ok().with_heights(TIP, None);

        enforce_maker_bond_deadline_pass(&ctx, &mut escrow)
            .await
            .unwrap();

        assert_eq!(
            status_of(ctx.pool(), order.id).await,
            Status::Active.to_string()
        );
        assert_eq!(escrow.probes, 0);
    }

    // ── job smoke tests ──────────────────────────────────────────────────
    //
    // The jobs are infinite `tokio::spawn` loops; under a paused clock
    // their sleeps auto-advance, so a short virtual wait drives several
    // iterations against the (empty) migrated database. Tasks die with the
    // test runtime. LND-backed jobs exercise their startup-failure paths:
    // the default lightning settings point at unreadable cert/macaroon
    // paths, so `LndConnector::new()` fails fast without any network.

    #[tokio::test]
    async fn start_scheduler_spawns_all_jobs_without_panicking() {
        // The orderbook reconciler runs here and drains the process-global
        // republish queue. Without this lock it could discard an entry that
        // a concurrent test (the guardian's CAS repairs) is waiting to read.
        let _queue = util::ORDERBOOK_QUEUE_TEST_LOCK.lock().await;
        let ctx = migrated_ctx().await;

        // job_info_event_send unwraps the LN status global.
        let _ = LN_STATUS.set(crate::lightning::LnStatus {
            version: "test".to_string(),
            node_pubkey: "00".repeat(32),
            commit_hash: "test".to_string(),
            node_alias: "test-node".to_string(),
            chains: vec!["bitcoin".to_string()],
            networks: vec!["regtest".to_string()],
            uris: vec![],
        });
        // job_update_bitcoin_prices consults the global price manager; the
        // canonical test install (empty providers, 30s interval — below the
        // 60s floor) also exercises the interval clamp.
        let _ = PriceManager::from_settings(crate::price::PriceSettings {
            update_interval_seconds: 30,
            providers: std::collections::HashMap::new(),
            ..Default::default()
        })
        .expect("empty provider set builds")
        .install_global();

        // Push one message into the restore-session queue so the flush
        // job's send-failure/retry path runs (no Nostr relays reachable).
        MESSAGE_QUEUES
            .queue_restore_session_msg
            .write()
            .await
            .push((
                Message::new_order(Some(Uuid::new_v4()), None, None, Action::Canceled, None),
                ctx.keys().public_key(),
            ));

        // Pause only after the pool and globals exist: pool setup under a
        // paused clock trips sqlx's acquire timeout via auto-advance.
        tokio::time::pause();
        start_scheduler(ctx).await;

        // Let every loop take a few virtual-time laps (60s cadence jobs run
        // ~6 times; the 250ms flush loop drains its retry budget).
        tokio::time::sleep(tokio::time::Duration::from_secs(400)).await;

        // The flush job must have dropped the undeliverable message after
        // exhausting its retries.
        assert!(
            MESSAGE_QUEUES
                .queue_restore_session_msg
                .read()
                .await
                .is_empty(),
            "undeliverable restore-session message must be dropped after retries"
        );
    }

    /// The info job must republish as soon as the maintenance flag flips,
    /// not at the next interval tick.
    #[tokio::test]
    async fn info_wake_fires_on_maintenance_change_before_the_interval() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let state = crate::app::maintenance::MaintenanceState::load(&pool)
            .await
            .unwrap();
        let interval = tokio::time::Duration::from_secs(3600);

        let waiter = state.clone();
        let wake = tokio::spawn(async move { wait_for_info_wake(interval, &waiter).await });
        tokio::task::yield_now().await;
        state.set(&pool, true, None).await.unwrap();
        let reason = tokio::time::timeout(tokio::time::Duration::from_secs(1), wake)
            .await
            .expect("must not wait for the interval")
            .unwrap();
        assert_eq!(reason, InfoWake::MaintenanceChanged);
    }

    /// A context whose `[cashu]` block is exactly `cashu`.
    async fn info_ctx(cashu: Option<crate::config::types::CashuSettings>) -> AppContext {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let mut settings = test_settings();
        settings.cashu = cashu;
        TestContextBuilder::new()
            .with_pool(Arc::new(pool))
            .with_settings(settings)
            .build()
    }

    /// A Cashu node with the entry gate closed refuses `NewOrder`, `TakeBuy`
    /// and `TakeSell`, the same three actions maintenance mode refuses, so
    /// its info event must say so: clients read `maintenance_mode` to warn
    /// users before they try to post or take an order.
    #[tokio::test]
    async fn info_advertises_maintenance_while_the_cashu_entry_gate_is_closed() {
        let closed = info_ctx(Some(crate::config::types::CashuSettings {
            enabled: true,
            ..Default::default()
        }))
        .await;
        assert!(
            !closed.maintenance().is_enabled(),
            "the operator's maintenance flag is off in this test"
        );
        assert!(
            info_maintenance_tag(&closed),
            "a Cashu node that refuses order entry must advertise maintenance_mode = true"
        );
    }

    /// The event the job publishes, not only the predicate: with the gate
    /// closed the kind-38385 event itself carries `maintenance_mode = true`,
    /// and with the development override it carries `false`.
    #[tokio::test]
    async fn published_info_event_carries_the_cashu_gate_in_maintenance_mode() {
        use crate::config::types::CashuSettings;
        init_test_settings();
        let published_tag = |ctx: &AppContext| {
            let cashu = ctx.settings().cashu.clone().expect("cashu block");
            let event =
                build_info_event(ctx, crate::nip33::InfoEscrow::Cashu(&cashu)).expect("info event");
            event
                .tags
                .iter()
                .find(|t| t.kind() == "maintenance_mode")
                .and_then(|t| t.content().map(str::to_string))
        };

        let closed = info_ctx(Some(CashuSettings {
            enabled: true,
            ..Default::default()
        }))
        .await;
        assert_eq!(published_tag(&closed).as_deref(), Some("true"));

        let open = info_ctx(Some(CashuSettings {
            enabled: true,
            unsafe_allow_incomplete_trades: true,
            ..Default::default()
        }))
        .await;
        assert_eq!(published_tag(&open).as_deref(), Some("false"));
    }

    /// The tag follows the entry gate, not Cashu mode: with the development
    /// override the node accepts orders, and a Lightning node (no `[cashu]`
    /// block, or `enabled = false` whatever the override says) is never
    /// gated. Neither advertises maintenance on that account.
    #[tokio::test]
    async fn info_does_not_advertise_maintenance_for_an_open_or_absent_cashu_gate() {
        use crate::config::types::CashuSettings;
        let open = info_ctx(Some(CashuSettings {
            enabled: true,
            unsafe_allow_incomplete_trades: true,
            ..Default::default()
        }))
        .await;
        assert!(!info_maintenance_tag(&open));

        let lightning = info_ctx(None).await;
        assert!(!info_maintenance_tag(&lightning));

        let disabled = info_ctx(Some(CashuSettings {
            enabled: false,
            ..Default::default()
        }))
        .await;
        assert!(!info_maintenance_tag(&disabled));
    }

    /// The operator's maintenance flag still drives the tag on its own.
    #[tokio::test]
    async fn info_advertises_the_operator_maintenance_flag() {
        let ctx = info_ctx(None).await;
        ctx.maintenance().set(ctx.pool(), true, None).await.unwrap();
        assert!(info_maintenance_tag(&ctx));
    }

    #[tokio::test]
    async fn info_wake_falls_back_to_the_interval() {
        tokio::time::pause();
        let state = crate::app::maintenance::MaintenanceState::new();
        let reason = wait_for_info_wake(tokio::time::Duration::from_secs(10), &state).await;
        assert_eq!(reason, InfoWake::Interval);
    }

    #[tokio::test]
    async fn rate_events_job_drains_the_rate_queue() {
        let keys = nostr_sdk::prelude::Keys::generate();
        let event = nostr_sdk::prelude::EventBuilder::new(nostr::event::Kind::TextNote, "rate")
            .finalize(&keys)
            .unwrap();
        let queue = RwLock::new(vec![event.clone()]);
        let mut sent = Vec::new();
        flush_rating_events(&queue, |ev| {
            sent.push(ev.id);
            std::future::ready(())
        })
        .await;
        assert_eq!(sent, vec![event.id]);
        assert!(queue.read().await.is_empty());
    }

    #[tokio::test]
    async fn rate_events_enqueued_during_a_flush_survive_for_the_next_batch() {
        let event = |content| {
            EventBuilder::new(NostrKind::TextNote, content)
                .finalize(&Keys::generate())
                .unwrap()
        };
        let first = event("first batch");
        let second = event("next batch");
        let queue = Arc::new(RwLock::new(vec![first.clone()]));
        let sent = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let flush = {
            let queue = queue.clone();
            let sent = sent.clone();
            let started = started.clone();
            let release = release.clone();
            tokio::spawn(async move {
                flush_rating_events(&queue, |ev| {
                    let sent = sent.clone();
                    let started = started.clone();
                    let release = release.clone();
                    async move {
                        started.notify_one();
                        release.notified().await;
                        sent.lock().await.push(ev.id);
                    }
                })
                .await;
            })
        };
        started.notified().await;

        // Poll once while the first event is being sent. With the old read
        // lock this writer queues ahead of the scheduler's final clear().
        let mut enqueue = Box::pin(async { queue.write().await.push(second.clone()) });
        let waiting = futures::poll!(enqueue.as_mut()).is_pending();
        release.notify_one();
        if waiting {
            enqueue.await;
        }
        flush.await.unwrap();

        assert_eq!(*sent.lock().await, vec![first.id]);
        assert_eq!(queue.read().await.as_slice(), std::slice::from_ref(&second));
        flush_rating_events(&queue, |ev| {
            let sent = sent.clone();
            async move { sent.lock().await.push(ev.id) }
        })
        .await;
        assert_eq!(*sent.lock().await, vec![first.id, second.id]);
        assert!(queue.read().await.is_empty());
    }

    #[tokio::test]
    async fn expiry_and_retry_jobs_iterate_on_empty_database() {
        let ctx = migrated_ctx().await;
        tokio::time::pause();
        job_expire_pending_older_orders(ctx.clone()).await;
        job_retry_failed_payments(ctx.clone()).await;
        job_refresh_active_pubkeys(ctx.clone()).await;
        job_reconcile_stranded_maker_bonds(ctx.clone()).await;
        job_relay_list(ctx).await;
        // Several virtual minutes: every loop body runs repeatedly.
        tokio::time::sleep(tokio::time::Duration::from_secs(200)).await;
    }

    #[tokio::test]
    async fn ln_backed_jobs_fail_fast_without_lnd() {
        let ctx = migrated_ctx().await;
        // All return early (error log) because LndConnector::new() cannot
        // read the default cert/macaroon paths.
        job_cancel_orders(ctx.clone()).await;
        job_enforce_maker_bond_deadline(ctx.clone()).await;
        job_process_dev_fee_payment(ctx).await;
    }

    // ── timeout_waiting_order ─────────────────────────────────────────────

    /// LND stand-in for the timeout path: reports the escrow as unpaid
    /// (`waiting-buyer-invoice` cancels regardless) and records cancels.
    #[derive(Default)]
    struct TimeoutLn {
        canceled: Vec<String>,
    }

    impl CancelLightning for TimeoutLn {
        fn cancel_hold_invoice<'a>(
            &'a mut self,
            hash: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), MostroError>> + Send + 'a>>
        {
            self.canceled.push(hash.to_string());
            Box::pin(async { Ok(()) })
        }

        fn lookup_invoice_state<'a>(
            &'a mut self,
            _hash: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Option<fedimint_tonic_lnd::lnrpc::invoice::InvoiceState>,
                            MostroError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Ok(None) })
        }
    }

    impl bond::slash::SettleLightning for TimeoutLn {
        fn settle_hold_invoice<'a>(
            &'a mut self,
            _preimage: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), MostroError>> + Send + 'a>>
        {
            Box::pin(async { panic!("no bond to settle in these tests") })
        }
    }

    /// A funded buy order whose buyer let `waiting-buyer-invoice` expire.
    async fn expired_funded_wbi_buy_order(ctx: &AppContext) -> Order {
        let mut order = order_for_cancel(Kind::Buy, true);
        order.creator_pubkey = order.buyer_pubkey.clone().unwrap();
        order.master_buyer_pubkey = order.buyer_pubkey.clone();
        order.master_seller_pubkey = order.seller_pubkey.clone();
        order.hash = Some("aa".repeat(32));
        order.preimage = Some("bb".repeat(32));
        order.amount = 21_000;
        order.taken_at = 1;
        order.create(ctx.pool()).await.unwrap()
    }

    /// Sanity for the extracted iteration: an expired funded order nobody
    /// holds is refunded and canceled.
    #[tokio::test]
    async fn timeout_waiting_order_cancels_an_expired_funded_order() {
        let ctx = migrated_ctx().await;
        let order = expired_funded_wbi_buy_order(&ctx).await;
        let mut ln = TimeoutLn::default();

        timeout_waiting_order(&ctx, &mut ln, ctx.keys(), order.id, 60).await;

        assert_eq!(ln.canceled, vec![order.hash.clone().unwrap()]);
        let stored = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(stored.status, Status::Canceled.to_string());
    }

    /// `add_invoice` holds the order while it activates the trade. The job
    /// must wait for it, then leave the now-active trade alone: no escrow
    /// cancel at LND, no overwrite of `active`.
    #[tokio::test]
    async fn timeout_waiting_order_waits_for_add_invoice_and_spares_its_trade() {
        let ctx = migrated_ctx().await;
        let order = expired_funded_wbi_buy_order(&ctx).await;

        // The handler holds the order.
        let handler_lock = ctx.order_locks().lock(order.id).await;

        let job = {
            let ctx = ctx.clone();
            tokio::spawn(async move {
                let mut ln = TimeoutLn::default();
                let keys = ctx.keys().clone();
                timeout_waiting_order(&ctx, &mut ln, &keys, order.id, 60).await;
                ln
            })
        };
        // The job must queue behind the handler, not act on its own.
        let queued = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while ctx.order_locks().contenders(order.id) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(
            queued.is_ok() && !job.is_finished(),
            "the job must wait for the order lock the handler holds"
        );

        // The handler activates the trade, then releases the order.
        let mut active = order.clone();
        active.event_id = "ev-active".to_string();
        assert!(
            crate::db::cas_activate_after_buyer_invoice(ctx.pool(), &active)
                .await
                .unwrap()
        );
        drop(handler_lock);

        let ln = job.await.unwrap();
        assert!(
            ln.canceled.is_empty(),
            "the live escrow must not be canceled"
        );
        let stored = Order::by_id(ctx.pool(), order.id).await.unwrap().unwrap();
        assert_eq!(stored.status, Status::Active.to_string());
        assert_eq!(stored.seller_pubkey, order.seller_pubkey);
    }
}
