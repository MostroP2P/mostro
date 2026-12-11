//! Whether a payee that LND found no route to sits behind a reachable LSP
//! (#1168, "unreachable beyond its LSP").
//!
//! A payout that fails with `no_route` and no HTLC on record says nothing
//! about whose side the gap is on. When the invoice carries route hints,
//! their entry nodes are the payee's LSPs: if our node finds a route for the
//! amount to one of them, it can reach the LSP and the gap is on the payee's
//! last leg. The probe is bounded and runs off the payout's path.

use crate::app::health::stats::HealthStats;
use crate::lightning::failure::PayoutSide;
use crate::lightning::LndConnector;
use lightning_invoice::Bolt11Invoice;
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

/// The entry nodes (first hop) of the invoice's route hints, hex encoded,
/// distinct and at most [`MAX_PROBED_HINTS`]; none when the invoice cannot
/// be decoded.
pub fn route_hint_entries(payment_request: &str) -> Vec<String> {
    let Ok(invoice) = Bolt11Invoice::from_str(payment_request) else {
        return Vec::new();
    };
    let mut entries: Vec<String> = Vec::new();
    for hint in invoice.route_hints() {
        let Some(first) = hint.0.first() else {
            continue;
        };
        let entry = first.src_node_id.to_string();
        if !entries.contains(&entry) {
            entries.push(entry);
        }
        if entries.len() == MAX_PROBED_HINTS {
            break;
        }
    }
    entries
}

/// The one LND capability the probe needs, behind a trait so the probe is
/// testable without a node.
pub trait RouteProbe {
    /// Whether LND finds a route for `amount_sat` to `pubkey` (hex).
    fn has_route<'a>(
        &'a mut self,
        pubkey: &'a str,
        amount_sat: i64,
    ) -> Pin<Box<dyn Future<Output = Result<bool, MostroError>> + Send + 'a>>;
}

/// Whose side a `no_route` failure of a payout of `amount_sat` to
/// `payment_request` is on, within `deadline`: the payee's when LND finds a
/// route to the entry node of one of its route hints, else the node's. No
/// hints, a query that fails and running out of time all leave it on the
/// node's side; a failed query does not stop the next hint from being tried,
/// running out of time does.
pub async fn no_route_side<P: RouteProbe>(
    probe: &mut P,
    payment_request: &str,
    amount_sat: i64,
    deadline: Duration,
) -> PayoutSide {
    let until = Instant::now() + deadline;
    for entry in route_hint_entries(payment_request) {
        let remaining = until.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, probe.has_route(&entry, amount_sat)).await {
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

/// Probe a `no_route` failure of `order_id` recorded at `at` off the
/// payout's path, and move it to the payee's side if its LSP is reachable.
/// The whole probe, connecting to LND included, is bounded by
/// [`PROBE_TIMEOUT`]; an invoice without route hints spawns nothing.
pub fn spawn_no_route_probe(
    stats: HealthStats,
    order_id: Uuid,
    at: i64,
    payment_request: String,
    amount_sat: i64,
) {
    if route_hint_entries(&payment_request).is_empty() {
        return;
    }
    tokio::spawn(async move {
        let started = Instant::now();
        let mut client = match tokio::time::timeout(PROBE_TIMEOUT, LndConnector::new()).await {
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
        let side = no_route_side(&mut client, &payment_request, amount_sat, remaining).await;
        if side == PayoutSide::Payee {
            info!("Order {order_id}: no route to the payee, but its LSP is reachable");
            stats.reclassify_failure(order_id, at, side);
        }
    });
}

impl RouteProbe for LndConnector {
    fn has_route<'a>(
        &'a mut self,
        pubkey: &'a str,
        amount_sat: i64,
    ) -> Pin<Box<dyn Future<Output = Result<bool, MostroError>> + Send + 'a>> {
        Box::pin(async move { self.has_route_to(pubkey, amount_sat).await })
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
        RouteHintHop {
            src_node_id: src,
            short_channel_id: 1,
            fees: RoutingFees {
                base_msat: 0,
                proportional_millionths: 0,
            },
            cltv_expiry_delta: 40,
            htlc_minimum_msat: None,
            htlc_maximum_msat: None,
        }
    }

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
            pubkey: &'a str,
            _amount_sat: i64,
        ) -> Pin<Box<dyn Future<Output = Result<bool, MostroError>> + Send + 'a>> {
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

    #[test]
    fn the_entry_of_each_route_hint_is_its_first_hop() {
        let (lsp, other_lsp, inner) = (node(1), node(2), node(3));
        let request = invoice(&[vec![lsp, inner], vec![other_lsp], vec![lsp]]);

        let entries = route_hint_entries(&request);

        assert_eq!(entries, vec![hex(&lsp), hex(&other_lsp)]);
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

        let side = no_route_side(&mut probe, &request, 10_000, DEADLINE).await;

        assert_eq!(side, PayoutSide::Payee);
    }

    #[tokio::test]
    async fn a_no_route_failure_without_route_hints_counts_against_the_node() {
        let mut probe = StubProbe::reaching(&[node(1)]);

        let side = no_route_side(&mut probe, &invoice(&[]), 10_000, DEADLINE).await;

        assert_eq!(side, PayoutSide::Node);
        assert!(probe.asked.is_empty());
    }

    #[tokio::test]
    async fn a_no_route_failure_with_no_reachable_lsp_counts_against_the_node() {
        let request = invoice(&[vec![node(1)], vec![node(2)]]);
        let mut probe = StubProbe::reaching(&[node(9)]);

        let side = no_route_side(&mut probe, &request, 10_000, DEADLINE).await;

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
            no_route_side(&mut probe, &invoice(&[vec![broken]]), 10_000, DEADLINE).await;
        probe.reachable.push(hex(&lsp));
        let then_reachable = no_route_side(
            &mut probe,
            &invoice(&[vec![broken], vec![lsp]]),
            10_000,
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
            10_000,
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

        let side = no_route_side(&mut probe, &invoice(&hints), 10_000, DEADLINE).await;

        assert_eq!(side, PayoutSide::Node);
        assert_eq!(
            probe.asked,
            vec![hex(&node(1)), hex(&node(2)), hex(&node(3))]
        );
    }
}
