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
    /// one Mostro would send it with: that one, or `0` once LND refused it.
    /// `send_payment` then sent the payout with no ceiling, under the node's
    /// `--max-cltv-expiry`, and with `0` the probe asks nothing, so the
    /// failure stays on the node's side (CodeRabbit on #1169).
    ///
    /// The refusal is the node's, not the payout's: LND refuses the same
    /// ceiling on every send until its `--max-cltv-expiry` or
    /// `payment_cltv_limit` changes, and a send it accepts again clears it.
    pub fn probe_ceiling(&self, ceiling: i32) -> i32 {
        if self.0.load(Ordering::Relaxed) {
            0
        } else {
            ceiling
        }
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
