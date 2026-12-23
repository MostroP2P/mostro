//! Keeps a hold invoice subscribed for as long as an order or bond waits on it.
//!
//! LND ends every invoice stream when it restarts, and a stream that ended
//! reports nothing more, so it has to be opened again (issue #1078).

use super::InvoiceMessage;
use mostro_core::prelude::*;
use std::future::Future;
use tokio::sync::mpsc::Sender;

/// What `invoice_subscribe` and `bond_invoice_subscribe` do today: subscribe
/// once and drop the result.
async fn keep_subscribed<S, SF, W, WF>(
    hash: Vec<u8>,
    out: Sender<InvoiceMessage>,
    mut subscribe: S,
    _still_wanted: W,
) where
    S: FnMut(Vec<u8>, Sender<InvoiceMessage>) -> SF,
    SF: Future<Output = Result<(), MostroError>>,
    W: FnMut() -> WF,
    WF: Future<Output = Result<bool, MostroError>>,
{
    let _ = subscribe(hash, out).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use fedimint_tonic_lnd::lnrpc::invoice::InvoiceState::{self, *};
    use std::future::ready;
    use std::time::Duration;
    use tokio::sync::mpsc::channel;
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
