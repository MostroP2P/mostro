//! Why an outgoing payment failed, in one log line.
//!
//! LND's `Payment` already says why a payment failed (`failure_reason`) and,
//! per HTLC attempt, which hop returned which BOLT #4 failure. That is what
//! tells an operator a problem on their own node (liquidity, fee cap) from
//! one on the payee's side (an offline wallet, an LSP that cannot forward).
//! Only pubkeys and codes are kept: never the invoice, the preimage or who
//! the payee is in Mostro. The final hop is the payee's own node, so it is
//! printed as `(payee)` and its pubkey is dropped: next to an order id it
//! would tie the order to the buyer's Lightning node.
//!
//! The line ends with a [`FailureClass`]: whether the payee's wallet was
//! offline, LND found no route within the fee cap, or neither (#1163).

use fedimint_tonic_lnd::lnrpc::failure::FailureCode;
use fedimint_tonic_lnd::lnrpc::htlc_attempt::HtlcStatus;
use fedimint_tonic_lnd::lnrpc::{HtlcAttempt, Payment, PaymentFailureReason};
use std::fmt;

/// The failure a failed attempt reported, and where on its route.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AttemptFailure {
    code: String,
    /// Position of the node that returned the failure: 0 is our own node,
    /// `n` is the `n`-th hop of the route.
    hop_index: u32,
    route_hops: usize,
    /// The failing node's pubkey; `None` for our node, the payee (the final
    /// hop), an index past the end of the route, or an unknown source.
    node: Option<String>,
    /// False for `UNREADABLE_FAILURE`: LND could not decrypt the failure, so
    /// it does not know which hop sent it and leaves the index at 0.
    source_known: bool,
}

impl AttemptFailure {
    /// True when the failure came from the final hop of the route, which is
    /// the payee's node.
    fn is_from_payee(&self) -> bool {
        self.source_known
            && self.route_hops > 0
            && usize::try_from(self.hop_index).ok() == Some(self.route_hops)
    }

    /// True when the hop right before the payee (usually the wallet's LSP)
    /// says it cannot forward to the payee: the payee is offline.
    ///
    /// The codes are the BOLT #4 failures a forwarding node returns about its
    /// *outgoing* channel when the peer behind it is gone: `unknown_next_peer`
    /// (no such peer, or not connected) and `channel_disabled` (LND disables a
    /// channel once its peer has been offline for a while). Coming from the
    /// hop before the payee, the channel they are about is the payee's own.
    ///
    /// `temporary_channel_failure` does not count, even from that hop: BOLT #4
    /// also returns it when the channel lacks outbound liquidity or has too
    /// many HTLCs in flight, with the payee online. It falls back to
    /// [`FailureClass::NoRoute`] or [`FailureClass::Other`] like any failure.
    ///
    /// A failure the payee returns itself never counts: whatever it says
    /// (an unknown payment hash, a wrong amount, an MPP timeout), it answered,
    /// so it was reachable. Neither does a route of a single hop: there the
    /// hop before the payee is our own node, whose failure is a local error,
    /// not a report from the payee's LSP.
    fn is_payee_unreachable(&self) -> bool {
        const PAYEE_OFFLINE_CODES: [FailureCode; 2] =
            [FailureCode::UnknownNextPeer, FailureCode::ChannelDisabled];
        self.source_known
            && self.route_hops >= 2
            && usize::try_from(self.hop_index).ok() == Some(self.route_hops - 1)
            && PAYEE_OFFLINE_CODES
                .iter()
                .any(|code| code.as_str_name() == self.code)
    }
}

/// What a failed payment says about whether retrying it can help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    /// The last failed attempt reached the hop before the payee, which could
    /// not forward to it: the payee's wallet is offline. A higher fee cannot
    /// fix it; the buyer opening the wallet can.
    PayeeUnreachable,
    /// LND found no route within the fee cap (`FAILURE_REASON_NO_ROUTE`),
    /// and the payee was not found unreachable.
    NoRoute,
    /// Anything else: a wrong invoice, our own balance, a timeout, …
    Other,
}

impl FailureClass {
    /// The name printed in the failure log line.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PayeeUnreachable => "payee-unreachable",
            Self::NoRoute => "no-route",
            Self::Other => "other",
        }
    }
}

impl std::str::FromStr for FailureClass {
    type Err = String;

    /// Reads back a name written by [`FailureClass::as_str`], as stored in
    /// `orders.last_payout_failure`.
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        [Self::PayeeUnreachable, Self::NoRoute, Self::Other]
            .into_iter()
            .find(|class| class.as_str() == name)
            .ok_or_else(|| format!("unknown payout failure class: {name}"))
    }
}

impl fmt::Display for FailureClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a payment failed, built from LND's terminal `Payment` update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayoutFailure {
    reason: String,
    no_route: bool,
    attempts: usize,
    last_failure: Option<AttemptFailure>,
    amount_sat: i64,
    fee_cap_sat: i64,
}

impl PayoutFailure {
    /// `fee_cap_sat` is the routing fee limit the payment was sent with
    /// (`routing_fee_cap_sats`); LND does not echo it back.
    pub fn from_payment(payment: &Payment, fee_cap_sat: i64) -> Self {
        let reason = PaymentFailureReason::try_from(payment.failure_reason)
            .map(|reason| reason.as_str_name().to_string())
            .unwrap_or_else(|_| format!("UNKNOWN({})", payment.failure_reason));
        Self {
            reason,
            no_route: payment.failure_reason == PaymentFailureReason::FailureReasonNoRoute as i32,
            attempts: payment.htlcs.len(),
            last_failure: payment.htlcs.iter().rev().find_map(attempt_failure),
            amount_sat: payment.value_sat,
            fee_cap_sat,
        }
    }
}

impl PayoutFailure {
    /// Whether the payee was unreachable, LND found no route, or neither.
    /// An unreachable payee wins over the reason: LND reports
    /// `FAILURE_REASON_NO_ROUTE` too once the offline payee's channel has
    /// failed every route it tried.
    pub fn class(&self) -> FailureClass {
        if self
            .last_failure
            .as_ref()
            .is_some_and(AttemptFailure::is_payee_unreachable)
        {
            FailureClass::PayeeUnreachable
        } else if self.no_route {
            FailureClass::NoRoute
        } else {
            FailureClass::Other
        }
    }
}

fn attempt_failure(attempt: &HtlcAttempt) -> Option<AttemptFailure> {
    if attempt.status != HtlcStatus::Failed as i32 {
        return None;
    }
    let failure = attempt.failure.as_ref()?;
    let hops = attempt
        .route
        .as_ref()
        .map(|route| route.hops.as_slice())
        .unwrap_or_default();
    let hop_index = failure.failure_source_index;
    let source_known = failure.code != FailureCode::UnreadableFailure as i32;
    // LND's route lists the hops after our node, so index `n` (n >= 1) is
    // `hops[n - 1]`; index 0 is our node, which has no hop entry. The last
    // hop is the payee: its pubkey is not kept.
    let node = usize::try_from(hop_index)
        .ok()
        .filter(|_| source_known)
        .and_then(|index| index.checked_sub(1))
        .filter(|index| index + 1 < hops.len())
        .and_then(|index| hops.get(index))
        .map(|hop| hop.pub_key.clone());
    let code = FailureCode::try_from(failure.code)
        .map(|code| code.as_str_name().to_string())
        .unwrap_or_else(|_| format!("UNKNOWN({})", failure.code));
    Some(AttemptFailure {
        code,
        hop_index,
        route_hops: hops.len(),
        node,
        source_known,
    })
}

impl fmt::Display for PayoutFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "reason={} attempts={}", self.reason, self.attempts)?;
        match &self.last_failure {
            Some(last) if !last.source_known => write!(
                f,
                " last_failure={} on a route of {} hops (source unknown)",
                last.code, last.route_hops
            )?,
            Some(last) => {
                write!(
                    f,
                    " last_failure={} at hop {} of {} ",
                    last.code, last.hop_index, last.route_hops
                )?;
                match (&last.node, last.hop_index) {
                    (Some(node), _) => write!(f, "(node {node})")?,
                    (None, 0) => write!(f, "(our node)")?,
                    (None, _) if last.is_from_payee() => write!(f, "(payee)")?,
                    (None, _) => write!(f, "(outside the route)")?,
                }
            }
            None if self.attempts == 0 => write!(f, " (no HTLC was sent)")?,
            None => write!(f, " (no attempt reported a failure)")?,
        }
        write!(
            f,
            " amount_sat={} fee_cap_sat={} class={}",
            self.amount_sat,
            self.fee_cap_sat,
            self.class()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fedimint_tonic_lnd::lnrpc::failure::FailureCode;
    use fedimint_tonic_lnd::lnrpc::htlc_attempt::HtlcStatus;
    use fedimint_tonic_lnd::lnrpc::{
        payment, Failure, Hop, HtlcAttempt, Payment, PaymentFailureReason, Route,
    };

    const PEER: &str = "02aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const LSP: &str = "02bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const PAYEE: &str = "03cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    const INVOICE: &str = "lnbc643u1secretinvoice";
    const PREIMAGE: &str = "ffeeddccbbaa";

    /// A route as LND reports it: the hops after our node, ours excluded.
    fn route(pubkeys: &[&str]) -> Route {
        Route {
            hops: pubkeys
                .iter()
                .map(|pub_key| Hop {
                    pub_key: pub_key.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn failed_attempt(pubkeys: &[&str], code: FailureCode, source_index: u32) -> HtlcAttempt {
        HtlcAttempt {
            status: HtlcStatus::Failed as i32,
            route: Some(route(pubkeys)),
            failure: Some(Failure {
                code: code as i32,
                failure_source_index: source_index,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn failed_payment(reason: PaymentFailureReason, htlcs: Vec<HtlcAttempt>) -> Payment {
        Payment {
            payment_hash: "80d4b651".to_string(),
            value_sat: 64_287,
            status: payment::PaymentStatus::Failed as i32,
            failure_reason: reason as i32,
            payment_request: INVOICE.to_string(),
            payment_preimage: PREIMAGE.to_string(),
            htlcs,
            ..Default::default()
        }
    }

    #[test]
    fn a_failure_names_the_reason_the_attempts_and_the_hop_that_failed_last() {
        let payment = failed_payment(
            PaymentFailureReason::FailureReasonError,
            vec![
                failed_attempt(&[PEER, PAYEE], FailureCode::TemporaryChannelFailure, 1),
                failed_attempt(&[PEER, LSP, PAYEE], FailureCode::UnknownNextPeer, 2),
            ],
        );

        let failure = PayoutFailure::from_payment(&payment, 128);

        assert_eq!(
            failure.to_string(),
            format!(
                "reason=FAILURE_REASON_ERROR attempts=2 \
                 last_failure=UNKNOWN_NEXT_PEER at hop 2 of 3 (node {LSP}) \
                 amount_sat=64287 fee_cap_sat=128 class=payee-unreachable"
            )
        );
    }

    #[test]
    fn a_failure_with_no_htlc_attempt_says_none_was_sent() {
        let payment = failed_payment(PaymentFailureReason::FailureReasonNoRoute, vec![]);

        let failure = PayoutFailure::from_payment(&payment, 128);

        assert_eq!(
            failure.to_string(),
            "reason=FAILURE_REASON_NO_ROUTE attempts=0 (no HTLC was sent) \
             amount_sat=64287 fee_cap_sat=128 class=no-route"
        );
    }

    #[test]
    fn a_failure_returned_by_our_own_node_is_named_as_ours() {
        let payment = failed_payment(
            PaymentFailureReason::FailureReasonInsufficientBalance,
            vec![failed_attempt(
                &[PEER, PAYEE],
                FailureCode::TemporaryChannelFailure,
                0,
            )],
        );

        let text = PayoutFailure::from_payment(&payment, 128).to_string();

        assert!(
            text.contains("last_failure=TEMPORARY_CHANNEL_FAILURE at hop 0 of 2 (our node)"),
            "{text}"
        );
    }

    #[test]
    fn an_unreadable_failure_is_not_blamed_on_our_node() {
        // LND leaves `failure_source_index` at 0 when it cannot decrypt the
        // failure, so 0 does not mean our node here.
        let payment = failed_payment(
            PaymentFailureReason::FailureReasonError,
            vec![failed_attempt(
                &[PEER, LSP, PAYEE],
                FailureCode::UnreadableFailure,
                0,
            )],
        );

        let text = PayoutFailure::from_payment(&payment, 128).to_string();

        assert!(!text.contains("our node"), "{text}");
        assert!(
            text.contains("last_failure=UNREADABLE_FAILURE on a route of 3 hops (source unknown)"),
            "{text}"
        );
    }

    #[test]
    fn attempts_without_a_failure_record_are_counted_but_not_described() {
        let in_flight = HtlcAttempt {
            status: HtlcStatus::InFlight as i32,
            route: Some(route(&[PEER, PAYEE])),
            ..Default::default()
        };
        let payment = failed_payment(PaymentFailureReason::FailureReasonTimeout, vec![in_flight]);

        let failure = PayoutFailure::from_payment(&payment, 128);

        assert_eq!(
            failure.to_string(),
            "reason=FAILURE_REASON_TIMEOUT attempts=1 (no attempt reported a failure) \
             amount_sat=64287 fee_cap_sat=128 class=other"
        );
    }

    #[test]
    fn a_failing_hop_outside_the_route_is_reported_without_a_pubkey() {
        let payment = failed_payment(
            PaymentFailureReason::FailureReasonError,
            vec![failed_attempt(
                &[PEER],
                FailureCode::TemporaryChannelFailure,
                5,
            )],
        );

        let text = PayoutFailure::from_payment(&payment, 128).to_string();

        assert!(
            text.contains(
                "last_failure=TEMPORARY_CHANNEL_FAILURE at hop 5 of 1 (outside the route)"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_failure_at_the_final_hop_names_the_payee_without_its_pubkey() {
        // The log line of a buyer payout also carries the order id, so the
        // destination's pubkey would tie an order to the buyer's node.
        let at_payee = failed_payment(
            PaymentFailureReason::FailureReasonIncorrectPaymentDetails,
            vec![failed_attempt(
                &[PEER, LSP, PAYEE],
                FailureCode::IncorrectOrUnknownPaymentDetails,
                3,
            )],
        );
        let at_lsp = failed_payment(
            PaymentFailureReason::FailureReasonError,
            vec![failed_attempt(
                &[PEER, LSP, PAYEE],
                FailureCode::UnknownNextPeer,
                2,
            )],
        );

        let payee_text = PayoutFailure::from_payment(&at_payee, 128).to_string();
        let lsp_text = PayoutFailure::from_payment(&at_lsp, 128).to_string();

        assert!(!payee_text.contains(PAYEE), "{payee_text}");
        assert!(
            payee_text.contains(
                "last_failure=INCORRECT_OR_UNKNOWN_PAYMENT_DETAILS at hop 3 of 3 (payee)"
            ),
            "{payee_text}"
        );
        assert!(
            lsp_text.contains(&format!("at hop 2 of 3 (node {LSP})")),
            "{lsp_text}"
        );
    }

    #[test]
    fn the_failure_never_carries_the_invoice_or_the_preimage() {
        let payment = failed_payment(
            PaymentFailureReason::FailureReasonIncorrectPaymentDetails,
            vec![failed_attempt(
                &[PEER, PAYEE],
                FailureCode::IncorrectOrUnknownPaymentDetails,
                2,
            )],
        );

        let text = PayoutFailure::from_payment(&payment, 128).to_string();

        assert!(!text.contains(INVOICE), "{text}");
        assert!(!text.contains(PREIMAGE), "{text}");
        assert!(!text.contains(PAYEE), "{text}");
        assert!(text.contains("at hop 2 of 2 (payee)"), "{text}");
    }
    // --- classification (#1163 phase 4) ---------------------------------

    fn class_of(reason: PaymentFailureReason, attempt: HtlcAttempt) -> FailureClass {
        PayoutFailure::from_payment(&failed_payment(reason, vec![attempt]), 128).class()
    }

    #[test]
    fn unknown_next_peer_from_the_hop_before_the_payee_is_payee_unreachable() {
        // hop n-1 of n: the LSP says it cannot reach the wallet.
        let class = class_of(
            PaymentFailureReason::FailureReasonError,
            failed_attempt(&[PEER, LSP, PAYEE], FailureCode::UnknownNextPeer, 2),
        );
        assert_eq!(class, FailureClass::PayeeUnreachable);
    }

    #[test]
    fn the_same_failure_from_a_routing_node_is_not_payee_unreachable() {
        // hop 1 of 7: a routing node deep in the route, not the payee's LSP.
        let hops = [PEER, LSP, LSP, LSP, LSP, LSP, PAYEE];
        let class = class_of(
            PaymentFailureReason::FailureReasonNoRoute,
            failed_attempt(&hops, FailureCode::UnknownNextPeer, 1),
        );
        assert_eq!(class, FailureClass::NoRoute);
    }

    #[test]
    fn a_temporary_channel_failure_from_the_hop_before_the_payee_is_not_payee_unreachable() {
        // BOLT #4 also returns it for a lack of liquidity or too many HTLCs on
        // the last channel, with the payee online: the reason decides.
        let no_route = class_of(
            PaymentFailureReason::FailureReasonNoRoute,
            failed_attempt(&[PEER, PAYEE], FailureCode::TemporaryChannelFailure, 1),
        );
        assert_eq!(no_route, FailureClass::NoRoute);
        let other = class_of(
            PaymentFailureReason::FailureReasonError,
            failed_attempt(&[PEER, LSP, PAYEE], FailureCode::TemporaryChannelFailure, 2),
        );
        assert_eq!(other, FailureClass::Other);
    }

    #[test]
    fn a_disabled_channel_to_the_payee_is_payee_unreachable() {
        // LND disables a channel once its peer has been offline for a while.
        let class = class_of(
            PaymentFailureReason::FailureReasonNoRoute,
            failed_attempt(&[PEER, LSP, PAYEE], FailureCode::ChannelDisabled, 2),
        );
        assert_eq!(class, FailureClass::PayeeUnreachable);
    }

    #[test]
    fn a_failure_returned_by_the_payee_itself_is_not_payee_unreachable() {
        // The payee answered, so it is online.
        let class = class_of(
            PaymentFailureReason::FailureReasonIncorrectPaymentDetails,
            failed_attempt(
                &[PEER, LSP, PAYEE],
                FailureCode::IncorrectOrUnknownPaymentDetails,
                3,
            ),
        );
        assert_eq!(class, FailureClass::Other);
    }

    #[test]
    fn our_own_node_failing_on_a_direct_route_is_not_payee_unreachable() {
        // On a one-hop route the hop before the payee is our own node.
        let class = class_of(
            PaymentFailureReason::FailureReasonNoRoute,
            failed_attempt(&[PAYEE], FailureCode::UnknownNextPeer, 0),
        );
        assert_eq!(class, FailureClass::NoRoute);
    }

    #[test]
    fn an_unreadable_failure_is_not_payee_unreachable() {
        let class = class_of(
            PaymentFailureReason::FailureReasonError,
            failed_attempt(&[PEER, PAYEE], FailureCode::UnreadableFailure, 1),
        );
        assert_eq!(class, FailureClass::Other);
    }

    #[test]
    fn no_route_without_any_attempt_is_no_route() {
        let payment = failed_payment(PaymentFailureReason::FailureReasonNoRoute, vec![]);
        assert_eq!(
            PayoutFailure::from_payment(&payment, 128).class(),
            FailureClass::NoRoute
        );
    }

    #[test]
    fn the_class_is_printed_on_the_failure_line() {
        let payment = failed_payment(
            PaymentFailureReason::FailureReasonError,
            vec![failed_attempt(
                &[PEER, LSP, PAYEE],
                FailureCode::UnknownNextPeer,
                2,
            )],
        );
        let text = PayoutFailure::from_payment(&payment, 128).to_string();
        assert!(text.ends_with(" class=payee-unreachable"), "{text}");
        assert!(!text.contains(PAYEE), "{text}");
    }

    #[test]
    fn a_class_round_trips_through_its_name() {
        for class in [
            FailureClass::PayeeUnreachable,
            FailureClass::NoRoute,
            FailureClass::Other,
        ] {
            assert_eq!(class.as_str().parse::<FailureClass>(), Ok(class));
        }
        assert!("no_route".parse::<FailureClass>().is_err());
    }
}
