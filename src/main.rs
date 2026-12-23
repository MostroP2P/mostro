pub mod app;
mod bitcoin_price;
pub mod cashu;
pub mod cashu_restore;
pub mod cli;
pub mod config;
pub mod db;
pub mod escrow;
pub mod flow;
pub mod lightning;
pub mod lnurl;
pub mod messages;
pub mod nip33;
pub mod price;
pub mod publish;
pub mod rpc;
pub mod scheduler;
pub mod spam_gate;
pub mod util;

/// Convenience alias mirroring the one `nostr` (pre-0.45) used to re-export
/// via `nostr_sdk::prelude::*`; nostr 0.45 dropped it, so it's recreated here
/// for the crate root and pulled into other modules via `use crate::Result;`.
pub type Result<T, E = Box<dyn std::error::Error>> = std::result::Result<T, E>;

use crate::app::context::AppContext;
use crate::app::dev_fee::{dev_fee_payments_enabled, release_all_pending_claims};
use crate::app::maintenance::{node_identity_guard, MaintenanceState, NodeIdentityDecision};
use crate::app::serbero::{serbero_guard, SerberoDecision};
use crate::app::{run, run_cashu};
use crate::cli::settings_init;
use crate::config::constants::{DB_FILENAME, ENV_FILENAME, SETTINGS_FILENAME};
use crate::config::{
    get_db_pool, permissions, Settings, DB_POOL, LN_STATUS, MESSAGE_QUEUES, MOSTRO_CONFIG,
    NOSTR_CLIENT,
};
use crate::db::find_held_invoices;
use crate::lightning::LnStatus;
use crate::lightning::LndConnector;
use crate::rpc::RpcServer;
use nostr_sdk::prelude::*;
use scheduler::start_scheduler;
use std::env;
use std::process::exit;
use std::sync::Arc;
use tracing_subscriber::{fmt, prelude::*, EnvFilter};
use util::{get_nostr_client, invoice_subscribe};

#[tokio::main]
async fn main() -> Result<()> {
    // Clear screen
    clearscreen::clear().expect("Failed to clear screen");

    if cfg!(debug_assertions) {
        // Debug, show all error + mostro logs
        env::set_var("RUST_LOG", "error,mostro=info");
    } else {
        // Release, show only mostro logs
        env::set_var("RUST_LOG", "none,mostro=info");
    }

    // Tracing using RUST_LOG
    tracing_subscriber::registry()
        .with(fmt::layer())
        .with(EnvFilter::from_default_env())
        .init();

    // Init MOSTRO_SETTINGS oncelock with all settings variables from TOML file.
    // Print a bad configuration with `Display`, not `Debug`, so an operator
    // reads the reason (e.g. a leftover `transport = "gift-wrap"`) as text
    // instead of an escaped, single-line error value.
    let settings_dir = match settings_init() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("Could not load settings: {e}");
            exit(1);
        }
    };

    // `settings.toml` carries `nsec_privkey` in plaintext unless it was moved
    // to `<settings_dir>/.env`, which carries it instead — either way the key
    // that signs every event this instance publishes sits in one of these two
    // files. Both are what the deployment guides have operators create by hand
    // with `cp`, `curl` or an editor, all of which apply the umask, so a `0644`
    // settings file is the normal accident. `mostro.db` sits in the same
    // directory and holds the trade history, the disputes and the
    // hold-invoice preimages; `db::connect` creates it `0600`, but databases
    // created before that, or copied around since, can be wider. Checked
    // in both Lightning and Cashu mode, unlike the macaroon further down,
    // because none of the three is specific to either.
    //
    // The database is checked before it exists on a first boot, which is
    // silent; a fresh install is not the case this catches. The one it does
    // catch is the deployment that has been running on a `0755` settings
    // directory since before any of this existed.
    for (name, label) in [
        (SETTINGS_FILENAME, "Mostro settings file"),
        (ENV_FILENAME, "Mostro env file"),
        (DB_FILENAME, "Mostro database"),
    ] {
        permissions::warn_if_other_accessible(&settings_dir.join(name), label);
    }

    // Build and install the multi-source price manager (spec §9 Phase 1).
    // Done immediately after settings load so every later subsystem
    // (scheduler, util::get_bitcoin_price, RPC) can read prices through it.
    install_price_manager()?;

    // Connect to database
    if DB_POOL.set(db::connect().await?).is_err() {
        tracing::error!("No connection to database - closing Mostro!");
        exit(1);
    };

    // Serbero, the dispute assistant: the configured key must be a read-only
    // solver. Registered here when it has no row yet; any other kind of row
    // is left untouched and stops the boot (docs/SOLVER_PERMISSION_LEVELS.md).
    if let Some(serbero) = Settings::get_mostro().serbero_pubkey() {
        let node = util::get_keys()?.public_key();
        let npub = serbero.to_bech32().unwrap_or_else(|_| serbero.to_hex());
        let decision = serbero_guard(get_db_pool().as_ref(), &serbero, &node).await?;
        match decision {
            SerberoDecision::Registered => {
                tracing::info!("Serbero {npub} configured: registered as a read-only solver");
            }
            SerberoDecision::ReadOnlySolver => {
                tracing::info!("Serbero {npub} configured: read-only solver");
            }
            SerberoDecision::WriteSolver { category } => {
                tracing::error!(
                    "REFUSING TO START: serbero_pubkey {npub} is a solver with write permission \
                     (category {category}). Serbero must be read-only: give it its own key, or \
                     remove serbero_pubkey."
                );
            }
            SerberoDecision::NotASolver => {
                tracing::error!(
                    "REFUSING TO START: serbero_pubkey {npub} belongs to a user that is not a \
                     solver. Give Serbero its own key, or remove serbero_pubkey."
                );
            }
            SerberoDecision::NodeKey => {
                tracing::error!(
                    "REFUSING TO START: serbero_pubkey {npub} is this node's own key. Give \
                     Serbero its own key, or remove serbero_pubkey."
                );
            }
        }
        if !decision.allows_start() {
            exit(1);
        }
    }

    // Reputation import deduplicates on the trust-list name: a configured key
    // known under another name, by its imports or an earlier boot, means an
    // entry was renamed or a key moved, which would let those accounts import
    // again.
    if let Some(import) = Settings::get_reputation_import() {
        let conflicts =
            app::reputation::issuer_name_conflicts(get_db_pool().as_ref(), import).await?;
        for conflict in &conflicts {
            tracing::error!(
                "REFUSING TO START: [reputation_import] key {} is in the entry `{}`, but it is \
                 recorded under {:?}. Give the entry its original name back, or move the \
                 key back to it.",
                conflict.key,
                conflict.configured,
                conflict.recorded
            );
        }
        if !conflicts.is_empty() {
            exit(1);
        }
    }

    // Connect to relays
    if NOSTR_CLIENT.set(util::connect_nostr().await?).is_err() {
        tracing::error!("No connection to nostr relay - closing Mostro!");
        exit(1);
    };

    // Get mostro keys
    let mostro_keys = util::get_keys()?;

    // Subscribe only to the configured transport's kind. The only transport
    // is protocol v2 (NIP-44 direct, kind 14); it is still read from the
    // settings so kind, envelope and advertised version share one source.
    // See docs/TRANSPORT_V2_SPEC.md §8.
    let transport = Settings::get_mostro().transport;
    tracing::info!(
        "Transport: {} (protocol v{}, event kind {})",
        transport,
        transport.protocol_version(),
        transport.event_kind().as_u16()
    );
    let subscription = Filter::new()
        .pubkey(mostro_keys.public_key())
        .kind(transport.event_kind())
        .limit(0);

    let client = match get_nostr_client() {
        Ok(client) => client,
        Err(e) => {
            tracing::error!("Failed to initialize Nostr client. Cannot proceed: {e}");
            // Clean up any resources if needed
            exit(1)
        }
    };

    // Client subscription
    client.subscribe(subscription).await?;

    // Publish NIP-01 kind 0 metadata event
    let mostro_settings = Settings::get_mostro();
    let mut has_metadata = false;
    let mut metadata = Metadata::new();

    if let Some(ref name) = mostro_settings.name {
        metadata = metadata.name(name);
        has_metadata = true;
    }
    if let Some(ref about) = mostro_settings.about {
        metadata = metadata.about(about);
        has_metadata = true;
    }
    if let Some(ref picture) = mostro_settings.picture {
        if let Ok(url) = Url::parse(picture) {
            metadata = metadata.picture(url);
            has_metadata = true;
        } else {
            tracing::warn!("Invalid picture URL in settings: {}", picture);
        }
    }
    if let Some(ref website) = mostro_settings.website {
        if let Ok(url) = Url::parse(website) {
            metadata = metadata.website(url);
            has_metadata = true;
        } else {
            tracing::warn!("Invalid website URL in settings: {}", website);
        }
    }

    if has_metadata {
        if let Ok(metadata_ev) = metadata.finalize(mostro_keys) {
            let _ = client.send_event(&metadata_ev).await;
            tracing::info!("Published NIP-01 kind 0 metadata event");
        }
    }

    // Cashu escrow mode (docs/cashu/, CF-5): run the daemon with NO Lightning
    // node. Skip `LndConnector::new()` and the LN status probe entirely,
    // connect the configured mints instead, attach them to the context, and
    // hand off to the Cashu event loop. Makers choose a mint per order, so an
    // unreachable mint is a warning, not a reason to refuse to boot: orders
    // on it fail to lock until it is back (issue #1046). Order creation,
    // taking and escrow funding are gated (in `accept_event` and
    // `dispatch_cashu`) behind `[cashu].unsafe_allow_incomplete_trades` (off
    // by default) until the post-lock lifecycle lands; the warnings below
    // spell out what is live.
    // The default Lightning path below is left byte-for-byte unchanged.
    if Settings::is_cashu_enabled() {
        // The `mint_urls` entries were validated at config load (CF-1); this
        // expect is unreachable for a validated config.
        let mint_urls = Settings::get_cashu()
            .map(|c| c.mint_urls.clone())
            .expect("cashu enabled but [cashu] settings missing after validation");
        if mint_urls.is_empty() {
            tracing::info!(
                "Starting in Cashu escrow mode — any mint accepted (LND not initialised)"
            );
        } else {
            tracing::info!(
                "Starting in Cashu escrow mode — connecting mints {} (LND not initialised)",
                mint_urls.join(", ")
            );
        }
        // Say out loud what the entry gate does with the lifecycle still
        // incomplete: with the default settings the node refuses to create,
        // take or fund Cashu trades; only the development override routes
        // those actions to their handlers.
        if Settings::get_cashu().is_some_and(|cfg| cfg.unsafe_allow_incomplete_trades) {
            tracing::warn!(
                "UNSAFE DEVELOPMENT MODE: [cashu].unsafe_allow_incomplete_trades = true — \
                 order creation, taking and escrow funding are ACCEPTED even though release, \
                 cancellation and dispute resolution are not implemented. A funded escrow has \
                 no protocol-level exit until those tracks land. DO NOT use with real funds."
            );
        } else {
            tracing::warn!(
                "Cashu lifecycle is incomplete: order creation, taking and escrow funding \
                 (NewOrder, TakeBuy, TakeSell, AddCashuEscrow) are disabled until release, \
                 the unfunded-take timeout, cooperative cancellation and dispute resolution \
                 land; the info event advertises maintenance_mode = true meanwhile. Orders \
                 funded in an earlier run are NOT resolved by this: they still need \
                 coordination between the parties and a future protocol path."
            );
        }
        let cashu_mints = Arc::new(cashu::mints::CashuMints::connect_configured(&mint_urls).await);

        // The admin gRPC server takes a Lightning client that Cashu mode never
        // initialises, so it is not started here. Warn (rather than silently
        // skip) when an operator has RPC enabled, so the missing API is not a
        // surprise. Starting the LN-independent RPC subset in Cashu mode is a
        // follow-up (see PR #828 review).
        if RpcServer::is_enabled() {
            tracing::warn!(
                "[rpc].enabled = true but the admin gRPC server is NOT started in Cashu mode: \
                 it requires a Lightning client Cashu mode does not initialise. Disable [rpc], \
                 or run in Lightning mode, if you need the RPC API."
            );
        }

        // Warm the anti-spam gate exactly as the Lightning path does.
        install_spam_gate().await;

        // Re-check in-flight locked escrows after a restart (TA-3), the Cashu
        // analogue of the Lightning `find_held_invoices` resubscribe. In the
        // background: a slow mint delays this check, never the daemon.
        let restore_mints = cashu_mints.clone();
        let restore = tokio::spawn(async move {
            cashu_restore::restore_cashu_escrows(&get_db_pool(), &restore_mints, &mint_urls).await;
        });
        // Nothing else awaits the handle, so a panic in the restore would be
        // lost with it: report it, still without holding up the boot.
        tokio::spawn(async move {
            if let Err(e) = restore.await {
                tracing::error!("cashu restore: task ended abnormally: {e}");
            }
        });

        let settings = Arc::new(
            MOSTRO_CONFIG
                .get()
                .expect("MOSTRO_CONFIG not initialized")
                .clone(),
        );
        // There is no LND to resync in Cashu mode: maintenance the daemon
        // turned on in a Lightning run because LND was unsynced would
        // otherwise never be lifted (#1063). Operator maintenance stays.
        let maintenance = MaintenanceState::load_for_cashu(get_db_pool().as_ref()).await?;
        if maintenance.is_enabled() {
            tracing::warn!("Maintenance mode is ON: new orders and takes are rejected");
        }
        let ctx = AppContext::new(
            get_db_pool(),
            client.clone(),
            settings,
            MESSAGE_QUEUES.queue_order_msg.clone(),
            mostro_keys.clone(),
        )
        .with_cashu_mints(cashu_mints)
        .with_maintenance(maintenance);

        start_scheduler(ctx.clone()).await;

        // Run the Mostro Cashu event loop and be happy!!
        return run_cashu(ctx).await;
    }

    // The admin macaroon is spend-capable: whoever reads it controls the node,
    // including the funds escrowed in the hold invoices mostrod manages. Say so
    // once per boot when the file is left reachable by other local accounts —
    // the documented deployment flows copy it around, and a bad mode is
    // otherwise invisible until it is abused.
    let macaroon_file = &Settings::get_ln().lnd_macaroon_file;
    permissions::warn_if_other_accessible(
        std::path::Path::new(macaroon_file),
        "LND admin macaroon",
    );

    let mut ln_client = LndConnector::new().await?;
    let ln_status = ln_client.get_node_info().await?;
    let ln_status = LnStatus::from_get_info_response(ln_status);
    let node_pubkey = ln_status.node_pubkey.clone();
    if LN_STATUS.set(ln_status).is_err() {
        panic!("No connection to LND node - shutting down Mostro!");
    };

    // Node-identity guard: hold invoices live only in the node that issued
    // them, so starting against a different node while escrow is still open
    // on the old one would strand every release/cancel. Refuse loudly here
    // instead of failing one order at a time (spec §3.6).
    // Off mainnet the dev fee job never runs (#1039), so release the claims
    // an interrupted run left behind before the guard below counts them as
    // in-flight dev fees.
    let networks = LN_STATUS
        .get()
        .map(|status| status.networks.clone())
        .unwrap_or_default();
    if !dev_fee_payments_enabled(&networks) {
        match release_all_pending_claims(get_db_pool().as_ref()).await {
            Ok(0) => {}
            Ok(released) => tracing::info!(
                "Released {released} interrupted dev fee claim(s) left by a previous run"
            ),
            Err(e) => tracing::warn!("Failed to release interrupted dev fee claims: {e}"),
        }
    }

    let allow_node_change = Settings::get_ln().allow_node_change;
    match node_identity_guard(get_db_pool().as_ref(), &node_pubkey, allow_node_change).await? {
        NodeIdentityDecision::FirstBoot => {
            tracing::info!("Recorded Lightning node identity {node_pubkey}");
        }
        NodeIdentityDecision::Same => {}
        NodeIdentityDecision::ChangedDrained { previous } => {
            tracing::warn!(
                "Lightning node changed from {previous} to {node_pubkey} with no open escrow; recorded"
            );
        }
        NodeIdentityDecision::ChangedOverridden { previous, counters } => {
            tracing::warn!(
                "Lightning node changed from {previous} to {node_pubkey} with open escrow \
                 ({counters:?}) — [lightning].allow_node_change = true, continuing. Disputed \
                 escrow can still be closed with AdminCancel (the old-node HTLC refunds the \
                 seller at CLTV expiry) and its bonds released; settled escrow, bond slashes \
                 and range maker bond closes bound to the old node CANNOT be executed by the \
                 daemon and stay Locked, see docs/MAINTENANCE_MODE_LN_MIGRATION.md §5.1"
            );
        }
        NodeIdentityDecision::ChangedWithOpenEscrow { previous, counters } => {
            tracing::error!(
                "REFUSING TO START: Lightning node changed from {previous} to {node_pubkey} but \
                 escrow is still bound to the old node: {counters:?}. Reconnect the old node and \
                 drain it (SetMaintenanceMode + GetMaintenanceStatus until drained == true), or \
                 if it is gone for good follow docs/MAINTENANCE_MODE_LN_MIGRATION.md §5.1 and set \
                 [lightning].allow_node_change = true."
            );
            std::process::exit(1);
        }
    }

    // A failure here means no in-flight hold invoice is resubscribed for the
    // whole run, which is indistinguishable from "there were none" unless it is
    // said out loud — the same silent-failure shape this path already had.
    match find_held_invoices(get_db_pool().as_ref()).await {
        Err(e) => tracing::error!(
            "Could not load held invoices to resubscribe; in-flight trades will \
             not be observed until the next restart: {e}"
        ),
        Ok(held_invoices) => {
            for invoice in held_invoices.iter() {
                if let Some(hash) = &invoice.hash {
                    // `orders.hash` is hex text; LND's SubscribeSingleInvoiceRequest
                    // wants the 32 raw bytes. Passing the 64 ASCII characters makes
                    // every resubscribe fail, which is silent here because the error
                    // is only logged — and a missed subscription looks exactly like
                    // a seller who never paid.
                    let r_hash = match crate::lightning::decode_hash32("order hash", hash) {
                        Ok(bytes) => bytes,
                        Err(e) => {
                            tracing::error!("Order {} has an undecodable hash: {e}", invoice.id);
                            continue;
                        }
                    };
                    tracing::info!("Resubscribing order id - {}", invoice.id);
                    if let Err(e) = invoice_subscribe(r_hash, None).await {
                        tracing::error!("Ln node error {e}")
                    }
                }
            }
        }
    }

    // Resubscribe to any in-flight anti-abuse bond hold invoices so a
    // restart doesn't strand a taker who paid the bond just before the
    // daemon went down. Inert when the feature is disabled.
    let bond_pool = get_db_pool();
    if let Err(e) = app::bond::resubscribe_active_bonds(&bond_pool).await {
        tracing::warn!("Failed to resubscribe active bonds: {e}");
    }

    // Maintenance (drain) flag: one instance shared by the admin RPC (which
    // flips it) and the event loop's AppContext (which gates on it).
    // With `[health].auto_maintenance_on_lnd_unsynced` off, maintenance the
    // daemon turned on in an earlier run is lifted here, since the sync job
    // will not (#1063). Operator maintenance is kept.
    let maintenance = MaintenanceState::load_for_lightning(
        get_db_pool().as_ref(),
        Settings::get_health().auto_maintenance_on_lnd_unsynced,
    )
    .await?;
    if maintenance.is_enabled() {
        tracing::warn!("Maintenance mode is ON: new orders and takes are rejected");
    }

    // Asked again here, after the resubscriptions (which can take a while
    // on a node with many open trades) and right before the admin RPC and
    // the jobs start: a stale "synced" from boot must not let payouts out
    // (#1063). The RPC and the event loop share this one monitored state.
    let lnd_sync = app::health::lnd_sync::LndSyncState::new();
    let startup_info = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        ln_client.get_node_info(),
    )
    .await;
    let now = chrono::Utc::now().timestamp();
    match startup_info {
        Ok(Ok(info)) => {
            lnd_sync.observe_at_startup(app::health::lnd_sync::LndObservation::from(&info), now)
        }
        _ => lnd_sync.observe_unreachable_at_startup(now),
    }
    // A deferring spell from an earlier run (ended while the daemon was
    // down, or still open) must still excuse the payouts sent before it.
    if let Err(e) = lnd_sync
        .load_deferral_history(get_db_pool().as_ref(), now)
        .await
    {
        tracing::warn!("Could not load the LND deferral history: {e}");
    }
    if lnd_sync.defers_outgoing_payments(now) {
        tracing::warn!("LND is not synced to chain at startup: outgoing payments wait until it is");
    }
    // Start RPC server if enabled
    if RpcServer::is_enabled() {
        let rpc_server = RpcServer::new();
        let rpc_keys = mostro_keys.clone();
        let rpc_pool = get_db_pool();
        let rpc_ln_client = Arc::new(tokio::sync::Mutex::new(ln_client.clone()));
        let rpc_maintenance = maintenance.clone();
        let rpc_lnd_sync = lnd_sync.clone();

        tokio::spawn(async move {
            match rpc_server
                .start(
                    rpc_keys,
                    rpc_pool,
                    rpc_ln_client,
                    rpc_maintenance,
                    rpc_lnd_sync,
                )
                .await
            {
                Ok(_) => tracing::info!("RPC server started successfully"),
                Err(e) => tracing::error!("RPC server failed to start: {}", e),
            }
        });
    }

    // Install the protocol-v2 anti-spam gate and warm its active-trade-pubkey
    // cache before the event loop starts (mode-agnostic — both `run` and
    // `run_cashu` consult it for kind-14 events).
    install_spam_gate().await;

    // Build AppContext explicitly with all dependencies
    let settings = Arc::new(
        MOSTRO_CONFIG
            .get()
            .expect("MOSTRO_CONFIG not initialized")
            .clone(),
    );
    // Payouts and dev fees must not go out against an unsynced node before
    // the sync monitor's first poll (#1063).
    let ctx = AppContext::new(
        get_db_pool(),
        client.clone(),
        settings,
        MESSAGE_QUEUES.queue_order_msg.clone(),
        mostro_keys.clone(),
    )
    .with_maintenance(maintenance)
    .with_lnd_sync(lnd_sync);

    // Start scheduler for tasks
    start_scheduler(ctx.clone()).await;

    // Run the Mostro and be happy!!
    run(ctx, &mut ln_client).await
}

/// Install the protocol-v2 anti-spam gate and warm its active-trade-pubkey
/// cache before the event loop starts, so the very first kind-14 events are
/// already pre-filtered against known keys (spec §6 Phase 2). The cache is
/// kept fresh afterwards by `job_refresh_active_pubkeys`.
///
/// Shared by both boot paths (Lightning `run` and Cashu `run_cashu`, CF-5) so
/// the warm-up logic exists in exactly one place.
async fn install_spam_gate() {
    use crate::spam_gate::{SpamGate, REPLAY_WINDOW_SECS};
    let gate = SpamGate::new(REPLAY_WINDOW_SECS);
    match db::find_active_trade_pubkeys(get_db_pool().as_ref()).await {
        Ok(keys) => {
            tracing::info!(
                "SpamGate: warming active-trade-pubkey cache ({} keys)",
                keys.len()
            );
            gate.set_known(keys);
        }
        Err(e) => tracing::warn!("SpamGate: initial cache warm failed: {e}"),
    }
    if gate.install_global().is_err() {
        tracing::warn!("SpamGate already installed");
    }
}

/// Build the multi-source [`crate::price::PriceManager`] from settings and
/// install it as the process-wide global. When `[price]` is absent in the
/// settings file we synthesise it from the legacy `[mostro]` keys
/// (`bitcoin_price_api_url`, `exchange_rates_update_interval_seconds`,
/// `publish_exchange_rates_to_nostr`) so existing `settings.toml` files keep
/// working byte-for-byte (spec §10.1).
fn install_price_manager() -> std::result::Result<(), Box<dyn std::error::Error>> {
    use crate::price::{
        fetches_market_prices, quoted_but_unaccepted_pegged, synthesise_legacy_price_settings,
        with_legacy_market_source, PriceManager,
    };

    let mostro_settings = Settings::get_mostro();
    let legacy_url = &mostro_settings.bitcoin_price_api_url;
    let configured = Settings::get_price();
    let kept = configured.and_then(|p| with_legacy_market_source(p, legacy_url));
    let price_settings = match (configured, kept) {
        // No provider fetches a market price (#1099): keep the legacy source
        // next to the pegged one, or the node has no fiat rate at all. The
        // template documents this, so it is not a warning.
        (Some(_), Some(kept)) => {
            tracing::info!(
                "price: `[price]` enables no market price provider, so the legacy \
                 `bitcoin_price_api_url` = \"{legacy_url}\" stays in use next to it; \
                 add a `[price.providers.*]` market provider to choose your own"
            );
            kept
        }
        (Some(p), None) => {
            // Multi-source mode: the `[price.providers.*]` tables drive
            // aggregation, so the legacy `[mostro].bitcoin_price_api_url` is
            // not consulted here. Surface that explicitly so an operator who
            // still has the legacy key set isn't misled into thinking it
            // takes effect — name the providers actually in play instead.
            let mut enabled: Vec<&str> = p
                .providers
                .iter()
                .filter(|(_, cfg)| cfg.enabled)
                .map(|(id, _)| id.as_str())
                .collect();
            enabled.sort_unstable();
            let enabled = if enabled.is_empty() {
                "<none>".to_string()
            } else {
                enabled.join(", ")
            };
            tracing::warn!(
                "price: legacy `bitcoin_price_api_url` = \"{}\" is ignored for price \
                 aggregation because `[price]` is configured; using enabled providers: {}",
                mostro_settings.bitcoin_price_api_url,
                enabled,
            );
            // A `yadio` table the operator disabled keeps the legacy source
            // out, and with no other market provider a market-priced order
            // in a fiat or a stablecoin is refused for lack of a rate. The
            // codes pegged to bitcoin still price at 1:1.
            if !fetches_market_prices(p) {
                tracing::warn!(
                    "price: no enabled `[price.providers.*]` provider fetches a market \
                     price, so market-priced orders in a fiat currency or a stablecoin \
                     are refused; enable one, or remove the `yadio` table to keep the \
                     legacy source"
                );
            }
            p.clone()
        }
        (None, _) => synthesise_legacy_price_settings(
            legacy_url,
            mostro_settings.exchange_rates_update_interval_seconds,
            mostro_settings.publish_exchange_rates_to_nostr,
        ),
    };

    // §11.8, §11.9: a pegged code the provider quotes but a non-empty
    // `fiat_currencies_accepted` does not name would get a rate published
    // and every order in it refused. Say so once, here, where both
    // settings are in hand.
    let unaccepted =
        quoted_but_unaccepted_pegged(&price_settings, &mostro_settings.fiat_currencies_accepted);
    if !unaccepted.is_empty() {
        tracing::warn!(
            "price: the pegged provider quotes {} but `fiat_currencies_accepted` does not \
             list them — their rates will be published and every order in them refused \
             (see docs/PRICE_PROVIDERS.md §11.8, §11.9)",
            unaccepted.join(", ")
        );
    }

    let manager = PriceManager::from_settings(price_settings)
        .map_err(|e| -> Box<dyn std::error::Error> { format!("price: {e}").into() })?;
    manager
        .install_global()
        .map_err(|e| -> Box<dyn std::error::Error> { format!("price: {e}").into() })?;
    tracing::info!("PriceManager installed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use mostro_core::message::Message;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn test_message_deserialize_serialize() {
        let sample_message = r#"{"order":{"version":1,"request_id":1,"trade_index":null,"id":"7dd204d2-d06c-4406-a3d9-4415f4a8b9c9","action":"fiat-sent","payload":null}}"#;
        let message = Message::from_json(sample_message).unwrap();
        assert!(message.verify());
        let json_message = message.as_json().unwrap();
        assert_eq!(sample_message, json_message);
    }

    #[test]
    fn test_wrong_message_should_fail() {
        let sample_message = r#"{"order":{"version":1,"request_id":1,"action":"take-sell","payload":{"order":{"kind":"sell","status":"pending","amount":100,"fiat_code":"XXX","fiat_amount":10,"payment_method":"SEPA","premium":1,"buyer_invoice":null,"created_at":1640839235}}}}"#;
        let message = Message::from_json(sample_message).unwrap();
        assert!(!message.verify());
    }

    #[test]
    fn test_fee_rounding() {
        let fee = 0.003 / 2.0;

        let mut amt = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_micros() as i64;

        // Test 1000 "random" amounts
        for _i in 1..=1000 {
            let fee_calculated = fee * amt as f64;
            let rounded_fee = fee_calculated.round();
            // Seller side
            let seller_total_amt = rounded_fee as i64 + amt;
            assert_eq!(amt, seller_total_amt - rounded_fee as i64);
            // Buyer side

            let buyer_total_amt = amt - rounded_fee as i64;
            assert_eq!(amt, buyer_total_amt + rounded_fee as i64);

            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .subsec_millis() as i64;

            amt %= 100_000_i64;
            amt *= (rounded_fee as i64) % 100_i64;
            amt += nonce;
        }
    }

    #[test]
    fn test_debug_log_level_setting() {
        // Test the logical flow of log level setting
        // We can't test the actual environment variable setting since main() has already run

        let debug_log_setting = if cfg!(debug_assertions) {
            "error,mostro=info"
        } else {
            "none,mostro=info"
        };

        // Verify the log settings are correctly defined
        assert!(!debug_log_setting.is_empty());
        assert!(debug_log_setting.contains("mostro=info"));

        if cfg!(debug_assertions) {
            assert!(debug_log_setting.contains("error"));
        } else {
            assert!(debug_log_setting.contains("none"));
        }
    }
}
