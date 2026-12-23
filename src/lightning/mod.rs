pub mod ceiling;
pub mod failure;
pub mod invoice;
pub mod paid;
pub mod reachability;
#[cfg(test)]
mod watch;

use crate::config::settings::Settings;
use crate::lightning::invoice::decode_invoice;
use crate::util::bytes_to_string;
use bitcoin::hashes::hex::FromHex;
use easy_hasher::easy_hasher::*;
use fedimint_tonic_lnd::invoicesrpc::{
    AddHoldInvoiceRequest, AddHoldInvoiceResp, CancelInvoiceMsg, CancelInvoiceResp,
    SettleInvoiceMsg, SettleInvoiceResp,
};
use fedimint_tonic_lnd::lnrpc::{
    invoice::InvoiceState, payment, Channel, GetInfoRequest, GetInfoResponse, InvoiceHtlcState,
    ListChannelsRequest, Payment, PaymentHash,
};
use fedimint_tonic_lnd::routerrpc::{SendPaymentRequest, TrackPaymentRequest};
use fedimint_tonic_lnd::Client;
use mostro_core::prelude::*;
use rand::{self, RngCore};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::mpsc::Sender;
use tokio::time::timeout;
use tracing::info;

/// Seconds LND keeps launching route attempts for a payment
/// (`SendPaymentRequest.timeout_seconds`). Past this window an open payment
/// stream is only kept alive by an HTLC that is locked-in but unresolved,
/// which the sender cannot cancel.
pub(crate) const LND_PAYMENT_ROUTE_TIMEOUT_SECS: i32 = 60;

/// Upper bound on how long a payout waits for `send_payment` to reach a
/// terminal state: LND's own route-attempt window plus margin, DERIVED so
/// that raising [`LND_PAYMENT_ROUTE_TIMEOUT_SECS`] can never silently
/// undercut LND's retries. Hitting this bound does NOT fail the payout —
/// the payment may still settle, so callers keep their claim/hash and let
/// reconciliation resolve the real outcome. Fixed for now; could become a
/// settings knob later.
pub(crate) const PAYOUT_SEND_PAYMENT_TIMEOUT: Duration =
    Duration::from_secs(LND_PAYMENT_ROUTE_TIMEOUT_SECS as u64 + 15);

/// Bound on the duplicate-guard lookup inside `send_payment`. The guard is
/// advisory — on timeout or transport error the send proceeds, because LND
/// itself rejects a genuine duplicate for an in-flight/settled hash — so it
/// must never eat a caller's whole budget: `dev_fee::send_dev_fee_payment`
/// wraps `send_payment` in a 5s total timeout, and 2s leaves the majority of
/// that for the send itself.
const DUPLICATE_GUARD_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct LndConnector {
    pub client: Client,
}

#[derive(Debug, Clone)]
pub struct InvoiceMessage {
    pub hash: Vec<u8>,
    pub state: InvoiceState,
}

#[derive(Debug, Clone)]
pub struct PaymentMessage {
    pub payment: Payment,
}

/// How many of the most recent payments [`LndConnector::count_inflight_payments`]
/// scans. `ListPayments` has no server-side status filter, so the count is
/// taken over a bounded, newest-first window instead of the node's whole
/// payment history — which on a busy node is expensive to walk on every
/// dispatch. An in-flight payment is always recent (an HTLC cannot outlive
/// its CLTV expiry), so the window only undercounts on a node that completed
/// this many payments *since* the oldest still-stuck one.
pub(crate) const PAYOUT_INFLIGHT_SCAN_LIMIT: u64 = 2_000;

/// Bound on the `ListPayments` call behind
/// [`LndConnector::count_inflight_payments`]. The gate fails open on an
/// error, so a node that accepts the connection and then never answers must
/// surface as one within the caller's heartbeat cadence — otherwise the
/// dispatch task neither heartbeats its claim nor reaches the fail-open
/// branch, and sits there forever. `fedimint-tonic-lnd` sets no per-RPC
/// deadline of its own.
pub(crate) const PAYOUT_INFLIGHT_COUNT_TIMEOUT: Duration = Duration::from_secs(10);

/// In-flight payments at LND, split into the two quantities the payout gate
/// cares about: how many there are overall, and how many are headed for the
/// same destination as the payout about to be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InflightPayments {
    /// Every payment LND currently reports as in flight, whatever its
    /// destination — including any this daemon did not send.
    pub total: u32,
    /// Those whose route ends at the destination being gated.
    pub to_destination: u32,
    /// Among `to_destination`, those LND reports with an HTLC in flight past
    /// our node ([`failure::htlc_in_flight`]): held by the destination or
    /// its LSP, not by us (#1168). Reservations booked in this process are
    /// never counted here.
    pub held_to_destination: u32,
}

impl InflightPayments {
    /// Whether a payout the per-destination cap holds back is waiting on
    /// the payee (#1168, protocol condition 4): the payouts already in
    /// flight to that destination reach the cap by themselves, every one of
    /// them past our node. Payments LND has not sent an HTLC for yet, and
    /// slots booked in this process, are still in our hands, so they do not
    /// count here.
    pub fn held_by_payee(&self, caps: PayoutCaps) -> bool {
        caps.per_destination != 0 && self.held_to_destination >= caps.per_destination
    }
}

/// [`InflightPayments`] toward `destination` among `payments`, as
/// `ListPayments` returned them.
pub fn tally_inflight(
    payments: &[fedimint_tonic_lnd::lnrpc::Payment],
    destination: &str,
) -> InflightPayments {
    let mut tally = InflightPayments::default();
    for payment in payments {
        // `Initiated` payments are about to dispatch HTLCs; count them
        // toward the slot ceiling so the gate cannot be raced.
        let in_flight = matches!(
            fedimint_tonic_lnd::lnrpc::payment::PaymentStatus::try_from(payment.status),
            Ok(fedimint_tonic_lnd::lnrpc::payment::PaymentStatus::InFlight)
                | Ok(fedimint_tonic_lnd::lnrpc::payment::PaymentStatus::Initiated)
        );
        if !in_flight {
            continue;
        }
        tally.total = tally.total.saturating_add(1);
        // An unattributable payment still counts toward the total. Only
        // the per-destination tally needs to know where it is going, and
        // guessing would be worse than leaving it out.
        if LndConnector::payment_destination(payment) == Some(destination) {
            tally.to_destination = tally.to_destination.saturating_add(1);
            if failure::htlc_in_flight(payment) {
                tally.held_to_destination = tally.held_to_destination.saturating_add(1);
            }
        }
    }
    tally
}

/// Which ceiling holds a payout back, when one does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayoutGateReason {
    /// The node as a whole has too much unresolved outgoing payment.
    Total,
    /// One destination is sitting on too many unresolved payments. This is
    /// the sharper signal of the two: holding an HTLC requires controlling
    /// the node that receives it, so HTLCs a payee refuses to settle all
    /// share a destination by construction.
    Destination,
}

/// Whether a payout must wait rather than add another in-flight HTLC.
///
/// Either ceiling can hold it. A cap of `0` disables that ceiling; the
/// destination ceiling is checked first, because it is the one that
/// identifies an abusive payee rather than merely observing that the node is
/// congested.
pub fn payout_gate_reason(
    inflight: InflightPayments,
    total_cap: u32,
    destination_cap: u32,
) -> Option<PayoutGateReason> {
    if destination_cap != 0 && inflight.to_destination >= destination_cap {
        return Some(PayoutGateReason::Destination);
    }
    if total_cap != 0 && inflight.total >= total_cap {
        return Some(PayoutGateReason::Total);
    }
    None
}

/// The two payout ceilings, as configured. `0` disables a ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PayoutCaps {
    pub total: u32,
    pub per_destination: u32,
}

impl PayoutCaps {
    /// The ceilings from the `[lightning]` settings.
    pub fn from_settings(settings: &crate::config::types::LightningSettings) -> Self {
        Self {
            total: settings.max_inflight_payouts,
            per_destination: settings.max_inflight_payouts_per_destination,
        }
    }
}

/// Payout capacity already claimed by dispatchers that passed the gate but
/// whose payment LND may not report yet.
///
/// The LND count is a snapshot, not a reservation: between a task reading
/// it and `send_payment_v2` registering the payment there is a window in
/// which every other task reads the same number, and up to a whole
/// semaphore's worth of them would sail past a cap together. Whoever passes
/// the gate therefore books a slot here first, and the slot is released
/// once LND reports the payment — from then on the node's own count carries
/// it. Node-wide and per-destination, mirroring the two ceilings.
#[derive(Debug, Default)]
pub struct PayoutReservations {
    total: u32,
    per_destination: HashMap<String, u32>,
}

/// Every reservation in this process. One registry, because the caps are
/// about one node.
static PAYOUT_RESERVATIONS: LazyLock<Arc<Mutex<PayoutReservations>>> = LazyLock::new(Arc::default);

/// A booked payout slot; dropping it releases the slot.
#[derive(Debug)]
pub struct PayoutReservation {
    registry: Arc<Mutex<PayoutReservations>>,
    destination: String,
}

impl Drop for PayoutReservation {
    fn drop(&mut self) {
        // A poisoned registry still holds correct counts; nothing here can
        // have panicked halfway through an update.
        let mut registry = match self.registry.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        registry.release(&self.destination);
    }
}

impl PayoutReservations {
    /// What LND reports plus what is booked here: the numbers the gate
    /// actually has to judge.
    fn with_reserved(&self, inflight: InflightPayments, destination: &str) -> InflightPayments {
        InflightPayments {
            total: inflight.total.saturating_add(self.total),
            to_destination: inflight.to_destination.saturating_add(
                self.per_destination
                    .get(destination)
                    .copied()
                    .unwrap_or_default(),
            ),
            held_to_destination: inflight.held_to_destination,
        }
    }

    /// Book a slot for `destination` if the caps allow one on top of the
    /// LND snapshot; otherwise say which ceiling refused.
    fn try_reserve(
        &mut self,
        inflight: InflightPayments,
        destination: &str,
        caps: PayoutCaps,
    ) -> Result<(), (InflightPayments, PayoutGateReason)> {
        let counted = self.with_reserved(inflight, destination);
        if let Some(reason) = payout_gate_reason(counted, caps.total, caps.per_destination) {
            return Err((counted, reason));
        }
        self.total = self.total.saturating_add(1);
        *self
            .per_destination
            .entry(destination.to_owned())
            .or_default() += 1;
        Ok(())
    }

    fn release(&mut self, destination: &str) {
        self.total = self.total.saturating_sub(1);
        if let Some(count) = self.per_destination.get_mut(destination) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.per_destination.remove(destination);
            }
        }
    }
}

/// Book a slot in `registry` against the LND snapshot `inflight`.
fn reserve_in(
    registry: &Arc<Mutex<PayoutReservations>>,
    inflight: InflightPayments,
    destination: &str,
    caps: PayoutCaps,
) -> Result<PayoutReservation, (InflightPayments, PayoutGateReason)> {
    let mut guard = match registry.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.try_reserve(inflight, destination, caps)?;
    Ok(PayoutReservation {
        registry: Arc::clone(registry),
        destination: destination.to_owned(),
    })
}

/// What one pass through the slot gate decided.
#[derive(Debug)]
pub enum SlotVerdict {
    /// Capacity was booked; send, and keep the reservation until LND
    /// reports the payment.
    Reserved(PayoutReservation),
    /// A ceiling is reached. `counted` is what the gate judged: the LND
    /// snapshot plus the slots already booked in this process.
    Held {
        counted: InflightPayments,
        reason: PayoutGateReason,
    },
}

/// One pass through the payout slot gate for a payout to `destination`
/// (hex node pubkey): ask LND what is in flight, add what this process has
/// already booked, and book a slot if the caps leave room.
///
/// Errors are LND's — unreachable, or silent past
/// [`PAYOUT_INFLIGHT_COUNT_TIMEOUT`] — and it is the caller's call whether
/// to fail open on them. Waiting, and whatever bookkeeping a wait needs, is
/// also the caller's: the buyer payout heartbeats its claim, the bond payout
/// simply defers to the next scheduler tick.
pub async fn claim_payout_slot(
    ln_client: &mut LndConnector,
    destination: &str,
    caps: PayoutCaps,
) -> Result<SlotVerdict, MostroError> {
    let inflight = ln_client.count_inflight_payments(destination).await?;
    Ok(
        match reserve_in(&PAYOUT_RESERVATIONS, inflight, destination, caps) {
            Ok(reservation) => SlotVerdict::Reserved(reservation),
            Err((counted, reason)) => SlotVerdict::Held { counted, reason },
        },
    )
}

/// Blocks a route needs *on top of* the payout invoice's own final CLTV
/// delta before [`payment_cltv_limit_blocks`] will hand an operator's ceiling
/// to LND. Six hops at 96 blocks each — comfortably above LND's default
/// forwarding delta and above what CLN and Eclair ask for — so an operator
/// cannot quietly configure a ceiling that fails every honest payout while
/// looking like a tighter security setting.
pub(crate) const MIN_ROUTE_CLTV_HEADROOM: u32 = 576;

/// Total-timelock ceiling handed to LND as `SendPaymentRequest.cltv_limit`,
/// or `0` to let the node apply its own `--max-cltv-expiry`.
///
/// `max_final_cltv_expiry_delta` bounds only the payee's own hop: how long an
/// unsettling payee can sit on the HTLC. This bounds the whole route, which
/// is what the node's channel is really locked for if a hop force-closes and
/// the HTLC has to resolve on-chain.
///
/// Two ways a configured ceiling is unusable, and both defer to the node
/// rather than substituting a number of our own:
///
/// - `0` is the operator asking for exactly that, and it is the escape hatch
///   for a node whose `--max-cltv-expiry` sits below what Mostro would send.
/// - Below `final_delta_bound + MIN_ROUTE_CLTV_HEADROOM` there is no room for
///   a route, so pathfinding would reject paths honest wallets produce and
///   every payout would fail with "no route" — looking like a routing problem
///   rather than a misconfiguration. A `final_delta_bound` so large that this
///   sum does not fit in a `u32` is the same verdict reached sooner: no
///   ceiling exists that could clear it.
///
/// The second case is logged at error level and then deferred, deliberately
/// *not* raised to the floor: LND rejects a `cltv_limit` above its own
/// `--max-cltv-expiry` outright, so inventing a ceiling to replace a bad one
/// risks trading "no route" for "every payout rejected". Deferring restores
/// the node's own bound, which is what applied before this setting existed.
pub fn payment_cltv_limit_blocks(configured: u32, final_delta_bound: u32) -> i32 {
    if configured == 0 {
        return 0;
    }

    // `checked_add`, not `saturating_add`: a `final_delta_bound` within
    // MIN_ROUTE_CLTV_HEADROOM of `u32::MAX` would saturate the floor back down
    // to a value a configured ceiling can meet, and a ceiling that cannot
    // leave room for any route would pass the guard meant to reject it. There
    // is no such ceiling to be had, so this is the same "no room for a route"
    // verdict as below, reached before the comparison rather than after it.
    let Some(floor) = final_delta_bound.checked_add(MIN_ROUTE_CLTV_HEADROOM) else {
        tracing::error!(
            "max_final_cltv_expiry_delta ({final_delta_bound}) is so large that no \
             payment_cltv_limit can leave {MIN_ROUTE_CLTV_HEADROOM} blocks above it \
             for a route. Deferring to the node's --max-cltv-expiry until it is \
             fixed — payouts are unbounded by this setting in the meantime"
        );
        return 0;
    };
    if configured < floor {
        tracing::error!(
            "payment_cltv_limit ({configured}) leaves no room for a route above \
             max_final_cltv_expiry_delta ({final_delta_bound}); it needs to be at \
             least {floor}. Deferring to the node's --max-cltv-expiry until it is \
             fixed — payouts are unbounded by this setting in the meantime"
        );
        return 0;
    }

    // `cltv_limit` is an i32 on the wire. Saturating keeps an absurd
    // configuration from wrapping into a negative — which LND would read as a
    // ceiling far tighter than intended.
    i32::try_from(configured).unwrap_or(i32::MAX)
}

/// Whether LND turned a `SendPayment` down over the `cltv_limit` we asked for.
///
/// LND refuses a `cltv_limit` above its own `--max-cltv-expiry` (default 2016)
/// before dispatching anything, so an operator who lowered that setting below
/// `payment_cltv_limit` would otherwise see *every* payout — buyer, bond and
/// dev fee — rejected. Matching the message lets the caller retry once without
/// the ceiling instead, which is the behaviour that applied before the setting
/// existed.
fn is_cltv_limit_rejection(message: &str) -> bool {
    message.to_lowercase().contains("cltv")
}

/// Routing-fee cap (in sats) handed to LND as `fee_limit_sat` for a
/// payment of `amount` sats.
///
/// This is the single source of truth for the cap. Both the actual
/// payment (`LndConnector::send_payment`) and the value persisted for
/// operator debugging (`bonds.payout_routing_fee_sats`) derive from it,
/// so the recorded number always matches what LND enforced.
///
/// The cap is `max(min_routing_fee_sats, amount × max_routing_fee)`,
/// truncated to whole sats (#1163). The floor covers the fixed base fee each
/// hop charges, which a percentage of a small amount cannot; the percentage
/// takes over once it exceeds the floor, so the cap never decreases as the
/// amount grows.
pub fn routing_fee_cap_sats(amount: i64) -> i64 {
    routing_fee_cap_for(amount, Settings::get_mostro())
}

/// [`routing_fee_cap_sats`] for explicit settings, so tests can vary them.
fn routing_fee_cap_for(amount: i64, settings: &crate::config::MostroSettings) -> i64 {
    routing_fee_cap_for_attempt(amount, settings, 1)
}

/// Routing-fee cap (in sats) for escalation step `attempt` (1-based) of a
/// payment of `amount` sats; step 1 (or 0) is [`routing_fee_cap_sats`].
///
/// A buyer payout sent after `n` consecutive no-route failures is step
/// `n + 1` (#1163). From step 2 both parts of the cap grow by the same
/// factor, bounded so that the percentage part never exceeds
/// `max_routing_fee_on_retry`:
///
/// ```text
/// factor = min(m^(k-1), max_routing_fee_on_retry / max_routing_fee)
/// cap_k  = max(min_routing_fee_sats × factor, amount × max_routing_fee × factor)
/// ```
///
/// The bound applies to the floor too: with the defaults the factor tops out
/// at 2.5 (0.5% / 0.2%), so a 1,000-sat payout goes 20, 30, 45, 50, 50… and
/// never more, however many attempts `payment_attempts` allows. The factor
/// never drops below 1: a ceiling below `max_routing_fee` (a node on
/// `max_routing_fee = 0.01` that never set it) turns escalation off instead
/// of lowering the cap.
///
/// With `max_routing_fee = 0` there is no percentage part to escalate, and
/// the ratio above is undefined. The floor then grows by `m^(k-1)` up to
/// `amount × max_routing_fee_on_retry`, and never below its first value: the
/// same ceiling, as a share of the amount, that bounds the percentage part
/// otherwise. A floor already above that share does not escalate.
pub(crate) fn routing_fee_cap_for_attempt(
    amount: i64,
    settings: &crate::config::MostroSettings,
    attempt: u32,
) -> i64 {
    let steps = i32::try_from(attempt.saturating_sub(1)).unwrap_or(i32::MAX);
    let growth = settings.routing_fee_retry_multiplier.powi(steps);
    let floor = settings.min_routing_fee_sats as f64;
    if settings.max_routing_fee > 0.0 {
        let bound = settings.max_routing_fee_on_retry / settings.max_routing_fee;
        let factor = growth.min(bound).max(1.0);
        // Once the ceiling binds, apply it directly: `rate × (ceiling / rate)`
        // can land just below the ceiling in binary64, and the truncation to
        // whole sats would then exclude a route that costs exactly that much.
        let rate = if bound > 1.0 && growth >= bound {
            settings.max_routing_fee_on_retry
        } else {
            settings.max_routing_fee * factor
        };
        let percentage = amount as f64 * rate;
        (percentage as i64).max((floor * factor) as i64)
    } else {
        // Nothing to escalate. Also keeps `0 × growth` from becoming NaN once
        // the growth overflows, which `f64::min` would turn into the ceiling.
        if settings.min_routing_fee_sats == 0 {
            return 0;
        }
        let ceiling = amount as f64 * settings.max_routing_fee_on_retry;
        ((floor * growth).min(ceiling) as i64).max(settings.min_routing_fee_sats)
    }
}

/// Length in bytes of a Lightning payment preimage and of the payment
/// hash derived from it (both are SHA-256 sized).
const HASH_LEN: usize = 32;

/// Decode a hex-encoded 32-byte preimage or payment hash — as stored in
/// the `orders` / `bonds` tables — into the raw bytes LND expects.
///
/// This must never panic. The main event loop in `src/app.rs` processes
/// messages sequentially on a single task with no panic boundary, so an
/// `.expect()` here would turn a single malformed row (corruption, a
/// partial write, a manual DB edit) into a full-daemon outage for every
/// user of the instance. Returning a typed error keeps the blast radius
/// at the one operation that touched the bad row.
///
/// `field` names the column for the log line. The value itself is never
/// included in the error: the preimage is the secret that claims the
/// HTLC, and errors end up in logs.
pub(crate) fn decode_hash32(field: &str, value: &str) -> Result<Vec<u8>, MostroError> {
    let bytes = Vec::<u8>::from_hex(value).map_err(|e| {
        MostroInternalErr(ServiceError::HoldInvoiceError(format!(
            "invalid {field}: not valid hex ({e})"
        )))
    })?;

    if bytes.len() != HASH_LEN {
        return Err(MostroInternalErr(ServiceError::HoldInvoiceError(format!(
            "invalid {field}: expected {} bytes, got {}",
            HASH_LEN,
            bytes.len()
        ))));
    }

    Ok(bytes)
}

/// Map a failed `lookup_invoice` call to a [`MostroError`], keeping the
/// gRPC code in the same `code=… message=…` shape as
/// `cancel_hold_invoice` so callers can tell `NotFound` from transport
/// failures.
pub(crate) fn lookup_invoice_error(status: fedimint_tonic_lnd::tonic::Status) -> MostroError {
    MostroInternalErr(ServiceError::LnNodeError(format!(
        "code={:?} message={}",
        status.code(),
        status.message()
    )))
}

impl LndConnector {
    pub async fn new() -> Result<Self, MostroError> {
        let ln_settings = Settings::get_ln();

        // Connecting to LND requires only host, port, cert file, and macaroon file
        let client = fedimint_tonic_lnd::connect(
            ln_settings.lnd_grpc_host.clone(),
            ln_settings.lnd_cert_file.clone(),
            ln_settings.lnd_macaroon_file.clone(),
        )
        .await
        .map_err(|e| MostroInternalErr(ServiceError::LnNodeError(e.to_string())))?;

        // Safe unwrap here
        Ok(Self { client })
    }

    /// Create the trade escrow's hold invoice, with
    /// `hold_invoice_cltv_delta` as its CLTV delta.
    pub async fn create_hold_invoice(
        &mut self,
        description: &str,
        amount: i64,
    ) -> Result<(AddHoldInvoiceResp, Vec<u8>, Vec<u8>), MostroError> {
        let cltv_delta = Settings::get_ln().hold_invoice_cltv_delta;
        self.create_hold_invoice_with_expiry(description, amount, None, cltv_delta)
            .await
    }

    /// [`Self::create_hold_invoice`] with an explicit invoice expiry in
    /// seconds and CLTV delta in blocks. `None` leaves LND's default expiry
    /// (86 400 s), which is what every hold invoice got before #942. Bond
    /// invoices pass `bond_cltv_delta` (#1084): a maker bond outlives the
    /// escrow by the time its order rests in the book.
    pub async fn create_hold_invoice_with_expiry(
        &mut self,
        description: &str,
        amount: i64,
        expiry_secs: Option<i64>,
        cltv_delta: u32,
    ) -> Result<(AddHoldInvoiceResp, Vec<u8>, Vec<u8>), MostroError> {
        let mut preimage = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut preimage);
        let hash = raw_sha256(preimage.to_vec());

        let invoice = AddHoldInvoiceRequest {
            hash: hash.to_vec(),
            memo: description.to_string(),
            value: amount,
            cltv_expiry: u64::from(cltv_delta),
            expiry: expiry_secs.unwrap_or_default(),
            ..Default::default()
        };
        let holdinvoice = self
            .client
            .invoices()
            .add_hold_invoice(invoice)
            .await
            .map_err(|e| MostroInternalErr(ServiceError::LnNodeError(e.to_string())));

        match holdinvoice {
            Ok(holdinvoice) => Ok((holdinvoice.into_inner(), preimage.to_vec(), hash.to_vec())),
            Err(e) => Err(MostroInternalErr(ServiceError::LnNodeError(e.to_string()))),
        }
    }

    pub async fn subscribe_invoice(
        &mut self,
        r_hash: Vec<u8>,
        listener: Sender<InvoiceMessage>,
    ) -> Result<(), MostroError> {
        let invoice_stream = self
            .client
            .invoices()
            .subscribe_single_invoice(
                fedimint_tonic_lnd::invoicesrpc::SubscribeSingleInvoiceRequest {
                    r_hash: r_hash.clone(),
                },
            )
            .await
            .map_err(|e| MostroInternalErr(ServiceError::LnNodeError(e.to_string())))?;

        let mut inner_invoice = invoice_stream.into_inner();

        while let Some(invoice) = inner_invoice
            .message()
            .await
            .map_err(|e| MostroInternalErr(ServiceError::LnNodeError(e.to_string())))?
        {
            let state = fedimint_tonic_lnd::lnrpc::invoice::InvoiceState::try_from(invoice.state)
                .map_err(|e| MostroInternalErr(ServiceError::LnNodeError(e.to_string())))?;
            {
                let msg = InvoiceMessage {
                    hash: r_hash.clone(),
                    state,
                };
                listener
                    .clone()
                    .send(msg)
                    .await
                    .map_err(|e| MostroInternalErr(ServiceError::LnNodeError(e.to_string())))?
            }
        }
        Ok(())
    }

    pub async fn settle_hold_invoice(
        &mut self,
        preimage: &str,
    ) -> Result<SettleInvoiceResp, MostroError> {
        let preimage = decode_hash32("preimage", preimage)?;

        let preimage_message = SettleInvoiceMsg { preimage };
        let settle = self
            .client
            .invoices()
            .settle_invoice(preimage_message)
            .await
            .map_err(|e| MostroInternalErr(ServiceError::LnNodeError(e.to_string())));

        match settle {
            Ok(settle) => Ok(settle.into_inner()),
            Err(e) => Err(e),
        }
    }

    pub async fn cancel_hold_invoice(
        &mut self,
        hash: &str,
    ) -> Result<CancelInvoiceResp, MostroError> {
        let payment_hash = decode_hash32("payment hash", hash)?;

        let cancel_message = CancelInvoiceMsg { payment_hash };
        let cancel = self.client.invoices().cancel_invoice(cancel_message).await;

        match cancel {
            Ok(cancel) => Ok(cancel.into_inner()),
            Err(status) => {
                // Preserve the gRPC code in the error string with a stable
                // `code=<Code>` prefix. Bond release uses this to tell
                // benign "already canceled / not found" outcomes from
                // transient transport failures so it can avoid marking a
                // bond Released while the HTLC may still be encumbered.
                Err(MostroInternalErr(ServiceError::LnNodeError(format!(
                    "code={:?} message={}",
                    status.code(),
                    status.message()
                ))))
            }
        }
    }

    /// Current chain tip height as seen by LND, for CLTV-deadline math.
    pub async fn get_chain_height(&mut self) -> Result<u32, MostroError> {
        self.get_node_info().await.map(|info| info.block_height)
    }

    /// Earliest CLTV expiry height among the ACCEPTED HTLCs backing the
    /// hold invoice `hash` (hex). `None` when no accepted HTLC backs it
    /// anymore — the invoice was canceled, settled, or never held.
    pub async fn get_hold_invoice_expiry_height(
        &mut self,
        hash: &str,
    ) -> Result<Option<u32>, MostroError> {
        let r_hash = decode_hash32("payment hash", hash)?;

        let invoice = self
            .client
            .lightning()
            .lookup_invoice(PaymentHash {
                r_hash,
                ..Default::default()
            })
            .await
            .map_err(lookup_invoice_error)?
            .into_inner();

        Ok(invoice
            .htlcs
            .iter()
            .filter(|htlc| htlc.state == InvoiceHtlcState::Accepted as i32)
            .map(|htlc| htlc.expiry_height.max(0) as u32)
            .min())
    }

    /// Current state of a hold invoice at LND, or `None` when the node has no
    /// record of it (already garbage-collected, or a hash we never created).
    ///
    /// Callers about to cancel an escrow need this: on an order still waiting
    /// for the seller's payment, `Accepted` means their HTLC is locked in
    /// *right now*, and canceling refunds it. See
    /// `crate::app::cancel::classify_escrow_cancel`.
    pub async fn lookup_invoice_state(
        &mut self,
        hash: &str,
    ) -> Result<Option<InvoiceState>, MostroError> {
        let r_hash = decode_hash32("payment hash", hash)?;

        let invoice = match self
            .client
            .lightning()
            .lookup_invoice(PaymentHash {
                r_hash,
                ..Default::default()
            })
            .await
        {
            Ok(invoice) => invoice.into_inner(),
            Err(status) => {
                if status.code() == fedimint_tonic_lnd::tonic::Code::NotFound {
                    return Ok(None);
                }
                return Err(MostroInternalErr(ServiceError::LnNodeError(format!(
                    "code={:?} message={}",
                    status.code(),
                    status.message()
                ))));
            }
        };

        InvoiceState::try_from(invoice.state)
            .map(Some)
            .map_err(|e| MostroInternalErr(ServiceError::LnNodeError(e.to_string())))
    }

    /// Pay `payment_request` with the routing fee capped at
    /// [`routing_fee_cap_sats`]`(amount)`.
    pub async fn send_payment(
        &mut self,
        payment_request: &str,
        amount: i64,
        listener: Sender<PaymentMessage>,
    ) -> Result<(), MostroError> {
        self.send_payment_with_fee_cap(
            payment_request,
            amount,
            routing_fee_cap_sats(amount),
            listener,
        )
        .await
    }

    /// [`LndConnector::send_payment`] with an explicit routing fee cap in
    /// sats, for a buyer payout retried with a raised cap
    /// ([`routing_fee_cap_for_attempt`], reached through
    /// `PayoutSender` in `src/app/release.rs`). The caller logs the same value
    /// it passes here, so the failure line shows the cap LND enforced.
    pub async fn send_payment_with_fee_cap(
        &mut self,
        payment_request: &str,
        amount: i64,
        max_fee: i64,
        listener: Sender<PaymentMessage>,
    ) -> Result<(), MostroError> {
        let invoice = decode_invoice(payment_request)?;
        // The BOLT11 payment hash — the key LND indexes payments by. NOT
        // `signable_hash()`, which is the invoice's signature digest and is
        // never known to LND, so a guard keyed on it can never fire.
        let payment_hash_ref: &[u8] = invoice.payment_hash().as_ref();
        let payment_hash = payment_hash_ref.to_vec();
        let hash = bytes_to_string(&payment_hash);

        // Duplicate-dispatch guard: refuse to send only when LND reports this
        // hash as already in flight or settled. A Failed/Unknown/absent record
        // must NOT abort — the retry flow legitimately re-sends the same
        // invoice after a failure. A lookup transport error or timeout also
        // proceeds: LND itself rejects a duplicate SendPaymentV2 for an
        // in-flight or settled hash (the hard backstop behind this check),
        // and if LND is truly unreachable the send below fails anyway. The
        // lookup is bounded so this advisory check can never eat a caller's
        // budget (see DUPLICATE_GUARD_LOOKUP_TIMEOUT).
        match timeout(
            DUPLICATE_GUARD_LOOKUP_TIMEOUT,
            self.lookup_payment_status(&payment_hash),
        )
        .await
        {
            Ok(Ok(Some(payment::PaymentStatus::InFlight)))
            | Ok(Ok(Some(payment::PaymentStatus::Initiated)))
            | Ok(Ok(Some(payment::PaymentStatus::Succeeded))) => {
                info!(
                    "Aborting payment for hash {}: already in flight or settled",
                    hash
                );
                return Err(MostroInternalErr(ServiceError::LnPaymentError(
                    "payment already dispatched for this hash".to_string(),
                )));
            }
            // The degraded paths must not be silent: an LND whose
            // track_payment_v2 consistently exceeds the bound would leave
            // this guard permanently disabled with no trace in the logs.
            Err(_) => info!(
                "Duplicate guard lookup for hash {} timed out after {}s; proceeding (LND rejects real duplicates)",
                hash,
                DUPLICATE_GUARD_LOOKUP_TIMEOUT.as_secs()
            ),
            Ok(Err(e)) => info!(
                "Duplicate guard lookup for hash {} failed ({e}); proceeding",
                hash
            ),
            // Failed / Unknown / no record: the normal go-ahead.
            _ => {}
        }

        // Bound the total route timelock too, not just the payee's own hop.
        // Left at the proto default of 0, LND would apply its own
        // `--max-cltv-expiry` (2016 blocks) and the operator's setting would
        // have no say in how long a channel can stay locked.
        let ln_settings = Settings::get_ln();
        let cltv_limit = payment_cltv_limit_blocks(
            ln_settings.payment_cltv_limit,
            ln_settings.max_final_cltv_expiry_delta,
        );

        let mut request = SendPaymentRequest {
            payment_request: payment_request.to_string(),
            timeout_seconds: LND_PAYMENT_ROUTE_TIMEOUT_SECS,
            fee_limit_sat: max_fee,
            cltv_limit,
            ..Default::default()
        };
        let invoice_amount_milli = invoice.amount_milli_satoshis();
        match invoice_amount_milli {
            Some(amt) => {
                if amt != amount as u64 * 1000 {
                    info!(
                        "Aborting paying invoice with wrong amount to buyer, hash: {}",
                        hash
                    );
                    return Err(MostroInternalErr(ServiceError::LnPaymentError(
                        "Wrong amount".to_string(),
                    )));
                }
            }
            None => {
                // We add amount to the request only if the invoice doesn't have amount
                request = SendPaymentRequest {
                    amt: amount,
                    ..request
                };
            }
        }

        let mut outer_stream = self.client.router().send_payment_v2(request.clone()).await;

        // An operator whose node has a `--max-cltv-expiry` below our ceiling
        // gets this request turned down before anything is dispatched, which
        // would mean *every* payout failing after an upgrade. Retry once
        // without the ceiling — the node's own bound then applies, exactly as
        // it did before this setting existed — and make the misconfiguration
        // loud. The retry cannot double-pay: LND refuses a second
        // `SendPaymentV2` for a hash already in flight or settled, and this
        // first call never got far enough to create one.
        if cltv_limit != 0 {
            let refused = matches!(
                &outer_stream,
                Err(status) if is_cltv_limit_rejection(status.message())
            );
            // Any other error says nothing about the ceiling.
            if refused || outer_stream.is_ok() {
                ceiling::CLTV_CEILING_REFUSAL.record(refused);
            }
            if let Err(status) = &outer_stream {
                if refused {
                    tracing::error!(
                        "LND refused payment_cltv_limit ({cltv_limit}) for hash {}: {}. \
                         Retrying without it — set payment_cltv_limit at or below the \
                         node's --max-cltv-expiry, or to 0 to defer to it",
                        hash,
                        status.message()
                    );
                    request.cltv_limit = 0;
                    outer_stream = self.client.router().send_payment_v2(request).await;
                }
            }
        }

        let mut stream = outer_stream
            .map_err(|e| MostroInternalErr(ServiceError::LnPaymentError(e.to_string())))?
            .into_inner();

        while let Ok(Some(payment)) = stream
            .message()
            .await
            .map_err(|e| MostroInternalErr(ServiceError::LnPaymentError(e.to_string())))
        {
            //   ("Failed paying invoice") {
            let msg = PaymentMessage { payment };
            listener
                .clone()
                .send(msg)
                .await
                .map_err(|e| MostroInternalErr(ServiceError::LnNodeError(e.to_string())))?
        }

        Ok(())
    }

    /// Destination of a payment: the last hop of any attempt's route.
    ///
    /// Read from the route rather than by decoding `payment_request`, which
    /// would mean parsing a BOLT11 invoice per in-flight payment on every
    /// gate check. A payment LND reports as in flight has always been
    /// attempted, so a route is present.
    fn payment_destination(payment: &fedimint_tonic_lnd::lnrpc::Payment) -> Option<&str> {
        payment
            .htlcs
            .iter()
            .find_map(|attempt| attempt.route.as_ref()?.hops.last())
            .map(|hop| hop.pub_key.as_str())
    }

    /// Payments LND currently holds in flight, overall and toward
    /// `destination` (a hex-encoded node pubkey).
    ///
    /// This asks the node, not the database, and the difference matters: a
    /// payout row is marked claimed *before* its send, so counting rows would
    /// count payouts still queued behind the dispatch semaphore and let a
    /// backlog gate itself into a standstill. LND only reports a payment once
    /// it is really out on the wire, and it keeps reporting a locked-in HTLC
    /// the sender can no longer cancel — which is exactly the resource the
    /// cap protects.
    ///
    /// Scans the newest [`PAYOUT_INFLIGHT_SCAN_LIMIT`] payments; see that
    /// constant for the bound this puts on accuracy.
    pub async fn count_inflight_payments(
        &mut self,
        destination: &str,
    ) -> Result<InflightPayments, MostroError> {
        let request = fedimint_tonic_lnd::lnrpc::ListPaymentsRequest {
            // Pending *and* failed payments; the status filter below keeps
            // only the pending ones.
            include_incomplete: true,
            // Newest first: in-flight payments are always among the recent
            // ones, so this is where the bounded window pays off.
            reversed: true,
            max_payments: PAYOUT_INFLIGHT_SCAN_LIMIT,
            // Walking the whole history just to produce a total would defeat
            // the point of the bounded window.
            count_total_payments: false,
            ..Default::default()
        };

        let response = timeout(
            PAYOUT_INFLIGHT_COUNT_TIMEOUT,
            self.client.lightning().list_payments(request),
        )
        .await
        .map_err(|_| {
            MostroInternalErr(ServiceError::LnPaymentError(format!(
                "ListPayments did not answer within {}s",
                PAYOUT_INFLIGHT_COUNT_TIMEOUT.as_secs()
            )))
        })?
        .map_err(|e| MostroInternalErr(ServiceError::LnPaymentError(e.to_string())))?;

        Ok(tally_inflight(&response.into_inner().payments, destination))
    }

    /// Look up a payment by hash, distinguishing "LND has no record" from
    /// transport errors.
    ///
    /// Used by the bond payout flow to reconcile after a successful
    /// `send_payment` whose follow-up DB write failed: on the next
    /// scheduler tick `pay_counterparty` queries LND for the persisted
    /// `payout_payment_hash` and only re-invokes `send_payment` if LND
    /// confirms it never saw the hash.
    ///
    /// Returns:
    /// - `Ok(Some(status))` — LND tracks this hash and reports `status`.
    /// - `Ok(None)` — LND has no record of this hash (`NotFound`). The
    ///   hash may never have been attempted, or LND pruned the record.
    /// - `Err(_)` — transport / gRPC error; status is unknown.
    pub async fn lookup_payment_status(
        &mut self,
        payment_hash: &[u8],
    ) -> Result<Option<fedimint_tonic_lnd::lnrpc::payment::PaymentStatus>, MostroError> {
        Ok(self
            .lookup_payment(payment_hash)
            .await?
            .map(|payment| payment.status))
    }

    /// [`LndConnector::lookup_payment_status`], plus when the payment
    /// reached its final state according to LND's own record
    /// ([`payment_resolved_at`]). Reconciliation counts a recovered outcome
    /// at that time, which may be long before it is recovered.
    pub async fn lookup_payment(
        &mut self,
        payment_hash: &[u8],
    ) -> Result<Option<PaymentLookup>, MostroError> {
        Ok(self
            .lookup_payment_with_proof(payment_hash)
            .await?
            .map(|(lookup, _)| lookup))
    }

    /// [`LndConnector::lookup_payment`], plus the proof of the payout when
    /// LND's record holds one ([`payout_proof`]).
    ///
    /// The proof travels beside the lookup rather than inside it so the
    /// preimage and the invoice only reach the caller that hands them to
    /// the buyer.
    pub async fn lookup_payment_with_proof(
        &mut self,
        payment_hash: &[u8],
    ) -> Result<Option<(PaymentLookup, Option<PayoutProof>)>, MostroError> {
        let track_req = TrackPaymentRequest {
            payment_hash: payment_hash.to_vec(),
            no_inflight_updates: false,
        };

        let stream = match self.client.router().track_payment_v2(track_req).await {
            Ok(s) => s,
            Err(status) => {
                if status.code() == fedimint_tonic_lnd::tonic::Code::NotFound {
                    return Ok(None);
                }
                return Err(MostroInternalErr(ServiceError::LnPaymentError(format!(
                    "code={:?} message={}",
                    status.code(),
                    status.message()
                ))));
            }
        };

        let mut stream = stream.into_inner();
        match stream.message().await {
            Ok(Some(payment)) => Ok(Some((
                PaymentLookup::from_payment(&payment)?,
                payout_proof(&payment, None),
            ))),
            Ok(None) => Ok(None),
            Err(status) => {
                if status.code() == fedimint_tonic_lnd::tonic::Code::NotFound {
                    Ok(None)
                } else {
                    Err(MostroInternalErr(ServiceError::LnPaymentError(format!(
                        "code={:?} message={}",
                        status.code(),
                        status.message()
                    ))))
                }
            }
        }
    }

    /// Query the current status of a payment by its hash.
    ///
    /// Returns the LND `PaymentStatus` if the payment is found, or an error
    /// if the payment cannot be tracked (e.g., unknown hash).
    pub async fn check_payment_status(
        &mut self,
        payment_hash: &[u8],
    ) -> Result<fedimint_tonic_lnd::lnrpc::payment::PaymentStatus, MostroError> {
        let track_req = TrackPaymentRequest {
            payment_hash: payment_hash.to_vec(),
            no_inflight_updates: false,
        };

        let mut stream = self
            .client
            .router()
            .track_payment_v2(track_req)
            .await
            .map_err(|e| MostroInternalErr(ServiceError::LnPaymentError(e.to_string())))?
            .into_inner();

        // Get the first (current) status update
        match stream.message().await {
            Ok(Some(payment)) => fedimint_tonic_lnd::lnrpc::payment::PaymentStatus::try_from(
                payment.status,
            )
            .map_err(|_| {
                MostroInternalErr(ServiceError::LnPaymentError(
                    "Unknown payment status".to_string(),
                ))
            }),
            Ok(None) => Err(MostroInternalErr(ServiceError::LnPaymentError(
                "No payment status received (stream ended)".to_string(),
            ))),
            Err(e) => Err(MostroInternalErr(ServiceError::LnPaymentError(format!(
                "Failed to get payment status: {}",
                e
            )))),
        }
    }

    /// Whether LND finds a route from this node as `target` asks for. Used
    /// by the no-route probe (#1168): an error, including LND finding no
    /// path, is reported as an error, never as a route.
    pub async fn has_route_to(
        &mut self,
        target: &reachability::ProbeTarget,
    ) -> Result<bool, MostroError> {
        let response = self
            .client
            .lightning()
            .query_routes(query_routes_request(target))
            .await
            .map_err(|e| MostroInternalErr(ServiceError::LnNodeError(e.to_string())))?;
        Ok(!response.into_inner().routes.is_empty())
    }

    /// Liquidity and pending HTLCs over the node's channels, for the health
    /// event (#1063).
    pub async fn channel_facts(
        &mut self,
    ) -> Result<crate::app::health::content::ChannelFacts, MostroError> {
        let channels = self
            .client
            .lightning()
            .list_channels(ListChannelsRequest::default())
            .await
            .map_err(|e| MostroInternalErr(ServiceError::LnNodeError(e.to_string())))?
            .into_inner()
            .channels;
        Ok(channel_facts_of(&channels))
    }

    pub async fn get_node_info(&mut self) -> Result<GetInfoResponse, MostroError> {
        let info = self.client.lightning().get_info(GetInfoRequest {}).await;

        match info {
            Ok(i) => Ok(i.into_inner()),
            Err(e) => Err(MostroInternalErr(ServiceError::LnNodeError(e.to_string()))),
        }
    }
}

#[derive(Debug)]
pub struct LnStatus {
    pub version: String,
    pub node_pubkey: String,
    pub commit_hash: String,
    pub node_alias: String,
    pub chains: Vec<String>,
    pub networks: Vec<String>,
    pub uris: Vec<String>,
}

/// Sum the balances of the active channels and gather their pending HTLCs.
pub fn channel_facts_of(channels: &[Channel]) -> crate::app::health::content::ChannelFacts {
    let mut facts = crate::app::health::content::ChannelFacts::default();
    for channel in channels {
        if channel.active {
            facts.outbound_liquidity_sats += channel.local_balance;
            facts.inbound_liquidity_sats += channel.remote_balance;
        }
        for htlc in &channel.pending_htlcs {
            facts.pending_htlcs += 1;
            facts.nearest_htlc_expiration_height = Some(
                facts
                    .nearest_htlc_expiration_height
                    .map_or(htlc.expiration_height, |nearest| {
                        nearest.min(htlc.expiration_height)
                    }),
            );
        }
    }
    facts
}

impl LnStatus {
    pub fn from_get_info_response(info: GetInfoResponse) -> Self {
        Self {
            version: info.version,
            node_pubkey: info.identity_pubkey,
            commit_hash: info.commit_hash,
            node_alias: info.alias,
            // `Chain::chain` is deprecated since LND 0.17: the chain is
            // always bitcoin, so report that for every entry.
            chains: info.chains.iter().map(|_| "bitcoin".to_string()).collect(),
            networks: info.chains.iter().map(|c| c.network.to_string()).collect(),
            uris: info.uris.iter().map(|u| u.to_string()).collect(),
        }
    }
}

/// A payment LND tracks: its status and, once final, when it got there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaymentLookup {
    pub status: payment::PaymentStatus,
    /// Unix seconds; see [`payment_resolved_at`].
    pub resolved_at: Option<i64>,
    /// Which record of the hash this is; see [`payment_record_created_ns`].
    pub record_created_ns: Option<i64>,
    /// LND's `PaymentFailureReason` as sent on the wire (`FAILURE_REASON_NONE`
    /// unless the payment failed); the health event maps it with
    /// `failure_reason_key`, as the live watcher does.
    pub failure_reason: i32,
    /// Whose side the most recent failed HTLC attempt is on
    /// ([`failure::failure_side`]).
    pub failure_side: failure::PayoutSide,
    /// In flight with an HTLC that already left our node
    /// ([`failure::htlc_in_flight`]).
    pub htlc_in_flight: bool,
    /// The routing fee LND reports, in whole sats rounded up
    /// ([`paid::paid_fee_sats`]). Only meaningful for a `Succeeded` payment.
    pub fee_sat: i64,
}

impl PaymentLookup {
    /// What [`LndConnector::lookup_payment`] reports for `payment`, the
    /// first message `TrackPaymentV2` sends.
    pub fn from_payment(payment: &fedimint_tonic_lnd::lnrpc::Payment) -> Result<Self, MostroError> {
        let status = fedimint_tonic_lnd::lnrpc::payment::PaymentStatus::try_from(payment.status)
            .map_err(|_| {
                MostroInternalErr(ServiceError::LnPaymentError(
                    "Unknown payment status".to_string(),
                ))
            })?;
        Ok(Self {
            status,
            resolved_at: payment_resolved_at(payment),
            record_created_ns: payment_record_created_ns(payment),
            failure_reason: payment.failure_reason,
            failure_side: failure::failure_side(payment),
            htlc_in_flight: failure::htlc_in_flight(payment),
            fee_sat: paid::paid_fee_sats(payment),
        })
    }
}

/// The `QueryRoutes` request of [`LndConnector::has_route_to`]: a route
/// to the LSP of `target`, for its amount, fee limit, final CLTV delta and
/// timelock ceiling, with LND's mission control.
fn query_routes_request(
    target: &reachability::ProbeTarget,
) -> fedimint_tonic_lnd::lnrpc::QueryRoutesRequest {
    fedimint_tonic_lnd::lnrpc::QueryRoutesRequest {
        pub_key: target.lsp.clone(),
        amt_msat: target.amount_msat,
        fee_limit: Some(fedimint_tonic_lnd::lnrpc::FeeLimit {
            limit: Some(fedimint_tonic_lnd::lnrpc::fee_limit::Limit::FixedMsat(
                target.fee_limit_msat,
            )),
        }),
        final_cltv_delta: target.final_cltv_delta,
        cltv_limit: target.cltv_limit,
        use_mission_control: true,
        ..Default::default()
    }
}

/// When `payment` reached its final state, from LND's record: for a success
/// the latest resolution of a settled HTLC; for a failure the latest HTLC
/// resolution, or its creation when no HTLC was attempted (no route), since
/// pathfinding then fails within the payment timeout. `None` while it is in
/// flight or when LND records no time.
pub fn payment_resolved_at(payment: &Payment) -> Option<i64> {
    use fedimint_tonic_lnd::lnrpc::htlc_attempt::HtlcStatus;
    let latest_resolution = |settled_only: bool| {
        payment
            .htlcs
            .iter()
            .filter(|htlc| !settled_only || htlc.status == HtlcStatus::Succeeded as i32)
            .map(|htlc| htlc.resolve_time_ns)
            .filter(|ns| *ns > 0)
            .max()
    };
    let ns = match payment::PaymentStatus::try_from(payment.status).ok()? {
        payment::PaymentStatus::Succeeded => latest_resolution(true),
        payment::PaymentStatus::Failed => latest_resolution(false)
            .or((payment.creation_time_ns > 0).then_some(payment.creation_time_ns)),
        _ => None,
    }?;
    Some(ns / 1_000_000_000)
}

/// Proof that `payment` paid the buyer, built from LND's record of it: the
/// invoice paid, the preimage and the sats that reached the buyer.
///
/// `dispatched_invoice` is the invoice handed to LND, used only when LND's
/// record carries none. `None` when either the invoice or the preimage is
/// missing. LND reports the preimage of a payment that has not settled as
/// 64 zeros rather than as an empty string, so that counts as missing too.
pub fn payout_proof(payment: &Payment, dispatched_invoice: Option<&str>) -> Option<PayoutProof> {
    let preimage = payment.payment_preimage.as_str();
    let is_preimage = preimage.len() == 64
        && preimage.bytes().all(|b| b.is_ascii_hexdigit())
        && preimage.bytes().any(|b| b != b'0');
    if !is_preimage {
        return None;
    }
    let payment_request = [Some(payment.payment_request.as_str()), dispatched_invoice]
        .into_iter()
        .flatten()
        .find(|invoice| !invoice.is_empty())?;
    Some(PayoutProof {
        payment_request: payment_request.to_string(),
        preimage: preimage.to_string(),
        amount: payment.value_sat,
    })
}

/// LND's `creation_time_ns` of `payment`, as the identity of its record among
/// the attempts on one payment hash. LND keeps one record per hash and
/// replaces it, with a new creation time, sequence number and no HTLCs, when
/// it accepts a new payment for a hash whose last one failed (`InitPayment`,
/// in both its key-value and SQL stores). A send it refuses earlier (an
/// expired invoice) leaves the previous record as it was. So two reads with
/// the same value saw the same attempt's record, and the value is compared
/// only with another one LND stamped, never with mostrod's clock.
///
/// Not `payment_index`: LND's SQL store on SQLite takes it from a row id
/// that the replaced record frees, so the next record can get it again.
/// `None` when LND gives no creation time.
pub fn payment_record_created_ns(payment: &Payment) -> Option<i64> {
    (payment.creation_time_ns > 0).then_some(payment.creation_time_ns)
}

#[cfg(test)]
mod tests {
    use super::{
        decode_hash32, is_cltv_limit_rejection, payment_cltv_limit_blocks, payout_gate_reason,
        reserve_in, routing_fee_cap_for, routing_fee_cap_for_attempt, routing_fee_cap_sats,
        InflightPayments, PayoutCaps, PayoutGateReason, PayoutReservations,
        MIN_ROUTE_CLTV_HEADROOM,
    };
    use crate::config::settings::Settings;
    use crate::config::MOSTRO_CONFIG;
    use mostro_core::prelude::*;
    use std::sync::{Arc, Mutex};

    const PROOF_PREIMAGE: &str = "3e15e48227576614412cfe9b509a4ffc67db1def563becf0f5d51db94d751070";

    fn settled_payment() -> super::Payment {
        super::Payment {
            status: super::payment::PaymentStatus::Succeeded as i32,
            payment_request: "lnbcrt-paid".to_string(),
            payment_preimage: PROOF_PREIMAGE.to_string(),
            value_sat: 12_345,
            ..Default::default()
        }
    }

    #[test]
    fn payout_proof_comes_from_lnds_record() {
        let proof = super::payout_proof(&settled_payment(), Some("lnbcrt-dispatched"));
        assert_eq!(
            proof,
            Some(PayoutProof {
                payment_request: "lnbcrt-paid".to_string(),
                preimage: PROOF_PREIMAGE.to_string(),
                amount: 12_345,
            }),
            "LND's own invoice wins over the dispatched one"
        );
    }

    #[test]
    fn payout_proof_falls_back_to_the_dispatched_invoice() {
        let payment = super::Payment {
            payment_request: String::new(),
            ..settled_payment()
        };
        let proof = super::payout_proof(&payment, Some("lnbcrt-dispatched"))
            .expect("the dispatched invoice stands in");
        assert_eq!(proof.payment_request, "lnbcrt-dispatched");
        assert_eq!(proof.preimage, PROOF_PREIMAGE);
    }

    #[test]
    fn payout_proof_needs_an_invoice_from_some_source() {
        let payment = super::Payment {
            payment_request: String::new(),
            ..settled_payment()
        };
        assert_eq!(super::payout_proof(&payment, None), None);
        assert_eq!(super::payout_proof(&payment, Some("")), None);
    }

    /// Checked on regtest against LND 0.19.1: a failed or in-flight payment
    /// reports its preimage as 64 zeros, not as an empty string.
    #[test]
    fn payout_proof_needs_a_real_preimage() {
        for preimage in [
            String::new(),
            "0".repeat(64),
            PROOF_PREIMAGE[..62].to_string(),
            format!("{}zz", &PROOF_PREIMAGE[..62]),
        ] {
            let payment = super::Payment {
                payment_preimage: preimage.clone(),
                ..settled_payment()
            };
            assert_eq!(
                super::payout_proof(&payment, Some("lnbcrt-dispatched")),
                None,
                "preimage {preimage:?}"
            );
        }
    }

    /// Codex on #1170: the probe's route query carries every constraint
    /// the payout's leg to the LSP had.
    #[test]
    fn the_route_query_carries_the_payouts_constraints() {
        use fedimint_tonic_lnd::lnrpc::fee_limit::Limit;
        let target = super::reachability::ProbeTarget {
            lsp: "02aa".to_string(),
            amount_msat: 50_001_500,
            fee_limit_msat: 498_500,
            final_cltv_delta: 144,
            cltv_limit: 968,
        };

        let request = super::query_routes_request(&target);

        assert_eq!(request.pub_key, "02aa");
        assert_eq!(request.amt_msat, 50_001_500);
        assert_eq!(request.amt, 0, "the amount is given in msat only");
        assert_eq!(
            request.fee_limit.and_then(|limit| limit.limit),
            Some(Limit::FixedMsat(498_500))
        );
        assert_eq!(request.final_cltv_delta, 144);
        assert_eq!(request.cltv_limit, 968);
    }

    /// A payment to `destination` LND reports with `status`, and one HTLC
    /// attempt with `htlc`.
    fn payment_to(
        destination: &str,
        status: super::payment::PaymentStatus,
        htlc: fedimint_tonic_lnd::lnrpc::htlc_attempt::HtlcStatus,
    ) -> super::Payment {
        use fedimint_tonic_lnd::lnrpc::{Hop, HtlcAttempt, Route};
        super::Payment {
            status: status as i32,
            htlcs: vec![HtlcAttempt {
                status: htlc as i32,
                route: Some(Route {
                    hops: vec![Hop {
                        pub_key: destination.to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// #1168, protocol condition 4: the gate tells payouts held past our
    /// node apart from those still in our hands.
    #[test]
    fn the_gate_counts_the_payouts_held_past_our_node_per_destination() {
        use super::payment::PaymentStatus;
        use fedimint_tonic_lnd::lnrpc::htlc_attempt::HtlcStatus;
        let payments = vec![
            payment_to("payee", PaymentStatus::InFlight, HtlcStatus::InFlight),
            payment_to("payee", PaymentStatus::InFlight, HtlcStatus::InFlight),
            payment_to("payee", PaymentStatus::InFlight, HtlcStatus::Failed),
            payment_to("payee", PaymentStatus::Failed, HtlcStatus::InFlight),
            payment_to("other", PaymentStatus::InFlight, HtlcStatus::InFlight),
        ];

        let tally = super::tally_inflight(&payments, "payee");

        assert_eq!(
            tally,
            InflightPayments {
                total: 4,
                to_destination: 3,
                held_to_destination: 2,
            }
        );
    }

    #[test]
    fn a_destination_payout_is_held_by_the_payee_only_when_its_htlcs_are_past_our_node() {
        let caps = PayoutCaps {
            total: 0,
            per_destination: 2,
        };
        let held = |to_destination, held_to_destination| InflightPayments {
            total: to_destination,
            to_destination,
            held_to_destination,
        };

        assert!(held(2, 2).held_by_payee(caps));
        assert!(held(3, 2).held_by_payee(caps));
        assert!(!held(2, 1).held_by_payee(caps), "one is still ours");
        assert!(!held(0, 0).held_by_payee(PayoutCaps {
            total: 0,
            per_destination: 0,
        }));
    }

    /// Catrya on #1169: what `lookup_payment` reports is what the health
    /// event judges a payout in flight by.
    #[test]
    fn a_payment_lookup_carries_the_htlc_in_flight_and_the_side() {
        use super::payment::PaymentStatus;
        use super::PaymentLookup;
        use fedimint_tonic_lnd::lnrpc::htlc_attempt::HtlcStatus;

        let held = PaymentLookup::from_payment(&payment_to(
            "payee",
            PaymentStatus::InFlight,
            HtlcStatus::InFlight,
        ))
        .unwrap();
        let not_out = PaymentLookup::from_payment(&payment_to(
            "payee",
            PaymentStatus::InFlight,
            HtlcStatus::Failed,
        ))
        .unwrap();

        assert!(held.htlc_in_flight);
        assert_eq!(held.status, PaymentStatus::InFlight);
        assert!(!not_out.htlc_in_flight);
        assert_eq!(
            not_out.failure_side,
            crate::lightning::failure::PayoutSide::Node
        );
    }

    /// Codex review on #1066: reconciliation counts a recovered payout at
    /// the time LND resolved it.
    #[test]
    fn a_payments_resolution_time_comes_from_lnd() {
        use super::{payment, payment_resolved_at, Payment};
        use fedimint_tonic_lnd::lnrpc::{htlc_attempt::HtlcStatus, HtlcAttempt};
        const S: i64 = 1_000_000_000;
        let htlc = |status: HtlcStatus, resolved_s: i64| HtlcAttempt {
            status: status as i32,
            resolve_time_ns: resolved_s * S,
            ..Default::default()
        };
        let paid = Payment {
            status: payment::PaymentStatus::Succeeded as i32,
            creation_time_ns: 100 * S,
            htlcs: vec![
                htlc(HtlcStatus::Failed, 130),
                htlc(HtlcStatus::Succeeded, 120),
            ],
            ..Default::default()
        };
        assert_eq!(payment_resolved_at(&paid), Some(120), "the settled HTLC");

        let failed = Payment {
            status: payment::PaymentStatus::Failed as i32,
            creation_time_ns: 100 * S,
            htlcs: vec![htlc(HtlcStatus::Failed, 140), htlc(HtlcStatus::Failed, 110)],
            ..Default::default()
        };
        assert_eq!(payment_resolved_at(&failed), Some(140), "the last attempt");

        let no_route = Payment {
            status: payment::PaymentStatus::Failed as i32,
            creation_time_ns: 100 * S,
            ..Default::default()
        };
        assert_eq!(
            payment_resolved_at(&no_route),
            Some(100),
            "no HTLC attempted"
        );

        let in_flight = Payment {
            status: payment::PaymentStatus::InFlight as i32,
            creation_time_ns: 100 * S,
            htlcs: vec![htlc(HtlcStatus::Failed, 110)],
            ..Default::default()
        };
        assert_eq!(payment_resolved_at(&in_flight), None);
        let unrecorded = Payment {
            status: payment::PaymentStatus::Succeeded as i32,
            ..Default::default()
        };
        assert_eq!(payment_resolved_at(&unrecorded), None);
    }

    #[test]
    fn a_payment_record_is_identified_by_lnds_creation_time() {
        use super::{payment_record_created_ns, Payment};

        let record = Payment {
            creation_time_ns: 1_700_000_000_123_456_789,
            payment_index: 7,
            ..Default::default()
        };
        assert_eq!(
            payment_record_created_ns(&record),
            Some(1_700_000_000_123_456_789)
        );
        assert_eq!(payment_record_created_ns(&Payment::default()), None);
    }

    fn init_test_settings() {
        crate::config::init_test_nostr_keys();
        // Defaults set `max_routing_fee = 0.002`.
        let _ = MOSTRO_CONFIG.set(Settings {
            database: Default::default(),
            nostr: crate::config::NostrSettings {
                nsec_privkey: secrecy::SecretString::from(
                    "nsec13as48eum93hkg7plv526r9gjpa0uc52zysqm93pmnkca9e69x6tsdjmdxd",
                ),
                relays: vec![],
            },
            mostro: Default::default(),
            lightning: Default::default(),
            rpc: Default::default(),
            expiration: Some(Default::default()),
            anti_abuse_bond: None,
            cashu: None,
            price: None,
            reputation_import: None,
            payer_history: None,
            health: Default::default(),
            reputation_export: None,
        });
    }

    fn inflight(total: u32, to_destination: u32) -> InflightPayments {
        InflightPayments {
            total,
            to_destination,
            ..Default::default()
        }
    }

    /// Under both ceilings the payout goes straight out: the gate must be
    /// invisible in normal operation, where in-flight payments are a handful
    /// at a time and spread across destinations.
    #[test]
    fn payout_gate_lets_a_payout_through_below_both_caps() {
        assert_eq!(payout_gate_reason(inflight(0, 0), 100, 10), None);
        assert_eq!(payout_gate_reason(inflight(99, 9), 100, 10), None);
    }

    /// The node-wide ceiling catches congestion with no single culprit.
    #[test]
    fn payout_gate_holds_a_payout_at_the_node_wide_cap() {
        assert_eq!(
            payout_gate_reason(inflight(100, 1), 100, 10),
            Some(PayoutGateReason::Total)
        );
        assert_eq!(
            payout_gate_reason(inflight(u32::MAX, 0), 1, 10),
            Some(PayoutGateReason::Total)
        );
    }

    /// The per-destination ceiling is the one that identifies an abusive
    /// payee, and it must fire long before the node-wide total is anywhere
    /// near its own cap — that is the whole reason it exists.
    #[test]
    fn payout_gate_holds_a_destination_sitting_on_unresolved_payments() {
        assert_eq!(
            payout_gate_reason(inflight(10, 10), 100, 10),
            Some(PayoutGateReason::Destination)
        );
        assert_eq!(
            payout_gate_reason(inflight(4_000, 4_000), 100, 10),
            Some(PayoutGateReason::Destination)
        );
    }

    /// When both ceilings are breached the destination is the more
    /// actionable diagnosis, so it must win the report.
    #[test]
    fn payout_gate_reports_the_destination_when_both_caps_are_breached() {
        assert_eq!(
            payout_gate_reason(inflight(500, 50), 100, 10),
            Some(PayoutGateReason::Destination)
        );
    }

    /// `0` is the documented opt-out, and each ceiling opts out on its own.
    #[test]
    fn payout_gate_caps_are_disabled_independently_by_zero() {
        assert_eq!(payout_gate_reason(inflight(u32::MAX, u32::MAX), 0, 0), None);
        // Node-wide off, per-destination still guarding.
        assert_eq!(
            payout_gate_reason(inflight(u32::MAX, 10), 0, 10),
            Some(PayoutGateReason::Destination)
        );
        // Per-destination off, node-wide still guarding.
        assert_eq!(
            payout_gate_reason(inflight(100, u32::MAX), 100, 0),
            Some(PayoutGateReason::Total)
        );
    }

    fn caps(total: u32, per_destination: u32) -> PayoutCaps {
        PayoutCaps {
            total,
            per_destination,
        }
    }

    fn registry() -> Arc<Mutex<PayoutReservations>> {
        Arc::default()
    }

    /// The regression the LND snapshot alone cannot pass: with a cap of one
    /// and nothing in flight at LND, two dispatchers reading the same
    /// snapshot must not both go out. The second is refused by the first's
    /// booking, and only the first's release lets it through.
    #[test]
    fn a_cap_of_one_admits_one_dispatcher_at_a_time_on_the_same_snapshot() {
        let registry = registry();
        let snapshot = inflight(0, 0);

        let first = reserve_in(&registry, snapshot, "02aa", caps(0, 1)).expect("first fits");
        let refused = reserve_in(&registry, snapshot, "02aa", caps(0, 1))
            .expect_err("second must wait behind the booking");
        assert_eq!(refused.1, PayoutGateReason::Destination);
        assert_eq!(refused.0, inflight(1, 1), "the booking is what it counted");

        drop(first);
        reserve_in(&registry, snapshot, "02aa", caps(0, 1)).expect("released slot is free again");
    }

    /// Bookings are per destination: one payee's booked slots do not gate
    /// another payee under the per-destination ceiling.
    #[test]
    fn bookings_gate_their_own_destination_only() {
        let registry = registry();
        let _held = reserve_in(&registry, inflight(0, 0), "02aa", caps(0, 1)).unwrap();

        reserve_in(&registry, inflight(0, 0), "02bb", caps(0, 1))
            .expect("another destination has its own ceiling");
    }

    /// The node-wide ceiling counts every booking, whoever it is for.
    #[test]
    fn bookings_count_toward_the_node_wide_ceiling() {
        let registry = registry();
        let _a = reserve_in(&registry, inflight(0, 0), "02aa", caps(2, 0)).unwrap();
        let _b = reserve_in(&registry, inflight(0, 0), "02bb", caps(2, 0)).unwrap();

        let refused = reserve_in(&registry, inflight(0, 0), "02cc", caps(2, 0)).unwrap_err();
        assert_eq!(refused.1, PayoutGateReason::Total);
    }

    /// What LND already reports and what is booked here add up: a snapshot
    /// one short of the cap plus one booking is the cap.
    #[test]
    fn the_snapshot_and_the_bookings_add_up() {
        let registry = registry();
        let _booked = reserve_in(&registry, inflight(0, 0), "02aa", caps(0, 2)).unwrap();

        let refused = reserve_in(&registry, inflight(1, 1), "02aa", caps(0, 2)).unwrap_err();
        assert_eq!(refused.0, inflight(2, 2));
        assert_eq!(refused.1, PayoutGateReason::Destination);
    }

    /// Releasing never underflows and clears an emptied destination, so a
    /// long-running daemon does not accumulate dead entries.
    #[test]
    fn release_is_exact_and_leaves_no_trace() {
        let registry = registry();
        let booked = reserve_in(&registry, inflight(0, 0), "02aa", caps(0, 1)).unwrap();
        drop(booked);

        let inner = registry.lock().unwrap();
        assert_eq!(inner.total, 0);
        assert!(inner.per_destination.is_empty());
    }

    /// A ceiling with room for a route is passed through untouched: this is
    /// the whole point of the setting, and silently rewriting an operator's
    /// value would make the knob meaningless.
    #[test]
    fn payment_cltv_limit_honours_a_ceiling_that_leaves_room_for_a_route() {
        assert_eq!(payment_cltv_limit_blocks(1008, 432), 1008);
        assert_eq!(payment_cltv_limit_blocks(2016, 144), 2016);
    }

    /// The shipped defaults must clear the floor on their own, or every node
    /// would boot straight into the defer path and run with no ceiling.
    #[test]
    fn payment_cltv_limit_defaults_clear_the_route_floor() {
        let defaults = crate::config::types::LightningSettings::default();
        assert!(
            defaults.payment_cltv_limit
                >= defaults.max_final_cltv_expiry_delta + MIN_ROUTE_CLTV_HEADROOM,
            "default payment_cltv_limit must not need deferring"
        );
        assert_eq!(
            payment_cltv_limit_blocks(
                defaults.payment_cltv_limit,
                defaults.max_final_cltv_expiry_delta
            ),
            defaults.payment_cltv_limit as i32
        );
    }

    /// The default must also fit under a stock LND, whose `--max-cltv-expiry`
    /// is 2016: LND refuses a larger `cltv_limit` outright, so a default above
    /// it would break every payout on an untouched node.
    #[test]
    fn payment_cltv_limit_default_fits_under_a_stock_lnd_maximum() {
        const LND_DEFAULT_MAX_CLTV_EXPIRY: u32 = 2016;
        let defaults = crate::config::types::LightningSettings::default();
        assert!(defaults.payment_cltv_limit <= LND_DEFAULT_MAX_CLTV_EXPIRY);
    }

    /// `0` means "send no ceiling", the documented escape hatch for a node
    /// whose own `--max-cltv-expiry` sits below what Mostro would send.
    #[test]
    fn payment_cltv_limit_zero_defers_to_the_node() {
        assert_eq!(payment_cltv_limit_blocks(0, 144), 0);
        assert_eq!(payment_cltv_limit_blocks(0, u32::MAX), 0);
    }

    /// A ceiling with no room for a route would reject every path an honest
    /// wallet produces. It defers to the node rather than being raised to the
    /// floor: LND rejects a `cltv_limit` above its own `--max-cltv-expiry`
    /// outright, so inventing a replacement could trade "no route" for "every
    /// payout rejected".
    #[test]
    fn payment_cltv_limit_defers_a_ceiling_that_starves_the_route() {
        assert_eq!(payment_cltv_limit_blocks(100, 144), 0);
        // Exactly one block short still defers; exactly at the floor is kept.
        let floor = 144 + MIN_ROUTE_CLTV_HEADROOM;
        assert_eq!(payment_cltv_limit_blocks(floor - 1, 144), 0);
        assert_eq!(payment_cltv_limit_blocks(floor, 144), floor as i32);
    }

    /// `cltv_limit` is an i32 on the wire. An absurd configuration must
    /// saturate, never wrap into a negative — which LND would read as a
    /// ceiling far tighter than the operator asked for.
    #[test]
    fn payment_cltv_limit_saturates_instead_of_wrapping_negative() {
        assert_eq!(payment_cltv_limit_blocks(u32::MAX, 144), i32::MAX);
    }

    /// A final-delta bound too close to `u32::MAX` for the route headroom to
    /// fit above it leaves no ceiling that could bound a route, so it defers
    /// like any other starved ceiling. Computing the floor with saturating
    /// arithmetic would instead pull it back down to a value the configured
    /// ceiling meets, and the guard would pass the one case it cannot serve.
    #[test]
    fn payment_cltv_limit_defers_when_no_ceiling_can_clear_the_final_delta() {
        assert_eq!(payment_cltv_limit_blocks(u32::MAX, u32::MAX), 0);
        // The first bound whose floor no longer fits in a u32.
        let unreachable = u32::MAX - MIN_ROUTE_CLTV_HEADROOM + 1;
        assert_eq!(payment_cltv_limit_blocks(u32::MAX, unreachable), 0);
        // One block lower the floor is exactly `u32::MAX`, which the largest
        // ceiling does meet: the boundary is a real one, not a blanket refusal
        // of large bounds.
        assert_eq!(
            payment_cltv_limit_blocks(u32::MAX, unreachable - 1),
            i32::MAX
        );
    }

    /// The retry that saves an operator whose node caps timelocks lower than
    /// Mostro asks for only fires on LND's own complaint about the ceiling —
    /// never on an unrelated failure, which must surface as the error it is.
    #[test]
    fn cltv_limit_rejection_is_recognised_only_for_the_ceiling() {
        assert!(is_cltv_limit_rejection(
            "cltv limit 1008 should be less than 500"
        ));
        assert!(is_cltv_limit_rejection("CLTV limit exceeds maximum"));
        assert!(!is_cltv_limit_rejection("no route to destination"));
        assert!(!is_cltv_limit_rejection("insufficient local balance"));
        assert!(!is_cltv_limit_rejection(""));
    }

    #[test]
    fn routing_fee_cap_with_the_defaults() {
        init_test_settings();
        // Defaults: `max_routing_fee = 0.002`, `min_routing_fee_sats = 20`.
        // The floor sets the cap up to 10,000 sats, the percentage above.
        // The result is truncated (not rounded up) to LND's `fee_limit_sat`.
        for (amount, cap) in [
            (30, 20),
            (500, 20),
            (1_000, 20), // was 10
            (1_001, 20), // was 2: the cliff
            (3_000, 20),
            (5_000, 20),
            (10_000, 20),
            (10_001, 20), // 20.002 -> 20
            (20_000, 40),
            (100_000, 200),
        ] {
            assert_eq!(routing_fee_cap_sats(amount), cap, "amount {amount}");
        }
    }

    #[test]
    fn routing_fee_cap_never_decreases_with_the_amount() {
        init_test_settings();
        let mut previous = routing_fee_cap_sats(1);
        for amount in 2..=50_000 {
            let cap = routing_fee_cap_sats(amount);
            assert!(
                cap >= previous,
                "cap dropped from {previous} to {cap} at {amount} sats"
            );
            previous = cap;
        }
    }

    #[test]
    fn zero_floor_is_the_plain_percentage() {
        let settings = crate::config::MostroSettings {
            min_routing_fee_sats: 0,
            ..Default::default()
        };
        assert_eq!(routing_fee_cap_for(1_001, &settings), 2); // 2.002 -> 2
        assert_eq!(routing_fee_cap_for(2_001, &settings), 4); // 4.002 -> 4
        assert_eq!(routing_fee_cap_for(100_000, &settings), 200);
        // No hidden floor below 1,000 sats either.
        assert_eq!(routing_fee_cap_for(30, &settings), 0);
    }

    #[test]
    fn retry_caps_with_the_defaults_follow_the_issue_table() {
        // #1163 phase 3: ×1, ×1.5, ×2.25 after NO_ROUTE failures.
        let settings = crate::config::MostroSettings::default();
        for (amount, caps) in [
            (1_000, [20, 30, 45]),
            (3_000, [20, 30, 45]),
            (5_000, [20, 30, 45]),
            (10_000, [20, 30, 45]),
            (20_000, [40, 60, 90]),
            (50_000, [100, 150, 225]),
            (100_000, [200, 300, 450]),
            (500_000, [1_000, 1_500, 2_250]),
            (2_000_000, [4_000, 6_000, 9_000]),
        ] {
            for (attempt, cap) in (1..).zip(caps) {
                assert_eq!(
                    routing_fee_cap_for_attempt(amount, &settings, attempt),
                    cap,
                    "amount {amount}, attempt {attempt}"
                );
            }
        }
    }

    #[test]
    fn the_retry_ceiling_bounds_both_parts_from_a_fourth_attempt() {
        let settings = crate::config::MostroSettings::default();
        // 0.2% × 1.5³ = 0.675%, cut to `max_routing_fee_on_retry` = 0.5%:
        // the factor stops at 0.5 / 0.2 = 2.5.
        assert_eq!(routing_fee_cap_for_attempt(2_000_000, &settings, 4), 10_000);
        // The floor stops there too: 20 × 2.5 = 50, not 20 × 3.375 = 67.
        assert_eq!(routing_fee_cap_for_attempt(1_000, &settings, 4), 50);
        assert_eq!(routing_fee_cap_for_attempt(50_000, &settings, 4), 250);
    }

    #[test]
    fn the_escalated_cap_stops_growing_however_many_attempts() {
        // #1163 review: 10 or 12 attempts used to take the floor to 768 and
        // 1,729 sats. With the defaults a 1,000-sat payout goes
        // 20, 30, 45, 50, 50, … and a 50,000-sat one never passes 0.5%.
        let settings = crate::config::MostroSettings::default();
        let caps: Vec<i64> = (1..=6)
            .map(|attempt| routing_fee_cap_for_attempt(1_000, &settings, attempt))
            .collect();
        assert_eq!(caps, [20, 30, 45, 50, 50, 50]);
        for attempt in [10, 12, 50, u32::MAX] {
            assert_eq!(routing_fee_cap_for_attempt(1_000, &settings, attempt), 50);
            assert_eq!(routing_fee_cap_for_attempt(50_000, &settings, attempt), 250);
        }
    }

    #[test]
    fn a_binding_retry_ceiling_is_applied_exactly() {
        // CodeRabbit review on #1167: amount × 0.0012 × (0.005 / 0.0012) is
        // 49.999… in binary64 and truncated to 49, excluding a 50-sat route.
        let settings = crate::config::MostroSettings {
            max_routing_fee: 0.0012,
            min_routing_fee_sats: 0,
            ..Default::default()
        };
        assert_eq!(routing_fee_cap_for_attempt(10_000, &settings, 5), 50);
        assert_eq!(routing_fee_cap_for_attempt(10_000, &settings, 50), 50);
    }

    #[test]
    fn a_disabled_floor_without_a_percentage_part_stays_zero() {
        // CodeRabbit review on #1167: 0 × an overflowed growth is NaN, and
        // `f64::min` then picked the retry ceiling.
        let settings = crate::config::MostroSettings {
            max_routing_fee: 0.0,
            min_routing_fee_sats: 0,
            routing_fee_retry_multiplier: 3.0,
            ..Default::default()
        };
        for attempt in [1, 600, 700, u32::MAX] {
            assert_eq!(routing_fee_cap_for_attempt(1_000, &settings, attempt), 0);
        }
    }

    #[test]
    fn without_a_percentage_part_the_floor_escalates_up_to_the_retry_ceiling() {
        // `max_routing_fee = 0`: only the floor sets the cap. It grows by the
        // multiplier, bounded by 0.5% of the amount and never below 20.
        let settings = crate::config::MostroSettings {
            max_routing_fee: 0.0,
            ..Default::default()
        };
        let caps: Vec<i64> = (1..=5)
            .map(|attempt| routing_fee_cap_for_attempt(100_000, &settings, attempt))
            .collect();
        assert_eq!(caps, [20, 30, 45, 67, 101]);
        assert_eq!(routing_fee_cap_for_attempt(100_000, &settings, 50), 500);
        // 0.5% of 1,000 sats is 5, below the floor: no escalation.
        assert_eq!(routing_fee_cap_for_attempt(1_000, &settings, 3), 20);
        // Both ceilings at 0: the plain floor on every attempt.
        let flat = crate::config::MostroSettings {
            max_routing_fee: 0.0,
            max_routing_fee_on_retry: 0.0,
            ..Default::default()
        };
        assert_eq!(routing_fee_cap_for_attempt(100_000, &flat, 4), 20);
    }

    #[test]
    fn the_first_attempt_is_the_plain_cap() {
        let settings = crate::config::MostroSettings::default();
        for amount in [1, 999, 1_000, 1_001, 10_001, 123_457, 2_000_000] {
            assert_eq!(
                routing_fee_cap_for_attempt(amount, &settings, 1),
                routing_fee_cap_for(amount, &settings),
                "amount {amount}"
            );
        }
        // An attempt number of 0 is treated as the first attempt.
        assert_eq!(routing_fee_cap_for_attempt(5_000, &settings, 0), 20);
    }

    #[test]
    fn a_multiplier_of_one_keeps_the_first_cap_on_every_attempt() {
        let settings = crate::config::MostroSettings {
            routing_fee_retry_multiplier: 1.0,
            ..Default::default()
        };
        for amount in [1_000, 20_000, 2_000_000] {
            for attempt in 1..=5 {
                assert_eq!(
                    routing_fee_cap_for_attempt(amount, &settings, attempt),
                    routing_fee_cap_for(amount, &settings),
                    "amount {amount}, attempt {attempt}"
                );
            }
        }
    }

    #[test]
    fn a_retry_ceiling_below_the_first_percentage_never_lowers_the_cap() {
        // An operator on `max_routing_fee = 0.01` who never set the retry
        // ceiling: retries must not go below the first attempt, and the
        // floor does not escalate either.
        let settings = crate::config::MostroSettings {
            max_routing_fee: 0.01,
            ..Default::default()
        };
        assert_eq!(routing_fee_cap_for_attempt(100_000, &settings, 1), 1_000);
        assert_eq!(routing_fee_cap_for_attempt(100_000, &settings, 2), 1_000);
        assert_eq!(routing_fee_cap_for_attempt(100_000, &settings, 3), 1_000);
        assert_eq!(routing_fee_cap_for_attempt(1_000, &settings, 3), 20);
    }

    // --- decode_hash32 -----------------------------------------------
    //
    // These guard the CRITICAL fix for #804: a malformed `preimage` /
    // `hash` column must fail *that* operation, never panic the daemon.

    /// Assert the error is the typed hold-invoice error naming `field`,
    /// and that it never echoes the raw value back into logs.
    fn assert_hold_invoice_err(err: MostroError, field: &str, value: &str) {
        match err {
            MostroInternalErr(ServiceError::HoldInvoiceError(msg)) => {
                assert!(
                    msg.contains(field),
                    "error should name the offending column, got: {msg}"
                );
                assert!(
                    !msg.contains(value),
                    "error must not leak the secret value, got: {msg}"
                );
            }
            other => panic!("expected HoldInvoiceError, got {other:?}"),
        }
    }

    #[test]
    fn decodes_valid_32_byte_hex() {
        // Arrange
        let value = "ab".repeat(32);

        // Act
        let bytes = decode_hash32("preimage", &value).expect("valid hex must decode");

        // Assert
        assert_eq!(bytes, vec![0xab; 32]);
    }

    #[test]
    fn accepts_uppercase_hex() {
        // Arrange: LND and some tooling emit uppercase hex; rejecting it
        // would strand otherwise-valid rows.
        let value = "AB".repeat(32);

        // Act
        let bytes = decode_hash32("preimage", &value).expect("uppercase hex must decode");

        // Assert
        assert_eq!(bytes, vec![0xab; 32]);
    }

    #[test]
    fn returns_error_instead_of_panicking_on_non_hex() {
        // Arrange: `bonds` fixtures and hand-edited rows have produced
        // values like this; before #804 they panicked the process.
        let value = "p".repeat(64);

        // Act
        let err = decode_hash32("preimage", &value).expect_err("non-hex must be rejected");

        // Assert
        assert_hold_invoice_err(err, "preimage", &value);
    }

    #[test]
    fn returns_error_on_odd_length_hex() {
        // Arrange: a truncated / partially written column.
        let value = "abc";

        // Act
        let err = decode_hash32("payment hash", value).expect_err("odd length must be rejected");

        // Assert
        assert_hold_invoice_err(err, "payment hash", value);
    }

    #[test]
    fn returns_error_on_empty_string() {
        // Arrange / Act
        let err = decode_hash32("preimage", "").expect_err("empty must be rejected");

        // Assert: empty is valid hex for a zero-length Vec, so it is the
        // length check that has to catch it.
        match err {
            MostroInternalErr(ServiceError::HoldInvoiceError(msg)) => {
                assert!(msg.contains("expected 32 bytes, got 0"), "got: {msg}")
            }
            other => panic!("expected HoldInvoiceError, got {other:?}"),
        }
    }

    #[test]
    fn returns_error_on_wrong_length_hex() {
        // Arrange: well-formed hex, wrong size — LND would reject it
        // anyway, but we want a clear error at the boundary.
        for value in ["00".repeat(31), "00".repeat(33)] {
            // Act
            let err = decode_hash32("preimage", &value).expect_err("wrong length must be rejected");

            // Assert
            assert_hold_invoice_err(err, "preimage", &value);
        }
    }
}

#[cfg(test)]
mod offline_connector_tests {
    //! `fedimint_tonic_lnd::connect` is lazy: it reads the TLS cert and
    //! macaroon files and builds a channel, but never touches the network
    //! until the first RPC. That lets these tests construct a real
    //! `LndConnector` pointed at a dead localhost port and exercise every
    //! RPC method's transport-error path without a live LND node.
    use super::*;
    use crate::config::MOSTRO_CONFIG;
    use fedimint_tonic_lnd::lnrpc::GetInfoResponse;

    fn init_test_settings() {
        crate::config::init_test_nostr_keys();
        let _ = MOSTRO_CONFIG.set(crate::app::context::test_utils::test_settings());
    }

    /// Build a connector whose channel points at a closed localhost port.
    /// Empty cert (rustls_pemfile yields zero certs) and empty macaroon are
    /// both accepted by the lazy connector.
    async fn offline_connector() -> LndConnector {
        let dir = std::env::temp_dir().join(format!("mostro-lnd-offline-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let cert = dir.join("tls.cert");
        let macaroon = dir.join("admin.macaroon");
        std::fs::write(&cert, b"").expect("write cert");
        std::fs::write(&macaroon, b"").expect("write macaroon");
        let client = fedimint_tonic_lnd::connect("https://127.0.0.1:1".to_string(), cert, macaroon)
            .await
            .expect("lazy connect must not touch the network");
        LndConnector { client }
    }

    /// Amount-carrying regtest invoice (500u = 50_000 sats), reused from the
    /// `lightning::invoice` test fixtures.
    const INVOICE_500U: &str = "lnbcrt500u1p3lzwdzpp5t9kgwgwd07y2lrwdscdnkqu4scrcgpm5pt9uwx0rxn5rxawlxlvqdqqcqzpgxqyz5vqsp5a6k7syfxeg8jy63rteywwjla5rrg2pvhedx8ajr2ltm4seydhsqq9qyyssq0n2uwlumsx4d0mtjm8tp7jw3y4da6p6z9gyyjac0d9xugf72lhh4snxpugek6n83geafue9ndgrhuhzk98xcecu2t3z56ut35mkammsqscqp0n";

    #[tokio::test]
    async fn new_fails_without_reachable_files() {
        init_test_settings();
        // Default LightningSettings point at empty paths: the cert read
        // fails before any network activity, so `new` errors cleanly.
        let result = LndConnector::new().await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn create_hold_invoice_surfaces_transport_error() {
        init_test_settings();
        let mut ln = offline_connector().await;
        let res = ln.create_hold_invoice("test hold invoice", 1_000).await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn settle_hold_invoice_surfaces_transport_error() {
        init_test_settings();
        let mut ln = offline_connector().await;
        let preimage = "aa".repeat(32);
        assert!(ln.settle_hold_invoice(&preimage).await.is_err());
    }

    #[tokio::test]
    async fn cancel_hold_invoice_error_carries_grpc_code_prefix() {
        init_test_settings();
        let mut ln = offline_connector().await;
        let hash = "bb".repeat(32);
        let err = ln
            .cancel_hold_invoice(&hash)
            .await
            .expect_err("dead port must error");
        // Bond release parses the stable `code=<Code>` prefix; pin it.
        assert!(
            err.to_string().contains("code="),
            "error must carry the code= prefix, got: {err}"
        );
    }

    #[tokio::test]
    async fn subscribe_invoice_surfaces_transport_error() {
        init_test_settings();
        let mut ln = offline_connector().await;
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        assert!(ln.subscribe_invoice(vec![0u8; 32], tx).await.is_err());
    }

    #[tokio::test]
    async fn get_node_info_surfaces_transport_error() {
        init_test_settings();
        let mut ln = offline_connector().await;
        assert!(ln.get_node_info().await.is_err());
    }

    /// The gate fails open on an unreachable node, so the error has to
    /// surface as an error rather than a silent zero — a zero would read as
    /// "nothing in flight" and wave every payout through.
    #[tokio::test]
    async fn count_inflight_payments_surfaces_transport_error() {
        init_test_settings();
        let mut ln = offline_connector().await;
        assert!(ln.count_inflight_payments("02deadbeef").await.is_err());
    }

    #[tokio::test]
    async fn lookup_payment_status_maps_transport_error() {
        init_test_settings();
        let mut ln = offline_connector().await;
        let err = ln
            .lookup_payment_status(&[0u8; 32])
            .await
            .expect_err("transport failure must be Err, not Ok(None)");
        assert!(err.to_string().contains("code="));
    }

    #[tokio::test]
    async fn check_payment_status_surfaces_transport_error() {
        init_test_settings();
        let mut ln = offline_connector().await;
        assert!(ln.check_payment_status(&[0u8; 32]).await.is_err());
    }

    #[tokio::test]
    async fn send_payment_rejects_wrong_amount_before_paying() {
        init_test_settings();
        let mut ln = offline_connector().await;
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        // Invoice is 50_000 sats; passing 100 must abort with Wrong amount.
        let err = ln
            .send_payment(INVOICE_500U, 100, tx)
            .await
            .expect_err("wrong amount must be rejected");
        assert!(err.to_string().contains("Wrong amount"));
    }

    #[tokio::test]
    async fn send_payment_with_matching_amount_fails_on_transport() {
        init_test_settings();
        let mut ln = offline_connector().await;
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        // Amount matches the invoice, so the failure comes from the dead
        // port at send_payment_v2 time.
        assert!(ln.send_payment(INVOICE_500U, 50_000, tx).await.is_err());
    }

    #[test]
    fn ln_status_maps_get_info_response_fields() {
        let info = GetInfoResponse {
            version: "0.18.0-beta".to_string(),
            identity_pubkey: "02abc".to_string(),
            commit_hash: "deadbeef".to_string(),
            alias: "test-node".to_string(),
            chains: vec![fedimint_tonic_lnd::lnrpc::Chain {
                network: "regtest".to_string(),
                ..Default::default()
            }],
            uris: vec!["02abc@127.0.0.1:9735".to_string()],
            ..Default::default()
        };
        let status = LnStatus::from_get_info_response(info);
        assert_eq!(status.version, "0.18.0-beta");
        assert_eq!(status.node_pubkey, "02abc");
        assert_eq!(status.commit_hash, "deadbeef");
        assert_eq!(status.node_alias, "test-node");
        assert_eq!(status.chains, vec!["bitcoin".to_string()]);
        assert_eq!(status.networks, vec!["regtest".to_string()]);
        assert_eq!(status.uris, vec!["02abc@127.0.0.1:9735".to_string()]);
    }

    #[test]
    fn channel_facts_sum_active_balances_and_find_the_nearest_htlc() {
        use fedimint_tonic_lnd::lnrpc::{Channel, Htlc};
        let htlc = |expiration_height| Htlc {
            expiration_height,
            ..Default::default()
        };
        let channels = vec![
            Channel {
                active: true,
                local_balance: 1_000,
                remote_balance: 200,
                pending_htlcs: vec![htlc(971_806), htlc(971_640)],
                ..Default::default()
            },
            Channel {
                active: false,
                local_balance: 50_000,
                remote_balance: 7,
                pending_htlcs: vec![htlc(971_700)],
                ..Default::default()
            },
            Channel {
                active: true,
                local_balance: 300,
                remote_balance: 4_000,
                ..Default::default()
            },
        ];
        let facts = super::channel_facts_of(&channels);
        // Liquidity counts only active channels; HTLCs count on every channel.
        assert_eq!(facts.outbound_liquidity_sats, 1_300);
        assert_eq!(facts.inbound_liquidity_sats, 4_200);
        assert_eq!(facts.pending_htlcs, 3);
        assert_eq!(facts.nearest_htlc_expiration_height, Some(971_640));
        assert_eq!(
            super::channel_facts_of(&[]).nearest_htlc_expiration_height,
            None
        );
    }
}
