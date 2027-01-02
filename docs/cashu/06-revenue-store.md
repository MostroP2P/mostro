# Cashu Escrow — Revenue Store & Dev Fee (`F1 + D1`)

**Status:** Draft for review; follows Decision 1 (`1A + F1 + D1`), a proposal
pending maintainer approval in `#1176` · **Target:** `main` · **Tracking:** `MostroP2P/mostro#1176` ·
**Depends on:** Fundamentals **CF-1, CF-2, CF-5** + **Track A (`#832` TA-1f)** +
**Track B (`TB-2`)** + **Track D (`TD-3`)** · **Feature flag:** `[cashu].enabled`

This document specifies how a `cashu`-mode Mostro node **collects, stores,
accounts for, pays out dev fees from, and withdraws its own earned fee
revenue** (`Decision 1: 1A + F1 + D1`).

> **Custody boundary (non-negotiable).** Mostro **never** custodies user escrow
> funds. Every trade's `order.amount` stays inside a 2-of-3 NUT-11 token that
> Mostro cannot spend alone. This revenue store holds **strictly Mostro's own
> already-earned fee commissions (`2 * order.fee`)**, collected **only** after
> an order reaches `Success` or `CompletedByAdmin` (`F1`).

This specification assumes the deferred `1A + F1` fee-token contract of
[`02-track-a-lock.md`](./02-track-a-lock.md) §4A and only adds behaviour inside
the Cashu branch; the Lightning fee and dev-fee paths are never changed.

---

## 1. Goals and non-goals

### Goals
- **Lazy per-mint CDK wallet:** instantiate a mint's revenue wallet only when a
  fee is actually collected at `Success` or `CompletedByAdmin` (`F1`), so
  open-mint nodes (`mint_urls = []`) incur zero wallet/connection overhead for
  mints they never earn on.
- **Key isolation:** derive revenue proofs from a dedicated **NUT-13 seed
  independent of Mostro's Nostr `nsec`** (stored with `0600` permissions), with
  a documented backup and recovery procedure.
- **Deferred fee collection (`F1`):** redeem persisted `1A` fee tokens only on
  completed trades (`Success` / `CompletedByAdmin`), including a **best-effort**
  mode for post-`locktime` administrative settlements (Decision 6).
- **Automated dev-fee payout (`D1`):** accumulate `dev_fee` liabilities per mint
  and pay them via **NUT-05 Melt** to the configured dev-fee Lightning address
  once the threshold is reached, with bounded concurrency, per-mint exponential
  backoff, and exact order↔batch reconciliation in SQLite.
- **Operator withdrawal:** expose Admin RPC commands so the operator can inspect
  per-mint balances and withdraw operator earnings either as a Cashu token or
  via NUT-05 Melt to a Lightning invoice.

### Non-goals
- Custodying or routing user escrow funds (strictly forbidden).
- Redeeming fees at lock time (retired by `F1`; Track C therefore has no
  *redeemed* refund path).
- Cross-mint atomic swaps or liquidity rebalancing between mints.
- Blocking `mint_urls = []` when `mostro.fee > 0` (open-mint mode remains
  allowed per `#1047`, with explicit warnings — see §4).

---

## 2. Architecture and flow

```mermaid
flowchart TD
    DONE["Order reaches Success or CompletedByAdmin"] --> JOB["F1 Pending-Redeem Job<br/>(bounded concurrency, per-mint backoff)"]
    JOB --> LAZY["Lazy per-mint CDK Wallet<br/>(independent NUT-13 seed, 0600)"]
    LAZY --> SWAP["sign_with_pm + NUT-03 Swap<br/>(best-effort if post-locktime)"]
    SWAP --> LEDGER["SQLite Revenue Ledger<br/>stamp cashu_fee_redeemed_at,<br/>record operator_share + dev_fee_owed"]
    LEDGER --> MELT["D1 Dev-Fee Melt Job<br/>balance >= max(threshold, mint_min_melt)"]
    MELT --> LN["NUT-05 Melt -> dev_fee LN address<br/>(order <-> batch reconciliation)"]
    LEDGER --> RPC["Operator Admin RPC<br/>balance / export Cashu token / NUT-05 Melt"]
```

---

## 3. Per-mint CDK wallet & independent NUT-13 seed

### 3.1 Lazy instantiation per mint
A Cashu node may trade across an allow-list of mints or (when `mint_urls = []`)
any public mint chosen by makers. The daemon MUST **not** eagerly open or sync
CDK wallets for arbitrary mints at startup or on `NewOrder` / `AddCashuEscrow`.

Instead, `CashuRevenueStore` maintains a per-mint wallet registry backed by
SQLite (`cdk-sqlite` or a dedicated tablespace inside Mostro's DB). From the
order flow, a mint's CDK wallet is registered and instantiated **lazily on first
fee collection** (when an order on that mint reaches `Success` or
`CompletedByAdmin` with a non-null `cashu_fee_token` — never at startup or on
`NewOrder` / `AddCashuEscrow`). After a restart, `D1` melt jobs, Admin RPC
balance/withdrawal commands (§7), and recovery routines (§3.2) MAY open an
already-registered mint's wallet on demand.

### 3.2 Independent NUT-13 seed (`0600`)
The revenue wallet's deterministic seed (NUT-13) MUST be **completely
independent of Mostro's Nostr `nsec`**:

- **Why:** separating Nostr identity from revenue custody allows rotating or
  migrating the Nostr identity without sweeping ecash, and prevents a leak of
  the Nostr key from compromising accumulated ecash (and vice versa).
- **Storage:** dedicated seed file configured via `[cashu].revenue_seed_path`
  (default `~/.mostro/cashu_revenue.seed`), created with **`0600`** permissions
  on Unix if absent (or refused at startup if permissions are wider than `0600`
  when `[cashu].enabled = true` and `mostro.fee > 0`). Never log the seed or
  derived secrets.
- **Backup & recovery procedure:**
  1. **Full recovery requires `mostro.db`, `revenue_seed_path`, and the mint-URL
     list:** a Chaumian mint stores no `order_id` or `dev_fee` batch metadata,
     and a NUT-13 seed alone does not enumerate which mint URLs were used on an
     open-mint (`mint_urls = []`) node. Whenever `CashuRevenueStore` registers a
     new mint, it atomically records the canonical URL in an append-only
     companion file alongside the seed (`cashu_revenue_mints.txt`, `0600`)
     before executing the first swap. Operators MUST back up `revenue_seed_path`,
     `cashu_revenue_mints.txt`, and regular SQLite snapshots of `mostro.db`.
  2. **Seed + mint-list disaster recovery (SQLite lost without backup):** NUT-13
     deterministic restore against the URLs in `cashu_revenue_mints.txt` (or an
     operator-supplied mint list) recovers the raw unspent proofs per mint, but
     cannot reconstruct historical per-order ledger rows or prior operator
     withdrawals (so applying `dev_fee` percentage to the remaining balance alone
     could understate unpaid dev-fee liabilities if the operator had already
     withdrawn part of their share before DB loss). Restored orphan proofs
     therefore enter a **quarantined recovery state** (`operator_available_sats =
     0`, operator withdrawals disabled on that mint) until the operator completes
     an explicit administrative reconciliation RPC specifying the reserved
     `dev_fee` liability (or sweeps up to 100% of unknown remainder to dev-fee).
     While no reconciliation has been recorded, the **whole** restored balance
     stays reserved. The reconciliation is an **operator attestation**, not a
     proof: the operator controls the node and could change `dev_fee` in its
     configuration anyway, so the daemon cannot verify the figure. It records the
     attested liability, the operator's stated basis and the time in the
     withdrawal audit trail, so the decision is accountable.
  3. **Restoring an archived `mostro.db` snapshot also enters quarantine.** A
     snapshot can predate fee swaps completed after it was taken, so it may lack
     their `dev_fee_owed` rows even though seed recovery finds the proofs.
     After a snapshot restore, operator withdrawals stay disabled until the
     daemon has reconciled every pending fee-swap claim recorded after the
     snapshot (§5.1 crash-retry recovery) and any proofs restored by seed beyond
     the snapshot's balance are covered by the same attestation as in step 2.
  4. Because user escrow funds are never in this wallet, a seed-restore event
     can never endanger active user trades.

---

## 4. Open-mint policy (`mint_urls = []`) with `mostro.fee > 0`

Respecting `#1047`, `[cashu].mint_urls = []` (accepting any public mint) is
**permitted even when `mostro.fee > 0`**. `validate_cashu_settings` MUST **not**
reject this combination.

However, operators MUST be warned explicitly in **three places** — the startup
`warn!` log, `settings.tpl.toml`, and this specification — about two inherent
risks of charging fees on unapproved mints:

1. **Fee evasion on seller-operated mints:** a seller who operates their own
   mint can issue valid-DLEQ proofs that pass `verify_fee_token` at lock time,
   and later refuse the `F1` swap or the `D1` NUT-05 Melt. On unapproved mints,
   the fee is therefore **effectively optional / evadable**.
2. **Dust accumulation:** fees earned on rarely-used mints may remain stranded
   below that mint's minimum NUT-05 Melt amount.

To prevent operational DoS from hostile or unreachable mints in open-mint mode:
- From the order lifecycle, per-mint wallets are created **lazily** only on
  `Success` / `CompletedByAdmin` (never at boot, `NewOrder`, or `AddCashuEscrow`;
  already-registered mints may be opened on demand by `D1` melts, Admin RPCs, or
  recovery — §3.1).
- Both the `F1` pending-redeem job and the `D1` dev-fee melt job enforce
  **bounded concurrency** (global semaphore + per-mint serialization) and
  **per-mint exponential backoff** with jitter, inheriting `#1136`'s
  non-blocking HTTP timeouts and public-host / SSRF checks.

---

## 5. Deferred fee collection flow (`F1`)

`#832` (`TA-1f`) validates the `1A` fee token (`2 * order.fee`, P2PK 1-of-1 to
`P_M`, `fee_locktime >= escrow_token.locktime + fee_locktime_margin_hours`,
`refund = [P_S]`) and persists it in `orders.cashu_fee_token` during the lock
CAS without redeeming it.

### 5.1 Normal collection (`Success` / `CompletedByAdmin`)
The cashu-mode **pending-redeem scheduler job** selects:

```sql
SELECT id, cashu_mint_url, cashu_fee_token, fee, cashu_escrow_locktime, status
FROM orders
WHERE status IN ('success', 'completed-by-admin')
  AND cashu_fee_token IS NOT NULL
  AND cashu_fee_redeemed_at IS NULL
  AND cashu_fee_redeem_abandoned_at IS NULL
```

For each eligible order (respecting per-mint backoff and bounded concurrency):
1. Lazily obtain or create the CDK wallet for `order.cashu_mint_url`. **If the
   order already has a `cashu_fee_swap_claims` row, run the crash-retry recovery
   of step 3 first**, before any guard below: a swap that already succeeded must
   be recorded even if the mint has since raised `input_fee_ppk` or dropped
   NUT-09. If recovery cannot run because NUT-09 restore is unavailable, the
   claim stays pending (retried with backoff, never abandoned) rather than
   falling through to §5.2. Only an order **without** a claim is checked for a
   new swap (at lock
   time `verify_fee_token` already asserted **NUT-09** restore support and
   `2 * order.fee > nut02_swap_input_fee`; if the mint subsequently removed
   NUT-09 or hiked `input_fee_ppk` so that `2 * order.fee <= nut02_swap_input_fee`,
   log an `error!`/`warn!`, stamp `cashu_fee_redeem_abandoned_at = now` with zero
   revenue / zero dev-fee liability as in §5.2, and never send an unrecoverable
   or negative-net swap).
2. **Persist durable pre-swap NUT-13 claim before calling the mint:** in SQLite,
   atomically reserve and record the deterministic NUT-13 keyset/counter range
   assigned to `order.id` (`cashu_fee_swap_claims`) so a crash after the mint
   processes the swap can always recover the resulting proofs via NUT-09.
3. Sign the persisted `cashu_fee_token` proofs with `P_M` (`sign_with_pm`) and
   execute a NUT-03 swap into those deterministic outputs (the fee-token inputs
   fund any NUT-02 `input_fee_ppk` charged by the mint, so the swap returns
   `net_fee_sats = 2 * order.fee - nut02_swap_input_fee`).
   - **Crash-retry recovery:** if a retry already has a `cashu_fee_swap_claims`
     row and the mint rejects the inputs as `SPENT`, query NUT-03/NUT-09
     deterministic restore for the recorded counter range: if outputs were issued
     for that claim, import the proofs into the wallet and proceed to step 4
     (recording the liability **exactly once**, never falling through to §5.2
     abandonment). Only when no outputs exist for the pre-swap claim (e.g.
     post-`locktime` seller reclaim before our swap landed) does §5.2 apply.
4. In one SQLite transaction:
   - stamp `orders.cashu_fee_redeemed_at = now`;
   - insert a ledger row recording `order_id`, `mint_url`,
     `gross_fee = net_fee_sats` (actual proceeds returned by the swap after any
     NUT-02 input fee), `dev_fee_owed = util::get_dev_fee(gross_fee)`, and
     `operator_share = gross_fee - dev_fee_owed`.
5. If the mint is temporarily unreachable, leave `cashu_fee_redeemed_at IS NULL`
   and back off for that mint. A failed redeem **never** rolls back `Success` or
   `CompletedByAdmin`.

### 5.2 Best-effort collection on post-`locktime` `AdminSettle` (Decision 6)
When a solver closes an expired dispute via `AdminSettle` after
`cashu_escrow_locktime` (`CompletedByAdmin`), human resolution may have outlived
`fee_locktime_margin_hours` (`24h`), allowing the seller to have already
reclaimed the `1A` fee token via `refund = [P_S]`.

- If the swap fails because the mint reports the fee proofs are already `SPENT`
  (or the `1A` locktime has passed and the swap is rejected as spent), the job
  logs a `warn!`, stamps `cashu_fee_redeem_abandoned_at = now` (so it stops
  retrying forever), and records zero collected revenue / zero dev-fee
  liability for that order.
- This never blocks `CompletedByAdmin` or user ratings.

### 5.3 Known `F1` risk (proposed for acceptance in `#1176`)

If a mint stays down across the entire `fee_locktime_margin_hours` window after
`escrow_locktime`, the seller can reclaim the fee unilaterally. This risk is
bounded strictly to Mostro's own fee revenue and never affects user escrow
funds.

---

## 6. Dev-fee accounting & NUT-05 Melt pipeline (`D1`)

In Lightning mode, Mostro pays `dev_fee` directly over Lightning. In Cashu mode
there is no LND node, so dev fees are paid from each mint's accumulated ecash
balance via **NUT-05 Melt** to the configured dev-fee Lightning address.

### 6.1 Configuration keys (`[cashu]` in `settings.toml` / `settings.tpl.toml`)

```toml
[cashu]
# Path to the independent NUT-13 seed for the Cashu revenue store (0600).
# revenue_seed_path = "~/.mostro/cashu_revenue.seed"
# Minimum accumulated dev-fee sats on a mint before triggering a NUT-05 Melt.
# Effective threshold is max(dev_fee_melt_threshold_sats, mint_min_melt).
# dev_fee_melt_threshold_sats = 1000
# Maximum acceptable NUT-05 melt fee percentage (basis points or %) before
# deferring a melt on a high-fee route.
# max_melt_fee_pct = 5.0
```

### 6.2 Threshold & scheduling
A cashu-gated scheduler job runs periodically over mints with unpaid dev-fee
ledger rows (`dev_fee_batch_id IS NULL`):

1. Compute `pending_dev_fee_sats` for the mint and query/cache the mint's
   NUT-05 minimum melt amount (`mint_min_melt`).
2. Skip the mint unless
   `pending_dev_fee_sats >= max(dev_fee_melt_threshold_sats, mint_min_melt)`.
3. Enforce **bounded concurrency** across mints and **per-mint exponential
   backoff** after transient LNURL / mint / melt failures.

### 6.3 Melt-fee policy
NUT-05 Melts require a Lightning routing fee reserve (`fee_reserve`) on top of
the invoice amount:

- **Operator absorbs melt & NUT-02 input fees:** the dev-fee LN invoice is
  requested for the exact `pending_dev_fee_sats` owed, and both the NUT-05
  `fee_reserve` and any NUT-02 `input_fee_ppk` on the selected melt inputs
  (`total_melt_cost = amount_sats + fee_reserve + nut02_input_fee`) are funded
  from the **operator's available balance on that same mint** (never deducted
  from the dev-fee amount). Any unspent routing-fee change returned by the mint
  (NUT-08 blank outputs) is credited back to the operator balance.
- **Fee guard:** if `fee_reserve + nut02_input_fee` exceeds `max_melt_fee_pct` of
  the batch amount (or if the operator's available balance on that mint cannot
  cover `fee_reserve + nut02_input_fee`), defer the melt, log a `warn!`, and
  retry on the next backoff tick.

### 6.4 Order ↔ Melt-batch reconciliation in SQLite
To guarantee crash-safety and prevent double-paying dev fees across restarts:

1. **Before** requesting/paying the melt, atomically create a
   `cashu_dev_fee_batches` row (`id`, `mint_url`, `amount_sats`, `melt_quote_id`,
   `invoice`, `status = 'pending'`, `fee_paid_sats`, `created_at`, `paid_at`)
   and bind the selected ledger rows with `dev_fee_batch_id = batch.id`.
2. Request a BOLT11 invoice from the dev-fee LN address for `amount_sats`, create
   the NUT-05 Melt quote, persist `melt_quote_id` + `invoice`, and execute the
   melt.
3. On `PAID`, mark `status = 'paid'`, `paid_at = now`, and record actual
   `fee_paid_sats` (after NUT-08 change).
4. On crash or timeout while `status = 'pending'`, the next tick reconciles open
   batches before creating any new batch:
   - **`melt_quote_id IS NULL`** (daemon crashed after binding rows in step 1 but
     before persisting a quote in step 2 — nothing was sent to the mint) → mark
     batch `failed` and clear `dev_fee_batch_id` on its ledger rows so they are
     immediately eligible again;
   - **otherwise query the mint's NUT-05 quote state** (`melt_quote_id`):
     - `PAID` → finalize batch as `paid` (no double payment);
     - `UNPAID` **and quote `expiry` has passed** (or the mint explicitly reports
       the quote expired/failed so a delayed in-flight melt request can no longer
       execute against it) → mark batch `failed` and clear `dev_fee_batch_id` on
       its ledger rows so they are eligible for a future batch;
     - `PENDING`, or `UNPAID` **before** quote `expiry` (a timed-out HTTP melt
       request may still arrive at the mint while the quote is live) → retain the
       batch in flight and re-check next tick.

---

## 7. Operator withdrawal (Admin RPC)

Operators withdraw their earned fees per mint via the existing Admin gRPC
service (`src/rpc/`). The withdrawal and reclaim RPCs move funds, and
`WithdrawCashuRevenueToken` returns a **bearer** token that anyone holding it
can spend, so they are guarded more strictly than the existing admin RPCs
(see §7.1):

1. **`GetCashuRevenueBalances`:** lists per-mint balances broken down into:
   - `total_sats` (all unspent proofs in that mint's revenue wallet),
   - `dev_fee_reserved_sats` (sum of unpaid `dev_fee_owed` + in-flight melt
     reserves on that mint),
   - `operator_available_sats` (`total_sats - dev_fee_reserved_sats`),
   - pending token withdrawals (`withdrawal_id`, amount, time; never the
     token), so an operator whose withdrawal response was lost can find the
     `withdrawal_id` to reclaim.
2. **`WithdrawCashuRevenueToken { mint_url, amount_sats }`:** checks
   `amount_sats <= operator_available_sats`, prepares a bearer Cashu token from
   that mint's CDK wallet, records a withdrawal audit row, and returns the
   encoded token together with the row's `withdrawal_id`.
3. **`WithdrawCashuRevenueMelt { mint_url, bolt11 }`:** validates that
   `invoice_amount + fee_reserve + nut02_input_fee <= operator_available_sats`,
   executes a NUT-05 Melt to the operator's Lightning invoice, records the
   withdrawal audit row and actual fees paid (`routing + nut02_input_fee`), and
   returns the payment preimage / status.
4. **`ReclaimCashuRevenueWithdrawal { withdrawal_id }`:** operator-initiated
   recovery of a token withdrawal whose token never reached the operator;
   swaps the still-unspent proofs back into the revenue wallet at the mint
   (§7.1).

**Invariant:** operator withdrawals MUST **never** spend proofs reserved for
unpaid `dev_fee` liabilities.

**Check and reserve in one step.** Both withdrawal RPCs and the `D1` melt job
take a per-mint lock (or a single SQLite transaction serialized per mint), and
inside it check the balance and record the reservation (the withdrawal row in
state `reserved`, or the melt batch) before any proof is spent. Without this,
two concurrent withdrawals of 50 and 40 sats could each pass against 70 sats
available and together spend into the dev-fee reserve; a withdrawal could race
a melt the same way. A withdrawal that fails releases its reservation.

### 7.1 Access control and token handling

Today `require_auth` in `src/rpc/service.rs` is a no-op when `[rpc].auth_token`
is unset, and only `SetMaintenanceMode`, `RevokeReputationImports` and
`RebindReputationExport` also call `require_loopback`. A withdrawal must not
inherit that bind-address-only model, because a forwarder (SSH tunnel, sidecar,
reverse proxy) presents its connection as a loopback peer:

1. **`WithdrawCashuRevenueToken`, `WithdrawCashuRevenueMelt` and
   `ReclaimCashuRevenueWithdrawal` call `require_loopback` and a mandatory
   bearer-token check, and MUST be refused when `[rpc].auth_token` is not
   configured.** Reusing `require_auth` as it exists today is not enough: it
   returns `Ok(())` when no token is configured. The implementation adds a
   mandatory variant (for example `require_auth_mandatory`) that refuses when
   `auth_token` is `None`, before comparing the presented token. The refusal
   returns `permission_denied` and names the missing setting, so the operator
   knows to configure a token rather than widen the bind address.
2. **`GetCashuRevenueBalances`** moves no funds but discloses the node's
   revenue, so it follows the same rule as the withdrawal RPCs:
   `require_loopback` plus the mandatory token check, refused when
   `[rpc].auth_token` is not configured. One rule for every revenue RPC is
   simpler to implement and to audit, and a forwarder on loopback cannot read
   the revenue without the token.
3. **The exported token is never persisted or logged.** It MUST NOT appear in
   `tracing` events or spans, error messages, or the withdrawal audit row. The
   audit row records only the mint, the amount, the fees paid, the time and the
   outcome (and, for a melt, the payment hash).
4. **Lost responses are recovered by the operator, never automatically.**
   After `WithdrawCashuRevenueToken` the CDK wallet keeps the sent proofs as a
   pending send, and the audit row keeps its `withdrawal_id`. The daemon MUST
   NOT reclaim those proofs on its own: the operator may have received the
   token and not yet redeemed it, and an automatic reclaim would invalidate a
   legitimate withdrawal. If the operator never received the token, they call
   **`ReclaimCashuRevenueWithdrawal { withdrawal_id }`**, which checks the
   pending proofs with NUT-07 `check_state` and, while they are still
   `UNSPENT`, **swaps them at the mint** into fresh proofs of the revenue
   wallet. The swap is what revokes the exported token; marking the proofs
   unspent locally without a swap is forbidden, because the token would stay
   spendable by anyone who saw it. If the proofs are already `SPENT`, the
   reclaim is refused and the audit row records the withdrawal as redeemed.
   No copy of the token is kept for this purpose.
   **The reclaim swap is crash-safe**, with the same pattern as the fee swap
   (§5.1): before calling the mint, the daemon persists the NUT-13 output
   counter range assigned to this reclaim. On retry, if the pending proofs are
   `SPENT`, it first runs NUT-09 restore for that range: outputs found mean the
   daemon's own reclaim succeeded, so the proofs are imported and the row is
   marked reclaimed. Only when no outputs exist for the range is the
   withdrawal recorded as redeemed by the operator.
5. **Every network hop that carries these RPCs is encrypted.** The gRPC
   listener serves plaintext and relies on loopback. If the operator reaches it
   through a forwarder, the hop between the operator and the forwarder carries
   the bearer `auth_token` and, for `WithdrawCashuRevenueToken`, the exported
   token; it MUST be an authenticated, encrypted channel (an SSH tunnel or a
   TLS-terminating proxy), never plaintext across a network. The operator guide
   and `settings.tpl.toml` say so next to `[rpc].auth_token`.

---

## 8. PR breakdown & issues table

Each PR is off-by-default (cashu-gated) and leaves Lightning behaviour
untouched:

| ID | Title | Depends on | Parallel with | Conflict surface | Risk |
|----|-------|-----------|---------------|------------------|------|
| **RS-1** | Independent NUT-13 seed (`0600`), lazy per-mint CDK wallet registry, revenue ledger & batch migrations | CF-1, CF-2, `#1136` | Track B/C/D | `src/cashu/revenue.rs` (new), `config/*`, `migrations/`, `settings.tpl.toml` | Medium (custody of own fees) |
| **RS-2** | Wire `F1` pending-redeem job into `CashuRevenueStore` + post-`locktime` best-effort abandonment | RS-1, `#832`, `TB-2`, `TD-3` | RS-4 (if RPC stubbed) | `scheduler.rs`, `db.rs`, `src/cashu/revenue.rs` | Medium |
| **RS-3** | `D1` dev-fee NUT-05 Melt scheduler job + order↔batch reconciliation + melt-fee policy | RS-1, RS-2 | RS-4 | `scheduler.rs`, `src/cashu/revenue.rs`, `db.rs` | Medium-High (outbound melts) |
| **RS-4** | Operator Admin RPC (`GetCashuRevenueBalances`, `WithdrawCashuRevenueToken`, `WithdrawCashuRevenueMelt`, `ReclaimCashuRevenueWithdrawal`) | RS-1 | RS-2, RS-3 | `src/rpc/*`, `src/cashu/revenue.rs` | Medium |

---

## 9. Definition of Done

1. Revenue proofs are derived from an **independent NUT-13 seed** stored with
   `0600` permissions (never derived from Mostro's Nostr `nsec`), and the
   backup/restore procedure is documented and tested against the CF-3 mint.
2. From the order flow, per-mint CDK wallets are created **lazily** on `Success`
   / `CompletedByAdmin` — never at boot or on `NewOrder` / `AddCashuEscrow` —
   while `D1` melts, Admin RPC balance/withdrawal operations, and recovery may
   open an already-registered mint's wallet on demand after a restart.
3. `mint_urls = []` with `mostro.fee > 0` is permitted and logs a startup
   `warn!` explicitly explaining both **fee evasion on seller-operated mints**
   and **dust**.
4. A completed trade (`Success` or `CompletedByAdmin`) redeems its `1A` fee
   token into the mint's revenue wallet, stamps `cashu_fee_redeemed_at`, and
   records `operator_share` + `dev_fee_owed`; a post-`locktime` `AdminSettle`
   whose fee was already reclaimed by the seller is abandoned cleanly with a
   `warn!` and never blocks completion or ratings.
5. Once accumulated `dev_fee_owed` on a mint reaches
   `max(dev_fee_melt_threshold_sats, mint_min_melt)`, the `D1` job executes a
   NUT-05 Melt with bounded concurrency and per-mint exponential backoff,
   reconciles exact order↔batch rows across crashes/restarts (never
   double-paying), and funds routing fees from the operator's share.
6. Operator Admin RPC can query balances and withdraw `operator_available_sats`
   as a Cashu token or via NUT-05 Melt, and rejects any withdrawal that would
   encroach on `dev_fee_reserved_sats`, with the balance check and reservation
   done atomically per mint. The balance, withdrawal and reclaim RPCs are
   refused from non-loopback peers and whenever `[rpc].auth_token` is unset,
   the exported token never appears in logs or the audit row, and an
   unredeemed token is reclaimed only by the operator, with a swap at the mint
   (§7.1).
7. With `[cashu].enabled = false`, behaviour is identical to `main`; existing
   tests pass unmodified. `cargo fmt --check`, `clippy -D warnings`, `cargo
   test`, and mint-backed integration tests are green.

---

## 10. Cross-track obligations satisfied

| Obligation | Defined in | Satisfied here |
|------------|-----------|----------------|
| Deferred `F1` fee collection on `Success`/`CompletedByAdmin` | Track A §4A, Decision 1 | **Executed** (RS-2) |
| Best-effort fee collection on post-`locktime` `AdminSettle` | Track D §4B(5), Decision 6 | **Executed** (RS-2) |
| Dev-fee payout (`D1`) without LND | Decision 1 | **Executed** (RS-3) |
| Open-mint (`mint_urls = []`) fee-evasion & dust warnings + lazy wallet DoS protection | Track A §4A, Decision 1 | **Executed** (RS-1, RS-2, RS-3) |
| Prerequisite to lift the `#1111` entry gate (`unsafe_allow_incomplete_trades`) | Fundamentals §6, Decision 2 (`2B`) | **Satisfied** once RS-1..RS-4 merge and pass E2E |
