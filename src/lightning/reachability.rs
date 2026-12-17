//! Whether a payee that LND found no route to sits behind a reachable LSP
//! (#1168, "unreachable beyond its LSP").
//!
//! A payout that fails with `no_route` before any HTLC was sent says
//! nothing about whose side the gap is on. A route hint of exactly one hop
//! names the payee's LSP: the node whose private channel reaches the payee.
//! If our node finds a route to it under the payout's own constraints (the
//! amount plus the hint's fee, the routing fee cap less that fee, the
//! payout's timelock ceiling less the hint's CLTV delta), it can reach the
//! LSP and the gap is on the payee's last channel. A hint of several hops does not
//! say that (the gap may be anywhere after its entry), so it is ignored.
//! The probe is bounded and runs off the payout's path.

use crate::app::health::stats::{AttemptId, HealthStats};
use crate::lightning::failure::PayoutSide;
use crate::lightning::LndConnector;
use fedimint_tonic_lnd::lnrpc::{Payment, PaymentFailureReason};
use lightning_invoice::{Bolt11Invoice, RouteHintHop};
use mostro_core::error::MostroError;
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use uuid::Uuid;

/// Route hints probed per failure, at most.
pub const MAX_PROBED_HINTS: usize = 3;

/// Bound on one whole probe: connecting to LND and every route query.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether a failed payout is worth the probe: LND gave up with `no_route`
/// before sending any HTLC, and [`crate::lightning::failure::failure_side`]
/// put it on the node's side. A `no_route` that follows HTLC attempts keeps
/// the side those attempts gave it (Codex on #1170).
pub fn probes_no_route(payment: &Payment, side: PayoutSide) -> bool {
    side == PayoutSide::Node
        && payment.failure_reason == PaymentFailureReason::FailureReasonNoRoute as i32
        && payment.htlcs.is_empty()
}

/// The invoice's single-hop route hints, one per LSP and at most
/// [`MAX_PROBED_HINTS`]; none when the invoice cannot be decoded. Hints of
/// more than one hop are left out.
fn single_hop_hints(invoice: &Bolt11Invoice) -> Vec<RouteHintHop> {
    let mut hints: Vec<RouteHintHop> = Vec::new();
    for hint in invoice.route_hints() {
        let [lsp] = hint.0.as_slice() else {
            continue;
        };
        if !hints.iter().any(|kept| kept.src_node_id == lsp.src_node_id) {
            hints.push(lsp.clone());
        }
        if hints.len() == MAX_PROBED_HINTS {
            break;
        }
    }
    hints
}

/// The LSPs of the invoice's single-hop route hints (the hop's node, hex
/// encoded), distinct and at most [`MAX_PROBED_HINTS`]; none when the
/// invoice cannot be decoded. Hints of more than one hop are left out.
pub fn route_hint_entries(payment_request: &str) -> Vec<String> {
    let Ok(invoice) = Bolt11Invoice::from_str(payment_request) else {
        return Vec::new();
    };
    single_hop_hints(&invoice)
        .iter()
        .map(|hint| hint.src_node_id.to_string())
        .collect()
}

/// The constraints the payout itself was sent under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PayoutLimits {
    /// The payout amount, in satoshis.
    pub amount_sat: i64,
    /// The routing fee cap the payout was sent with, in satoshis: escalated
    /// after no-route failures (`buyer_payout_fee_cap` in `app::release`).
    pub fee_cap_sat: i64,
    /// The timelock ceiling of the payout, in blocks
    /// ([`crate::lightning::payment_cltv_limit_blocks`]); `0` leaves it to
    /// the node, as `send_payment` does.
    pub cltv_limit: i32,
}

/// One route query: the payout's leg to one LSP, under the payout's own
/// constraints (Codex on #1170, protocol#97).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeTarget {
    /// The LSP, hex encoded.
    pub lsp: String,
    /// The payout amount plus the fee the LSP charges for its hop.
    pub amount_msat: i64,
    /// The payout's routing fee cap less that fee.
    pub fee_limit_msat: i64,
    /// The invoice's final CLTV delta, what the payee asks for after the
    /// LSP's hop, plus [`SEND_PAYMENT_BLOCK_PADDING`].
    pub final_cltv_delta: i32,
    /// The payout's timelock ceiling less the hint's CLTV delta.
    pub cltv_limit: u32,
}

/// Blocks LND's `SendPayment` adds to the invoice's final CLTV delta before
/// it takes it out of the payout's timelock ceiling (`routing.BlockPadding`
/// in `routing/payment_session.go`). `QueryRoutes` takes out the delta it is
/// given, unpadded, so the probe adds them itself (CodeRabbit on #1169).
pub const SEND_PAYMENT_BLOCK_PADDING: i32 = 3;

/// What to ask LND for the single-hop route hints of `payment_request`, so
/// that a route found to the LSP is one the payout itself could have used
/// up to the LSP. A hint whose fee alone exceeds the fee cap, or whose CLTV
/// delta leaves no room under the timelock ceiling, cannot carry the payout
/// and is left out. The constraints are applied to every hint before any is
/// dropped: an LSP may hint several channels with their own fee and CLTV
/// delta, and one it could not carry the payout over must not hide another
/// it could (Codex on #1170). Hints that ask the same question are asked
/// once, and at most [`MAX_PROBED_HINTS`] questions are asked.
///
/// A payout with no timelock ceiling of its own (`cltv_limit` of 0) went out
/// under the node's `--max-cltv-expiry`, which mostrod cannot read. A query
/// left to that ceiling would not reserve the hint's CLTV delta, so nothing
/// is asked and the failure stays on the node's side (CodeRabbit on #1169).
pub fn probe_targets(payment_request: &str, limits: PayoutLimits) -> Vec<ProbeTarget> {
    if limits.cltv_limit <= 0 {
        return Vec::new();
    }
    let Ok(invoice) = Bolt11Invoice::from_str(payment_request) else {
        return Vec::new();
    };
    let final_cltv_delta = i32::try_from(invoice.min_final_cltv_expiry_delta())
        .unwrap_or(i32::MAX)
        .saturating_add(SEND_PAYMENT_BLOCK_PADDING);
    let mut targets: Vec<ProbeTarget> = Vec::new();
    for hint in invoice.route_hints() {
        let [lsp] = hint.0.as_slice() else {
            continue;
        };
        let Some(target) = probe_target(lsp, limits, final_cltv_delta) else {
            continue;
        };
        if !targets.contains(&target) {
            targets.push(target);
        }
        if targets.len() == MAX_PROBED_HINTS {
            break;
        }
    }
    targets
}

/// The route query for one single-hop hint, or none when the payout could
/// not have used it.
fn probe_target(
    hint: &RouteHintHop,
    limits: PayoutLimits,
    final_cltv_delta: i32,
) -> Option<ProbeTarget> {
    let amount_msat = limits.amount_sat.saturating_mul(1_000);
    // BOLT 7: base fee plus the proportional fee on the amount the LSP
    // forwards.
    let proportional = i64::try_from(
        u128::from(amount_msat.max(0).unsigned_abs())
            * u128::from(hint.fees.proportional_millionths)
            / 1_000_000,
    )
    .ok()?;
    let hint_fee_msat = i64::from(hint.fees.base_msat).checked_add(proportional)?;
    let fee_limit_msat = limits
        .fee_cap_sat
        .saturating_mul(1_000)
        .checked_sub(hint_fee_msat)
        .filter(|left| *left >= 0)?;
    // `probe_targets` asks nothing without a ceiling.
    let left = i64::from(limits.cltv_limit) - i64::from(hint.cltv_expiry_delta);
    if left <= i64::from(final_cltv_delta) {
        return None;
    }
    let cltv_limit = u32::try_from(left).ok()?;
    Some(ProbeTarget {
        lsp: hint.src_node_id.to_string(),
        amount_msat: amount_msat.checked_add(hint_fee_msat)?,
        fee_limit_msat,
        final_cltv_delta,
        cltv_limit,
    })
}

/// The one LND capability the probe needs, behind a trait so the probe is
/// testable without a node.
pub trait RouteProbe {
    /// Whether LND finds a route as `target` asks for.
    fn has_route<'a>(
        &'a mut self,
        target: &'a ProbeTarget,
    ) -> Pin<Box<dyn Future<Output = Result<bool, MostroError>> + Send + 'a>>;
}

/// Whose side a `no_route` failure of a payout to `payment_request`, sent
/// under `limits`, is on, within `deadline`: the payee's when LND finds a
/// route to the LSP of one of its single-hop route hints under the payout's
/// constraints ([`probe_targets`]), else the node's. No hints, a query that
/// fails and running out of time all leave it on the node's side; a failed
/// query does not stop the next hint from being tried, running out of time
/// does.
pub async fn no_route_side<P: RouteProbe>(
    probe: &mut P,
    payment_request: &str,
    limits: PayoutLimits,
    deadline: Duration,
) -> PayoutSide {
    let until = Instant::now() + deadline;
    for target in probe_targets(payment_request, limits) {
        let remaining = until.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, probe.has_route(&target)).await {
            Ok(Ok(true)) => return PayoutSide::Payee,
            Ok(Ok(false)) => {}
            Ok(Err(e)) => warn!("No-route probe: querying a route to a route hint failed: {e}"),
            Err(_) => {
                warn!("No-route probe: the route queries did not finish in time");
                break;
            }
        }
    }
    PayoutSide::Node
}

/// Probe the `no_route` failed `attempt` of `order_id` off the payout's
/// path, and move it to the payee's side if its LSP is reachable. The whole
/// probe, connecting to LND included, is bounded by [`PROBE_TIMEOUT`]; an
/// invoice without single-hop route hints spawns nothing.
pub fn spawn_no_route_probe(
    stats: HealthStats,
    order_id: Uuid,
    attempt: AttemptId,
    payment_request: String,
    limits: PayoutLimits,
) {
    spawn_probe_with(
        stats,
        order_id,
        attempt,
        payment_request,
        limits,
        LndConnector::new,
    );
}

/// [`spawn_no_route_probe`] with the LND connection made by `connect`.
/// Returns the spawned task, if one was.
fn spawn_probe_with<P, C, F>(
    stats: HealthStats,
    order_id: Uuid,
    attempt: AttemptId,
    payment_request: String,
    limits: PayoutLimits,
    connect: C,
) -> Option<tokio::task::JoinHandle<()>>
where
    P: RouteProbe + Send + 'static,
    C: FnOnce() -> F + Send + 'static,
    F: Future<Output = Result<P, MostroError>> + Send,
{
    if route_hint_entries(&payment_request).is_empty() {
        return None;
    }
    Some(tokio::spawn(async move {
        let started = Instant::now();
        let mut client = match tokio::time::timeout(PROBE_TIMEOUT, connect()).await {
            Ok(Ok(client)) => client,
            Ok(Err(e)) => {
                warn!("Order {order_id}: no-route probe could not connect to LND: {e}");
                return;
            }
            Err(_) => {
                warn!("Order {order_id}: no-route probe could not connect to LND in time");
                return;
            }
        };
        let remaining = PROBE_TIMEOUT.saturating_sub(started.elapsed());
        let side = no_route_side(&mut client, &payment_request, limits, remaining).await;
        if side == PayoutSide::Payee {
            info!("Order {order_id}: no route to the payee, but its LSP is reachable");
            stats.reclassify_failure(order_id, attempt, side);
        }
    }))
}

impl RouteProbe for LndConnector {
    fn has_route<'a>(
        &'a mut self,
        target: &'a ProbeTarget,
    ) -> Pin<Box<dyn Future<Output = Result<bool, MostroError>> + Send + 'a>> {
        Box::pin(async move { self.has_route_to(target).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::{sha256, Hash};
    use bitcoin::secp256k1::{PublicKey, Secp256k1, SecretKey};
    use lightning_invoice::{
        Currency, InvoiceBuilder, PaymentSecret, RouteHint, RouteHintHop, RoutingFees,
    };
    use mostro_core::error::{MostroError::MostroInternalErr, ServiceError};

    fn node(byte: u8) -> PublicKey {
        let secp = Secp256k1::new();
        PublicKey::from_secret_key(&secp, &SecretKey::from_slice(&[byte; 32]).unwrap())
    }

    fn hex(key: &PublicKey) -> String {
        key.to_string()
    }

    fn hop(src: PublicKey) -> RouteHintHop {
        hop_with(src, 0, 0, 40)
    }

    fn hop_with(src: PublicKey, base_msat: u32, ppm: u32, cltv_expiry_delta: u16) -> RouteHintHop {
        RouteHintHop {
            src_node_id: src,
            short_channel_id: 1,
            fees: RoutingFees {
                base_msat,
                proportional_millionths: ppm,
            },
            cltv_expiry_delta,
            htlc_minimum_msat: None,
            htlc_maximum_msat: None,
        }
    }

    /// An invoice with one single-hop route hint per hop of `hops`.
    fn invoice_with(hops: Vec<RouteHintHop>) -> String {
        let secp = Secp256k1::new();
        let payee = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let mut builder = InvoiceBuilder::new(Currency::Regtest)
            .description("probe test".into())
            .payment_hash(sha256::Hash::hash(&[0u8; 32]))
            .payment_secret(PaymentSecret([42u8; 32]))
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .amount_milli_satoshis(100_000_000);
        for hop in hops {
            builder = builder.private_route(RouteHint(vec![hop]));
        }
        builder
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &payee))
            .unwrap()
            .to_string()
    }

    /// A payout of 10,000 sat under a 500 sat fee cap and a 1,008 block
    /// timelock ceiling.
    const LIMITS: PayoutLimits = PayoutLimits {
        amount_sat: 10_000,
        fee_cap_sat: 500,
        cltv_limit: 1_008,
    };

    /// An invoice with one route hint per entry of `hints`, each a list of
    /// hop source nodes.
    fn invoice(hints: &[Vec<PublicKey>]) -> String {
        let secp = Secp256k1::new();
        let payee = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let mut builder = InvoiceBuilder::new(Currency::Regtest)
            .description("probe test".into())
            .payment_hash(sha256::Hash::hash(&[0u8; 32]))
            .payment_secret(PaymentSecret([42u8; 32]))
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .amount_milli_satoshis(10_000_000);
        for hint in hints {
            builder = builder.private_route(RouteHint(hint.iter().copied().map(hop).collect()));
        }
        builder
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &payee))
            .unwrap()
            .to_string()
    }

    /// LND as the probe sees it: the listed nodes are reachable, `BROKEN`
    /// errors and `SLOW` never answers in time.
    struct StubProbe {
        reachable: Vec<String>,
        broken: Vec<String>,
        slow: Vec<String>,
        asked: Vec<String>,
    }

    impl StubProbe {
        fn reaching(reachable: &[PublicKey]) -> Self {
            Self {
                reachable: reachable.iter().map(hex).collect(),
                broken: vec![],
                slow: vec![],
                asked: vec![],
            }
        }
    }

    impl RouteProbe for StubProbe {
        fn has_route<'a>(
            &'a mut self,
            target: &'a ProbeTarget,
        ) -> Pin<Box<dyn Future<Output = Result<bool, MostroError>> + Send + 'a>> {
            let pubkey = target.lsp.as_str();
            self.asked.push(pubkey.to_string());
            let reachable = self.reachable.iter().any(|key| key == pubkey);
            let broken = self.broken.iter().any(|key| key == pubkey);
            let slow = self.slow.iter().any(|key| key == pubkey);
            Box::pin(async move {
                if slow {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
                if broken {
                    return Err(MostroInternalErr(ServiceError::LnNodeError(
                        "stub".to_string(),
                    )));
                }
                Ok(reachable)
            })
        }
    }

    const DEADLINE: Duration = Duration::from_secs(5);

    /// Only a single-hop hint names the LSP whose channel reaches the
    /// payee; reaching the entry of a longer hint shows nothing.
    #[test]
    fn only_single_hop_route_hints_are_probed() {
        let (lsp, other_lsp, entry, inner) = (node(1), node(2), node(3), node(4));
        let request = invoice(&[vec![entry, inner], vec![other_lsp], vec![lsp], vec![lsp]]);

        let entries = route_hint_entries(&request);

        assert_eq!(entries, vec![hex(&other_lsp), hex(&lsp)]);
    }

    /// A no-route failure whose only hints have several hops stays the
    /// node's, even when their entry is reachable.
    #[tokio::test]
    async fn a_no_route_failure_behind_a_multi_hop_hint_counts_against_the_node() {
        let (entry, inner) = (node(1), node(2));
        let mut probe = StubProbe::reaching(&[entry, inner]);

        let side = no_route_side(
            &mut probe,
            &invoice(&[vec![entry, inner]]),
            LIMITS,
            DEADLINE,
        )
        .await;

        assert_eq!(side, PayoutSide::Node);
        assert!(probe.asked.is_empty());
    }

    /// Codex on #1170: only a `no_route` with no HTLC ever sent is probed.
    #[test]
    fn only_a_no_route_before_any_htlc_is_probed() {
        use fedimint_tonic_lnd::lnrpc::HtlcAttempt;
        let no_route = |htlcs: Vec<HtlcAttempt>| Payment {
            failure_reason: PaymentFailureReason::FailureReasonNoRoute as i32,
            htlcs,
            ..Default::default()
        };
        let timeout = Payment {
            failure_reason: PaymentFailureReason::FailureReasonTimeout as i32,
            ..Default::default()
        };

        assert!(probes_no_route(&no_route(vec![]), PayoutSide::Node));
        assert!(!probes_no_route(
            &no_route(vec![HtlcAttempt::default()]),
            PayoutSide::Node
        ));
        assert!(!probes_no_route(&no_route(vec![]), PayoutSide::Payee));
        assert!(!probes_no_route(&timeout, PayoutSide::Node));
    }

    /// The spawned probe moves the probed attempt to the payee's side when
    /// an LSP is reachable, and leaves it when none is or LND cannot be
    /// reached.
    #[tokio::test]
    async fn the_spawned_probe_reclassifies_the_attempt_it_probed() {
        let lsp = node(1);
        let request = invoice(&[vec![lsp]]);
        let order = Uuid::from_u128(1);
        // (case, LND reachable, LSP reachable, expected side)
        let cases = [
            ("LSP reachable", true, true, PayoutSide::Payee),
            ("LSP not reachable", true, false, PayoutSide::Node),
            ("no LND", false, true, PayoutSide::Node),
        ];
        for (case, lnd_up, lsp_up, expected) in cases {
            let stats = HealthStats::new();
            let attempt = stats.record_payout_failure(1, order, "no_route", PayoutSide::Node);
            let reachable = if lsp_up { vec![lsp] } else { vec![] };
            let connect = move || async move {
                if lnd_up {
                    Ok(StubProbe::reaching(&reachable))
                } else {
                    Err(MostroInternalErr(ServiceError::LnNodeError(
                        "stub".to_string(),
                    )))
                }
            };

            let task = spawn_probe_with(
                stats.clone(),
                order,
                attempt,
                request.clone(),
                LIMITS,
                connect,
            )
            .expect("a probe for an invoice with a hint");
            task.await.unwrap();

            assert_eq!(stats.last_failure_side(order), Some(expected), "{case}");
        }
    }

    #[tokio::test]
    async fn an_invoice_without_single_hop_hints_spawns_no_probe() {
        let stats = HealthStats::new();
        let attempt =
            stats.record_payout_failure(1, Uuid::from_u128(1), "no_route", PayoutSide::Node);
        let connect = || async { Ok(StubProbe::reaching(&[])) };

        let task = spawn_probe_with(
            stats,
            Uuid::from_u128(1),
            attempt,
            invoice(&[vec![node(1), node(2)]]),
            LIMITS,
            connect,
        );

        assert!(task.is_none());
    }

    /// Codex on #1170, protocol#97: the probe asks for the payout amount
    /// plus the LSP's fee (base and proportional), within the fee cap left
    /// after that fee, the invoice's final CLTV delta plus the block padding
    /// `SendPayment` adds to it, and the payout's timelock ceiling less the
    /// hint's CLTV delta.
    #[test]
    fn the_probe_asks_for_the_payouts_own_constraints() {
        let lsp = node(1);
        let request = invoice_with(vec![hop_with(lsp, 1_000, 500, 40)]);
        let limits = PayoutLimits {
            amount_sat: 100_000,
            fee_cap_sat: 500,
            cltv_limit: 1_008,
        };

        let targets = probe_targets(&request, limits);

        assert_eq!(
            targets,
            vec![ProbeTarget {
                lsp: hex(&lsp),
                // 100,000,000 msat + 1,000 base + 500 ppm of it (50,000).
                amount_msat: 100_051_000,
                fee_limit_msat: 449_000,
                // The invoice's 144 plus LND's 3 blocks of padding.
                final_cltv_delta: 147,
                cltv_limit: 968,
            }]
        );
    }

    /// A hint the payout could not have used is not evidence of anything.
    #[test]
    fn a_hint_beyond_the_payouts_limits_is_not_probed() {
        let (dear, slow, fine) = (node(1), node(2), node(3));
        let request = invoice_with(vec![
            // 600 sat of fee, over the 500 sat cap.
            hop_with(dear, 600_000, 0, 40),
            // 1,008 - 900 leaves 108 blocks, under the 144 the payee asks.
            hop_with(slow, 0, 0, 900),
            hop_with(fine, 0, 0, 40),
        ]);

        let targets = probe_targets(&request, LIMITS);

        let lsps: Vec<String> = targets.into_iter().map(|target| target.lsp).collect();
        assert_eq!(lsps, vec![hex(&fine)]);
    }

    /// Codex on #1170: an LSP may hint several channels with different fees
    /// and CLTV deltas. One it could not carry the payout over must not hide
    /// another it could.
    #[test]
    fn an_unusable_hint_does_not_hide_a_usable_one_from_the_same_lsp() {
        let lsp = node(1);
        let request = invoice_with(vec![
            // 600 sat of fee, over the 500 sat cap.
            hop_with(lsp, 600_000, 0, 40),
            hop_with(lsp, 0, 0, 40),
        ]);

        let targets = probe_targets(&request, LIMITS);

        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].lsp, hex(&lsp));
        assert_eq!(targets[0].fee_limit_msat, 500_000);
    }

    /// Hints of one LSP that ask for different constraints are different
    /// questions; hints that ask for the same ones are one.
    #[test]
    fn hints_of_one_lsp_are_probed_once_per_distinct_constraint() {
        let lsp = node(1);
        let request = invoice_with(vec![
            hop_with(lsp, 0, 0, 40),
            hop_with(lsp, 0, 0, 40),
            hop_with(lsp, 0, 0, 80),
        ]);

        let targets = probe_targets(&request, LIMITS);

        let limits: Vec<u32> = targets.iter().map(|target| target.cltv_limit).collect();
        assert_eq!(limits, vec![968, 928]);
    }

    #[test]
    fn no_more_than_three_probes_are_asked_for() {
        let request = invoice_with((1..=5).map(|n| hop_with(node(n), 0, 0, 40)).collect());

        let targets = probe_targets(&request, LIMITS);

        assert_eq!(targets.len(), MAX_PROBED_HINTS);
    }

    /// CodeRabbit on #1169: `SendPayment` pads the invoice's final CLTV
    /// delta with 3 blocks (`routing.BlockPadding`) before it takes it out
    /// of the ceiling, and `QueryRoutes` does not. A hint that leaves room
    /// for the invoice's delta but not for the padding could not have
    /// carried the payout.
    #[test]
    fn the_probe_leaves_room_for_lnds_block_padding() {
        let (tight, roomy) = (node(1), node(2));
        let request = invoice_with(vec![
            // 1,008 - 862 = 146 blocks: above the 144 the payee asks, under
            // the 147 the payout needs once padded.
            hop_with(tight, 0, 0, 862),
            // 1,008 - 860 = 148 blocks: room for the padded 147.
            hop_with(roomy, 0, 0, 860),
        ]);

        let targets = probe_targets(&request, LIMITS);

        let lsps: Vec<String> = targets.iter().map(|target| target.lsp.clone()).collect();
        assert_eq!(lsps, vec![hex(&roomy)]);
        assert_eq!(targets[0].final_cltv_delta, 147);
        assert_eq!(targets[0].cltv_limit, 148);
    }

    /// CodeRabbit on #1169: with no ceiling of its own, the payout went out
    /// under the node's `--max-cltv-expiry`, which mostrod cannot read. A
    /// query left to that ceiling would not reserve the hint's CLTV delta,
    /// so it could find a route the payout could not use. Nothing is asked,
    /// and the failure stays on the node's side.
    #[test]
    fn without_a_timelock_ceiling_no_probe_is_asked_for() {
        let request = invoice_with(vec![hop_with(node(1), 0, 0, 40)]);
        let limits = PayoutLimits {
            cltv_limit: 0,
            ..LIMITS
        };

        assert!(probe_targets(&request, limits).is_empty());
    }

    #[tokio::test]
    async fn without_a_timelock_ceiling_a_no_route_failure_counts_against_the_node() {
        let lsp = node(1);
        let request = invoice(&[vec![lsp]]);
        let mut probe = StubProbe::reaching(&[lsp]);
        let limits = PayoutLimits {
            cltv_limit: 0,
            ..LIMITS
        };

        let side = no_route_side(&mut probe, &request, limits, Duration::from_secs(1)).await;

        assert_eq!(side, PayoutSide::Node);
    }

    #[test]
    fn no_more_than_three_route_hints_are_kept() {
        let hints: Vec<Vec<PublicKey>> = (1..=5).map(|n| vec![node(n)]).collect();

        let entries = route_hint_entries(&invoice(&hints));

        assert_eq!(entries, vec![hex(&node(1)), hex(&node(2)), hex(&node(3))]);
    }

    #[test]
    fn an_invoice_without_hints_or_unreadable_has_no_entries() {
        assert!(route_hint_entries(&invoice(&[])).is_empty());
        assert!(route_hint_entries("lnbcrt-not-an-invoice").is_empty());
    }

    /// #1168: the node reaches the payee's LSP; the gap is on the payee's
    /// last leg.
    #[tokio::test]
    async fn a_no_route_failure_behind_a_reachable_lsp_is_the_payees() {
        let (unreachable_lsp, lsp) = (node(1), node(2));
        let request = invoice(&[vec![unreachable_lsp], vec![lsp]]);
        let mut probe = StubProbe::reaching(&[lsp]);

        let side = no_route_side(&mut probe, &request, LIMITS, DEADLINE).await;

        assert_eq!(side, PayoutSide::Payee);
    }

    #[tokio::test]
    async fn a_no_route_failure_without_route_hints_counts_against_the_node() {
        let mut probe = StubProbe::reaching(&[node(1)]);

        let side = no_route_side(&mut probe, &invoice(&[]), LIMITS, DEADLINE).await;

        assert_eq!(side, PayoutSide::Node);
        assert!(probe.asked.is_empty());
    }

    #[tokio::test]
    async fn a_no_route_failure_with_no_reachable_lsp_counts_against_the_node() {
        let request = invoice(&[vec![node(1)], vec![node(2)]]);
        let mut probe = StubProbe::reaching(&[node(9)]);

        let side = no_route_side(&mut probe, &request, LIMITS, DEADLINE).await;

        assert_eq!(side, PayoutSide::Node);
        assert_eq!(probe.asked, vec![hex(&node(1)), hex(&node(2))]);
    }

    /// A query that fails says nothing about the LSP; the next hint is
    /// still tried.
    #[tokio::test]
    async fn a_failed_route_query_is_not_a_reachable_lsp() {
        let (broken, lsp) = (node(1), node(2));
        let mut probe = StubProbe::reaching(&[broken]);
        probe.broken.push(hex(&broken));

        let only_broken =
            no_route_side(&mut probe, &invoice(&[vec![broken]]), LIMITS, DEADLINE).await;
        probe.reachable.push(hex(&lsp));
        let then_reachable = no_route_side(
            &mut probe,
            &invoice(&[vec![broken], vec![lsp]]),
            LIMITS,
            DEADLINE,
        )
        .await;

        assert_eq!(only_broken, PayoutSide::Node);
        assert_eq!(then_reachable, PayoutSide::Payee);
    }

    #[tokio::test]
    async fn a_probe_that_runs_out_of_time_counts_against_the_node() {
        let lsp = node(1);
        let mut probe = StubProbe::reaching(&[lsp]);
        probe.slow.push(hex(&lsp));
        let started = std::time::Instant::now();

        let side = no_route_side(
            &mut probe,
            &invoice(&[vec![lsp]]),
            LIMITS,
            Duration::from_millis(100),
        )
        .await;

        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(side, PayoutSide::Node);
    }

    /// The probe is bounded: a fourth hint is never queried, even when it is
    /// the only reachable one.
    #[tokio::test]
    async fn at_most_three_lsps_are_probed() {
        let hints: Vec<Vec<PublicKey>> = (1..=5).map(|n| vec![node(n)]).collect();
        let mut probe = StubProbe::reaching(&[node(4)]);

        let side = no_route_side(&mut probe, &invoice(&hints), LIMITS, DEADLINE).await;

        assert_eq!(side, PayoutSide::Node);
        assert_eq!(
            probe.asked,
            vec![hex(&node(1)), hex(&node(2)), hex(&node(3))]
        );
    }
}
