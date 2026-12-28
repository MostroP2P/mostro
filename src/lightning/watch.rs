//! Keeps a hold invoice subscribed for as long as an order or bond waits on it.
//!
//! LND ends every invoice stream when it restarts, and a stream that ended
//! reports nothing more, so it has to be opened again (issue #1078).

use super::{InvoiceMessage, LndConnector};
use crate::util::bytes_to_string;
use fedimint_tonic_lnd::lnrpc::invoice::InvoiceState;
use mostro_core::prelude::*;
use std::future::Future;
use std::time::Duration;
use tokio::sync::mpsc::{channel, Sender};
use tracing::{info, warn};

/// The first wait before subscribing again; it doubles up to [`MAX_BACKOFF`].
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Streams the states of the hold invoice `hash` into `out` from a task of its
/// own, across LND restarts. `still_wanted` is asked each time a stream ends.
/// Fails only when the first LND client cannot be built.
pub async fn watch_hold_invoice<W, WF>(
    hash: Vec<u8>,
    out: Sender<InvoiceMessage>,
    still_wanted: W,
) -> Result<(), MostroError>
where
    W: FnMut() -> WF + Send + 'static,
    WF: Future<Output = Result<bool, MostroError>> + Send + 'static,
{
    let mut first = Some(LndConnector::new().await?);
    let subscribe = move |hash, tx| {
        let connector = first.take();
        async move {
            let mut ln_client = match connector {
                Some(ln_client) => ln_client,
                None => LndConnector::new().await?,
            };
            ln_client.subscribe_invoice(hash, tx).await
        }
    };
    tokio::spawn(keep_subscribed(hash, out, subscribe, still_wanted));
    Ok(())
}

/// Subscribes again, with a capped backoff, whenever a stream ends or fails,
/// until the invoice is settled or canceled, nothing waits on it any more, or
/// nobody reads `out`. LND replays the current state on every subscription;
/// the handlers already take replays, as the resubscribe at startup needs.
async fn keep_subscribed<S, SF, W, WF>(
    hash: Vec<u8>,
    out: Sender<InvoiceMessage>,
    mut subscribe: S,
    mut still_wanted: W,
) where
    S: FnMut(Vec<u8>, Sender<InvoiceMessage>) -> SF,
    SF: Future<Output = Result<(), MostroError>>,
    W: FnMut() -> WF,
    WF: Future<Output = Result<bool, MostroError>>,
{
    let hash_hex = bytes_to_string(&hash);
    let mut backoff = FIRST_BACKOFF;
    loop {
        let (tx, mut rx) = channel::<InvoiceMessage>(100);
        let out = out.clone();
        // Owns `rx`, so the stream ends too once nobody reads `out`.
        let forward = async move {
            let mut last = None;
            while let Some(message) = rx.recv().await {
                last = Some(message.state);
                if out.send(message).await.is_err() {
                    return Err(());
                }
            }
            Ok(last)
        };
        let (ended, forwarded) = tokio::join!(subscribe(hash.clone(), tx), forward);
        let last = match forwarded {
            Err(()) | Ok(Some(InvoiceState::Settled | InvoiceState::Canceled)) => return,
            Ok(last) => last,
        };
        // A failed lookup must not end the watch: the escrow may be funded.
        if let Ok(false) = still_wanted().await {
            info!("Hold invoice {hash_hex}: nothing waits on it any more");
            return;
        }
        if last.is_some() {
            backoff = FIRST_BACKOFF;
        }
        let reason = ended.map_or_else(|e| e.to_string(), |()| "stream closed".to_string());
        warn!("Hold invoice {hash_hex}: subscription ended ({reason}), again in {backoff:?}");
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fedimint_tonic_lnd::lnrpc::invoice::InvoiceState::*;
    use std::future::ready;
    use tokio::time::Instant;

    /// Runs `keep_subscribed` against a scripted LND: each entry is one
    /// subscription, the states it streams and whether it then ends cleanly
    /// or with an error. Returns the states that got through, how many
    /// subscriptions were opened and the (paused) time it took.
    async fn run(
        script: &[(&[InvoiceState], bool)],
        wanted: bool,
    ) -> (Vec<InvoiceState>, usize, Duration) {
        let (out, mut rx) = channel(100);
        let mut opened = 0;
        let started = Instant::now();
        let subscribe = |hash: Vec<u8>, tx: Sender<InvoiceMessage>| {
            let (states, clean) = script[opened];
            opened += 1;
            async move {
                for &state in states {
                    let hash = hash.clone();
                    tx.send(InvoiceMessage { hash, state }).await.unwrap();
                }
                clean.then_some(()).ok_or_else(|| {
                    MostroInternalErr(ServiceError::LnNodeError("LND went away".into()))
                })
            }
        };
        keep_subscribed(vec![7; 32], out, subscribe, || ready(Ok(wanted))).await;
        let took = started.elapsed();
        let mut seen = Vec::new();
        while let Some(message) = rx.recv().await {
            assert_eq!(message.hash, vec![7; 32]);
            seen.push(message.state);
        }
        (seen, opened, took)
    }

    #[tokio::test(start_paused = true)]
    async fn a_payment_made_after_lnd_restarted_is_seen() {
        let script: &[(&[InvoiceState], bool)] = &[
            (&[Open], false),
            (&[Open, Accepted], true),
            (&[Accepted, Settled], true),
        ];
        let (seen, opened, _) = run(script, true).await;
        assert_eq!(seen, [Open, Open, Accepted, Accepted, Settled]);
        assert_eq!(opened, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn retries_back_off_while_lnd_is_down() {
        let down: (&[InvoiceState], bool) = (&[], false);
        let mut script = vec![down; 8];
        script.push((&[Open], false));
        script.push((&[Canceled], true));
        let (seen, opened, took) = run(&script, true).await;
        assert_eq!(seen, [Open, Canceled]);
        assert_eq!(opened, 10);
        // Doubling up to a minute, then from one second again once LND answered.
        let waits = [1, 2, 4, 8, 16, 32, 60, 60, 1];
        assert_eq!(took.as_secs(), waits.iter().sum::<u64>());
    }

    #[tokio::test(start_paused = true)]
    async fn a_final_state_ends_the_subscription() {
        for last in [Settled, Canceled] {
            let (seen, opened, _) = run(&[(&[last], true)], true).await;
            assert_eq!((seen, opened), (vec![last], 1));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_invoice_nothing_waits_on_is_not_subscribed_again() {
        let (seen, opened, _) = run(&[(&[Accepted], false)], false).await;
        assert_eq!((seen, opened), (vec![Accepted], 1));
    }
}
