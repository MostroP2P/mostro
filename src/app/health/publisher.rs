//! The health-event job: collect the facts, evaluate the checks, publish
//! (protocol `health_event.md`, "Publishing").
//!
//! The job evaluates every [`EVALUATION_SECS`] and on every maintenance
//! change. It publishes when `interval` has elapsed since the last
//! publication, or at once when `status`, a check state or maintenance
//! changed, but never twice within [`MIN_REPUBLISH_SECS`].

use crate::app::context::AppContext;
use crate::app::dev_fee::dev_fee_payments_enabled;
use crate::app::health::check::{
    database_check, derive_status, payouts_check, relays_check, relays_missing_since, CheckName,
    CheckState, CheckTracker, HealthStatus, PayoutFacts, PAYOUTS_STALE_SECS,
};
use crate::app::health::content::{
    nearest_htlc_expiry_blocks, ChannelFacts, DevFeeContent, HealthContent, LndContent,
    MaintenanceContent, PayoutsContent, RelaysContent, CONTENT_VERSION, MAX_CONTENT_BYTES,
};
use crate::app::health::event::{
    build_health_event, load_persisted, next_stamp, save_relay_outage, save_stamp, HealthReport,
    LndTags, PersistedHealth,
};
use crate::app::health::lnd_sync::LndSyncSnapshot;
use crate::app::health::payee::{judge_overdue, overdue_orders, OverdueOrders, OverdueVerdict};
use crate::app::health::stats::{dev_fee_failures_1h, last_payout_success_at, WINDOW_SECS};
use crate::config::types::{DEFAULT_HEALTH_INTERVAL, HEALTH_INTERVAL_RANGE};
use crate::lightning::LndConnector;
use crate::LN_STATUS;
use chrono::Utc;
use mostro_core::error::MostroError::{self, MostroInternalErr};
use mostro_core::error::ServiceError;
use mostro_core::prelude::Status;
use nostr_sdk::prelude::PublicKey;
use sqlx::SqlitePool;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

/// How often the checks are evaluated, seconds.
pub const EVALUATION_SECS: u64 = 15;
/// Minimum time between two publications, seconds.
pub const MIN_REPUBLISH_SECS: u64 = 10;
/// Bound on the database probe (`database` check), and on each database
/// read or write the job makes after it.
const DATABASE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on the Cashu mint probes (10 s each, in parallel, plus the host
/// check on an open node). Reading the mints holding escrow is part of the
/// database budget instead.
const CASHU_MINT_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// Bound on `ListChannels`.
const LND_CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound on connecting to LND and looking up the payouts in flight of the
/// overdue orders, all together (#1168). An order whose lookup does not
/// finish in time counts against the node.
const PAYOUT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// `[health].interval`, clamped to the protocol's range.
pub fn resolve_interval(configured: u64) -> u64 {
    if HEALTH_INTERVAL_RANGE.contains(&configured) {
        return configured;
    }
    let clamped = configured.clamp(*HEALTH_INTERVAL_RANGE.start(), *HEALTH_INTERVAL_RANGE.end());
    error!(
        "[health].interval = {configured} is outside {}..={}; using {clamped}",
        HEALTH_INTERVAL_RANGE.start(),
        HEALTH_INTERVAL_RANGE.end()
    );
    clamped
}

/// `[health].watchdog_pubkey` (hex or npub). Empty means no recipient; an
/// invalid key is logged and also means no recipient, so the public tags are
/// still published.
pub fn resolve_recipient(configured: &str) -> Option<PublicKey> {
    let configured = configured.trim();
    if configured.is_empty() {
        return None;
    }
    match PublicKey::parse(configured) {
        Ok(key) => Some(key),
        Err(e) => {
            error!(
                "[health].watchdog_pubkey is not a valid public key ({e}); \
                 publishing the health event without encrypted content"
            );
            None
        }
    }
}

/// What the database says about buyer payouts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PayoutRows {
    pub settled_unpaid: u64,
    /// Among `settled_unpaid`, those settled over [`PAYOUTS_STALE_SECS`]
    /// ago that were never attempted and have no payout in flight: nothing
    /// in the daemon will pay them.
    pub stale_settled_unpaid: u64,
    /// Age of the oldest settled unpaid order that is not stale.
    pub oldest_settled_unpaid_age_secs: Option<i64>,
    pub awaiting_buyer_invoice: u64,
}

fn db_error(e: sqlx::Error) -> MostroError {
    MostroInternalErr(ServiceError::DbAccessError(e.to_string()))
}

/// Orders in `settled-hold-invoice`, split into those the daemon is still
/// trying to pay ("settled unpaid") and those waiting on the buyer for a new
/// invoice (attempts used up, no payout in flight).
pub async fn payout_rows(
    pool: &SqlitePool,
    payment_attempts: i64,
    now: i64,
) -> Result<PayoutRows, MostroError> {
    let settled = Status::SettledHoldInvoice.to_string();
    let stale_before = now.saturating_sub(PAYOUTS_STALE_SECS);
    let (awaiting, unpaid, oldest, stale): (i64, i64, Option<i64>, i64) =
        sqlx::query_as(PAYOUT_ROWS_QUERY)
            .bind(&settled)
            .bind(payment_attempts)
            .bind(stale_before)
            .fetch_one(pool)
            .await
            .map_err(db_error)?;
    Ok(PayoutRows {
        settled_unpaid: unpaid.max(0) as u64,
        stale_settled_unpaid: stale.max(0) as u64,
        oldest_settled_unpaid_age_secs: oldest
            .filter(|_| unpaid > stale)
            .map(|at| now.saturating_sub(at).max(0)),
        awaiting_buyer_invoice: awaiting.max(0) as u64,
    })
}

/// Settled orders, in one pass over `idx_orders_status`: those waiting on
/// the buyer for a new invoice (attempts used up and no payout in flight, the
/// state in which `check_failure_retries` sent `add-invoice`), the others
/// (the daemon is still paying them), when the oldest of those that is not
/// stale was settled, and how many are stale: settled before `?3`, never
/// attempted (`failed_payment` unset, so `job_retry_failed_payments` skips
/// them) and with no payout in flight (nothing for reconciliation), see
/// `PAYOUTS_STALE_SECS`. Age alone never makes an order stale. A
/// never-attempted order with no settle time at all is stale too.
const PAYOUT_ROWS_QUERY: &str = "SELECT \
       COALESCE(SUM(CASE WHEN failed_payment = 1 AND payout_payment_hash IS NULL \
                          AND payment_attempts >= ?2 THEN 1 ELSE 0 END), 0), \
       COALESCE(SUM(CASE WHEN failed_payment = 1 AND payout_payment_hash IS NULL \
                          AND payment_attempts >= ?2 THEN 0 ELSE 1 END), 0), \
       MIN(CASE WHEN failed_payment = 1 AND payout_payment_hash IS NULL \
                     AND payment_attempts >= ?2 THEN NULL \
                WHEN COALESCE(failed_payment, 0) = 0 AND payout_payment_hash IS NULL \
                     AND COALESCE(hold_settled_at, invoice_held_at, 0) < ?3 THEN NULL \
                ELSE COALESCE(hold_settled_at, invoice_held_at) END), \
       COALESCE(SUM(CASE WHEN COALESCE(failed_payment, 0) = 0 \
                          AND payout_payment_hash IS NULL \
                          AND COALESCE(hold_settled_at, invoice_held_at, 0) < ?3 \
                     THEN 1 ELSE 0 END), 0) \
     FROM orders WHERE status = ?1";

/// Completed orders whose dev fee is not paid yet, from the partial index
/// `idx_orders_unpaid_dev_fee`.
const DEV_FEE_PENDING_QUERY: &str = "SELECT COUNT(*) FROM orders \
     WHERE status IN ('settled-hold-invoice', 'success') AND dev_fee > 0 AND dev_fee_paid = 0";

/// Completed orders whose dev fee is not paid yet.
pub async fn dev_fee_pending(pool: &SqlitePool) -> Result<u64, MostroError> {
    let count: i64 = sqlx::query_scalar(DEV_FEE_PENDING_QUERY)
        .fetch_one(pool)
        .await
        .map_err(db_error)?;
    Ok(count.max(0) as u64)
}

/// The `database` probe: a trivial query within `deadline`.
async fn database_answers(pool: &SqlitePool, deadline: Duration) -> bool {
    matches!(
        tokio::time::timeout(deadline, sqlx::query("SELECT 1").execute(pool)).await,
        Ok(Ok(_))
    )
}

/// The database time one evaluation may spend, shared by the probe and
/// every read and write after it: each gets what is left, so a slow
/// database costs the evaluation at most one budget, not one per query.
#[derive(Clone, Copy, Debug)]
struct DbBudget {
    until: Instant,
}

impl DbBudget {
    fn new(total: Duration) -> Self {
        Self {
            until: Instant::now() + total,
        }
    }

    fn remaining(&self) -> Duration {
        self.until.saturating_duration_since(Instant::now())
    }
}

/// Run one database operation for the health event: `None` when the probe
/// already failed (the read is skipped, so a stuck pool cannot hold the
/// evaluation back for every query's own timeout), when the shared budget is
/// spent, when it does not finish within what is left of it (`deadline`),
/// or when it fails.
async fn bounded_db<T, F>(
    database_ok: bool,
    deadline: Duration,
    what: &str,
    operation: F,
) -> Option<T>
where
    F: std::future::Future<Output = Result<T, MostroError>>,
{
    if !database_ok {
        return None;
    }
    if deadline.is_zero() {
        warn!("Health event: {what} skipped, the database time budget is spent");
        return None;
    }
    match tokio::time::timeout(deadline, operation).await {
        Ok(Ok(value)) => Some(value),
        Ok(Err(e)) => {
            warn!("Health event: {what} failed: {e}");
            None
        }
        Err(_) => {
            warn!("Health event: {what} did not finish in time");
            None
        }
    }
}

/// The `lnd` content and the LND tags from the sync monitor's snapshot and
/// `ListChannels`. A stale snapshot or a failed `GetInfo` gives an
/// unreachable LND and no tags.
pub fn lnd_view(
    snapshot: &LndSyncSnapshot,
    channels: Option<ChannelFacts>,
    fallback_network: Option<&str>,
    now: i64,
    fail_after: u64,
) -> (LndContent, Option<LndTags>) {
    let reachable = snapshot.sync_check(now, fail_after) != CheckState::Unknown;
    let Some(last) = snapshot.last.as_ref().filter(|_| reachable) else {
        return (LndContent::unreachable(), None);
    };
    let content = LndContent {
        reachable: true,
        synced_to_chain: Some(last.synced_to_chain),
        unsynced_since: snapshot.unsynced_since.filter(|_| !last.synced_to_chain),
        block_height: Some(last.block_height),
        best_header_timestamp: Some(last.best_header_timestamp),
        peers: Some(last.peers),
        channels_active: Some(last.channels_active),
        channels_inactive: Some(last.channels_inactive),
        channels_pending: Some(last.channels_pending),
        outbound_liquidity_sats: channels.map(|c| c.outbound_liquidity_sats),
        inbound_liquidity_sats: channels.map(|c| c.inbound_liquidity_sats),
        pending_htlcs: channels.map(|c| c.pending_htlcs),
        nearest_htlc_expiry_blocks: channels.and_then(|c| {
            nearest_htlc_expiry_blocks(c.nearest_htlc_expiration_height, last.block_height)
        }),
    };
    let network = last
        .network
        .clone()
        .or_else(|| fallback_network.map(str::to_string));
    let tags = network.map(|network| LndTags {
        block_height: last.block_height,
        synced_to_chain: last.synced_to_chain,
        network,
    });
    (content, tags)
}

/// What a change of triggers an immediate republish: `status`, every
/// check state, and maintenance (the flag and its reason).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Signature {
    status: HealthStatus,
    checks: Vec<(CheckName, CheckState)>,
    maintenance: bool,
    /// `None` when the reason could not be read.
    maintenance_reason: Option<Option<String>>,
}

impl Signature {
    /// Whether this evaluation's signature differs from the `published` one.
    /// A reason that could not be read is no change: a slow read must not
    /// republish the event with a `null` reason. A reason read again after a
    /// publication that lacked it is.
    fn differs_from(&self, published: &Signature) -> bool {
        self.status != published.status
            || self.checks != published.checks
            || self.maintenance != published.maintenance
            || (self.maintenance_reason.is_some()
                && self.maintenance_reason != published.maintenance_reason)
    }
}

/// One evaluation: the public report and the private payload.
#[derive(Clone, Debug)]
pub struct Evaluation {
    pub report: HealthReport,
    pub content: HealthContent,
    /// Whether `content.maintenance.reason` was read, rather than `None`
    /// because the read was skipped or failed.
    maintenance_reason_read: bool,
}

impl Evaluation {
    fn signature(&self) -> Signature {
        Signature {
            status: self.report.status,
            checks: self
                .report
                .checks
                .iter()
                .map(|(name, state, _)| (*name, *state))
                .collect(),
            maintenance: self.report.maintenance,
            maintenance_reason: self
                .maintenance_reason_read
                .then(|| self.content.maintenance.reason.clone()),
        }
    }
}

/// State the job keeps between evaluations.
pub struct Publisher {
    interval: u64,
    recipient: Option<PublicKey>,
    tracker: CheckTracker,
    persisted: PersistedHealth,
    /// Whether `persisted` was read from the database. Until it is, nothing
    /// is published: a read error must never be taken for an empty database,
    /// which would restart `seq` at 1 and could move `created_at` back.
    persisted_loaded: bool,
    /// A relay outage transition not saved yet. It is what the event
    /// reports, and it is saved again on every evaluation until it lands, so
    /// a restart in the middle of an outage still knows when it started.
    pending_outage: Option<crate::app::health::event::RelayOutage>,
    /// An outage started or ended since the last publication. Readers need
    /// it promptly, even when the checks look the same as before (an outage
    /// that began and ended between two publications).
    outage_unpublished: bool,
    had_relay_connection: bool,
    /// When the current spell with some configured relay disconnected
    /// began. Kept in memory only: after a restart the daemon has just
    /// opened its connections, so the spell starts then.
    relays_missing_since: Option<i64>,
    ln_client: Option<LndConnector>,
    /// Bound on the database probe and on every database operation after it.
    db_timeout: Duration,
    /// Bound on connecting to LND and on every payout lookup after it, see
    /// [`PAYOUT_LOOKUP_TIMEOUT`].
    payout_lookup_timeout: Duration,
    /// Stands in for LND's payout lookups in tests.
    #[cfg(test)]
    payout_lookup: Option<Box<dyn crate::app::release::PayoutStatusLookup + Send>>,
    last_publish: Option<Instant>,
    last_signature: Option<Signature>,
}

impl Publisher {
    pub async fn new(ctx: &AppContext) -> Self {
        let mut publisher = Self {
            interval: resolve_interval(ctx.settings().health.interval),
            recipient: resolve_recipient(&ctx.settings().health.watchdog_pubkey),
            tracker: CheckTracker::default(),
            persisted: PersistedHealth::default(),
            persisted_loaded: false,
            pending_outage: None,
            outage_unpublished: false,
            had_relay_connection: false,
            relays_missing_since: None,
            ln_client: None,
            db_timeout: DATABASE_PROBE_TIMEOUT,
            payout_lookup_timeout: PAYOUT_LOOKUP_TIMEOUT,
            #[cfg(test)]
            payout_lookup: None,
            last_publish: None,
            last_signature: None,
        };
        publisher.load_persisted_state(ctx).await;
        publisher
    }

    /// Read `seq`, `created_at` and the relay outage from the database, if
    /// not done yet. Returns whether they are loaded.
    async fn load_persisted_state(&mut self, ctx: &AppContext) -> bool {
        if self.persisted_loaded {
            return true;
        }
        match bounded_db(
            true,
            self.db_timeout,
            "loading the health event state",
            async { load_persisted(ctx.pool()).await },
        )
        .await
        {
            Some(persisted) => {
                self.persisted = persisted;
                self.persisted_loaded = true;
            }
            None => error!(
                "Could not load the health event state (seq, created_at); \
                 not publishing until it loads"
            ),
        }
        self.persisted_loaded
    }

    /// `ListChannels`, with the connection (re)built if needed. Both are
    /// bounded together by [`LND_CALL_TIMEOUT`], so neither a hung connect
    /// nor a hung call can stall the evaluation.
    async fn channel_facts(&mut self) -> Option<ChannelFacts> {
        let ln_client = &mut self.ln_client;
        let outcome = tokio::time::timeout(LND_CALL_TIMEOUT, async {
            let client = match ln_client {
                Some(client) => client,
                None => ln_client.insert(LndConnector::new().await?),
            };
            client.channel_facts().await
        })
        .await;
        match outcome {
            Ok(Ok(facts)) => Some(facts),
            Ok(Err(e)) => {
                warn!("Health event: ListChannels failed: {e}");
                self.ln_client = None;
                None
            }
            Err(_) => {
                warn!("Health event: connecting to LND or ListChannels did not finish in time");
                self.ln_client = None;
                None
            }
        }
    }

    /// The LND client, connecting within `deadline` if there is none.
    async fn lnd_client(&mut self, deadline: Duration) -> Option<&mut LndConnector> {
        if self.ln_client.is_none() {
            match tokio::time::timeout(deadline, LndConnector::new()).await {
                Ok(Ok(client)) => self.ln_client = Some(client),
                Ok(Err(e)) => {
                    warn!("Health event: connecting to LND failed: {e}");
                    return None;
                }
                Err(_) => {
                    warn!("Health event: connecting to LND did not finish in time");
                    return None;
                }
            }
        }
        self.ln_client.as_mut()
    }

    /// Which overdue orders wait on the payee. LND is asked only when one
    /// of them has a payout in flight and LND is reachable, within
    /// [`PAYOUT_LOOKUP_TIMEOUT`] in all. Called after every database read
    /// of the evaluation, so a slow LND never eats the database budget.
    async fn overdue_verdict(
        &mut self,
        ctx: &AppContext,
        overdue: &OverdueOrders,
        lnd_reachable: bool,
        now: i64,
    ) -> OverdueVerdict {
        let started = Instant::now();
        let deadline = self.payout_lookup_timeout;
        let grace_secs = crate::scheduler::reconcile_grace_secs(&ctx.settings().lightning);
        let needs_lnd = lnd_reachable
            && overdue
                .orders
                .iter()
                .any(|order| order.payout_hash.is_some());
        #[cfg(test)]
        if let Some(stub) = self.payout_lookup.as_deref_mut() {
            let client = needs_lnd.then_some(stub);
            return judge_overdue(
                overdue,
                ctx.health_stats(),
                client,
                now,
                deadline,
                grace_secs,
            )
            .await;
        }
        let client = if needs_lnd {
            self.lnd_client(deadline).await
        } else {
            None
        };
        let remaining = deadline.saturating_sub(started.elapsed());
        let verdict = judge_overdue(
            overdue,
            ctx.health_stats(),
            client,
            now,
            remaining,
            grace_secs,
        )
        .await;
        if verdict.lookup_failed {
            self.ln_client = None;
        }
        verdict
    }

    /// Track the relay outage and persist it when it changes.
    async fn observe_relays(
        &mut self,
        pool: &SqlitePool,
        database_ok: bool,
        deadline: Duration,
        connected: usize,
        now: i64,
    ) {
        let current = self.current_outage();
        if let Some(outage) = current.observe(self.had_relay_connection, connected, now) {
            if outage.ended_at.is_none() {
                warn!("Lost every relay connection");
            } else {
                info!("A relay is connected again after an outage");
            }
            self.pending_outage = Some(outage);
            self.outage_unpublished = true;
        }
        if let Some(outage) = self.pending_outage {
            if bounded_db(database_ok, deadline, "saving the relay outage", async {
                save_relay_outage(pool, outage).await
            })
            .await
            .is_some()
            {
                self.persisted.relay_outage = outage;
                self.pending_outage = None;
            } else {
                error!("Could not persist the relay outage; retrying at the next evaluation");
            }
        }
        if connected > 0 {
            self.had_relay_connection = true;
        }
    }

    /// The relay outage as it stands, saved or not.
    fn current_outage(&self) -> crate::app::health::event::RelayOutage {
        self.pending_outage.unwrap_or(self.persisted.relay_outage)
    }

    /// Collect every fact and evaluate the checks at `now`.
    pub async fn evaluate(&mut self, ctx: &AppContext, now: i64) -> Evaluation {
        let pool = ctx.pool();
        let settings = ctx.settings();
        let lightning = !settings.cashu.as_ref().is_some_and(|cashu| cashu.enabled);

        // Relays.
        let relays = ctx.nostr_client().relays().await;
        let configured = relays.len();
        let connected = relays
            .values()
            .filter(|relay| relay.status().is_connected())
            .count();
        self.relays_missing_since =
            relays_missing_since(self.relays_missing_since, configured, connected, now);

        // Database: probed first, and every later read is skipped if it did
        // not answer. The probe and all the reads share one time budget, so
        // the evaluation spends at most `db_timeout` on the database.
        let budget = DbBudget::new(self.db_timeout);
        let database_ok = database_answers(pool, budget.remaining()).await;
        self.observe_relays(pool, database_ok, budget.remaining(), connected, now)
            .await;

        // Maintenance.
        let maintenance_enabled = ctx.maintenance().is_enabled();
        let maintenance_reason = bounded_db(
            database_ok,
            budget.remaining(),
            "maintenance reason",
            async { ctx.maintenance().reason(pool).await },
        )
        .await;
        let maintenance_reason_read = maintenance_reason.is_some();
        let maintenance_reason = maintenance_reason.flatten();

        let mut checks: Vec<(CheckName, CheckState)> = Vec::with_capacity(4);
        let mut lnd_content = None;
        let mut payouts_content = None;
        let mut dev_fee_content = None;
        let mut lnd_tags = None;

        if lightning {
            let fail_after = settings.health.lnd_unsynced_fail_after;
            let snapshot = ctx.lnd_sync().snapshot();
            let lnd_reachable = snapshot.sync_check(now, fail_after) != CheckState::Unknown;
            let networks = LN_STATUS.get().map(|status| status.networks.clone());

            // Every database fact first, LND after: the LND calls have their
            // own deadlines, and one that runs out of time must not leave the
            // database reads without budget (Catrya, Codex and CodeRabbit on
            // #1169).
            let window = ctx.health_stats().payout_window(now);
            let payment_attempts = i64::from(settings.lightning.payment_attempts);
            let rows = bounded_db(database_ok, budget.remaining(), "payout query", async {
                payout_rows(pool, payment_attempts, now).await
            })
            .await;
            let overdue = bounded_db(
                database_ok,
                budget.remaining(),
                "overdue payout query",
                async { overdue_orders(pool, payment_attempts, now).await },
            )
            .await;
            // A success whose write failed is still known in memory; retry
            // persisting it, and report the newer of the two.
            if database_ok
                && tokio::time::timeout(
                    budget.remaining(),
                    ctx.health_stats().persist_last_success(pool),
                )
                .await
                .is_err()
            {
                warn!("Health event: saving the last payout time did not finish in time");
            }
            let last_success = bounded_db(
                database_ok,
                budget.remaining(),
                "last payout query",
                async { last_payout_success_at(pool).await },
            )
            .await
            .map(|stored| stored.max(ctx.health_stats().last_success_in_memory()));
            let pays_dev_fee = settings.mostro.dev_fee_percentage > 0.0
                && networks.as_deref().is_some_and(dev_fee_payments_enabled);
            if pays_dev_fee {
                dev_fee_content = Some(DevFeeContent {
                    pending: bounded_db(database_ok, budget.remaining(), "dev fee query", async {
                        dev_fee_pending(pool).await
                    })
                    .await,
                    failed_1h: dev_fee_failures_1h(now),
                });
            }
            let channels = if !lnd_reachable {
                None
            } else {
                self.channel_facts().await
            };
            let fallback = networks
                .as_ref()
                .and_then(|n| n.first().map(String::as_str));
            let (content, tags) = lnd_view(&snapshot, channels, fallback, now, fail_after);
            lnd_content = Some(content);
            lnd_tags = tags;
            checks.push((CheckName::LndSync, snapshot.sync_check(now, fail_after)));

            let verdict = match &overdue {
                Some(overdue) => Some(self.overdue_verdict(ctx, overdue, lnd_reachable, now).await),
                None => None,
            };
            let facts = match (rows, last_success, verdict) {
                (Some(rows), Some(last_success_at), Some(verdict)) => {
                    Some(PayoutFacts::from_window(
                        &window,
                        last_success_at,
                        verdict.oldest_age_secs,
                        rows.stale_settled_unpaid,
                    ))
                }
                _ => None,
            };
            checks.push((CheckName::Payouts, payouts_check(facts.as_ref(), now)));
            payouts_content = Some(PayoutsContent {
                window_secs: WINDOW_SECS,
                payouts_succeeded_1h: window.succeeded,
                payouts_failed_1h: window.failed,
                payouts_failed_orders_1h: window.failed_orders,
                failure_reasons_1h: window.failure_reasons,
                last_payout_success_at: last_success.flatten(),
                settled_unpaid_orders: rows.map(|r| r.settled_unpaid),
                stale_settled_unpaid_orders: rows.map(|r| r.stale_settled_unpaid),
                oldest_settled_unpaid_order_age_secs: rows
                    .and_then(|r| r.oldest_settled_unpaid_age_secs),
                awaiting_buyer_invoice_orders: rows.map(|r| r.awaiting_buyer_invoice),
                waiting_on_payee_orders: verdict.and_then(|v| v.waiting_on_payee),
                payee_side_failed_1h: window.payee_side_failed,
            });
        }
        if let Some(cashu) = settings.cashu.as_ref().filter(|cashu| cashu.enabled) {
            use crate::app::health::cashu_mint::{escrow_mints, mints_to_probe, probe_mints};
            // The probe set is the allowlist plus the mints holding escrow,
            // read within the shared database budget: without that read,
            // which mints to probe is unknown. The network probes have their
            // own bound.
            let mints = bounded_db(database_ok, budget.remaining(), "escrow mints", async {
                escrow_mints(pool).await
            })
            .await
            .map(|escrow| mints_to_probe(&cashu.mint_urls, escrow));
            let state = match mints {
                Some(mints) => tokio::time::timeout(CASHU_MINT_PROBE_TIMEOUT, probe_mints(&mints))
                    .await
                    .unwrap_or(CheckState::Unknown),
                None => CheckState::Unknown,
            };
            checks.push((CheckName::CashuMint, state));
        }
        checks.push((
            CheckName::Relays,
            relays_check(configured, connected, self.relays_missing_since, now),
        ));
        checks.push((CheckName::Database, database_check(database_ok)));

        let status = derive_status(&checks, maintenance_enabled);
        let report = HealthReport {
            status,
            checks: checks
                .iter()
                .map(|(name, state)| (*name, *state, self.tracker.update(*name, *state, now)))
                .collect(),
            escrow_mode: if lightning { "lightning" } else { "cashu" },
            lnd: lnd_tags,
            maintenance: maintenance_enabled,
            instance_name: settings.mostro.name.clone(),
            interval: self.interval,
        };
        let content = HealthContent {
            v: CONTENT_VERSION,
            generated_at: now,
            lnd: lnd_content,
            payouts: payouts_content,
            dev_fee: dev_fee_content,
            relays: RelaysContent {
                configured: configured as u64,
                connected: connected as u64,
                last_outage_started_at: self.current_outage().started_at,
                last_outage_ended_at: self.current_outage().ended_at,
            },
            maintenance: MaintenanceContent {
                enabled: maintenance_enabled,
                reason: maintenance_reason,
            },
        };
        Evaluation {
            report,
            content,
            maintenance_reason_read,
        }
    }

    /// Whether `evaluation` must be published now.
    fn should_publish(&self, evaluation: &Evaluation) -> bool {
        let Some(last) = self.last_publish else {
            return true;
        };
        let elapsed = last.elapsed();
        if elapsed >= Duration::from_secs(self.interval) {
            return true;
        }
        let changed = self
            .last_signature
            .as_ref()
            .is_none_or(|published| evaluation.signature().differs_from(published))
            || self.outage_unpublished;
        changed && elapsed >= Duration::from_secs(MIN_REPUBLISH_SECS)
    }

    /// Stamp, persist, sign and send.
    async fn publish(&mut self, ctx: &AppContext, evaluation: &Evaluation, now: i64) {
        let (stamp, ahead) = next_stamp(self.persisted.last_stamp, now);
        if ahead {
            error!(
                "Health event created_at {} is more than 300s ahead of the clock ({now}): \
                 the host clock moved backwards. Readers reject the event until it catches up",
                stamp.created_at
            );
        }
        // Persisted before signing: an event whose stamp is not durable could
        // be followed, after a restart, by one that repeats its `seq` or moves
        // `created_at` back. Skip it; the next evaluation tries again.
        if bounded_db(true, self.db_timeout, "saving seq/created_at", async {
            save_stamp(ctx.pool(), stamp).await
        })
        .await
        .is_none()
        {
            error!(
                "Could not persist the health event seq/created_at; not publishing seq {}",
                stamp.seq
            );
            return;
        }
        self.persisted.last_stamp = Some(stamp);

        let mut recipient = self.recipient;
        let payload = match serde_json::to_string(&evaluation.content) {
            Ok(payload) if payload.len() <= MAX_CONTENT_BYTES => payload,
            Ok(payload) => {
                error!(
                    "Health event payload is {} bytes, over the {MAX_CONTENT_BYTES}-byte limit; \
                     publishing the public tags only",
                    payload.len()
                );
                recipient = None;
                String::new()
            }
            Err(e) => {
                error!("Could not serialize the health event payload: {e}");
                recipient = None;
                String::new()
            }
        };
        let event = match build_health_event(
            ctx.keys(),
            &evaluation.report,
            stamp,
            &payload,
            recipient.as_ref(),
        ) {
            Ok(event) => event,
            Err(e) => return error!("Could not build the health event: {e}"),
        };
        // Only a send at least one relay accepted counts as published: a
        // failed one is retried at the next evaluation instead of waiting a
        // whole interval. Resolves at the first acceptance, so a relay that
        // never answers does not hold the loop for its full ack timeout (the
        // other relays still get the event).
        let seq = stamp.seq;
        match crate::publish::send_event_first_ack(ctx.nostr_client(), &event, move |report| {
            if !report.failed.is_empty() {
                warn!(
                    "Health event seq {seq}: {} relay(s) did not accept it: {:?}",
                    report.failed.len(),
                    report.failed
                );
            }
        })
        .await
        {
            Ok(()) => {
                info!(
                    "Published health event: status {}, seq {}",
                    evaluation.report.status.as_str(),
                    stamp.seq
                );
                self.last_publish = Some(Instant::now());
                self.outage_unpublished = false;
                self.last_signature = Some(evaluation.signature());
            }
            Err(e) => warn!(
                "No relay accepted the health event (seq {}): {e}; retrying next evaluation",
                stamp.seq
            ),
        }
    }

    /// Evaluate and publish if due.
    pub async fn tick(&mut self, ctx: &AppContext) {
        if !self.load_persisted_state(ctx).await {
            return;
        }
        let now = Utc::now().timestamp();
        let evaluation = self.evaluate(ctx, now).await;
        if !has_a_relay(&evaluation) {
            // Nobody to publish to. Publishing anyway would only report a
            // relay outage that is already over by the time a connection
            // carries it (at boot, the first evaluation runs before the
            // relays connect). Readers see the event go stale instead, and
            // the outage reaches the watchdog through `relays.last_outage_*`.
            return;
        }
        if self.should_publish(&evaluation) {
            self.publish(ctx, &evaluation, now).await;
        }
    }
}

/// Whether at least one relay was connected when `evaluation` was made.
fn has_a_relay(evaluation: &Evaluation) -> bool {
    evaluation
        .report
        .checks
        .iter()
        .any(|(name, state, _)| *name == CheckName::Relays && *state != CheckState::Fail)
}

/// The job loop. Returns at once when `[health].enabled = false`.
pub async fn run_health_publisher(ctx: AppContext) {
    if !ctx.settings().health.enabled {
        return info!("Health event disabled ([health].enabled = false)");
    }
    let mut publisher = Publisher::new(&ctx).await;
    if publisher.interval != DEFAULT_HEALTH_INTERVAL {
        info!("Health event every {}s", publisher.interval);
    }
    // Evaluations run on a fixed grid of `EVALUATION_SECS`, whatever a tick
    // took: a probe that ran to its timeout (LND, a mint, the database) must
    // not push every later evaluation back by that much, or the advertised
    // cadence and the publication interval drift (Codex review on #1066). A
    // tick longer than the period skips the grid points it covered instead
    // of running them back to back.
    let mut cadence = tokio::time::interval(Duration::from_secs(EVALUATION_SECS));
    cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The first tick of an interval resolves at once; the first evaluation is
    // run explicitly below, so consume it.
    cadence.tick().await;
    loop {
        publisher.tick(&ctx).await;
        tokio::select! {
            _ = cadence.tick() => {}
            _ = ctx.maintenance().health_changed() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::context::test_utils::{test_settings, TestContextBuilder};
    use crate::app::health::lnd_sync::{LndObservation, LndSyncState};
    use std::sync::Arc;

    const NOW: i64 = 1_792_000_000;

    async fn pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    fn observation(synced: bool, network: Option<&str>) -> LndObservation {
        LndObservation {
            synced_to_chain: synced,
            block_height: 971_349,
            best_header_timestamp: NOW - 30,
            network: network.map(str::to_string),
            peers: 19,
            channels_active: 8,
            channels_inactive: 1,
            channels_pending: 0,
        }
    }

    #[test]
    fn interval_is_clamped_to_the_protocol_range() {
        assert_eq!(resolve_interval(60), 60);
        assert_eq!(resolve_interval(30), 30);
        assert_eq!(resolve_interval(3_600), 3_600);
        assert_eq!(resolve_interval(5), 30);
        assert_eq!(resolve_interval(86_400), 3_600);
    }

    #[test]
    fn recipient_accepts_hex_and_npub_and_ignores_garbage() {
        use nostr_sdk::prelude::{Keys, ToBech32};
        let key = Keys::generate().public_key();
        assert_eq!(resolve_recipient(""), None);
        assert_eq!(resolve_recipient("  "), None);
        assert_eq!(resolve_recipient(&key.to_hex()), Some(key));
        assert_eq!(resolve_recipient(&key.to_bech32().unwrap()), Some(key));
        assert_eq!(resolve_recipient("not-a-key"), None);
    }

    #[test]
    fn lnd_view_of_a_synced_node() {
        let state = LndSyncState::new();
        state.observe(observation(true, Some("mainnet")), NOW);
        let channels = ChannelFacts {
            outbound_liquidity_sats: 52_341_870,
            inbound_liquidity_sats: 13_874_104,
            pending_htlcs: 2,
            nearest_htlc_expiration_height: Some(971_640),
        };
        let (content, tags) = lnd_view(&state.snapshot(), Some(channels), None, NOW, 600);
        assert!(content.reachable);
        assert_eq!(content.synced_to_chain, Some(true));
        assert_eq!(content.unsynced_since, None, "null while synced");
        assert_eq!(content.nearest_htlc_expiry_blocks, Some(291));
        assert_eq!(content.outbound_liquidity_sats, Some(52_341_870));
        assert_eq!(
            tags,
            Some(LndTags {
                block_height: 971_349,
                synced_to_chain: true,
                network: "mainnet".to_string()
            })
        );
    }

    #[test]
    fn lnd_view_of_an_unsynced_node_reports_since_when() {
        let state = LndSyncState::new();
        state.observe(observation(false, Some("mainnet")), NOW - 900);
        state.observe(observation(false, Some("mainnet")), NOW);
        let (content, _) = lnd_view(&state.snapshot(), None, None, NOW, 600);
        assert_eq!(content.synced_to_chain, Some(false));
        assert_eq!(content.unsynced_since, Some(NOW - 900));
        // ListChannels failed: those fields are unknown, the rest is known.
        assert_eq!(content.outbound_liquidity_sats, None);
        assert_eq!(content.pending_htlcs, None);
        assert_eq!(content.peers, Some(19));
    }

    #[test]
    fn lnd_view_of_an_unreachable_node_has_no_tags() {
        let state = LndSyncState::new();
        state.observe(observation(true, Some("mainnet")), NOW - 30);
        state.observe_unreachable(NOW);
        let (content, tags) = lnd_view(&state.snapshot(), None, None, NOW, 600);
        assert_eq!(content, LndContent::unreachable());
        assert_eq!(tags, None);
    }

    #[test]
    fn lnd_view_falls_back_to_the_boot_network() {
        let state = LndSyncState::new();
        state.observe(observation(true, None), NOW);
        let (_, tags) = lnd_view(&state.snapshot(), None, Some("regtest"), NOW, 600);
        assert_eq!(tags.map(|t| t.network).as_deref(), Some("regtest"));
    }

    async fn insert(pool: &SqlitePool, status: &str, failed: bool, attempts: i64, settled_at: i64) {
        sqlx::query(
            "INSERT INTO orders (id, kind, event_id, status, premium, payment_method, amount, \
             fiat_code, fiat_amount, created_at, expires_at, failed_payment, payment_attempts, \
             invoice_held_at, hold_settled_at) \
             VALUES (?, 'sell', 'e', ?, 0, 'cash', 1000, 'USD', 10, 0, 0, ?, ?, ?, ?)",
        )
        .bind(uuid::Uuid::new_v4())
        .bind(status)
        .bind(failed)
        .bind(attempts)
        .bind(settled_at - 3_600)
        .bind(settled_at)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn payout_rows_split_settled_orders_by_who_they_wait_on() {
        let pool = pool().await;
        // Still being paid by the daemon (one deferred, one retrying).
        insert(&pool, "settled-hold-invoice", false, 0, NOW - 1_000).await;
        insert(&pool, "settled-hold-invoice", true, 1, NOW - 5_000).await;
        // Attempts used up: waiting on the buyer's new invoice.
        insert(&pool, "settled-hold-invoice", true, 3, NOW - 90_000).await;
        // Not settled-hold-invoice.
        insert(&pool, "success", false, 0, NOW - 100_000).await;

        let rows = payout_rows(&pool, 3, NOW).await.unwrap();
        assert_eq!(
            rows,
            PayoutRows {
                settled_unpaid: 2,
                stale_settled_unpaid: 0,
                oldest_settled_unpaid_age_secs: Some(5_000),
                awaiting_buyer_invoice: 1,
            }
        );
    }

    /// Codex review on #1066: the queries the health event runs every 15 s
    /// use an index instead of scanning every order.
    #[tokio::test]
    async fn health_queries_use_an_index() {
        let pool = pool().await;
        for (query, binds) in [(PAYOUT_ROWS_QUERY, 3), (DEV_FEE_PENDING_QUERY, 0)] {
            let mut explain = sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(
                format!("EXPLAIN QUERY PLAN {query}"),
            ));
            if binds == 3 {
                explain = explain
                    .bind("settled-hold-invoice")
                    .bind(3_i64)
                    .bind(NOW - PAYOUTS_STALE_SECS);
            }
            let plan: Vec<String> = explain
                .fetch_all(&pool)
                .await
                .unwrap()
                .into_iter()
                .map(|(_, _, _, detail)| detail)
                .collect();
            assert!(
                plan.iter()
                    .any(|d| d.contains("USING INDEX") || d.contains("USING COVERING INDEX")),
                "{query}: {plan:?}"
            );
            assert!(
                !plan.iter().any(|d| d.starts_with("SCAN orders")),
                "{query}: {plan:?}"
            );
        }
    }

    /// Staging, 2026-10-15: four orders settled months earlier on a previous
    /// node sat in `settled-hold-invoice` with no attempt recorded. They
    /// made the oldest settled unpaid order months old at every evaluation,
    /// so `payouts` never left `warn` and failed on any quiet two hours.
    #[tokio::test]
    async fn payout_rows_leave_stale_settled_orders_out_of_the_oldest_age() {
        let pool = pool().await;
        insert(
            &pool,
            "settled-hold-invoice",
            false,
            0,
            NOW - PAYOUTS_STALE_SECS - 1,
        )
        .await;
        insert(&pool, "settled-hold-invoice", false, 0, NOW - 1_000).await;

        let rows = payout_rows(&pool, 3, NOW).await.unwrap();
        assert_eq!(
            rows,
            PayoutRows {
                settled_unpaid: 2,
                stale_settled_unpaid: 1,
                oldest_settled_unpaid_age_secs: Some(1_000),
                awaiting_buyer_invoice: 0,
            }
        );

        // Only residue left: nothing for the check to watch.
        sqlx::query("DELETE FROM orders WHERE hold_settled_at = ?")
            .bind(NOW - 1_000)
            .execute(&pool)
            .await
            .unwrap();
        let rows = payout_rows(&pool, 3, NOW).await.unwrap();
        assert_eq!(rows.settled_unpaid, 1);
        assert_eq!(rows.stale_settled_unpaid, 1);
        assert_eq!(rows.oldest_settled_unpaid_age_secs, None);
    }

    /// Codex and ToRyVand on #1071: age alone does not make an order
    /// residue. One that `job_retry_failed_payments` still retries, or one
    /// with a payout in flight for reconciliation to settle, is the daemon's
    /// to pay however old it is.
    #[tokio::test]
    async fn payout_rows_keep_old_orders_the_daemon_still_pays() {
        let old = NOW - PAYOUTS_STALE_SECS - 1;
        // (case, failed_payment, payment_attempts, payout in flight)
        let cases = [
            ("retryable", true, 1, false),
            ("in flight, never failed", false, 0, true),
            ("in flight after the last attempt", true, 3, true),
        ];
        for (case, failed, attempts, in_flight) in cases {
            let pool = pool().await;
            insert(&pool, "settled-hold-invoice", failed, attempts, old).await;
            if in_flight {
                sqlx::query("UPDATE orders SET payout_payment_hash = 'h'")
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            let rows = payout_rows(&pool, 3, NOW).await.unwrap();
            assert_eq!(
                rows,
                PayoutRows {
                    settled_unpaid: 1,
                    stale_settled_unpaid: 0,
                    oldest_settled_unpaid_age_secs: Some(PAYOUTS_STALE_SECS + 1),
                    awaiting_buyer_invoice: 0,
                },
                "{case}"
            );
        }
    }

    #[tokio::test]
    async fn payout_rows_without_settled_orders() {
        let pool = pool().await;
        assert_eq!(
            payout_rows(&pool, 3, NOW).await.unwrap(),
            PayoutRows::default()
        );
    }

    /// Codex review on #1066: once the database probe times out, the reads
    /// that depend on it are skipped, so the evaluation finishes within one
    /// probe's timeout and reports `database = fail` with unknown metrics.
    #[tokio::test]
    async fn a_stuck_database_does_not_hold_the_evaluation_back() {
        use sqlx::sqlite::SqlitePoolOptions;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool.clone()))
            .with_settings(test_settings())
            .build();
        let mut publisher = Publisher::new(&ctx).await;
        publisher.db_timeout = Duration::from_millis(100);
        // Every connection is taken: each query would wait on the pool.
        let _held = pool.acquire().await.unwrap();

        let started = Instant::now();
        let evaluation = publisher.evaluate(&ctx, NOW).await;

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
        let state = |name: CheckName| {
            evaluation
                .report
                .checks
                .iter()
                .find(|(n, _, _)| *n == name)
                .map(|(_, s, _)| *s)
        };
        assert_eq!(state(CheckName::Database), Some(CheckState::Fail));
        assert_eq!(state(CheckName::Payouts), Some(CheckState::Unknown));
        let payouts = evaluation.content.payouts.expect("an object on lightning");
        assert_eq!(payouts.settled_unpaid_orders, None);
        assert_eq!(payouts.awaiting_buyer_invoice_orders, None);
        assert_eq!(payouts.last_payout_success_at, None);
    }

    /// Codex review on #1066: a send no relay accepts is not a publication,
    /// so the next evaluation retries instead of waiting a whole interval.
    #[tokio::test]
    async fn a_rejected_send_is_retried_at_the_next_evaluation() {
        use nostr_sdk::local_relay::{LocalRelay, WritePolicy, WritePolicyResult};
        use nostr_sdk::prelude::{Client, Event, Keys, MachineReadablePrefix};
        use std::future::Future;
        use std::net::SocketAddr;
        use std::pin::Pin;

        #[derive(Debug)]
        struct RejectAll;
        impl WritePolicy for RejectAll {
            fn admit_event<'a>(
                &'a self,
                _event: &'a Event,
                _addr: &'a SocketAddr,
            ) -> Pin<Box<dyn Future<Output = WritePolicyResult> + Send + 'a>> {
                Box::pin(async {
                    WritePolicyResult::Reject {
                        prefix: MachineReadablePrefix::Blocked,
                        message: "no".into(),
                        status: false,
                    }
                })
            }
        }

        crate::config::init_test_nostr_keys();
        let _ = crate::config::MOSTRO_CONFIG.set(test_settings());
        let relay = LocalRelay::builder().write_policy(RejectAll).build();
        relay.run().await.expect("run relay");
        let client = Client::default();
        client.add_relay(relay.url().await).await.unwrap();
        client.connect().and_wait(Duration::from_secs(5)).await;
        let pool = pool().await;
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool))
            .with_settings(test_settings())
            .with_nostr_client(client)
            .with_keys(Keys::generate())
            .build();
        let mut publisher = Publisher::new(&ctx).await;

        publisher.tick(&ctx).await;

        assert!(publisher.last_publish.is_none(), "not counted as published");
        let evaluation = publisher.evaluate(&ctx, NOW).await;
        assert!(publisher.should_publish(&evaluation), "retried next time");
    }

    /// A connected client on a fresh mock relay, and a context using it.
    async fn relay_ctx(
        pool: &SqlitePool,
    ) -> (
        AppContext,
        nostr_sdk::prelude::Client,
        nostr_sdk::local_relay::MockRelay,
    ) {
        use nostr_sdk::local_relay::MockRelay;
        use nostr_sdk::prelude::{Client, Keys};
        crate::config::init_test_nostr_keys();
        let _ = crate::config::MOSTRO_CONFIG.set(test_settings());
        let relay = MockRelay::run().await.expect("mock relay");
        let client = Client::default();
        client.add_relay(relay.url().await).await.unwrap();
        client.connect().and_wait(Duration::from_secs(5)).await;
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool.clone()))
            .with_settings(test_settings())
            .with_nostr_client(client.clone())
            .with_keys(Keys::generate())
            .build();
        (ctx, client, relay)
    }

    async fn published_seqs(client: &nostr_sdk::prelude::Client, ctx: &AppContext) -> Vec<String> {
        use nostr_sdk::prelude::{Filter, Kind};
        client
            .fetch_events(
                Filter::new()
                    .kind(Kind::Custom(38389))
                    .author(ctx.keys().public_key()),
            )
            .timeout(Duration::from_secs(5))
            .await
            .unwrap()
            .iter()
            .filter_map(|event| {
                event
                    .tags
                    .iter()
                    .map(|t| t.as_slice())
                    .find(|t| t[0] == "seq")
                    .map(|t| t[1].clone())
            })
            .collect()
    }

    /// Codex review on #1066: a read error is not an empty database. The
    /// publisher waits until the stored seq loads and then continues it.
    #[tokio::test]
    async fn nothing_is_published_until_the_stored_seq_loads() {
        let pool = pool().await;
        save_stamp(
            &pool,
            crate::app::health::event::Stamp {
                seq: 41,
                created_at: NOW,
            },
        )
        .await
        .unwrap();
        sqlx::query("ALTER TABLE daemon_state RENAME TO daemon_state_away")
            .execute(&pool)
            .await
            .unwrap();
        let (ctx, client, _relay) = relay_ctx(&pool).await;
        let mut publisher = Publisher::new(&ctx).await;
        publisher.db_timeout = Duration::from_millis(200);

        publisher.tick(&ctx).await;
        assert!(
            publisher.last_publish.is_none(),
            "unreadable state: no event"
        );

        sqlx::query("ALTER TABLE daemon_state_away RENAME TO daemon_state")
            .execute(&pool)
            .await
            .unwrap();
        publisher.tick(&ctx).await;
        assert_eq!(published_seqs(&client, &ctx).await, vec!["42".to_string()]);
    }

    /// Codex review on #1066: an event whose stamp could not be saved is not
    /// sent, so a restart can never repeat its seq.
    #[tokio::test]
    async fn nothing_is_sent_when_the_stamp_cannot_be_saved() {
        let pool = pool().await;
        let (ctx, client, _relay) = relay_ctx(&pool).await;
        let mut publisher = Publisher::new(&ctx).await;
        for stmt in [
            "CREATE TRIGGER no_seq_insert BEFORE INSERT ON daemon_state \
             WHEN NEW.key = 'health_seq' BEGIN SELECT RAISE(ABORT, 'injected'); END",
            "CREATE TRIGGER no_seq_update BEFORE UPDATE ON daemon_state \
             WHEN NEW.key = 'health_seq' BEGIN SELECT RAISE(ABORT, 'injected'); END",
        ] {
            sqlx::query(stmt).execute(&pool).await.unwrap();
        }

        publisher.tick(&ctx).await;
        assert!(publisher.last_publish.is_none());
        assert_eq!(publisher.persisted.last_stamp, None);
        assert!(published_seqs(&client, &ctx).await.is_empty());

        for stmt in ["DROP TRIGGER no_seq_insert", "DROP TRIGGER no_seq_update"] {
            sqlx::query(stmt).execute(&pool).await.unwrap();
        }
        publisher.tick(&ctx).await;
        assert_eq!(published_seqs(&client, &ctx).await, vec!["1".to_string()]);
        assert_eq!(
            load_persisted(&pool)
                .await
                .unwrap()
                .last_stamp
                .map(|s| s.seq),
            Some(1)
        );
    }

    /// Codex review on #1066: an outage transition whose write fails stays
    /// pending, keeps its start time and is saved once the database is back.
    #[tokio::test]
    async fn an_unsaved_relay_outage_is_retried_with_its_start_time() {
        let pool = pool().await;
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool.clone()))
            .with_settings(test_settings())
            .build();
        let mut publisher = Publisher::new(&ctx).await;
        publisher.had_relay_connection = true;
        let block = "CREATE TRIGGER no_outage BEFORE INSERT ON daemon_state \
             WHEN NEW.key = 'health_relay_outage_started_at' \
             BEGIN SELECT RAISE(ABORT, 'injected'); END";
        sqlx::query(block).execute(&pool).await.unwrap();

        // The last relay is lost while the write fails.
        let first = publisher.evaluate(&ctx, NOW).await;
        assert_eq!(first.content.relays.last_outage_started_at, Some(NOW));
        assert_eq!(
            load_persisted(&pool).await.unwrap().relay_outage.started_at,
            None
        );

        // Still down, database back: the original start time is saved.
        sqlx::query("DROP TRIGGER no_outage")
            .execute(&pool)
            .await
            .unwrap();
        let second = publisher.evaluate(&ctx, NOW + 15).await;
        assert_eq!(second.content.relays.last_outage_started_at, Some(NOW));
        assert_eq!(
            load_persisted(&pool).await.unwrap().relay_outage.started_at,
            Some(NOW)
        );
        assert!(publisher.pending_outage.is_none());
    }

    /// Codex review on #1066: a success whose write failed still counts for
    /// the `payouts` check and the content.
    #[tokio::test]
    async fn the_latest_success_in_memory_is_reported() {
        let pool = pool().await;
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool.clone()))
            .with_settings(test_settings())
            .build();
        let block = "CREATE TRIGGER no_last_success BEFORE INSERT ON daemon_state \
             WHEN NEW.key = 'health_last_payout_success_at' \
             BEGIN SELECT RAISE(ABORT, 'injected'); END";
        sqlx::query(block).execute(&pool).await.unwrap();
        ctx.health_stats()
            .record_payout_success(NOW - 60, uuid::Uuid::new_v4());
        let mut publisher = Publisher::new(&ctx).await;

        let evaluation = publisher.evaluate(&ctx, NOW).await;

        let payouts = evaluation.content.payouts.unwrap();
        assert_eq!(payouts.last_payout_success_at, Some(NOW - 60));
    }

    /// Codex review on #1066: on an open Cashu node the mint list is read
    /// within the shared database budget, not under its own 15 s timeout.
    #[tokio::test]
    async fn an_open_cashu_nodes_mint_read_stays_in_the_budget() {
        use sqlx::sqlite::SqlitePoolOptions;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let mut settings = test_settings();
        settings.cashu = Some(crate::config::types::CashuSettings {
            enabled: true,
            ..Default::default()
        });
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool.clone()))
            .with_settings(settings)
            .build();
        let mut publisher = Publisher::new(&ctx).await;
        publisher.db_timeout = Duration::from_millis(100);
        let _held = pool.acquire().await.unwrap();

        let started = Instant::now();
        let evaluation = publisher.evaluate(&ctx, NOW).await;

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        let mint = evaluation
            .report
            .checks
            .iter()
            .find(|(name, _, _)| *name == CheckName::CashuMint)
            .map(|(_, state, _)| *state);
        assert_eq!(
            mint,
            Some(CheckState::Unknown),
            "which mints to probe is unknown"
        );
    }

    /// Codex review on #1066: a relay that never acknowledges must not hold
    /// the publication for its full ack timeout when another relay accepted.
    #[tokio::test]
    async fn a_silent_relay_does_not_delay_the_publication() {
        use nostr_sdk::local_relay::{LocalRelay, MockRelay, WritePolicy, WritePolicyResult};
        use nostr_sdk::prelude::{Client, Event, Keys};
        use std::future::Future;
        use std::net::SocketAddr;
        use std::pin::Pin;

        #[derive(Debug)]
        struct NeverAnswers;
        impl WritePolicy for NeverAnswers {
            fn admit_event<'a>(
                &'a self,
                _event: &'a Event,
                _addr: &'a SocketAddr,
            ) -> Pin<Box<dyn Future<Output = WritePolicyResult> + Send + 'a>> {
                Box::pin(std::future::pending())
            }
        }

        crate::config::init_test_nostr_keys();
        let _ = crate::config::MOSTRO_CONFIG.set(test_settings());
        let healthy = MockRelay::run().await.expect("mock relay");
        let silent = LocalRelay::builder().write_policy(NeverAnswers).build();
        silent.run().await.expect("silent relay");
        let client = Client::default();
        client.add_relay(healthy.url().await).await.unwrap();
        client.add_relay(silent.url().await).await.unwrap();
        client.connect().and_wait(Duration::from_secs(5)).await;
        let pool = pool().await;
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool))
            .with_settings(test_settings())
            .with_nostr_client(client)
            .with_keys(Keys::generate())
            .build();
        let mut publisher = Publisher::new(&ctx).await;

        let started = Instant::now();
        publisher.tick(&ctx).await;

        assert!(
            publisher.last_publish.is_some(),
            "published via the healthy relay"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "did not wait for the silent relay: {:?}",
            started.elapsed()
        );
    }

    /// Relays drop and reconnect on their own: one missing for a moment must
    /// not make the instance degraded, one that stays missing must.
    #[tokio::test]
    async fn a_relay_missing_for_a_moment_is_not_a_warning() {
        use nostr_sdk::local_relay::MockRelay;
        use nostr_sdk::prelude::{Client, Keys};
        crate::config::init_test_nostr_keys();
        let _ = crate::config::MOSTRO_CONFIG.set(test_settings());
        let healthy = MockRelay::run().await.expect("mock relay");
        let client = Client::default();
        client.add_relay(healthy.url().await).await.unwrap();
        // Nothing listens on port 1.
        client.add_relay("ws://127.0.0.1:1").await.unwrap();
        client.connect().and_wait(Duration::from_secs(5)).await;
        let pool = pool().await;
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool))
            .with_settings(test_settings())
            .with_nostr_client(client)
            .with_keys(Keys::generate())
            .build();
        let mut publisher = Publisher::new(&ctx).await;
        let relays = |evaluation: &Evaluation| {
            evaluation
                .report
                .checks
                .iter()
                .find(|(name, _, _)| *name == CheckName::Relays)
                .map(|(_, state, _)| *state)
        };

        let first = publisher.evaluate(&ctx, NOW).await;
        let five_minutes_on = publisher
            .evaluate(
                &ctx,
                NOW + crate::app::health::check::RELAYS_MISSING_WARN_AFTER_SECS,
            )
            .await;

        assert_eq!(relays(&first), Some(CheckState::Ok));
        assert_eq!(relays(&five_minutes_on), Some(CheckState::Warn));
    }

    #[tokio::test]
    async fn nothing_is_published_without_a_connected_relay() {
        // The test client has no relay: the first evaluation at boot looks
        // like this before the relays connect.
        let pool = pool().await;
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool.clone()))
            .with_settings(test_settings())
            .build();
        let mut publisher = Publisher::new(&ctx).await;

        publisher.tick(&ctx).await;

        assert!(publisher.last_publish.is_none());
        assert_eq!(load_persisted(&pool).await.unwrap().last_stamp, None);
    }

    /// A settled unpaid order `age` seconds old whose payout failed, with
    /// no payout in flight, or one in flight under `hash`.
    async fn overdue_order(pool: &SqlitePool, age: i64, hash: Option<&str>) -> uuid::Uuid {
        let id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO orders (id, kind, event_id, status, premium, payment_method, amount, \
             fiat_code, fiat_amount, created_at, expires_at, failed_payment, payment_attempts, \
             invoice_held_at, hold_settled_at, payout_payment_hash) \
             VALUES (?, 'sell', 'e', 'settled-hold-invoice', 0, 'cash', 1000, 'USD', 10, 0, 0, \
             ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(hash.is_none())
        .bind(i64::from(hash.is_none()))
        .bind(NOW - age - 3_600)
        .bind(NOW - age)
        .bind(hash)
        .execute(pool)
        .await
        .unwrap();
        id
    }

    /// Default test settings, retrying a failed payout three times.
    fn payout_settings() -> crate::config::settings::Settings {
        let mut settings = test_settings();
        settings.lightning.payment_attempts = 3;
        settings
    }

    fn payouts_state(evaluation: &Evaluation) -> CheckState {
        evaluation
            .report
            .checks
            .iter()
            .find(|(name, _, _)| *name == CheckName::Payouts)
            .map(|(_, state, _)| *state)
            .expect("a payouts check")
    }

    /// Catrya on #1169: the publisher judges the check by the overdue
    /// orders not waiting on the payee. An order whose last attempt failed
    /// at the payee's end, 40 minutes after settling, leaves the published
    /// `payouts` check `ok`, and is counted as waiting on the payee.
    #[tokio::test]
    async fn an_overdue_order_waiting_on_the_payee_leaves_the_published_check_ok() {
        use crate::lightning::failure::PayoutSide;
        let pool = pool().await;
        let id = overdue_order(&pool, 2_400, None).await;
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool))
            .with_settings(payout_settings())
            .build();
        ctx.health_stats()
            .record_payout_failure(NOW - 60, id, "error", PayoutSide::Payee);
        let mut publisher = Publisher::new(&ctx).await;

        let evaluation = publisher.evaluate(&ctx, NOW).await;

        assert_eq!(payouts_state(&evaluation), CheckState::Ok);
        let payouts = evaluation.content.payouts.expect("payouts");
        assert_eq!(payouts.waiting_on_payee_orders, Some(1));
        assert_eq!(payouts.oldest_settled_unpaid_order_age_secs, Some(2_400));
    }

    /// The same order on the node's side still warns.
    #[tokio::test]
    async fn an_overdue_order_on_the_nodes_side_still_warns() {
        use crate::lightning::failure::PayoutSide;
        let pool = pool().await;
        let id = overdue_order(&pool, 2_400, None).await;
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool))
            .with_settings(payout_settings())
            .build();
        ctx.health_stats()
            .record_payout_failure(NOW - 60, id, "error", PayoutSide::Node);
        let mut publisher = Publisher::new(&ctx).await;

        let evaluation = publisher.evaluate(&ctx, NOW).await;

        assert_eq!(payouts_state(&evaluation), CheckState::Warn);
    }

    /// LND as the publisher sees it in a test: every payout is held past
    /// our node, after `delay`.
    struct HeldPayouts {
        delay: Duration,
    }

    impl crate::app::release::PayoutStatusLookup for HeldPayouts {
        fn lookup_payment_with_proof<'a>(
            &'a mut self,
            _payment_hash: &'a [u8],
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Option<crate::app::release::PayoutLookup>,
                            mostro_core::error::MostroError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            let delay = self.delay;
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                Ok(Some((
                    crate::lightning::PaymentLookup {
                        status: fedimint_tonic_lnd::lnrpc::payment::PaymentStatus::InFlight,
                        resolved_at: None,
                        record_created_ns: None,
                        failure_reason: 0,
                        failure_side: crate::lightning::failure::PayoutSide::Node,
                        htlc_in_flight: true,
                        fee_sat: 0,
                    },
                    None,
                )))
            })
        }
    }

    /// A context whose LND is synced, for the payout lookups to run.
    fn ctx_with_lnd(pool: SqlitePool) -> AppContext {
        crate::config::init_test_nostr_keys();
        let _ = crate::config::MOSTRO_CONFIG.set(payout_settings());
        let lnd = LndSyncState::new();
        lnd.observe(observation(true, Some("regtest")), NOW);
        TestContextBuilder::new()
            .with_pool(Arc::new(pool))
            .with_settings(payout_settings())
            .build()
            .with_lnd_sync(lnd)
    }

    /// Catrya on #1169: a payout held past our node, as LND reports it,
    /// leaves the published check `ok`.
    #[tokio::test]
    async fn a_payout_lnd_reports_held_downstream_leaves_the_published_check_ok() {
        let pool = pool().await;
        overdue_order(&pool, 2_400, Some(&"a".repeat(64))).await;
        let ctx = ctx_with_lnd(pool);
        let mut publisher = Publisher::new(&ctx).await;
        publisher.payout_lookup = Some(Box::new(HeldPayouts {
            delay: Duration::ZERO,
        }));

        let evaluation = publisher.evaluate(&ctx, NOW).await;

        assert_eq!(payouts_state(&evaluation), CheckState::Ok);
        let payouts = evaluation.content.payouts.expect("payouts");
        assert_eq!(payouts.waiting_on_payee_orders, Some(1));
    }

    /// Catrya, Codex and CodeRabbit on #1169: payout lookups that use up
    /// their own deadline do not leave the database reads without budget.
    /// The order counts against the node (`warn`), the check is not
    /// `unknown`, and the last payout time is still read.
    #[tokio::test]
    async fn payout_lookups_that_run_out_of_time_leave_the_database_facts_read() {
        let pool = pool().await;
        overdue_order(&pool, 2_400, Some(&"a".repeat(64))).await;
        sqlx::query(
            "INSERT INTO daemon_state (key, value, updated_at) \
             VALUES ('health_last_payout_success_at', ?1, ?1)",
        )
        .bind(NOW - 60)
        .execute(&pool)
        .await
        .unwrap();
        let ctx = ctx_with_lnd(pool);
        let mut publisher = Publisher::new(&ctx).await;
        publisher.db_timeout = Duration::from_millis(300);
        publisher.payout_lookup_timeout = Duration::from_millis(600);
        publisher.payout_lookup = Some(Box::new(HeldPayouts {
            delay: Duration::from_secs(30),
        }));

        let evaluation = publisher.evaluate(&ctx, NOW).await;

        assert_eq!(payouts_state(&evaluation), CheckState::Warn);
        let payouts = evaluation.content.payouts.expect("payouts");
        assert_eq!(payouts.last_payout_success_at, Some(NOW - 60));
        assert_eq!(payouts.waiting_on_payee_orders, None);
    }

    #[tokio::test]
    async fn evaluate_cashu_reports_relays_and_database_only() {
        let pool = pool().await;
        let mut settings = test_settings();
        settings.cashu = Some(crate::config::types::CashuSettings {
            enabled: true,
            ..Default::default()
        });
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool))
            .with_settings(settings)
            .build();
        let mut publisher = Publisher::new(&ctx).await;

        let evaluation = publisher.evaluate(&ctx, NOW).await;

        let names: Vec<_> = evaluation
            .report
            .checks
            .iter()
            .map(|(name, _, _)| *name)
            .collect();
        assert_eq!(
            names,
            vec![CheckName::CashuMint, CheckName::Relays, CheckName::Database]
        );
        assert_eq!(evaluation.report.escrow_mode, "cashu");
        assert_eq!(evaluation.report.lnd, None);
        assert_eq!(evaluation.content.lnd, None);
        assert_eq!(evaluation.content.payouts, None);
        assert_eq!(evaluation.content.dev_fee, None);
        // No relay in a test client: the instance cannot talk to anyone.
        assert_eq!(evaluation.report.status, HealthStatus::Down);
    }

    #[tokio::test]
    async fn evaluate_lightning_with_an_unknown_lnd_is_down_but_has_objects() {
        let pool = pool().await;
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool))
            .with_settings(test_settings())
            .build();
        let mut publisher = Publisher::new(&ctx).await;

        let evaluation = publisher.evaluate(&ctx, NOW).await;

        let checks: Vec<_> = evaluation
            .report
            .checks
            .iter()
            .map(|(name, state, _)| (*name, *state))
            .collect();
        assert_eq!(checks[0], (CheckName::LndSync, CheckState::Unknown));
        assert_eq!(checks[1], (CheckName::Payouts, CheckState::Ok));
        assert_eq!(checks[3], (CheckName::Database, CheckState::Ok));
        assert_eq!(evaluation.report.status, HealthStatus::Down);
        assert_eq!(evaluation.report.escrow_mode, "lightning");
        assert_eq!(evaluation.report.lnd, None);
        // Lightning: `lnd` and `payouts` are objects even with LND unknown.
        assert_eq!(evaluation.content.lnd, Some(LndContent::unreachable()));
        let payouts = evaluation.content.payouts.expect("an object on lightning");
        assert_eq!(payouts.settled_unpaid_orders, Some(0));
        assert_eq!(payouts.awaiting_buyer_invoice_orders, Some(0));
    }

    /// End to end against a local relay: a synced Lightning instance with a
    /// watchdog key publishes a valid event whose content the watchdog can
    /// decrypt, and only once per interval.
    #[tokio::test]
    async fn publishes_a_valid_health_event_to_the_relays() {
        use nostr_sdk::local_relay::MockRelay;
        use nostr_sdk::prelude::{nip44, Client, Filter, Keys, Kind};

        // `LndConnector::new` reads the global settings; it then fails to
        // reach an LND, and the ListChannels fields are null.
        crate::config::init_test_nostr_keys();
        let _ = crate::config::MOSTRO_CONFIG.set(test_settings());
        let relay = MockRelay::run().await.expect("mock relay");
        let client = Client::default();
        client.add_relay(relay.url().await).await.unwrap();
        client.connect().and_wait(Duration::from_secs(5)).await;

        let keys = Keys::generate();
        let watchdog = Keys::generate();
        let mut settings = test_settings();
        settings.health.watchdog_pubkey = watchdog.public_key().to_hex();
        let lnd = LndSyncState::new();
        let now = Utc::now().timestamp();
        lnd.observe(observation(true, Some("regtest")), now);
        let pool = pool().await;
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool.clone()))
            .with_settings(settings)
            .with_nostr_client(client.clone())
            .with_keys(keys.clone())
            .build()
            .with_lnd_sync(lnd);

        let mut publisher = Publisher::new(&ctx).await;
        publisher.tick(&ctx).await;
        publisher.tick(&ctx).await;

        let events = client
            .fetch_events(
                Filter::new()
                    .kind(Kind::Custom(38389))
                    .author(keys.public_key()),
            )
            .timeout(Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(events.len(), 1, "one publication per interval");
        let event = events.first().unwrap();
        event.verify().unwrap();
        let tag = |name: &str| {
            event
                .tags
                .iter()
                .map(|t| t.as_slice())
                .find(|t| t[0] == name)
                .map(|t| t[1].clone())
        };
        assert_eq!(tag("d"), Some(keys.public_key().to_hex()));
        assert_eq!(tag("seq").as_deref(), Some("1"));
        assert_eq!(tag("lnd_network").as_deref(), Some("regtest"));
        assert_eq!(tag("p"), Some(watchdog.public_key().to_hex()));
        // Synced LND, one relay out of one, database fine, no payouts.
        assert_eq!(tag("status").as_deref(), Some("ok"));

        let plaintext =
            nip44::decrypt(watchdog.secret_key(), &keys.public_key(), &event.content).unwrap();
        let json: serde_json::Value = serde_json::from_str(&plaintext).unwrap();
        assert_eq!(json["v"], 1);
        assert_eq!(json["lnd"]["reachable"], true);
        assert_eq!(json["lnd"]["block_height"], 971_349);
        assert_eq!(json["relays"]["configured"], 1);
        assert_eq!(json["relays"]["connected"], 1);
        assert!(json["payouts"].is_object());
        assert_eq!(json["maintenance"]["enabled"], false);

        // seq and created_at were persisted for the next run.
        let persisted = load_persisted(&pool).await.unwrap();
        assert_eq!(persisted.last_stamp.map(|s| s.seq), Some(1));
        assert_eq!(
            persisted.last_stamp.map(|s| s.created_at),
            Some(event.created_at.as_secs() as i64)
        );
    }

    /// Codex review on #1066: an outage that began and ended between two
    /// publications leaves the checks unchanged, but it is republished
    /// promptly (still at most once per 10 s) so the watchdog learns of it.
    #[tokio::test]
    async fn an_outage_between_publications_is_republished_promptly() {
        let pool = pool().await;
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool))
            .with_settings(test_settings())
            .build();
        let mut publisher = Publisher::new(&ctx).await;
        let evaluation = publisher.evaluate(&ctx, NOW).await;
        publisher.last_signature = Some(evaluation.signature());
        publisher.last_publish = Some(Instant::now() - Duration::from_secs(MIN_REPUBLISH_SECS));
        assert!(!publisher.should_publish(&evaluation), "nothing new");

        // The last relay was lost and came back since the last publication.
        publisher.had_relay_connection = true;
        publisher.evaluate(&ctx, NOW + 1).await;
        assert!(publisher.outage_unpublished);
        assert!(publisher.should_publish(&evaluation));

        publisher.last_publish = Some(Instant::now());
        assert!(!publisher.should_publish(&evaluation), "10 s spacing holds");
    }

    /// Codex review on #1066: a new maintenance reason, set while
    /// maintenance stays on, is republished promptly; a reason that could not
    /// be read is not taken for a change.
    #[tokio::test]
    async fn a_new_maintenance_reason_is_republished_promptly() {
        let pool = pool().await;
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool.clone()))
            .with_settings(test_settings())
            .build();
        ctx.maintenance()
            .set(&pool, true, Some("upgrading LND"))
            .await
            .unwrap();
        let mut publisher = Publisher::new(&ctx).await;
        let published = publisher.evaluate(&ctx, NOW).await;
        publisher.last_signature = Some(published.signature());
        publisher.last_publish = Some(Instant::now() - Duration::from_secs(MIN_REPUBLISH_SECS));
        assert!(!publisher.should_publish(&published), "nothing new");

        ctx.maintenance()
            .set(&pool, true, Some("moving channels"))
            .await
            .unwrap();
        let new_reason = publisher.evaluate(&ctx, NOW + 1).await;
        assert!(new_reason.report.maintenance);
        assert_eq!(
            new_reason.content.maintenance.reason.as_deref(),
            Some("moving channels")
        );
        assert!(publisher.should_publish(&new_reason), "reason changed");

        let mut unread = new_reason.clone();
        unread.maintenance_reason_read = false;
        unread.content.maintenance.reason = None;
        publisher.last_signature = Some(new_reason.signature());
        assert!(
            !publisher.should_publish(&unread),
            "an unread reason is no change"
        );

        publisher.last_signature = Some(unread.signature());
        assert!(
            publisher.should_publish(&new_reason),
            "read again after a gap"
        );

        publisher.last_signature = Some(published.signature());
        publisher.last_publish = Some(Instant::now());
        assert!(!publisher.should_publish(&new_reason), "10 s spacing holds");
    }

    #[tokio::test]
    async fn a_state_change_republishes_after_ten_seconds_only() {
        let pool = pool().await;
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool))
            .with_settings(test_settings())
            .build();
        let mut publisher = Publisher::new(&ctx).await;
        let evaluation = publisher.evaluate(&ctx, NOW).await;
        assert!(publisher.should_publish(&evaluation), "first evaluation");

        publisher.last_publish = Some(Instant::now());
        publisher.last_signature = Some(evaluation.signature());
        assert!(!publisher.should_publish(&evaluation), "nothing changed");

        let mut changed = evaluation.clone();
        changed.report.maintenance = !changed.report.maintenance;
        assert!(!publisher.should_publish(&changed), "within 10s");

        publisher.last_publish = Some(Instant::now() - Duration::from_secs(MIN_REPUBLISH_SECS));
        assert!(publisher.should_publish(&changed));
        assert!(!publisher.should_publish(&evaluation));

        publisher.last_publish = Some(Instant::now() - Duration::from_secs(publisher.interval));
        assert!(publisher.should_publish(&evaluation), "interval elapsed");
    }
}
