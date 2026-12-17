/// Development fee configuration constants
/// Minimum development fee percentage (10% of Mostro fee)
pub const MIN_DEV_FEE_PERCENTAGE: f64 = 0.10;

/// Maximum development fee percentage (100% of Mostro fee)
pub const MAX_DEV_FEE_PERCENTAGE: f64 = 1.0;

/// Routing fee cap bounds (#1163), checked at startup. They reject the
/// obvious typos (a percentage written as 0.5 for 0.005, a multiplier of 15
/// for 1.5, a floor with an extra zero or two) and leave room for any
/// realistic configuration, such as `max_routing_fee = 0.01`.
///
/// Highest `max_routing_fee` and `max_routing_fee_on_retry`: 5% of the amount.
pub const MAX_ROUTING_FEE_FRACTION: f64 = 0.05;

/// Highest `min_routing_fee_sats`: 1,000 sats, the whole of a 1,000-sat
/// payout.
pub const MAX_MIN_ROUTING_FEE_SATS: i64 = 1_000;

/// Highest `routing_fee_retry_multiplier`: each no-route failure may at most
/// triple the cap (still bounded by `max_routing_fee_on_retry`).
pub const MAX_ROUTING_FEE_RETRY_MULTIPLIER: f64 = 3.0;

/// LND's default `invoices.holdexpirydelta`: LND auto-cancels an accepted
/// hold invoice this many blocks before its HTLC expires, refunding the
/// seller. `escrow_deadline_margin_blocks` must be above it, or LND refunds
/// the escrow before the deadline guardian acts.
pub const LND_DEFAULT_HOLD_EXPIRY_DELTA: u32 = 12;

/// Blocks the escrow-deadline guardian keeps between its own action and
/// LND's auto-cancel. The guardian ticks every 300 s, so with a single
/// block of headroom LND wins the race about 1 in 5 times; the headroom
/// also gives a solver time to settle a `fiat-sent` trade the guardian
/// escalated to dispute.
pub const MIN_ESCROW_DEADLINE_HEADROOM_BLOCKS: u32 = 6;

/// Smallest `escrow_deadline_margin_blocks` mostrod starts with. It assumes
/// LND's default `holdexpirydelta`; mostrod cannot read the node's real
/// value yet (#1058).
pub const MIN_ESCROW_DEADLINE_MARGIN_BLOCKS: u32 =
    LND_DEFAULT_HOLD_EXPIRY_DELTA + MIN_ESCROW_DEADLINE_HEADROOM_BLOCKS;

/// Blocks a maker bond must still have, on top of `hold_invoice_cltv_delta`,
/// when its order leaves the book (#1084). A take starts a trade whose
/// escrow can stay held for `hold_invoice_cltv_delta` blocks, and the bond
/// has to outlive that trade with room to spare: a maker slash (lost
/// dispute or waiting timeout) settles the bond, which LND refuses once it
/// has auto-canceled the HTLC near its expiry. 144 blocks is ~24 h.
pub const BOND_TRADE_MARGIN_BLOCKS: u32 = 144;

/// Blocks an order may rest in the book on its maker bond when the operator
/// leaves `[anti_abuse_bond] bond_cltv_delta` unset (#1098): 144, ~24 h, the
/// default `expiration_hours`. The default bond CLTV adds it to
/// `hold_invoice_cltv_delta` and [`BOND_TRADE_MARGIN_BLOCKS`].
pub const DEFAULT_BOND_BOOK_BLOCKS: u32 = 144;

/// Ceiling on `[anti_abuse_bond] bond_cltv_delta`. The payer's route adds
/// its own hops' deltas on top of the bond's final CLTV delta, and wallets
/// cap the total timelock they accept: LDK's default is 1008 blocks. 864
/// leaves 144 blocks for the route, so such a payer still finds one.
pub const MAX_BOND_CLTV_DELTA: u32 = 864;

/// Ceiling on `[reputation_import] max_lifetime_seconds` (30 days). The cap
/// keeps a faulty or compromised issuer from minting attestations that live
/// for years, so a value above this (e.g. a digit too many on the 7-day
/// default) stops the load instead of loading silently.
pub const MAX_REPUTATION_LIFETIME_SECONDS: u64 = 30 * 24 * 60 * 60;

/// Official Mostro development Lightning Address.
/// Self-custodial and served from a domain the project controls, so the
/// backend behind it can change without a mostrod release.
pub const DEV_FEE_LIGHTNING_ADDRESS: &str = "dev@pay.mostro.foundation";

/// Nostr event kind for dev fee payment audit events
/// Kind 8383 is in the regular events range (1000-9999) per NIP-01
/// This ensures events are NOT replaceable, maintaining complete audit history
pub const DEV_FEE_AUDIT_EVENT_KIND: u16 = 8383;

/// NIP-40 retention for dev fee audit events (kind 8383), in days.
/// Audit events document fee payments for third-party verification, so they
/// are kept for a full year — not for the much shorter order-expiration
/// window (`max_expiration_days`).
pub const DEV_FEE_AUDIT_EXPIRATION_DAYS: u32 = 365;

/// Nostr event kind for protocol-v2 direct messages (NIP-44 direct transport)
/// Kind 14 carries Mostro protocol messages as signed events with NIP-44
/// encrypted content when `transport = "nip44"` (see docs/TRANSPORT_V2_SPEC.md)
pub const DM_EVENT_KIND: u16 = 14;

/// Nostr event kind for exchange rates (NIP-33 addressable event)
/// Kind 30078 is in the replaceable events range (30000-39999) per NIP-33
/// This allows the same Mostro instance to publish updated rates that replace previous events
pub const NOSTR_EXCHANGE_RATES_EVENT_KIND: u16 = 30078;

/// Filename of the environment file auto-loaded from the settings directory at
/// startup. Shared between the wizard (writes it) and the loader (reads it).
pub const ENV_FILENAME: &str = ".env";

/// Name of the settings file inside the settings directory.
pub const SETTINGS_FILENAME: &str = "settings.toml";

/// Name of the SQLite database inside the settings directory. The loader
/// overrides `database.url` with it unconditionally, so this is the only path
/// the daemon ever opens.
pub const DB_FILENAME: &str = "mostro.db";

/// Environment variable name used to override the Nostr private key from the
/// process environment. Shared between the wizard and the loader.
pub const NSEC_ENV_VAR: &str = "MOSTRO_NSEC_PRIVKEY";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_fee_address_is_self_hosted() {
        // The previous custodial address was suspended by its custodian
        // without notice (#1037); dev fees must go to the self-custodial
        // address on a domain the project controls.
        assert_eq!(DEV_FEE_LIGHTNING_ADDRESS, "dev@pay.mostro.foundation");
    }
}
