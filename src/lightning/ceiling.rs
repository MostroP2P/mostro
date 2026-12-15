//! Whether LND refused the payout timelock ceiling Mostro asked for.

use std::sync::atomic::{AtomicBool, Ordering};

/// What LND last said to a `SendPayment` sent with Mostro's own timelock
/// ceiling (`payment_cltv_limit`, as [`crate::lightning::payment_cltv_limit_blocks`]
/// applies it).
pub struct CeilingRefusal(AtomicBool);

impl CeilingRefusal {
    pub const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// Record whether LND refused the ceiling of a `SendPayment` sent with one.
    pub fn record(&self, refused: bool) {
        self.0.store(refused, Ordering::Relaxed);
    }

    /// The ceiling a payout's `no_route` failure is probed under, given the
    /// one Mostro would send it with.
    pub fn probe_ceiling(&self, ceiling: i32) -> i32 {
        ceiling
    }
}

impl Default for CeilingRefusal {
    fn default() -> Self {
        Self::new()
    }
}

/// The node's [`CeilingRefusal`], kept by `send_payment`.
pub static CLTV_CEILING_REFUSAL: CeilingRefusal = CeilingRefusal::new();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ceiling_lnd_never_refused_is_probed_under() {
        let refusal = CeilingRefusal::new();

        assert_eq!(refusal.probe_ceiling(1_008), 1_008);
    }

    /// CodeRabbit on #1169: once LND refused the ceiling, `send_payment`
    /// sends the payout again with none, under the node's own
    /// `--max-cltv-expiry`. Probing under the configured ceiling would ask
    /// for a looser bound than the payout had, so the probe gets no ceiling
    /// and asks nothing.
    #[test]
    fn a_ceiling_lnd_refused_is_not_probed_under() {
        let refusal = CeilingRefusal::new();

        refusal.record(true);

        assert_eq!(refusal.probe_ceiling(1_008), 0);
    }

    #[test]
    fn a_ceiling_lnd_accepts_again_is_probed_under_again() {
        let refusal = CeilingRefusal::new();
        refusal.record(true);

        refusal.record(false);

        assert_eq!(refusal.probe_ceiling(1_008), 1_008);
    }
}
