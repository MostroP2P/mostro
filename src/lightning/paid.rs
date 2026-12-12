//! What a successful outgoing payment cost, in one log line.
//!
//! The counterpart of [`super::failure`] for a payment LND reports as
//! `Succeeded`: the amount, the routing fee it paid and the cap it was sent
//! with, so an operator can see how close routes come to the cap. Like the
//! failure line it keeps no invoice, preimage or payee pubkey.

use fedimint_tonic_lnd::lnrpc::Payment;
use std::fmt;

/// Millisatoshis in a satoshi.
const MSAT_PER_SAT: i64 = 1_000;

/// The routing fee LND reports for `payment`, in whole sats, rounded up.
///
/// Read from `fee_msat` rather than `fee_sat`: LND truncates `fee_sat`, so a
/// 1,500 msat fee reads 1 sat and a sub-sat fee reads 0. Rounding up never
/// understates what the node paid, and it stays within the cap, which LND
/// enforces in msat (`fee_msat <= cap × 1000` implies the rounded-up value is
/// `<= cap`). A negative value, which LND never sends, counts as 0.
pub fn paid_fee_sats(payment: &Payment) -> i64 {
    let fee_msat = payment.fee_msat.max(0);
    fee_msat / MSAT_PER_SAT + i64::from(fee_msat % MSAT_PER_SAT != 0)
}

/// A succeeded payment: `amount_sat=… fee_sat=… fee_cap_sat=…`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaymentPaid {
    pub amount_sat: i64,
    pub fee_sat: i64,
    pub fee_cap_sat: i64,
}

impl PaymentPaid {
    /// `fee_cap_sat` is the routing fee limit the payment was sent with
    /// (`routing_fee_cap_sats`); LND does not echo it back.
    pub fn from_payment(payment: &Payment, fee_cap_sat: i64) -> Self {
        Self {
            amount_sat: payment.value_sat,
            fee_sat: paid_fee_sats(payment),
            fee_cap_sat,
        }
    }
}

impl fmt::Display for PaymentPaid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "amount_sat={} fee_sat={} fee_cap_sat={}",
            self.amount_sat, self.fee_sat, self.fee_cap_sat
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payment(value_sat: i64, fee_sat: i64, fee_msat: i64) -> Payment {
        Payment {
            value_sat,
            fee_sat,
            fee_msat,
            payment_request: "lnbc1secretinvoice".to_string(),
            payment_preimage: "ff".repeat(32),
            ..Default::default()
        }
    }

    #[test]
    fn whole_sat_fee_is_reported_as_is() {
        assert_eq!(paid_fee_sats(&payment(5_000, 7, 7_000)), 7);
    }

    #[test]
    fn fractional_fee_rounds_up_where_lnd_truncates() {
        // LND reports fee_sat = 7 for 7,001 msat; the node paid more than 7.
        assert_eq!(paid_fee_sats(&payment(5_000, 7, 7_001)), 8);
        assert_eq!(paid_fee_sats(&payment(5_000, 0, 1)), 1);
    }

    #[test]
    fn free_route_costs_nothing() {
        assert_eq!(paid_fee_sats(&payment(5_000, 0, 0)), 0);
    }

    #[test]
    fn negative_fee_counts_as_zero() {
        assert_eq!(paid_fee_sats(&payment(5_000, 0, -1_000)), 0);
    }

    #[test]
    fn line_names_amount_fee_and_cap_and_nothing_else() {
        let line = PaymentPaid::from_payment(&payment(5_000, 7, 7_000), 20).to_string();
        assert_eq!(line, "amount_sat=5000 fee_sat=7 fee_cap_sat=20");
        assert!(!line.contains("lnbc"), "never the invoice");
        assert!(!line.contains("ffff"), "never the preimage");
    }
}
