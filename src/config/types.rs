// File with the types for the configuration settings
// Initialize the types for the configuration settings
use crate::config::constants::{
    DEV_FEE_AUDIT_EVENT_KIND, DEV_FEE_AUDIT_EXPIRATION_DAYS, DM_EVENT_KIND,
};
use crate::config::MOSTRO_CONFIG;
use mostro_core::prelude::*;
use nostr_sdk::prelude::{Keys, PublicKey};
use serde::{Deserialize, Serialize};

/// Scope of the anti-abuse bond enforcement.
///
/// `apply_to` in `[anti_abuse_bond]` selects which trade flow(s) must post a
/// bond. The feature is deliberately scoped so operators can roll it out one
/// side at a time (taker first, maker later) as successive phases land.
#[derive(Debug, Deserialize, Serialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BondApplyTo {
    #[default]
    Take,
    Make,
    Both,
}

impl BondApplyTo {
    /// True when the taker side of a trade must lock a bond.
    pub fn applies_to_taker(self) -> bool {
        matches!(self, BondApplyTo::Take | BondApplyTo::Both)
    }

    /// True when the maker side of a trade must lock a bond.
    pub fn applies_to_maker(self) -> bool {
        matches!(self, BondApplyTo::Make | BondApplyTo::Both)
    }
}

/// Anti-abuse bond configuration (issue #711).
///
/// Opt-in. When `enabled = false` (the default) every code path added by
/// this feature remains inert — existing orders behave exactly as before.
/// See `docs/ANTI_ABUSE_BOND.md` for the full phased rollout.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct AntiAbuseBondSettings {
    /// Master switch. When false, no bond is required and no slashing occurs.
    #[serde(default)]
    pub enabled: bool,
    /// Fraction of the order amount used for the bond (0.01 = 1%). The
    /// actual bond is `max(amount_pct * order_amount_sats, base_amount_sats)`.
    ///
    /// Named `amount_pct` (not `amount_sats`) because the value is a
    /// unitless fraction, not a sat quantity — the latter would conflict
    /// with `Bond::amount_sats`, which *is* an integer sat amount.
    #[serde(default = "default_bond_amount_pct")]
    pub amount_pct: f64,
    /// Floor applied to the bond computation, in satoshis.
    #[serde(default = "default_bond_base_amount")]
    pub base_amount_sats: i64,
    /// Which trade flow(s) require the bond.
    #[serde(default)]
    pub apply_to: BondApplyTo,
    /// Slash the bond when the bonded party lets the waiting-state timeout
    /// actually elapse. A cancellation before the timeout MUST always
    /// release the bond regardless of this flag; see §Phase 4 of the spec.
    ///
    /// Note: there is intentionally no `slash_on_lost_dispute` flag.
    /// Dispute slashes are expressed by the solver per-resolution via the
    /// `BondResolution` payload (see §3 / Phase 2 of the spec).
    #[serde(default)]
    pub slash_on_waiting_timeout: bool,
    /// Fraction of a slashed bond that the node retains. The remainder is
    /// paid out to the winning counterparty. The node share is meant to
    /// fund solver compensation for dispute work; see §15.4 of the spec.
    /// `0.0` = full payout to counterparty (legacy behaviour);
    /// `1.0` = node keeps everything. Used by Phase 3.
    ///
    /// Validated at deserialization: rejected if outside `[0.0, 1.0]`.
    /// Out-of-range values would corrupt the
    /// `node_share_sats = floor(amount_sats * pct)` math (negative
    /// counterparty share, or node retention exceeding the bond), so the
    /// daemon refuses to start rather than silently misbehave.
    #[serde(
        default = "default_slash_node_share_pct",
        deserialize_with = "deserialize_slash_node_share_pct"
    )]
    pub slash_node_share_pct: f64,
    /// How long (seconds) Mostro waits between payout-invoice retries
    /// when asking the winning counterparty for a bolt11. Used by Phase 3.
    #[serde(default = "default_payout_invoice_window_seconds")]
    pub payout_invoice_window_seconds: u64,
    /// Maximum number of `send_payment` retries against an invoice the
    /// counterparty has already submitted before a bond transitions to
    /// `failed`. Independent from how long we wait for the invoice itself
    /// (that is governed by `payout_claim_window_days`). Used by Phase 3.
    #[serde(default = "default_payout_max_retries")]
    pub payout_max_retries: u32,
    /// How many days the winning counterparty has, from the moment the
    /// bond is slashed, to claim their share by submitting a payout
    /// bolt11. If the window elapses without an invoice ever being
    /// received, the bond transitions to `forfeited` and the node retains
    /// the counterparty share too (long-stop forfeiture; see §15.4).
    /// Used by Phase 3.
    #[serde(default = "default_payout_claim_window_days")]
    pub payout_claim_window_days: u32,
    /// How long (seconds) a maker has to pay the maker bond. The bond hold
    /// invoice is created with this expiry, and past it the scheduler
    /// cancels the bond, marks the unpublished order `expired` and tells the
    /// maker (#942). Without it an unpaid maker bond lived as long as LND's
    /// default invoice expiry (24 h) and its order until `expires_at`.
    #[serde(
        default = "default_maker_bond_payment_timeout_seconds",
        deserialize_with = "deserialize_maker_bond_payment_timeout_seconds"
    )]
    pub maker_bond_payment_timeout_seconds: u64,
    /// CLTV delta, in blocks, of the maker and taker bond hold invoices
    /// (#1084). The escrow's `hold_invoice_cltv_delta` is not enough for a
    /// maker bond: it locks before its order is published and stays locked
    /// while the order rests in the book, then through the whole trade that
    /// follows. An order rests in the book for at most
    /// `bond_cltv_delta - hold_invoice_cltv_delta - BOND_TRADE_MARGIN_BLOCKS`
    /// blocks, so its bond can still cover a full trade with margin when it
    /// is taken. Startup fails unless it is above
    /// `hold_invoice_cltv_delta + BOND_TRADE_MARGIN_BLOCKS` and at most
    /// [`MAX_BOND_CLTV_DELTA`](crate::config::constants::MAX_BOND_CLTV_DELTA)
    /// (Lightning mode only). A change applies to bonds created after it;
    /// a locked bond keeps the CLTV it was created with. Unset, it follows
    /// `hold_invoice_cltv_delta` ([`AntiAbuseBondSettings::cltv_delta`]).
    #[serde(default)]
    pub bond_cltv_delta: Option<u32>,
    /// Waive the **maker** bond for small orders, buy or sell (issue #1201).
    /// An order qualifies when its sats notional (for a range order, the
    /// maker's maximum) is strictly below this value. Absent or `0` disables
    /// the exemption, so existing nodes behave exactly as before. Negative
    /// values are rejected.
    #[serde(default, deserialize_with = "deserialize_maker_bond_exempt_below_sats")]
    pub maker_bond_exempt_below_sats: Option<i64>,
    /// Cap, in hours, on how long an order exempted from the maker bond
    /// (#1201) may rest in the book. The order keeps the smallest of this
    /// cap, the node default (`expiration_hours`) and the expiration its
    /// maker asked for. Absent or `0` means no cap. Orders that do pay a
    /// bond are never affected.
    #[serde(default)]
    pub maker_bond_exempt_expiration_hours: Option<u32>,
    /// Waive the **taker** bond for small takes, on buy and sell orders alike
    /// (issue #1201). A take qualifies when the sats it actually takes (for a
    /// range order, the amount the taker asked for, not the maker's maximum)
    /// is strictly below this value. Absent or `0` disables the exemption;
    /// negative values are rejected. A take whose amount cannot be
    /// determined keeps the bond.
    #[serde(default, deserialize_with = "deserialize_taker_bond_exempt_below_sats")]
    pub taker_bond_exempt_below_sats: Option<i64>,
}

impl AntiAbuseBondSettings {
    /// The CLTV delta bond hold invoices are created with: `bond_cltv_delta`
    /// when the operator sets it, otherwise `hold_invoice_cltv_delta` plus
    /// [`BOND_TRADE_MARGIN_BLOCKS`] and [`DEFAULT_BOND_BOOK_BLOCKS`], at most
    /// [`MAX_BOND_CLTV_DELTA`] (#1098). With the shipped
    /// `hold_invoice_cltv_delta = 144` that is 432 blocks ≈ 3 days: an order
    /// rests in the book for up to 144 blocks, and when it is taken its bond
    /// still covers a full trade with margin. A fixed default stopped every
    /// node whose escrow CLTV left it no room. Past 576 the ceiling holds and
    /// the book time shrinks; from 720 no value is valid, which startup
    /// validation reports.
    ///
    /// [`BOND_TRADE_MARGIN_BLOCKS`]: crate::config::constants::BOND_TRADE_MARGIN_BLOCKS
    /// [`DEFAULT_BOND_BOOK_BLOCKS`]: crate::config::constants::DEFAULT_BOND_BOOK_BLOCKS
    /// [`MAX_BOND_CLTV_DELTA`]: crate::config::constants::MAX_BOND_CLTV_DELTA
    pub fn cltv_delta(&self, hold_invoice_cltv_delta: u32) -> u32 {
        use crate::config::constants::{
            BOND_TRADE_MARGIN_BLOCKS, DEFAULT_BOND_BOOK_BLOCKS, MAX_BOND_CLTV_DELTA,
        };
        self.bond_cltv_delta.unwrap_or_else(|| {
            hold_invoice_cltv_delta
                .saturating_add(BOND_TRADE_MARGIN_BLOCKS + DEFAULT_BOND_BOOK_BLOCKS)
                .min(MAX_BOND_CLTV_DELTA)
        })
    }
}

fn default_bond_amount_pct() -> f64 {
    0.01
}

fn default_bond_base_amount() -> i64 {
    1_000
}

fn default_payout_invoice_window_seconds() -> u64 {
    300
}

fn default_maker_bond_payment_timeout_seconds() -> u64 {
    900
}

fn default_payout_max_retries() -> u32 {
    5
}

fn default_slash_node_share_pct() -> f64 {
    0.5
}

/// Validating deserializer for `slash_node_share_pct`. Rejects anything
/// outside `[0.0, 1.0]` (including NaN) with a descriptive serde error
/// so a typo in the operator's `settings.toml` fails fast at startup
/// rather than producing nonsense math at slash time.
fn deserialize_slash_node_share_pct<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let v = f64::deserialize(deserializer)?;
    if !(0.0..=1.0).contains(&v) {
        return Err(D::Error::custom(format!(
            "slash_node_share_pct must be in [0.0, 1.0], got {v}"
        )));
    }
    Ok(v)
}

/// Validating deserializer for `maker_bond_payment_timeout_seconds`.
/// Rejects 0: LND reads an invoice `expiry` of 0 as its 24 h default, the
/// opposite of what was configured, and the deadline job would close a
/// maker's order on its next pass. Any positive value is coherent: LND
/// enforces the expiry itself, so short regtest windows stay possible.
fn deserialize_maker_bond_payment_timeout_seconds<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let v = u64::deserialize(deserializer)?;
    if v == 0 {
        return Err(D::Error::custom(
            "maker_bond_payment_timeout_seconds must be greater than 0",
        ));
    }
    Ok(v)
}

fn deserialize_exempt_threshold<'de, D>(
    deserializer: D,
    field: &str,
) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let v = Option::<i64>::deserialize(deserializer)?;
    if let Some(n) = v {
        if n < 0 {
            return Err(D::Error::custom(format!(
                "{field} must not be negative, got {n}"
            )));
        }
    }
    Ok(v)
}

fn deserialize_maker_bond_exempt_below_sats<'de, D>(
    deserializer: D,
) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_exempt_threshold(deserializer, "maker_bond_exempt_below_sats")
}

fn deserialize_taker_bond_exempt_below_sats<'de, D>(
    deserializer: D,
) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_exempt_threshold(deserializer, "taker_bond_exempt_below_sats")
}

fn default_payout_claim_window_days() -> u32 {
    15
}

impl Default for AntiAbuseBondSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            amount_pct: default_bond_amount_pct(),
            base_amount_sats: default_bond_base_amount(),
            apply_to: BondApplyTo::default(),
            slash_on_waiting_timeout: false,
            slash_node_share_pct: default_slash_node_share_pct(),
            payout_invoice_window_seconds: default_payout_invoice_window_seconds(),
            payout_max_retries: default_payout_max_retries(),
            payout_claim_window_days: default_payout_claim_window_days(),
            maker_bond_payment_timeout_seconds: default_maker_bond_payment_timeout_seconds(),
            bond_cltv_delta: None,
            maker_bond_exempt_below_sats: None,
            maker_bond_exempt_expiration_hours: None,
            taker_bond_exempt_below_sats: None,
        }
    }
}

/// Cashu escrow configuration (Cashu foundation CF-1,
/// `docs/cashu/01-fundamentals.md` §6).
///
/// Opt-in. When the `[cashu]` block is absent or `enabled = false` (the
/// default) every Cashu code path remains inert — the daemon behaves
/// exactly as a Lightning node. Mutually exclusive with
/// `[anti_abuse_bond]` (locked decision §4.5); enforced at startup.
///
/// Unknown keys are rejected. A misspelled key, or the pre-#1046
/// `mint_url`, would otherwise be ignored and leave `mint_urls` empty,
/// silently turning the node into one that accepts any mint.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct CashuSettings {
    /// Master switch. When false, the node runs in Lightning mode.
    #[serde(default)]
    pub enabled: bool,
    /// Mints this node accepts for new orders (issue #1046). The maker
    /// chooses the mint per order; the node publishes the order only if the
    /// mint is in this list. Empty means no restriction: any mint with a
    /// public host is accepted. Every entry must be an `http`/`https` URL;
    /// validated at startup.
    #[serde(default)]
    pub mint_urls: Vec<String>,
    /// Seller-recovery locktime floor, in days (Track A §4B): escrow
    /// tokens must carry `locktime >= now + escrow_locktime_days`. The
    /// seller may set a longer locktime, never a shorter one. Must be
    /// `>= 1`; validated at startup.
    #[serde(default = "default_escrow_locktime_days")]
    pub escrow_locktime_days: u32,
    /// DEVELOPMENT-ONLY override. The post-lock Cashu lifecycle is
    /// incomplete: no release, no cooperative cancellation, no dispute
    /// path (hence no `P_M` signature delivery), and no timeout for
    /// taken-but-unfunded orders. While that holds, the node refuses
    /// `NewOrder`, `TakeBuy`, `TakeSell` (in `accept_event`, before
    /// `check_trade_index`) and `AddCashuEscrow` (in `dispatch_cashu`)
    /// with `CantDo(InvalidAction)` so it cannot accept escrow it has no
    /// protocol-level exit from. Setting this flag to `true`
    /// (together with `enabled = true`) restores that routing for
    /// development and testing only. It is not a production safety
    /// measure and not the buyer's acceptance of risk: a funded token
    /// can otherwise only be pulled back by the seller alone once the
    /// locktime passes. Never enable it with real funds.
    #[serde(default)]
    pub unsafe_allow_incomplete_trades: bool,
}

fn default_escrow_locktime_days() -> u32 {
    15
}

impl Default for CashuSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            mint_urls: Vec::new(),
            escrow_locktime_days: default_escrow_locktime_days(),
            unsafe_allow_incomplete_trades: false,
        }
    }
}

/// One issuer whose reputation attestations this node imports
/// (docs/REPUTATION_PORTABILITY.md §5.3, "Issuer keys and rotation").
///
/// The node identifies the issuer by `name`, never by a key: the name is what
/// it deduplicates imports on, so the issuer can rotate its key — the new key
/// is added to the same entry — without reopening every account to a second
/// import. Never rename an entry.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct ReputationIssuer {
    /// Stable local name of the issuer, e.g. `"lnp2pbot"`, without leading
    /// or trailing spaces.
    pub name: String,
    /// The issuer's signing keys, npub or hex: its current key, and during a
    /// planned rotation the previous one until its attestations expire.
    pub keys: Vec<String>,
}

impl ReputationIssuer {
    /// The entry's keys. Settings loading rejects a key that does not
    /// parse, so none is dropped here.
    pub fn public_keys(&self) -> Vec<PublicKey> {
        self.keys
            .iter()
            .filter_map(|key| PublicKey::parse(key.trim()).ok())
            .collect()
    }
}

/// Reputation import (docs/REPUTATION_PORTABILITY.md, phase 3): which
/// issuers' attestations this node accepts. Opt-in; an absent section or
/// `enabled = false` means the node imports nothing and does not advertise
/// `reputation_import_issuers`.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct ReputationImportSettings {
    /// Master switch.
    #[serde(default)]
    pub enabled: bool,
    /// Longest an attestation may live (`expiration - created_at`), in
    /// seconds. Caps a faulty or compromised issuer. Must be > 0 and at most
    /// `MAX_REPUTATION_LIFETIME_SECONDS` (30 days).
    #[serde(default = "default_reputation_max_lifetime_seconds")]
    pub max_lifetime_seconds: u64,
    /// The trusted issuers. Names are unique, and a key belongs to one entry
    /// only.
    #[serde(default)]
    pub issuers: Vec<ReputationIssuer>,
}

/// 7 days, the lifetime issuers give an attestation.
fn default_reputation_max_lifetime_seconds() -> u64 {
    7 * 24 * 60 * 60
}

impl Default for ReputationImportSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            max_lifetime_seconds: default_reputation_max_lifetime_seconds(),
            issuers: Vec::new(),
        }
    }
}

impl ReputationImportSettings {
    /// The trust-list entry a signing key belongs to.
    pub fn issuer_for(&self, key: &PublicKey) -> Option<&ReputationIssuer> {
        self.issuers
            .iter()
            .find(|issuer| issuer.public_keys().contains(key))
    }

    /// Every trusted key, across all entries, in configuration order.
    pub fn trusted_keys(&self) -> Vec<PublicKey> {
        self.issuers
            .iter()
            .flat_map(ReputationIssuer::public_keys)
            .collect()
    }
}

/// Health monitoring (`[health]`, issue #1063): the health event (kind
/// 38389), how long LND may report `synced_to_chain = false` before it counts
/// as a failure, and whether the daemon then fails closed by entering
/// maintenance on its own. An absent section means the defaults.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct HealthSettings {
    /// Publish the health event (docs/HEALTH.md).
    #[serde(default = "default_health_enabled")]
    pub enabled: bool,
    /// Seconds between two publications of the health event, 30 to 3600.
    /// The event's NIP-40 expiration is three times this.
    #[serde(default = "default_health_interval")]
    pub interval: u64,
    /// Hex or npub pubkey of the operator's watchdog. When set, the detailed
    /// metrics are NIP-44 encrypted to it in the event's `content`; when
    /// empty, `content` is empty and only the public tags are published.
    #[serde(default)]
    pub watchdog_pubkey: String,
    /// Seconds LND may report `synced_to_chain = false` without interruption
    /// before the `lnd_sync` check turns from `warn` to `fail`.
    #[serde(default = "default_lnd_unsynced_fail_after")]
    pub lnd_unsynced_fail_after: u64,
    /// Enter maintenance (reason `lnd_unsynced`) when `lnd_sync` reaches
    /// `fail`, and leave it again once LND has been synced for
    /// `lnd_resynced_clear_after` seconds. Maintenance an operator set is
    /// never lifted.
    #[serde(default = "default_auto_maintenance_on_lnd_unsynced")]
    pub auto_maintenance_on_lnd_unsynced: bool,
    /// Seconds LND must stay synced before automatic maintenance is lifted.
    #[serde(default = "default_lnd_resynced_clear_after")]
    pub lnd_resynced_clear_after: u64,
}

fn default_health_enabled() -> bool {
    true
}

/// Default seconds between health event publications.
pub const DEFAULT_HEALTH_INTERVAL: u64 = 60;
/// Allowed range of `[health].interval`, in seconds (protocol: 30 to 3600).
pub const HEALTH_INTERVAL_RANGE: std::ops::RangeInclusive<u64> = 30..=3600;

fn default_health_interval() -> u64 {
    DEFAULT_HEALTH_INTERVAL
}

fn default_lnd_unsynced_fail_after() -> u64 {
    600
}

fn default_auto_maintenance_on_lnd_unsynced() -> bool {
    true
}

fn default_lnd_resynced_clear_after() -> u64 {
    300
}

impl Default for HealthSettings {
    fn default() -> Self {
        Self {
            enabled: default_health_enabled(),
            interval: default_health_interval(),
            watchdog_pubkey: String::new(),
            lnd_unsynced_fail_after: default_lnd_unsynced_fail_after(),
            auto_maintenance_on_lnd_unsynced: default_auto_maintenance_on_lnd_unsynced(),
            lnd_resynced_clear_after: default_lnd_resynced_clear_after(),
        }
    }
}

/// Reputation export (docs/REPUTATION_PORTABILITY.md, phase 4): this node
/// issues attestations of the reputation its users earned here. Opt-in; an
/// absent section or `enabled = false` means the node issues nothing and
/// does not advertise `reputation_issuer`.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ReputationExportSettings {
    /// Master switch.
    #[serde(default)]
    pub enabled: bool,
    /// Environment variable holding the issuer's secret key (nsec or hex).
    /// A key dedicated to issuance, never the node's own key, so either can
    /// be rotated without the other; read at startup like
    /// `MOSTRO_NSEC_PRIVKEY`, including from `<settings dir>/.env`.
    #[serde(default = "default_reputation_issuer_key_env")]
    pub issuer_key_env: String,
    /// Lifetime of an attestation this node signs, in seconds, 1 to 7 days:
    /// core signs no longer one, and destinations cap it at 7 days by
    /// default.
    #[serde(default = "default_reputation_max_lifetime_seconds")]
    pub lifetime_seconds: u64,
    /// The issuer keys, loaded from `issuer_key_env` at startup. Never read
    /// from or written to `settings.toml`.
    #[serde(skip)]
    pub issuer_keys: Option<Keys>,
}

fn default_reputation_issuer_key_env() -> String {
    "MOSTRO_REPUTATION_ISSUER_SK".to_string()
}

impl Default for ReputationExportSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            issuer_key_env: default_reputation_issuer_key_env(),
            lifetime_seconds: default_reputation_max_lifetime_seconds(),
            issuer_keys: None,
        }
    }
}

impl ReputationExportSettings {
    /// The key this node signs attestations with, once loaded.
    pub fn issuer_key(&self) -> Option<PublicKey> {
        self.issuer_keys.as_ref().map(Keys::public_key)
    }
}

/// The node-wide escrow mode (locked decision §4.1: a node runs in exactly
/// one mode, fixed in `settings.toml` — never per-order).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscrowMode {
    /// LND hold-invoice escrow (the default).
    Lightning,
    /// Cashu NUT-11 2-of-3 escrow.
    Cashu,
}

/// Event expiration configuration settings
#[derive(Debug, Deserialize, Serialize, Default, Clone)]
pub struct ExpirationSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_days: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rating_days: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispute_days: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee_audit_days: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dm_days: Option<u32>,
}

impl ExpirationSettings {
    /// Get expiration days for a specific event kind
    pub fn get_expiration_for_kind(&self, kind: u16) -> Option<u32> {
        match kind {
            NOSTR_ORDER_EVENT_KIND => self.order_days.or(Some(30)), // orders
            NOSTR_RATING_EVENT_KIND => self.rating_days.or(Some(90)), // ratings
            NOSTR_DISPUTE_EVENT_KIND => self.dispute_days.or(Some(90)), // disputes
            DEV_FEE_AUDIT_EVENT_KIND => self.fee_audit_days.or(Some(DEV_FEE_AUDIT_EXPIRATION_DAYS)), // fee audits
            DM_EVENT_KIND => self.dm_days.or(Some(30)), // protocol-v2 direct messages
            _ => None,                                  // unknown kinds don't get expiration
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rating_kind_uses_configured_days() {
        let settings = ExpirationSettings {
            rating_days: Some(30),
            ..Default::default()
        };
        assert_eq!(
            settings.get_expiration_for_kind(NOSTR_RATING_EVENT_KIND),
            Some(30)
        );
    }

    #[test]
    fn rating_kind_falls_back_to_90_when_unconfigured() {
        let settings = ExpirationSettings::default();
        assert_eq!(
            settings.get_expiration_for_kind(NOSTR_RATING_EVENT_KIND),
            Some(90)
        );
    }

    #[test]
    fn fee_audit_kind_falls_back_to_one_year_when_unconfigured() {
        let settings = ExpirationSettings::default();
        assert_eq!(
            settings.get_expiration_for_kind(DEV_FEE_AUDIT_EVENT_KIND),
            Some(DEV_FEE_AUDIT_EXPIRATION_DAYS)
        );
    }

    #[test]
    fn order_kind_falls_back_to_30_when_unconfigured() {
        let settings = ExpirationSettings::default();
        assert_eq!(
            settings.get_expiration_for_kind(NOSTR_ORDER_EVENT_KIND),
            Some(30)
        );
    }

    #[test]
    fn dm_kind_respects_configured_days_and_falls_back_to_30() {
        let settings = ExpirationSettings {
            dm_days: Some(7),
            ..Default::default()
        };
        assert_eq!(settings.get_expiration_for_kind(DM_EVENT_KIND), Some(7));
        let settings = ExpirationSettings::default();
        assert_eq!(settings.get_expiration_for_kind(DM_EVENT_KIND), Some(30));
    }

    /// Minimal `[mostro]` section; tests append a `transport` line to it.
    const MOSTRO_TOML_BASE: &str = r#"
            fee = 0.0
            max_routing_fee = 0.002
            max_order_amount = 1000000
            min_payment_amount = 100
            expiration_hours = 24
            expiration_seconds = 900
            user_rates_sent_interval_seconds = 3600
            max_expiration_days = 15
            publish_relays_interval = 60
            pow = 0
            publish_mostro_info_interval = 300
            bitcoin_price_api_url = "https://api.yadio.io"
            fiat_currencies_accepted = ["USD"]
            max_orders_per_response = 10
            dev_fee_percentage = 0.30
        "#;

    #[test]
    fn transport_defaults_to_nip44() {
        assert_eq!(MostroSettings::default().transport, Transport::Nip44Direct);
        let settings: MostroSettings =
            toml::from_str(MOSTRO_TOML_BASE).expect("valid mostro settings");
        assert_eq!(settings.transport, Transport::Nip44Direct);
    }

    #[test]
    fn transport_nip44_line_is_accepted() {
        // Obsolete but harmless: it describes exactly what the node does.
        let toml = format!("{MOSTRO_TOML_BASE}\ntransport = \"nip44\"\n");
        let settings: MostroSettings = toml::from_str(&toml).expect("valid mostro settings");
        assert_eq!(settings.transport, Transport::Nip44Direct);
    }

    #[test]
    fn transport_gift_wrap_refuses_to_start_with_a_clear_reason() {
        // An operator who chose protocol v1 explicitly must not be moved to
        // v2 behind their back: loading fails, and the error says why and
        // what to do (docs/TRANSPORT_V2_SPEC.md §6 Phase 4).
        let toml = format!("{MOSTRO_TOML_BASE}\ntransport = \"gift-wrap\"\n");
        let err = toml::from_str::<MostroSettings>(&toml)
            .expect_err("gift-wrap must not load")
            .to_string();
        assert!(err.contains("protocol v2 only"), "{err}");
        assert!(err.contains("remove the `transport` line"), "{err}");
        assert!(err.contains("0.18"), "{err}");
    }

    #[test]
    fn transport_unknown_value_is_rejected() {
        let toml = format!("{MOSTRO_TOML_BASE}\ntransport = \"bogus\"\n");
        assert!(toml::from_str::<MostroSettings>(&toml).is_err());
    }

    #[test]
    fn pow_first_contact_defaults_to_base_pow() {
        // Unset ⇒ first-contact gate uses the base `pow`, so a config that
        // predates Phase 2 behaves exactly as before (spec §6 Phase 2).
        let s = MostroSettings {
            pow: 8,
            ..MostroSettings::default()
        };
        assert_eq!(s.pow_first_contact, None);
        assert_eq!(s.effective_pow_first_contact(), 8);
    }

    #[test]
    fn pow_first_contact_override_takes_precedence() {
        let s = MostroSettings {
            pow: 4,
            pow_first_contact: Some(20),
            ..MostroSettings::default()
        };
        assert_eq!(s.effective_pow_first_contact(), 20);
    }

    /// The bound is a security knob (it caps how long an abusive payee can
    /// hold a payout HTLC), so pin both ends of it: low enough to be worth
    /// something, and never below BOLT11's implicit 18 — at which point the
    /// node would reject invoices that simply omit the field.
    #[test]
    fn max_final_cltv_expiry_delta_defaults_to_the_top_of_the_wallet_range() {
        let bound = LightningSettings::default().max_final_cltv_expiry_delta;
        assert_eq!(bound, 144);
        assert!(
            bound >= 18,
            "a bound under BOLT11's implicit 18 rejects invoices that omit \
             the field"
        );
    }

    #[test]
    fn active_pubkeys_refresh_interval_defaults_to_60() {
        assert_eq!(
            MostroSettings::default().active_pubkeys_refresh_interval,
            60
        );
    }

    #[test]
    fn mostro_settings_omitting_phase2_keys_parses() {
        // An existing settings.toml without the Phase 2 keys must still
        // deserialize (both fields are `#[serde(default)]`).
        let toml_str = r#"
fee = 0
max_routing_fee = 0.002
max_order_amount = 1000000
min_payment_amount = 100
expiration_hours = 24
expiration_seconds = 900
user_rates_sent_interval_seconds = 3600
max_expiration_days = 15
publish_relays_interval = 60
pow = 0
publish_mostro_info_interval = 300
fiat_currencies_accepted = ["USD"]
max_orders_per_response = 10
dev_fee_percentage = 0.30
"#;
        let s: MostroSettings = toml::from_str(toml_str).expect("legacy config parses");
        assert_eq!(s.pow_first_contact, None);
        // #1163: a settings.toml written before the routing fee floor
        // existed gets the default floor.
        assert_eq!(s.min_routing_fee_sats, 20);
        assert_eq!(s.routing_fee_retry_multiplier, 1.5);
        assert_eq!(s.max_routing_fee_on_retry, 0.005);
        assert_eq!(s.active_pubkeys_refresh_interval, 60);
        assert_eq!(s.effective_pow_first_contact(), 0);
    }

    #[test]
    fn dispute_kind_falls_back_to_90_when_unconfigured() {
        let settings = ExpirationSettings::default();
        assert_eq!(
            settings.get_expiration_for_kind(NOSTR_DISPUTE_EVENT_KIND),
            Some(90)
        );
    }

    #[test]
    fn unknown_kind_returns_none() {
        let settings = ExpirationSettings::default();
        assert_eq!(settings.get_expiration_for_kind(12345), None);
    }

    #[test]
    fn maker_bond_exemption_is_off_by_default() {
        assert_eq!(
            AntiAbuseBondSettings::default().maker_bond_exempt_below_sats,
            None
        );
        let cfg: AntiAbuseBondSettings = toml::from_str("enabled = true").expect("valid");
        assert_eq!(cfg.maker_bond_exempt_below_sats, None);
    }

    #[test]
    fn maker_bond_exemption_parses_and_rejects_negatives() {
        let cfg: AntiAbuseBondSettings =
            toml::from_str("maker_bond_exempt_below_sats = 9000").expect("valid");
        assert_eq!(cfg.maker_bond_exempt_below_sats, Some(9000));
        let err = toml::from_str::<AntiAbuseBondSettings>("maker_bond_exempt_below_sats = -1")
            .expect_err("negative must not load")
            .to_string();
        assert!(err.contains("must not be negative"), "{err}");
    }
}

// / Implement the TryFrom trait for each of the structs in Settings
// / This allows you to convert from Settings to each of the structs directly.
macro_rules! impl_try_from_settings {
    ($($ty:ty => $field:ident),*) => {
        $(
            impl TryFrom<super::Settings> for $ty {
                type Error = mostro_core::error::MostroError;

                fn try_from(_: super::Settings) -> Result<Self, Self::Error> {
                    Ok(MOSTRO_CONFIG.get().unwrap().$field.clone())
                }
            }
        )*
    };
}
/// Database configuration settings
#[derive(Debug, Deserialize, Serialize, Default, Clone)]
pub struct DatabaseSettings {
    /// Database connection URL (e.g., "postgres://user:pass@localhost/dbname")  
    pub url: String,
}
/// Lightning configuration settings
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct LightningSettings {
    /// LND certificate file path
    pub lnd_cert_file: String,
    /// LND macaroon file path
    pub lnd_macaroon_file: String,
    /// LND gRPC host
    pub lnd_grpc_host: String,
    /// Invoice expiration window in seconds
    pub invoice_expiration_window: u32,
    /// Hold invoice CLTV delta
    pub hold_invoice_cltv_delta: u32,
    /// Seconds a taker has to pay the taker bond hold invoice: it is that
    /// invoice's `expiry` (#990), so it must be positive. It does not
    /// bound the trade's hold invoice; `MostroSettings::expiration_seconds`
    /// does.
    #[serde(deserialize_with = "deserialize_hold_invoice_expiration_window")]
    pub hold_invoice_expiration_window: u32,
    /// Number of payment attempts
    pub payment_attempts: u32,
    /// Payment retries interval in seconds
    pub payment_retries_interval: u32,
    /// Upper bound, in blocks, on the `min_final_cltv_expiry_delta` of a
    /// user-supplied payout invoice
    #[serde(default = "default_max_final_cltv_expiry_delta")]
    pub max_final_cltv_expiry_delta: u32,
    /// Safety margin, in blocks, before the hold invoice's CLTV horizon at
    /// which the daemon cancels/escalates trades whose escrow is about to
    /// be auto-refunded by LND. Must exceed the node's
    /// `invoices.holdexpirydelta` (LND default:
    /// [`LND_DEFAULT_HOLD_EXPIRY_DELTA`](crate::config::constants::LND_DEFAULT_HOLD_EXPIRY_DELTA))
    /// with room to spare. Startup fails unless it is at least
    /// [`MIN_ESCROW_DEADLINE_MARGIN_BLOCKS`](crate::config::constants::MIN_ESCROW_DEADLINE_MARGIN_BLOCKS)
    /// and below `hold_invoice_cltv_delta` (Lightning mode only).
    #[serde(default = "default_escrow_deadline_margin_blocks")]
    pub escrow_deadline_margin_blocks: u32,
    /// Ceiling on how many payments the node may have in flight before a new
    /// payout waits its turn instead of adding another unresolved HTLC. A
    /// payee that never settles pins the sats, the routing liquidity behind
    /// them and an HTLC slot until the CLTV expires, and the sender cannot
    /// cancel a locked-in HTLC — so without a ceiling, cheap repeat trades
    /// can exhaust the node's slots. `0` disables the gate.
    #[serde(default = "default_max_inflight_payouts")]
    pub max_inflight_payouts: u32,
    /// Same ceiling, applied per payout destination, and the sharper of the
    /// two: holding an HTLC requires controlling the node that receives it,
    /// so the HTLCs an abusive payee refuses to settle all share a
    /// destination pubkey. A handful of unresolved payments to one pubkey is
    /// already abnormal, and capping there prices the attack in funded
    /// channels — one more destination node per this many held HTLCs. `0`
    /// disables this arm of the gate.
    #[serde(default = "default_max_inflight_payouts_per_destination")]
    pub max_inflight_payouts_per_destination: u32,
    /// Upper bound, in blocks, on the *total* timelock of a payout route
    /// (`SendPaymentRequest.cltv_limit`).
    /// [`max_final_cltv_expiry_delta`](Self::max_final_cltv_expiry_delta)
    /// bounds only the payee's own hop; this bounds the whole path, which is
    /// what the node's channel is actually locked for when a hop force-closes
    /// and the HTLC has to resolve on-chain.
    ///
    /// Omitted from `settings.toml`, it takes the 1008-block default below.
    /// Set to `0` to send no ceiling at all and let the node apply its own
    /// `--max-cltv-expiry` (2016 blocks by default).
    ///
    /// Must not exceed that node setting: LND refuses a larger `cltv_limit`
    /// outright rather than clamping it. An operator who lowered
    /// `--max-cltv-expiry` below this value needs to lower this one to match,
    /// or set `0`; until then every payout falls back to a retry without the
    /// ceiling and logs an error.
    #[serde(default = "default_payment_cltv_limit")]
    pub payment_cltv_limit: u32,
    /// Disaster-recovery override for the boot node-identity guard. By
    /// default the daemon refuses to start against a Lightning node whose
    /// identity pubkey differs from the one it last ran with while escrow
    /// is still open on the old node (hold invoices cannot move between
    /// nodes). `true` turns that refusal into a warning and knowingly
    /// leaves the affected rows unresolved. See
    /// docs/MAINTENANCE_MODE_LN_MIGRATION.md §3.6 / §5.1.
    #[serde(default)]
    pub allow_node_change: bool,
}

/// ~1 day of blocks, and the top of the range real wallets ask for (18 to
/// 144). A payee cannot settle the payout HTLC and simply sit on it: the
/// delta it puts on its own invoice *is* the window it can hold the sats,
/// and the node cannot cancel an HTLC once it is locked in (see
/// `lightning::LND_PAYMENT_ROUTE_TIMEOUT_SECS`). Every block of headroom
/// above what wallets actually use is a block of routing liquidity an
/// abusive payee can pin for free, so the bound sits exactly at the top of
/// the observed range rather than above it.
///
/// This is a ceiling, not a target: raise it only if a legitimate wallet is
/// rejected, and never to 0 — the check is `delta > bound`, and BOLT11
/// substitutes 18 when the invoice omits the field, so a 0 bound rejects
/// every invoice.
fn default_max_final_cltv_expiry_delta() -> u32 {
    144
}

/// Half of LND's own `--max-cltv-expiry` default (2016), so it fits under a
/// stock node without adjustment. A payout route never legitimately needs a
/// week of timelock: the longest plausible path is a handful of hops of 144
/// blocks each on top of the invoice's final delta, which
/// [`MIN_ROUTE_CLTV_HEADROOM`](crate::lightning::MIN_ROUTE_CLTV_HEADROOM)
/// already covers with room to spare. Halving the ceiling halves the
/// worst-case on-chain resolution window without narrowing pathfinding to
/// the point of failing honest payouts.
fn default_payment_cltv_limit() -> u32 {
    1008
}

/// Far above what healthy operation reaches — a payout normally resolves in
/// seconds, so in-flight payments are a handful at a time — and far below the
/// 483 HTLCs a single channel can hold, so the gate stays invisible in normal
/// use and only bites when payouts are genuinely piling up unresolved.
fn default_max_inflight_payouts() -> u32 {
    100
}

/// Low enough that an abusive payee is caught long before the node-wide cap
/// would notice, high enough to absorb the one benign way payouts pile up on
/// a single pubkey: several buyers cashing out at once to the same custodial
/// wallet, which shares one node. Those settle in seconds, so ten
/// *simultaneously unresolved* payments to one destination already means that
/// destination is not settling.
fn default_max_inflight_payouts_per_destination() -> u32 {
    10
}

/// 24 blocks ≈ 4 hours at the nominal 10 min/block: LND's default
/// `holdexpirydelta`
/// ([`LND_DEFAULT_HOLD_EXPIRY_DELTA`](crate::config::constants::LND_DEFAULT_HOLD_EXPIRY_DELTA))
/// plus 12 blocks of slack for block-time variance, the guardian job's tick
/// and the solver of a disputed trade, twice the minimum headroom.
fn default_escrow_deadline_margin_blocks() -> u32 {
    24
}

/// Validating deserializer for `hold_invoice_expiration_window`.
/// Rejects 0: the taker bond hold invoice is created with this window as
/// its `expiry` (#990), and LND reads an `expiry` of 0 as its 24 h
/// default, the opposite of what was configured.
fn deserialize_hold_invoice_expiration_window<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let v = u32::deserialize(deserializer)?;
    if v == 0 {
        return Err(D::Error::custom(
            "hold_invoice_expiration_window must be greater than 0",
        ));
    }
    Ok(v)
}

// Hand-written so `max_final_cltv_expiry_delta` defaults to the real bound
// instead of `0`, which would reject every invoice.
impl Default for LightningSettings {
    fn default() -> Self {
        Self {
            lnd_cert_file: String::new(),
            lnd_macaroon_file: String::new(),
            lnd_grpc_host: String::new(),
            invoice_expiration_window: 0,
            hold_invoice_cltv_delta: 0,
            hold_invoice_expiration_window: 0,
            payment_attempts: 0,
            payment_retries_interval: 0,
            max_final_cltv_expiry_delta: default_max_final_cltv_expiry_delta(),
            escrow_deadline_margin_blocks: default_escrow_deadline_margin_blocks(),
            max_inflight_payouts: default_max_inflight_payouts(),
            max_inflight_payouts_per_destination: default_max_inflight_payouts_per_destination(),
            payment_cltv_limit: default_payment_cltv_limit(),
            allow_node_change: false,
        }
    }
}
/// Nostr configuration settings
#[derive(Debug, Deserialize, Serialize, Default, Clone)]
pub struct NostrSettings {
    /// Nostr private key. Optional when `MOSTRO_NSEC_PRIVKEY` is provided via
    /// environment variable or `<settings_dir>/.env`.
    #[serde(default, serialize_with = "crate::config::secret::serialize_nsec")]
    pub nsec_privkey: secrecy::SecretString,
    /// Nostr relays list
    pub relays: Vec<String>,
}
/// RPC configuration settings
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct RpcSettings {
    /// Enable RPC server
    pub enabled: bool,
    /// RPC server listen address
    pub listen_address: String,
    /// RPC server port
    pub port: u16,
    /// Duration in seconds after which inactive rate-limiter entries are evicted
    #[serde(default = "default_rate_limiter_stale_duration")]
    pub rate_limiter_stale_duration: u64,
    /// Optional shared secret for the mutating admin RPCs (`CancelOrder`,
    /// `SettleOrder`, `AddSolver`, `TakeDispute`, `SetMaintenanceMode`,
    /// `RevokeReputationImports`, `RebindReputationExport`).
    /// When set, those calls must carry `authorization: Bearer <token>`
    /// metadata. Unset (default) keeps the historical bind-address-only
    /// model. Never serialized back to disk.
    #[serde(default, skip_serializing)]
    pub auth_token: Option<secrecy::SecretString>,
}

fn default_rate_limiter_stale_duration() -> u64 {
    3600
}

impl Default for RpcSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            listen_address: "127.0.0.1".to_string(),
            port: 50051,
            rate_limiter_stale_duration: default_rate_limiter_stale_duration(),
            auth_token: None,
        }
    }
}

/// Mostro configuration settings

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct MostroSettings {
    /// Fee percentage for the Mostro
    pub fee: f64,
    /// Percentage part of the routing fee cap for outgoing payments
    /// (0.002 = 0.2%). It sets the cap on large payments; on small ones
    /// `min_routing_fee_sats` raises the cap above it.
    pub max_routing_fee: f64,
    /// Floor of the routing fee cap, in sats: the cap handed to LND is
    /// `max(min_routing_fee_sats, amount × max_routing_fee)`. Must not be
    /// negative; 0 turns the floor off.
    #[serde(default = "default_min_routing_fee_sats")]
    pub min_routing_fee_sats: i64,
    /// On a buyer payout retried after a no-route failure, attempt `k`
    /// multiplies both parts of the cap by this factor to the power `k - 1`.
    /// Must be at least 1; 1 keeps the same cap on every attempt.
    #[serde(default = "default_routing_fee_retry_multiplier")]
    pub routing_fee_retry_multiplier: f64,
    /// Ceiling of the percentage part of the cap on retries (0.005 = 0.5%).
    /// The floor is not bounded by it. A value below `max_routing_fee` acts
    /// as `max_routing_fee`: a retry never gets a lower cap than the first
    /// attempt.
    #[serde(default = "default_max_routing_fee_on_retry")]
    pub max_routing_fee_on_retry: f64,
    /// Maximum order amount
    pub max_order_amount: u32,
    /// Minimum payment amount
    pub min_payment_amount: u32,
    /// Expiration hours
    pub expiration_hours: u32,
    /// Seconds a taken order may stay in `waiting-payment` or
    /// `waiting-buyer-invoice` before the scheduler cancels it or puts it
    /// back to pending. Each of the two steps gets its own window.
    pub expiration_seconds: u32,
    /// User rates sent interval seconds
    pub user_rates_sent_interval_seconds: u32,
    /// Maximum expiration days
    pub max_expiration_days: u32,
    /// Publish relays interval
    pub publish_relays_interval: u32,
    /// Proof of work required
    pub pow: u8,
    /// Publish mostro info interval
    pub publish_mostro_info_interval: u32,
    /// Bitcoin price API base URL.
    ///
    /// DEPRECATED (spec §10.1): superseded by `[price.providers.yadio].url`.
    /// `#[serde(default)]` so a `settings.toml` that has migrated to a
    /// `[price]` block may omit this key entirely without failing
    /// deserialization. Still read by the live `/convert` path
    /// (`src/util.rs`) and by `install_price_manager()` legacy synthesis when
    /// `[price]` is absent, so the field itself stays until Phase 4/5.
    #[serde(default = "default_bitcoin_price_api_url")]
    pub bitcoin_price_api_url: String,
    /// Fiat currencies accepted for orders (empty list accepts all)
    pub fiat_currencies_accepted: Vec<String>,
    /// Maximum orders per response in orders action
    pub max_orders_per_response: u8,
    /// Development fee as percentage of Mostro fee (0.10 to 1.0)
    /// Example: 0.30 means 30% of the Mostro fee goes to development
    pub dev_fee_percentage: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub website: Option<String>,
    /// Publish exchange rates to Nostr (kind 30078, NIP-33)
    #[serde(default = "default_publish_exchange_rates")]
    pub publish_exchange_rates_to_nostr: bool,
    /// Exchange rates update interval in seconds (default: 300 = 5 minutes)
    #[serde(default = "default_exchange_rates_update_interval")]
    pub exchange_rates_update_interval_seconds: u64,
    /// Wire transport for protocol messages. The only value is `"nip44"`
    /// (protocol v2, kind-14 direct), which is also the default, so the line
    /// can be left out; it is not in `settings.tpl.toml`. The field stays as
    /// the per-node protocol selector (docs/TRANSPORT_V2_SPEC.md §8).
    /// A leftover `"gift-wrap"` refuses to load (see [`deserialize_transport`]).
    #[serde(
        default = "default_transport",
        deserialize_with = "deserialize_transport"
    )]
    pub transport: Transport,
    /// Proof-of-work difficulty (leading-zero bits) demanded of a
    /// *first-contact* event on the protocol-v2 (`nip44`) transport — one
    /// whose visible sender (trade key) is **not** in the active-trade
    /// cache — checked BEFORE the daemon pays the NIP-44 decrypt cost. This
    /// is the Phase 2 anti-spam lane: ongoing trades (known keys) need only
    /// `pow`, while brand-new orders/takes from unseen keys must grind this
    /// harder toll (see docs/TRANSPORT_V2_SPEC.md §6 Phase 2).
    ///
    /// `None` ⇒ falls back to `pow`, so existing configs are wire-identical
    /// to before.
    #[serde(default)]
    pub pow_first_contact: Option<u8>,
    /// How often (seconds) to rebuild the active-trade-pubkey cache that the
    /// Phase 2 anti-spam gate consults. Lower = fresher known-keys set (a
    /// just-taken order's keys fast-path sooner); higher = less DB load.
    #[serde(default = "default_active_pubkeys_refresh_interval")]
    pub active_pubkeys_refresh_interval: u64,
    /// Public key (npub or hex) of the node's Serbero, the dispute assistant,
    /// if the operator runs one. At startup mostrod registers it as a
    /// read-only solver, or refuses to start when the key is a write solver,
    /// another user or the node itself; the info event announces it in a
    /// `serbero` tag (docs/SOLVER_PERMISSION_LEVELS.md, "Serbero").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serbero_pubkey: Option<String>,
}

impl MostroSettings {
    /// The configured Serbero pubkey. Settings loading rejects a value that
    /// does not parse, so `None` means none is configured (or it is blank).
    pub fn serbero_pubkey(&self) -> Option<PublicKey> {
        self.serbero_pubkey
            .as_deref()
            .and_then(|key| PublicKey::parse(key.trim()).ok())
    }

    /// Effective first-contact PoW difficulty: the explicit
    /// `pow_first_contact` when set, otherwise the base `pow`. Centralised so
    /// the event loop and tests agree on the fallback (spec §6 Phase 2).
    pub fn effective_pow_first_contact(&self) -> u8 {
        self.pow_first_contact.unwrap_or(self.pow)
    }
}

fn default_bitcoin_price_api_url() -> String {
    // Matches the `Default` impl below so an omitted legacy key and an
    // explicit one behave identically for legacy synthesis (spec §10.1).
    "https://api.yadio.io".to_string()
}

fn default_min_routing_fee_sats() -> i64 {
    20
}

fn default_routing_fee_retry_multiplier() -> f64 {
    1.5
}

fn default_max_routing_fee_on_retry() -> f64 {
    0.005
}

fn default_publish_exchange_rates() -> bool {
    true // Enable by default for censorship resistance
}

fn default_exchange_rates_update_interval() -> u64 {
    300 // 5 minutes
}

fn default_active_pubkeys_refresh_interval() -> u64 {
    60 // 1 minute — keeps a just-taken order's keys fast-pathing promptly
}

/// Why a node configured with `transport = "gift-wrap"` does not start, and
/// what the operator can do about it.
const GIFT_WRAP_REMOVED: &str = "transport = \"gift-wrap\" (protocol v1) is no longer supported: \
     this version of mostrod speaks protocol v2 only, and clients that speak protocol v1 \
     cannot use this node. To run on protocol v2, remove the `transport` line from \
     settings.toml. To keep serving protocol v1 clients, stay on mostrod 0.18.x. \
     See https://github.com/MostroP2P/mostro/issues/786";

/// Parse `[mostro] transport`, turning the removed `"gift-wrap"` value into
/// an error that explains itself. mostro-core no longer knows the value, so
/// without this the operator would only see serde's "unknown variant".
fn deserialize_transport<'de, D>(deserializer: D) -> Result<Transport, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let value = String::deserialize(deserializer)?;
    if value == "gift-wrap" {
        return Err(D::Error::custom(GIFT_WRAP_REMOVED));
    }
    value.parse().map_err(D::Error::custom)
}

/// Daemon-side default wire transport: protocol v2 (`nip44`).
pub(crate) fn default_transport() -> Transport {
    Transport::Nip44Direct
}

impl Default for MostroSettings {
    fn default() -> Self {
        Self {
            fee: 0.0,
            max_routing_fee: 0.002,
            min_routing_fee_sats: default_min_routing_fee_sats(),
            routing_fee_retry_multiplier: default_routing_fee_retry_multiplier(),
            max_routing_fee_on_retry: default_max_routing_fee_on_retry(),
            max_order_amount: 1000000,
            min_payment_amount: 100,
            expiration_hours: 24,
            expiration_seconds: 900,
            user_rates_sent_interval_seconds: 3600,
            max_expiration_days: 15,
            publish_relays_interval: 60,
            pow: 0,
            publish_mostro_info_interval: 300,
            bitcoin_price_api_url: "https://api.yadio.io".to_string(),
            fiat_currencies_accepted: vec![
                "USD".to_string(),
                "EUR".to_string(),
                "ARS".to_string(),
                "CUP".to_string(),
            ],
            max_orders_per_response: 10,
            dev_fee_percentage: 0.30,
            name: None,
            about: None,
            picture: None,
            website: None,
            publish_exchange_rates_to_nostr: default_publish_exchange_rates(),
            exchange_rates_update_interval_seconds: default_exchange_rates_update_interval(),
            transport: default_transport(),
            pow_first_contact: None,
            active_pubkeys_refresh_interval: default_active_pubkeys_refresh_interval(),
            serbero_pubkey: None,
        }
    }
}

// Macro call here to implement the TryFrom trait for each of the structs in Settings
impl_try_from_settings!(
    DatabaseSettings => database,
    LightningSettings => lightning,
    NostrSettings => nostr,
    MostroSettings => mostro,
    RpcSettings => rpc
);

#[cfg(test)]
mod anti_abuse_bond_tests {
    use super::*;

    #[test]
    fn defaults_are_off() {
        let cfg = AntiAbuseBondSettings::default();
        assert!(!cfg.enabled);
        assert!(!cfg.slash_on_waiting_timeout);
        assert_eq!(cfg.apply_to, BondApplyTo::Take);
        assert_eq!(cfg.amount_pct, 0.01);
        assert_eq!(cfg.base_amount_sats, 1_000);
        assert_eq!(cfg.payout_invoice_window_seconds, 300);
        assert_eq!(cfg.payout_max_retries, 5);
        assert_eq!(cfg.slash_node_share_pct, 0.5);
        assert_eq!(cfg.payout_claim_window_days, 15);
        assert_eq!(cfg.bond_cltv_delta, None);
        assert_eq!(cfg.cltv_delta(144), 432);
    }

    #[test]
    fn an_unset_bond_cltv_delta_follows_the_escrow_cltv() {
        use crate::config::constants::MAX_BOND_CLTV_DELTA;
        let unset = AntiAbuseBondSettings::default();
        assert_eq!(
            unset.cltv_delta(144),
            432,
            "the shipped escrow CLTV keeps 432"
        );
        assert_eq!(unset.cltv_delta(298), 586);
        assert_eq!(unset.cltv_delta(576), MAX_BOND_CLTV_DELTA);
        // Past 576 the ceiling holds and the book time shrinks.
        assert_eq!(unset.cltv_delta(700), MAX_BOND_CLTV_DELTA);
        let set = AntiAbuseBondSettings {
            bond_cltv_delta: Some(600),
            ..Default::default()
        };
        assert_eq!(set.cltv_delta(298), 600, "an explicit value wins");
    }

    #[test]
    fn toml_bond_cltv_delta_defaults_and_overrides() {
        #[derive(serde::Deserialize)]
        struct Stub {
            anti_abuse_bond: AntiAbuseBondSettings,
        }
        // An operator upgrading with an existing block leaves it unset.
        let parsed: Stub =
            toml::from_str("[anti_abuse_bond]\nenabled = true").expect("minimal block parses");
        assert_eq!(parsed.anti_abuse_bond.bond_cltv_delta, None);
        let parsed: Stub = toml::from_str("[anti_abuse_bond]\nbond_cltv_delta = 600")
            .expect("an explicit value parses");
        assert_eq!(parsed.anti_abuse_bond.bond_cltv_delta, Some(600));
    }

    #[test]
    fn apply_to_predicates() {
        assert!(BondApplyTo::Take.applies_to_taker());
        assert!(!BondApplyTo::Take.applies_to_maker());
        assert!(!BondApplyTo::Make.applies_to_taker());
        assert!(BondApplyTo::Make.applies_to_maker());
        assert!(BondApplyTo::Both.applies_to_taker());
        assert!(BondApplyTo::Both.applies_to_maker());
    }

    #[test]
    fn toml_omits_block() {
        #[derive(serde::Deserialize)]
        struct Stub {
            anti_abuse_bond: Option<AntiAbuseBondSettings>,
        }
        let parsed: Stub = toml::from_str("").expect("empty toml is valid");
        assert!(parsed.anti_abuse_bond.is_none());
    }

    #[test]
    fn toml_minimal_block_defaults() {
        #[derive(serde::Deserialize)]
        struct Stub {
            anti_abuse_bond: AntiAbuseBondSettings,
        }
        let parsed: Stub =
            toml::from_str("[anti_abuse_bond]\nenabled = true").expect("minimal block parses");
        assert!(parsed.anti_abuse_bond.enabled);
        // Unspecified fields fall back to the documented defaults.
        assert_eq!(parsed.anti_abuse_bond.apply_to, BondApplyTo::Take);
        assert_eq!(parsed.anti_abuse_bond.base_amount_sats, 1_000);
    }

    #[test]
    fn toml_apply_to_both() {
        #[derive(serde::Deserialize)]
        struct Stub {
            anti_abuse_bond: AntiAbuseBondSettings,
        }
        let parsed: Stub = toml::from_str(
            r#"[anti_abuse_bond]
enabled = true
apply_to = "both"
slash_on_waiting_timeout = true"#,
        )
        .expect("toml parses");
        assert_eq!(parsed.anti_abuse_bond.apply_to, BondApplyTo::Both);
        assert!(parsed.anti_abuse_bond.slash_on_waiting_timeout);
    }

    #[test]
    fn toml_slash_node_share_pct_and_claim_window_override() {
        #[derive(serde::Deserialize)]
        struct Stub {
            anti_abuse_bond: AntiAbuseBondSettings,
        }
        let parsed: Stub = toml::from_str(
            r#"[anti_abuse_bond]
enabled = true
slash_node_share_pct = 0.25
payout_claim_window_days = 30"#,
        )
        .expect("toml parses");
        assert_eq!(parsed.anti_abuse_bond.slash_node_share_pct, 0.25);
        assert_eq!(parsed.anti_abuse_bond.payout_claim_window_days, 30);
    }

    #[test]
    fn toml_slash_node_share_pct_boundaries_accepted() {
        #[derive(serde::Deserialize)]
        struct Stub {
            anti_abuse_bond: AntiAbuseBondSettings,
        }
        for (pct, expected) in [("0.0", 0.0), ("1.0", 1.0)] {
            let toml_str = format!("[anti_abuse_bond]\nslash_node_share_pct = {pct}");
            let parsed: Stub = toml::from_str(&toml_str).expect("boundary value should parse");
            assert_eq!(parsed.anti_abuse_bond.slash_node_share_pct, expected);
        }
    }

    #[test]
    fn toml_slash_node_share_pct_below_zero_rejected() {
        #[derive(Debug, serde::Deserialize)]
        struct Stub {
            #[allow(dead_code)]
            anti_abuse_bond: AntiAbuseBondSettings,
        }
        let err = toml::from_str::<Stub>("[anti_abuse_bond]\nslash_node_share_pct = -0.1")
            .expect_err("negative pct must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("slash_node_share_pct") && msg.contains("[0.0, 1.0]"),
            "error message should name the field and the valid range, got: {msg}"
        );
    }

    #[test]
    fn toml_zero_maker_bond_payment_timeout_rejected() {
        // 0 would reach LND as `expiry: 0`, its 24 h default, and make the
        // deadline job close a maker order on its next pass.
        #[derive(Debug, serde::Deserialize)]
        struct Stub {
            #[allow(dead_code)]
            anti_abuse_bond: AntiAbuseBondSettings,
        }
        let err =
            toml::from_str::<Stub>("[anti_abuse_bond]\nmaker_bond_payment_timeout_seconds = 0")
                .expect_err("a zero maker window must be rejected");
        assert!(
            err.to_string()
                .contains("maker_bond_payment_timeout_seconds"),
            "error message should name the field, got: {err}"
        );
        let short =
            toml::from_str::<Stub>("[anti_abuse_bond]\nmaker_bond_payment_timeout_seconds = 30")
                .expect("a short window is valid");
        assert_eq!(short.anti_abuse_bond.maker_bond_payment_timeout_seconds, 30);
    }

    #[test]
    fn toml_zero_hold_invoice_expiration_window_rejected() {
        // 0 would reach LND as the taker bond invoice's `expiry: 0`, its
        // 24 h default, and the info event would advertise a 0 s window.
        let lightning = |window: u32| {
            format!(
                "lnd_cert_file = \"\"\nlnd_macaroon_file = \"\"\nlnd_grpc_host = \"\"\n\
                 invoice_expiration_window = 3600\nhold_invoice_cltv_delta = 144\n\
                 hold_invoice_expiration_window = {window}\npayment_attempts = 3\n\
                 payment_retries_interval = 60\n"
            )
        };
        let err = toml::from_str::<LightningSettings>(&lightning(0))
            .expect_err("a zero hold invoice window must be rejected");
        assert!(
            err.to_string().contains("hold_invoice_expiration_window"),
            "error message should name the field, got: {err}"
        );
        let short =
            toml::from_str::<LightningSettings>(&lightning(30)).expect("a short window is valid");
        assert_eq!(short.hold_invoice_expiration_window, 30);
    }

    #[test]
    fn toml_slash_node_share_pct_above_one_rejected() {
        #[derive(Debug, serde::Deserialize)]
        struct Stub {
            #[allow(dead_code)]
            anti_abuse_bond: AntiAbuseBondSettings,
        }
        let err = toml::from_str::<Stub>("[anti_abuse_bond]\nslash_node_share_pct = 1.5")
            .expect_err("pct above 1.0 must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("slash_node_share_pct") && msg.contains("[0.0, 1.0]"),
            "error message should name the field and the valid range, got: {msg}"
        );
    }

    /// Backward compatibility: an operator who upgrades from a pre-spec-cleanup
    /// build may still have `slash_on_lost_dispute = true` in their
    /// `settings.toml`. The field has been removed from `AntiAbuseBondSettings`,
    /// but `deny_unknown_fields` is intentionally NOT set on the struct so the
    /// legacy line is silently ignored — no operator action required at upgrade
    /// time. This test locks that contract down so a future
    /// `#[serde(deny_unknown_fields)]` addition cannot accidentally break
    /// existing configs without an explicit migration.
    #[test]
    fn toml_legacy_slash_on_lost_dispute_parses() {
        #[derive(serde::Deserialize)]
        struct Stub {
            anti_abuse_bond: AntiAbuseBondSettings,
        }
        let parsed: Stub = toml::from_str(
            r#"[anti_abuse_bond]
enabled = true
slash_on_lost_dispute = true
slash_node_share_pct = 0.25
payout_claim_window_days = 30"#,
        )
        .expect("legacy slash_on_lost_dispute should be silently ignored");
        assert!(parsed.anti_abuse_bond.enabled);
        // Other fields on the same block must still deserialize correctly.
        assert_eq!(parsed.anti_abuse_bond.slash_node_share_pct, 0.25);
        assert_eq!(parsed.anti_abuse_bond.payout_claim_window_days, 30);
    }
}

#[cfg(test)]
mod cashu_settings_tests {
    use super::*;

    #[derive(serde::Deserialize)]
    struct Stub {
        #[serde(default)]
        cashu: Option<CashuSettings>,
    }

    #[test]
    fn defaults_are_off() {
        let cfg = CashuSettings::default();
        assert!(!cfg.enabled);
        assert!(cfg.mint_urls.is_empty());
        assert_eq!(cfg.escrow_locktime_days, 15);
        assert!(
            !cfg.unsafe_allow_incomplete_trades,
            "the development override must never be on by default"
        );
    }

    #[test]
    fn toml_omits_block() {
        // CF-1 backwards-compat guarantee: a config that does not mention
        // Cashu parses exactly as before.
        let parsed: Stub = toml::from_str("").expect("empty toml is valid");
        assert!(parsed.cashu.is_none());
    }

    #[test]
    fn toml_minimal_block_defaults() {
        let parsed: Stub = toml::from_str("[cashu]\n").expect("minimal block");
        let cashu = parsed.cashu.expect("block present");
        assert!(!cashu.enabled);
        assert!(cashu.mint_urls.is_empty());
        assert_eq!(cashu.escrow_locktime_days, 15);
        assert!(
            !cashu.unsafe_allow_incomplete_trades,
            "an absent unsafe_allow_incomplete_trades key must default to false"
        );
    }

    #[test]
    fn toml_disabled_block() {
        let parsed: Stub = toml::from_str(
            "[cashu]\nenabled = false\nmint_urls = [\"https://mint.example.com\"]\n",
        )
        .expect("disabled block");
        let cashu = parsed.cashu.expect("block present");
        assert!(!cashu.enabled);
        assert_eq!(cashu.mint_urls, vec!["https://mint.example.com"]);
    }

    #[test]
    fn toml_enabled_block_with_overrides() {
        let parsed: Stub = toml::from_str(
            "[cashu]\nenabled = true\nmint_urls = [\"https://mint.example.com\"]\nescrow_locktime_days = 30\n",
        )
        .expect("enabled block");
        let cashu = parsed.cashu.expect("block present");
        assert!(cashu.enabled);
        assert_eq!(cashu.mint_urls, vec!["https://mint.example.com"]);
        assert_eq!(cashu.escrow_locktime_days, 30);
    }

    #[test]
    fn toml_deserializes_the_unsafe_development_override() {
        let parsed: Stub =
            toml::from_str("[cashu]\nenabled = true\nunsafe_allow_incomplete_trades = true\n")
                .expect("override block");
        assert!(
            parsed
                .cashu
                .expect("block present")
                .unsafe_allow_incomplete_trades,
            "the explicit development override must deserialize as true"
        );

        let off: Stub =
            toml::from_str("[cashu]\nenabled = true\nunsafe_allow_incomplete_trades = false\n")
                .expect("override off block");
        assert!(
            !off.cashu
                .expect("block present")
                .unsafe_allow_incomplete_trades
        );
    }

    #[test]
    fn toml_rejects_the_legacy_single_mint_key() {
        // Ignoring `mint_url` would leave `mint_urls` empty: an open node.
        let err = toml::from_str::<Stub>(
            "[cashu]\nenabled = true\nmint_url = \"https://mint.example.com\"\n",
        )
        .err()
        .expect("legacy key must be rejected");
        assert!(err.to_string().contains("mint_url"), "{err}");
    }

    #[test]
    fn toml_accepts_several_mints_or_none() {
        let several: Stub = toml::from_str(
            "[cashu]\nenabled = true\nmint_urls = [\"https://mint.example.com\", \"https://mint.example2.com\"]\n",
        )
        .expect("several mints");
        assert_eq!(
            several.cashu.expect("block present").mint_urls,
            vec!["https://mint.example.com", "https://mint.example2.com"]
        );

        let none: Stub =
            toml::from_str("[cashu]\nenabled = true\nmint_urls = []\n").expect("no mints");
        assert!(none.cashu.expect("block present").mint_urls.is_empty());
    }
}

#[cfg(test)]
mod exempt_expiration_tests {
    use super::*;

    #[test]
    fn exempt_expiration_hours_defaults_to_none_and_parses() {
        let s: AntiAbuseBondSettings = toml::from_str("enabled = true").unwrap();
        assert_eq!(s.maker_bond_exempt_expiration_hours, None);
        let s: AntiAbuseBondSettings =
            toml::from_str("maker_bond_exempt_expiration_hours = 4").unwrap();
        assert_eq!(s.maker_bond_exempt_expiration_hours, Some(4));
    }

    #[test]
    fn exempt_expiration_hours_rejects_negative() {
        assert!(
            toml::from_str::<AntiAbuseBondSettings>("maker_bond_exempt_expiration_hours = -1")
                .is_err()
        );
    }
}

#[cfg(test)]
mod taker_bond_exempt_tests {
    use super::*;

    #[test]
    fn taker_exemption_is_off_by_default() {
        assert_eq!(
            AntiAbuseBondSettings::default().taker_bond_exempt_below_sats,
            None
        );
    }

    #[test]
    fn taker_exemption_parses_and_rejects_negatives() {
        let cfg =
            toml::from_str::<AntiAbuseBondSettings>("taker_bond_exempt_below_sats = 5000").unwrap();
        assert_eq!(cfg.taker_bond_exempt_below_sats, Some(5000));
        assert!(
            toml::from_str::<AntiAbuseBondSettings>("taker_bond_exempt_below_sats = -1").is_err()
        );
    }

    #[test]
    fn explicit_zero_thresholds_load_as_off() {
        let cfg = toml::from_str::<AntiAbuseBondSettings>(
            "maker_bond_exempt_below_sats = 0\ntaker_bond_exempt_below_sats = 0",
        )
        .expect("zero is a valid way to turn the exemptions off");
        assert_eq!(cfg.maker_bond_exempt_below_sats, Some(0));
        assert_eq!(cfg.taker_bond_exempt_below_sats, Some(0));
    }
}
