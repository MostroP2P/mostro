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
//!
//! The same reading tells the health event's `payouts` check whose side a
//! payout is stuck on ([`failure_side`], [`htlc_in_flight`], #1168), so a
//! buyer who cannot receive is not reported as a node that cannot pay.

use fedimint_tonic_lnd::lnrpc::failure::FailureCode;
use fedimint_tonic_lnd::lnrpc::htlc_attempt::HtlcStatus;
use fedimint_tonic_lnd::lnrpc::payment::PaymentStatus;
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

    /// True when the failure came from the payee's node or the hop just
    /// before it, not from our own node (index 0), with one of
    /// [`PAYEE_SIDE_CODES`].
    fn is_payee_side(&self) -> bool {
        let Ok(index) = usize::try_from(self.hop_index) else {
            return false;
        };
        self.source_known
            && index >= 1
            && index <= self.route_hops
            && index + 1 >= self.route_hops
            && PAYEE_SIDE_CODES
                .iter()
                .any(|code| code.as_str_name() == self.code)
    }

    /// True when the hop right before the payee (usually the wallet's LSP)
    /// says it cannot forward to the payee: the payee is offline.
    ///
    /// The one code that counts is `unknown_next_peer`: the BOLT #4 failure a
    /// forwarding node returns when the peer behind its outgoing channel is
    /// unknown or not connected. Coming from the hop before the payee, that
    /// peer is the payee itself.
    ///
    /// Two codes that look similar do not count, even from that hop, because
    /// BOLT #4 also returns them with the payee online. They fall back to
    /// [`FailureClass::NoRoute`] or [`FailureClass::Other`] like any failure:
    /// - `temporary_channel_failure`: also returned when the channel lacks
    ///   outbound liquidity or has too many HTLCs in flight.
    /// - `channel_disabled`: LND disables a channel once its peer has been
    ///   offline for a while, but an operator can also disable one by hand
    ///   (`UpdateChanStatus`), and opening the wallet does not fix that.
    ///
    /// A failure the payee returns itself never counts: whatever it says
    /// (an unknown payment hash, a wrong amount, an MPP timeout), it answered,
    /// so it was reachable. Neither does a route of a single hop: there the
    /// hop before the payee is our own node, whose failure is a local error,
    /// not a report from the payee's LSP.
    fn is_payee_unreachable(&self) -> bool {
        self.source_known
            && self.route_hops >= 2
            && usize::try_from(self.hop_index).ok() == Some(self.route_hops - 1)
            && self.code == FailureCode::UnknownNextPeer.as_str_name()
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

impl fmt::Display for FailureClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The failure codes that, from the payee's node or the hop just before it,
/// mean the payee or its LSP could not or would not take the payment
/// (#1168, protocol `health_event.md`): the payee does not know the
/// invoice, or the LSP has no usable channel to it. One closed list: any
/// other code, wherever it comes from, counts against the node. Codes such
/// as `MPP_TIMEOUT`, `EXPIRY_TOO_SOON`, `INCORRECT_CLTV_EXPIRY`,
/// `FEE_INSUFFICIENT` or `AMOUNT_BELOW_MINIMUM` can be caused by the route
/// our node built, so they are left out on purpose.
pub const PAYEE_SIDE_CODES: [FailureCode; 4] = [
    FailureCode::IncorrectOrUnknownPaymentDetails,
    FailureCode::TemporaryChannelFailure,
    FailureCode::UnknownNextPeer,
    FailureCode::ChannelDisabled,
];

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
            last_failure: latest_failure(payment),
            amount_sat: payment.value_sat,
            fee_cap_sat,
        }
    }
}

/// Whose side a payout's most recent failure is on, for the health event's
/// `payouts` check (#1168).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PayoutSide {
    /// The payee's end: its node or the hop just before it (its LSP).
    Payee,
    /// Everything else, including every case that cannot be told apart.
    Node,
}

/// Whose side the most recent failed HTLC attempt of `payment` is on.
///
/// The payee's side is a failure whose source LND could read, that came
/// from the final hop (the payee's node) or the hop just before it (its LSP
/// or channel peer), never from our own node (index 0), and whose code is
/// one of [`PAYEE_SIDE_CODES`]: over a direct channel to the payee, only
/// the payee itself counts. Everything else is the node's: any other code,
/// an unreadable failure, our node, a middle hop, an index outside the
/// route, a payment with no failed attempt on record (no route, for one;
/// `crate::lightning::reachability` may move a `no_route` to the payee's
/// side afterwards), and `insufficient_balance`, which is the node's
/// liquidity whatever the last hop said. An ambiguous case is never the payee's.
pub fn failure_side(payment: &Payment) -> PayoutSide {
    if payment.failure_reason == PaymentFailureReason::FailureReasonInsufficientBalance as i32 {
        return PayoutSide::Node;
    }
    match latest_failure(payment) {
        Some(last) if last.is_payee_side() => PayoutSide::Payee,
        _ => PayoutSide::Node,
    }
}

/// Whether `payment` is in flight with an HTLC that already left our node:
/// LND reports the payment `IN_FLIGHT` and at least one HTLC attempt
/// `IN_FLIGHT`. Such an HTLC is held downstream, usually by the payee's LSP
/// while it tries to wake a mobile wallet. A payment registered but not
/// attempted yet, or between two attempts, has no HTLC out and is not.
pub fn htlc_in_flight(payment: &Payment) -> bool {
    payment.status == PaymentStatus::InFlight as i32
        && payment
            .htlcs
            .iter()
            .any(|attempt| attempt.status == HtlcStatus::InFlight as i32)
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

/// The failed attempt of `payment` that LND resolved last. LND does not
/// order `htlcs` by resolution, and the parts of a split payment resolve
/// out of order, so the position in the list does not say which failed
/// last; between equal times the later listed wins.
fn latest_failure(payment: &Payment) -> Option<AttemptFailure> {
    payment
        .htlcs
        .iter()
        .filter_map(|attempt| Some((attempt.resolve_time_ns, attempt_failure(attempt)?)))
        .max_by_key(|(resolved_ns, _)| *resolved_ns)
        .map(|(_, failure)| failure)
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

    fn in_flight_payment(htlcs: Vec<HtlcAttempt>) -> Payment {
        Payment {
            status: payment::PaymentStatus::InFlight as i32,
            htlcs,
            ..Default::default()
        }
    }

    fn htlc(status: HtlcStatus) -> HtlcAttempt {
        HtlcAttempt {
            status: status as i32,
            route: Some(route(&[PEER, LSP, PAYEE])),
            ..Default::default()
        }
    }

    fn side_of(reason: PaymentFailureReason, htlcs: Vec<HtlcAttempt>) -> PayoutSide {
        failure_side(&failed_payment(reason, htlcs))
    }

    #[test]
    fn a_failure_at_the_payees_node_is_on_the_payee_side() {
        let side = side_of(
            PaymentFailureReason::FailureReasonIncorrectPaymentDetails,
            vec![failed_attempt(
                &[PEER, LSP, PAYEE],
                FailureCode::IncorrectOrUnknownPaymentDetails,
                3,
            )],
        );

        assert_eq!(side, PayoutSide::Payee);
    }

    #[test]
    fn a_failure_at_the_payees_lsp_is_on_the_payee_side() {
        let side = side_of(
            PaymentFailureReason::FailureReasonError,
            vec![failed_attempt(
                &[PEER, LSP, PAYEE],
                FailureCode::UnknownNextPeer,
                2,
            )],
        );

        assert_eq!(side, PayoutSide::Payee);
    }

    #[test]
    fn a_failure_at_our_own_node_still_counts() {
        let side = side_of(
            PaymentFailureReason::FailureReasonError,
            vec![failed_attempt(
                &[PEER, LSP, PAYEE],
                FailureCode::TemporaryChannelFailure,
                0,
            )],
        );

        assert_eq!(side, PayoutSide::Node);
    }

    #[test]
    fn a_failure_at_a_middle_hop_counts_against_the_node() {
        let side = side_of(
            PaymentFailureReason::FailureReasonError,
            vec![failed_attempt(
                &[PEER, LSP, PAYEE],
                FailureCode::TemporaryChannelFailure,
                1,
            )],
        );

        assert_eq!(side, PayoutSide::Node);
    }

    /// With a direct channel to the payee, the hop before the payee is our
    /// own node, which is never the payee's side.
    #[test]
    fn on_a_direct_channel_only_the_payee_itself_is_the_payee_side() {
        let at_payee = side_of(
            PaymentFailureReason::FailureReasonError,
            vec![failed_attempt(
                &[PAYEE],
                FailureCode::IncorrectOrUnknownPaymentDetails,
                1,
            )],
        );
        let at_us = side_of(
            PaymentFailureReason::FailureReasonError,
            vec![failed_attempt(
                &[PAYEE],
                FailureCode::TemporaryChannelFailure,
                0,
            )],
        );

        assert_eq!(at_payee, PayoutSide::Payee);
        assert_eq!(at_us, PayoutSide::Node);
    }

    #[test]
    fn an_unreadable_failure_counts_against_the_node() {
        // LND leaves the index at 0 for an unreadable failure; even an index
        // that would point at the payee is not trusted without a source.
        for index in [0, 2, 3] {
            let side = side_of(
                PaymentFailureReason::FailureReasonError,
                vec![failed_attempt(
                    &[PEER, LSP, PAYEE],
                    FailureCode::UnreadableFailure,
                    index,
                )],
            );

            assert_eq!(side, PayoutSide::Node, "index {index}");
        }
    }

    #[test]
    fn a_failure_reported_outside_the_route_counts_against_the_node() {
        let side = side_of(
            PaymentFailureReason::FailureReasonError,
            vec![failed_attempt(
                &[PEER, PAYEE],
                FailureCode::TemporaryChannelFailure,
                5,
            )],
        );

        assert_eq!(side, PayoutSide::Node);
    }

    #[test]
    fn a_payment_without_htlc_records_counts_against_the_node() {
        let no_route = side_of(PaymentFailureReason::FailureReasonNoRoute, vec![]);
        let timeout = side_of(
            PaymentFailureReason::FailureReasonTimeout,
            vec![htlc(HtlcStatus::InFlight)],
        );

        assert_eq!(no_route, PayoutSide::Node);
        assert_eq!(timeout, PayoutSide::Node);
    }

    #[test]
    fn running_out_of_balance_is_the_nodes_whatever_the_last_hop_said() {
        let side = side_of(
            PaymentFailureReason::FailureReasonInsufficientBalance,
            vec![failed_attempt(
                &[PEER, LSP, PAYEE],
                FailureCode::IncorrectOrUnknownPaymentDetails,
                3,
            )],
        );

        assert_eq!(side, PayoutSide::Node);
    }

    #[test]
    fn the_most_recent_failed_attempt_decides_the_side() {
        let at_payee = failed_attempt(
            &[PEER, LSP, PAYEE],
            FailureCode::IncorrectOrUnknownPaymentDetails,
            3,
        );
        let in_the_middle =
            failed_attempt(&[PEER, LSP, PAYEE], FailureCode::TemporaryChannelFailure, 1);

        let last_in_the_middle = side_of(
            PaymentFailureReason::FailureReasonError,
            vec![at_payee.clone(), in_the_middle.clone()],
        );
        let last_at_payee = side_of(
            PaymentFailureReason::FailureReasonError,
            vec![in_the_middle, at_payee],
        );

        assert_eq!(last_in_the_middle, PayoutSide::Node);
        assert_eq!(last_at_payee, PayoutSide::Payee);
    }

    /// An attempt that failed at `resolved_ns`.
    fn resolved_at(attempt: HtlcAttempt, resolved_ns: i64) -> HtlcAttempt {
        HtlcAttempt {
            resolve_time_ns: resolved_ns,
            ..attempt
        }
    }

    /// CodeRabbit on #1169: LND does not order `htlcs` by resolution, and
    /// the parts of a split payment resolve out of order, so the attempt
    /// that failed last decides the side, not the last one listed.
    #[test]
    fn the_attempt_that_failed_last_decides_the_side_whatever_its_place() {
        let at_payee = failed_attempt(
            &[PEER, LSP, PAYEE],
            FailureCode::IncorrectOrUnknownPaymentDetails,
            3,
        );
        let in_the_middle =
            failed_attempt(&[PEER, LSP, PAYEE], FailureCode::TemporaryChannelFailure, 1);

        let listed_last_failed_first = side_of(
            PaymentFailureReason::FailureReasonError,
            vec![
                resolved_at(in_the_middle.clone(), 2_000),
                resolved_at(at_payee.clone(), 1_000),
            ],
        );
        let listed_first_failed_last = side_of(
            PaymentFailureReason::FailureReasonError,
            vec![
                resolved_at(at_payee, 2_000),
                resolved_at(in_the_middle, 1_000),
            ],
        );

        assert_eq!(listed_last_failed_first, PayoutSide::Node);
        assert_eq!(listed_first_failed_last, PayoutSide::Payee);
    }

    /// The same for the failure the log line names (#1166).
    #[test]
    fn the_logged_failure_is_the_attempt_that_failed_last() {
        let payment = failed_payment(
            PaymentFailureReason::FailureReasonError,
            vec![
                resolved_at(
                    failed_attempt(&[PEER, PAYEE], FailureCode::TemporaryChannelFailure, 0),
                    2_000,
                ),
                resolved_at(
                    failed_attempt(&[PEER, PAYEE], FailureCode::UnknownNextPeer, 1),
                    1_000,
                ),
            ],
        );

        let text = PayoutFailure::from_payment(&payment, 128).to_string();

        assert!(
            text.contains("last_failure=TEMPORARY_CHANNEL_FAILURE at hop 0 of 2 (our node)"),
            "{text}"
        );
    }

    /// Catrya on #1169: the hop alone does not say whose side a failure is
    /// on. Codes our own route can cause stay the node's even from the
    /// payee or its LSP.
    #[test]
    fn codes_our_route_can_cause_count_against_the_node_at_the_payees_end() {
        for code in [
            FailureCode::MppTimeout,
            FailureCode::ExpiryTooSoon,
            FailureCode::IncorrectCltvExpiry,
            FailureCode::FeeInsufficient,
            FailureCode::AmountBelowMinimum,
            FailureCode::FinalIncorrectCltvExpiry,
            FailureCode::PermanentChannelFailure,
        ] {
            for index in [2, 3] {
                let side = side_of(
                    PaymentFailureReason::FailureReasonError,
                    vec![failed_attempt(&[PEER, LSP, PAYEE], code, index)],
                );

                assert_eq!(side, PayoutSide::Node, "{code:?} at hop {index}");
            }
        }
    }

    /// The closed list, from the payee's node or the hop before it.
    #[test]
    fn the_payee_side_codes_are_the_payees_from_its_end() {
        for code in PAYEE_SIDE_CODES {
            for index in [2, 3] {
                let side = side_of(
                    PaymentFailureReason::FailureReasonError,
                    vec![failed_attempt(&[PEER, LSP, PAYEE], code, index)],
                );

                assert_eq!(side, PayoutSide::Payee, "{code:?} at hop {index}");
            }
            let mid_route = side_of(
                PaymentFailureReason::FailureReasonError,
                vec![failed_attempt(&[PEER, LSP, PAYEE], code, 1)],
            );
            assert_eq!(mid_route, PayoutSide::Node, "{code:?} at hop 1");
        }
    }

    #[test]
    fn a_disabled_channel_to_the_payee_is_on_the_payee_side() {
        let side = side_of(
            PaymentFailureReason::FailureReasonError,
            vec![failed_attempt(
                &[PEER, LSP, PAYEE],
                FailureCode::ChannelDisabled,
                2,
            )],
        );

        assert_eq!(side, PayoutSide::Payee);
    }

    #[test]
    fn a_payout_held_downstream_has_an_htlc_in_flight() {
        let held = in_flight_payment(vec![
            failed_attempt(&[PEER, PAYEE], FailureCode::TemporaryChannelFailure, 1),
            htlc(HtlcStatus::InFlight),
        ]);

        assert!(htlc_in_flight(&held));
    }

    #[test]
    fn a_payout_with_no_htlc_out_is_not_held_downstream() {
        // Registered but not attempted yet, or between two attempts.
        let initiated = in_flight_payment(vec![]);
        let between_attempts = in_flight_payment(vec![failed_attempt(
            &[PEER, PAYEE],
            FailureCode::TemporaryChannelFailure,
            1,
        )]);
        let mut settled = in_flight_payment(vec![htlc(HtlcStatus::Succeeded)]);
        settled.status = payment::PaymentStatus::Succeeded as i32;
        let mut failed_with_stale_htlc = in_flight_payment(vec![htlc(HtlcStatus::InFlight)]);
        failed_with_stale_htlc.status = payment::PaymentStatus::Failed as i32;

        assert!(!htlc_in_flight(&initiated));
        assert!(!htlc_in_flight(&between_attempts));
        assert!(!htlc_in_flight(&settled));
        assert!(!htlc_in_flight(&failed_with_stale_htlc));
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
    fn a_disabled_channel_to_the_payee_is_not_payee_unreachable() {
        // A channel can be disabled by hand with the payee online: the
        // reason decides.
        let no_route = class_of(
            PaymentFailureReason::FailureReasonNoRoute,
            failed_attempt(&[PEER, LSP, PAYEE], FailureCode::ChannelDisabled, 2),
        );
        assert_eq!(no_route, FailureClass::NoRoute);
        let other = class_of(
            PaymentFailureReason::FailureReasonError,
            failed_attempt(&[PEER, LSP, PAYEE], FailureCode::ChannelDisabled, 2),
        );
        assert_eq!(other, FailureClass::Other);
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
}
