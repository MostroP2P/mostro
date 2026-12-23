use crate::app::bond::{BondRole, BondState};
use crate::config::settings::Settings;
use mostro_core::order::Kind as OrderKind;
use mostro_core::prelude::*;
use nostr_sdk::prelude::*;
use sqlx::pool::Pool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteRow, SqliteSynchronous};
use sqlx::{AssertSqlSafe, Row, Sqlite, SqlitePool};
use std::collections::HashSet;
#[cfg(unix)]
use std::fs::{set_permissions, Permissions};
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

// Constants for status filtering used across restore session functions
const EXCLUDED_ORDER_STATUSES: &str = "'expired','success','canceled','dispute','canceled-by-admin','completed-by-admin','settled-by-admin','cooperatively-canceled'";
const ACTIVE_DISPUTE_STATUSES: &str = "'initiated','in-progress'";

/// Terminal order statuses for the Phase 2 active-trade-pubkey cache: an
/// order in any of these will never legitimately originate further trade-key
/// messages, so its participants drop out of the "known keys" set.
///
/// This is deliberately [`EXCLUDED_ORDER_STATUSES`] **minus `'dispute'`** — a
/// disputed order is still active (buyer, seller and the assigned solver keep
/// messaging), so its trade keys must stay fast-pathed. See
/// `find_active_trade_pubkeys` and docs/TRANSPORT_V2_SPEC.md §6 Phase 2.
pub(crate) const TERMINAL_ORDER_STATUSES: &str = "'expired','success','canceled','canceled-by-admin','completed-by-admin','settled-by-admin','cooperatively-canceled'";

/// Exception carved out of both terminal-status filters: a closed order can
/// still owe a bond payout to the winning counterparty, so it stays visible
/// until that obligation resolves.
///
/// **The two arms are deliberately asymmetric, and the asymmetry is load
/// bearing — do not "tidy" it into a single bound.**
///
/// `'pending-payout'` is **unbounded**. Such a row is not guaranteed to
/// forfeit when the claim window elapses: `process_one_bond` only forfeits
/// while `payout_invoice.is_none()` (`app::bond::payout`), and
/// `on_send_payment_failure` deliberately *keeps* the invoice when the retry
/// budget runs out on an `Indeterminate` LND failure. That payout is
/// genuinely in flight and resolves whenever LND answers definitively, so
/// bounding this arm on `slashed_at` would strand a live claim.
///
/// `'failed'` is **bounded** by `payout_claim_window_days` measured from
/// `slashed_at`, because that is exactly what `apply_invoice` enforces: past
/// the window it rejects any invoice on a `Failed` row, so the claim is dead
/// while the row stays `Failed` forever (nothing transitions it afterwards).
/// Without the bound the exception would be permanent — the trade keys stay
/// fast-pathed and the dead order stays restorable indefinitely.
///
/// A `Failed` row with a `NULL` `slashed_at` is excluded, matching
/// `apply_payout_invoice`'s conservative `Rejected` on the same invariant
/// violation.
///
/// The cutoff is a **bound parameter**, not interpolated: it changes every
/// second, and `sqlx`'s prepared-statement cache is keyed by SQL text
/// (`LruCache<String, _>`, 100 entries by default). Interpolating it would
/// mint a new cache entry on every `job_refresh_active_pubkeys` tick and
/// evict everyone else's statements. Callers must bind it once per
/// occurrence — see [`claim_window_cutoff`].
///
/// Pinned against `BondState`'s serialization by
/// `claimable_bond_states_match_bond_state_display`.
const HAS_CLAIMABLE_BOND_PAYOUT: &str = "EXISTS (SELECT 1 FROM bonds b \
     WHERE b.order_id = orders.id AND (\
       b.state = 'pending-payout' \
       OR (b.state = 'failed' AND b.slashed_at IS NOT NULL AND b.slashed_at > ?)))";

/// Claim window used when the global settings are not initialized, in
/// seconds. Pinned against `AntiAbuseBondSettings::default()` by
/// `claim_window_fallback_matches_settings_default`, so the literal cannot
/// drift away from the config default the way the status constants did.
const DEFAULT_CLAIM_WINDOW_SECONDS: i64 = 15 * 86_400;

/// The value to bind for each `?` in [`HAS_CLAIMABLE_BOND_PAYOUT`]: a bond
/// slashed at or before this instant can no longer be claimed.
fn claim_window_cutoff() -> i64 {
    let claim_window_seconds = Settings::get_bond()
        .map(|c| c.payout_claim_window_days as i64 * 86_400)
        .unwrap_or(DEFAULT_CLAIM_WINDOW_SECONDS);
    claim_window_cutoff_at(chrono::Utc::now().timestamp(), claim_window_seconds)
}

/// [`claim_window_cutoff`] with `now` and the window injected, so the window
/// boundary is testable without a wall clock or the global settings.
///
/// The clause compares with a strict `>`, so a row kept is one where
/// `now - slashed_at < claim_window_seconds` — the exact complement of
/// `apply_payout_invoice`'s `>=` rejection test. A bond slashed exactly one
/// window ago is already unclaimable there, so it must not be kept here.
fn claim_window_cutoff_at(now: i64, claim_window_seconds: i64) -> i64 {
    now.saturating_sub(claim_window_seconds)
}

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Collect the "known keys" the Phase 2 anti-spam gate fast-paths: the trade
/// pubkeys (buyer / seller / creator) of every **non-terminal** order, plus
/// the solver pubkey of every **active** dispute (spec §6 Phase 2).
///
/// Status lists are compile-time constants ([`TERMINAL_ORDER_STATUSES`],
/// [`ACTIVE_DISPUTE_STATUSES`]), never user input, so the inline
/// interpolation carries no injection risk — same pattern the restore-session
/// queries already use. The result is deduplicated.
pub async fn find_active_trade_pubkeys(pool: &SqlitePool) -> Result<Vec<String>, MostroError> {
    let mut keys: HashSet<String> = HashSet::new();

    // Order participants of every still-active order (disputed orders
    // included — `TERMINAL_ORDER_STATUSES` excludes `'dispute'`), plus those
    // of terminal orders that still owe a bond payout: the winner has to
    // answer Mostro's `AddInvoice` nudge, and a key outside this set is held
    // to `pow_first_contact` and dropped before decryption.
    let order_query = format!(
        "SELECT buyer_pubkey, seller_pubkey, creator_pubkey FROM orders \
         WHERE status NOT IN ({TERMINAL_ORDER_STATUSES}) OR {HAS_CLAIMABLE_BOND_PAYOUT}"
    );
    // One `?` in the clause above.
    let order_rows = sqlx::query(AssertSqlSafe(order_query))
        .bind(claim_window_cutoff())
        .fetch_all(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    for row in order_rows {
        for col in ["buyer_pubkey", "seller_pubkey", "creator_pubkey"] {
            if let Ok(Some(pk)) = row.try_get::<Option<String>, _>(col) {
                if !pk.is_empty() {
                    keys.insert(pk);
                }
            }
        }
    }

    // Bonded parties of still-active orders. A bonded take writes the taker
    // onto the order only once the bond locks; until then the key is only in
    // `bonds`. The event loop adds it when the take is accepted (#857), and
    // this keeps the rebuild from dropping it again before the lock.
    let bond_query = format!(
        "SELECT b.pubkey FROM bonds b JOIN orders o ON o.id = b.order_id \
         WHERE b.state IN (?, ?) AND o.status NOT IN ({TERMINAL_ORDER_STATUSES})"
    );
    let bond_rows = sqlx::query(AssertSqlSafe(bond_query))
        .bind(BondState::Requested.to_string())
        .bind(BondState::Locked.to_string())
        .fetch_all(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    for row in bond_rows {
        if let Ok(pk) = row.try_get::<String, _>("pubkey") {
            if !pk.is_empty() {
                keys.insert(pk);
            }
        }
    }

    // Assigned solvers of active disputes (so admin-settle/cancel/take from
    // the solver's key fast-paths instead of hitting the first-contact lane).
    let dispute_query = format!(
        "SELECT solver_pubkey FROM disputes WHERE status IN ({ACTIVE_DISPUTE_STATUSES}) AND solver_pubkey IS NOT NULL"
    );
    let dispute_rows = sqlx::query(AssertSqlSafe(dispute_query))
        .fetch_all(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    for row in dispute_rows {
        if let Ok(Some(pk)) = row.try_get::<Option<String>, _>("solver_pubkey") {
            if !pk.is_empty() {
                keys.insert(pk);
            }
        }
    }

    Ok(keys.into_iter().collect())
}

/// Would [`find_active_trade_pubkeys`] return `pubkey` right now? The same
/// three arms, asked for one key, so the event loop can recognize a trade key
/// from committed state the moment a create or take is handled (#857),
/// whatever the handler returned. `pinned_same_keys_as_the_rebuild` keeps the
/// two in step.
pub async fn is_active_trade_pubkey(pool: &SqlitePool, pubkey: &str) -> Result<bool, MostroError> {
    if pubkey.is_empty() {
        return Ok(false);
    }
    // `?1` is the key. The bare `?` inside `HAS_CLAIMABLE_BOND_PAYOUT` comes
    // after it, so SQLite numbers it `?2`; the bond states are `?3` and `?4`.
    // `HAS_CLAIMABLE_BOND_PAYOUT` refers to `orders.id`, so the first arm
    // keeps the table unaliased.
    let query = format!(
        "SELECT EXISTS (SELECT 1 FROM orders \
             WHERE ?1 IN (buyer_pubkey, seller_pubkey, creator_pubkey) \
             AND (status NOT IN ({TERMINAL_ORDER_STATUSES}) OR {HAS_CLAIMABLE_BOND_PAYOUT})) \
         OR EXISTS (SELECT 1 FROM bonds b JOIN orders o ON o.id = b.order_id \
             WHERE b.pubkey = ?1 AND b.state IN (?3, ?4) \
             AND o.status NOT IN ({TERMINAL_ORDER_STATUSES})) \
         OR EXISTS (SELECT 1 FROM disputes \
             WHERE solver_pubkey = ?1 AND status IN ({ACTIVE_DISPUTE_STATUSES}))"
    );
    sqlx::query_scalar::<_, bool>(AssertSqlSafe(query))
        .bind(pubkey)
        .bind(claim_window_cutoff())
        .bind(BondState::Requested.to_string())
        .bind(BondState::Locked.to_string())
        .fetch_one(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))
}

/// Removes deprecated `buyer_token` and `seller_token` columns from the disputes table if present.
///
/// Both drops run inside a single transaction so either both succeed or neither does.
/// This is a no-op when neither column exists (fresh installs and already-migrated databases).
async fn migrate_remove_token_columns(pool: &SqlitePool) -> Result<(), MostroError> {
    let buyer_token_exists = table_column_exists(pool, "disputes", "buyer_token").await?;
    let seller_token_exists = table_column_exists(pool, "disputes", "seller_token").await?;

    if !buyer_token_exists && !seller_token_exists {
        tracing::debug!(
            "No deprecated token columns found in disputes table - migration not needed"
        );
        return Ok(());
    }

    let mut tx = begin_write(pool).await.map_err(|e| {
        MostroInternalErr(ServiceError::DbAccessError(format!(
            "Failed to begin transaction: {}",
            e
        )))
    })?;

    if buyer_token_exists {
        sqlx::query("ALTER TABLE disputes DROP COLUMN buyer_token")
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                MostroInternalErr(ServiceError::DbAccessError(format!(
                    "Failed to drop buyer_token column: {}",
                    e
                )))
            })?;
        tracing::info!("Dropped buyer_token column from disputes table");
    }

    if seller_token_exists {
        sqlx::query("ALTER TABLE disputes DROP COLUMN seller_token")
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                MostroInternalErr(ServiceError::DbAccessError(format!(
                    "Failed to drop seller_token column: {}",
                    e
                )))
            })?;
        tracing::info!("Dropped seller_token column from disputes table");
    }

    tx.commit().await.map_err(|e| {
        MostroInternalErr(ServiceError::DbAccessError(format!(
            "Failed to commit transaction: {}",
            e
        )))
    })?;

    tracing::info!("Successfully removed deprecated token columns from disputes table");
    Ok(())
}

async fn table_column_exists(
    pool: &SqlitePool,
    table_name: &str,
    column_name: &str,
) -> Result<bool, MostroError> {
    Ok(sqlx::query_scalar::<_, i32>(
        r#"
        SELECT COUNT(*)
        FROM pragma_table_info(?1)
        WHERE name = ?2
        "#,
    )
    .bind(table_name)
    .bind(column_name)
    .fetch_one(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?
        > 0)
}

fn parse_duplicate_column_name(err: &sqlx::migrate::MigrateError) -> Option<String> {
    let error = err.to_string();
    let marker = "duplicate column name: ";
    let column = error.split(marker).nth(1)?.trim();
    Some(column.to_string())
}

fn normalize_sql_identifier(token: &str) -> String {
    token
        .trim()
        .trim_end_matches(',')
        .trim_matches('"')
        .trim_matches('`')
        .trim_matches('[')
        .trim_matches(']')
        .to_string()
}

fn strip_sql_comments(sql: &str) -> String {
    sql.lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_add_column_statements(sql: &str) -> Option<Vec<(String, String)>> {
    let sql = strip_sql_comments(sql);
    let mut operations = Vec::new();

    for statement in sql.split(';') {
        let statement = statement.trim();
        if statement.is_empty() {
            continue;
        }

        let tokens: Vec<_> = statement.split_whitespace().collect();
        if tokens.len() < 6
            || !tokens[0].eq_ignore_ascii_case("ALTER")
            || !tokens[1].eq_ignore_ascii_case("TABLE")
            || !tokens[3].eq_ignore_ascii_case("ADD")
            || !tokens[4].eq_ignore_ascii_case("COLUMN")
        {
            return None;
        }

        let table_name = normalize_sql_identifier(tokens[2]);
        let column_name = normalize_sql_identifier(tokens[5]);

        if table_name.is_empty() || column_name.is_empty() {
            return None;
        }

        operations.push((table_name, column_name));
    }

    if operations.is_empty() {
        None
    } else {
        Some(operations)
    }
}

async fn applied_migration_versions(pool: &SqlitePool) -> Result<Vec<i64>, MostroError> {
    sqlx::query_scalar::<_, i64>("SELECT version FROM _sqlx_migrations ORDER BY version")
        .fetch_all(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))
}

async fn reconcile_existing_add_column_migration(
    pool: &SqlitePool,
    migrator: &sqlx::migrate::Migrator,
    duplicate_column: &str,
) -> Result<bool, MostroError> {
    let applied_versions = applied_migration_versions(pool).await?;

    for migration in migrator.iter() {
        if applied_versions.contains(&migration.version) {
            continue;
        }

        let Some(operations) = parse_add_column_statements(migration.sql.as_str()) else {
            continue;
        };

        if !operations
            .iter()
            .any(|(_, column)| column == duplicate_column)
        {
            continue;
        }

        let mut all_columns_exist = true;
        for (table_name, column_name) in &operations {
            if !table_column_exists(pool, table_name, column_name).await? {
                all_columns_exist = false;
                break;
            }
        }

        if !all_columns_exist {
            continue;
        }

        sqlx::query(
            r#"
            INSERT OR IGNORE INTO _sqlx_migrations (
                version,
                description,
                success,
                checksum,
                execution_time
            ) VALUES (?1, ?2, TRUE, ?3, 0)
            "#,
        )
        .bind(migration.version)
        .bind(&*migration.description)
        .bind(&*migration.checksum)
        .execute(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

        tracing::warn!(
            version = migration.version,
            description = %migration.description,
            duplicate_column,
            "Recorded existing add-column migration as already applied"
        );

        return Ok(true);
    }

    Ok(false)
}

/// How long a writer waits for its turn. Shorter than the 10 seconds an
/// incoming message stays fresh, because the event loop waits with it.
const DB_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Opens the daemon's database (issue #954). With write-ahead logging readers
/// and the one writer do not block each other. `synchronous` stays at `FULL`:
/// under `NORMAL` a power cut can undo the last commits, and those may hold
/// the preimage of an escrow that was just funded.
async fn open_pool(db_url: &str) -> Result<SqlitePool, sqlx::Error> {
    let options = SqliteConnectOptions::from_str(db_url)?
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Full)
        .busy_timeout(DB_BUSY_TIMEOUT);
    SqlitePool::connect_with(options).await
}

/// Begins a transaction that will write, and takes the write lock right away
/// so that it queues behind another writer. A plain `BEGIN` takes the lock at
/// the first write; if the transaction has read before that, SQLite refuses it
/// with `database is locked` at once, whatever the busy timeout (issue #954).
pub(crate) async fn begin_write(
    pool: &SqlitePool,
) -> Result<sqlx::Transaction<'static, Sqlite>, sqlx::Error> {
    pool.begin_with("BEGIN IMMEDIATE").await
}

pub async fn connect() -> Result<Arc<Pool<Sqlite>>, MostroError> {
    // Get mostro settings
    let db_settings = Settings::get_db();
    let db_url = &db_settings.url;
    let tmp = db_url.replace("sqlite://", "");
    let db_path = Path::new(&tmp);

    let conn = if !db_path.exists() {
        // Create new database file
        let _file = std::fs::File::create_new(db_path)
            .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

        // Restrict file permissions — only owner can read and write
        #[cfg(unix)]
        {
            set_permissions(db_path, Permissions::from_mode(0o600))
                .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
        }

        // Create new database connection
        match open_pool(db_url).await {
            Ok(pool) => {
                match sqlx::migrate!().run(&pool).await {
                    Ok(_) => {
                        tracing::info!(
                            "Successfully created database file at {}",
                            db_path.display(),
                        );

                        // Run legacy column migration
                        if let Err(e) = migrate_remove_token_columns(&pool).await {
                            tracing::error!("Failed to migrate token columns: {}", e);
                            if let Err(cleanup_err) = std::fs::remove_file(db_path) {
                                tracing::error!(
                                    error = %cleanup_err,
                                    path = %db_path.display(),
                                    "Failed to clean up database file"
                                );
                            }
                            return Err(e);
                        }

                        pool
                    }
                    Err(e) => {
                        if let Err(cleanup_err) = std::fs::remove_file(db_path) {
                            tracing::error!(
                                error = %cleanup_err,
                                path = %db_path.display(),
                                "Failed to clean up database file"
                            );
                        }
                        return Err(MostroInternalErr(ServiceError::DbAccessError(
                            e.to_string(),
                        )));
                    }
                }
            }
            Err(e) => {
                tracing::error!(
                    error = %e,
                    path = %db_path.display(),
                    "Failed to create database connection"
                );
                return Err(MostroInternalErr(ServiceError::DbAccessError(
                    e.to_string(),
                )));
            }
        }
    } else {
        // Connect to existing database
        let conn = open_pool(db_url)
            .await
            .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

        // Run migrations for existing databases too
        let migrator = sqlx::migrate!();
        if let Err(e) = migrator.run(&conn).await {
            if let Some(duplicate_column) = parse_duplicate_column_name(&e) {
                if reconcile_existing_add_column_migration(&conn, &migrator, &duplicate_column)
                    .await?
                {
                    if let Err(e) = migrator.run(&conn).await {
                        tracing::error!("Failed to run migrations on existing database: {}", e);
                        return Err(MostroInternalErr(ServiceError::DbAccessError(
                            e.to_string(),
                        )));
                    }
                } else {
                    tracing::error!("Failed to run migrations on existing database: {}", e);
                    return Err(MostroInternalErr(ServiceError::DbAccessError(
                        e.to_string(),
                    )));
                }
            } else {
                tracing::error!("Failed to run migrations on existing database: {}", e);
                return Err(MostroInternalErr(ServiceError::DbAccessError(
                    e.to_string(),
                )));
            }
        }

        // Run legacy column migration for existing databases
        if let Err(e) = migrate_remove_token_columns(&conn).await {
            tracing::error!(
                "Failed to migrate token columns on existing database: {}",
                e
            );
            return Err(e);
        }

        conn
    };
    Ok(Arc::new(conn))
}

/// Retrieve the stored admin password hash from the users table.
pub async fn get_admin_password(pool: &SqlitePool) -> Result<Option<String>, MostroError> {
    if let Some(user) = sqlx::query_as::<_, User>(
        r#"
          SELECT *
          FROM users
          WHERE is_admin == 1
          LIMIT 1
        "#,
    )
    .fetch_optional(pool)
    .await
    .map_err(|_| {
        MostroInternalErr(ServiceError::DbAccessError(
            "Failed to get admin password".to_string(),
        ))
    })? {
        Ok(user.admin_password)
    } else {
        Ok(None)
    }
}

pub async fn edit_pubkeys_order(pool: &SqlitePool, order: &Order) -> Result<Order, MostroError> {
    let null_key = None::<String>;
    let result = match order.get_order_kind() {
        Ok(OrderKind::Buy) => {
            sqlx::query(
                "UPDATE orders SET seller_pubkey = ?1, master_seller_pubkey = ?2 WHERE id = ?3",
            )
            .bind(null_key.clone())
            .bind(null_key)
            .bind(order.id)
            .execute(pool)
            .await
        }
        Ok(OrderKind::Sell) => {
            sqlx::query(
                "UPDATE orders SET buyer_pubkey = ?1, master_buyer_pubkey = ?2 WHERE id = ?3",
            )
            .bind(null_key.clone())
            .bind(null_key)
            .bind(order.id)
            .execute(pool)
            .await
        }
        Err(_) => {
            return Err(MostroInternalErr(ServiceError::DbAccessError(
                "Order kind not found".to_string(),
            )));
        }
    }
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    if result.rows_affected() == 0 {
        return Err(MostroInternalErr(ServiceError::DbAccessError(
            "No order updated".to_string(),
        )));
    }

    // Return the updated order
    let order = sqlx::query_as::<_, Order>(
        r#"
          SELECT *
          FROM orders
          WHERE id = ?1
        "#,
    )
    .bind(order.id)
    .fetch_one(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(order)
}

pub async fn find_order_by_hash(pool: &SqlitePool, hash: &str) -> Result<Order, MostroError> {
    let order = sqlx::query_as::<_, Order>(
        r#"
          SELECT *
          FROM orders
          WHERE hash = ?1
        "#,
    )
    .bind(hash)
    .fetch_one(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(order)
}

pub async fn find_order_by_date(pool: &SqlitePool) -> Result<Vec<Order>, MostroError> {
    let expire_time = Timestamp::now();
    // Phase 1.5: `waiting-taker-bond` is a daemon-internal pre-trade
    // status (a prospective taker is mid-bond). On the wire it publishes
    // as `pending`, so from the orderbook's perspective both buckets are
    // equivalent — and so the expiry job must cover both. Without
    // `waiting-taker-bond` here, an order parked at that status past its
    // `expires_at` would never expire and the bond HTLCs would tie up
    // taker funds in LND until CLTV expiry.
    //
    // Phase 5: `waiting-maker-bond` is the maker-side analogue — an order
    // whose maker never paid the bond, so it was never published to
    // Nostr at all. It must also expire here, otherwise the abandoned
    // order row and its bond HTLC linger until CLTV. Unlike the other two
    // buckets this status has no NIP-33 event, so the expiry job skips the
    // Nostr republish for it (see `job_expire_pending_older_orders`).
    let order = sqlx::query_as::<_, Order>(
        r#"
          SELECT *
          FROM orders
          WHERE expires_at < ?1
            AND status IN ('pending', 'waiting-taker-bond', 'waiting-maker-bond')
        "#,
    )
    .bind(expire_time.as_secs() as i64)
    .fetch_all(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(order)
}

pub async fn find_order_by_seconds(pool: &SqlitePool) -> Result<Vec<Order>, MostroError> {
    let mostro_settings = Settings::get_mostro();
    let exp_seconds = mostro_settings.expiration_seconds as u64;
    let expire_time = Timestamp::now() - exp_seconds;
    let order = sqlx::query_as::<_, Order>(
        r#"
          SELECT *
          FROM orders
          WHERE taken_at < ?1 AND ( status == 'waiting-buyer-invoice' OR status == 'waiting-payment' )
        "#,
    )
    .bind(expire_time.as_secs() as i64)
    .fetch_all(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(order)
}

pub async fn find_dispute_by_order_id(
    pool: &SqlitePool,
    order_id: Uuid,
) -> Result<Dispute, MostroError> {
    let dispute = sqlx::query_as::<_, Dispute>(
        r#"
          SELECT *
          FROM disputes
          WHERE order_id == ?1
        "#,
    )
    .bind(order_id)
    .fetch_one(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(dispute)
}

pub async fn find_optional_dispute_by_order_id(
    pool: &SqlitePool,
    order_id: Uuid,
) -> Result<Option<Dispute>, MostroError> {
    sqlx::query_as::<_, Dispute>("SELECT * FROM disputes WHERE order_id = ?")
        .bind(order_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))
}

pub async fn update_order_to_initial_state(
    pool: &SqlitePool,
    order_id: Uuid,
    amount: i64,
    fee: i64,
    dev_fee: i64,
) -> Result<bool, MostroError> {
    let status = Status::Pending.to_string();
    let hash: Option<String> = None;
    let preimage: Option<String> = None;
    let buyer_invoice: Option<String> = None;

    let mut tx = begin_write(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    let result = sqlx::query(
        r#"
            UPDATE orders
            SET
            status = ?1,
            amount = ?2,
            fee = ?3,
            dev_fee = ?4,
            hash = ?5,
            preimage = ?6,
            buyer_invoice = ?7,
            taken_at = ?8,
            invoice_held_at = ?9
            WHERE id = ?10
        "#,
    )
    .bind(status)
    .bind(amount)
    .bind(fee)
    .bind(dev_fee)
    .bind(hash)
    .bind(preimage)
    .bind(buyer_invoice)
    .bind(0_i64)
    .bind(0_i64)
    .bind(order_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    let rows_affected = result.rows_affected();

    // The take is gone, and so is its payer declaration: the next take,
    // even by the same trade key, starts with none (payer history, §10.2).
    // Runs whatever `[payer_history]` says, like the prune job (D-10).
    sqlx::query("DELETE FROM order_payer_declarations WHERE order_id = ?1")
        .bind(order_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    tx.commit()
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(rows_affected > 0)
}

pub async fn reset_order_taken_at_time(
    pool: &SqlitePool,
    order_id: Uuid,
) -> Result<bool, MostroError> {
    let taken_at = 0_i64;
    let result = sqlx::query(
        r#"
            UPDATE orders
            SET
            taken_at = ?1
            WHERE id = ?2
        "#,
    )
    .bind(taken_at)
    .bind(order_id)
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    let rows_affected = result.rows_affected();

    Ok(rows_affected > 0)
}

pub async fn update_order_invoice_held_at_time(
    pool: &SqlitePool,
    order_id: Uuid,
    invoice_held_at: i64,
) -> Result<bool, MostroError> {
    let result = sqlx::query(
        r#"
            UPDATE orders
            SET
            invoice_held_at = ?1
            WHERE id = ?2
        "#,
    )
    .bind(invoice_held_at)
    .bind(order_id)
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    let rows_affected = result.rows_affected();

    Ok(rows_affected > 0)
}

/// Statuses from which a take (or a maker cancel) may still start: the
/// order has no live trade escrow yet. Used as the `WHERE` guard for the
/// pre-trade compare-and-swap writes below, so a writer working from a
/// stale snapshot loses cleanly instead of clobbering whoever committed
/// first.
const PRETRADE_STATUSES: &str = "'pending','waiting-taker-bond'";

/// Compare-and-swap a pre-trade status transition (`status` + `event_id`
/// only). Returns `false` when the order has already left the pre-trade
/// window — e.g. a take committed `waiting-payment` while a maker cancel
/// was publishing — letting the caller bail instead of resurrecting or
/// clobbering the row with a stale full-row write.
pub async fn cas_pretrade_order_status(
    pool: &SqlitePool,
    order_id: Uuid,
    new_status: Status,
    event_id: &str,
) -> Result<bool, MostroError> {
    let query = format!(
        "UPDATE orders SET status = ?1, event_id = ?2 \
         WHERE id = ?3 AND status IN ({PRETRADE_STATUSES})"
    );
    let result = sqlx::query(AssertSqlSafe(query.as_str()))
        .bind(new_status.to_string())
        .bind(event_id)
        .bind(order_id)
        .execute(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(result.rows_affected() > 0)
}

/// Compare-and-swap the winning taker's bond context onto the order row
/// (see `promote_taker_context_to_order`). Writes only the promoted
/// columns — never `status` — and only while the order is still
/// pre-trade, so a maker cancel that already committed is not undone, and
/// while its take window is still open at `now`
/// (`util::is_order_take_window_closed`): the order's expiration, or the
/// maker-bond guardian pulling it forward (#1084), may land while the taker
/// pays their bond. `order` must be the merged in-memory row (taker fields
/// applied). Returns `false` when the CAS missed.
pub async fn cas_promote_taker_context(
    pool: &SqlitePool,
    order: &Order,
    now: i64,
) -> Result<bool, MostroError> {
    let kind = order.get_order_kind().map_err(MostroInternalErr)?;
    let taker_columns = match kind {
        OrderKind::Buy => "seller_pubkey = ?2, master_seller_pubkey = ?3, trade_index_seller = ?4",
        OrderKind::Sell => {
            "buyer_pubkey = ?2, master_buyer_pubkey = ?3, trade_index_buyer = ?4, \
             buyer_invoice = ?5"
        }
    };
    let query = format!(
        "UPDATE orders SET {taker_columns}, fiat_amount = ?6, amount = ?7, fee = ?8, \
         dev_fee = ?9, created_at = ?10, taken_at = ?11 \
         WHERE id = ?1 AND status IN ({PRETRADE_STATUSES}) \
           AND (expires_at <= 0 OR expires_at > ?12)"
    );
    // The unused ?5 slot for buy orders binds a throwaway `None`.
    let buyer_invoice: Option<&str> = match kind {
        OrderKind::Sell => order.buyer_invoice.as_deref(),
        OrderKind::Buy => None,
    };
    let (trade_pubkey, identity, trade_index) = match kind {
        OrderKind::Buy => (
            &order.seller_pubkey,
            &order.master_seller_pubkey,
            order.trade_index_seller,
        ),
        OrderKind::Sell => (
            &order.buyer_pubkey,
            &order.master_buyer_pubkey,
            order.trade_index_buyer,
        ),
    };
    let result = sqlx::query(AssertSqlSafe(query.as_str()))
        .bind(order.id)
        .bind(trade_pubkey.as_deref())
        .bind(identity.as_deref())
        .bind(trade_index)
        .bind(buyer_invoice)
        .bind(order.fiat_amount)
        .bind(order.amount)
        .bind(order.fee)
        .bind(order.dev_fee)
        .bind(order.created_at)
        .bind(order.taken_at)
        .bind(now)
        .execute(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(result.rows_affected() > 0)
}

/// Compare-and-swap the full take-context transition: everything the take
/// handlers mutate on their in-memory row before persisting — taker
/// context, computed amounts, the take timestamp (`taken_at`, which the
/// scheduler's timeout-cancel query keys on), trade escrow material (when
/// the hold invoice was created) and the status/event pair — in one
/// guarded write.
///
/// The maker side is deliberately excluded: only the taker's pubkey,
/// master key and trade index are written, selected by order kind exactly
/// as `cas_promote_taker_context` does.
///
/// The `WHERE` guard depends on the caller, selected by
/// `from_waiting_buyer_invoice`:
///
/// - `false` — take paths (`take_sell`, `take_buy`, the bond resume): the
///   pre-trade statuses (`pending` / `waiting-taker-bond`) only, so a stale
///   take can never overwrite an already-committed one even if a future
///   change lets two take handlers overlap. The take window must also still
///   be open (`util::is_order_take_window_closed`): it can close during the
///   LND and relay round trips before this write, when the order expires or
///   loses its maker bond (#1190). A take that reads the clock just before
///   the window closes may still commit after it; the expiry job ends an
///   order only while it is pre-trade, so it does not undo that take.
/// - `true` — `show_hold_invoice` driven by `add_invoice`: exactly
///   `waiting-buyer-invoice` with the same buyer. The pre-trade statuses
///   are *not* accepted here: the waiting-state timeout job republishes a
///   sell order to `pending` and strips its taker, and a buyer snapshot
///   taken before that must lose rather than hand the order back to the
///   taker the timeout just removed.
///
/// Returns `false` when the order moved on meanwhile (e.g. a maker
/// cancel committed while the hold invoice was being created at LND) —
/// the caller must then cancel any orphaned invoice instead of
/// resurrecting the row.
pub async fn cas_complete_pretrade_take(
    pool: &SqlitePool,
    order: &Order,
    from_waiting_buyer_invoice: bool,
) -> Result<bool, MostroError> {
    // `?4` is the snapshot's buyer: for the buyer-invoice caller it is the
    // buyer who sent the invoice, so the row must still name them.
    let status_guard = if from_waiting_buyer_invoice {
        "status = 'waiting-buyer-invoice' AND buyer_pubkey = ?4".to_string()
    } else {
        let now = Timestamp::now().as_secs();
        format!("status IN ({PRETRADE_STATUSES}) AND (expires_at <= 0 OR expires_at > {now})")
    };
    // Only the taker side, selected by kind — same rule as
    // `cas_promote_taker_context`. The maker's pubkey, master key and trade
    // index are persisted at order creation and a take never learns new
    // values for them, so writing them back from the caller's snapshot can
    // only undo someone else's committed write: a maker trade-pubkey
    // rotation landing during the `create_hold_invoice` round trip used to
    // be reverted here, and only halfway, since `creator_pubkey` was left
    // alone — the resulting mismatch fails the
    // `seller_pubkey == creator_pubkey` gate in `handle_child_order`.
    let kind = order.get_order_kind().map_err(MostroInternalErr)?;
    let taker_columns = match kind {
        OrderKind::Sell => "buyer_pubkey = ?4, master_buyer_pubkey = ?6, trade_index_buyer = ?8",
        OrderKind::Buy => "seller_pubkey = ?5, master_seller_pubkey = ?7, trade_index_seller = ?9",
    };
    let query = format!(
        "UPDATE orders SET status = ?2, event_id = ?3, {taker_columns}, \
         fiat_amount = ?10, amount = ?11, fee = ?12, dev_fee = ?13, created_at = ?14, \
         buyer_invoice = ?15, preimage = ?16, hash = ?17, taken_at = ?18 \
         WHERE id = ?1 AND {status_guard}"
    );
    // The slots the unselected side would have used stay bound but unreferenced.
    let result = sqlx::query(AssertSqlSafe(query.as_str()))
        .bind(order.id)
        .bind(order.status.clone())
        .bind(order.event_id.clone())
        .bind(order.buyer_pubkey.as_deref())
        .bind(order.seller_pubkey.as_deref())
        .bind(order.master_buyer_pubkey.as_deref())
        .bind(order.master_seller_pubkey.as_deref())
        .bind(order.trade_index_buyer)
        .bind(order.trade_index_seller)
        .bind(order.fiat_amount)
        .bind(order.amount)
        .bind(order.fee)
        .bind(order.dev_fee)
        .bind(order.created_at)
        .bind(order.buyer_invoice.as_deref())
        .bind(order.preimage.as_deref())
        .bind(order.hash.as_deref())
        .bind(order.taken_at)
        .execute(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(result.rows_affected() > 0)
}

/// Compare-and-swap `waiting-buyer-invoice` → `active` once the buyer of an
/// already-funded order sends their payout invoice (`add_invoice`, escrow
/// paid). Writes only what that transition changes — the status, the
/// event id of the published revision and the buyer's invoice — and only
/// while the row still waits for *this* buyer's invoice over *this*
/// escrow (`buyer_pubkey` and `hash` as read).
///
/// A full-row write of the handler's snapshot would resurrect an order the
/// waiting-state timeout job canceled meanwhile — status, seller and
/// escrow hash restored over a hold invoice LND already refunded. Returns
/// `false` when the order moved on; the caller must then not report the
/// trade as active.
pub async fn cas_activate_after_buyer_invoice(
    pool: &SqlitePool,
    order: &Order,
) -> Result<bool, MostroError> {
    let result = sqlx::query(
        "UPDATE orders SET status = ?2, event_id = ?3, buyer_invoice = ?4 \
         WHERE id = ?1 AND status = ?5 AND buyer_pubkey = ?6 AND hash = ?7",
    )
    .bind(order.id)
    .bind(Status::Active.to_string())
    .bind(order.event_id.clone())
    .bind(order.buyer_invoice.as_deref())
    .bind(Status::WaitingBuyerInvoice.to_string())
    .bind(order.buyer_pubkey.as_deref())
    .bind(order.hash.as_deref())
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(result.rows_affected() > 0)
}

/// Compare-and-swap the maker's per-trade pubkey rotation
/// (see `trade_pubkey_action`). Writes only the maker-side trade pubkey
/// and `creator_pubkey` — never the status, the taker context or the
/// escrow material — and only while the order is still pre-trade.
///
/// The rotation handler reads the order, validates maker ownership and
/// then persists; a take (or the post-bond resume, whose
/// `create_hold_invoice` round trip keeps the order pre-trade for
/// seconds) can commit in between. A full-row write from the handler's
/// stale snapshot would revert that take — status back to `pending`,
/// `hash`/`preimage` NULLed, the seller's paid hold invoice orphaned.
/// Guarding on the pre-trade statuses makes the rotation lose cleanly
/// instead.
///
/// `maker_trade_pubkey` lands on the maker side fixed by the order kind:
/// the seller of a sell order, the buyer of a buy order. Returns `false`
/// when the CAS missed.
///
/// The maker bond on this order (`Requested` or `Locked`) moves to the new
/// key in the same transaction. Bonds name their owner by
/// trade pubkey, so a bond left on the old key would no longer belong to
/// the maker side of the order: the stale key could cancel as a taker and
/// release it, and no slash would find it. Taker bonds are not touched.
///
/// Caveat: surviving the row is not the same as surviving the flow. A take
/// already in flight when the rotation commits keeps addressing the maker
/// with the pre-rotation key it read at the top — `PayInvoice`,
/// `WaitingSellerToPay` — because those messages are built from its own
/// snapshot, not re-read after this write. The row ends up correct; the
/// in-flight conversation does not. Tracked in #911.
pub async fn cas_rotate_maker_trade_pubkey(
    pool: &SqlitePool,
    order_id: Uuid,
    kind: OrderKind,
    maker_trade_pubkey: &str,
) -> Result<bool, MostroError> {
    let maker_column = match kind {
        OrderKind::Sell => "seller_pubkey",
        OrderKind::Buy => "buyer_pubkey",
    };
    // `creator_pubkey` tracks the maker's current trade key, so both
    // columns take the same value: bind it once and reuse `?2`.
    let query = format!(
        "UPDATE orders SET {maker_column} = ?2, creator_pubkey = ?2 \
         WHERE id = ?1 AND status IN ({PRETRADE_STATUSES})"
    );
    let db_err = |e: sqlx::Error| MostroInternalErr(ServiceError::DbAccessError(e.to_string()));
    let mut tx = begin_write(pool).await.map_err(db_err)?;
    let result = sqlx::query(AssertSqlSafe(query.as_str()))
        .bind(order_id)
        .bind(maker_trade_pubkey)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    if result.rows_affected() == 0 {
        return Ok(false);
    }

    sqlx::query(
        "UPDATE bonds SET pubkey = ?2 \
         WHERE order_id = ?1 AND role = ?3 AND parent_bond_id IS NULL \
           AND state IN (?4, ?5)",
    )
    .bind(order_id)
    .bind(maker_trade_pubkey)
    .bind(BondRole::Maker.to_string())
    .bind(BondState::Requested.to_string())
    .bind(BondState::Locked.to_string())
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;

    Ok(true)
}

/// Atomically persist a validated Cashu escrow and advance the order status
/// (Cashu foundation CF-4, `docs/cashu/01-fundamentals.md` §6).
///
/// Compare-and-set: the three `cashu_*` columns and the status transition
/// are written in one `UPDATE … WHERE id = ? AND status = ? AND
/// cashu_escrow_locked_at IS NULL`, so there is no lock-without-advance
/// window, and a replayed or concurrent submission (already locked, or the
/// status moved on) matches zero rows instead of double-writing. Returns
/// whether a row matched.
///
/// The `NOT EXISTS` leg makes the escrow token **unique across orders**: the
/// 2-of-3 condition binds the token to a pair of trade keys, not to an order
/// id, so two orders that reuse the same trade keys would otherwise both
/// accept the very same token and go `Active` against a single redeemable
/// escrow. Callers should reject the reuse up front with a clear
/// `CantDoReason` (see [`cashu_escrow_token_in_use`]); this predicate is the
/// atomic backstop that closes the check-then-act race between two concurrent
/// submissions.
pub async fn update_order_cashu_escrow(
    pool: &SqlitePool,
    order_id: Uuid,
    mint_url: &str,
    token: &str,
    locked_at: i64,
    expected_status: Status,
    new_status: Status,
) -> Result<bool, MostroError> {
    let db_err = |e: sqlx::Error| MostroInternalErr(ServiceError::DbAccessError(e.to_string()));
    // A token that reached the lock already parsed in `verify_escrow_token`,
    // so an unparsable one here has no proofs to register.
    let ys = crate::cashu::escrow_proof_ys(token).unwrap_or_default();

    // One transaction: the lock and the proofs it consumes land together or
    // not at all, and the write lock taken by the UPDATE serialises two
    // submissions that carry the same proofs.
    let mut tx = begin_write(pool).await.map_err(db_err)?;
    let result = sqlx::query(
        r#"
            UPDATE orders
            SET
            cashu_mint_url = ?1,
            cashu_escrow_token = ?2,
            cashu_escrow_locked_at = ?3,
            status = ?4
            WHERE id = ?5 AND status = ?6 AND cashu_escrow_locked_at IS NULL
              AND NOT EXISTS (
                SELECT 1 FROM orders other
                WHERE other.cashu_escrow_token = ?2 AND other.id <> ?5
              )
        "#,
    )
    .bind(mint_url)
    .bind(token)
    .bind(locked_at)
    .bind(new_status.to_string())
    .bind(order_id)
    .bind(expected_status.to_string())
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    if result.rows_affected() == 0 {
        return Ok(false);
    }

    for y in &ys {
        let held_by_other: Option<(i64,)> =
            sqlx::query_as("SELECT 1 FROM cashu_escrow_proofs WHERE y = ?1 AND order_id <> ?2")
                .bind(y)
                .bind(order_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
        if held_by_other.is_some() {
            // Dropping `tx` rolls the order update back: nothing was locked.
            return Ok(false);
        }
        sqlx::query("INSERT OR IGNORE INTO cashu_escrow_proofs (y, order_id) VALUES (?1, ?2)")
            .bind(y)
            .bind(order_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
    }
    tx.commit().await.map_err(db_err)?;
    Ok(true)
}

/// Atomically claim an order's status transition (Track A **TA-2**).
///
/// Two concurrent `TakeBuy`/`TakeSell` events for the same pending order both
/// read a `Pending` copy and both pass the in-memory `check_status`, so without
/// this the loser goes on to write a full row built from its **stale** copy —
/// rewriting the status back to `WaitingPayment` and nulling every column it
/// does not know about, including a `cashu_escrow_token` the TA-1 CAS may have
/// persisted in the meantime. Claiming the transition first means only one
/// taker ever reaches the write, and the loser aborts having changed nothing.
///
/// `cashu_escrow_locked_at IS NULL` is belt-and-braces: an order whose escrow
/// is already funded must never be dragged back to an earlier status, whatever
/// its current one.
pub async fn claim_order_status(
    pool: &SqlitePool,
    order_id: Uuid,
    expected_status: Status,
    new_status: Status,
) -> Result<bool, MostroError> {
    let result = sqlx::query(
        r#"
            UPDATE orders
            SET status = ?1
            WHERE id = ?2 AND status = ?3 AND cashu_escrow_locked_at IS NULL
        "#,
    )
    .bind(new_status.to_string())
    .bind(order_id)
    .bind(expected_status.to_string())
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(result.rows_affected() > 0)
}

/// Whether some **other** order already holds this exact escrow token.
///
/// The escrow token's 2-of-3 condition commits to `{P_B, P_S, P_M}` — trade
/// keys, not an order id — so a client that reuses its trade keys across two
/// orders could submit the same token to both: the mint still reports the
/// proofs unspent until the first redeem, so both orders would pass validation
/// and go `Active` while only one escrow is redeemable. Used by
/// `add_cashu_escrow_action` to reject the reuse before touching the mint;
/// [`update_order_cashu_escrow`] repeats the predicate inside the CAS so two
/// concurrent submissions cannot both slip past this check.
///
/// Uniqueness is by proof, not by string: each `Y = hash_to_curve(secret)` is
/// recorded in `cashu_escrow_proofs` when an escrow locks, so a token
/// re-serialised around the same proofs is reused too. A token
/// that is split or merged into different proofs is a different escrow.
/// A proof stays registered to its order after the order ends: the 2-of-3
/// condition names that order's trade keys, so the token has no other use,
/// and releasing rows would need a hook in every terminal path (tracks B–D).
pub async fn cashu_escrow_token_in_use(
    pool: &SqlitePool,
    token: &str,
    exclude_order_id: Uuid,
) -> Result<bool, MostroError> {
    let db_err = |e: sqlx::Error| MostroInternalErr(ServiceError::DbAccessError(e.to_string()));
    // `SELECT 1` rather than a column: existence is the whole question, and
    // `orders.id` is stored as a BLOB uuid that would need decoding for nothing.
    let found: Option<(i64,)> = sqlx::query_as(
        r#"
          SELECT 1
          FROM orders
          WHERE cashu_escrow_token = ?1 AND id <> ?2
          LIMIT 1
        "#,
    )
    .bind(token)
    .bind(exclude_order_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;
    if found.is_some() {
        return Ok(true);
    }

    // The same proofs under another string.
    for y in crate::cashu::escrow_proof_ys(token).unwrap_or_default() {
        let held: Option<(i64,)> = sqlx::query_as(
            "SELECT 1 FROM cashu_escrow_proofs WHERE y = ?1 AND order_id <> ?2 LIMIT 1",
        )
        .bind(y)
        .bind(exclude_order_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        if held.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Every order with a locked Cashu escrow, for restore/monitoring after a
/// restart (CF-4). Deliberately **no** `status` predicate:
/// [`update_order_cashu_escrow`] advances the status in the same write as
/// the lock, so filtering on a status would skip legitimately locked rows
/// that have already moved on. Only re-add a status predicate if a separate
/// invariant guarantees locked rows never leave that status.
pub async fn find_locked_cashu_orders(pool: &SqlitePool) -> Result<Vec<Order>, MostroError> {
    sqlx::query_as::<_, Order>(
        r#"
          SELECT *
          FROM orders
          WHERE cashu_escrow_locked_at IS NOT NULL
          ORDER BY cashu_escrow_locked_at ASC
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))
}

/// Orders whose hold invoice still needs an LND subscription attached.
///
/// Two disjoint cases, and the second is the one that matters after a restart:
///
/// - a post-payment status with `invoice_held_at != 0` — the seller already
///   paid, so the subscription is there to observe settle/cancel. All three
///   such statuses belong here, not just `active`: an order reaches
///   `fiat-sent` and `dispute` with the escrow HTLC still locked, so a
///   restart in either one used to stop observing that invoice for the rest
///   of the run (#856). That is the window in which LND force-cancels an
///   accepted hold HTLC at the CLTV horizon, and
///   [`crate::flow::hold_invoice_canceled`] cannot react to a cancel it
///   never observes.
/// - `waiting-payment` / `waiting-buyer-invoice` with a hash — the invoice
///   exists but nobody has paid it yet. `invoice_held_at` is still 0 here
///   (only [`crate::flow::hold_invoice_paid`] ever writes it), which is why
///   that column cannot gate this branch: these rows would never match.
///   Missing this window is what makes a seller who paid during a restart
///   look like a seller who never paid.
///
/// Terminal and post-escrow statuses are deliberately absent: once the hold
/// is settled or canceled there is nothing left to observe.
pub async fn find_held_invoices(pool: &SqlitePool) -> Result<Vec<Order>, MostroError> {
    let order = sqlx::query_as::<_, Order>(
        r#"
          SELECT *
          FROM orders
          WHERE (invoice_held_at != 0 AND status IN ('active', 'fiat-sent', 'dispute'))
             OR (status IN ('waiting-payment', 'waiting-buyer-invoice') AND hash IS NOT NULL)
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(order)
}

/// Orders whose trade escrow is a paid hold invoice approaching the point
/// where the daemon must act before LND does: LND auto-cancels an accepted
/// hold invoice `invoices.holdexpirydelta` blocks before the HTLC's CLTV
/// expiry, silently refunding the seller while the order still looks live.
///
/// `held_before` is a unix cutoff on `invoice_held_at` (written by
/// [`crate::flow::hold_invoice_paid`] when the escrow was observed paid):
/// rows at or before it are due. Only `active` / `fiat-sent` qualify —
/// `dispute` already has a human solver in the loop (the reactive
/// `hold_invoice_canceled` path raises the alarm there), and every other
/// state has no live escrow to protect. `hash IS NOT NULL` because the
/// guardian needs the payment hash to cancel the invoice proactively.
pub async fn find_escrow_deadline_orders(
    pool: &SqlitePool,
    held_before: i64,
) -> Result<Vec<Order>, MostroError> {
    let orders = sqlx::query_as::<_, Order>(
        r#"
          SELECT *
          FROM orders
          WHERE status IN ('active', 'fiat-sent')
            AND invoice_held_at != 0
            AND invoice_held_at <= ?1
            AND hash IS NOT NULL
        "#,
    )
    .bind(held_before)
    .fetch_all(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(orders)
}

/// How many consecutive no-route failures the buyer payout of an order has
/// had (`orders.payout_no_route_streak`), which decides the routing fee cap
/// of its next attempt (#1163). `None` when the order does not exist.
/// Dispatch reads it with the claim ([`claim_buyer_payout`]); this is for
/// tests.
#[cfg(test)]
pub async fn payout_no_route_streak(
    pool: &SqlitePool,
    order_id: Uuid,
) -> Result<Option<i64>, MostroError> {
    sqlx::query_scalar::<_, i64>("SELECT payout_no_route_streak FROM orders WHERE id = ?")
        .bind(order_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))
}

/// LND's record of the buyer payout failure last accounted for on an order
/// (`orders.payout_failed_record_ns`, the record's `creation_time_ns`), or
/// `None` when no release has seen one. A looked-up failure with this same
/// value is not a new one (`failure_is_this_attempts` in
/// `src/app/release.rs`). `Ok(None)` also when the order does not exist.
pub async fn payout_failed_record_ns(
    pool: &SqlitePool,
    order_id: Uuid,
) -> Result<Option<i64>, MostroError> {
    sqlx::query_scalar::<_, Option<i64>>("SELECT payout_failed_record_ns FROM orders WHERE id = ?")
        .bind(order_id)
        .fetch_optional(pool)
        .await
        .map(Option::flatten)
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))
}

/// A buyer payout failure counted by [`record_counted_payout_failure`].
#[derive(Debug, Clone)]
pub struct CountedPayoutFailure {
    /// The order with this failure counted (`failed_payment`,
    /// `payment_attempts`), as written.
    pub order: Order,
    /// No attempt had been counted before this one (`payment_attempts` was
    /// 0): the buyer gets the first-failure notice.
    pub is_first_failure: bool,
}

/// Release a failed buyer payout's claim and count the failure, in one
/// guarded write (#1163).
///
/// The same write sets `failed_payment`, advances `payment_attempts` as
/// `Order::count_failed_payment` does (up to `retries_number`), and either
/// extends the no-route streak (`extends_no_route_streak`) or sets it back to
/// 0. Until it commits the claim is held, so neither the retry job
/// (`find_failed_payment`) nor an invoice replacement (`pay_new_invoice`) can
/// act on the order in between: a retry always reads the cap this failure
/// earned, and a replacement's reset can never be overwritten by the failure
/// of the invoice it replaced.
///
/// `failed_record_ns` is LND's record of this failure, when the caller has
/// one: it is stored as the one accounted for ([`payout_failed_record_ns`]),
/// and an earlier value is kept when there is none.
///
/// Scoped to `payment_hash` and `claimed_at` like [`fail_order_payout`]:
/// `Ok(None)` when this caller no longer owns the claim (nothing written, no
/// notification due). The counters are re-checked in the `UPDATE`, so a
/// concurrent writer between the read and the write also yields `Ok(None)`
/// and leaves the claim for reconciliation, never a lost count.
pub async fn record_counted_payout_failure(
    pool: &SqlitePool,
    order_id: Uuid,
    payment_hash: &str,
    claimed_at: Option<i64>,
    retries_number: i64,
    extends_no_route_streak: bool,
    failed_record_ns: Option<i64>,
) -> Result<Option<CountedPayoutFailure>, MostroError> {
    let db_err = |e: sqlx::Error| MostroInternalErr(ServiceError::DbAccessError(e.to_string()));
    let Some(before) = sqlx::query_as::<_, Order>(
        "SELECT * FROM orders WHERE id = ?1 AND payout_payment_hash = ?2 AND payout_claimed_at IS ?3",
    )
    .bind(order_id)
    .bind(payment_hash)
    .bind(claimed_at)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?
    else {
        return Ok(None);
    };

    let mut order = before.clone();
    order.count_failed_payment(retries_number);
    let result = sqlx::query(
        "UPDATE orders SET payout_payment_hash = NULL, payout_claimed_at = NULL, \
         failed_payment = ?1, payment_attempts = ?2, \
         payout_no_route_streak = CASE WHEN ?3 THEN payout_no_route_streak + 1 ELSE 0 END, \
         payout_failed_record_ns = COALESCE(?9, payout_failed_record_ns) \
         WHERE id = ?4 AND payout_payment_hash = ?5 AND payout_claimed_at IS ?6 \
         AND failed_payment IS ?7 AND payment_attempts IS ?8",
    )
    .bind(order.failed_payment)
    .bind(order.payment_attempts)
    .bind(extends_no_route_streak)
    .bind(order_id)
    .bind(payment_hash)
    .bind(claimed_at)
    .bind(before.failed_payment)
    .bind(before.payment_attempts)
    .bind(failed_record_ns)
    .execute(pool)
    .await
    .map_err(db_err)?;
    if result.rows_affected() == 0 {
        return Ok(None);
    }
    Ok(Some(CountedPayoutFailure {
        order,
        is_first_failure: before.payment_attempts == 0,
    }))
}

pub async fn find_failed_payment(pool: &SqlitePool) -> Result<Vec<Order>, MostroError> {
    // `payout_payment_hash IS NULL` excludes orders that already have a payout
    // in flight: retrying them would dispatch a second payment against the same
    // settled escrow. Those are resolved by `find_inflight_payouts` /
    // reconciliation instead.
    let order = sqlx::query_as::<_, Order>(
        r#"
          SELECT *
          FROM orders
          WHERE failed_payment == true AND status == 'settled-hold-invoice'
            AND payout_payment_hash IS NULL
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(order)
}

/// Atomically claim the buyer payout for `order_id` by persisting the payout
/// invoice's `payment_hash` (and a claim timestamp), but only while no payout is
/// already in flight and the order is still `settled-hold-invoice`. Returns
/// `Some(claimed_at)` — the unix-second timestamp sealed into the claim — when
/// this caller won, or `None` when it lost the CAS.
///
/// The CAS is the idempotency anchor: once set, `find_failed_payment` skips the
/// order and `pay_new_invoice` rejects invoice swaps, so a concurrent tick (or a
/// re-arm attempt) can never dispatch a second payout for the same escrow. The
/// returned `claimed_at` is a per-claim token: releases are scoped to it (not
/// just the hash), so when a retry re-claims the *same* invoice/hash a stale
/// caller from the previous attempt still loses the release CAS. It also lets
/// reconciliation ignore a just-claimed payout until LND has surely registered
/// it (grace window).
///
/// # Token caveats (wall-clock, not monotonic)
///
/// The token is `Utc::now().timestamp()`, which makes it *nearly* an
/// identity, not exactly one:
/// - **1-second resolution.** A claim released and re-claimed within the same
///   second yields an identical token, so a stale caller's release or touch
///   can match the newer claim. Not exploitable: every claim CAS also matches
///   on `payout_payment_hash`, so a same-token collision implies the same
///   invoice, and LND's duplicate rejection covers a re-send of it.
/// - **Backward clock steps.** `find_inflight_payouts` filters on
///   `payout_claimed_at <= now - grace`, so an NTP step backwards can make a
///   just-stamped claim immediately reconcilable. In practice the dispatch
///   task's queue heartbeat re-stamps the claim well inside the grace window,
///   which bounds the exposure.
///
/// The clean fix — a monotonic per-order sequence as the identity token, with
/// wall-clock kept only for the grace window — needs a migration and a change
/// to every claim CAS, and is deliberately left as future work.
pub async fn claim_order_payout(
    pool: &SqlitePool,
    order_id: Uuid,
    payment_hash: &str,
) -> Result<Option<i64>, MostroError> {
    Ok(claim_buyer_payout(pool, order_id, payment_hash)
        .await?
        .map(|claim| claim.claimed_at))
}

/// A payout claim taken by [`claim_buyer_payout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PayoutClaim {
    /// The claim's timestamp token (see [`claim_order_payout`]).
    pub claimed_at: i64,
    /// `orders.payout_no_route_streak` as of the claim, which sets the
    /// routing fee cap of this payout (#1163).
    pub no_route_streak: i64,
}

/// [`claim_order_payout`], returning the no-route streak from the same
/// write. The cap is read with the claim instead of after it: no separate
/// read can fail and leave the attempt at the first cap, and nothing is
/// awaited between the claim and the dispatch task's first refresh
/// (CodeRabbit review on #1167). The streak cannot change while the claim is
/// held: only the release of this claim and a new invoice write it, and a new
/// invoice is refused while a claim is held.
pub async fn claim_buyer_payout(
    pool: &SqlitePool,
    order_id: Uuid,
    payment_hash: &str,
) -> Result<Option<PayoutClaim>, MostroError> {
    let claimed_at = chrono::Utc::now().timestamp();
    let streak = sqlx::query_scalar::<_, i64>(
        "UPDATE orders SET payout_payment_hash = ?1, payout_claimed_at = ?2 \
         WHERE id = ?3 AND payout_payment_hash IS NULL AND status = 'settled-hold-invoice' \
         RETURNING payout_no_route_streak",
    )
    .bind(payment_hash)
    .bind(claimed_at)
    .bind(order_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(streak.map(|no_route_streak| PayoutClaim {
        claimed_at,
        no_route_streak,
    }))
}

/// Re-validate ownership of a payout claim and refresh its timestamp, as one
/// CAS.
///
/// Used by the dispatch task after waiting in the send-semaphore queue: a task
/// can queue past the reconcile grace window, and reconciliation may then
/// re-arm the claim (buyer prompted for a fresh invoice → different payment
/// hash), in which case a newer payout owns the order and the queued invoice
/// must not be sent. Refreshing `payout_claimed_at` — rather than merely
/// checking it — also restarts the reconcile grace clock, restoring the
/// invariant that a claim is never older than its send by more than the send
/// itself; a mere ownership check would leave reconciliation free to re-arm in
/// the instant between the check and LND registering the payment. The refresh
/// also invalidates any pre-touch snapshot a reconciler already holds: its
/// release CAS is scoped to the timestamp it observed, which no longer
/// matches.
///
/// Scoped to hash + token + `settled-hold-invoice` status: a marker lingering
/// on an order that has since gone terminal must never turn into a send.
/// Returns `Some(refreshed_at)` — the new per-claim token every later release
/// must be scoped to — when the caller still owned the claim, or `None` when
/// the claim was re-armed or replaced while queued (drop the send).
///
/// The token shares [`claim_order_payout`]'s wall-clock caveats (1-second
/// resolution, backward clock steps) — see the "Token caveats" section there;
/// the touch leans on the token harder than the claim does, so keep them in
/// mind before treating it as a strict identity.
pub async fn touch_order_payout_claim(
    pool: &SqlitePool,
    order_id: Uuid,
    payment_hash: &str,
    claimed_at: Option<i64>,
) -> Result<Option<i64>, MostroError> {
    let refreshed_at = chrono::Utc::now().timestamp();
    let result = sqlx::query(
        "UPDATE orders SET payout_claimed_at = ?1 \
         WHERE id = ?2 AND payout_payment_hash = ?3 AND payout_claimed_at IS ?4 \
           AND status = 'settled-hold-invoice'",
    )
    .bind(refreshed_at)
    .bind(order_id)
    .bind(payment_hash)
    .bind(claimed_at)
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    Ok((result.rows_affected() > 0).then_some(refreshed_at))
}

/// Clear the in-flight payout marker for `order_id` after a successful terminal
/// outcome (or as tidy-up once the order has moved to `Success`).
///
/// Scoped to both `payment_hash` and `claimed_at` (the per-claim token): the
/// release only fires when the marker still holds *this* caller's claim. A
/// status watcher can outlive its own claim (its stream stalls, reconciliation
/// resolves the payout, and a new payout — possibly with the same reused
/// invoice/hash — is claimed for the same order); scoping the CAS to the claim
/// timestamp stops such a stale watcher from erasing a *newer* claim and letting
/// a second payment be dispatched. `claimed_at` uses `IS` so a legacy NULL
/// timestamp still matches.
///
/// Returns `true` when this caller still owned the claim (the row was cleared),
/// so callers can gate their own terminal side-effects on claim ownership.
pub async fn clear_order_payout(
    pool: &SqlitePool,
    order_id: Uuid,
    payment_hash: &str,
    claimed_at: Option<i64>,
) -> Result<bool, MostroError> {
    let result = sqlx::query(
        "UPDATE orders SET payout_payment_hash = NULL, payout_claimed_at = NULL \
         WHERE id = ?1 AND payout_payment_hash = ?2 AND payout_claimed_at IS ?3",
    )
    .bind(order_id)
    .bind(payment_hash)
    .bind(claimed_at)
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    Ok(result.rows_affected() > 0)
}

/// Release the in-flight marker AND re-arm retry after a failed / unknown
/// terminal outcome: the next scheduler tick may dispatch a fresh payout once
/// the buyer supplies a new invoice.
///
/// Scoped to `payment_hash` and `claimed_at` for the same reason as
/// [`clear_order_payout`]: a stale caller must not re-arm retry against a newer
/// in-flight claim. Returns `true` when this caller still owned the claim, so
/// failure bookkeeping and buyer notifications can be gated on ownership.
pub async fn fail_order_payout(
    pool: &SqlitePool,
    order_id: Uuid,
    payment_hash: &str,
    claimed_at: Option<i64>,
) -> Result<bool, MostroError> {
    fail_order_payout_of_record(pool, order_id, payment_hash, claimed_at, None).await
}

/// [`fail_order_payout`] for a failure LND holds a record of
/// (`failed_record_ns`): the same write stores it as the one accounted for
/// ([`payout_failed_record_ns`]), so a later lookup that returns this record
/// again is not read as a new failure. An earlier value is kept when there is
/// none.
pub async fn fail_order_payout_of_record(
    pool: &SqlitePool,
    order_id: Uuid,
    payment_hash: &str,
    claimed_at: Option<i64>,
    failed_record_ns: Option<i64>,
) -> Result<bool, MostroError> {
    let result = sqlx::query(
        "UPDATE orders SET payout_payment_hash = NULL, payout_claimed_at = NULL, failed_payment = true, \
         payout_failed_record_ns = COALESCE(?4, payout_failed_record_ns) \
         WHERE id = ?1 AND payout_payment_hash = ?2 AND payout_claimed_at IS ?3",
    )
    .bind(order_id)
    .bind(payment_hash)
    .bind(claimed_at)
    .bind(failed_record_ns)
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    Ok(result.rows_affected() > 0)
}

/// Leave a settled order's buyer payout for `job_retry_failed_payments`
/// without counting a payment attempt: sets `failed_payment` (what that job
/// selects on) and leaves `payment_attempts` alone. Used while our own LND
/// cannot pay (#1063). Only touches a `settled-hold-invoice` order with no
/// payout in flight, so it can never orphan a claimed payout. Returns whether
/// a row was marked; `false` means the order is not in that state and the
/// caller should say so, since nothing is left for the retry job.
pub async fn mark_payout_deferred(pool: &SqlitePool, order_id: Uuid) -> Result<bool, MostroError> {
    let result = sqlx::query(
        "UPDATE orders SET failed_payment = true \
         WHERE id = ?1 AND status = ?2 AND payout_payment_hash IS NULL",
    )
    .bind(order_id)
    .bind(Status::SettledHoldInvoice.to_string())
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    Ok(result.rows_affected() > 0)
}

/// Orders with a buyer payout in flight (marker set) that are old enough to
/// reconcile: only those claimed at or before `claimed_before` (unix seconds)
/// are returned, so a payout still inside its grace window — where LND may not
/// have registered it yet — is never reconciled and mistaken for lost. Rows
/// predating the `payout_claimed_at` column (NULL) are always eligible.
/// Returns `(order_id, payout_payment_hash, payout_claimed_at)` tuples so the
/// caller can scope its release to the exact claim it observed.
///
/// Note: the `status = 'settled-hold-invoice'` filter means a marker left on an
/// order that has since moved to a terminal status (e.g. `Success` when the
/// post-finalize `clear_order_payout` lost to a DB blip) is never returned here.
/// Such a marker is inert residue — `find_failed_payment` and `pay_new_invoice`
/// also require `settled-hold-invoice`, so nothing ever acts on it — but it can
/// linger; treat a marker on a non-`settled-hold-invoice` order as stale.
pub async fn find_inflight_payouts(
    pool: &SqlitePool,
    claimed_before: i64,
) -> Result<Vec<(Uuid, String, Option<i64>)>, MostroError> {
    let rows = sqlx::query(
        r#"
          SELECT id, payout_payment_hash, payout_claimed_at
          FROM orders
          WHERE payout_payment_hash IS NOT NULL AND status == 'settled-hold-invoice'
            AND (payout_claimed_at IS NULL OR payout_claimed_at <= ?1)
        "#,
    )
    .bind(claimed_before)
    .fetch_all(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let id: Uuid = row
            .try_get("id")
            .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
        let hash: String = row
            .try_get("payout_payment_hash")
            .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
        let claimed_at: Option<i64> = row
            .try_get("payout_claimed_at")
            .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
        out.push((id, hash, claimed_at));
    }
    Ok(out)
}

/// Orders whose dev fee is due for a new payment attempt: unpaid, unclaimed,
/// and past any retry backoff (`dev_fee_next_attempt_at`, set by
/// `dev_fee::record_dev_fee_failure` after a failed attempt).
pub async fn find_unpaid_dev_fees(pool: &SqlitePool) -> Result<Vec<Order>, MostroError> {
    let orders = sqlx::query_as::<_, Order>(
        r#"
          SELECT *
          FROM orders
          WHERE (status = 'settled-hold-invoice' OR status = 'success')
            AND dev_fee > 0
            AND dev_fee_paid = 0
            AND (dev_fee_payment_hash IS NULL OR dev_fee_payment_hash = '')
            AND (dev_fee_next_attempt_at IS NULL OR dev_fee_next_attempt_at <= ?)
        "#,
    )
    .bind(chrono::Utc::now().timestamp())
    .fetch_all(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(orders)
}

pub async fn find_solver_pubkey(
    pool: &SqlitePool,
    solver_npub: String,
) -> Result<User, MostroError> {
    let user = sqlx::query_as::<_, User>(
        r#"
          SELECT *
          FROM users
          WHERE pubkey == ?1 AND  is_solver == true
          LIMIT 1
        "#,
    )
    .bind(solver_npub)
    .fetch_one(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(user)
}

/// Looks up a user that must exist: a missing row is an error, reported as
/// sqlx's `RowNotFound` like any other database failure. Callers that need
/// to tell the two apart use [`find_user_by_pubkey`].
pub async fn is_user_present(pool: &SqlitePool, public_key: String) -> Result<User, MostroError> {
    find_user_by_pubkey(pool, public_key).await?.ok_or_else(|| {
        MostroInternalErr(ServiceError::DbAccessError(
            sqlx::Error::RowNotFound.to_string(),
        ))
    })
}

/// Looks up a user by identity pubkey.
///
/// Returns `Ok(None)` when no row exists and propagates real database errors.
pub async fn find_user_by_pubkey(
    pool: &SqlitePool,
    public_key: String,
) -> Result<Option<User>, MostroError> {
    sqlx::query_as::<_, User>(
        r#"
            SELECT *
            FROM users
            WHERE pubkey == ?1
            LIMIT 1
        "#,
    )
    .bind(public_key)
    .fetch_optional(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))
}

pub async fn add_new_user(pool: &SqlitePool, new_user: User) -> Result<String, MostroError> {
    let created_at: Timestamp = Timestamp::now();
    let _result = sqlx::query(
        "
            INSERT INTO users (pubkey, is_admin,admin_password, is_solver, is_banned, category, last_trade_index, total_reviews, total_rating, last_rating, max_rating, min_rating, created_at, native_rating_sum, native_created_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?13)
        ",
    )
    .bind(new_user.pubkey.clone())
    .bind(new_user.is_admin)
    .bind(new_user.admin_password)
    .bind(new_user.is_solver)
    .bind(new_user.is_banned)
    .bind(new_user.category)
    .bind(new_user.last_trade_index)
    .bind(new_user.total_reviews)
    .bind(new_user.total_rating)
    .bind(new_user.last_rating)
    .bind(new_user.max_rating)
    .bind(new_user.min_rating)
    .bind(created_at.as_secs() as i64)
    .bind(new_user.native_rating_sum)
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    // Return the pubkey as stored (plain)
    Ok(new_user.pubkey)
}

pub async fn update_user_trade_index(
    pool: &SqlitePool,
    public_key: String,
    trade_index: i64,
) -> Result<bool, MostroError> {
    // Validate public key format (32-bytes hex)
    if !public_key.chars().all(|c| c.is_ascii_hexdigit()) || public_key.len() != 64 {
        return Err(MostroCantDo(CantDoReason::InvalidPubkey));
    }
    // Validate trade_index
    if trade_index < 0 {
        return Err(MostroCantDo(CantDoReason::InvalidTradeIndex));
    }

    let result = sqlx::query(
        r#"
            UPDATE users SET last_trade_index = ?1 WHERE pubkey = ?2
        "#,
    )
    .bind(trade_index)
    .bind(public_key)
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    let rows_affected = result.rows_affected();

    Ok(rows_affected > 0)
}

pub async fn buyer_has_pending_order(
    pool: &SqlitePool,
    pubkey: String,
) -> Result<bool, MostroError> {
    has_pending_order_with_status(pool, pubkey, "master_buyer_pubkey", "waiting-buyer-invoice")
        .await
}

pub async fn seller_has_pending_order(
    pool: &SqlitePool,
    pubkey: String,
) -> Result<bool, MostroError> {
    has_pending_order_with_status(pool, pubkey, "master_seller_pubkey", "waiting-payment").await
}

async fn has_pending_order_with_status(
    pool: &SqlitePool,
    pubkey: String,
    master_key_field: &str,
    status: &str,
) -> Result<bool, MostroError> {
    // Validate public key format (32-bytes hex)
    if !pubkey.chars().all(|c| c.is_ascii_hexdigit()) || pubkey.len() != 64 {
        return Err(MostroCantDo(CantDoReason::InvalidPubkey));
    }

    let exists = match master_key_field {
        "master_buyer_pubkey" => {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM orders WHERE master_buyer_pubkey = ? AND status = ?)",
            )
            .bind(pubkey)
            .bind(status)
            .fetch_one(pool)
            .await
        }
        "master_seller_pubkey" => sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM orders WHERE master_seller_pubkey = ? AND status = ?)",
        )
        .bind(pubkey)
        .bind(status)
        .fetch_one(pool)
        .await,
        _ => {
            return Err(MostroInternalErr(ServiceError::DbAccessError(
                "Invalid master key field".to_string(),
            )));
        }
    }
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    Ok(exists)
}

/// Claim the buyer or seller rating slot on an order (CAS).
///
/// Updates **only** the applicable unset flag and leaves the other untouched.
/// Buyer claims require `status = success`; seller claims allow `success` or
/// `settled-hold-invoice`.
///
/// Returns `Ok(true)` when this caller won the claim, or `Ok(false)` when the
/// flag was already set or the order left the eligible status window.
pub async fn claim_order_rating_flag(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    order_id: Uuid,
    buyer_side: bool,
) -> Result<bool, MostroError> {
    let result = if buyer_side {
        sqlx::query(
            "UPDATE orders SET buyer_sent_rate = 1 \
             WHERE id = ? AND buyer_sent_rate = 0 AND status = ?",
        )
        .bind(order_id)
        .bind(Status::Success.to_string())
        .execute(&mut **tx)
        .await
    } else {
        sqlx::query(
            "UPDATE orders SET seller_sent_rate = 1 \
             WHERE id = ? AND seller_sent_rate = 0 AND status IN (?, ?)",
        )
        .bind(order_id)
        .bind(Status::Success.to_string())
        .bind(Status::SettledHoldInvoice.to_string())
        .execute(&mut **tx)
        .await
    }
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(result.rows_affected() == 1)
}

/// Persist a user's aggregate rating columns.
///
/// `executor` may be a pool or an open transaction — callers that claim an
/// order rating flag in the same transaction should pass `&mut *tx` so the
/// flag claim and this write commit or roll back together.
///
/// Returns `Ok(true)` when a matching `users` row was updated.
#[allow(clippy::too_many_arguments)]
pub async fn update_user_rating<'e, E>(
    executor: E,
    public_key: String,
    last_rating: i64,
    min_rating: i64,
    max_rating: i64,
    total_reviews: i64,
    total_rating: f64,
    native_rating_sum: f64,
) -> Result<bool, MostroError>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    // Validate public key format (32-bytes hex)
    if !public_key.chars().all(|c| c.is_ascii_hexdigit()) || public_key.len() != 64 {
        return Err(MostroCantDo(CantDoReason::InvalidPubkey));
    }
    // Validate rating values
    if !(0..=5).contains(&last_rating) {
        return Err(MostroCantDo(CantDoReason::InvalidRating));
    }
    if !(0..=5).contains(&min_rating) || !(0..=5).contains(&max_rating) {
        return Err(MostroCantDo(CantDoReason::InvalidRating));
    }
    if MIN_RATING as i64 > last_rating || last_rating > MAX_RATING as i64 {
        return Err(MostroCantDo(CantDoReason::InvalidRating));
    }
    if total_reviews < 0 {
        return Err(MostroCantDo(CantDoReason::InvalidRating));
    }
    if total_rating < 0.0 || total_rating > (total_reviews * 5) as f64 {
        return Err(MostroCantDo(CantDoReason::InvalidRating));
    }
    if !(min_rating <= last_rating && last_rating <= max_rating) {
        return Err(MostroCantDo(CantDoReason::InvalidRating));
    }
    if !native_rating_sum.is_finite() || native_rating_sum < 0.0 {
        return Err(MostroCantDo(CantDoReason::InvalidRating));
    }
    let result = sqlx::query(
        r#"
            UPDATE users SET last_rating = ?1, min_rating = ?2, max_rating = ?3, total_reviews = ?4, total_rating = ?5, native_rating_sum = ?6 WHERE pubkey = ?7
        "#,
    )
    .bind(last_rating)
    .bind(min_rating)
    .bind(max_rating)
    .bind(total_reviews)
    .bind(total_rating)
    .bind(native_rating_sum)
    .bind(public_key)
    .execute(executor)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    let rows_affected = result.rows_affected();

    Ok(rows_affected > 0)
}

/// One row of `reputation_imports`: an attestation a user imported
/// (docs/REPUTATION_PORTABILITY.md §5.3, §6). `issuer` is the trust-list
/// entry's name, which deduplication is on; `issuer_key` is the key that
/// signed. The figures are what reversing the import subtracts.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct ReputationImportRow {
    pub attestation_id: String,
    pub issuer: String,
    pub issuer_key: String,
    pub subject: String,
    pub identity_pubkey: String,
    /// The trade key that sent the import, whose rating event shows it.
    pub trade_pubkey: Option<String>,
    pub reviews: i64,
    pub rating_hundredths: i64,
    pub since: i64,
    pub imported_at: i64,
}

impl ReputationImportRow {
    /// The figures the import merged, as core's merge and reversal take them.
    /// A row whose figures do not fit them was not written by an import, so
    /// it is an error, never a reversal that subtracts nothing.
    pub fn figures(&self) -> Result<ReputationImport, MostroError> {
        let out_of_range = || {
            MostroInternalErr(ServiceError::DbAccessError(format!(
                "reputation import {} has out-of-range figures",
                self.attestation_id
            )))
        };
        Ok(ReputationImport {
            reviews: u32::try_from(self.reviews).map_err(|_| out_of_range())?,
            rating_hundredths: u16::try_from(self.rating_hundredths).map_err(|_| out_of_range())?,
            since: u64::try_from(self.since).map_err(|_| out_of_range())?,
        })
    }
}

const REPUTATION_IMPORT_COLUMNS: &str = "attestation_id, issuer, issuer_key, subject, \
    identity_pubkey, trade_pubkey, reviews, rating_hundredths, since, imported_at";

/// Record an import. The unique indexes on `(issuer, subject)` and
/// `(issuer, identity_pubkey)` make a second import of the same source, or a
/// second account from one issuer for the same identity, fail here even when
/// two requests race: that failure is `ReputationAlreadyImported`.
pub async fn insert_reputation_import<'e, E>(
    executor: E,
    row: &ReputationImportRow,
) -> Result<(), MostroError>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO reputation_imports ({REPUTATION_IMPORT_COLUMNS}) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"
    )))
    .bind(&row.attestation_id)
    .bind(&row.issuer)
    .bind(&row.issuer_key)
    .bind(&row.subject)
    .bind(&row.identity_pubkey)
    .bind(&row.trade_pubkey)
    .bind(row.reviews)
    .bind(row.rating_hundredths)
    .bind(row.since)
    .bind(row.imported_at)
    .execute(executor)
    .await
    .map_err(|e| {
        let unique = e
            .as_database_error()
            .is_some_and(|db| db.is_unique_violation());
        if unique {
            MostroCantDo(CantDoReason::ReputationAlreadyImported)
        } else {
            MostroInternalErr(ServiceError::DbAccessError(e.to_string()))
        }
    })?;
    Ok(())
}

/// Write the reputation columns an import or its reversal changes.
pub async fn update_user_reputation<'e, E>(executor: E, user: &User) -> Result<bool, MostroError>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let result = sqlx::query(
        "UPDATE users SET total_reviews = ?1, total_rating = ?2, created_at = ?3, \
         native_created_at = ?4, min_rating = ?5, max_rating = ?6, last_rating = ?7, \
         seeded_reviews = ?8, seeded_rating_sum = ?9 WHERE pubkey = ?10",
    )
    .bind(user.total_reviews)
    .bind(user.total_rating)
    .bind(user.created_at)
    .bind(user.native_created_at)
    .bind(user.min_rating)
    .bind(user.max_rating)
    .bind(user.last_rating)
    .bind(user.seeded_reviews)
    .bind(user.seeded_rating_sum)
    .bind(&user.pubkey)
    .execute(executor)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    Ok(result.rows_affected() > 0)
}

/// The imports made with `issuer_key`, oldest first; with `imported_after`,
/// only those this node recorded at or after that time. This is what
/// revoking a compromised key selects: by the key and the node's own clock.
pub async fn reputation_imports_by_key(
    pool: &SqlitePool,
    issuer_key: &str,
    imported_after: Option<i64>,
) -> Result<Vec<ReputationImportRow>, MostroError> {
    sqlx::query_as::<_, ReputationImportRow>(AssertSqlSafe(format!(
        "SELECT {REPUTATION_IMPORT_COLUMNS} FROM reputation_imports \
         WHERE issuer_key = ?1 AND imported_at >= ?2 ORDER BY imported_at, attestation_id"
    )))
    .bind(issuer_key)
    .bind(imported_after.unwrap_or(i64::MIN))
    .fetch_all(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))
}

/// Every import recorded for an identity.
pub async fn reputation_imports_for_identity<'e, E>(
    executor: E,
    identity: &str,
) -> Result<Vec<ReputationImportRow>, MostroError>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    sqlx::query_as::<_, ReputationImportRow>(AssertSqlSafe(format!(
        "SELECT {REPUTATION_IMPORT_COLUMNS} FROM reputation_imports \
         WHERE identity_pubkey = ?1 ORDER BY imported_at, attestation_id"
    )))
    .bind(identity)
    .fetch_all(executor)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))
}

/// Open orderbook entries advertising this maker's reputation. Revocation
/// callers use their transaction to collect these before committing, then
/// queue their IDs for the reconciler to rebuild from current DB state.
pub async fn find_open_orders_by_maker<'e, E>(
    executor: E,
    identity: &str,
) -> Result<Vec<Uuid>, MostroError>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    sqlx::query_scalar(
        "SELECT id FROM orders WHERE status IN ('pending', 'waiting-taker-bond') \
         AND ((kind = 'sell' AND master_seller_pubkey = ?1) \
           OR (kind = 'buy' AND master_buyer_pubkey = ?1))",
    )
    .bind(identity)
    .fetch_all(executor)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))
}

/// Claim an import's reversal by deleting its receipt in the same
/// transaction as the aggregate update. `false` means it was already gone.
pub async fn delete_reputation_import<'e, E>(
    executor: E,
    attestation_id: &str,
) -> Result<bool, MostroError>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let result = sqlx::query("DELETE FROM reputation_imports WHERE attestation_id = ?1")
        .bind(attestation_id)
        .execute(executor)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    Ok(result.rows_affected() > 0)
}

/// The query behind [`completed_trades_for_identity`]: `?1` is the identity,
/// `?2` the earliest start date that may become the first trade. `+status`
/// keeps SQLite off `idx_orders_status`, which holds every `success` order,
/// and on the two master-key indexes; the node never runs `ANALYZE`, so the
/// planner cannot tell on its own.
pub(crate) const COMPLETED_TRADES_QUERY: &str =
    "SELECT COUNT(*), MIN(CASE WHEN started >= ?2 THEN started END) FROM ( \
       SELECT CASE WHEN taken_at > 0 THEN taken_at ELSE created_at END AS started \
       FROM orders WHERE +status = 'success' \
       AND (master_buyer_pubkey = ?1 OR master_seller_pubkey = ?1))";

/// An identity's completed trades on this node: how many `success` orders it
/// was the master buyer or seller of, and when the first of them started —
/// `taken_at`, or `created_at` for an order that never recorded it — among
/// those that started no earlier than `earliest_since`. An older one still
/// counts as a trade but does not date the first. Orders placed in full
/// privacy mode carry no master key and are not counted, and nothing an
/// import brought is either: this is native history only.
pub async fn completed_trades_for_identity(
    pool: &SqlitePool,
    identity: &str,
    earliest_since: i64,
) -> Result<(i64, Option<i64>), MostroError> {
    sqlx::query_as::<_, (i64, Option<i64>)>(COMPLETED_TRADES_QUERY)
        .bind(identity)
        .bind(earliest_since)
        .fetch_one(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))
}

/// Bind an account's reputation, as an issuer, to `destination`: an atomic
/// compare-and-set that succeeds only if the account is unbound or already
/// bound to that identity, and records the day of the export. Of two
/// concurrent requests for different identities, exactly one binds. Returns
/// whether it did.
pub async fn bind_reputation_export(
    pool: &SqlitePool,
    identity: &str,
    destination: &str,
    day: i64,
) -> Result<bool, MostroError> {
    let result = sqlx::query(
        "UPDATE users SET reputation_exported_to = ?2, reputation_exported_at = ?3 \
         WHERE pubkey = ?1 AND (reputation_exported_to IS NULL OR reputation_exported_to = ?2)",
    )
    .bind(identity)
    .bind(destination)
    .bind(day)
    .execute(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    Ok(result.rows_affected() > 0)
}

/// Move an account's reputation binding from `from` (`None`: unbound) to
/// `to`, as a compare-and-set on the current value, recording the day.
/// Returns whether it moved: a concurrent move finds the binding already
/// changed and does nothing.
pub async fn move_reputation_binding<'e, E>(
    executor: E,
    identity: &str,
    from: Option<&str>,
    to: &str,
    day: i64,
) -> Result<bool, MostroError>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let result = sqlx::query(
        "UPDATE users SET reputation_exported_to = ?3, reputation_exported_at = ?4 \
         WHERE pubkey = ?1 AND reputation_exported_to IS ?2",
    )
    .bind(identity)
    .bind(from)
    .bind(to)
    .bind(day)
    .execute(executor)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;
    Ok(result.rows_affected() > 0)
}

/// [`move_reputation_binding`] with the rebind authorisation `authorisation`
/// (its event id), once: the authorisation is recorded until `valid_until`
/// in the same transaction as the move, so it moves a binding once even if
/// the binding later comes back to its signer, and a move that does not
/// apply records nothing. Returns whether it moved. Records past their
/// `valid_until` are dropped on the way.
pub async fn move_reputation_binding_once(
    pool: &SqlitePool,
    identity: &str,
    from: &str,
    to: &str,
    day: i64,
    authorisation: &str,
    valid_until: i64,
) -> Result<bool, MostroError> {
    let db_err = |e: sqlx::Error| MostroInternalErr(ServiceError::DbAccessError(e.to_string()));
    let mut tx = begin_write(pool).await.map_err(db_err)?;
    // A write first: it takes SQLite's writer lock, so racing moves run one
    // after the other.
    sqlx::query(
        "DELETE FROM reputation_rebinds WHERE valid_until < CAST(strftime('%s', 'now') AS INTEGER)",
    )
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    let recorded =
        sqlx::query("INSERT OR IGNORE INTO reputation_rebinds (id, valid_until) VALUES (?1, ?2)")
            .bind(authorisation)
            .bind(valid_until)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?
            .rows_affected()
            > 0;
    if !recorded || !move_reputation_binding(&mut *tx, identity, Some(from), to, day).await? {
        tx.rollback().await.map_err(db_err)?;
        return Ok(false);
    }
    tx.commit().await.map_err(db_err)?;
    Ok(true)
}

/// The trust-list names that hold `issuer_key`: the names its imports were
/// recorded under, and the name it is bound to while an import is recorded
/// under that name. A name no import uses has nothing to deduplicate, so it
/// holds no key.
pub async fn reputation_issuer_names_for_key(
    pool: &SqlitePool,
    issuer_key: &str,
) -> Result<Vec<String>, MostroError> {
    sqlx::query_scalar::<_, String>(
        "SELECT issuer FROM reputation_imports WHERE issuer_key = ?1 \
         UNION SELECT k.issuer FROM reputation_issuer_keys k WHERE k.issuer_key = ?1 \
         AND EXISTS (SELECT 1 FROM reputation_imports i WHERE i.issuer = k.issuer) \
         ORDER BY issuer",
    )
    .bind(issuer_key)
    .fetch_all(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))
}

/// Bind `issuer_key` to the trust-list name `issuer`. A key bound to a name
/// an import is recorded under keeps that name and its date; one bound to a
/// name no import uses moves to `issuer`, so a name mistyped before the
/// first import can be corrected. Returns the name the key left, if it moved.
pub async fn record_reputation_issuer_key(
    pool: &SqlitePool,
    issuer_key: &str,
    issuer: &str,
    seen_at: i64,
) -> Result<Option<String>, MostroError> {
    let db_err = |e: sqlx::Error| MostroInternalErr(ServiceError::DbAccessError(e.to_string()));
    let mut tx = begin_write(pool).await.map_err(db_err)?;
    let bound: Option<String> =
        sqlx::query_scalar("SELECT issuer FROM reputation_issuer_keys WHERE issuer_key = ?1")
            .bind(issuer_key)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
    let written = sqlx::query(
        "INSERT INTO reputation_issuer_keys (issuer_key, issuer, first_seen_at) \
         VALUES (?1, ?2, ?3) \
         ON CONFLICT (issuer_key) DO UPDATE \
         SET issuer = excluded.issuer, first_seen_at = excluded.first_seen_at \
         WHERE reputation_issuer_keys.issuer <> excluded.issuer AND NOT EXISTS \
         (SELECT 1 FROM reputation_imports i WHERE i.issuer = reputation_issuer_keys.issuer)",
    )
    .bind(issuer_key)
    .bind(issuer)
    .bind(seen_at)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?
    .rows_affected();
    tx.commit().await.map_err(db_err)?;
    Ok(bound.filter(|_| written > 0))
}

/// Returns true only when the given `solver_pubkey` is assigned to the dispute
/// identified by `order_id` (`disputes.solver_pubkey` + `disputes.order_id`) and
/// the matching user row is a solver with read-write permission
/// (`users.is_solver = true` and `users.category = 2`).
pub async fn solver_has_write_permission(
    pool: &SqlitePool,
    solver_pubkey: &str,
    order_id: Uuid,
) -> Result<bool, MostroError> {
    let result = sqlx::query_scalar::<_, bool>(
        r#"
        SELECT EXISTS(
            SELECT 1
            FROM disputes d
            INNER JOIN users u ON u.pubkey = d.solver_pubkey
            WHERE d.solver_pubkey = ?1
              AND d.order_id = ?2
              AND u.is_solver = true
              AND u.category = 2
        )
        "#,
    )
    .bind(solver_pubkey)
    .bind(order_id)
    .fetch_one(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(result)
}

/// Ensures the caller may finalize a dispute (`admin-settle` / `admin-cancel`).
///
/// Requires the caller to be the assigned solver (`is_assigned_solver`). The
/// Mostro daemon identity (`caller_pubkey == admin_pubkey`) then bypasses solver
/// category checks, matching `admin_take_dispute`. Human solvers must also have
/// read-write permission on the assigned dispute.
pub async fn ensure_dispute_finalize_permission(
    pool: &SqlitePool,
    caller_pubkey: &str,
    admin_pubkey: &str,
    order_id: Uuid,
) -> Result<(), MostroError> {
    if !is_assigned_solver(pool, caller_pubkey, order_id).await? {
        return Err(MostroCantDo(CantDoReason::IsNotYourDispute));
    }
    if caller_pubkey == admin_pubkey {
        return Ok(());
    }
    if solver_has_write_permission(pool, caller_pubkey, order_id).await? {
        Ok(())
    } else {
        Err(MostroCantDo(CantDoReason::NotAuthorized))
    }
}

/// Is `pubkey` a registered solver of this node, with any permission level
/// (`read` or `read-write`)?
///
/// Unlike [`find_solver_pubkey`], which reports a missing row and a database
/// failure with the same error, this tells them apart: `Ok(false)` means the
/// key is not a solver.
pub async fn is_solver(pool: &SqlitePool, pubkey: &str) -> Result<bool, MostroError> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM users WHERE pubkey = ?1 AND is_solver = true)",
    )
    .bind(pubkey)
    .fetch_one(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))
}

/// The two `orders` columns `admin-order-info` reports that core's `Order`
/// does not carry: the in-flight payout marker (`payout_payment_hash`) and
/// when the seller's hold invoice was settled (`hold_settled_at`).
///
/// `None` when the order does not exist.
pub async fn find_order_payout_marker_and_settle_time(
    pool: &SqlitePool,
    order_id: Uuid,
) -> Result<Option<(Option<String>, Option<i64>)>, MostroError> {
    sqlx::query_as::<_, (Option<String>, Option<i64>)>(
        "SELECT payout_payment_hash, hold_settled_at FROM orders WHERE id = ?1",
    )
    .bind(order_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))
}

/// Returns true when `pubkey` corresponds to a solver user with read-write
/// permission (`users.is_solver = true` and `users.category = 2`), independent
/// of any dispute assignment. Use this when the caller is a prospective taker
/// rather than the currently assigned solver.
pub async fn user_has_solver_write_permission(
    pool: &SqlitePool,
    pubkey: &str,
) -> Result<bool, MostroError> {
    let result = sqlx::query_scalar::<_, bool>(
        r#"
        SELECT EXISTS(
            SELECT 1
            FROM users
            WHERE pubkey = ?1
              AND is_solver = true
              AND category = 2
        )
        "#,
    )
    .bind(pubkey)
    .fetch_one(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(result)
}

pub async fn is_assigned_solver(
    pool: &SqlitePool,
    solver_pubkey: &str,
    order_id: Uuid,
) -> Result<bool, MostroError> {
    tracing::info!(
        "Solver_pubkey: {} assigned to order {}",
        solver_pubkey,
        order_id
    );
    let result = sqlx::query(
        "SELECT EXISTS(SELECT 1 FROM disputes WHERE solver_pubkey = ? AND order_id = ?)",
    )
    .bind(solver_pubkey)
    .bind(order_id)
    .map(|row: SqliteRow| row.get(0))
    .fetch_one(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(result)
}

/// Check if a dispute has been taken over by admin (Mostro daemon)
/// This helps provide better error messages when solver tries to act on admin-taken disputes
pub async fn is_dispute_taken_by_admin(
    pool: &SqlitePool,
    order_id: Uuid,
    admin_pubkey: &str,
) -> Result<bool, MostroError> {
    // Get the dispute for this order
    let dispute = sqlx::query(
        "SELECT solver_pubkey FROM disputes WHERE order_id = ? AND status = 'in-progress'",
    )
    .bind(order_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    if let Some(row) = dispute {
        if let Some(solver_pubkey) = row
            .try_get::<Option<String>, _>("solver_pubkey")
            .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?
        {
            // Check if the current solver is the admin (mostro daemon)
            return Ok(solver_pubkey == admin_pubkey);
        }
    }

    Ok(false)
}

/// Find all orders for a user by their master key (for restore session).
/// Uses constants for excluded statuses to maintain consistency across queries.
///
/// Terminal orders that still owe a bond payout are kept
/// ([`HAS_CLAIMABLE_BOND_PAYOUT`]): the winner needs the order and its trade
/// index to answer Mostro's `AddInvoice` nudge, and nothing else in the
/// restore path carries bond state — `find_user_disputes_by_master_key`
/// drops the resolved dispute too. The clause is order-scoped rather than
/// recipient-scoped, so both parties see such an order; `bonds.pubkey` is a
/// trade key, not a master key, and the Phase 6 maker-refund row pays
/// `bond.pubkey` itself, so narrowing it in SQL would be wrong more often
/// than it would be tidy.
///
/// Each arm also returns the **other** party's trade pubkey
/// (`counterparty_trade_pubkey`): peer chat is end-to-end between the two
/// trade keys and never reaches this daemon, so a client restoring onto a
/// clean database can only re-derive the conversation keys — and re-fetch
/// its chat history from the relays — if it learns that pubkey again. It is
/// `NULL` while nobody has taken the order.
pub async fn find_user_orders_by_master_key(
    pool: &SqlitePool,
    master_key: &str,
) -> Result<Vec<RestoredOrdersInfo>, MostroError> {
    // Validate public key format (32-bytes hex)
    if !master_key.chars().all(|c| c.is_ascii_hexdigit()) || master_key.len() != 64 {
        return Err(MostroCantDo(CantDoReason::InvalidPubkey));
    }

    let sql_query = format!(
        r#"
        SELECT id as order_id, trade_index_buyer as trade_index, status,
               seller_pubkey as counterparty_trade_pubkey FROM orders 
        WHERE (master_buyer_pubkey = ?)
        AND (status NOT IN ({}) OR {})
        UNION ALL
        SELECT id as order_id, trade_index_seller as trade_index, status,
               buyer_pubkey as counterparty_trade_pubkey FROM orders 
        WHERE (master_seller_pubkey = ?)
        AND (status NOT IN ({}) OR {})
        "#,
        EXCLUDED_ORDER_STATUSES,
        HAS_CLAIMABLE_BOND_PAYOUT,
        EXCLUDED_ORDER_STATUSES,
        HAS_CLAIMABLE_BOND_PAYOUT
    );
    // SQLite binds positional `?` in order of appearance, and each
    // `UNION ALL` arm is `master_*_pubkey = ?` followed by the clause's
    // cutoff — so the two pairs interleave. `claim_window_cutoff()` is read
    // once so both arms filter on the same instant.
    let cutoff = claim_window_cutoff();
    let orders = sqlx::query_as::<_, RestoredOrdersInfo>(AssertSqlSafe(sql_query))
        .bind(master_key)
        .bind(cutoff)
        .bind(master_key)
        .bind(cutoff)
        .fetch_all(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(orders)
}

/// Find all disputes for a user by their master key (for restore session)
pub async fn find_user_disputes_by_master_key(
    pool: &SqlitePool,
    master_key: &str,
) -> Result<Vec<RestoredDisputesInfo>, MostroError> {
    // Validate public key format (32-bytes hex)
    if !master_key.chars().all(|c| c.is_ascii_hexdigit()) || master_key.len() != 64 {
        return Err(MostroCantDo(CantDoReason::InvalidPubkey));
    }

    let sql_query = format!(
        r#"
        SELECT
            d.id AS dispute_id,
            d.order_id AS order_id,
            COALESCE(
                CASE
                    WHEN o.master_buyer_pubkey = ? THEN o.trade_index_buyer
                    WHEN o.master_seller_pubkey = ? THEN o.trade_index_seller
                    ELSE 0
                END, 0
            ) AS trade_index,
            d.status AS status,
            CASE
                WHEN o.buyer_dispute = 1 AND o.seller_dispute = 0 THEN 'buyer'
                WHEN o.seller_dispute = 1 AND o.buyer_dispute = 0 THEN 'seller'
                ELSE NULL
            END AS initiator,
            d.solver_pubkey AS solver_pubkey
        FROM disputes d
        JOIN orders o ON d.order_id = o.id
        WHERE (o.master_buyer_pubkey = ? OR o.master_seller_pubkey = ?)
            AND d.status IN ({})
        "#,
        ACTIVE_DISPUTE_STATUSES
    );
    let restore_disputes = sqlx::query_as::<_, RestoredDisputesInfo>(AssertSqlSafe(sql_query))
        //CASE
        .bind(master_key)
        .bind(master_key)
        //WHERE
        .bind(master_key)
        .bind(master_key)
        .fetch_all(pool)
        .await
        .map_err(|e| MostroInternalErr(ServiceError::DbAccessError(e.to_string())))?;

    Ok(restore_disputes)
}

/// The actual work function that runs the restore session query.
async fn process_restore_session_work(
    pool: SqlitePool,
    master_key: String,
) -> Result<RestoreSessionInfo, MostroError> {
    // Find all active orders for this user
    let restore_orders = find_user_orders_by_master_key(&pool, &master_key).await?;
    // Find all active disputes for this user
    let restore_disputes = find_user_disputes_by_master_key(&pool, &master_key).await?;

    tracing::info!(
        "Background restore session completed with {} orders, {} disputes",
        restore_orders.len(),
        restore_disputes.len()
    );

    Ok(RestoreSessionInfo {
        restore_orders,
        restore_disputes,
    })
}

/// Background task manager for restore sessions
pub struct RestoreSessionManager {
    sender: tokio::sync::mpsc::Sender<Result<RestoreSessionInfo, MostroError>>,
    receiver: tokio::sync::mpsc::Receiver<Result<RestoreSessionInfo, MostroError>>,
}

impl Default for RestoreSessionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RestoreSessionManager {
    pub fn new() -> Self {
        let (sender, receiver) = tokio::sync::mpsc::channel(10);
        Self { sender, receiver }
    }

    /// Start a restore session background task
    pub async fn start_restore_session(
        &self,
        pool: SqlitePool,
        master_key: String,
    ) -> Result<(), MostroError> {
        let handle = tokio::runtime::Handle::current();
        self.spawn_worker(move || handle.block_on(process_restore_session_work(pool, master_key)));
        Ok(())
    }

    /// Run `work` on a blocking thread and deliver its outcome through the
    /// channel, whether it returns an error or panics.
    fn spawn_worker<F>(&self, work: F)
    where
        F: FnOnce() -> Result<RestoreSessionInfo, MostroError> + Send + 'static,
    {
        let sender = self.sender.clone();

        // Use spawn_blocking to avoid blocking the async runtime
        tokio::task::spawn_blocking(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                .unwrap_or_else(|_| {
                    Err(MostroInternalErr(ServiceError::UnexpectedError(
                        "restore session worker panicked".to_string(),
                    )))
                });
            if let Err(e) = &outcome {
                tracing::error!("Failed to process restore session work: {}", e);
            }
            // The manager keeps its own `sender`, so the channel never closes
            // on its own: a failure has to travel through it, otherwise the
            // receiver waits out the whole timeout.
            // No need for an async context just to send; this is a blocking thread.
            if let Err(e) = sender.blocking_send(outcome) {
                tracing::warn!(
                    "RestoreSessionManager: receiver dropped before sending result: {}",
                    e
                );
            }
        });
    }

    /// Check for completed restore session results
    pub async fn check_results(&mut self) -> Option<Result<RestoreSessionInfo, MostroError>> {
        self.receiver.try_recv().ok()
    }

    /// Wait for the next restore session result
    pub async fn wait_for_result(&mut self) -> Option<Result<RestoreSessionInfo, MostroError>> {
        self.receiver.recv().await
    }
}

// Add this cfg attribute if the code is *only* for testing
#[cfg(test)]
mod tests {
    use crate::app::bond::BondState;
    use mostro_core::error::CantDoReason;
    use mostro_core::prelude::MostroError;
    use sqlx::sqlite::{SqlitePool, SqlitePoolOptions};
    use sqlx::{AssertSqlSafe, Error};
    use std::collections::HashSet;

    const TEST_DB_URL: &str = "sqlite::memory:";

    // Helper function to set up the database and pool
    async fn setup_db() -> Result<SqlitePool, Error> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1) // Usually fine for simple tests
            .connect(TEST_DB_URL)
            .await?;

        // Create the table
        sqlx::query(
            r#"
            CREATE TABLE items (
                id INTEGER PRIMARY KEY,
                value TEXT NOT NULL
            )
            "#,
        )
        .execute(&pool)
        .await?;

        Ok(pool)
    }

    /// Create the orders table matching the production schema (base + dev_fee migration)
    async fn setup_orders_db() -> Result<SqlitePool, Error> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(TEST_DB_URL)
            .await?;

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS orders (
                id char(36) primary key not null,
                kind varchar(4) not null,
                event_id char(64) not null,
                hash char(64),
                preimage char(64),
                creator_pubkey char(64),
                cancel_initiator_pubkey char(64),
                dispute_initiator_pubkey char(64),
                buyer_pubkey char(64),
                master_buyer_pubkey char(64),
                seller_pubkey char(64),
                master_seller_pubkey char(64),
                status varchar(50) not null,
                price_from_api integer not null default 0,
                premium integer not null,
                payment_method varchar(500) not null,
                amount integer not null,
                min_amount integer default 0,
                max_amount integer default 0,
                buyer_dispute integer not null default 0,
                seller_dispute integer not null default 0,
                buyer_cooperativecancel integer not null default 0,
                seller_cooperativecancel integer not null default 0,
                fee integer not null default 0,
                routing_fee integer not null default 0,
                fiat_code varchar(5) not null,
                fiat_amount integer not null,
                buyer_invoice text,
                range_parent_id char(36),
                invoice_held_at integer default 0,
                taken_at integer default 0,
                created_at integer not null,
                buyer_sent_rate integer default 0,
                seller_sent_rate integer default 0,
                payment_attempts integer default 0,
                failed_payment integer default 0,
                expires_at integer not null,
                trade_index_seller integer default 0,
                trade_index_buyer integer default 0,
                next_trade_pubkey char(64),
                next_trade_index integer default 0,
                dev_fee integer default 0,
                dev_fee_paid integer not null default 0,
                dev_fee_payment_hash char(64),
                dev_fee_failed_attempts integer not null default 0,
                dev_fee_next_attempt_at integer,
                dev_fee_failed_hash char(64),
                cashu_mint_url text,
                cashu_escrow_token text,
                cashu_escrow_locked_at integer,
                payout_payment_hash char(64),
                payout_claimed_at integer,
                hold_settled_at integer,
                payout_no_route_streak integer not null default 0,
                payout_failed_record_ns integer
            )
            "#,
        )
        .execute(&pool)
        .await?;

        // Payer declarations: `update_order_to_initial_state` voids the
        // order's declaration in the same transaction, so the table has to
        // exist here. Same shape as the real migration.
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS order_payer_declarations (
                order_id char(36) PRIMARY KEY NOT NULL,
                payment_hash char(64) NOT NULL,
                declared_at integer NOT NULL,
                buyer_pubkey char(64),
                history_snapshot text
            )
            "#,
        )
        .execute(&pool)
        .await?;

        // `bonds` subset: the terminal-status filters join against it via
        // `HAS_CLAIMABLE_BOND_PAYOUT`, so the table has to exist here even
        // for the tests that never insert a row. Only the columns those
        // queries and their fixtures touch, mirroring the real migration's
        // NOT NULL / default shape.
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS bonds (
                id char(36) primary key not null,
                order_id char(36) not null,
                parent_bond_id char(36),
                child_order_id char(36),
                pubkey char(64) not null,
                role varchar(8) not null,
                amount_sats integer not null,
                slashed_share_sats integer not null default 0,
                state varchar(16) not null,
                slashed_reason varchar(16),
                slashed_at integer,
                created_at integer not null
            )
            "#,
        )
        .execute(&pool)
        .await?;

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS cashu_escrow_proofs (
                y char(66) primary key not null,
                order_id char(36) not null
            )
            "#,
        )
        .execute(&pool)
        .await?;

        Ok(pool)
    }

    /// Default claim window, in seconds: `Settings::get_bond()` is unset in
    /// unit tests, so `claim_window_cutoff` falls back to 15 days.
    const TEST_CLAIM_WINDOW_SECS: i64 = super::DEFAULT_CLAIM_WINDOW_SECONDS;

    /// A `slashed_at` comfortably inside the claim window.
    fn slashed_at_within_window() -> i64 {
        chrono::Utc::now().timestamp() - 3_600
    }

    /// A `slashed_at` comfortably outside it.
    fn slashed_at_outside_window() -> i64 {
        chrono::Utc::now().timestamp() - TEST_CLAIM_WINDOW_SECS - 3_600
    }

    /// Attach a bond row in `state` to `order_id`, for the payout-exception
    /// arms of the terminal-status filters.
    ///
    /// `slashed_at` is a parameter because the `'failed'` arm is bounded by
    /// it: a fixed timestamp would silently place every fixture outside the
    /// claim window and make the bounded arm untestable.
    async fn insert_bond(
        pool: &SqlitePool,
        order_id: uuid::Uuid,
        pubkey: &str,
        state: &str,
        slashed_at: i64,
    ) {
        sqlx::query(
            r#"
            INSERT INTO bonds (id, order_id, pubkey, role, amount_sats, state,
                               slashed_reason, slashed_at, created_at)
            VALUES (?1, ?2, ?3, 'taker', 10000, ?4, 'lost-dispute', ?5, 1700000000)
            "#,
        )
        .bind(uuid::Uuid::new_v4())
        .bind(order_id)
        .bind(pubkey)
        .bind(state)
        .bind(slashed_at)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Insert a minimal test order with the fields relevant to order status and dev fee queries.
    /// Binds `id` as `Uuid` so storage format matches production queries.
    async fn insert_test_order(
        pool: &SqlitePool,
        id: uuid::Uuid,
        status: &str,
        dev_fee: i64,
        dev_fee_paid: bool,
        dev_fee_payment_hash: Option<&str>,
    ) {
        sqlx::query(
            r#"
            INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                                amount, fiat_code, fiat_amount, created_at, expires_at,
                                failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                                dev_fee_payment_hash)
            VALUES (?1, 'buy', 'event123', ?2, 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400,
                    0, 0, ?3, ?4, ?5)
            "#,
        )
        .bind(id)
        .bind(status)
        .bind(dev_fee)
        .bind(dev_fee_paid)
        .bind(dev_fee_payment_hash)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Insert an order carrying explicit trade pubkeys, for the Phase 2
    /// active-trade-pubkey cache query.
    async fn insert_order_with_pubkeys(
        pool: &SqlitePool,
        id: uuid::Uuid,
        status: &str,
        creator: Option<&str>,
        buyer: Option<&str>,
        seller: Option<&str>,
    ) {
        sqlx::query(
            r#"
            INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                                amount, fiat_code, fiat_amount, created_at, expires_at,
                                creator_pubkey, buyer_pubkey, seller_pubkey)
            VALUES (?1, 'buy', 'event123', ?2, 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400, ?3, ?4, ?5)
            "#,
        )
        .bind(id)
        .bind(status)
        .bind(creator)
        .bind(buyer)
        .bind(seller)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn setup_disputes_table(pool: &SqlitePool) {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS disputes (
                id char(36) primary key not null,
                order_id char(36) unique not null,
                status varchar(10) not null,
                order_previous_status varchar(10) not null,
                solver_pubkey char(64),
                created_at integer not null,
                taken_at integer default 0
            )
            "#,
        )
        .execute(pool)
        .await
        .unwrap();
    }

    /// Phase 2 (docs/TRANSPORT_V2_SPEC.md §6): the active-trade-pubkey cache
    /// must include participants of every non-terminal order — **including
    /// disputed ones** — and the solvers of active disputes, while excluding
    /// terminal orders and resolved disputes.
    #[tokio::test]
    async fn find_active_trade_pubkeys_skips_empty_string_pubkeys() {
        // A present-but-empty pubkey column (`Some("")`) must be skipped, not
        // inserted as a zero-length "active key" — exercises the
        // `if !pk.is_empty()` guard for both the orders and disputes loops.
        let pool = setup_orders_db().await.unwrap();
        setup_disputes_table(&pool).await;

        insert_order_with_pubkeys(
            &pool,
            uuid::Uuid::new_v4(),
            "waiting-payment",
            Some("creator_only"),
            Some(""), // empty buyer pubkey → skipped
            Some(""), // empty seller pubkey → skipped
        )
        .await;
        // Active dispute whose solver pubkey is the empty string → skipped.
        sqlx::query(
            "INSERT INTO disputes (id, order_id, status, order_previous_status, solver_pubkey, created_at) \
             VALUES (?1, ?2, 'in-progress', 'fiat-sent', '', 1700000000)",
        )
        .bind(uuid::Uuid::new_v4())
        .bind(uuid::Uuid::new_v4())
        .execute(&pool)
        .await
        .unwrap();

        let keys: HashSet<String> = super::find_active_trade_pubkeys(&pool)
            .await
            .unwrap()
            .into_iter()
            .collect();

        assert!(keys.contains("creator_only"));
        assert!(
            !keys.contains(""),
            "empty-string pubkeys must never be treated as active keys"
        );
        assert_eq!(keys.len(), 1, "only the non-empty creator key is active");
    }

    #[tokio::test]
    async fn find_active_trade_pubkeys_keeps_takers_with_a_pending_bond() {
        // A bonded take does not write the taker onto the order until the bond
        // locks: the key lives only in `bonds`. The event loop recognizes it
        // when the take is accepted (#857), and the rebuild must not undo that.
        let pool = setup_orders_db().await.unwrap();
        setup_disputes_table(&pool).await;

        let waiting = uuid::Uuid::new_v4();
        insert_order_with_pubkeys(
            &pool,
            waiting,
            "waiting-taker-bond",
            Some("maker"),
            None,
            None,
        )
        .await;
        insert_bond(&pool, waiting, "taker_pending", "requested", 0).await;

        // Terminal order: its taker bond is over, the key must drop out.
        let done = uuid::Uuid::new_v4();
        insert_order_with_pubkeys(&pool, done, "canceled", Some("maker_done"), None, None).await;
        insert_bond(&pool, done, "taker_done", "requested", 0).await;

        let keys: HashSet<String> = super::find_active_trade_pubkeys(&pool)
            .await
            .unwrap()
            .into_iter()
            .collect();

        assert!(keys.contains("taker_pending"));
        assert!(!keys.contains("taker_done"));
    }

    /// `is_active_trade_pubkey` must agree with the rebuild key by key, on
    /// every arm: a key it recognizes that the rebuild would drop, or the
    /// reverse, brings back the lag #857 removes.
    #[tokio::test]
    async fn is_active_trade_pubkey_pinned_same_keys_as_the_rebuild() {
        let pool = setup_orders_db().await.unwrap();
        setup_disputes_table(&pool).await;

        let order = |status: &'static str, prefix: &'static str| {
            let pool = pool.clone();
            async move {
                let id = uuid::Uuid::new_v4();
                let (c, b, s) = (
                    format!("{prefix}_creator"),
                    format!("{prefix}_buyer"),
                    format!("{prefix}_seller"),
                );
                insert_order_with_pubkeys(&pool, id, status, Some(&c), Some(&b), Some(&s)).await;
                id
            }
        };
        order("active", "active").await;
        order("dispute", "disputed").await;
        order("success", "done").await;
        let owed = order("canceled-by-admin", "owed").await;
        insert_bond(
            &pool,
            owed,
            "owed_buyer",
            "pending-payout",
            slashed_at_within_window(),
        )
        .await;
        let failed_old = order("canceled-by-admin", "failed_old").await;
        insert_bond(
            &pool,
            failed_old,
            "failed_old_buyer",
            "failed",
            slashed_at_outside_window(),
        )
        .await;
        let bonded = order("waiting-taker-bond", "bonded").await;
        insert_bond(&pool, bonded, "bond_taker", "requested", 0).await;
        let bonded_done = order("expired", "bonded_done").await;
        insert_bond(&pool, bonded_done, "bond_taker_done", "locked", 0).await;
        for (status, solver) in [("in-progress", "solver_active"), ("settled", "solver_done")] {
            sqlx::query(
                "INSERT INTO disputes (id, order_id, status, order_previous_status, solver_pubkey, created_at) \
                 VALUES (?1, ?2, ?3, 'fiat-sent', ?4, 1700000000)",
            )
            .bind(uuid::Uuid::new_v4())
            .bind(uuid::Uuid::new_v4())
            .bind(status)
            .bind(solver)
            .execute(&pool)
            .await
            .unwrap();
        }

        let rebuilt: HashSet<String> = super::find_active_trade_pubkeys(&pool)
            .await
            .unwrap()
            .into_iter()
            .collect();
        let mut candidates: Vec<String> = [
            "active",
            "disputed",
            "done",
            "owed",
            "failed_old",
            "bonded",
            "bonded_done",
        ]
        .iter()
        .flat_map(|p| ["creator", "buyer", "seller"].map(|r| format!("{p}_{r}")))
        .collect();
        candidates.extend(
            [
                "bond_taker",
                "bond_taker_done",
                "solver_active",
                "solver_done",
                "stranger",
                "",
            ]
            .map(String::from),
        );

        for key in &candidates {
            assert_eq!(
                super::is_active_trade_pubkey(&pool, key).await.unwrap(),
                rebuilt.contains(key),
                "is_active_trade_pubkey and the rebuild disagree on {key:?}"
            );
        }
        // The fixture exercises both answers on every arm.
        for key in ["active_buyer", "owed_seller", "bond_taker", "solver_active"] {
            assert!(rebuilt.contains(key), "{key} should be active");
        }
        for key in [
            "done_buyer",
            "failed_old_buyer",
            "bond_taker_done",
            "solver_done",
        ] {
            assert!(!rebuilt.contains(key), "{key} should not be active");
        }
    }

    #[tokio::test]
    async fn find_active_trade_pubkeys_covers_active_and_disputed_excludes_terminal() {
        let pool = setup_orders_db().await.unwrap();
        setup_disputes_table(&pool).await;

        // Active order — all three keys are "known".
        insert_order_with_pubkeys(
            &pool,
            uuid::Uuid::new_v4(),
            "waiting-payment",
            Some("creator_active"),
            Some("buyer_active"),
            Some("seller_active"),
        )
        .await;
        // Disputed order — still active (the load-bearing nuance: 'dispute' is
        // NOT in TERMINAL_ORDER_STATUSES), so its keys must be included.
        insert_order_with_pubkeys(
            &pool,
            uuid::Uuid::new_v4(),
            "dispute",
            Some("creator_disp"),
            Some("buyer_disp"),
            Some("seller_disp"),
        )
        .await;
        // Terminal orders — excluded.
        insert_order_with_pubkeys(
            &pool,
            uuid::Uuid::new_v4(),
            "success",
            Some("creator_succ"),
            Some("buyer_succ"),
            Some("seller_succ"),
        )
        .await;
        insert_order_with_pubkeys(
            &pool,
            uuid::Uuid::new_v4(),
            "canceled",
            Some("creator_canc"),
            None,
            None,
        )
        .await;
        // Terminal statuses whose serialized form is hyphenated. These are the
        // ones a mis-spelled TERMINAL_ORDER_STATUSES silently fails to match,
        // so they must be covered explicitly.
        insert_order_with_pubkeys(
            &pool,
            uuid::Uuid::new_v4(),
            "cooperatively-canceled",
            Some("creator_coop"),
            Some("buyer_coop"),
            Some("seller_coop"),
        )
        .await;
        insert_order_with_pubkeys(
            &pool,
            uuid::Uuid::new_v4(),
            "canceled-by-admin",
            Some("creator_cba"),
            None,
            None,
        )
        .await;
        insert_order_with_pubkeys(
            &pool,
            uuid::Uuid::new_v4(),
            "settled-by-admin",
            Some("creator_sba"),
            None,
            None,
        )
        .await;
        insert_order_with_pubkeys(
            &pool,
            uuid::Uuid::new_v4(),
            "completed-by-admin",
            Some("creator_cpa"),
            None,
            None,
        )
        .await;

        // Active dispute with an assigned solver → solver key included.
        sqlx::query(
            "INSERT INTO disputes (id, order_id, status, order_previous_status, solver_pubkey, created_at) \
             VALUES (?1, ?2, 'in-progress', 'fiat-sent', 'solver_active', 1700000000)",
        )
        .bind(uuid::Uuid::new_v4())
        .bind(uuid::Uuid::new_v4())
        .execute(&pool)
        .await
        .unwrap();
        // Resolved dispute → its solver is NOT included.
        sqlx::query(
            "INSERT INTO disputes (id, order_id, status, order_previous_status, solver_pubkey, created_at) \
             VALUES (?1, ?2, 'settled', 'fiat-sent', 'solver_settled', 1700000000)",
        )
        .bind(uuid::Uuid::new_v4())
        .bind(uuid::Uuid::new_v4())
        .execute(&pool)
        .await
        .unwrap();

        let keys: HashSet<String> = super::find_active_trade_pubkeys(&pool)
            .await
            .unwrap()
            .into_iter()
            .collect();

        for k in [
            "creator_active",
            "buyer_active",
            "seller_active",
            "creator_disp",
            "buyer_disp",
            "seller_disp",
            "solver_active",
        ] {
            assert!(keys.contains(k), "{k} should be a known active key");
        }
        for k in [
            "creator_succ",
            "buyer_succ",
            "seller_succ",
            "creator_canc",
            "solver_settled",
            "creator_coop",
            "buyer_coop",
            "seller_coop",
            "creator_cba",
            "creator_sba",
            "creator_cpa",
        ] {
            assert!(
                !keys.contains(k),
                "{k} must NOT be known (terminal/resolved)"
            );
        }
    }

    /// Restore-session must not hand back orders that are already over.
    ///
    /// Four of the eight excluded statuses serialize with hyphens
    /// (`canceled-by-admin`, `settled-by-admin`, `completed-by-admin`,
    /// `cooperatively-canceled`). A status list written without them still
    /// filters the single-word ones, so the query keeps *looking* correct
    /// while quietly restoring dead orders — which is why every hyphenated
    /// status is asserted here individually.
    #[tokio::test]
    async fn find_user_orders_by_master_key_excludes_all_terminal_statuses() {
        let pool = setup_orders_db().await.unwrap();
        let master_key = "a".repeat(64);

        async fn insert_for_master(pool: &SqlitePool, status: &str, master_key: &str) {
            sqlx::query(
                r#"
                INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                                    amount, fiat_code, fiat_amount, created_at, expires_at,
                                    master_buyer_pubkey, trade_index_buyer)
                VALUES (?1, 'buy', 'event123', ?2, 0, 'lightning',
                        100000, 'USD', 100, 1700000000, 1700086400, ?3, 1)
                "#,
            )
            .bind(uuid::Uuid::new_v4())
            .bind(status)
            .bind(master_key)
            .execute(pool)
            .await
            .unwrap();
        }

        // One live order — the only row the user should get back.
        insert_for_master(&pool, "waiting-payment", &master_key).await;

        for status in [
            "expired",
            "success",
            "canceled",
            "dispute",
            "canceled-by-admin",
            "completed-by-admin",
            "settled-by-admin",
            "cooperatively-canceled",
        ] {
            insert_for_master(&pool, status, &master_key).await;
        }

        let orders = super::find_user_orders_by_master_key(&pool, &master_key)
            .await
            .unwrap();

        let statuses: Vec<&str> = orders.iter().map(|o| o.status.as_str()).collect();
        assert_eq!(
            statuses,
            vec!["waiting-payment"],
            "restore must return only the live order, got {statuses:?}"
        );
    }

    /// The two states [`HAS_CLAIMABLE_BOND_PAYOUT`] names are SQL literals,
    /// so a rename on `BondState` would leave them silently matching nothing
    /// — the same failure mode as the unhyphenated status constants this
    /// change fixes. Pin them against the enum's own serialization.
    #[test]
    fn claimable_bond_states_match_bond_state_display() {
        for state in [BondState::PendingPayout, BondState::Failed] {
            let literal = format!("'{state}'");
            assert!(
                super::HAS_CLAIMABLE_BOND_PAYOUT.contains(&literal),
                "{literal} missing from the claimable-payout clause"
            );
        }
    }

    /// A terminal order that still owes a bond payout must stay restorable.
    ///
    /// After `admin_cancel_action` the order is `canceled-by-admin` and its
    /// dispute is resolved, yet the slashed bond can sit in `pending-payout`
    /// waiting for the winner's invoice. Nothing else in the restore path
    /// carries bond state, so dropping the order here costs the winner the
    /// trade index they need to claim — and `process_one_bond` forfeits the
    /// bond when the claim window elapses.
    #[tokio::test]
    async fn find_user_orders_by_master_key_keeps_terminal_orders_owing_a_payout() {
        let pool = setup_orders_db().await.unwrap();
        let master_key = "a".repeat(64);

        async fn insert_for_master(
            pool: &SqlitePool,
            status: &str,
            master_key: &str,
        ) -> uuid::Uuid {
            let id = uuid::Uuid::new_v4();
            sqlx::query(
                r#"
                INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                                    amount, fiat_code, fiat_amount, created_at, expires_at,
                                    master_buyer_pubkey, trade_index_buyer)
                VALUES (?1, 'buy', 'event123', ?2, 0, 'lightning',
                        100000, 'USD', 100, 1700000000, 1700086400, ?3, 7)
                "#,
            )
            .bind(id)
            .bind(status)
            .bind(master_key)
            .execute(pool)
            .await
            .unwrap();
            id
        }

        // Terminal, no obligation left → still excluded.
        insert_for_master(&pool, "canceled-by-admin", &master_key).await;
        // Terminal, but a bond is awaiting the winner's invoice → kept.
        let owed = insert_for_master(&pool, "canceled-by-admin", &master_key).await;
        insert_bond(
            &pool,
            owed,
            &"b".repeat(64),
            "pending-payout",
            slashed_at_within_window(),
        )
        .await;
        // A payout that exhausted its retries is still claimable inside the
        // window (`apply_invoice` accepts `Failed`), so it counts too.
        let failed = insert_for_master(&pool, "cooperatively-canceled", &master_key).await;
        insert_bond(
            &pool,
            failed,
            &"c".repeat(64),
            "failed",
            slashed_at_within_window(),
        )
        .await;
        // A settled bond on a terminal order owes nothing → excluded.
        let done = insert_for_master(&pool, "settled-by-admin", &master_key).await;
        insert_bond(
            &pool,
            done,
            &"d".repeat(64),
            "slashed",
            slashed_at_within_window(),
        )
        .await;

        let orders = super::find_user_orders_by_master_key(&pool, &master_key)
            .await
            .unwrap();

        let mut ids: Vec<uuid::Uuid> = orders.iter().map(|o| o.order_id).collect();
        ids.sort();
        let mut expected = vec![owed, failed];
        expected.sort();
        assert_eq!(
            ids, expected,
            "only the terminal orders with an open payout may be restored"
        );
        assert!(
            orders.iter().all(|o| o.trade_index == 7),
            "the trade index must come back with them — it is what the claim needs"
        );

        // The contract is "a *closed* order with a claim attached stays
        // restorable" — pin the status so a future change cannot satisfy the
        // id assertion by quietly keeping these orders non-terminal.
        let mut statuses: Vec<&str> = orders.iter().map(|o| o.status.as_str()).collect();
        statuses.sort_unstable();
        assert_eq!(
            statuses,
            vec!["canceled-by-admin", "cooperatively-canceled"],
            "the restored rows must be the terminal ones, still carrying their terminal status"
        );
    }

    /// The `'failed'` arm is bounded by the claim window, the `'pending-payout'`
    /// arm is not. This test pins both halves of that asymmetry, because the
    /// obvious "cleanup" is to give them the same bound and that breaks the
    /// one that matters.
    ///
    /// - `failed` inside the window: `apply_invoice` still accepts an invoice
    ///   on it, so the claim is live and the order stays restorable.
    /// - `failed` outside the window: `apply_invoice` rejects, and nothing
    ///   ever moves the row out of `Failed` again — keeping it would restore a
    ///   dead order forever.
    /// - `pending-payout` outside the window: still kept. A retry budget
    ///   exhausted on an `Indeterminate` failure keeps the invoice, so
    ///   `process_one_bond` never forfeits it; the payout is in flight and
    ///   bounding this arm would strand a live claim.
    #[tokio::test]
    async fn find_user_orders_by_master_key_bounds_only_the_failed_payout_arm() {
        let pool = setup_orders_db().await.unwrap();
        let master_key = "a".repeat(64);

        async fn insert_for_master(
            pool: &SqlitePool,
            status: &str,
            master_key: &str,
        ) -> uuid::Uuid {
            let id = uuid::Uuid::new_v4();
            sqlx::query(
                r#"
                INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                                    amount, fiat_code, fiat_amount, created_at, expires_at,
                                    master_buyer_pubkey, trade_index_buyer)
                VALUES (?1, 'buy', 'event123', ?2, 0, 'lightning',
                        100000, 'USD', 100, 1700000000, 1700086400, ?3, 7)
                "#,
            )
            .bind(id)
            .bind(status)
            .bind(master_key)
            .execute(pool)
            .await
            .unwrap();
            id
        }

        let failed_live = insert_for_master(&pool, "canceled-by-admin", &master_key).await;
        insert_bond(
            &pool,
            failed_live,
            &"b".repeat(64),
            "failed",
            slashed_at_within_window(),
        )
        .await;

        let failed_expired = insert_for_master(&pool, "canceled-by-admin", &master_key).await;
        insert_bond(
            &pool,
            failed_expired,
            &"c".repeat(64),
            "failed",
            slashed_at_outside_window(),
        )
        .await;

        let pending_old = insert_for_master(&pool, "cooperatively-canceled", &master_key).await;
        insert_bond(
            &pool,
            pending_old,
            &"d".repeat(64),
            "pending-payout",
            slashed_at_outside_window(),
        )
        .await;

        let orders = super::find_user_orders_by_master_key(&pool, &master_key)
            .await
            .unwrap();
        let mut ids: Vec<uuid::Uuid> = orders.iter().map(|o| o.order_id).collect();
        ids.sort();
        let mut expected = vec![failed_live, pending_old];
        expected.sort();
        assert_eq!(
            ids, expected,
            "a `failed` bond past the claim window must stop keeping its order alive, \
             while `pending-payout` stays kept regardless of age"
        );
    }

    /// The same bound must hold for the known-key set: an expired `failed`
    /// claim cannot keep trade keys on the anti-spam fast path forever.
    #[tokio::test]
    async fn find_active_trade_pubkeys_bounds_only_the_failed_payout_arm() {
        let pool = setup_orders_db().await.unwrap();
        setup_disputes_table(&pool).await;

        let live = uuid::Uuid::new_v4();
        insert_order_with_pubkeys(
            &pool,
            live,
            "canceled-by-admin",
            Some("creator_live"),
            Some("buyer_live"),
            Some("seller_live"),
        )
        .await;
        insert_bond(
            &pool,
            live,
            "buyer_live",
            "failed",
            slashed_at_within_window(),
        )
        .await;

        let expired = uuid::Uuid::new_v4();
        insert_order_with_pubkeys(
            &pool,
            expired,
            "canceled-by-admin",
            Some("creator_expired"),
            Some("buyer_expired"),
            Some("seller_expired"),
        )
        .await;
        insert_bond(
            &pool,
            expired,
            "buyer_expired",
            "failed",
            slashed_at_outside_window(),
        )
        .await;

        let in_flight = uuid::Uuid::new_v4();
        insert_order_with_pubkeys(
            &pool,
            in_flight,
            "canceled-by-admin",
            Some("creator_in_flight"),
            Some("buyer_in_flight"),
            Some("seller_in_flight"),
        )
        .await;
        insert_bond(
            &pool,
            in_flight,
            "buyer_in_flight",
            "pending-payout",
            slashed_at_outside_window(),
        )
        .await;

        let keys: HashSet<String> = super::find_active_trade_pubkeys(&pool)
            .await
            .unwrap()
            .into_iter()
            .collect();

        for k in [
            "creator_live",
            "buyer_live",
            "seller_live",
            "creator_in_flight",
            "buyer_in_flight",
            "seller_in_flight",
        ] {
            assert!(
                keys.contains(k),
                "{k} must stay known while a claim is live"
            );
        }
        for k in ["creator_expired", "buyer_expired", "seller_expired"] {
            assert!(
                !keys.contains(k),
                "{k} must drop out once the failed claim expired"
            );
        }
    }

    /// A `Failed` bond with no `slashed_at` is an invariant violation
    /// (`apply_payout_invoice` answers `Rejected` rather than treating it as
    /// infinitely recoverable). The filter has to be just as conservative, or
    /// a NULL would read as "unbounded" through the `>` comparison.
    #[tokio::test]
    async fn failed_bond_without_slashed_at_does_not_keep_its_order() {
        let pool = setup_orders_db().await.unwrap();
        let master_key = "a".repeat(64);

        let id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"
            INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                                amount, fiat_code, fiat_amount, created_at, expires_at,
                                master_buyer_pubkey, trade_index_buyer)
            VALUES (?1, 'buy', 'event123', 'canceled-by-admin', 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400, ?2, 7)
            "#,
        )
        .bind(id)
        .bind(&master_key)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            r#"
            INSERT INTO bonds (id, order_id, pubkey, role, amount_sats, state,
                               slashed_reason, slashed_at, created_at)
            VALUES (?1, ?2, ?3, 'taker', 10000, 'failed', 'lost-dispute', NULL, 1700000000)
            "#,
        )
        .bind(uuid::Uuid::new_v4())
        .bind(id)
        .bind("e".repeat(64))
        .execute(&pool)
        .await
        .unwrap();

        let orders = super::find_user_orders_by_master_key(&pool, &master_key)
            .await
            .unwrap();
        assert!(
            orders.is_empty(),
            "a failed bond with no slash anchor must not keep a terminal order restorable"
        );
    }

    /// Run the payout-exception clause on its own against `orders`, with
    /// `now` and the window pinned. Lets the boundary and a non-default
    /// window be exercised without a wall clock or the global settings,
    /// neither of which a unit test can steer (`MOSTRO_CONFIG` is a
    /// process-wide `OnceCell` shared with every other test).
    async fn orders_kept_by_clause(
        pool: &SqlitePool,
        now: i64,
        claim_window_seconds: i64,
    ) -> Vec<uuid::Uuid> {
        let sql = format!(
            "SELECT id FROM orders WHERE {}",
            super::HAS_CLAIMABLE_BOND_PAYOUT
        );
        sqlx::query_scalar::<_, uuid::Uuid>(AssertSqlSafe(sql))
            .bind(super::claim_window_cutoff_at(now, claim_window_seconds))
            .fetch_all(pool)
            .await
            .unwrap()
    }

    /// Insert a terminal order carrying one bond, and return its id.
    async fn order_with_bond(
        pool: &SqlitePool,
        state: &str,
        slashed_at: i64,
        pubkey: &str,
    ) -> uuid::Uuid {
        let id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"
            INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                                amount, fiat_code, fiat_amount, created_at, expires_at,
                                master_buyer_pubkey, trade_index_buyer)
            VALUES (?1, 'buy', 'event123', 'canceled-by-admin', 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400, ?2, 7)
            "#,
        )
        .bind(id)
        .bind("a".repeat(64))
        .execute(pool)
        .await
        .unwrap();
        insert_bond(pool, id, pubkey, state, slashed_at).await;
        id
    }

    /// The cutoff must stay a bound parameter. `sqlx` keys its
    /// prepared-statement cache by SQL text, so interpolating a value that
    /// changes every second would mint a fresh entry on every
    /// `job_refresh_active_pubkeys` tick and evict the rest of the daemon's
    /// statements from a 100-entry LRU. Cheap to reintroduce by accident,
    /// invisible at runtime, so pin it.
    #[test]
    fn claim_window_cutoff_is_a_bound_parameter() {
        assert!(
            super::HAS_CLAIMABLE_BOND_PAYOUT.ends_with("b.slashed_at > ?)))"),
            "the cutoff must be bound, not interpolated: {}",
            super::HAS_CLAIMABLE_BOND_PAYOUT
        );
        assert_eq!(
            super::HAS_CLAIMABLE_BOND_PAYOUT.matches('?').count(),
            1,
            "one placeholder per occurrence of the clause; callers bind accordingly"
        );
    }

    /// The window boundary is inclusive-of-expiry, matching
    /// `apply_payout_invoice`: it rejects on `now - slashed_at >=
    /// claim_window_seconds`, so a bond slashed *exactly* one window ago is
    /// already unclaimable and must not keep its order alive. One second
    /// later on the clock — i.e. one second younger — it still can.
    ///
    /// `now` is injected precisely because this is the one assertion a
    /// wall-clock test cannot make: with `Utc::now()` inside the builder,
    /// `>=` and `>` differ only when the two readings land on the same
    /// second, so the mutation would escape most runs.
    #[tokio::test]
    async fn claim_window_boundary_excludes_a_bond_slashed_exactly_one_window_ago() {
        let pool = setup_orders_db().await.unwrap();
        let now = 1_800_000_000_i64;
        let window = TEST_CLAIM_WINDOW_SECS;

        let on_the_edge = order_with_bond(&pool, "failed", now - window, &"b".repeat(64)).await;
        let one_second_inside =
            order_with_bond(&pool, "failed", now - window + 1, &"c".repeat(64)).await;

        let kept = orders_kept_by_clause(&pool, now, window).await;

        assert!(
            !kept.contains(&on_the_edge),
            "a bond slashed exactly one window ago is already past apply_invoice's cutoff"
        );
        assert!(
            kept.contains(&one_second_inside),
            "one second inside the window the claim is still live"
        );
    }

    /// The window is configuration, not a constant: an operator running
    /// `payout_claim_window_days = 30` must get a 30-day exception. Unit
    /// tests cannot set `MOSTRO_CONFIG` safely (process-wide `OnceCell`,
    /// shared with every other test), so this pins the settings value → SQL
    /// mapping directly, and
    /// `claim_window_fallback_matches_settings_default` pins the fallback.
    #[tokio::test]
    async fn claim_window_bound_follows_the_configured_window() {
        let pool = setup_orders_db().await.unwrap();
        let now = 1_800_000_000_i64;
        let twenty_days_ago = now - 20 * 86_400;

        let bond = order_with_bond(&pool, "failed", twenty_days_ago, &"b".repeat(64)).await;

        let kept_15 = orders_kept_by_clause(&pool, now, 15 * 86_400).await;
        assert!(
            !kept_15.contains(&bond),
            "20 days > the 15-day window: the claim has expired"
        );

        let kept_30 = orders_kept_by_clause(&pool, now, 30 * 86_400).await;
        assert!(
            kept_30.contains(&bond),
            "20 days < a configured 30-day window: the claim is still live"
        );
    }

    /// The fallback used when the global settings are not initialized must
    /// be the same window the config layer defaults to, or a node that never
    /// writes an `[anti_abuse_bond]` section would filter on a different
    /// deadline than the one its bonds actually run on.
    #[test]
    fn claim_window_fallback_matches_settings_default() {
        let default_days =
            crate::config::types::AntiAbuseBondSettings::default().payout_claim_window_days as i64;
        assert_eq!(
            super::DEFAULT_CLAIM_WINDOW_SECONDS,
            default_days * 86_400,
            "the SQL fallback drifted from the config default"
        );
    }

    /// The winner of a bond payout has to answer Mostro's `AddInvoice` nudge.
    /// If their trade key leaves the known-key set when the order closes, a
    /// v2 node with `pow_first_contact > pow` drops that reply before
    /// decrypting it, and the payout stalls even for a client that kept its
    /// session intact. Independent of restore: this is the gate, not the
    /// client's state.
    #[tokio::test]
    async fn find_active_trade_pubkeys_keeps_keys_of_terminal_orders_owing_a_payout() {
        let pool = setup_orders_db().await.unwrap();
        setup_disputes_table(&pool).await;

        // Terminal with nothing outstanding → keys drop out, as before.
        insert_order_with_pubkeys(
            &pool,
            uuid::Uuid::new_v4(),
            "canceled-by-admin",
            Some("creator_done"),
            Some("buyer_done"),
            Some("seller_done"),
        )
        .await;

        // Terminal but owing a payout → every participant key is retained.
        let owed = uuid::Uuid::new_v4();
        insert_order_with_pubkeys(
            &pool,
            owed,
            "canceled-by-admin",
            Some("creator_owed"),
            Some("buyer_owed"),
            Some("seller_owed"),
        )
        .await;
        insert_bond(
            &pool,
            owed,
            "buyer_owed",
            "pending-payout",
            slashed_at_within_window(),
        )
        .await;

        let keys: HashSet<String> = super::find_active_trade_pubkeys(&pool)
            .await
            .unwrap()
            .into_iter()
            .collect();

        for k in ["creator_owed", "buyer_owed", "seller_owed"] {
            assert!(
                keys.contains(k),
                "{k} must stay known while a payout is due"
            );
        }
        for k in ["creator_done", "buyer_done", "seller_done"] {
            assert!(!keys.contains(k), "{k} must NOT be known (nothing owed)");
        }
    }

    #[tokio::test]
    async fn test_fetch_string_column_scalar() {
        let pool = setup_db().await.unwrap();

        let total_entries = 20;
        let mut query_builder = String::from("INSERT INTO items (id, value) VALUES ");
        let mut params: Vec<String> = Vec::new();

        for i in 0..total_entries {
            let value_string = format!("Entry {}", i % 5);
            if i > 0 {
                query_builder.push_str(", ");
            }
            query_builder.push_str(&format!("({}, ?)", i));
            params.push(value_string);
        }

        let mut query = sqlx::query(AssertSqlSafe(query_builder));
        for param in &params {
            query = query.bind(param);
        }
        query.execute(&pool).await.unwrap();

        let sql = "SELECT value FROM items ORDER BY id";
        let fetched_values: Vec<String> = sqlx::query_scalar(sql).fetch_all(&pool).await.unwrap();

        let hash_set_values: HashSet<String> = fetched_values.into_iter().collect();
        assert!(
            hash_set_values.contains("Entry 0"),
            "Should contain Entry 0"
        );
        assert!(
            hash_set_values.contains("Entry 1"),
            "Should contain Entry 1"
        );
        assert!(
            hash_set_values.contains("Entry 2"),
            "Should contain Entry 2"
        );
        assert!(
            hash_set_values.contains("Entry 3"),
            "Should contain Entry 3"
        );
        assert!(
            hash_set_values.contains("Entry 4"),
            "Should contain Entry 4"
        );
        assert_eq!(
            hash_set_values.len(),
            5,
            "Should have exactly 5 unique entries"
        );
    }

    #[tokio::test]
    async fn find_unpaid_dev_fees_returns_eligible_orders() {
        let pool = setup_orders_db().await.unwrap();
        let id1 = uuid::Uuid::new_v4();
        let id2 = uuid::Uuid::new_v4();

        // Eligible: success status, dev_fee > 0, not paid, no hash
        insert_test_order(&pool, id1, "success", 100, false, None).await;
        // Also eligible: settled-hold-invoice status
        insert_test_order(&pool, id2, "settled-hold-invoice", 50, false, None).await;

        let result = super::find_unpaid_dev_fees(&pool).await.unwrap();
        assert_eq!(result.len(), 2, "Should find both eligible orders");
    }

    #[tokio::test]
    async fn find_unpaid_dev_fees_excludes_already_paid() {
        let pool = setup_orders_db().await.unwrap();

        insert_test_order(&pool, uuid::Uuid::new_v4(), "success", 100, true, None).await;

        let result = super::find_unpaid_dev_fees(&pool).await.unwrap();
        assert!(result.is_empty(), "Should not return already-paid orders");
    }

    #[tokio::test]
    async fn find_unpaid_dev_fees_excludes_orders_with_existing_hash() {
        let pool = setup_orders_db().await.unwrap();

        // Has existing payment hash (in-flight or pending)
        insert_test_order(
            &pool,
            uuid::Uuid::new_v4(),
            "success",
            100,
            false,
            Some("abc123hash"),
        )
        .await;
        // Has PENDING marker
        insert_test_order(
            &pool,
            uuid::Uuid::new_v4(),
            "success",
            100,
            false,
            Some("PENDING-uuid-123"),
        )
        .await;

        let result = super::find_unpaid_dev_fees(&pool).await.unwrap();
        assert!(
            result.is_empty(),
            "Should not return orders with existing payment hash"
        );
    }

    #[tokio::test]
    async fn find_unpaid_dev_fees_excludes_wrong_status() {
        let pool = setup_orders_db().await.unwrap();

        insert_test_order(&pool, uuid::Uuid::new_v4(), "active", 100, false, None).await;
        insert_test_order(&pool, uuid::Uuid::new_v4(), "pending", 100, false, None).await;
        insert_test_order(&pool, uuid::Uuid::new_v4(), "expired", 100, false, None).await;

        let result = super::find_unpaid_dev_fees(&pool).await.unwrap();
        assert!(
            result.is_empty(),
            "Should not return orders with non-eligible statuses"
        );
    }

    #[tokio::test]
    async fn find_unpaid_dev_fees_excludes_zero_dev_fee() {
        let pool = setup_orders_db().await.unwrap();

        insert_test_order(&pool, uuid::Uuid::new_v4(), "success", 0, false, None).await;

        let result = super::find_unpaid_dev_fees(&pool).await.unwrap();
        assert!(
            result.is_empty(),
            "Should not return orders with zero dev_fee"
        );
    }

    #[tokio::test]
    async fn find_unpaid_dev_fees_excludes_orders_still_in_backoff() {
        let pool = setup_orders_db().await.unwrap();
        let waiting = uuid::Uuid::new_v4();
        let due = uuid::Uuid::new_v4();
        insert_test_order(&pool, waiting, "success", 100, false, None).await;
        insert_test_order(&pool, due, "success", 100, false, None).await;
        let now = chrono::Utc::now().timestamp();
        for (id, next_at) in [(waiting, now + 600), (due, now - 1)] {
            sqlx::query("UPDATE orders SET dev_fee_next_attempt_at = ? WHERE id = ?")
                .bind(next_at)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }

        let result = super::find_unpaid_dev_fees(&pool).await.unwrap();
        let ids: Vec<_> = result.iter().map(|o| o.id).collect();
        assert_eq!(ids, vec![due], "only the order past its backoff is due");
    }

    #[tokio::test]
    async fn find_unpaid_dev_fees_with_empty_hash_string() {
        let pool = setup_orders_db().await.unwrap();

        // Empty string hash (should be treated same as NULL)
        insert_test_order(&pool, uuid::Uuid::new_v4(), "success", 100, false, Some("")).await;

        let result = super::find_unpaid_dev_fees(&pool).await.unwrap();
        assert_eq!(
            result.len(),
            1,
            "Empty string hash should be treated as no hash"
        );
    }

    // -- Tests for find_held_invoices --

    #[tokio::test]
    async fn test_find_held_invoices_returns_active_with_held_at() {
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();

        // Insert order with invoice_held_at != 0 and status = 'active'
        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                    invoice_held_at)
            VALUES (?1, 'buy', 'ev1', 'active', 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400,
                    0, 0, 0, 0, 1700001000)"#,
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();

        let result = super::find_held_invoices(&pool).await.unwrap();
        assert_eq!(
            result.len(),
            1,
            "Should find active order with held invoice"
        );
    }

    #[tokio::test]
    async fn test_find_held_invoices_returns_every_escrow_status() {
        let pool = setup_orders_db().await.unwrap();

        // The three statuses an order can sit in while its escrow HTLC is
        // still locked. `fiat-sent` and `dispute` were missing before #856,
        // so a restart during either one left the hold invoice unobserved
        // for the rest of the run.
        for status in ["active", "fiat-sent", "dispute"] {
            sqlx::query(
                r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                        amount, fiat_code, fiat_amount, created_at, expires_at,
                        failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                        invoice_held_at, hash)
                VALUES (?1, 'buy', 'ev1', ?2, 0, 'lightning',
                        100000, 'USD', 100, 1700000000, 1700086400,
                        0, 0, 0, 0, 1700001000, ?3)"#,
            )
            .bind(uuid::Uuid::new_v4())
            .bind(status)
            .bind("cc".repeat(32))
            .execute(&pool)
            .await
            .unwrap();
        }

        let result = super::find_held_invoices(&pool).await.unwrap();
        assert_eq!(
            result.len(),
            3,
            "every status that can still hold escrow must be resubscribed"
        );
    }

    #[tokio::test]
    async fn test_find_held_invoices_ignores_statuses_without_live_escrow() {
        let pool = setup_orders_db().await.unwrap();

        // `pending` never had an escrow; the rest already resolved theirs.
        // A stale `invoice_held_at` on such a row must not resubscribe it —
        // there is no HTLC left to observe.
        for status in [
            "pending",
            "settled-hold-invoice",
            "success",
            "canceled",
            "cooperatively-canceled",
        ] {
            sqlx::query(
                r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                        amount, fiat_code, fiat_amount, created_at, expires_at,
                        failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                        invoice_held_at, hash)
                VALUES (?1, 'buy', 'ev1', ?2, 0, 'lightning',
                        100000, 'USD', 100, 1700000000, 1700086400,
                        0, 0, 0, 0, 1700001000, ?3)"#,
            )
            .bind(uuid::Uuid::new_v4())
            .bind(status)
            .bind("dd".repeat(32))
            .execute(&pool)
            .await
            .unwrap();
        }

        let result = super::find_held_invoices(&pool).await.unwrap();
        assert!(
            result.is_empty(),
            "only statuses with a live escrow are resubscribed"
        );
    }

    #[tokio::test]
    async fn test_find_held_invoices_includes_orders_awaiting_seller_payment() {
        let pool = setup_orders_db().await.unwrap();

        // The hold invoice exists (hash set) but the seller has not paid it yet,
        // so invoice_held_at is still 0 — it is only written by hold_invoice_paid.
        // This is precisely the window a restart must not drop: the Accepted
        // event has not arrived, so the subscription is what is load-bearing.
        for status in ["waiting-payment", "waiting-buyer-invoice"] {
            sqlx::query(
                r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                        amount, fiat_code, fiat_amount, created_at, expires_at,
                        failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                        invoice_held_at, hash)
                VALUES (?1, 'buy', 'ev1', ?2, 0, 'lightning',
                        100000, 'USD', 100, 1700000000, 1700086400,
                        0, 0, 0, 0, 0, ?3)"#,
            )
            .bind(uuid::Uuid::new_v4())
            .bind(status)
            .bind("aa".repeat(32))
            .execute(&pool)
            .await
            .unwrap();
        }

        let result = super::find_held_invoices(&pool).await.unwrap();
        assert_eq!(
            result.len(),
            2,
            "both pre-payment statuses must be resubscribed on restart"
        );
    }

    #[tokio::test]
    async fn test_find_held_invoices_includes_waiting_buyer_invoice_after_payment() {
        let pool = setup_orders_db().await.unwrap();

        // The state hold_invoice_paid leaves behind on its no-buyer-invoice
        // branch: still waiting-buyer-invoice, but the invoice was already
        // observed. It must keep being resubscribed so later settle/cancel
        // events are seen; hold_invoice_paid itself no-ops on the replay.
        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                    invoice_held_at, hash)
            VALUES (?1, 'buy', 'ev1', 'waiting-buyer-invoice', 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400,
                    0, 0, 0, 0, 1700001000, ?2)"#,
        )
        .bind(uuid::Uuid::new_v4())
        .bind("bb".repeat(32))
        .execute(&pool)
        .await
        .unwrap();

        let result = super::find_held_invoices(&pool).await.unwrap();
        assert_eq!(result.len(), 1, "post-payment rows stay subscribed");
    }

    #[tokio::test]
    async fn test_find_held_invoices_ignores_orders_without_hash() {
        let pool = setup_orders_db().await.unwrap();

        // Nothing to subscribe to without an r_hash, so such a row must not be
        // returned — the caller would have no bytes to hand LND.
        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                    invoice_held_at)
            VALUES (?1, 'buy', 'ev1', 'waiting-payment', 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400,
                    0, 0, 0, 0, 0)"#,
        )
        .bind(uuid::Uuid::new_v4())
        .execute(&pool)
        .await
        .unwrap();

        let result = super::find_held_invoices(&pool).await.unwrap();
        assert!(result.is_empty(), "rows without a hash must be skipped");
    }

    // ── pre-trade compare-and-swap writes ────────────────────────────────

    async fn migrated_pool() -> SqlitePool {
        let pool = SqlitePool::connect(":memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    /// A `pending` sell order carrying escrow material, so a targeted write
    /// that touches columns it shouldn't is visible in the assertions.
    async fn insert_pretrade_order(pool: &SqlitePool, status: &str) -> super::Order {
        use mostro_core::db::Crud;
        let order = super::Order {
            id: uuid::Uuid::new_v4(),
            kind: "sell".to_string(),
            status: status.to_string(),
            creator_pubkey: "aa".repeat(32),
            seller_pubkey: Some("aa".repeat(32)),
            fiat_code: "USD".to_string(),
            payment_method: "bank".to_string(),
            amount: 100_000,
            fiat_amount: 100,
            hash: Some("cc".repeat(32)),
            preimage: Some("dd".repeat(32)),
            ..Default::default()
        };
        order.create(pool).await.unwrap()
    }

    #[tokio::test]
    async fn cas_pretrade_order_status_flips_only_status_and_event_id() {
        let pool = migrated_pool().await;
        let order = insert_pretrade_order(&pool, "pending").await;

        let won =
            super::cas_pretrade_order_status(&pool, order.id, super::Status::Canceled, "ev-new")
                .await
                .unwrap();
        assert!(won, "pending orders accept the transition");

        use mostro_core::db::Crud;
        let after = super::Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(after.status, "canceled");
        assert_eq!(after.event_id, "ev-new");
        // The targeted write must not clobber unrelated columns.
        assert_eq!(after.hash, Some("cc".repeat(32)));
        assert_eq!(after.preimage, Some("dd".repeat(32)));
    }

    #[tokio::test]
    async fn cas_pretrade_order_status_loses_once_the_take_committed() {
        let pool = migrated_pool().await;
        let order = insert_pretrade_order(&pool, "waiting-payment").await;

        let won =
            super::cas_pretrade_order_status(&pool, order.id, super::Status::Canceled, "ev-new")
                .await
                .unwrap();
        assert!(!won, "waiting-payment is past the pre-trade window");

        use mostro_core::db::Crud;
        let after = super::Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(after.status, "waiting-payment");
        assert_ne!(after.event_id, "ev-new");
    }

    #[tokio::test]
    async fn cas_complete_pretrade_take_covers_every_legitimate_caller_state() {
        let pool = migrated_pool().await;
        // `waiting-buyer-invoice` is legitimate only for the `add_invoice`
        // → `show_hold_invoice` caller, which passes `true`.
        for (from, from_wbi) in [
            ("pending", false),
            ("waiting-taker-bond", false),
            ("waiting-buyer-invoice", true),
        ] {
            let mut order = insert_pretrade_order(&pool, from).await;
            if from_wbi {
                // At `waiting-buyer-invoice` the taker is already recorded,
                // and the buyer-invoice CAS requires the row to still name
                // the buyer it was read with.
                use mostro_core::db::Crud;
                order.buyer_pubkey = Some("bb".repeat(32));
                order = order.update(&pool).await.unwrap();
            }
            // What the take handlers mutate in memory before persisting:
            // the transition, the taker context, the computed amounts and
            // the take timestamp (`set_timestamp_now()` — the scheduler's
            // timeout-cancel query keys on it, so dropping it from the
            // write cancels every take on the next tick).
            order.status = super::Status::WaitingPayment.to_string();
            order.event_id = "ev-escrow".to_string();
            order.buyer_pubkey = Some("bb".repeat(32));
            order.master_buyer_pubkey = Some("bb".repeat(32));
            order.trade_index_buyer = Some(3);
            order.amount = 200_000;
            order.dev_fee = 5;
            order.taken_at = 1_700_000_500;
            // The helper writes `hash`/`preimage` from the caller's
            // snapshot: use values that differ from the inserted row's, so
            // the assertions prove whose values landed.
            order.hash = Some("ee".repeat(32));
            order.preimage = Some("ff".repeat(32));

            let won = super::cas_complete_pretrade_take(&pool, &order, from_wbi)
                .await
                .unwrap();
            assert!(won, "{from} must accept the take transition");

            use mostro_core::db::Crud;
            let after = super::Order::by_id(&pool, order.id).await.unwrap().unwrap();
            assert_eq!(after.status, "waiting-payment");
            assert_eq!(after.event_id, "ev-escrow");
            assert_eq!(after.buyer_pubkey, Some("bb".repeat(32)));
            assert_eq!(after.master_buyer_pubkey, Some("bb".repeat(32)));
            assert_eq!(after.trade_index_buyer, Some(3));
            assert_eq!(after.amount, 200_000);
            assert_eq!(after.dev_fee, 5);
            assert_eq!(after.hash, Some("ee".repeat(32)));
            assert_eq!(after.preimage, Some("ff".repeat(32)));
            assert_eq!(after.taken_at, 1_700_000_500);
        }
    }

    /// The take snapshots the order before its `create_hold_invoice` round
    /// trip. A maker trade-pubkey rotation committing inside that window
    /// must survive the take: the write covers the taker side only.
    #[tokio::test]
    async fn cas_complete_pretrade_take_preserves_a_maker_key_rotated_meanwhile() {
        use mostro_core::db::Crud;
        let pool = migrated_pool().await;
        // Sell order → the maker is the seller side.
        let stale = insert_pretrade_order(&pool, "pending").await;

        let rotated = "ff".repeat(32);
        let won =
            super::cas_rotate_maker_trade_pubkey(&pool, stale.id, super::OrderKind::Sell, &rotated)
                .await
                .unwrap();
        assert!(
            won,
            "the rotation commits while the order is still pre-trade"
        );

        // The take now commits from the snapshot it took before the
        // rotation — it still carries the old maker key.
        let mut committing = stale.clone();
        committing.status = super::Status::WaitingPayment.to_string();
        committing.event_id = "ev-escrow".to_string();
        committing.buyer_pubkey = Some("bb".repeat(32));
        committing.master_buyer_pubkey = Some("bb".repeat(32));
        committing.trade_index_buyer = Some(3);
        committing.hash = Some("ee".repeat(32));
        committing.taken_at = 1_700_000_500;
        let won = super::cas_complete_pretrade_take(&pool, &committing, false)
            .await
            .unwrap();
        assert!(won, "the take still wins the pre-trade window");

        let after = super::Order::by_id(&pool, stale.id).await.unwrap().unwrap();
        // The take landed in full...
        assert_eq!(after.status, "waiting-payment");
        assert_eq!(after.buyer_pubkey, Some("bb".repeat(32)));
        assert_eq!(after.master_buyer_pubkey, Some("bb".repeat(32)));
        assert_eq!(after.trade_index_buyer, Some(3));
        assert_eq!(after.hash, Some("ee".repeat(32)));
        // ...and the rotation survived it, `creator_pubkey` included, so
        // the `seller_pubkey == creator_pubkey` gate still holds.
        assert_eq!(after.seller_pubkey, Some(rotated.clone()));
        assert_eq!(after.creator_pubkey, rotated);
    }

    /// Mirror of the above on a buy order, where the maker is the buyer
    /// and the take writes the seller side.
    #[tokio::test]
    async fn cas_complete_pretrade_take_preserves_a_rotated_buy_maker_key() {
        use mostro_core::db::Crud;
        let pool = migrated_pool().await;
        let stale = super::Order {
            id: uuid::Uuid::new_v4(),
            kind: "buy".to_string(),
            status: "pending".to_string(),
            creator_pubkey: "aa".repeat(32),
            buyer_pubkey: Some("aa".repeat(32)),
            master_buyer_pubkey: Some("aa".repeat(32)),
            fiat_code: "USD".to_string(),
            payment_method: "bank".to_string(),
            amount: 100_000,
            fiat_amount: 100,
            ..Default::default()
        };
        let stale = stale.create(&pool).await.unwrap();

        let rotated = "ff".repeat(32);
        assert!(super::cas_rotate_maker_trade_pubkey(
            &pool,
            stale.id,
            super::OrderKind::Buy,
            &rotated
        )
        .await
        .unwrap());

        let mut committing = stale.clone();
        committing.status = super::Status::WaitingPayment.to_string();
        committing.event_id = "ev-escrow".to_string();
        committing.seller_pubkey = Some("bb".repeat(32));
        committing.master_seller_pubkey = Some("bb".repeat(32));
        assert!(super::cas_complete_pretrade_take(&pool, &committing, false)
            .await
            .unwrap());

        let after = super::Order::by_id(&pool, stale.id).await.unwrap().unwrap();
        assert_eq!(after.status, "waiting-payment");
        assert_eq!(after.seller_pubkey, Some("bb".repeat(32)));
        assert_eq!(after.master_seller_pubkey, Some("bb".repeat(32)));
        assert_eq!(after.buyer_pubkey, Some(rotated.clone()));
        assert_eq!(after.creator_pubkey, rotated);
    }

    #[tokio::test]
    async fn cas_promote_taker_context_persists_taker_context_and_take_time() {
        let pool = migrated_pool().await;
        let mut order = insert_pretrade_order(&pool, "pending").await;
        // What promote_taker_context_to_order mutates in memory before
        // persisting (sell order → taker is the buyer side).
        order.buyer_pubkey = Some("bb".repeat(32));
        order.master_buyer_pubkey = Some("99".repeat(32));
        order.trade_index_buyer = Some(4);
        order.buyer_invoice = Some("lnbc1-taker".to_string());
        order.fiat_amount = 250;
        order.amount = 300_000;
        order.fee = 900;
        order.dev_fee = 9;
        order.taken_at = 1_700_000_500;

        let won = super::cas_promote_taker_context(&pool, &order, 1_700_000_500)
            .await
            .unwrap();
        assert!(won, "pending orders accept the promotion");

        use mostro_core::db::Crud;
        let after = super::Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(after.buyer_pubkey, Some("bb".repeat(32)));
        assert_eq!(after.master_buyer_pubkey, Some("99".repeat(32)));
        assert_eq!(after.trade_index_buyer, Some(4));
        assert_eq!(after.buyer_invoice, Some("lnbc1-taker".to_string()));
        assert_eq!(after.fiat_amount, 250);
        assert_eq!(after.amount, 300_000);
        assert_eq!(after.fee, 900);
        assert_eq!(after.dev_fee, 9);
        assert_eq!(after.taken_at, 1_700_000_500);
        // The promotion never writes status — the resume owns that flip.
        assert_eq!(after.status, "pending");
    }

    #[tokio::test]
    async fn cas_promote_taker_context_misses_once_the_take_window_closed() {
        // Arrange: the taker bond's lock read the order while its take
        // window was open; the maker-bond guardian (or the order's own
        // expiration) closed it before the promotion (#1084).
        let pool = migrated_pool().await;
        let now = 1_700_000_500;
        let mut order = insert_pretrade_order(&pool, "waiting-taker-bond").await;
        sqlx::query("UPDATE orders SET expires_at = ? WHERE id = ?")
            .bind(now)
            .bind(order.id)
            .execute(&pool)
            .await
            .unwrap();
        order.buyer_pubkey = Some("bb".repeat(32));

        // Act
        let won = super::cas_promote_taker_context(&pool, &order, now)
            .await
            .unwrap();

        // Assert: no taker context is written, so no trade starts.
        assert!(!won, "a closed take window must refuse the promotion");
        use mostro_core::db::Crud;
        let after = super::Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_ne!(after.buyer_pubkey, Some("bb".repeat(32)));
        assert_eq!(after.status, "waiting-taker-bond");
    }

    #[tokio::test]
    async fn cas_complete_pretrade_take_misses_once_the_take_window_closed() {
        // The take read the order while its window was open. Losing the maker
        // bond, or the order's own expiration, closed it during the LND and
        // relay round trips that come before this write (#1190).
        use mostro_core::db::Crud;
        let pool = migrated_pool().await;
        let closed_at = super::Timestamp::now().as_secs() as i64;
        for (from, from_wbi) in [
            ("pending", false),
            ("waiting-taker-bond", false),
            // Already taken: the window no longer applies to this caller.
            ("waiting-buyer-invoice", true),
        ] {
            let mut order = insert_pretrade_order(&pool, from).await;
            order.buyer_pubkey = Some("bb".repeat(32));
            order.expires_at = closed_at;
            let mut order = order.update(&pool).await.unwrap();
            order.status = super::Status::WaitingPayment.to_string();

            let won = super::cas_complete_pretrade_take(&pool, &order, from_wbi)
                .await
                .unwrap();

            assert_eq!(won, from_wbi, "take from {from}");
            let after = super::Order::by_id(&pool, order.id).await.unwrap().unwrap();
            let expected = if from_wbi { "waiting-payment" } else { from };
            assert_eq!(after.status, expected);
        }
    }

    #[tokio::test]
    async fn cas_complete_pretrade_take_rejects_waiting_buyer_invoice_for_take_callers() {
        let pool = migrated_pool().await;
        let mut order = insert_pretrade_order(&pool, "waiting-buyer-invoice").await;
        order.status = super::Status::WaitingPayment.to_string();
        order.buyer_pubkey = Some("bb".repeat(32));

        // A take path must never overwrite a row that is already waiting
        // for the first buyer's invoice.
        let won = super::cas_complete_pretrade_take(&pool, &order, false)
            .await
            .unwrap();
        assert!(!won);

        use mostro_core::db::Crud;
        let after = super::Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(after.status, "waiting-buyer-invoice");
        assert_ne!(after.buyer_pubkey, Some("bb".repeat(32)));
    }

    #[tokio::test]
    async fn cas_complete_pretrade_take_loses_on_a_canceled_order() {
        let pool = migrated_pool().await;
        let mut order = insert_pretrade_order(&pool, "canceled").await;
        order.status = super::Status::WaitingPayment.to_string();
        order.event_id = "ev-escrow".to_string();

        let won = super::cas_complete_pretrade_take(&pool, &order, true)
            .await
            .unwrap();
        assert!(!won, "a committed cancel must win over the escrow storage");

        use mostro_core::db::Crud;
        let after = super::Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(after.status, "canceled");
        assert_ne!(after.event_id, "ev-escrow");
    }

    /// `add_invoice` snapshots a sell order at `waiting-buyer-invoice`; the
    /// timeout job then republishes it (`pending`, taker stripped). The
    /// buyer's stale escrow storage must lose: committing it would hand the
    /// order back to the taker the timeout just removed.
    #[tokio::test]
    async fn cas_complete_pretrade_take_buyer_invoice_loses_on_a_republished_order() {
        use mostro_core::db::Crud;
        let pool = migrated_pool().await;
        let mut order = insert_pretrade_order(&pool, "waiting-buyer-invoice").await;
        order.buyer_pubkey = Some("bb".repeat(32));
        order.master_buyer_pubkey = Some("bb".repeat(32));
        let order = order.update(&pool).await.unwrap();

        // `add_invoice` → `show_hold_invoice` snapshot.
        let mut stale = order.clone();

        // Timeout job: back to the book, taker stripped.
        super::update_order_to_initial_state(&pool, order.id, order.amount, order.fee, 0)
            .await
            .unwrap();
        super::edit_pubkeys_order(&pool, &order).await.unwrap();
        let mid = super::Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(mid.status, "pending");
        assert!(mid.buyer_pubkey.is_none());

        stale.status = super::Status::WaitingPayment.to_string();
        stale.event_id = "ev-escrow".to_string();
        stale.hash = Some("ee".repeat(32));
        stale.preimage = Some("ff".repeat(32));
        let won = super::cas_complete_pretrade_take(&pool, &stale, true)
            .await
            .unwrap();
        assert!(
            !won,
            "a stale buyer-invoice CAS must not reclaim a republished order"
        );

        let after = super::Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(after.status, "pending");
        assert!(after.buyer_pubkey.is_none());
        assert_ne!(after.event_id, "ev-escrow");
    }

    /// A funded buy order waiting for the buyer's invoice.
    async fn insert_funded_wbi_buy_order(pool: &SqlitePool) -> super::Order {
        use mostro_core::db::Crud;
        super::Order {
            id: uuid::Uuid::new_v4(),
            kind: "buy".to_string(),
            status: "waiting-buyer-invoice".to_string(),
            creator_pubkey: "bb".repeat(32),
            buyer_pubkey: Some("bb".repeat(32)),
            master_buyer_pubkey: Some("bb".repeat(32)),
            seller_pubkey: Some("aa".repeat(32)),
            master_seller_pubkey: Some("aa".repeat(32)),
            fiat_code: "USD".to_string(),
            payment_method: "bank".to_string(),
            amount: 100_000,
            fiat_amount: 100,
            hash: Some("cc".repeat(32)),
            preimage: Some("dd".repeat(32)),
            event_id: "ev-wbi".to_string(),
            ..Default::default()
        }
        .create(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn cas_activate_after_buyer_invoice_writes_only_the_transition() {
        use mostro_core::db::Crud;
        let pool = migrated_pool().await;
        let order = insert_funded_wbi_buy_order(&pool).await;

        let mut activating = order.clone();
        activating.status = super::Status::Active.to_string();
        activating.event_id = "ev-active".to_string();
        activating.buyer_invoice = Some("lnbc1invoice".to_string());
        // Fields the transition does not own must not be written back.
        activating.amount = 1;

        assert!(super::cas_activate_after_buyer_invoice(&pool, &activating)
            .await
            .unwrap());
        let after = super::Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(after.status, "active");
        assert_eq!(after.event_id, "ev-active");
        assert_eq!(after.buyer_invoice, Some("lnbc1invoice".to_string()));
        assert_eq!(after.amount, 100_000);
    }

    /// The timeout job canceled the order (escrow refunded at LND, seller
    /// stripped) after `add_invoice` read it: the stale activation must not
    /// resurrect it.
    #[tokio::test]
    async fn cas_activate_after_buyer_invoice_loses_on_a_timed_out_order() {
        use mostro_core::db::Crud;
        let pool = migrated_pool().await;
        let order = insert_funded_wbi_buy_order(&pool).await;
        let mut stale = order.clone();

        let mut canceled = super::edit_pubkeys_order(&pool, &order).await.unwrap();
        canceled.status = super::Status::Canceled.to_string();
        canceled.update(&pool).await.unwrap();

        stale.status = super::Status::Active.to_string();
        stale.event_id = "ev-active".to_string();
        assert!(!super::cas_activate_after_buyer_invoice(&pool, &stale)
            .await
            .unwrap());
        let after = super::Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(after.status, "canceled");
        assert!(after.seller_pubkey.is_none());
        assert_ne!(after.event_id, "ev-active");
    }

    #[tokio::test]
    async fn cas_activate_after_buyer_invoice_requires_the_same_buyer_and_escrow() {
        let pool = migrated_pool().await;
        let order = insert_funded_wbi_buy_order(&pool).await;

        let mut other_buyer = order.clone();
        other_buyer.buyer_pubkey = Some("ee".repeat(32));
        assert!(
            !super::cas_activate_after_buyer_invoice(&pool, &other_buyer)
                .await
                .unwrap()
        );

        let mut other_escrow = order.clone();
        other_escrow.hash = Some("ff".repeat(32));
        assert!(
            !super::cas_activate_after_buyer_invoice(&pool, &other_escrow)
                .await
                .unwrap()
        );

        use mostro_core::db::Crud;
        let after = super::Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(after.status, "waiting-buyer-invoice");
    }

    #[tokio::test]
    async fn cas_rotate_maker_trade_pubkey_moves_only_the_seller_side_and_creator() {
        use mostro_core::db::Crud;
        let pool = migrated_pool().await;
        // Both pre-trade entry points the rotation handler accepts.
        for status in ["pending", "waiting-taker-bond"] {
            let mut order = insert_pretrade_order(&pool, status).await;
            // A taker context the rotation must leave alone: the bond flow
            // can promote it onto a still-pre-trade row.
            order.buyer_pubkey = Some("bb".repeat(32));
            order.master_buyer_pubkey = Some("bb".repeat(32));
            order.taken_at = 1_700_000_500;
            let order = order.update(&pool).await.unwrap();

            let fresh = "ff".repeat(32);
            let won = super::cas_rotate_maker_trade_pubkey(
                &pool,
                order.id,
                super::OrderKind::Sell,
                &fresh,
            )
            .await
            .unwrap();
            assert!(won, "{status} is inside the pre-trade window");

            let after = super::Order::by_id(&pool, order.id).await.unwrap().unwrap();
            assert_eq!(after.seller_pubkey, Some(fresh.clone()));
            assert_eq!(after.creator_pubkey, fresh);
            // Everything else is untouched — above all the escrow material
            // and the taker context a full-row write used to clobber.
            assert_eq!(after.status, status);
            assert_eq!(after.buyer_pubkey, Some("bb".repeat(32)));
            assert_eq!(after.master_buyer_pubkey, Some("bb".repeat(32)));
            assert_eq!(after.hash, Some("cc".repeat(32)));
            assert_eq!(after.preimage, Some("dd".repeat(32)));
            assert_eq!(after.taken_at, 1_700_000_500);
        }
    }

    #[tokio::test]
    async fn cas_rotate_maker_trade_pubkey_moves_the_buyer_side_on_a_buy_order() {
        use mostro_core::db::Crud;
        let pool = migrated_pool().await;
        let order = super::Order {
            id: uuid::Uuid::new_v4(),
            kind: "buy".to_string(),
            status: "pending".to_string(),
            creator_pubkey: "aa".repeat(32),
            buyer_pubkey: Some("aa".repeat(32)),
            fiat_code: "USD".to_string(),
            payment_method: "bank".to_string(),
            amount: 100_000,
            fiat_amount: 100,
            ..Default::default()
        };
        let order = order.create(&pool).await.unwrap();

        let fresh = "ff".repeat(32);
        let won =
            super::cas_rotate_maker_trade_pubkey(&pool, order.id, super::OrderKind::Buy, &fresh)
                .await
                .unwrap();
        assert!(won);

        let after = super::Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(after.buyer_pubkey, Some(fresh.clone()));
        assert_eq!(after.creator_pubkey, fresh);
        assert_eq!(after.seller_pubkey, None);
    }

    #[tokio::test]
    async fn cas_rotate_maker_trade_pubkey_loses_once_the_take_committed() {
        use mostro_core::db::Crud;
        let pool = migrated_pool().await;
        // The window the finding turns on: the take committed
        // `waiting-payment` with the escrow material while the rotation was
        // in flight. The stale rotation must miss, not revert it.
        let order = insert_pretrade_order(&pool, "waiting-payment").await;
        // The maker bond stays on the maker's key with the order.
        let mut bond = crate::app::bond::Bond::new_requested(
            order.id,
            "aa".repeat(32),
            crate::app::bond::BondRole::Maker,
            1_000,
        );
        bond.state = BondState::Locked.to_string();
        let bond = bond.create(&pool).await.unwrap();

        let fresh = "ff".repeat(32);
        let won =
            super::cas_rotate_maker_trade_pubkey(&pool, order.id, super::OrderKind::Sell, &fresh)
                .await
                .unwrap();
        assert!(!won, "waiting-payment is past the pre-trade window");
        let (bond_pubkey,): (String,) = sqlx::query_as("SELECT pubkey FROM bonds WHERE id = ?")
            .bind(bond.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            bond_pubkey,
            "aa".repeat(32),
            "a missed rotation must not move the bond"
        );

        let after = super::Order::by_id(&pool, order.id).await.unwrap().unwrap();
        assert_eq!(after.status, "waiting-payment");
        assert_eq!(after.seller_pubkey, Some("aa".repeat(32)));
        assert_eq!(after.creator_pubkey, "aa".repeat(32));
        assert_eq!(after.hash, Some("cc".repeat(32)));
        assert_eq!(after.preimage, Some("dd".repeat(32)));
    }

    #[tokio::test]
    async fn test_find_escrow_deadline_orders_selects_only_due_escrows() {
        async fn insert_order(pool: &SqlitePool, status: &str, held_at: i64, with_hash: bool) {
            sqlx::query(
                r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                        amount, fiat_code, fiat_amount, created_at, expires_at,
                        failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                        invoice_held_at, hash)
                VALUES (?1, 'sell', 'ev1', ?2, 0, 'lightning',
                        100000, 'USD', 100, 1700000000, 1700086400,
                        0, 0, 0, 0, ?3, ?4)"#,
            )
            .bind(uuid::Uuid::new_v4())
            .bind(status)
            .bind(held_at)
            .bind(if with_hash {
                Some("aa".repeat(32))
            } else {
                None
            })
            .execute(pool)
            .await
            .unwrap();
        }

        let pool = setup_orders_db().await.unwrap();
        let cutoff = 1_700_100_000i64;

        // Due: escrow-backed states observed paid before the cutoff.
        insert_order(&pool, "active", cutoff - 1, true).await;
        insert_order(&pool, "fiat-sent", cutoff - 1, true).await;
        // Due: exactly at the cutoff — the bound is inclusive.
        insert_order(&pool, "active", cutoff, true).await;
        // Not due: inside the window still.
        insert_order(&pool, "active", cutoff + 1, true).await;
        // Excluded: a dispute already has a solver in the loop.
        insert_order(&pool, "dispute", cutoff - 1, true).await;
        // Excluded: no live escrow behind these.
        insert_order(&pool, "waiting-payment", cutoff - 1, true).await;
        insert_order(&pool, "active", 0, true).await;
        // Excluded: nothing to cancel without the payment hash.
        insert_order(&pool, "active", cutoff - 1, false).await;

        let result = super::find_escrow_deadline_orders(&pool, cutoff)
            .await
            .unwrap();
        assert_eq!(
            result.len(),
            3,
            "only due active/fiat-sent orders with a hash qualify: {result:?}"
        );
        assert!(result
            .iter()
            .all(|o| o.invoice_held_at <= cutoff && o.invoice_held_at != 0));
    }

    #[tokio::test]
    async fn test_find_held_invoices_ignores_zero_held_at() {
        let pool = setup_orders_db().await.unwrap();

        // Insert active order but invoice_held_at = 0
        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                    invoice_held_at)
            VALUES (?1, 'buy', 'ev1', 'active', 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400,
                    0, 0, 0, 0, 0)"#,
        )
        .bind(uuid::Uuid::new_v4())
        .execute(&pool)
        .await
        .unwrap();

        let result = super::find_held_invoices(&pool).await.unwrap();
        assert!(result.is_empty(), "Should not find orders with held_at = 0");
    }

    // -- Tests for find_failed_payment --

    #[tokio::test]
    async fn test_find_failed_payment_returns_matching() {
        let pool = setup_orders_db().await.unwrap();

        // Insert order with failed_payment = true and status = settled-hold-invoice
        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid)
            VALUES (?1, 'buy', 'ev1', 'settled-hold-invoice', 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400,
                    1, 3, 0, 0)"#,
        )
        .bind(uuid::Uuid::new_v4())
        .execute(&pool)
        .await
        .unwrap();

        let result = super::find_failed_payment(&pool).await.unwrap();
        assert_eq!(result.len(), 1, "Should find failed payment order");
    }

    #[tokio::test]
    async fn test_find_failed_payment_ignores_non_failed() {
        let pool = setup_orders_db().await.unwrap();

        // Insert order with failed_payment = false
        insert_test_order(
            &pool,
            uuid::Uuid::new_v4(),
            "settled-hold-invoice",
            0,
            false,
            None,
        )
        .await;

        let result = super::find_failed_payment(&pool).await.unwrap();
        assert!(result.is_empty(), "Should not find non-failed orders");
    }

    #[tokio::test]
    async fn test_find_failed_payment_ignores_wrong_status() {
        let pool = setup_orders_db().await.unwrap();

        // Insert order with failed_payment = true but wrong status
        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid)
            VALUES (?1, 'buy', 'ev1', 'active', 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400,
                    1, 3, 0, 0)"#,
        )
        .bind(uuid::Uuid::new_v4())
        .execute(&pool)
        .await
        .unwrap();

        let result = super::find_failed_payment(&pool).await.unwrap();
        assert!(
            result.is_empty(),
            "Should not find orders with wrong status"
        );
    }

    #[tokio::test]
    async fn test_find_failed_payment_ignores_inflight_payout() {
        let pool = setup_orders_db().await.unwrap();

        // failed_payment = true and settled-hold-invoice, but a payout is
        // already in flight (payout_payment_hash set) → must be skipped so the
        // retry job never dispatches a second payment for the same escrow.
        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid, payout_payment_hash)
            VALUES (?1, 'buy', 'ev1', 'settled-hold-invoice', 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400,
                    1, 0, 0, 0, ?2)"#,
        )
        .bind(uuid::Uuid::new_v4())
        .bind("a".repeat(64))
        .execute(&pool)
        .await
        .unwrap();

        let result = super::find_failed_payment(&pool).await.unwrap();
        assert!(
            result.is_empty(),
            "Orders with a payout in flight must be excluded from retry"
        );
    }

    // -- Tests for the in-flight payout marker --

    async fn insert_settled_order(pool: &SqlitePool, id: uuid::Uuid, status: &str) {
        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid)
            VALUES (?1, 'buy', 'ev1', ?2, 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400,
                    0, 0, 0, 0)"#,
        )
        .bind(id)
        .bind(status)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn payout_hash_of(pool: &SqlitePool, id: uuid::Uuid) -> Option<String> {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT payout_payment_hash FROM orders WHERE id = ?",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn test_claim_order_payout_is_atomic() {
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();
        insert_settled_order(&pool, id, "settled-hold-invoice").await;

        let hash = "b".repeat(64);
        // First claim wins and returns its timestamp token.
        assert!(super::claim_order_payout(&pool, id, &hash)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            payout_hash_of(&pool, id).await.as_deref(),
            Some(hash.as_str())
        );

        // A second claim (concurrent tick / re-arm) loses — the marker is set.
        assert!(
            super::claim_order_payout(&pool, id, &"c".repeat(64))
                .await
                .unwrap()
                .is_none(),
            "second claim must lose the CAS"
        );
        // The original hash is untouched.
        assert_eq!(
            payout_hash_of(&pool, id).await.as_deref(),
            Some(hash.as_str())
        );
    }

    #[tokio::test]
    async fn test_claim_order_payout_rejects_wrong_status() {
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();
        insert_settled_order(&pool, id, "active").await;

        assert!(
            super::claim_order_payout(&pool, id, &"d".repeat(64))
                .await
                .unwrap()
                .is_none(),
            "must not claim a payout on a non settled-hold-invoice order"
        );
        assert!(payout_hash_of(&pool, id).await.is_none());
    }

    #[tokio::test]
    async fn test_clear_order_payout_releases_marker() {
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();
        let hash = "e".repeat(64);
        insert_settled_order(&pool, id, "settled-hold-invoice").await;
        let claimed_at = super::claim_order_payout(&pool, id, &hash).await.unwrap();

        let owned = super::clear_order_payout(&pool, id, &hash, claimed_at)
            .await
            .unwrap();
        assert!(owned, "clearing an owned claim must report ownership");
        assert!(payout_hash_of(&pool, id).await.is_none());
    }

    /// #1167: a release stores LND's record of the failure it acted on, and
    /// one without a record keeps the value.
    #[tokio::test]
    async fn a_failed_payout_release_stores_the_record_it_accounted_for() {
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();
        let hash = "f".repeat(64);
        insert_settled_order(&pool, id, "settled-hold-invoice").await;
        assert_eq!(
            super::payout_failed_record_ns(&pool, id).await.unwrap(),
            None
        );

        let claimed_at = super::claim_order_payout(&pool, id, &hash).await.unwrap();
        assert!(
            super::fail_order_payout_of_record(&pool, id, &hash, claimed_at, Some(41))
                .await
                .unwrap()
        );
        assert_eq!(
            super::payout_failed_record_ns(&pool, id).await.unwrap(),
            Some(41)
        );

        let claimed_at = super::claim_order_payout(&pool, id, &hash).await.unwrap();
        assert!(super::fail_order_payout(&pool, id, &hash, claimed_at)
            .await
            .unwrap());
        assert_eq!(
            super::payout_failed_record_ns(&pool, id).await.unwrap(),
            Some(41)
        );

        let claimed_at = super::claim_order_payout(&pool, id, &hash).await.unwrap();
        let counted =
            super::record_counted_payout_failure(&pool, id, &hash, claimed_at, 3, true, Some(42))
                .await
                .unwrap();
        assert!(counted.is_some());
        assert_eq!(
            super::payout_failed_record_ns(&pool, id).await.unwrap(),
            Some(42)
        );
        assert_eq!(
            super::payout_failed_record_ns(&pool, uuid::Uuid::new_v4())
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn test_fail_order_payout_clears_marker_and_rearms_retry() {
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();
        let hash = "f".repeat(64);
        insert_settled_order(&pool, id, "settled-hold-invoice").await;
        let claimed_at = super::claim_order_payout(&pool, id, &hash).await.unwrap();

        let owned = super::fail_order_payout(&pool, id, &hash, claimed_at)
            .await
            .unwrap();
        assert!(owned, "failing an owned claim must report ownership");

        assert!(payout_hash_of(&pool, id).await.is_none());
        let failed: i64 = sqlx::query_scalar("SELECT failed_payment FROM orders WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(failed, 1, "failed_payment must be re-armed for retry");
        // Now that the marker is clear, the order is retry-eligible again.
        let matching = super::find_failed_payment(&pool).await.unwrap();
        assert_eq!(matching.len(), 1);
    }

    /// A stale caller (e.g. a watcher that outlived its own claim) must not
    /// release a *newer* claim. The release is scoped to both the hash and the
    /// per-claim timestamp token, so neither a different hash nor — the case a
    /// hash alone misses when a retry reuses the same invoice — a different
    /// timestamp against the same hash can erase the current marker.
    #[tokio::test]
    async fn test_clear_and_fail_order_payout_ignore_stale_hash() {
        let pool = setup_orders_db().await.unwrap();
        let current = "1".repeat(64);
        let stale = "2".repeat(64);

        // clear_order_payout with the wrong hash leaves the current marker.
        let id_a = uuid::Uuid::new_v4();
        insert_settled_order(&pool, id_a, "settled-hold-invoice").await;
        let token_a = super::claim_order_payout(&pool, id_a, &current)
            .await
            .unwrap();
        let owned = super::clear_order_payout(&pool, id_a, &stale, token_a)
            .await
            .unwrap();
        assert!(
            !owned,
            "clearing with a stale hash must report no ownership"
        );
        assert_eq!(
            payout_hash_of(&pool, id_a).await.as_deref(),
            Some(current.as_str()),
            "clear with a stale hash must not erase the current marker"
        );

        // fail_order_payout with the wrong hash likewise leaves it intact and
        // does not re-arm retry.
        let id_b = uuid::Uuid::new_v4();
        insert_settled_order(&pool, id_b, "settled-hold-invoice").await;
        let token_b = super::claim_order_payout(&pool, id_b, &current)
            .await
            .unwrap();
        let owned = super::fail_order_payout(&pool, id_b, &stale, token_b)
            .await
            .unwrap();
        assert!(!owned, "failing with a stale hash must report no ownership");
        assert_eq!(
            payout_hash_of(&pool, id_b).await.as_deref(),
            Some(current.as_str()),
            "fail with a stale hash must not erase the current marker"
        );
        let failed: i64 = sqlx::query_scalar("SELECT failed_payment FROM orders WHERE id = ?")
            .bind(id_b)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(failed, 0, "a stale fail must not re-arm retry");

        // Correct hash but a STALE timestamp token (the same-invoice retry
        // case): a watcher from a previous attempt must still lose the release
        // even though the hash matches the live claim.
        let id_c = uuid::Uuid::new_v4();
        insert_settled_order(&pool, id_c, "settled-hold-invoice").await;
        let live_token = super::claim_order_payout(&pool, id_c, &current)
            .await
            .unwrap()
            .unwrap();
        let stale_token = Some(live_token - 1);
        let owned = super::clear_order_payout(&pool, id_c, &current, stale_token)
            .await
            .unwrap();
        assert!(
            !owned,
            "a stale timestamp token must lose even when the hash matches"
        );
        assert_eq!(
            payout_hash_of(&pool, id_c).await.as_deref(),
            Some(current.as_str()),
            "a stale-token release must not erase the live claim"
        );
    }

    async fn claimed_at_of(pool: &SqlitePool, id: uuid::Uuid) -> Option<i64> {
        sqlx::query_scalar::<_, Option<i64>>("SELECT payout_claimed_at FROM orders WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn test_touch_payout_claim_refreshes_token() {
        // An owned claim (backdated, as if the dispatch task queued for a
        // while) is revalidated: the touch returns a fresh token and the row
        // reflects it, restarting the reconcile grace clock.
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();
        let hash = "a".repeat(64);
        insert_inflight_order(&pool, id, &hash, Some(1000)).await;

        let refreshed = super::touch_order_payout_claim(&pool, id, &hash, Some(1000))
            .await
            .unwrap()
            .expect("owner must keep its claim");
        assert!(refreshed > 1000, "token must be refreshed forward");
        assert_eq!(claimed_at_of(&pool, id).await, Some(refreshed));
        assert_eq!(
            payout_hash_of(&pool, id).await.as_deref(),
            Some(hash.as_str())
        );
    }

    #[tokio::test]
    async fn test_touch_payout_claim_loses_after_rearm() {
        // Reconciliation re-armed (cleared) the claim while the task queued:
        // the touch must lose and leave the row alone.
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();
        let hash = "b".repeat(64);
        insert_inflight_order(&pool, id, &hash, Some(1000)).await;
        assert!(super::fail_order_payout(&pool, id, &hash, Some(1000))
            .await
            .unwrap());

        let touched = super::touch_order_payout_claim(&pool, id, &hash, Some(1000))
            .await
            .unwrap();
        assert!(touched.is_none(), "a re-armed claim must not be touchable");
        assert!(payout_hash_of(&pool, id).await.is_none());
        assert_eq!(claimed_at_of(&pool, id).await, None);
    }

    #[tokio::test]
    async fn test_touch_payout_claim_loses_to_replacement_claim() {
        // The double-payout scenario: while the task queued, its claim was
        // re-armed and a NEW payout (fresh invoice, different hash) claimed
        // the order. The stale task's touch must lose and must not disturb
        // the replacement claim.
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();
        let old_hash = "c".repeat(64);
        let new_hash = "d".repeat(64);
        insert_inflight_order(&pool, id, &old_hash, Some(1000)).await;
        assert!(super::fail_order_payout(&pool, id, &old_hash, Some(1000))
            .await
            .unwrap());
        let new_token = super::claim_order_payout(&pool, id, &new_hash)
            .await
            .unwrap()
            .unwrap();

        let touched = super::touch_order_payout_claim(&pool, id, &old_hash, Some(1000))
            .await
            .unwrap();
        assert!(
            touched.is_none(),
            "the stale dispatch must drop its send once a newer payout owns the order"
        );
        assert_eq!(
            payout_hash_of(&pool, id).await.as_deref(),
            Some(new_hash.as_str()),
            "the replacement claim must be untouched"
        );
        assert_eq!(claimed_at_of(&pool, id).await, Some(new_token));
    }

    #[tokio::test]
    async fn test_touch_payout_claim_refuses_terminal_status() {
        // A marker lingering on an order that already went terminal must
        // never be refreshed into a send.
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();
        let hash = "e".repeat(64);
        insert_inflight_order(&pool, id, &hash, Some(1000)).await;
        sqlx::query("UPDATE orders SET status = 'success' WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();

        let touched = super::touch_order_payout_claim(&pool, id, &hash, Some(1000))
            .await
            .unwrap();
        assert!(touched.is_none());
        assert_eq!(claimed_at_of(&pool, id).await, Some(1000), "row untouched");
    }

    #[tokio::test]
    async fn test_touch_payout_claim_invalidates_pre_touch_snapshot() {
        // A reconciler that read the claim BEFORE the touch holds a stale
        // token: its scoped release must lose after the refresh, so it cannot
        // re-arm a payout whose send is imminent.
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();
        let hash = "f".repeat(64);
        insert_inflight_order(&pool, id, &hash, Some(1000)).await;

        let refreshed = super::touch_order_payout_claim(&pool, id, &hash, Some(1000))
            .await
            .unwrap()
            .unwrap();
        // Reconciler acts on its pre-touch snapshot (token 1000): loses.
        assert!(!super::fail_order_payout(&pool, id, &hash, Some(1000))
            .await
            .unwrap());
        assert_eq!(
            payout_hash_of(&pool, id).await.as_deref(),
            Some(hash.as_str())
        );
        // The dispatch task's own release with the refreshed token still wins.
        assert!(super::clear_order_payout(&pool, id, &hash, Some(refreshed))
            .await
            .unwrap());
        assert!(payout_hash_of(&pool, id).await.is_none());
    }

    async fn insert_inflight_order(
        pool: &SqlitePool,
        id: uuid::Uuid,
        hash: &str,
        claimed_at: Option<i64>,
    ) {
        insert_settled_order(pool, id, "settled-hold-invoice").await;
        sqlx::query(
            "UPDATE orders SET payout_payment_hash = ?1, payout_claimed_at = ?2 WHERE id = ?3",
        )
        .bind(hash)
        .bind(claimed_at)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn test_find_inflight_payouts_returns_only_marked() {
        let pool = setup_orders_db().await.unwrap();
        let marked = uuid::Uuid::new_v4();
        let unmarked = uuid::Uuid::new_v4();
        let hash = "1".repeat(64);
        insert_inflight_order(&pool, marked, &hash, Some(1000)).await;
        insert_settled_order(&pool, unmarked, "settled-hold-invoice").await;

        // cutoff well after the claim → the marked order is old enough.
        let inflight = super::find_inflight_payouts(&pool, 2000).await.unwrap();
        assert_eq!(inflight.len(), 1);
        assert_eq!(inflight[0].0, marked);
        assert_eq!(inflight[0].1, hash);
        assert_eq!(inflight[0].2, Some(1000), "the claim token is returned");
    }

    #[tokio::test]
    async fn test_find_inflight_payouts_respects_grace_window() {
        let pool = setup_orders_db().await.unwrap();
        let fresh = uuid::Uuid::new_v4();
        let aged = uuid::Uuid::new_v4();
        let legacy = uuid::Uuid::new_v4();
        insert_inflight_order(&pool, fresh, &"a".repeat(64), Some(2000)).await;
        insert_inflight_order(&pool, aged, &"b".repeat(64), Some(500)).await;
        // Row predating the payout_claimed_at column (NULL) is always eligible.
        insert_inflight_order(&pool, legacy, &"c".repeat(64), None).await;

        // Grace cutoff = 1000: the fresh claim (2000) is skipped; the aged (500)
        // and legacy (NULL) ones are eligible for reconciliation.
        let inflight = super::find_inflight_payouts(&pool, 1000).await.unwrap();
        let ids: std::collections::HashSet<uuid::Uuid> =
            inflight.iter().map(|(id, _, _)| *id).collect();
        assert!(
            !ids.contains(&fresh),
            "a just-claimed payout must not reconcile"
        );
        assert!(ids.contains(&aged), "an aged payout must reconcile");
        assert!(
            ids.contains(&legacy),
            "a NULL-timestamp payout must reconcile"
        );
        assert_eq!(ids.len(), 2);
    }

    // -- Tests for find_order_by_hash --

    #[tokio::test]
    async fn test_find_order_by_hash_found() {
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();
        let hash = "abc123def456";

        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid, hash)
            VALUES (?1, 'buy', 'ev1', 'active', 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400,
                    0, 0, 0, 0, ?2)"#,
        )
        .bind(id)
        .bind(hash)
        .execute(&pool)
        .await
        .unwrap();

        let result = super::find_order_by_hash(&pool, hash).await;
        assert!(result.is_ok(), "Should find order by hash");
    }

    #[tokio::test]
    async fn test_find_order_by_hash_not_found() {
        let pool = setup_orders_db().await.unwrap();

        let result = super::find_order_by_hash(&pool, "nonexistent_hash").await;
        assert!(result.is_err(), "Should error when hash not found");
    }

    // -- Tests for find_order_by_date --

    /// Phase 1.5 regression: `WaitingTakerBond` is a daemon-internal
    /// pre-trade status; on the wire it publishes as `pending`. The
    /// expiry job must cover both buckets — otherwise an order parked
    /// at `WaitingTakerBond` past its `expires_at` would never expire
    /// and its bond HTLCs would tie up taker funds in LND until CLTV.
    #[tokio::test]
    async fn test_find_order_by_date_includes_waiting_taker_bond() {
        let pool = setup_orders_db().await.unwrap();
        let now = nostr_sdk::prelude::Timestamp::now().as_secs() as i64;
        let past = now - 3600;
        let future = now + 3600;

        // Helper to insert an order with a specific status + expires_at.
        async fn insert(pool: &SqlitePool, id: uuid::Uuid, status: &str, expires_at: i64) {
            sqlx::query(
                r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid)
            VALUES (?1, 'buy', 'ev', ?2, 0, 'lightning',
                    1000, 'USD', 10, ?3, ?4,
                    0, 0, 0, 0)"#,
            )
            .bind(id)
            .bind(status)
            .bind(expires_at - 3600)
            .bind(expires_at)
            .execute(pool)
            .await
            .unwrap();
        }

        let pending_expired = uuid::Uuid::new_v4();
        let waiting_taker_bond_expired = uuid::Uuid::new_v4();
        let waiting_maker_bond_expired = uuid::Uuid::new_v4();
        let pending_fresh = uuid::Uuid::new_v4();
        let waiting_taker_bond_fresh = uuid::Uuid::new_v4();
        let waiting_maker_bond_fresh = uuid::Uuid::new_v4();
        let active_expired = uuid::Uuid::new_v4(); // out-of-bucket; must not match

        insert(&pool, pending_expired, "pending", past).await;
        insert(
            &pool,
            waiting_taker_bond_expired,
            "waiting-taker-bond",
            past,
        )
        .await;
        insert(
            &pool,
            waiting_maker_bond_expired,
            "waiting-maker-bond",
            past,
        )
        .await;
        insert(&pool, pending_fresh, "pending", future).await;
        insert(
            &pool,
            waiting_taker_bond_fresh,
            "waiting-taker-bond",
            future,
        )
        .await;
        insert(
            &pool,
            waiting_maker_bond_fresh,
            "waiting-maker-bond",
            future,
        )
        .await;
        insert(&pool, active_expired, "active", past).await;

        let expired = super::find_order_by_date(&pool).await.unwrap();
        let ids: std::collections::HashSet<uuid::Uuid> = expired.iter().map(|o| o.id).collect();

        assert!(
            ids.contains(&pending_expired),
            "expired Pending must be returned"
        );
        assert!(
            ids.contains(&waiting_taker_bond_expired),
            "expired WaitingTakerBond must be returned (Phase 1.5)"
        );
        assert!(
            ids.contains(&waiting_maker_bond_expired),
            "expired WaitingMakerBond must be returned (Phase 5)"
        );
        assert!(
            !ids.contains(&pending_fresh),
            "non-expired Pending must NOT be returned"
        );
        assert!(
            !ids.contains(&waiting_taker_bond_fresh),
            "non-expired WaitingTakerBond must NOT be returned"
        );
        assert!(
            !ids.contains(&waiting_maker_bond_fresh),
            "non-expired WaitingMakerBond must NOT be returned"
        );
        assert!(
            !ids.contains(&active_expired),
            "expired but non-pre-trade orders (e.g. active) must NOT be returned"
        );
    }

    // -- Tests for update_order_to_initial_state --

    #[tokio::test]
    async fn test_update_order_to_initial_state_resets_fields() {
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();

        // Insert an active order with hash, preimage, invoice, etc.
        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                    hash, preimage, buyer_invoice, taken_at, invoice_held_at)
            VALUES (?1, 'buy', 'ev1', 'active', 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400,
                    0, 0, 500, 0,
                    'somehash', 'somepreimage', 'someinvoice', 1700001000, 1700002000)"#,
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();

        let result = super::update_order_to_initial_state(&pool, id, 50000, 250, 100).await;
        assert!(result.is_ok());
        assert!(result.unwrap(), "Should return true for existing order");

        // Verify status was reset
        let status: (String,) = sqlx::query_as("SELECT status FROM orders WHERE id = ?1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status.0, "pending", "Status should be reset to pending");

        // Verify amounts were updated
        let amounts: (i64, i64, i64) =
            sqlx::query_as("SELECT amount, fee, dev_fee FROM orders WHERE id = ?1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(amounts.0, 50000, "Amount should be updated");
        assert_eq!(amounts.1, 250, "Fee should be updated");
        assert_eq!(amounts.2, 100, "Dev fee should be updated");

        // Verify fields were cleared
        let cleared: (Option<String>, Option<String>, Option<String>) =
            sqlx::query_as("SELECT hash, preimage, buyer_invoice FROM orders WHERE id = ?1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(cleared.0.is_none(), "Hash should be cleared");
        assert!(cleared.1.is_none(), "Preimage should be cleared");
        assert!(cleared.2.is_none(), "Buyer invoice should be cleared");

        // Verify timestamps were reset
        let times: (i64, i64) =
            sqlx::query_as("SELECT taken_at, invoice_held_at FROM orders WHERE id = ?1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(times.0, 0, "taken_at should be reset to 0");
        assert_eq!(times.1, 0, "invoice_held_at should be reset to 0");
    }

    #[tokio::test]
    async fn test_update_order_to_initial_state_nonexistent() {
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();

        let result = super::update_order_to_initial_state(&pool, id, 50000, 250, 100).await;
        assert!(result.is_ok());
        assert!(
            !result.unwrap(),
            "Should return false for nonexistent order"
        );
    }

    // -- Tests for update_user_trade_index --

    async fn setup_users_db() -> Result<SqlitePool, Error> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(TEST_DB_URL)
            .await?;

        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS users (
                pubkey char(64) primary key not null,
                is_admin integer not null default 0,
                admin_password char(64),
                is_solver integer not null default 0,
                is_banned integer not null default 0,
                category integer not null default 0,
                last_trade_index integer not null default 0,
                total_reviews integer not null default 0,
                total_rating real not null default 0.0,
                last_rating integer not null default 0,
                max_rating integer not null default 0,
                min_rating integer not null default 0,
                created_at integer not null,
                native_rating_sum real not null default 0.0
            )"#,
        )
        .execute(&pool)
        .await?;

        Ok(pool)
    }

    async fn insert_test_user(pool: &SqlitePool, pubkey: &str) {
        sqlx::query("INSERT INTO users (pubkey, created_at) VALUES (?1, 1700000000)")
            .bind(pubkey)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn setup_finalize_permission_db() -> Result<SqlitePool, Error> {
        let pool = setup_users_db().await?;
        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS disputes (
                id char(36) primary key not null,
                order_id char(36) unique not null,
                status varchar(10) not null,
                order_previous_status varchar(10) not null,
                solver_pubkey char(64),
                created_at integer not null,
                taken_at integer default 0
            )"#,
        )
        .execute(&pool)
        .await?;
        Ok(pool)
    }

    async fn insert_assigned_dispute(pool: &SqlitePool, order_id: uuid::Uuid, solver_pubkey: &str) {
        sqlx::query(
            "INSERT INTO disputes (id, order_id, status, order_previous_status, solver_pubkey, created_at)
             VALUES (?1, ?2, 'in-progress', 'dispute', ?3, 1700000000)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(order_id)
        .bind(solver_pubkey)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn insert_read_only_solver(pool: &SqlitePool, pubkey: &str) {
        sqlx::query(
            "INSERT INTO users (pubkey, is_solver, category, created_at) VALUES (?1, 1, 1, 1700000000)",
        )
        .bind(pubkey)
        .execute(pool)
        .await
        .unwrap();
    }

    const VALID_PUBKEY: &str = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";
    const DAEMON_PUBKEY: &str = "b1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";
    const HUMAN_SOLVER_PUBKEY: &str =
        "c1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";

    #[tokio::test]
    async fn ensure_dispute_finalize_permission_daemon_without_user_row() {
        let pool = setup_finalize_permission_db().await.unwrap();
        let order_id = uuid::Uuid::new_v4();
        insert_assigned_dispute(&pool, order_id, DAEMON_PUBKEY).await;

        let result = super::ensure_dispute_finalize_permission(
            &pool,
            DAEMON_PUBKEY,
            DAEMON_PUBKEY,
            order_id,
        )
        .await;

        assert!(
            result.is_ok(),
            "assigned daemon must finalize without a users row"
        );
    }

    #[tokio::test]
    async fn ensure_dispute_finalize_permission_human_solver_denied() {
        let pool = setup_finalize_permission_db().await.unwrap();
        let order_id = uuid::Uuid::new_v4();
        insert_read_only_solver(&pool, HUMAN_SOLVER_PUBKEY).await;
        insert_assigned_dispute(&pool, order_id, HUMAN_SOLVER_PUBKEY).await;

        let result = super::ensure_dispute_finalize_permission(
            &pool,
            HUMAN_SOLVER_PUBKEY,
            DAEMON_PUBKEY,
            order_id,
        )
        .await;

        assert!(matches!(
            result,
            Err(MostroError::MostroCantDo(CantDoReason::NotAuthorized))
        ));
    }

    #[tokio::test]
    async fn test_update_user_trade_index_valid() {
        let pool = setup_users_db().await.unwrap();
        insert_test_user(&pool, VALID_PUBKEY).await;

        let result = super::update_user_trade_index(&pool, VALID_PUBKEY.to_string(), 5).await;
        assert!(result.is_ok());
        assert!(result.unwrap(), "Should return true for existing user");

        // Verify
        let idx: (i64,) = sqlx::query_as("SELECT last_trade_index FROM users WHERE pubkey = ?1")
            .bind(VALID_PUBKEY)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(idx.0, 5);
    }

    #[tokio::test]
    async fn test_update_user_trade_index_invalid_pubkey_short() {
        let pool = setup_users_db().await.unwrap();

        let result = super::update_user_trade_index(&pool, "abc123".to_string(), 5).await;
        assert!(result.is_err(), "Should reject short pubkey");
    }

    #[tokio::test]
    async fn test_update_user_trade_index_invalid_pubkey_non_hex() {
        let pool = setup_users_db().await.unwrap();

        let bad = "g1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";
        let result = super::update_user_trade_index(&pool, bad.to_string(), 5).await;
        assert!(result.is_err(), "Should reject non-hex pubkey");
    }

    #[tokio::test]
    async fn test_update_user_trade_index_negative() {
        let pool = setup_users_db().await.unwrap();
        insert_test_user(&pool, VALID_PUBKEY).await;

        let result = super::update_user_trade_index(&pool, VALID_PUBKEY.to_string(), -1).await;
        assert!(result.is_err(), "Should reject negative trade index");
    }

    #[tokio::test]
    async fn test_update_user_trade_index_nonexistent_user() {
        let pool = setup_users_db().await.unwrap();

        let result = super::update_user_trade_index(&pool, VALID_PUBKEY.to_string(), 5).await;
        assert!(result.is_ok());
        assert!(!result.unwrap(), "Should return false for nonexistent user");
    }

    // -- Tests for buyer/seller_has_pending_order --

    #[tokio::test]
    async fn test_buyer_has_pending_order_true() {
        let pool = setup_orders_db().await.unwrap();

        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                    master_buyer_pubkey)
            VALUES (?1, 'buy', 'ev1', 'waiting-buyer-invoice', 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400,
                    0, 0, 0, 0, ?2)"#,
        )
        .bind(uuid::Uuid::new_v4())
        .bind(VALID_PUBKEY)
        .execute(&pool)
        .await
        .unwrap();

        let result = super::buyer_has_pending_order(&pool, VALID_PUBKEY.to_string()).await;
        assert!(result.is_ok());
        assert!(result.unwrap(), "Buyer should have pending order");
    }

    #[tokio::test]
    async fn test_buyer_has_pending_order_false() {
        let pool = setup_orders_db().await.unwrap();

        // Insert with different status
        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                    master_buyer_pubkey)
            VALUES (?1, 'buy', 'ev1', 'active', 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400,
                    0, 0, 0, 0, ?2)"#,
        )
        .bind(uuid::Uuid::new_v4())
        .bind(VALID_PUBKEY)
        .execute(&pool)
        .await
        .unwrap();

        let result = super::buyer_has_pending_order(&pool, VALID_PUBKEY.to_string()).await;
        assert!(result.is_ok());
        assert!(
            !result.unwrap(),
            "Buyer should NOT have pending order with wrong status"
        );
    }

    #[tokio::test]
    async fn test_seller_has_pending_order_true() {
        let pool = setup_orders_db().await.unwrap();

        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                    master_seller_pubkey)
            VALUES (?1, 'sell', 'ev1', 'waiting-payment', 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400,
                    0, 0, 0, 0, ?2)"#,
        )
        .bind(uuid::Uuid::new_v4())
        .bind(VALID_PUBKEY)
        .execute(&pool)
        .await
        .unwrap();

        let result = super::seller_has_pending_order(&pool, VALID_PUBKEY.to_string()).await;
        assert!(result.is_ok());
        assert!(result.unwrap(), "Seller should have pending order");
    }

    #[tokio::test]
    async fn test_has_pending_order_invalid_pubkey() {
        let pool = setup_orders_db().await.unwrap();

        let result = super::buyer_has_pending_order(&pool, "not_hex".to_string()).await;
        assert!(result.is_err(), "Should reject invalid pubkey");
    }

    // -- Tests for update_user_rating validation --

    #[tokio::test]
    async fn test_update_user_rating_valid() {
        let pool = setup_users_db().await.unwrap();
        insert_test_user(&pool, VALID_PUBKEY).await;

        let result =
            super::update_user_rating(&pool, VALID_PUBKEY.to_string(), 4, 3, 5, 10, 40.0, 0.0)
                .await;
        assert!(result.is_ok());
        assert!(result.unwrap(), "Should update existing user rating");

        // Verify
        let row: (i64, i64, i64, i64, f64) = sqlx::query_as(
            "SELECT last_rating, min_rating, max_rating, total_reviews, total_rating FROM users WHERE pubkey = ?1"
        )
        .bind(VALID_PUBKEY)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, 4);
        assert_eq!(row.1, 3);
        assert_eq!(row.2, 5);
        assert_eq!(row.3, 10);
        assert!((row.4 - 40.0).abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn test_update_user_rating_invalid_pubkey() {
        let pool = setup_users_db().await.unwrap();

        let result =
            super::update_user_rating(&pool, "short".to_string(), 4, 3, 5, 10, 40.0, 0.0).await;
        assert!(result.is_err(), "Should reject invalid pubkey");
    }

    #[tokio::test]
    async fn test_update_user_rating_rejects_invalid_native_rating_sum() {
        let pool = setup_users_db().await.unwrap();
        insert_test_user(&pool, VALID_PUBKEY).await;

        for bad in [-1.0, f64::NAN, f64::INFINITY] {
            let result =
                super::update_user_rating(&pool, VALID_PUBKEY.to_string(), 4, 3, 5, 10, 40.0, bad)
                    .await;
            assert!(
                matches!(
                    result,
                    Err(mostro_core::error::MostroError::MostroCantDo(
                        mostro_core::error::CantDoReason::InvalidRating
                    ))
                ),
                "Should reject native_rating_sum {bad}"
            );
        }
    }

    #[tokio::test]
    async fn test_update_user_rating_out_of_range() {
        let pool = setup_users_db().await.unwrap();
        insert_test_user(&pool, VALID_PUBKEY).await;

        // Rating > 5
        let result =
            super::update_user_rating(&pool, VALID_PUBKEY.to_string(), 6, 3, 5, 10, 40.0, 0.0)
                .await;
        assert!(result.is_err(), "Should reject rating > 5");

        // Rating < 0
        let result =
            super::update_user_rating(&pool, VALID_PUBKEY.to_string(), -1, 3, 5, 10, 40.0, 0.0)
                .await;
        assert!(result.is_err(), "Should reject negative rating");
    }

    #[tokio::test]
    async fn test_update_user_rating_negative_reviews() {
        let pool = setup_users_db().await.unwrap();
        insert_test_user(&pool, VALID_PUBKEY).await;

        let result =
            super::update_user_rating(&pool, VALID_PUBKEY.to_string(), 4, 3, 5, -1, 40.0, 0.0)
                .await;
        assert!(result.is_err(), "Should reject negative total_reviews");
    }

    #[tokio::test]
    async fn test_update_user_rating_total_exceeds_max() {
        let pool = setup_users_db().await.unwrap();
        insert_test_user(&pool, VALID_PUBKEY).await;

        // total_rating > total_reviews * 5
        let result =
            super::update_user_rating(&pool, VALID_PUBKEY.to_string(), 4, 3, 5, 2, 11.0, 0.0).await;
        assert!(result.is_err(), "Should reject total_rating > reviews * 5");
    }

    #[tokio::test]
    async fn test_update_user_rating_min_gt_last() {
        let pool = setup_users_db().await.unwrap();
        insert_test_user(&pool, VALID_PUBKEY).await;

        // min_rating > last_rating
        let result =
            super::update_user_rating(&pool, VALID_PUBKEY.to_string(), 2, 3, 5, 10, 40.0, 0.0)
                .await;
        assert!(result.is_err(), "Should reject min_rating > last_rating");
    }

    #[tokio::test]
    async fn test_update_user_rating_last_gt_max() {
        let pool = setup_users_db().await.unwrap();
        insert_test_user(&pool, VALID_PUBKEY).await;

        // last_rating > max_rating
        let result =
            super::update_user_rating(&pool, VALID_PUBKEY.to_string(), 5, 3, 4, 10, 40.0, 0.0)
                .await;
        assert!(result.is_err(), "Should reject last_rating > max_rating");
    }

    // -- Tests for reset_order_taken_at_time --

    #[tokio::test]
    async fn test_reset_order_taken_at_time() {
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();

        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                    taken_at)
            VALUES (?1, 'buy', 'ev1', 'active', 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400,
                    0, 0, 0, 0, 1700005000)"#,
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();

        let result = super::reset_order_taken_at_time(&pool, id).await;
        assert!(result.is_ok());

        let row: (i64,) = sqlx::query_as("SELECT taken_at FROM orders WHERE id = ?1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.0, 0, "taken_at should be reset to 0");
    }

    // -- Tests for update_order_invoice_held_at_time --

    #[tokio::test]
    async fn test_update_order_invoice_held_at_time() {
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();

        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                    invoice_held_at)
            VALUES (?1, 'buy', 'ev1', 'active', 0, 'lightning',
                    100000, 'USD', 100, 1700000000, 1700086400,
                    0, 0, 0, 0, 0)"#,
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();

        let result = super::update_order_invoice_held_at_time(&pool, id, 1700005000).await;
        assert!(result.is_ok());

        let row: (i64,) = sqlx::query_as("SELECT invoice_held_at FROM orders WHERE id = ?1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            row.0, 1700005000,
            "invoice_held_at should be set to provided value"
        );
    }

    // -- Smoke tests for the runtime UPDATE helpers (issue #792) --
    //
    // The five helpers below were migrated off compile-time-checked
    // `sqlx::query!` in the sqlx 0.9 upgrade. The tests above already
    // assert that the target columns change; these add the other half of
    // the safety net: sentinel-valued rows proving that untouched columns
    // keep their values and that the WHERE clause never leaks onto other
    // rows.

    /// Insert an order whose non-target columns carry `tag`-derived
    /// sentinels, so any accidental overwrite is detectable.
    async fn insert_sentinel_order(pool: &SqlitePool, id: uuid::Uuid, tag: &str) {
        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                    hash, preimage, buyer_invoice, taken_at, invoice_held_at,
                    fee, routing_fee)
            VALUES (?1, 'sell', ?2, 'active', 7, 'face to face',
                    111111, 'EUR', 42, 1700000001, 1700086401,
                    0, 0, 33, 0,
                    ?3, ?4, ?5, 1700001111, 1700002222,
                    21, 9)"#,
        )
        .bind(id)
        .bind(format!("ev-{tag}"))
        .bind(format!("hash-{tag}"))
        .bind(format!("preimage-{tag}"))
        .bind(format!("invoice-{tag}"))
        .execute(pool)
        .await
        .unwrap();
    }

    /// Insert a user whose non-target columns carry non-default sentinels.
    async fn insert_sentinel_user(pool: &SqlitePool, pubkey: &str) {
        sqlx::query(
            r#"INSERT INTO users (pubkey, is_admin, is_solver, is_banned, category,
                    last_trade_index, total_reviews, total_rating, last_rating,
                    max_rating, min_rating, created_at)
            VALUES (?1, 1, 1, 0, 2, 77, 8, 32.0, 4, 5, 2, 1700000123)"#,
        )
        .bind(pubkey)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn update_order_to_initial_state_leaves_untouched_columns_and_other_rows() {
        let pool = setup_orders_db().await.unwrap();
        let target = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        insert_sentinel_order(&pool, target, "a").await;
        insert_sentinel_order(&pool, other, "b").await;

        assert!(
            super::update_order_to_initial_state(&pool, target, 50000, 250, 100)
                .await
                .unwrap()
        );

        // Target row: columns outside the UPDATE's SET list keep sentinels.
        let untouched: (String, String, i64, String, String, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT kind, event_id, premium, payment_method, fiat_code,
                    fiat_amount, created_at, expires_at, routing_fee
             FROM orders WHERE id = ?1",
        )
        .bind(target)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(untouched.0, "sell", "kind must not change");
        assert_eq!(untouched.1, "ev-a", "event_id must not change");
        assert_eq!(untouched.2, 7, "premium must not change");
        assert_eq!(
            untouched.3, "face to face",
            "payment_method must not change"
        );
        assert_eq!(untouched.4, "EUR", "fiat_code must not change");
        assert_eq!(untouched.5, 42, "fiat_amount must not change");
        assert_eq!(untouched.6, 1700000001, "created_at must not change");
        assert_eq!(untouched.7, 1700086401, "expires_at must not change");
        assert_eq!(untouched.8, 9, "routing_fee must not change");

        // Other row: the columns the helper writes stay untouched (WHERE
        // must pin the update to the target id).
        let other_row: (String, i64, Option<String>, i64) =
            sqlx::query_as("SELECT status, amount, hash, taken_at FROM orders WHERE id = ?1")
                .bind(other)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(other_row.0, "active", "other row's status must not change");
        assert_eq!(other_row.1, 111111, "other row's amount must not change");
        assert_eq!(
            other_row.2.as_deref(),
            Some("hash-b"),
            "other row's hash must not be cleared"
        );
        assert_eq!(
            other_row.3, 1700001111,
            "other row's taken_at must not be reset"
        );
    }

    #[tokio::test]
    async fn reset_order_taken_at_time_only_touches_taken_at_of_target_row() {
        let pool = setup_orders_db().await.unwrap();
        let target = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        insert_sentinel_order(&pool, target, "a").await;
        insert_sentinel_order(&pool, other, "b").await;

        assert!(super::reset_order_taken_at_time(&pool, target)
            .await
            .unwrap());

        let row: (i64, String, i64, i64, Option<String>) = sqlx::query_as(
            "SELECT taken_at, status, amount, invoice_held_at, hash FROM orders WHERE id = ?1",
        )
        .bind(target)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, 0, "taken_at must be reset");
        assert_eq!(row.1, "active", "status must not change");
        assert_eq!(row.2, 111111, "amount must not change");
        assert_eq!(row.3, 1700002222, "invoice_held_at must not change");
        assert_eq!(row.4.as_deref(), Some("hash-a"), "hash must not change");

        let other_taken_at: (i64,) = sqlx::query_as("SELECT taken_at FROM orders WHERE id = ?1")
            .bind(other)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            other_taken_at.0, 1700001111,
            "other row's taken_at must not be reset"
        );
    }

    #[tokio::test]
    async fn update_order_invoice_held_at_time_only_touches_target_row() {
        let pool = setup_orders_db().await.unwrap();
        let target = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        insert_sentinel_order(&pool, target, "a").await;
        insert_sentinel_order(&pool, other, "b").await;

        assert!(
            super::update_order_invoice_held_at_time(&pool, target, 1700009999)
                .await
                .unwrap()
        );

        let row: (i64, String, i64, i64) = sqlx::query_as(
            "SELECT invoice_held_at, status, amount, taken_at FROM orders WHERE id = ?1",
        )
        .bind(target)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, 1700009999, "invoice_held_at must be set");
        assert_eq!(row.1, "active", "status must not change");
        assert_eq!(row.2, 111111, "amount must not change");
        assert_eq!(row.3, 1700001111, "taken_at must not change");

        let other_held_at: (i64,) =
            sqlx::query_as("SELECT invoice_held_at FROM orders WHERE id = ?1")
                .bind(other)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            other_held_at.0, 1700002222,
            "other row's invoice_held_at must not change"
        );
    }

    #[tokio::test]
    async fn update_user_trade_index_only_touches_last_trade_index_of_target_user() {
        let pool = setup_users_db().await.unwrap();
        insert_sentinel_user(&pool, VALID_PUBKEY).await;
        insert_sentinel_user(&pool, DAEMON_PUBKEY).await;

        assert!(
            super::update_user_trade_index(&pool, VALID_PUBKEY.to_string(), 100)
                .await
                .unwrap()
        );

        let row: (i64, i64, i64, i64, i64, f64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT last_trade_index, is_admin, is_solver, category, total_reviews,
                    total_rating, last_rating, max_rating, min_rating, created_at
             FROM users WHERE pubkey = ?1",
        )
        .bind(VALID_PUBKEY)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, 100, "last_trade_index must be updated");
        assert_eq!(row.1, 1, "is_admin must not change");
        assert_eq!(row.2, 1, "is_solver must not change");
        assert_eq!(row.3, 2, "category must not change");
        assert_eq!(row.4, 8, "total_reviews must not change");
        assert!(
            (row.5 - 32.0).abs() < f64::EPSILON,
            "total_rating must not change"
        );
        assert_eq!(row.6, 4, "last_rating must not change");
        assert_eq!(row.7, 5, "max_rating must not change");
        assert_eq!(row.8, 2, "min_rating must not change");
        assert_eq!(row.9, 1700000123, "created_at must not change");

        let other_idx: (i64,) =
            sqlx::query_as("SELECT last_trade_index FROM users WHERE pubkey = ?1")
                .bind(DAEMON_PUBKEY)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            other_idx.0, 77,
            "other user's last_trade_index must not change"
        );
    }

    #[tokio::test]
    async fn claim_order_rating_flag_sets_only_the_claimed_side() {
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                amount, fiat_code, fiat_amount, created_at, expires_at,
                failed_payment, payment_attempts, dev_fee, dev_fee_paid,
                buyer_sent_rate, seller_sent_rate)
            VALUES (?1, 'sell', 'ev', 'success', 0, 'lightning',
                    1000, 'USD', 10, 1, 2,
                    0, 0, 0, 0,
                    0, 1)"#,
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();

        let mut tx = pool.begin().await.unwrap();
        let won = super::claim_order_rating_flag(&mut tx, id, true)
            .await
            .unwrap();
        assert!(won, "buyer claim must succeed while flag is unset");
        // Second claim in the same tx must lose — flag already set.
        let lost = super::claim_order_rating_flag(&mut tx, id, true)
            .await
            .unwrap();
        assert!(!lost, "duplicate buyer claim must lose the CAS");
        tx.commit().await.unwrap();

        let row: (bool, bool) =
            sqlx::query_as("SELECT buyer_sent_rate, seller_sent_rate FROM orders WHERE id = ?1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(row.0, "buyer_sent_rate must be claimed");
        assert!(row.1, "seller_sent_rate must be preserved");
    }

    #[tokio::test]
    async fn update_user_rating_only_touches_rating_columns_of_target_user() {
        let pool = setup_users_db().await.unwrap();
        insert_sentinel_user(&pool, VALID_PUBKEY).await;
        insert_sentinel_user(&pool, DAEMON_PUBKEY).await;

        assert!(
            super::update_user_rating(&pool, VALID_PUBKEY.to_string(), 4, 3, 5, 10, 40.0, 0.0)
                .await
                .unwrap()
        );

        let row: (i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT is_admin, is_solver, category, last_trade_index, created_at
             FROM users WHERE pubkey = ?1",
        )
        .bind(VALID_PUBKEY)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, 1, "is_admin must not change");
        assert_eq!(row.1, 1, "is_solver must not change");
        assert_eq!(row.2, 2, "category must not change");
        assert_eq!(row.3, 77, "last_trade_index must not change");
        assert_eq!(row.4, 1700000123, "created_at must not change");

        let other: (i64, i64, i64, i64, f64) = sqlx::query_as(
            "SELECT last_rating, min_rating, max_rating, total_reviews, total_rating
             FROM users WHERE pubkey = ?1",
        )
        .bind(DAEMON_PUBKEY)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(other.0, 4, "other user's last_rating must not change");
        assert_eq!(other.1, 2, "other user's min_rating must not change");
        assert_eq!(other.2, 5, "other user's max_rating must not change");
        assert_eq!(other.3, 8, "other user's total_reviews must not change");
        assert!(
            (other.4 - 32.0).abs() < f64::EPSILON,
            "other user's total_rating must not change"
        );
    }

    // -- Tests for the CF-4 cashu escrow helpers --

    use mostro_core::order::Status;

    async fn insert_cashu_test_order(pool: &SqlitePool, id: uuid::Uuid, status: &str) {
        sqlx::query(
            r#"INSERT INTO orders (id, kind, event_id, status, premium, payment_method,
                    amount, fiat_code, fiat_amount, created_at, expires_at,
                    failed_payment, payment_attempts, dev_fee, dev_fee_paid)
            VALUES (?1, 'sell', ?2, ?3, 0, 'face to face',
                    100000, 'EUR', 100, 1700000000, 1700086400,
                    0, 0, 0, 0)"#,
        )
        .bind(id)
        .bind(format!("ev-{id}"))
        .bind(status)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn cashu_columns(
        pool: &SqlitePool,
        id: uuid::Uuid,
    ) -> (Option<String>, Option<String>, Option<i64>, String) {
        sqlx::query_as(
            "SELECT cashu_mint_url, cashu_escrow_token, cashu_escrow_locked_at, status
             FROM orders WHERE id = ?1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn cashu_escrow_cas_locks_once_and_replay_is_noop() {
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();
        insert_cashu_test_order(&pool, id, &Status::WaitingPayment.to_string()).await;

        // First submission: persists the escrow and advances the status in
        // one write.
        let locked = super::update_order_cashu_escrow(
            &pool,
            id,
            "https://mint.example.com",
            "cashuAtoken",
            1700000100,
            Status::WaitingPayment,
            Status::Active,
        )
        .await
        .unwrap();
        assert!(locked, "first CAS must match the row");

        let (mint, token, locked_at, status) = cashu_columns(&pool, id).await;
        assert_eq!(mint.as_deref(), Some("https://mint.example.com"));
        assert_eq!(token.as_deref(), Some("cashuAtoken"));
        assert_eq!(locked_at, Some(1700000100));
        assert_eq!(status, Status::Active.to_string());

        // Replay: cashu_escrow_locked_at is no longer NULL (and the status
        // moved on), so the CAS matches zero rows and nothing is rewritten.
        let replayed = super::update_order_cashu_escrow(
            &pool,
            id,
            "https://evil.example.com",
            "cashuAother",
            1700009999,
            Status::WaitingPayment,
            Status::Active,
        )
        .await
        .unwrap();
        assert!(!replayed, "replayed CAS must match zero rows");

        let (mint, token, locked_at, _) = cashu_columns(&pool, id).await;
        assert_eq!(mint.as_deref(), Some("https://mint.example.com"));
        assert_eq!(token.as_deref(), Some("cashuAtoken"));
        assert_eq!(locked_at, Some(1700000100), "original lock must survive");
    }

    #[tokio::test]
    async fn cashu_escrow_cas_status_mismatch_matches_zero_rows() {
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();
        insert_cashu_test_order(&pool, id, &Status::Pending.to_string()).await;

        let locked = super::update_order_cashu_escrow(
            &pool,
            id,
            "https://mint.example.com",
            "cashuAtoken",
            1700000100,
            Status::WaitingPayment,
            Status::Active,
        )
        .await
        .unwrap();
        assert!(!locked, "status mismatch must match zero rows");

        let (mint, token, locked_at, status) = cashu_columns(&pool, id).await;
        assert!(mint.is_none(), "escrow columns must stay untouched");
        assert!(token.is_none());
        assert!(locked_at.is_none());
        assert_eq!(status, Status::Pending.to_string());
    }

    #[tokio::test]
    async fn find_locked_cashu_orders_includes_locked_regardless_of_status() {
        let pool = setup_orders_db().await.unwrap();
        let locked_id = uuid::Uuid::new_v4();
        let unlocked_id = uuid::Uuid::new_v4();
        insert_cashu_test_order(&pool, locked_id, &Status::WaitingPayment.to_string()).await;
        insert_cashu_test_order(&pool, unlocked_id, &Status::Active.to_string()).await;

        assert!(super::update_order_cashu_escrow(
            &pool,
            locked_id,
            "https://mint.example.com",
            "cashuAtoken",
            1700000100,
            Status::WaitingPayment,
            Status::Active,
        )
        .await
        .unwrap());

        // Move the locked order past Active: the finder must still return
        // it (CF-4: no status predicate — the escrow is what matters).
        sqlx::query("UPDATE orders SET status = ?1 WHERE id = ?2")
            .bind(Status::FiatSent.to_string())
            .bind(locked_id)
            .execute(&pool)
            .await
            .unwrap();

        let locked = super::find_locked_cashu_orders(&pool).await.unwrap();
        assert_eq!(locked.len(), 1, "only the locked order is returned");
        assert_eq!(locked[0].id, locked_id);
        assert_eq!(
            locked[0].status,
            Status::FiatSent.to_string(),
            "a locked order past Active must still be found"
        );
    }

    /// The same two proofs written as four different token strings: a memo,
    /// another proof order and the V3 encoding each change the string, but the
    /// money behind them is the same.
    fn one_proof_set_as_four_tokens() -> (String, String, String, String) {
        use cdk::mint_url::MintUrl;
        use cdk::nuts::nut00::Proof;
        use cdk::nuts::nut02::Id;
        use cdk::nuts::{CurrencyUnit, PublicKey, Token};
        use cdk::secret::Secret;
        use cdk::Amount;
        use std::str::FromStr;

        let proof = |secret: &str| Proof {
            keyset_id: Id::from_str("009a1f293253e41e").unwrap(),
            amount: Amount::from(50u64),
            secret: Secret::new(secret.to_string()),
            c: PublicKey::from_str(
                "02698c4e2b5f9534cd0687d87513c759790cf829aa5739184a3e3735471fbda904",
            )
            .unwrap(),
            witness: None,
            dleq: None,
            p2pk_e: None,
        };
        let mint = || MintUrl::from_str("https://mint.example.com").unwrap();
        let (a, b) = (proof("secret-a"), proof("secret-b"));
        let plain =
            Token::new(mint(), vec![a.clone(), b.clone()], None, CurrencyUnit::Sat).to_string();
        let with_memo = Token::new(
            mint(),
            vec![a.clone(), b.clone()],
            Some("again".to_string()),
            CurrencyUnit::Sat,
        )
        .to_string();
        let reordered = Token::new(mint(), vec![b, a], None, CurrencyUnit::Sat).to_string();
        // The legacy V3 encoding (`cashuA…`) of the very same proofs.
        let v3 = match Token::from_str(&plain).unwrap() {
            Token::TokenV4(t) => cdk::nuts::nut00::TokenV3::from(t).to_string(),
            other => other.to_string(),
        };
        (plain, with_memo, reordered, v3)
    }

    #[tokio::test]
    async fn cashu_escrow_refuses_the_same_proofs_written_as_another_token() {
        // uniqueness was decided on the token STRING, so a seller
        // could re-serialize one proof set and back a second order with money
        // that only pays out once.
        let (plain, with_memo, reordered, v3) = one_proof_set_as_four_tokens();
        assert_ne!(plain, with_memo);
        assert_ne!(plain, reordered);
        assert!(v3.starts_with("cashuA") && plain.starts_with("cashuB"));

        let pool = setup_orders_db().await.unwrap();
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        let third = uuid::Uuid::new_v4();
        let fourth = uuid::Uuid::new_v4();
        for id in [first, second, third, fourth] {
            insert_cashu_test_order(&pool, id, &Status::WaitingPayment.to_string()).await;
        }
        assert!(super::update_order_cashu_escrow(
            &pool,
            first,
            "https://mint.example.com",
            &plain,
            1700000100,
            Status::WaitingPayment,
            Status::Active,
        )
        .await
        .unwrap());

        // The handler's early check sees the money is taken...
        assert!(super::cashu_escrow_token_in_use(&pool, &with_memo, second)
            .await
            .unwrap());
        assert!(super::cashu_escrow_token_in_use(&pool, &reordered, third)
            .await
            .unwrap());
        assert!(super::cashu_escrow_token_in_use(&pool, &v3, fourth)
            .await
            .unwrap());
        // ...and so does the atomic write, for every rewrite.
        for (id, token) in [(second, &with_memo), (third, &reordered), (fourth, &v3)] {
            let locked = super::update_order_cashu_escrow(
                &pool,
                id,
                "https://mint.example.com",
                token,
                1700000200,
                Status::WaitingPayment,
                Status::Active,
            )
            .await
            .unwrap();
            assert!(!locked, "the same proofs must not back a second escrow");
            let (_, stored, locked_at, status) = cashu_columns(&pool, id).await;
            assert!(stored.is_none() && locked_at.is_none());
            assert_eq!(status, Status::WaitingPayment.to_string());
        }
    }

    #[tokio::test]
    async fn cashu_escrow_refuses_a_token_that_shares_one_proof_and_rolls_back() {
        use cdk::mint_url::MintUrl;
        use cdk::nuts::nut00::Proof;
        use cdk::nuts::nut02::Id;
        use cdk::nuts::{CurrencyUnit, PublicKey, Token};
        use cdk::secret::Secret;
        use cdk::Amount;
        use std::str::FromStr;

        let token_of = |secrets: &[&str]| {
            let proofs = secrets
                .iter()
                .map(|s| Proof {
                    keyset_id: Id::from_str("009a1f293253e41e").unwrap(),
                    amount: Amount::from(50u64),
                    secret: Secret::new(s.to_string()),
                    c: PublicKey::from_str(
                        "02698c4e2b5f9534cd0687d87513c759790cf829aa5739184a3e3735471fbda904",
                    )
                    .unwrap(),
                    witness: None,
                    dleq: None,
                    p2pk_e: None,
                })
                .collect();
            Token::new(
                MintUrl::from_str("https://mint.example.com").unwrap(),
                proofs,
                None,
                CurrencyUnit::Sat,
            )
            .to_string()
        };
        let held = token_of(&["held-1", "held-2"]);
        let overlapping = token_of(&["fresh-1", "held-2"]);
        let disjoint = token_of(&["fresh-1", "fresh-2"]);

        let pool = setup_orders_db().await.unwrap();
        let (first, second, third) = (
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
        );
        for id in [first, second, third] {
            insert_cashu_test_order(&pool, id, &Status::WaitingPayment.to_string()).await;
        }
        let lock = |id, token: String| {
            let pool = pool.clone();
            async move {
                super::update_order_cashu_escrow(
                    &pool,
                    id,
                    "https://mint.example.com",
                    &token,
                    1700000100,
                    Status::WaitingPayment,
                    Status::Active,
                )
                .await
                .unwrap()
            }
        };
        assert!(lock(first, held.clone()).await);
        // One shared proof is enough to refuse, and the refusal leaves nothing
        // behind: the unshared proof is still free for another order.
        assert!(!lock(second, overlapping).await);
        let (_, stored, _, _) = cashu_columns(&pool, second).await;
        assert!(stored.is_none());
        assert!(lock(third, disjoint).await);
        // The order that holds the proofs may lock again with its own token.
        assert!(
            !lock(first, held).await,
            "already locked: a replay is a no-op"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cashu_escrow_two_concurrent_submissions_of_the_same_proofs_lock_one_order() {
        use cdk::mint_url::MintUrl;
        use cdk::nuts::nut00::Proof;
        use cdk::nuts::nut02::Id;
        use cdk::nuts::{CurrencyUnit, PublicKey, Token};
        use cdk::secret::Secret;
        use cdk::Amount;
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
        use std::str::FromStr;

        // A file database with several connections, so the two submissions
        // really race (an in-memory pool serialises them on one connection).
        let path = std::env::temp_dir().join(format!("mostro-escrow-{}.db", uuid::Uuid::new_v4()));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();

        let token_of = |secret: &str, memo: &str| {
            let proof = Proof {
                keyset_id: Id::from_str("009a1f293253e41e").unwrap(),
                amount: Amount::from(50u64),
                secret: Secret::new(secret.to_string()),
                c: PublicKey::from_str(
                    "02698c4e2b5f9534cd0687d87513c759790cf829aa5739184a3e3735471fbda904",
                )
                .unwrap(),
                witness: None,
                dleq: None,
                p2pk_e: None,
            };
            Token::new(
                MintUrl::from_str("https://mint.example.com").unwrap(),
                vec![proof],
                Some(memo.to_string()),
                CurrencyUnit::Sat,
            )
            .to_string()
        };

        for round in 0..25 {
            let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
            insert_cashu_test_order(&pool, a, &Status::WaitingPayment.to_string()).await;
            insert_cashu_test_order(&pool, b, &Status::WaitingPayment.to_string()).await;
            let secret = format!("race-{round}");
            let (ta, tb) = (token_of(&secret, "a"), token_of(&secret, "b"));
            let lock = |id, token: String| {
                let pool = pool.clone();
                tokio::spawn(async move {
                    super::update_order_cashu_escrow(
                        &pool,
                        id,
                        "https://mint.example.com",
                        &token,
                        1700000100,
                        Status::WaitingPayment,
                        Status::Active,
                    )
                    .await
                    .unwrap()
                })
            };
            let (ra, rb) = tokio::join!(lock(a, ta), lock(b, tb));
            let won = [ra.unwrap(), rb.unwrap()];
            assert_eq!(
                won.iter().filter(|w| **w).count(),
                1,
                "round {round}: exactly one order may be funded by one proof"
            );
        }
        pool.close().await;
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn cashu_escrow_token_in_use_ignores_the_order_being_locked() {
        // The reuse lookup answers "does SOME OTHER order hold this token?".
        // It must never flag the order currently being locked, or a retry of
        // its own escrow would be rejected as reuse.
        let pool = setup_orders_db().await.unwrap();
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        insert_cashu_test_order(&pool, first, &Status::WaitingPayment.to_string()).await;
        insert_cashu_test_order(&pool, second, &Status::WaitingPayment.to_string()).await;

        // Nothing is locked yet.
        assert!(
            !super::cashu_escrow_token_in_use(&pool, "cashuAtoken", second)
                .await
                .unwrap()
        );

        assert!(super::update_order_cashu_escrow(
            &pool,
            first,
            "https://mint.example.com",
            "cashuAtoken",
            1700000100,
            Status::WaitingPayment,
            Status::Active,
        )
        .await
        .unwrap());

        // Seen from another order the token is taken; seen from its own order
        // it is not.
        assert!(
            super::cashu_escrow_token_in_use(&pool, "cashuAtoken", second)
                .await
                .unwrap()
        );
        assert!(
            !super::cashu_escrow_token_in_use(&pool, "cashuAtoken", first)
                .await
                .unwrap()
        );
        // A different token is untouched by either lock.
        assert!(
            !super::cashu_escrow_token_in_use(&pool, "cashuAother", second)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn cashu_escrow_cas_refuses_a_token_locked_to_another_order() {
        // The 2-of-3 condition commits to trade keys, not to an order id, so
        // two orders sharing trade keys could submit the SAME token. The CAS
        // must accept it exactly once: the second order matches zero rows and
        // keeps its escrow columns empty, so only one order can be Active
        // against one redeemable escrow.
        let pool = setup_orders_db().await.unwrap();
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        insert_cashu_test_order(&pool, first, &Status::WaitingPayment.to_string()).await;
        insert_cashu_test_order(&pool, second, &Status::WaitingPayment.to_string()).await;

        assert!(super::update_order_cashu_escrow(
            &pool,
            first,
            "https://mint.example.com",
            "cashuAtoken",
            1700000100,
            Status::WaitingPayment,
            Status::Active,
        )
        .await
        .unwrap());

        let reused = super::update_order_cashu_escrow(
            &pool,
            second,
            "https://mint.example.com",
            "cashuAtoken",
            1700000200,
            Status::WaitingPayment,
            Status::Active,
        )
        .await
        .unwrap();
        assert!(!reused, "a token already escrowed elsewhere must not lock");

        let (mint, token, locked_at, status) = cashu_columns(&pool, second).await;
        assert!(mint.is_none(), "escrow columns must stay untouched");
        assert!(token.is_none());
        assert!(locked_at.is_none());
        assert_eq!(
            status,
            Status::WaitingPayment.to_string(),
            "a refused lock must not advance the status"
        );

        // A distinct token on the same order still locks normally.
        assert!(super::update_order_cashu_escrow(
            &pool,
            second,
            "https://mint.example.com",
            "cashuAother",
            1700000300,
            Status::WaitingPayment,
            Status::Active,
        )
        .await
        .unwrap());
    }

    #[tokio::test]
    async fn cashu_escrow_cas_on_missing_order_matches_zero_rows() {
        // A CAS against an id that isn't in the table must report no match
        // (not error), the same "matches zero rows" contract a replay hits.
        let pool = setup_orders_db().await.unwrap();
        let locked = super::update_order_cashu_escrow(
            &pool,
            uuid::Uuid::new_v4(),
            "https://mint.example.com",
            "cashuAtoken",
            1700000100,
            Status::WaitingPayment,
            Status::Active,
        )
        .await
        .unwrap();
        assert!(!locked, "CAS on a non-existent order must match zero rows");
    }

    #[tokio::test]
    async fn find_locked_cashu_orders_includes_terminal_status_orders() {
        // Pins the deliberate CF-4 design (M-1): the finder has no status
        // predicate and nothing ever clears `cashu_escrow_locked_at`, so a
        // locked order that reached a terminal status is STILL returned.
        // This is a conscious, tested contract — if CF-5 needs terminal
        // orders excluded, it must clear the lock or filter, not rely on
        // this finder to drop them.
        let pool = setup_orders_db().await.unwrap();
        let id = uuid::Uuid::new_v4();
        insert_cashu_test_order(&pool, id, &Status::WaitingPayment.to_string()).await;

        assert!(super::update_order_cashu_escrow(
            &pool,
            id,
            "https://mint.example.com",
            "cashuAtoken",
            1700000100,
            Status::WaitingPayment,
            Status::Active,
        )
        .await
        .unwrap());

        sqlx::query("UPDATE orders SET status = ?1 WHERE id = ?2")
            .bind(Status::Canceled.to_string())
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();

        let locked = super::find_locked_cashu_orders(&pool).await.unwrap();
        assert_eq!(
            locked.len(),
            1,
            "a canceled-but-locked order is still found"
        );
        assert_eq!(locked[0].id, id);
        assert_eq!(locked[0].status, Status::Canceled.to_string());
    }
}

// Coverage-focused tests running against the real migration set, so schema
// helpers, admin/dispute permission checks and the restore-session pipeline
// are exercised on the production schema.
#[cfg(test)]
mod migration_and_query_tests {
    use super::*;
    use crate::app::context::test_utils::test_settings;
    use crate::config::MOSTRO_CONFIG;
    use mostro_core::prelude::CantDoReason;
    use sqlx::sqlite::SqlitePoolOptions;

    fn init_test_settings() {
        crate::config::init_test_nostr_keys();
        let _ = MOSTRO_CONFIG.set(test_settings());
    }

    /// Migrated in-memory pool pinned to **one** connection.
    ///
    /// `sqlite::memory:` gives every *connection* its own private database,
    /// so a multi-connection pool can hand a second caller a blank schema.
    /// `restore_session_manager_delivers_background_results` clones this pool
    /// into a `spawn_blocking` worker: on a different connection that worker
    /// would find neither the migrations nor the inserted order, log an
    /// error and deliver a failure instead of the order. Capping at one
    /// connection keeps every acquisition on
    /// the same database.
    async fn migrated_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        pool
    }

    const HEX_KEY_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HEX_KEY_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[allow(clippy::too_many_arguments)]
    async fn insert_order(
        pool: &SqlitePool,
        id: Uuid,
        kind: &str,
        status: &str,
        buyer: Option<&str>,
        seller: Option<&str>,
        creator: &str,
        taken_at: i64,
    ) {
        sqlx::query(
            r#"INSERT INTO orders (
                id, kind, event_id, creator_pubkey, buyer_pubkey, master_buyer_pubkey,
                seller_pubkey, master_seller_pubkey, status, payment_method, amount,
                fiat_code, fiat_amount, premium, taken_at, created_at, expires_at,
                trade_index_buyer, trade_index_seller
            ) VALUES (?1, ?2, 'ev', ?3, ?4, ?5, ?6, ?7, ?8, 'bank', 1000, 'USD', 10, 0,
                      ?9, 0, 0, 7, 9)"#,
        )
        .bind(id)
        .bind(kind)
        .bind(creator)
        .bind(buyer)
        .bind(buyer)
        .bind(seller)
        .bind(seller)
        .bind(status)
        .bind(taken_at)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn insert_dispute(pool: &SqlitePool, order_id: Uuid, status: &str, solver: Option<&str>) {
        sqlx::query(
            r#"INSERT INTO disputes (id, order_id, status, order_previous_status, solver_pubkey, created_at, taken_at)
               VALUES (?1, ?2, ?3, 'active', ?4, 0, 0)"#,
        )
        .bind(Uuid::new_v4())
        .bind(order_id)
        .bind(status)
        .bind(solver)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn insert_user(
        pool: &SqlitePool,
        pubkey: &str,
        is_admin: bool,
        admin_password: Option<&str>,
        is_solver: bool,
        category: i64,
    ) {
        sqlx::query(
            r#"INSERT INTO users (pubkey, is_admin, admin_password, is_solver, is_banned,
               category, last_trade_index, total_reviews, total_rating, last_rating,
               max_rating, min_rating, created_at)
               VALUES (?1, ?2, ?3, ?4, 0, ?5, 0, 0, 0, 0, 0, 0, 0)"#,
        )
        .bind(pubkey)
        .bind(is_admin)
        .bind(admin_password)
        .bind(is_solver)
        .bind(category)
        .execute(pool)
        .await
        .unwrap();
    }

    // ── schema helpers ───────────────────────────────────────────────────

    #[tokio::test]
    async fn table_column_exists_detects_present_and_absent_columns() {
        let pool = migrated_pool().await;
        assert!(table_column_exists(&pool, "orders", "dev_fee")
            .await
            .unwrap());
        assert!(!table_column_exists(&pool, "orders", "no_such_column")
            .await
            .unwrap());
        assert!(!table_column_exists(&pool, "no_such_table", "x")
            .await
            .unwrap());
    }

    #[test]
    fn strip_sql_comments_removes_only_comment_lines() {
        let sql = "-- header comment\nALTER TABLE t ADD COLUMN c INTEGER;\n  -- indented comment\nSELECT 1;";
        let stripped = strip_sql_comments(sql);
        assert!(!stripped.contains("comment"));
        assert!(stripped.contains("ALTER TABLE t ADD COLUMN c INTEGER;"));
        assert!(stripped.contains("SELECT 1;"));
    }

    #[test]
    fn normalize_sql_identifier_strips_quotes_and_commas() {
        assert_eq!(normalize_sql_identifier(" \"orders\","), "orders");
        assert_eq!(normalize_sql_identifier("`bonds`"), "bonds");
        assert_eq!(normalize_sql_identifier("[users]"), "users");
        assert_eq!(normalize_sql_identifier("plain"), "plain");
    }

    #[test]
    fn parse_add_column_statements_accepts_only_pure_add_column_migrations() {
        let ops = parse_add_column_statements(
            "-- adds two columns\nALTER TABLE orders ADD COLUMN dev_fee INTEGER DEFAULT 0;\nALTER TABLE \"orders\" ADD COLUMN dev_fee_paid INTEGER NOT NULL DEFAULT 0;",
        )
        .expect("pure add-column migration parses");
        assert_eq!(
            ops,
            vec![
                ("orders".to_string(), "dev_fee".to_string()),
                ("orders".to_string(), "dev_fee_paid".to_string()),
            ]
        );

        // Mixed statement kinds: not a pure add-column migration.
        assert!(parse_add_column_statements(
            "ALTER TABLE orders ADD COLUMN a INTEGER; CREATE INDEX i ON orders(a);"
        )
        .is_none());
        // Too few tokens.
        assert!(parse_add_column_statements("ALTER TABLE orders ADD COLUMN").is_none());
        // Empty input.
        assert!(parse_add_column_statements("-- only comments\n").is_none());
    }

    #[tokio::test]
    async fn applied_migration_versions_lists_all_applied_migrations() {
        let pool = migrated_pool().await;
        let versions = applied_migration_versions(&pool).await.unwrap();
        assert!(!versions.is_empty());
        let mut sorted = versions.clone();
        sorted.sort();
        assert_eq!(versions, sorted, "versions must come back ordered");
    }

    /// Replaying an add-column migration on a database that already has the
    /// columns produces the exact "duplicate column name" error `connect`
    /// reconciles; pin the parser on the real error object.
    #[tokio::test]
    async fn parse_duplicate_column_name_extracts_column_from_real_migrate_error() {
        let pool = migrated_pool().await;
        // Forget the dev_fee add-column migration was applied.
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 20251126120000")
            .execute(&pool)
            .await
            .unwrap();
        let err = sqlx::migrate!()
            .run(&pool)
            .await
            .expect_err("replaying the add-column migration must fail");
        let column = parse_duplicate_column_name(&err).expect("duplicate column error parses");
        assert_eq!(column, "dev_fee");
    }

    #[tokio::test]
    async fn reconcile_add_column_migration_records_and_unblocks_migrator() {
        let pool = migrated_pool().await;
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 20251126120000")
            .execute(&pool)
            .await
            .unwrap();

        let migrator = sqlx::migrate!();
        let reconciled = reconcile_existing_add_column_migration(&pool, &migrator, "dev_fee")
            .await
            .unwrap();
        assert!(reconciled, "existing columns must be recorded as applied");

        // The migrator must now run cleanly again.
        migrator.run(&pool).await.expect("migrations run clean");

        // A column no pending migration adds is not reconcilable.
        let not_reconciled =
            reconcile_existing_add_column_migration(&pool, &migrator, "no_such_column")
                .await
                .unwrap();
        assert!(!not_reconciled);
    }

    // ── legacy disputes-table token-column migration ─────────────────────

    #[tokio::test]
    async fn migrate_remove_token_columns_is_noop_without_token_columns() {
        let pool = migrated_pool().await;
        migrate_remove_token_columns(&pool).await.unwrap();
        assert!(!table_column_exists(&pool, "disputes", "buyer_token")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn migrate_remove_token_columns_drops_legacy_columns_and_keeps_rows() {
        init_test_settings();
        let pool = migrated_pool().await;
        // Recreate the legacy shape.
        sqlx::query("ALTER TABLE disputes ADD COLUMN buyer_token INTEGER")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("ALTER TABLE disputes ADD COLUMN seller_token INTEGER")
            .execute(&pool)
            .await
            .unwrap();
        let order_id = Uuid::new_v4();
        insert_dispute(&pool, order_id, "initiated", Some(HEX_KEY_A)).await;

        migrate_remove_token_columns(&pool).await.unwrap();

        assert!(!table_column_exists(&pool, "disputes", "buyer_token")
            .await
            .unwrap());
        assert!(!table_column_exists(&pool, "disputes", "seller_token")
            .await
            .unwrap());
        let dispute = find_dispute_by_order_id(&pool, order_id).await.unwrap();
        assert_eq!(dispute.order_id, order_id);
    }

    #[tokio::test]
    async fn migrate_remove_token_columns_handles_single_legacy_column() {
        let pool = migrated_pool().await;
        sqlx::query("ALTER TABLE disputes ADD COLUMN seller_token INTEGER")
            .execute(&pool)
            .await
            .unwrap();
        migrate_remove_token_columns(&pool).await.unwrap();
        assert!(!table_column_exists(&pool, "disputes", "seller_token")
            .await
            .unwrap());
    }

    // ── admin / permission queries ───────────────────────────────────────

    #[tokio::test]
    async fn get_admin_password_returns_none_without_admin_row() {
        let pool = migrated_pool().await;
        assert_eq!(get_admin_password(&pool).await.unwrap(), None);
    }

    #[tokio::test]
    async fn get_admin_password_returns_stored_hash() {
        let pool = migrated_pool().await;
        insert_user(&pool, HEX_KEY_A, true, Some("argon2-hash"), false, 0).await;
        assert_eq!(
            get_admin_password(&pool).await.unwrap(),
            Some("argon2-hash".to_string())
        );
    }

    #[tokio::test]
    async fn ensure_finalize_permission_rejects_unassigned_caller() {
        let pool = migrated_pool().await;
        let order_id = Uuid::new_v4();
        insert_dispute(&pool, order_id, "in-progress", Some(HEX_KEY_A)).await;
        let err = ensure_dispute_finalize_permission(&pool, HEX_KEY_B, HEX_KEY_A, order_id)
            .await
            .expect_err("unassigned caller must be rejected");
        assert!(matches!(
            err,
            MostroError::MostroCantDo(CantDoReason::IsNotYourDispute)
        ));
    }

    #[tokio::test]
    async fn ensure_finalize_permission_allows_read_write_solver() {
        let pool = migrated_pool().await;
        let order_id = Uuid::new_v4();
        insert_dispute(&pool, order_id, "in-progress", Some(HEX_KEY_A)).await;
        insert_user(&pool, HEX_KEY_A, false, None, true, 2).await;
        // Caller is the assigned solver with category 2 (read-write), and is
        // NOT the daemon key — the solver_has_write_permission branch runs.
        ensure_dispute_finalize_permission(&pool, HEX_KEY_A, HEX_KEY_B, order_id)
            .await
            .expect("read-write assigned solver may finalize");
    }

    #[tokio::test]
    async fn user_has_solver_write_permission_requires_category_two() {
        let pool = migrated_pool().await;
        insert_user(&pool, HEX_KEY_A, false, None, true, 2).await;
        insert_user(&pool, HEX_KEY_B, false, None, true, 1).await;
        assert!(user_has_solver_write_permission(&pool, HEX_KEY_A)
            .await
            .unwrap());
        assert!(!user_has_solver_write_permission(&pool, HEX_KEY_B)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn is_dispute_taken_by_admin_distinguishes_solver_and_admin() {
        let pool = migrated_pool().await;
        let admin = HEX_KEY_A;

        // No dispute at all.
        assert!(!is_dispute_taken_by_admin(&pool, Uuid::new_v4(), admin)
            .await
            .unwrap());

        // In-progress dispute taken by the admin key.
        let admin_order = Uuid::new_v4();
        insert_dispute(&pool, admin_order, "in-progress", Some(admin)).await;
        assert!(is_dispute_taken_by_admin(&pool, admin_order, admin)
            .await
            .unwrap());

        // In-progress dispute taken by a human solver.
        let human_order = Uuid::new_v4();
        insert_dispute(&pool, human_order, "in-progress", Some(HEX_KEY_B)).await;
        assert!(!is_dispute_taken_by_admin(&pool, human_order, admin)
            .await
            .unwrap());

        // In-progress dispute with no solver assigned.
        let orphan_order = Uuid::new_v4();
        insert_dispute(&pool, orphan_order, "in-progress", None).await;
        assert!(!is_dispute_taken_by_admin(&pool, orphan_order, admin)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn find_solver_pubkey_returns_solver_row() {
        let pool = migrated_pool().await;
        insert_user(&pool, HEX_KEY_A, false, None, true, 2).await;
        let user = find_solver_pubkey(&pool, HEX_KEY_A.to_string())
            .await
            .unwrap();
        assert_eq!(user.pubkey, HEX_KEY_A);
        assert!(find_solver_pubkey(&pool, HEX_KEY_B.to_string())
            .await
            .is_err());
    }

    // ── order queries ────────────────────────────────────────────────────

    #[tokio::test]
    async fn edit_pubkeys_order_clears_counterparty_keys_by_kind() {
        let pool = migrated_pool().await;

        // Buy order: seller side must be cleared.
        let buy_id = Uuid::new_v4();
        insert_order(
            &pool,
            buy_id,
            "buy",
            "pending",
            Some(HEX_KEY_A),
            Some(HEX_KEY_B),
            HEX_KEY_A,
            0,
        )
        .await;
        let buy_order = sqlx::query_as::<_, Order>("SELECT * FROM orders WHERE id = ?1")
            .bind(buy_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let edited = edit_pubkeys_order(&pool, &buy_order).await.unwrap();
        assert_eq!(edited.seller_pubkey, None);
        assert_eq!(edited.master_seller_pubkey, None);
        assert_eq!(edited.buyer_pubkey.as_deref(), Some(HEX_KEY_A));

        // Sell order: buyer side must be cleared.
        let sell_id = Uuid::new_v4();
        insert_order(
            &pool,
            sell_id,
            "sell",
            "pending",
            Some(HEX_KEY_A),
            Some(HEX_KEY_B),
            HEX_KEY_B,
            0,
        )
        .await;
        let sell_order = sqlx::query_as::<_, Order>("SELECT * FROM orders WHERE id = ?1")
            .bind(sell_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let edited = edit_pubkeys_order(&pool, &sell_order).await.unwrap();
        assert_eq!(edited.buyer_pubkey, None);
        assert_eq!(edited.master_buyer_pubkey, None);
        assert_eq!(edited.seller_pubkey.as_deref(), Some(HEX_KEY_B));
    }

    #[tokio::test]
    async fn edit_pubkeys_order_rejects_invalid_kind_and_missing_row() {
        let pool = migrated_pool().await;

        // Unknown kind string.
        let bogus = Order {
            id: Uuid::new_v4(),
            kind: "swap".to_string(),
            ..Default::default()
        };
        assert!(edit_pubkeys_order(&pool, &bogus).await.is_err());

        // Valid kind but no matching row.
        let missing = Order {
            id: Uuid::new_v4(),
            kind: "sell".to_string(),
            ..Default::default()
        };
        assert!(edit_pubkeys_order(&pool, &missing).await.is_err());
    }

    #[tokio::test]
    async fn find_order_by_seconds_returns_only_stale_waiting_orders() {
        init_test_settings();
        let pool = migrated_pool().await;

        // Stale waiting-buyer-invoice: eligible.
        let stale_id = Uuid::new_v4();
        insert_order(
            &pool,
            stale_id,
            "sell",
            "waiting-buyer-invoice",
            Some(HEX_KEY_A),
            Some(HEX_KEY_B),
            HEX_KEY_B,
            1, // taken long ago
        )
        .await;
        // Fresh waiting-payment: not yet eligible.
        insert_order(
            &pool,
            Uuid::new_v4(),
            "buy",
            "waiting-payment",
            Some(HEX_KEY_A),
            Some(HEX_KEY_B),
            HEX_KEY_A,
            Timestamp::now().as_secs() as i64 + 10_000,
        )
        .await;
        // Stale but active: wrong status.
        insert_order(
            &pool,
            Uuid::new_v4(),
            "sell",
            "active",
            Some(HEX_KEY_A),
            Some(HEX_KEY_B),
            HEX_KEY_B,
            1,
        )
        .await;

        let stale = find_order_by_seconds(&pool).await.unwrap();
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].id, stale_id);
    }

    /// Regression: the pre-trade take CAS must persist `taken_at`, or a
    /// freshly taken order looks expired to the scheduler (`taken_at = 0`
    /// is always older than `now - expiration_seconds`) and gets its hold
    /// invoice canceled on the very next timeout tick.
    #[tokio::test]
    async fn freshly_taken_order_is_not_scheduler_timeout_eligible() {
        init_test_settings();
        let pool = migrated_pool().await;

        // A maker's pending order: `taken_at` still at the schema default 0.
        let id = Uuid::new_v4();
        insert_order(
            &pool,
            id,
            "sell",
            "pending",
            None,
            Some(HEX_KEY_B),
            HEX_KEY_B,
            0,
        )
        .await;

        // The take transition exactly as the handlers drive it: mutate the
        // in-memory row (including `set_timestamp_now()`) and persist via
        // the wide CAS.
        use mostro_core::db::Crud;
        let mut order = Order::by_id(&pool, id).await.unwrap().unwrap();
        order.status = Status::WaitingPayment.to_string();
        order.event_id = "ev-take".to_string();
        order.buyer_pubkey = Some(HEX_KEY_A.to_string());
        order.set_timestamp_now();
        let won = cas_complete_pretrade_take(&pool, &order, false)
            .await
            .unwrap();
        assert!(won, "pending order accepts the take");

        let after = Order::by_id(&pool, id).await.unwrap().unwrap();
        assert!(after.taken_at > 0, "take must persist taken_at");
        let stale = find_order_by_seconds(&pool).await.unwrap();
        assert!(
            stale.is_empty(),
            "a just-taken order must not be timeout-cancel eligible"
        );
    }

    #[tokio::test]
    async fn find_dispute_by_order_id_finds_and_misses() {
        let pool = migrated_pool().await;
        let order_id = Uuid::new_v4();
        insert_dispute(&pool, order_id, "initiated", None).await;
        assert_eq!(
            find_dispute_by_order_id(&pool, order_id)
                .await
                .unwrap()
                .order_id,
            order_id
        );
        assert!(find_dispute_by_order_id(&pool, Uuid::new_v4())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn find_optional_dispute_by_order_id_distinguishes_absence_from_failure() {
        let pool = migrated_pool().await;
        let order_id = Uuid::new_v4();
        insert_dispute(&pool, order_id, "initiated", None).await;
        assert_eq!(
            find_optional_dispute_by_order_id(&pool, order_id)
                .await
                .unwrap()
                .unwrap()
                .order_id,
            order_id
        );
        assert!(find_optional_dispute_by_order_id(&pool, Uuid::new_v4())
            .await
            .unwrap()
            .is_none());
        pool.close().await;
        assert!(matches!(
            find_optional_dispute_by_order_id(&pool, order_id).await,
            Err(MostroInternalErr(ServiceError::DbAccessError(_)))
        ));
    }

    #[tokio::test]
    async fn has_pending_order_rejects_unknown_master_key_field() {
        let pool = migrated_pool().await;
        let err = has_pending_order_with_status(
            &pool,
            HEX_KEY_A.to_string(),
            "not_a_key_field",
            "waiting-payment",
        )
        .await
        .expect_err("unknown master key field must be rejected");
        assert!(err.to_string().contains("Invalid master key field"));
    }

    #[tokio::test]
    async fn update_user_rating_rejects_out_of_range_min_max_and_below_floor() {
        let pool = migrated_pool().await;
        // min_rating outside 0..=5
        assert!(matches!(
            update_user_rating(&pool, HEX_KEY_A.to_string(), 5, 6, 5, 1, 5.0, 0.0).await,
            Err(MostroError::MostroCantDo(CantDoReason::InvalidRating))
        ));
        // max_rating outside 0..=5
        assert!(matches!(
            update_user_rating(&pool, HEX_KEY_A.to_string(), 5, 0, 9, 1, 5.0, 0.0).await,
            Err(MostroError::MostroCantDo(CantDoReason::InvalidRating))
        ));
        // last_rating below the MIN_RATING floor (0 < 1)
        assert!(matches!(
            update_user_rating(&pool, HEX_KEY_A.to_string(), 0, 0, 5, 1, 0.0, 0.0).await,
            Err(MostroError::MostroCantDo(CantDoReason::InvalidRating))
        ));
    }

    // ── restore session ──────────────────────────────────────────────────

    #[tokio::test]
    async fn find_user_orders_by_master_key_validates_and_finds_both_sides() {
        let pool = migrated_pool().await;
        assert!(find_user_orders_by_master_key(&pool, "not-hex")
            .await
            .is_err());

        // One active order as buyer, one as seller, one terminal (excluded).
        insert_order(
            &pool,
            Uuid::new_v4(),
            "buy",
            "active",
            Some(HEX_KEY_A),
            Some(HEX_KEY_B),
            HEX_KEY_A,
            0,
        )
        .await;
        insert_order(
            &pool,
            Uuid::new_v4(),
            "sell",
            "waiting-payment",
            Some(HEX_KEY_B),
            Some(HEX_KEY_A),
            HEX_KEY_A,
            0,
        )
        .await;
        insert_order(
            &pool,
            Uuid::new_v4(),
            "buy",
            "canceled",
            Some(HEX_KEY_A),
            Some(HEX_KEY_B),
            HEX_KEY_A,
            0,
        )
        .await;

        let orders = find_user_orders_by_master_key(&pool, HEX_KEY_A)
            .await
            .unwrap();
        assert_eq!(orders.len(), 2, "terminal orders are excluded");
    }

    /// Each side gets the *other* party's trade pubkey — the half a restoring
    /// client cannot derive on its own, and without which its peer chat stays
    /// unreadable on the relays.
    #[tokio::test]
    async fn find_user_orders_by_master_key_returns_the_counterparty_trade_pubkey() {
        let pool = migrated_pool().await;
        let taken = Uuid::new_v4();
        let untaken = Uuid::new_v4();

        insert_order(
            &pool,
            taken,
            "buy",
            "active",
            Some(HEX_KEY_A),
            Some(HEX_KEY_B),
            HEX_KEY_A,
            0,
        )
        .await;
        // Nobody on the other side yet: the column is NULL, not an error.
        insert_order(
            &pool,
            untaken,
            "buy",
            "pending",
            Some(HEX_KEY_A),
            None,
            HEX_KEY_A,
            0,
        )
        .await;

        let as_buyer = find_user_orders_by_master_key(&pool, HEX_KEY_A)
            .await
            .unwrap();
        let taken_row = as_buyer
            .iter()
            .find(|o| o.order_id == taken)
            .expect("taken order restored");
        assert_eq!(
            taken_row.counterparty_trade_pubkey.as_deref(),
            Some(HEX_KEY_B),
            "the buyer must get the seller's trade pubkey"
        );
        assert!(
            as_buyer
                .iter()
                .find(|o| o.order_id == untaken)
                .expect("untaken order restored")
                .counterparty_trade_pubkey
                .is_none(),
            "an order nobody has taken has no counterparty"
        );

        let as_seller = find_user_orders_by_master_key(&pool, HEX_KEY_B)
            .await
            .unwrap();
        assert_eq!(
            as_seller
                .iter()
                .find(|o| o.order_id == taken)
                .expect("taken order restored")
                .counterparty_trade_pubkey
                .as_deref(),
            Some(HEX_KEY_A),
            "the seller must get the buyer's trade pubkey"
        );
    }

    #[tokio::test]
    async fn find_user_disputes_by_master_key_validates_and_joins_orders() {
        let pool = migrated_pool().await;
        assert!(find_user_disputes_by_master_key(&pool, "xyz")
            .await
            .is_err());

        let order_id = Uuid::new_v4();
        insert_order(
            &pool,
            order_id,
            "buy",
            "dispute",
            Some(HEX_KEY_A),
            Some(HEX_KEY_B),
            HEX_KEY_A,
            0,
        )
        .await;
        insert_dispute(&pool, order_id, "initiated", None).await;

        let disputes = find_user_disputes_by_master_key(&pool, HEX_KEY_A)
            .await
            .unwrap();
        assert_eq!(disputes.len(), 1);
        assert_eq!(disputes[0].order_id, order_id);
    }

    /// A dispute the users closed themselves is as final as one a solver
    /// closed: restore must not hand it back as open. `released` is the
    /// status a release during a dispute writes, and every final status is
    /// kept out by the same allow-list.
    #[tokio::test]
    async fn find_user_disputes_by_master_key_skips_every_final_status() {
        let pool = migrated_pool().await;
        for status in ["settled", "seller-refunded", "released"] {
            let order_id = Uuid::new_v4();
            insert_order(
                &pool,
                order_id,
                "buy",
                "settled-hold-invoice",
                Some(HEX_KEY_A),
                Some(HEX_KEY_B),
                HEX_KEY_A,
                0,
            )
            .await;
            insert_dispute(&pool, order_id, status, None).await;
        }

        let disputes = find_user_disputes_by_master_key(&pool, HEX_KEY_A)
            .await
            .unwrap();
        assert!(
            disputes.is_empty(),
            "final disputes restored as open: {:?}",
            disputes.iter().map(|d| &d.status).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn restore_session_manager_delivers_background_results() {
        let pool = migrated_pool().await;
        insert_order(
            &pool,
            Uuid::new_v4(),
            "buy",
            "active",
            Some(HEX_KEY_A),
            Some(HEX_KEY_B),
            HEX_KEY_A,
            0,
        )
        .await;

        // Default delegates to new().
        let mut manager = RestoreSessionManager::default();
        // Nothing pending yet.
        assert!(manager.check_results().await.is_none());

        manager
            .start_restore_session(pool.clone(), HEX_KEY_A.to_string())
            .await
            .unwrap();
        let info = manager
            .wait_for_result()
            .await
            .expect("background restore session must deliver")
            .expect("restore session must succeed");
        assert_eq!(info.restore_orders.len(), 1);
        assert!(info.restore_disputes.is_empty());

        // Invalid master key: the worker fails and delivers the error.
        manager
            .start_restore_session(pool.clone(), "not-hex".to_string())
            .await
            .unwrap();
        let failed =
            tokio::time::timeout(std::time::Duration::from_secs(5), manager.wait_for_result())
                .await
                .expect("a failed worker must still deliver")
                .expect("channel stays open");
        assert!(failed.is_err());
        assert!(manager.check_results().await.is_none());
    }

    #[tokio::test]
    async fn restore_session_manager_delivers_error_when_worker_panics() {
        let mut manager = RestoreSessionManager::default();
        manager.spawn_worker(|| panic!("simulated worker crash"));
        let outcome =
            tokio::time::timeout(std::time::Duration::from_secs(5), manager.wait_for_result())
                .await
                .expect("a panicking worker must still deliver")
                .expect("channel stays open");
        assert!(outcome.is_err());
    }

    // ── connect() ────────────────────────────────────────────────────────

    /// `connect()` reads the database URL from the global settings, which in
    /// the test binary depend on whichever module initialized them first
    /// (canonical `sqlite::memory:` or a default empty URL). Both are
    /// exercised tolerantly: either the pool comes up (in-memory) or a
    /// clean error surfaces — never a panic. Any stray file the in-memory
    /// URL shape creates in the CWD is removed.
    #[tokio::test]
    async fn connect_is_panic_free_under_test_configuration() {
        init_test_settings();
        let first = connect().await;
        let second = connect().await;
        match (&first, &second) {
            (Ok(_), Ok(_)) | (Err(_), Err(_)) => {}
            other => panic!("connect() must behave consistently, got {other:?}"),
        }
        // Clean up the artifact of the "sqlite::memory:" URL shape.
        let stray = std::path::Path::new("sqlite::memory:");
        if stray.exists() {
            let _ = std::fs::remove_file(stray);
        }
    }

    // ── reputation imports ───────────────────────────────────────────────

    fn import_row(
        n: &str,
        issuer: &str,
        issuer_key: &str,
        identity: &str,
        imported_at: i64,
    ) -> ReputationImportRow {
        ReputationImportRow {
            attestation_id: format!("{n:0>64}"),
            issuer: issuer.to_string(),
            issuer_key: issuer_key.to_string(),
            subject: format!("subject-{n}"),
            identity_pubkey: identity.to_string(),
            trade_pubkey: None,
            reviews: 5,
            rating_hundredths: 450,
            since: 1_696_204_800,
            imported_at,
        }
    }

    fn subjects(rows: &[ReputationImportRow]) -> Vec<&str> {
        rows.iter().map(|row| row.subject.as_str()).collect()
    }

    #[tokio::test]
    async fn imports_by_key_selects_that_key_from_the_cutoff_on() {
        let pool = migrated_pool().await;
        let (key, other_key) = ("e".repeat(64), "f".repeat(64));
        for row in [
            import_row("1", "lnp2pbot", &key, HEX_KEY_A, 100),
            import_row("2", "lnp2pbot", &key, HEX_KEY_B, 200),
            import_row("3", "lnp2pbot", &key, &"c".repeat(64), 300),
            import_row("4", "other-mostro", &other_key, HEX_KEY_A, 200),
        ] {
            insert_reputation_import(&pool, &row).await.unwrap();
        }

        let all = reputation_imports_by_key(&pool, &key, None).await.unwrap();
        assert_eq!(subjects(&all), ["subject-1", "subject-2", "subject-3"]);
        // The cutoff is inclusive: the import recorded at exactly 200 is selected.
        let from_200 = reputation_imports_by_key(&pool, &key, Some(200))
            .await
            .unwrap();
        assert_eq!(subjects(&from_200), ["subject-2", "subject-3"]);
        let other = reputation_imports_by_key(&pool, &other_key, None)
            .await
            .unwrap();
        assert_eq!(subjects(&other), ["subject-4"]);
    }

    #[tokio::test]
    async fn imports_for_identity_lists_only_that_identity() {
        let pool = migrated_pool().await;
        let key = "e".repeat(64);
        for row in [
            import_row("1", "lnp2pbot", &key, HEX_KEY_A, 100),
            import_row("2", "other-mostro", &key, HEX_KEY_A, 200),
            import_row("3", "lnp2pbot", &key, HEX_KEY_B, 300),
        ] {
            insert_reputation_import(&pool, &row).await.unwrap();
        }

        let of_a = reputation_imports_for_identity(&pool, HEX_KEY_A)
            .await
            .unwrap();
        assert_eq!(subjects(&of_a), ["subject-1", "subject-2"]);
        let of_b = reputation_imports_for_identity(&pool, HEX_KEY_B)
            .await
            .unwrap();
        assert_eq!(subjects(&of_b), ["subject-3"]);
    }

    #[tokio::test]
    async fn deleting_an_import_removes_only_that_row() {
        let pool = migrated_pool().await;
        let key = "e".repeat(64);
        let first = import_row("1", "lnp2pbot", &key, HEX_KEY_A, 100);
        let second = import_row("2", "lnp2pbot", &key, HEX_KEY_B, 200);
        insert_reputation_import(&pool, &first).await.unwrap();
        insert_reputation_import(&pool, &second).await.unwrap();

        assert!(delete_reputation_import(&pool, &first.attestation_id)
            .await
            .unwrap());
        assert!(!delete_reputation_import(&pool, &first.attestation_id)
            .await
            .unwrap());
        let left = reputation_imports_by_key(&pool, &key, None).await.unwrap();
        assert_eq!(left, vec![second]);
    }

    #[test]
    fn an_import_row_hands_core_the_figures_it_stored() {
        let row = import_row("1", "lnp2pbot", &"e".repeat(64), HEX_KEY_A, 100);
        let figures = row.figures().unwrap();
        assert_eq!(figures.reviews, 5);
        assert_eq!(figures.rating_hundredths, 450);
        assert_eq!(figures.since, 1_696_204_800);
    }

    /// A row no import could have written is refused, not read as zeros
    /// that a reversal would then subtract.
    #[test]
    fn an_import_row_out_of_range_has_no_figures() {
        let row = import_row("1", "lnp2pbot", &"e".repeat(64), HEX_KEY_A, 100);
        for bad in [
            ReputationImportRow {
                reviews: -5,
                ..row.clone()
            },
            ReputationImportRow {
                reviews: 5_000_000_000,
                ..row.clone()
            },
            ReputationImportRow {
                rating_hundredths: 70_000,
                ..row.clone()
            },
            ReputationImportRow {
                since: -1,
                ..row.clone()
            },
        ] {
            assert!(
                matches!(bad.figures(), Err(MostroError::MostroInternalErr(_))),
                "{bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn update_user_reputation_persists_an_import_and_its_reversal() {
        let pool = migrated_pool().await;
        // A row whose native date is not stored yet: the import pins it.
        sqlx::query("INSERT INTO users (pubkey, created_at) VALUES (?1, 1700000000)")
            .bind(HEX_KEY_A)
            .execute(&pool)
            .await
            .unwrap();
        let mut user = is_user_present(&pool, HEX_KEY_A.to_string()).await.unwrap();
        assert_eq!(user.native_created_at, None);

        let import = ReputationImport {
            reviews: 5,
            rating_hundredths: 450,
            since: 1_600_000_000,
        };
        user.apply_reputation_import(&import);
        assert!(update_user_reputation(&pool, &user).await.unwrap());
        let stored = is_user_present(&pool, HEX_KEY_A.to_string()).await.unwrap();
        assert_eq!(stored.total_reviews, 5);
        assert_eq!(stored.total_rating, 4.5);
        assert_eq!(stored.created_at, 1_600_000_000);
        assert_eq!(stored.native_created_at, Some(1_700_000_000));
        assert_eq!(stored.seeded_reviews, 5);
        assert_eq!(stored.seeded_rating_sum, 22.5);

        user.revert_reputation_import(&import, None);
        assert!(update_user_reputation(&pool, &user).await.unwrap());
        let reverted = is_user_present(&pool, HEX_KEY_A.to_string()).await.unwrap();
        assert_eq!(reverted.total_reviews, 0);
        assert_eq!(reverted.created_at, 1_700_000_000);
        assert_eq!(reverted.seeded_reviews, 0);
        assert_eq!(reverted.seeded_rating_sum, 0.0);
    }
}

#[cfg(test)]
mod write_contention_tests {
    use super::{open_pool, record_reputation_issuer_key};
    use sqlx::SqlitePool;

    /// Issue #954: a transaction that reads first and writes later was refused
    /// with `database is locked` as soon as another writer was active.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_read_then_write_transactions_all_commit() {
        // A file database, opened with several connections as the daemon does.
        let path = std::env::temp_dir().join(format!("mostro-954-{}.db", uuid::Uuid::new_v4()));
        std::fs::File::create_new(&path).unwrap();
        let pool = SqlitePool::connect(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();

        let writers = (0..8).map(|writer| {
            let pool = pool.clone();
            tokio::spawn(async move {
                for round in 0..25 {
                    let key = format!("{writer}-{round}");
                    record_reputation_issuer_key(&pool, &key, "issuer", 1).await?;
                }
                Ok::<(), mostro_core::error::MostroError>(())
            })
        });
        let mut refused = Vec::new();
        for writer in writers.collect::<Vec<_>>() {
            if let Err(e) = writer.await.unwrap() {
                refused.push(e.to_string());
            }
        }
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM reputation_issuer_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        std::fs::remove_file(&path).unwrap();

        assert!(refused.is_empty(), "dropped writes: {refused:?}");
        assert_eq!(stored, 8 * 25);
    }

    #[tokio::test]
    async fn the_database_is_opened_with_wal_and_full_sync() {
        let path = std::env::temp_dir().join(format!("mostro-954-{}.db", uuid::Uuid::new_v4()));
        std::fs::File::create_new(&path).unwrap();
        let pool = open_pool(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .unwrap();
        let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        std::fs::remove_file(&path).unwrap();
        assert_eq!((journal.as_str(), synchronous), ("wal", 2));
    }
}
