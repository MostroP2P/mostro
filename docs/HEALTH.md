# Health Monitoring

How mostrod notices that it cannot do its job, what it does about it, and how it tells the outside world (issue #1063).

## Why

On 2026-10-14 a production node ran LND with the neutrino backend. Neutrino picked a sync peer that advertised a bogus best height, the peer disconnected and block sync never resumed: LND stayed at height 971349 with `synced_to_chain = false` for about 21 hours while the chain moved on by 136 blocks.

With a stale block height every outgoing HTLC carried a CLTV expiry the receiver rejected, so **every buyer payout and every dev fee failed** (`IncorrectOrUnknownPaymentDetails`). Hold invoices were still created and incoming payments still arrived, and the info event kept being published, so from the outside everything looked normal. Meanwhile:

- sellers' sats were locked in new trades the daemon could not pay out;
- each failed payout consumed one of the buyer's `payment_attempts`, and after three the buyer was asked for a new invoice for a failure that was ours;
- the dev fee job re-sent every unpaid dev fee every minute, hundreds of failed payments an hour.

## LND sync monitor

`job_lnd_sync_monitor` (`src/scheduler.rs`, Lightning mode only) calls LND's `GetInfo` every 15 seconds, bounded to 10 seconds, and records the answer in `LndSyncState` (`src/app/health/lnd_sync.rs`), shared through `AppContext::lnd_sync()`:

- when the current uninterrupted run of `synced_to_chain = false` began (`unsynced_since`);
- when the current run of `synced_to_chain = true` began (`synced_since`);
- when LND stopped answering (`unreachable_since`), and the last `GetInfo` it did answer;
- when the current run of "cannot pay", unsynced or unreachable in any mix, began (`unhealthy_since`), the one clock outgoing payments are deferred on, and when the last such run that lasted long enough to defer payments ended (`deferral_ended_at`), so a failure that arrives after LND recovered can still be recognised as caused by that run.

A broken gRPC connection is rebuilt on the next poll. Transitions (synced/unsynced, reachable/unreachable) are logged once, at `warn` when something went wrong.

An observation older than three polls is not trusted: if the monitor itself stopped, nothing is deferred and the `lnd_sync` check is `unknown`.

## Outgoing payments wait

Once LND has been unsynced or has not answered, in any mix, for **60 seconds** without a synced answer in between (`PAYMENT_DEFER_AFTER_SECS`), outgoing payments wait instead of failing. Moving between the two unhealthy states does not restart that clock. At startup there is no grace period: mostrod seeds this state from the `GetInfo` it makes while booting, and if LND is unsynced then, payments wait from the first moment, before any payment job runs. LND reports `synced_to_chain = false` for a few seconds whenever a block arrives; that does not hold anything back.

| Payment | While deferred |
|---|---|
| Buyer payout (`do_payment`, after `release` or `admin-settle`, or a new invoice from the buyer) | Not sent. The order stays in `settled-hold-invoice` with `failed_payment = true` and `payment_attempts` unchanged, so `job_retry_failed_payments` pays it once LND recovers. The buyer is not notified. |
| Buyer payout that fails anyway (it was already in flight when LND went bad) | Recorded the same way: no attempt consumed, no `payment-failed`, no `add-invoice`. A failure that arrives after LND recovered is treated the same if payments were deferred at any moment since the send (`payout_claimed_at` bounds the send). |
| Bond payout that fails anyway | Same rule, judged from `bonds.payout_sent_at`, stamped with the payment hash right before the send: no retry consumed, the invoice is kept, and a terminal failure clears the hash so the next tick sends the same invoice again. |

The start and end of the last deferring run are persisted in `daemon_state` (`lnd_deferral_started_at`, `lnd_deferral_ended_at`) and loaded at startup, so a payout sent before a run that ended while the daemon was down is still not counted against anyone. A run still open at shutdown continues if LND is still unhealthy at startup, and is taken as ended at startup if LND is synced by then.
| `job_retry_failed_payments` | Skips its pass. |
| Dev fee job, bond payout job | Skip their cycle. |

## Fail closed: automatic maintenance

When LND has been unsynced for `[health].lnd_unsynced_fail_after` seconds (600 by default), the `lnd_sync` check is `fail` and the daemon enters maintenance mode with the reserved reason `lnd_unsynced`: new orders and takes are rejected, open trades can still be released, canceled and disputed. It leaves maintenance once LND has been synced for `[health].lnd_resynced_clear_after` seconds (300 by default), **only if it is still the daemon's own** (a separate `maintenance_automatic` marker, never inferred from the reason). Maintenance an operator set is never overwritten or lifted, and `SetMaintenanceMode` refuses the reserved reason `lnd_unsynced`. See [MAINTENANCE_MODE_LN_MIGRATION.md](MAINTENANCE_MODE_LN_MIGRATION.md) §3.8.

An LND that does not answer at all makes the check `unknown`, not `fail`, so it does not turn maintenance on by itself; outgoing payments still wait.

Set `[health].auto_maintenance_on_lnd_unsynced = false` to opt out.

## The `lnd_sync` check

Computed from the sync state above; it is what turns automatic maintenance on (`fail`). It is the `lnd_sync` check of the health event (kind 38389, protocol `health_event.md`), which publishes it (see [The health event](#the-health-event-kind-38389)).

| State | When |
|---|---|
| `ok` | `synced_to_chain` is `true`, or has been `false` for too short a time to defer outgoing payments (60 seconds) |
| `warn` | outgoing payments are deferred (see above), and `synced_to_chain` has been `false` for less than `lnd_unsynced_fail_after` seconds without interruption |
| `fail` | `synced_to_chain` has been `false` for `lnd_unsynced_fail_after` seconds or more without interruption |
| `unknown` | `GetInfo` failed or timed out, or the last observation is stale |

LND reports `synced_to_chain = false` for a few seconds whenever a block arrives. Payments already let that through, and so does the check: a poll that catches LND between blocks does not make the instance `degraded`. `warn` starts when payouts start waiting: after 60 seconds unsynced, where time LND could not be reached counts as time unsynced, so a node that answers unsynced after an outage warns once the outage and the unsynced answers together reach 60 seconds. A node that starts unsynced warns at once, since mostrod cannot tell how long it has been unsynced and does not read an unknown spell as a short one.

## The health event (kind 38389)

The spec is `health_event.md` in the protocol book (MostroP2P/protocol#84). mostrod publishes it from `job_health_event_send` (`src/scheduler.rs`), implemented in `src/app/health/publisher.rs`, in both Lightning and Cashu mode, unless `[health].enabled = false`.

**Cadence.** The checks are evaluated every 15 seconds and whenever maintenance mode changes; every database read is skipped once the `SELECT 1` probe fails, and the probe and all the reads share one 5 s budget, so a stuck database is reported in time. The event is published every `[health].interval` seconds (60 by default), and at once when `status`, a check state, `maintenance_mode` or the maintenance reason changes (a reason that could not be read is no change), but never twice within 10 seconds. It goes to the same relays as the info event. A send no relay accepts does not count as a publication and is retried at the next evaluation.

**Public tags** (`src/app/health/event.rs`): `d` = the Mostro pubkey, `y`, `z` = `health`, `status`, one `check` per check with the time it entered its state, `escrow_mode`, `lnd_block_height` / `lnd_synced_to_chain` / `lnd_network` (Lightning, when LND answered), `maintenance_mode`, `mostro_version`, `interval`, `seq`, `p` (only with a watchdog key) and `expiration` = `created_at` + 3 × `interval`. No tag is ever repeated.

**`maintenance_mode` here is the operator's flag only.** The health event reports the maintenance flag (set by the operator or by the daemon itself), and `status` follows it. The info event (kind 38385) uses the same tag name for a wider question, "does this node take new orders and takes?", so on a Cashu node whose entry gate is closed (`[cashu].unsafe_allow_incomplete_trades` off, see [cashu/01-fundamentals.md](cashu/01-fundamentals.md) §6) the info event says `maintenance_mode = "true"` while the health event says `"false"` and its `status` is unaffected. That difference is deliberate: nothing is wrong with the node's infrastructure, and reporting every default Cashu node as `degraded` would hide real faults.

**Checks** (`src/app/health/check.rs`, `src/app/health/cashu_mint.rs`):

| Check | Mode | Rule |
|---|---|---|
| `lnd_sync` | Lightning | see [above](#the-lnd_sync-check) |
| `payouts` | Lightning | `fail` when a settled-but-unpaid order not waiting on the payee is over 2 h old and no payout succeeded in 2 h, or when, leaving out payee-side failures, more than half of at least 3 payout attempts in the last hour failed and the node-side failures are spread over at least 2 orders or one of them is `insufficient_balance` (one order retried against one bad invoice is that buyer's problem, not the node's; running out of balance is the node's); `warn` when a settled-but-unpaid order not waiting on the payee is over 30 min old or a stale one is left; otherwise `ok`; an order whose retries are exhausted and that waits for the buyer's new invoice is left out of both ages, whatever side its failures were on, so its age never makes the check `warn` or `fail` (it is counted in the content as `awaiting_buyer_invoice_orders`), while its node-side failures of the last hour still count toward the failure rate; `unknown` if the database cannot be read. An order is waiting on the payee (#1168) when its payout in flight has an HTLC that left the node (LND reports the payment and one of its HTLC attempts in flight: held downstream, usually by the payee's LSP while it tries to wake a mobile wallet), or, with no payout in flight, when its most recent attempt failed at the payee's end (also for a payout claimed again that LND has not registered yet, while the claim is younger than the reconcile grace; once LND reports the retry in flight with no HTLC past the node, it counts against the node, and a retry that fails before it is claimed, or that the node defers because its own LND is not synced or not reachable, leaves no side behind), or when the per-destination cap (`max_inflight_payouts_per_destination`) holds its payout back and the payouts in flight to that destination are themselves held past the node. A failure is on the payee's end when LND could read its source, it came from the final hop or the hop just before it, never from our own node, and its code is one of `INCORRECT_OR_UNKNOWN_PAYMENT_DETAILS`, `TEMPORARY_CHANNEL_FAILURE`, `UNKNOWN_NEXT_PEER` or `CHANNEL_DISABLED` (`PAYEE_SIDE_CODES` in `src/lightning/failure.rs`); any other code (`MPP_TIMEOUT`, `EXPIRY_TOO_SOON`, `INCORRECT_CLTV_EXPIRY`, `FEE_INSUFFICIENT`, `AMOUNT_BELOW_MINIMUM` among them, which the node's own route can cause), an unreadable failure, our node, a middle hop, `insufficient_balance` and any other failure with no HTLC record count against the node. A `no_route` failure with no HTLC ever sent is on the payee's end too when the invoice carries a single-hop route hint and the node finds a route for the amount to that hint's node (the payee's LSP is reachable, so the gap is in the payee's last channel). Each attempt is classified once, when it ends, by the HTLC attempt LND resolved last (`resolve_time_ns`, not its place in the list); the order is judged by its most recent attempt. A case that cannot be told apart is never the payee's. A settled-but-unpaid order is stale when it settled over 7 days ago, was never attempted and has no payout in flight: nothing in the daemon will pay it (settled on a previous node, or left by an admin settle that failed before paying). It is counted in the content and keeps the check at `warn` until the operator clears it, but never makes it `fail`; an order the daemon still retries or reconciles is never stale, however old |
| `cashu_mint` | Cashu | probes `GET /v1/info` (10 s) on the `[cashu].mint_urls` allowlist plus the distinct mints currently holding escrow (an escrow token locked on an order that is not terminal; never a mint a pending order merely names), so a de-listed mint still holding escrow keeps being probed; only allowlisted mints are reached directly, any other passes the public-host check (a host that now resolves to a private address is never contacted and counts as unreachable) and is reached at the address that passed it; `ok` all answer (or none to probe), `warn` some, `fail` none, `unknown` when the orders cannot be read |
| `relays` | both | `ok` all connected, or some disconnected for less than 5 min (relays drop and reconnect on their own, and the event goes out through the others meanwhile); `warn` some disconnected for 5 min or more without every one connecting in between; `fail` none connected, at once |
| `database` | both | `SELECT 1` within 5 s |

`status` is `down` when `lnd_sync` is `fail` or `unknown`, `cashu_mint`, `database` or `relays` is `fail`; otherwise `degraded` when any check is not `ok` or maintenance is on; otherwise `ok`.

**Encrypted content** (`src/app/health/content.rs`). With `[health].watchdog_pubkey` set, `content` is NIP-44 v2 to that key: LND state (peers, channels, liquidity over active channels, pending HTLCs and the nearest expiry in blocks), buyer payouts over the last hour with failure reasons and the number of distinct orders that failed, the last successful payout, settled-but-unpaid orders (with how many are stale) and the oldest non-stale one's age, how many of those over 30 min old wait on the payee (`waiting_on_payee_orders`) and how many of the hour's failures were on the payee's end (`payee_side_failed_1h`), orders waiting for the buyer's new invoice, pending and failed dev fees, relays (with the last outage) and maintenance (with its reason). Unknown values are `null`, never `0`. Without a key, `content` is empty and there is no `p` tag.

**Where the numbers come from.**

- Payout attempts are counted where buyer payouts reach a final state in LND: the payout watcher and the in-flight reconciliation in `src/app/release.rs` (`HealthStats` in `src/app/health/stats.rs`, an in-memory one-hour window). A deferred payout is not an attempt. An outcome recovered by reconciliation (after a restart, say) is counted at the time LND resolved it, from the payment's HTLC records, so an hours-old success or failure neither enters the one-hour window nor looks like a recent payout; without that time it is left out of both.
- Whose side each failed attempt is on comes from LND's HTLC records (`fn failure_side` in `src/lightning/failure.rs`): the payout watcher has the whole payment, and reconciliation reads the same records through `TrackPaymentV2`. The side of each order's most recent failure is kept in memory only, until the order leaves `settled-hold-invoice` or a newer payout of it ends with no outcome to classify: after a restart it is unknown and the order counts against the node until its next attempt, so a restart can only make the check stricter.
- The `no_route` probe (`src/lightning/reachability.rs`) runs in a spawned task when the payout watcher records a `no_route` failure on the node's side for which no HTLC was ever sent, never on the payout's path: it asks LND (`QueryRoutes`) for a route to the node of at most 3 of the invoice's single-hop route hints under the payout's own constraints: the payout amount plus the hint's fee (base and proportional), the payout's routing fee cap less that fee, the invoice's final CLTV delta plus the 3 blocks of padding LND's `SendPayment` adds to it (`QueryRoutes` does not), and the payout's timelock ceiling (`payment_cltv_limit`, as `send_payment` applies it) less the hint's CLTV delta. A hint whose fee or CLTV delta alone leaves no room under those limits is not probed. A payout sent with no ceiling of its own (`payment_cltv_limit = 0`, one deferred to the node's `--max-cltv-expiry`, or one LND refused: `send_payment` sends every payout with the ceiling first and, when LND refuses it, logs an error and sends that payout again without it; a failure is probed under no ceiling from the first refusal until LND accepts the ceiling on a later send) is not probed at all: mostrod cannot read the node's ceiling, so it cannot reserve the hint's CLTV delta under it. The hint's node is the payee's LSP, whose private channel reaches the payee. The whole probe, connecting to LND included, takes 10 s at most. Hints of more than one hop are ignored: reaching their entry does not show the gap is in the payee's last channel. If one answers, that attempt (by its identity, not its time) moves to the payee's side, in the window and as the order's latest side unless the order failed again or was paid meanwhile. A `no_route` that follows HTLC attempts keeps the side those attempts gave it. No hints, a failed query or running out of time leave it on the node's side. A `no_route` recovered by reconciliation or after a send RPC error is not probed and stays on the node's side.
- Every evaluation reads up to 500 of the oldest settled-but-unpaid orders over 30 min old (`src/app/health/payee.rs`). Those without a payout in flight are judged from memory. For up to 25 of those with one, it asks LND for the payment (`TrackPaymentV2`, within 5 s for all of them, after every database read of the evaluation, so a slow LND never leaves the database facts unread). An order whose lookup fails, times out or finds nothing counts against the node, and so does a payout past the 25 lookups. Past 500 orders, the check takes the age of the oldest order left out.
- The last successful payout time, `seq` and the last `created_at`, and the last relay outage are persisted in `daemon_state`, so they survive a restart.
- The age of a settled order is measured from `orders.hold_settled_at`, stamped when the hold invoice is settled (`release`, `admin-settle`); orders settled before that column existed fall back to `invoice_held_at`.
- `lnd` data comes from the sync monitor's last `GetInfo` and a `ListChannels` call.

**Clock.** `created_at` is the clock, but never lower than the previous `created_at` plus one, so relays never keep an older revision after the clock steps back. If that puts it more than 300 s ahead of the clock, mostrod still publishes and logs an error: readers ignore the event until the clock catches up.

**What this does not do.** mostrod reports what its own node tells it. A node on a stale chain does not necessarily know it, so a watcher should compare `lnd_block_height` with an independent reference (MostroP2P/mostro-watchdog#46).

## Configuration

```toml
[health]
enabled = true
interval = 60
watchdog_pubkey = ""
lnd_unsynced_fail_after = 600
auto_maintenance_on_lnd_unsynced = true
lnd_resynced_clear_after = 300
```

See [STARTUP_AND_CONFIG.md](STARTUP_AND_CONFIG.md) for each key.

## Dev fee retry backoff

Independently of LND's state, a dev fee whose attempt failed waits before the next one (60 s doubling up to 1 h, plus jitter). See [DEV_FEE.md](DEV_FEE.md#retry-backoff).
