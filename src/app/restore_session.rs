use crate::app::context::AppContext;
use crate::{db::RestoreSessionManager, util::enqueue_restore_session_msg};
use mostro_core::prelude::*;
use nostr_sdk::prelude::*;

/// Handle restore session action
/// This function starts a background task to process the restore session
/// and immediately returns, avoiding blocking the main application
pub async fn restore_session_action(
    ctx: &AppContext,
    event: &UnwrappedMessage,
) -> Result<(), MostroError> {
    let pool = ctx.pool();
    // Get user master key from the event sender
    let master_key = event.identity.to_string();
    // Get trade key from the event rumor
    let trade_key = event.sender.to_string();

    // No key in the log line — master_key is the user's persistent Nostr
    // identity, not a per-trade ephemeral one (AGENTS.md: scrub Nostr keys
    // from logs).
    tracing::info!("Starting background restore session");

    // Create a new manager for this specific restore session
    let manager = RestoreSessionManager::new();
    let pool_clone = pool.clone();

    // Start the background processing
    manager
        .start_restore_session(pool_clone, master_key.clone())
        .await?;

    // Start a background task to handle the results
    tokio::spawn(async move {
        handle_restore_session_results(manager, trade_key).await;
    });

    Ok(())
}

/// How long a restore session may take before the user is told it timed out.
/// The slowest measured query (1M orders, loaded CPU) took 0.237 s.
const RESTORE_SESSION_TIMEOUT_SECS: u64 = 60;

/// Handle restore session results in the background
async fn handle_restore_session_results(mut manager: RestoreSessionManager, trade_key: String) {
    // Wait for the result with a timeout
    let timeout = tokio::time::Duration::from_secs(RESTORE_SESSION_TIMEOUT_SECS);

    match tokio::time::timeout(timeout, manager.wait_for_result()).await {
        Ok(Some(Err(_))) => {
            // The worker already logged the error.
            // Tell the user now instead of letting the timeout run out. The reply
            // is the same payload-less one as the timeout: the client only learns
            // that no restore data is coming.
            if let Err(e) = send_restore_session_no_data(&trade_key).await {
                tracing::error!("Failed to send failure message: {}", e);
            }
        }
        Ok(Some(Ok(result))) => {
            // Send the restore session response
            if let Err(e) = send_restore_session_response(
                &trade_key,
                result.restore_orders,
                result.restore_disputes,
            )
            .await
            {
                tracing::error!("Failed to send restore session response: {}", e);
            }
        }
        Ok(None) => {
            tracing::error!("Restore session result channel closed unexpectedly");
        }
        Err(_) => {
            tracing::error!("Restore session timed out after {RESTORE_SESSION_TIMEOUT_SECS} s");
            // Send timeout message to user
            if let Err(e) = send_restore_session_no_data(&trade_key).await {
                tracing::error!("Failed to send timeout message: {}", e);
            }
        }
    }
}

/// Send restore session response to the user
async fn send_restore_session_response(
    trade_key: &str,
    orders: Vec<RestoredOrdersInfo>,
    disputes: Vec<RestoredDisputesInfo>,
) -> Result<(), MostroError> {
    // Convert trade_key string to PublicKey
    let trade_pubkey =
        PublicKey::from_hex(trade_key).map_err(|_| MostroCantDo(CantDoReason::InvalidPubkey))?;

    // Send the order data using the flat structure
    enqueue_restore_session_msg(
        Some(Payload::RestoreData(RestoreSessionInfo {
            restore_orders: orders,
            restore_disputes: disputes,
        })),
        trade_pubkey,
    )
    .await;

    // No key in the log line (AGENTS.md: scrub Nostr keys from logs).
    tracing::info!("Restore session response sent to user");

    Ok(())
}

/// Tell the user that no restore data is coming (failed or timed out)
async fn send_restore_session_no_data(trade_key: &str) -> Result<(), MostroError> {
    let trade_pubkey =
        PublicKey::from_hex(trade_key).map_err(|_| MostroCantDo(CantDoReason::InvalidPubkey))?;

    // No payload: Text doesn't exist
    enqueue_restore_session_msg(None, trade_pubkey).await;

    // No key in the log line (AGENTS.md: scrub Nostr keys from logs).
    tracing::info!("Restore session reply without data queued for user");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::context::test_utils::{test_settings, TestContextBuilder};
    use crate::config::MESSAGE_QUEUES;
    use nostr_sdk::prelude::Keys;
    use sqlx::SqlitePool;
    use std::sync::Arc;

    async fn create_test_pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        pool
    }

    fn create_event(identity: PublicKey, sender: PublicKey) -> UnwrappedMessage {
        UnwrappedMessage {
            message: Message::new_restore(None),
            signature: None,
            sender,
            identity,
            created_at: Timestamp::now(),
        }
    }

    /// Count queued restore-session messages destined for `dest`. The queue
    /// is a global shared across concurrently running tests, so assertions
    /// always filter by destination key.
    async fn queued_restore_msgs_for(dest: &PublicKey) -> Vec<Message> {
        MESSAGE_QUEUES
            .queue_restore_session_msg
            .read()
            .await
            .iter()
            .filter(|(_, key)| key == dest)
            .map(|(msg, _)| msg.clone())
            .collect()
    }

    /// Happy path: real Nostr keys always stringify as 64-char hex, so both
    /// validation guards pass, the background restore starts and its reply
    /// reaches the trade key.
    /// (The hex-format guards on `master_key`/`trade_key` are dead code for
    /// real `PublicKey` values — see module report.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restore_session_action_starts_background_restore() {
        let pool = create_test_pool().await;
        let ctx = TestContextBuilder::new()
            .with_pool(Arc::new(pool.clone()))
            .with_settings(test_settings())
            .build();

        let identity = Keys::generate().public_key();
        let trade = Keys::generate().public_key();
        let event = create_event(identity, trade);

        restore_session_action(&ctx, &event).await.unwrap();

        // The answer is queued by a background task: wait for it. Asserting
        // only `is_ok()` lets a body that returns `Ok(())` pass.
        for _ in 0..50 {
            if !queued_restore_msgs_for(&trade).await.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let queued = queued_restore_msgs_for(&trade).await;
        assert_eq!(queued.len(), 1);
        assert!(matches!(
            queued[0].get_inner_message_kind().payload,
            Some(Payload::RestoreData(_))
        ));
    }

    /// Drives `handle_restore_session_results` through the `Ok(Some(_))`
    /// branch: the background worker finds no orders/disputes for the master
    /// key and the (empty) restore payload is queued for the trade key.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handle_restore_session_results_queues_response() {
        let pool = create_test_pool().await;
        let master_key = Keys::generate().public_key().to_string();
        let trade_pubkey = Keys::generate().public_key();
        let trade_key = trade_pubkey.to_string();

        let manager = RestoreSessionManager::new();
        manager
            .start_restore_session(pool.clone(), master_key)
            .await
            .unwrap();

        handle_restore_session_results(manager, trade_key).await;

        let queued = queued_restore_msgs_for(&trade_pubkey).await;
        assert_eq!(queued.len(), 1);
        assert!(matches!(
            queued[0].get_inner_message_kind().payload,
            Some(Payload::RestoreData(_))
        ));
    }

    /// Same flow with an invalid trade key: the result arrives but the
    /// response cannot be built, exercising the logged-error branch.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handle_restore_session_results_logs_invalid_trade_key() {
        let pool = create_test_pool().await;
        let master_key = Keys::generate().public_key().to_string();

        let manager = RestoreSessionManager::new();
        manager
            .start_restore_session(pool.clone(), master_key)
            .await
            .unwrap();

        // Must not panic; the send failure is logged and swallowed
        handle_restore_session_results(manager, "not-a-hex-key".to_string()).await;
    }

    #[tokio::test]
    async fn send_restore_session_response_queues_message_for_valid_key() {
        let trade_pubkey = Keys::generate().public_key();

        let result =
            send_restore_session_response(&trade_pubkey.to_string(), Vec::new(), Vec::new()).await;

        assert!(result.is_ok());
        let queued = queued_restore_msgs_for(&trade_pubkey).await;
        assert_eq!(queued.len(), 1);
        assert!(matches!(
            queued[0].get_inner_message_kind().payload,
            Some(Payload::RestoreData(_))
        ));
    }

    #[tokio::test]
    async fn send_restore_session_response_rejects_invalid_key() {
        let result = send_restore_session_response("invalid-key", Vec::new(), Vec::new()).await;

        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidPubkey))
        ));
    }

    #[tokio::test]
    async fn send_restore_session_no_data_queues_message_for_valid_key() {
        let trade_pubkey = Keys::generate().public_key();

        let result = send_restore_session_no_data(&trade_pubkey.to_string()).await;

        assert!(result.is_ok());
        let queued = queued_restore_msgs_for(&trade_pubkey).await;
        assert_eq!(queued.len(), 1);
        assert!(queued[0].get_inner_message_kind().payload.is_none());
    }

    /// When the background worker fails (here: the database has no schema, so
    /// the query errors), the user must be told right away instead of waiting
    /// out the whole restore timeout. The manager keeps its own `sender`, so
    /// the channel never closes: the failure has to travel through it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handle_restore_session_results_replies_promptly_when_worker_fails() {
        // No migrations: `find_user_orders_by_master_key` fails with a DB error.
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let master_key = Keys::generate().public_key().to_string();
        let trade_pubkey = Keys::generate().public_key();

        let manager = RestoreSessionManager::new();
        manager
            .start_restore_session(pool.clone(), master_key)
            .await
            .unwrap();

        let finished = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            handle_restore_session_results(manager, trade_pubkey.to_string()),
        )
        .await;

        assert!(
            finished.is_ok(),
            "the handler kept waiting after the worker failed"
        );
        assert_eq!(queued_restore_msgs_for(&trade_pubkey).await.len(), 1);
    }

    #[tokio::test]
    async fn send_restore_session_no_data_rejects_invalid_key() {
        let result = send_restore_session_no_data("invalid-key").await;

        assert!(matches!(
            result,
            Err(MostroCantDo(CantDoReason::InvalidPubkey))
        ));
    }

    /// With no result ever arriving, the user is told about the timeout after
    /// 60 s (±1 s): nothing is queued at 59 s, the reply is there by 61 s.
    #[tokio::test(start_paused = true)]
    async fn handle_restore_session_results_times_out_after_sixty_seconds() {
        let trade_pubkey = Keys::generate().public_key();
        // No worker is started, so `wait_for_result()` never resolves.
        let manager = RestoreSessionManager::new();
        let task = tokio::spawn(handle_restore_session_results(
            manager,
            trade_pubkey.to_string(),
        ));

        tokio::time::sleep(std::time::Duration::from_secs(59)).await;
        assert!(queued_restore_msgs_for(&trade_pubkey).await.is_empty());

        // Checked before awaiting the task: awaiting it first would let the
        // paused clock jump to whenever the timeout fires, however late.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let queued = queued_restore_msgs_for(&trade_pubkey).await;
        assert_eq!(queued.len(), 1);
        assert!(queued[0].get_inner_message_kind().payload.is_none());
        task.await.unwrap();
    }
}
