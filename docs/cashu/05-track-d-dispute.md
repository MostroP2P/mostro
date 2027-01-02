# Cashu Escrow — Track D: Dispute Resolution (`P_M` signs)

**Status:** Draft for review · **Target:** `main` (**uses `mostro-core 0.17.5`** —
no new `Action` required for disputes or post-`locktime` closure) ·
**Depends on:** Fundamentals **CF-1, CF-2, CF-5** + **Track A** (`#831`
`cashu_restore.rs` before `TD-3`) + **Track B** (`TB-1` `cashu_escrow_locktime`
& margin, `TB-2` watcher) + **Track C TC-1** (`refund_cashu_fee`, for `TD-3`) ·
**Feature flag:** `[cashu].enabled`

> **Pending approval.** This spec follows Decisions 1, 3 (`3A`, `SettledByAdmin`
> non-terminal in Cashu mode) and 6 (post-`locktime` administrative close
> without a signature) of `#1176`, which are proposals pending maintainer
> approval, not closed decisions. It will be revised if a proposal is rejected
> or amended. Decisions 3 and 6 are flagged there as needing explicit
> maintainer sign-off before implementation.

Track D is the **only** track where Mostro's arbitrator key `P_M` produces a
signature over the **escrow**. When a locked Cashu trade cannot be resolved
cooperatively, a solver decides the outcome and Mostro hands the **winner** its
`P_M` signature so the winner can complete a 2-of-3 swap and take the funds.
This closes the trust model: the 2-of-3 exists precisely so that a single honest
arbitrator can break a buyer↔seller deadlock without ever holding the funds.

This document assumes Fundamentals and Track A are merged. It only adds behaviour
*inside the Cashu branch*; the Lightning path is never changed.

---

## 1. Goal and scope

### Goal
Resolve a disputed locked Cashu trade by arbitrator signature:
1. A party opens a `Dispute`; a solver takes it (`AdminTakeDispute`).
2. The solver rules for one side:
   - **`AdminSettle`** (buyer wins) → Mostro signs with `P_M` and delivers the
     signature to the **buyer**, who redeems with `P_M + P_B`.
   - **`AdminCancel`** (seller wins) → Mostro signs with `P_M` and delivers the
     signature to the **seller**, who reclaims with `P_M + P_S`, and Mostro
     **refunds the seller the fee** (Track A §4A, via Track C's helper).
3. Mostro advances the order to its terminal dispute state **only when the
   outcome is enforceable** (§4B) and makes the outcome auditable.

### In scope
- `sign_with_pm` — the `P_M` signing primitive (NUT-11 P2PK) in `CashuClient`
  (shared with TA-1f's fee redeem and Track C's fee refund; whichever lands
  first carries it).
- The Cashu branches of `dispute_action`, `admin_take_dispute_action`,
  `admin_settle_action`, `admin_cancel_action`, delivering `CashuPmSignature`.
- Unblocking `Dispute`, `AdminTakeDispute`, `AdminSettle`, `AdminCancel`,
  `AdminAddSolver` in `dispatch_cashu`.
- The **near-locktime guard** (§4B): solver alert on take reporting the real
  `cashu_escrow_locktime`, a hard pre-sign check on settle, and finalisation
  only on an observed spend before `locktime`.
- **Decision 3 (`3A`):** treating `SettledByAdmin` as **non-terminal** in Cashu
  mode by unifying the three terminal-status definitions across the daemon
  (§5D).
- **Decision 6:** the two-threshold **locktime guardian** (`POSTLOCK`, §4C) —
  pre-`locktime` buyer auto-dispute for `FiatSent`/`SettledHoldInvoice` and
  at-`locktime` `Active → Canceled` — plus **post-`locktime` signatureless
  administrative closure** in `TD-3` (§4B(5)).
- The **fee refund** on a seller-wins resolution (Track A §4A) through
  `refund_cashu_fee` (Track C §4).

### Out of scope (other tracks)
- Happy-path **release** → Track B. **Cooperative cancel** → Track C.
- Bond-related admin flows — bonds are mutually exclusive with Cashu (CF-1 §4.5),
  so `AddBondInvoice` stays permanently `InvalidAction`.

---

## 2. Where Track D sits — flow and state transitions

```mermaid
sequenceDiagram
    participant P as Party (buyer or seller)
    participant M as Mostro (cashu mode)
    participant Solver as Solver
    participant W as Winner
    participant Mint as Cashu Mint

    Note over P,M: Escrow locked (Track A); trade stalled
    P->>M: Dispute
    Solver->>M: AdminTakeDispute
    Note over M,Solver: solver alerted + deadline shown if remaining locktime < margin (§4B)
    Solver->>M: AdminSettle (buyer wins) | AdminCancel (seller wins)
    M->>Mint: check_state(escrow proof Ys)  [hard guard: must be UNSPENT]
    M->>M: sign_with_pm(escrow proofs)
    M->>W: CashuPmSignature { per-proof {secret, signature} }
    W->>Mint: SwapRequest {2-of-3 proofs, P_M sig + own sig, own outputs}
    Mint-->>W: funds to the winner
    M->>Mint: check_state  [release watcher, Track B §5C]
    Mint-->>M: SPENT before locktime -> CompletedByAdmin
    Note over M: if seller wins, refund_cashu_fee (Track C §4)
```

**State transitions Track D performs:** `Dispute` opens the dispute
(`Active/FiatSent/SettledHoldInvoice → Dispute`). `AdminSettle` drives
`Dispute → SettledByAdmin` (signature delivered to the buyer) and the Track B
release watcher drives `SettledByAdmin → CompletedByAdmin` once the escrow is
observed spent before the locktime — the exact Lightning sequence
(`admin_settle` settles, the payout completes). `AdminCancel` drives
`Dispute → CanceledByAdmin` directly: the seller can always reclaim (with `P_M`
before the locktime, alone after it), so nothing remains to observe. In every
case there is **no hold-invoice settle/cancel** — Mostro emits a signature
instead.

---

## 3. What Track D consumes from Fundamentals + Track A

| Needs | From | Exact item |
|-------|------|------------|
| Mode gate | CF-1 | `Settings::is_cashu_enabled()` |
| Locked escrow row & locktime | Track A / TB-1 | `Order.{cashu_escrow_token, cashu_escrow_locktime}` populated (with `NULL` backfill/fallback parsing `cashu_escrow_token`) |
| Settlement & auto-dispute margins | Track B TB-1 / POSTLOCK | `escrow_settlement_margin_days` (default 3) and optional `escrow_auto_dispute_margin_hours` (default `(settlement_margin_days * 24) / 2` = `36`, §4C) |
| `P_M` signing | CF-2 surface (TA-1f / TD-1) | `CashuClient::sign_with_pm(token \| proofs) -> Vec<CashuProofSignature>` |
| Proof state at the mint | CF-2 | `CashuClient::check_state(ys)` (NUT-07) — the pre-sign guard, pre-auto-dispute check, and watcher source of truth |
| Release watcher | Track B TB-2 | `SettledHoldInvoice → Success` job, extended to `SettledByAdmin → CompletedByAdmin` |
| Winner pubkey | existing | `order.get_buyer_pubkey()` / `get_seller_pubkey()` |
| Fee refund (seller wins) | Track C TC-1 | `refund_cashu_fee(order)` — the single-shot contract of Track C §4.3 |
| Restore module | Track A TA-3 (`#831`) | `src/cashu_restore.rs` (updated alongside the unified terminal-status helper in `TD-3`, §5D) |
| Solver management | existing | `admin_add_solver`, `admin_take_dispute` |
| Dispatch seam | CF-5 | `Dispute`/`AdminTakeDispute`/`AdminSettle`/`AdminCancel`/`AdminAddSolver` arms |

Protocol (already on `main`, `mostro-core 0.17.5`, frozen):
- `Action::CashuPmSignature` (Mostro → winner) carrying
  `Payload::CashuSignatures(Vec<CashuProofSignature>)`, where
  `CashuProofSignature = { secret, signature }` — **one entry per escrow proof**.
- `Action::{Dispute, AdminTakeDispute, AdminSettle, AdminCancel, AdminAddSolver}`
  and the dispute payloads.
- `CantDoReason::CashuEscrowNotLocked` (settle/cancel a never-locked escrow),
  `NotAllowedByStatus` (escrow already spent at the mint, §4B), plus the
  dispute-status reasons.

**No new protocol variant is required** — the `CashuPmSignature` /
`CashuSignatures` surface was landed in the 0.13.0 baseline exactly for this
track. The only new **daemon-side** capability is `sign_with_pm` in `CashuClient`
(if TA-1f has not already landed it).

---

## 4. `sign_with_pm` — the arbitrator signing primitive (CF-2 surface)

The one place the daemon uses its `P_M` key on **escrow** funds:

```rust
/// Produce Mostro's NUT-11 P2PK signature over every proof of the escrow
/// token, so the dispute winner can assemble a 2-of-3 SwapRequest
/// (P_M + winner). Returns one {secret, signature} per proof.
fn sign_with_pm(token: &Token, p_m_secret: &SecretKey)
    -> Result<Vec<CashuProofSignature>, Error>;
```

- It signs the escrow token's proofs only when a solver has ruled — never on
  the happy path, never unilaterally. The non-custodial guarantee holds:
  Mostro's one signature is worthless without the winner's second signature.
- The same primitive signs the **fee** token for TA-1f's redeem and Track C's
  refund; those are Mostro's own revenue, not escrow, and are out of this
  track's scope.
- The signature is delivered to the winner in `CashuPmSignature`; the winner (not
  Mostro) chooses the swap outputs and submits to the mint.

---

## 4B. Near-locktime — making the §4B obligation enforceable

Track A §4B: a `P_M` signature delivered after the seller has reclaimed via the
refund path is worthless. A log line and a priority flag do not prevent Mostro
from finalising a dispute and handing the buyer an unusable signature, so Track
D enforces the window at the three points it controls:

1. **Resolution SLA vs. auto-dispute budget:**
   - For **manual disputes** opened right after `FiatSent`, the `FiatSent` guard
     guarantees at least `escrow_settlement_margin_days` (default 3 days = 72h,
     Track B TB-1) remained when fiat moved.
   - For **auto-disputes** triggered by the Decision 6 pre-`locktime` guardian
     (§4C), the solver's real remaining budget is
     **`escrow_auto_dispute_margin_hours`** (`36h` with the 3-day default —
     *not* `escrow_settlement_margin_days`).
   - In both cases `remaining = cashu_escrow_locktime.saturating_sub(now)`
     (unsigned, saturating — same arithmetic as Track B §4).
2. **On `AdminTakeDispute`** — alert, with the real hard deadline. Read
   `order.cashu_escrow_locktime` (falling back to parsing `cashu_escrow_token`
   if `NULL`). Always report the **real `cashu_escrow_locktime`** (and the
   remaining time until it) as the hard deadline in the solver's
   `AdminTookDispute` notification and log, and priority-flag the dispute
   whenever `remaining < escrow_settlement_margin_days * 86_400`.
3. **On `AdminSettle` (buyer wins, before `locktime`: `now < cashu_escrow_locktime`)**
   — hard pre-sign guard, then finalise only on an observed spend:
   - `check_state` the escrow proofs **before** `sign_with_pm`. Any proof
     `SPENT` ⇒ **refuse** with `CantDo(NotAllowedByStatus)`, log at `error`
     with the mint answer, and notify the solver: the escrow has already moved
     before `locktime` (a buyer redeem the watcher has not seen yet). No
     signature is produced; the order does **not** change status; wait one
     watcher tick so the watcher closes `Dispute → Success` on its own evidence
     (§5D).
   - `UNSPENT` ⇒ compute `sign_with_pm`, **first commit** the conditional status
     CAS `Dispute → SettledByAdmin` (`UPDATE … WHERE status = Dispute`), publish
     the order event, and **only after the CAS succeeds** enqueue
     `CashuPmSignature` to the buyer. **`CompletedByAdmin` is reached only by
     the release watcher** (Track B §5C) on `SPENT` observed before the
     locktime — never by the settle handler itself. A buyer who cannot use the
     signature therefore leaves the order in `SettledByAdmin`, visible to the
     solver, rather than in a terminal state that claims the buyer was paid.
   - **Re-delivery (before `locktime`).** A repeated `AdminSettle` on a
     `SettledByAdmin` order while `now < cashu_escrow_locktime` re-signs
     (deterministic over the stored token) and re-sends the `CashuPmSignature`
     instead of being rejected — the recovery for a lost DM or a crash between
     the CAS and message enqueue.
4. **On `AdminCancel` (seller wins, before `locktime`: `now < cashu_escrow_locktime`)**
   — run `check_state` first: `SPENT` before the locktime means the buyer
   already redeemed (the seller released P2P during the dispute) — refuse with
   `CantDo(NotAllowedByStatus)` and let the watcher close it as `Success`. If
   `UNSPENT`, compute `sign_with_pm`, **first commit** the conditional status CAS
   `Dispute → CanceledByAdmin` (`UPDATE … WHERE status = Dispute`), publish the
   order event, and **only after the CAS succeeds** enqueue `CashuPmSignature`
   to the seller and call `refund_cashu_fee`. Committing `CanceledByAdmin`
   *before* delivering `P_M` guarantees the seller can never redeem while the
   order is still in `Dispute` (which the watcher would otherwise misclassify as
   `Dispute → Success`). A repeated `AdminCancel` on a `CanceledByAdmin` order
   before `locktime` re-delivers `CashuPmSignature` idempotently (and
   `refund_cashu_fee`'s single-shot claim is a no-op if already claimed).
5. **Post-`locktime` signatureless administrative closure (`now >= cashu_escrow_locktime`,
   Decision 6 — TD-3):**
   Once `now >= cashu_escrow_locktime`, a `P_M` signature cannot prevent a seller
   reclaim and the release watcher refuses to auto-finalise `SPENT` proofs
   because NUT-07 cannot distinguish a late buyer redeem from a seller reclaim.
   To prevent orders from staying non-terminal forever (and without adding a new
   `Action` to `mostro-core`), **`AdminSettle`** and **`AdminCancel`** are both
   accepted from **`Dispute` or `SettledByAdmin`** as a **signatureless
   administrative closure**, subject to **three mandatory rules**:
   1. **`AdminSettle` with `SPENT` proofs and `now >= cashu_escrow_locktime` →
      `CompletedByAdmin`:** explicit, documented administrative exception to the
      "never on someone's word" rule. Because NUT-07 cannot distinguish a late
      buyer redeem from a seller reclaim after `locktime`, the solver confirms
      off-band that the buyer received the funds and closes the order to
      `CompletedByAdmin` (and enables ratings) without producing a new
      signature. (If proofs are still `UNSPENT` at `now >= locktime`, signing
      remains the buyer's only chance: sign and deliver with an explicit race
      warning — "swap immediately, the seller's refund path is open" — and
      leave in `SettledByAdmin`.)
   2. **Best-effort fee collection on post-`locktime` `AdminSettle`:** human
      dispute resolution may outlive `fee_locktime_margin_hours` (`24h` after
      `escrow_locktime`), by which point the seller can have reclaimed the `1A`
      fee token. Attempting to redeem the fee (`F1`) is therefore
      **best-effort**: if the mint rejects the swap because the seller already
      reclaimed the fee, log at `warn!` and do **not** block `CompletedByAdmin`
      or ratings.
   3. **`AdminCancel` race guard on `UNSPENT` proofs:** the 2-of-3 spend path
      (`P_B + P_M` or `P_B + P_S`) stays valid at the mint even after
      `locktime`. `AdminCancel` MUST **re-run `check_state` immediately before
      the CAS** to `CanceledByAdmin`:
      - If the proofs entered `AdminCancel` as `UNSPENT` and flipped to `SPENT`
        or `PENDING` before the CAS, **abort and reject** with
        `CantDo(NotAllowedByStatus)` so the solver can verify who actually spent
        them (NUT-07 does not distinguish buyer redeem from seller reclaim).
      - If they remain `UNSPENT` — or were already `SPENT` on entry and the
        solver confirmed a seller reclaim — advance to `CanceledByAdmin`
        (conditional `UPDATE WHERE status IN ('dispute', 'settled-by-admin')`),
        skip the useless `P_M` signature when already `SPENT`, and call
        `refund_cashu_fee`.
      - **Accepted residual risk.** An external Chaumian mint offers no atomic
        lock shared with SQLite and no spender attribution, so the buyer can
        still spend in the gap between the last `check_state` and the CAS; the
        re-check narrows that gap but does not close it. The damage is
        bounded: in the worst case the order records `CanceledByAdmin` and
        Mostro refunds its **own** fee to the seller after the buyer redeemed.
        No user escrow funds move on Mostro's decision, because the escrow is
        spent by whoever holds two keys, not by the status row. This risk is
        part of the post-`locktime` administrative close (Decision 6), which is
        a proposal pending maintainer approval in `#1176`.

---

## 4C. Two-threshold locktime guardian (`POSTLOCK`, Decision 6)

Symmetric to Lightning's `enforce_escrow_deadline_pass`, a cashu-gated
scheduler job watches `orders.cashu_escrow_locktime` (with lazy backfill/fallback
parsing `cashu_escrow_token` if `NULL`) using **two thresholds**:

- **New optional config key `[cashu].escrow_auto_dispute_margin_hours`:**
  - Dynamic default when omitted: `(escrow_settlement_margin_days * 24) / 2`
    (**`36` hours** with the 3-day default).
  - Startup validation in `validate_cashu_settings`:
    `1 <= escrow_auto_dispute_margin_hours < escrow_settlement_margin_days * 24`
    (`>= 1h` guarantees solver time while the seller's refund path is still
    closed; `< escrow_settlement_margin_days * 24` guarantees an auto-dispute
    never fires immediately after a valid `FiatSent`).

1. **Threshold 1 — Pre-`locktime`
   (`now >= cashu_escrow_locktime - escrow_auto_dispute_margin_hours * 3600`):**
   - **`FiatSent` and `SettledHoldInvoice` → buyer-initiated auto-`Dispute`:**
     mirrors `enforce_escrow_deadline_pass` — creates or reopens the `disputes`
     row with `DisputeStatus::Initiated`, runs `setup_dispute(true)`, sends
     `Action::DisputeInitiatedByYou` to the buyer and
     `Action::DisputeInitiatedByPeer` to the seller with
     `Payload::Dispute(dispute.id, None)`, and calls
     `publish_dispute_event(..., true)`. This moves the trade into arbitration
     while `P_M` can still protect the buyer before the seller's refund opens.
   - **Pre-check on `SettledHoldInvoice`:** before opening an auto-dispute on a
     `SettledHoldInvoice` order, the guardian calls `check_state` at the mint.
     If all proofs are already `SPENT` and `now < cashu_escrow_locktime`, it
     **skips** the auto-dispute and lets the release watcher close the order as
     `Success` (avoids spurious disputes when the buyer redeemed between ticks).
2. **Threshold 2 — At or after `locktime` (`now >= cashu_escrow_locktime`):**
   - **`Active` expired → automatic close to `Status::Canceled`:** conditional
     CAS `WHERE status = 'active'`, NIP-33 `canceled`, and
     `notify_users_canceled_order` with `Action::Canceled` — identical to
     Lightning (`Status::Expired` stays reserved for never-taken `Pending`
     orders). Before `locktime` an `Active` order cannot be closed because the
     seller cannot yet reclaim the escrow alone. The seller reclaims the `1A`
     fee token unilaterally once its actual `fee_locktime` passes via
     `refund = [P_S]` (no dependency on `TC-1`).
   - **`Dispute` and `SettledByAdmin` expired → no daemon DMs:** consistent
     with Lightning and Decision 4, the daemon sends **no** protocol DMs.
     Solvers already see these orders via NIP-33 and Admin RPC
     (`AdminTakeDispute` / `AdminOrderInfo`), and the guardian emits only an
     in-memory rate-limited `warn!` per `order.id`. Closing them is handled by
     the solver via §4B(5).

---

## 5. Handlers — the Cashu branches

### 5A · `dispute_action` (Cashu branch)
Same identity rules as today. Status rule: today `dispute_action` admits only
`Active`/`FiatSent`; in Cashu mode it **also admits `SettledHoldInvoice`** —
the state Track B leaves an order in when the seller sent `Release` but the
buyer never received a usable signature (Track B §5C). Without this the buyer
has no recourse. In Cashu mode: advance to `Dispute`, no LND. Once an order is
in `Dispute`, only the watcher (observed spend) or a solver closes it: Track B
§5B refuses `Release` from `Dispute` in Cashu mode, so a seller cannot close a
dispute, including a guardian-opened one, without the buyer being able to
redeem.

### 5B · `admin_take_dispute_action` (Cashu branch)
Assign the solver as today; additionally apply §4B(2): compute the remaining
locktime and, when below the margin, include the deadline in the solver's
notification and log, and priority-flag the dispute.

### 5C · `admin_settle_action` (buyer wins) / `admin_cancel_action` (seller wins)
In Cashu mode, replace the hold-invoice settle/cancel with §4B(3)/(4):
- `check_state` → refuse on an inconsistent spend state.
- Compute `sign_with_pm(escrow_token)`.
- **Commit the conditional status `UPDATE` first** (`SettledByAdmin` /
  `CanceledByAdmin`) and publish the order event, so the watcher never observes
  a `P_M`-assisted spend while the row is still in `Dispute`.
- **After the status CAS succeeds**, enqueue `CashuPmSignature` to the winner
  (buyer for settle, seller for cancel), with idempotent re-delivery on repeat
  calls if a crash dropped the outbound message.
- **`admin_cancel` (seller wins) additionally calls `refund_cashu_fee`**
  (Track C §4) **after** its own status CAS succeeded — the helper's claim CAS
  is the backstop against a cooperative cancel landing at the same time (Track
  C §4.3(5)).
- Map a settle/cancel against a never-locked escrow to
  `CantDo(CashuEscrowNotLocked)`.

### 5D · Release watcher extension & Decision 3 (`3A`) terminal-status unification
Extend the Track B §5C watcher's selection to `status IN (SettledHoldInvoice,
Dispute, SettledByAdmin)`; the `SPENT`-before-locktime arm maps
`SettledHoldInvoice → Success`, `Dispute → Success` (Mostro never signed with
`P_M` while the order is still in `Dispute`, so a pre-`locktime` spend proves a
cooperative `P_B + P_S` redeem after the dispute opened), and
`SettledByAdmin → CompletedByAdmin` (sending `Rate` requests in all cases). All
other arms are unchanged.

**`SettledByAdmin` is non-terminal in Cashu mode (Decision `3A`):**
Because `SettledByAdmin` is an intermediate state waiting for the buyer's mint
redeem (symmetric to `SettledHoldInvoice → Success`, without adding new
`mostro-core` statuses), `SettledByAdmin` remains unchanged in Lightning mode
but is **non-terminal** in Cashu mode and enters `ESCROW_HOLDING_STATUSES`
(`src/app/health/cashu_mint.rs`). `TD-3` MUST unify the **three existing
copies** of terminal statuses under a single mode-aware helper so they cannot
diverge again:
1. `src/db.rs::TERMINAL_ORDER_STATUSES` (consumed by
   `find_active_trade_pubkeys`/spam gate, `restore-session`, and
   `src/app/payer/db.rs`),
2. `src/app/bond/db.rs::TERMINAL_ORDER_STATUSES` (independent array for bonds),
3. `src/app/maintenance.rs::terminal_statuses()` (independent copy for
   drain/maintenance),

and also update `src/app/health/cashu_mint.rs`
(`escrow_holding_statuses_cover_every_status`) and `src/cashu_restore.rs`
(introduced by `#831` in Wave 1 before `TD-3`).

### 5E · `dispatch_cashu` unblocks
Replace the `InvalidAction` arms for `Dispute`, `AdminTakeDispute`,
`AdminSettle`, `AdminCancel`, and route `AdminAddSolver` to
`handle_message_action_no_ln` (solver management touches no escrow/LND).

---

## 6. PR breakdown (atomic, backwards-compatible)

### TD-1 · `sign_with_pm` + `CashuClient` surface
Add `sign_with_pm` (NUT-11 P2PK) to `CashuClient`, unit-tested against the CF-3
mint (a `P_M`-signed proof + a winner signature satisfies the 2-of-3; a wrong key
does not; a `P_M` signature alone satisfies a 1-of-1 `P_M` token — the fee
case). Pure library; no daemon wiring. **Folds into TA-1f if TA-1f lands
first** — it is the same primitive; the tests above then live there.
*Depends on CF-2. Conflict surface: `cashu/mod.rs` (additive). Parallel with all.*

### TD-2 · `dispute` + `admin_take_dispute` Cashu branches + solver alert
Cashu branches for opening (incl. from `SettledHoldInvoice`) and taking a
dispute, plus the §4B(2) solver alert reporting the real
`cashu_escrow_locktime` hard deadline. Unblock `Dispute`, `AdminTakeDispute`,
`AdminAddSolver`.
*Depends on CF-5, Track A, Track B TB-1 (`cashu_escrow_locktime` + margin key).
Conflict surface: `dispute.rs`, `admin_take_dispute.rs`, `admin_add_solver.rs`
(if touched), `app.rs`.*

### POSTLOCK · Two-threshold locktime guardian (§4C, Decision 6)
Add optional `[cashu].escrow_auto_dispute_margin_hours` (default
`(escrow_settlement_margin_days * 24) / 2` = `36h`; startup validation
`1 <= hours < settlement_margin_days * 24`) and the cashu-gated scheduler job:
- Pre-`locktime`: auto-open buyer `Dispute` for `FiatSent` and
  `SettledHoldInvoice` (with `check_state` pre-check on `SettledHoldInvoice` to
  skip if already `SPENT` before `locktime`).
- At `locktime`: close `Active → Status::Canceled` (`Action::Canceled`, NIP-33
  `canceled`) and emit in-memory rate-limited `warn!` for expired
  `Dispute`/`SettledByAdmin` (no daemon DMs).
*Depends on TB-1, TB-2, TD-2. Conflict surface: `config/*`, `scheduler.rs`
(additive, cashu-gated), `db.rs`.*

### TD-3 · `admin_settle` / `admin_cancel` + post-`locktime` closure + Decision `3A` + fee refund
The §4B(3)/(4) pre-`locktime` guards, `CashuPmSignature` delivery and
re-delivery, the §4B(5) post-`locktime` signatureless administrative closure
(from `Dispute` or `SettledByAdmin`, with best-effort `F1` fee collection on
`AdminSettle` and pre-CAS `check_state` re-check on `AdminCancel`), the §5D
watcher extension **and unification of the 3 terminal-status copies (`3A`)**
(covering `db.rs`, `bond/db.rs`, `maintenance.rs`, `payer/db.rs`,
`health/cashu_mint.rs`, `cashu_restore.rs`), and the seller-wins call to
`refund_cashu_fee`. Unblock `AdminSettle`, `AdminCancel`. Completes dispute
resolution end-to-end.
*Depends on TD-1, TD-2, `#831` (`cashu_restore.rs`), Track A, Track B TB-2 (the
watcher), **Track C TC-1** (the refund helper + its migration). Conflict
surface: `admin_settle.rs`, `admin_cancel.rs`, `scheduler.rs`, `db.rs`,
`bond/db.rs`, `maintenance.rs`, `payer/db.rs`, `health/cashu_mint.rs`,
`cashu_restore.rs`, `app.rs`.*

---

## 7. Issues table — sequential vs parallel

| ID | Title | Depends on | Parallel with | Conflict surface | Risk |
|----|-------|-----------|---------------|------------------|------|
| **TD-1** | `sign_with_pm` + CF-2 surface | CF-2 | everything (or folded into TA-1f) | `cashu/mod.rs` | Medium (crypto) |
| **TD-2** | `dispute`/`admin_take_dispute` Cashu + real `cashu_escrow_locktime` deadline alert | CF-5, Track A, TB-1 | Track C; TB-2 | `dispute.rs`, `admin_take_dispute.rs`, `app.rs` | Medium |
| **POSTLOCK** | Two-threshold locktime guardian (`escrow_auto_dispute_margin_hours`, auto-`Dispute`, `Active → Canceled`) | TB-1, TB-2, TD-2 | TC-1, `#832` | `config/*`, `scheduler.rs`, `db.rs` | Medium |
| **TD-3** | `admin_settle`/`admin_cancel` + post-`locktime` closure + Decision `3A` (unify 3 terminal lists) + watcher ext. + fee refund | TD-1, TD-2, `#831`, Track A, **TB-2**, **TC-1** | — (last in Track D) | `admin_settle.rs`, `admin_cancel.rs`, `scheduler.rs`, `db.rs`, `bond/db.rs`, `maintenance.rs`, `payer/db.rs`, `health/cashu_mint.rs`, `cashu_restore.rs`, `app.rs` | Medium-High (funds + revenue) |

**Sequencing.** TD-1 (library) can land first and in parallel with everything.
TD-2 needs only the TB-1 `cashu_escrow_locktime` column and margin key.
`POSTLOCK` lands once `TB-2` and `TD-2` are in place. **TD-3 is the integration
point and lands last in Track D:** it needs the signing primitive, the
dispute-open path, `#831`'s `cashu_restore.rs`, Track B's release watcher (to
finalise `SettledByAdmin`) and Track C's `refund_cashu_fee` (to refund on
seller-wins). Track D is therefore parallel with Tracks B/C in *code* (disjoint
handler files) but **not in merge order** — TD-3 follows `#831`, TB-2, and TC-1.

---

## 8. Definition of Done

1. A disputed locked Cashu order can be resolved either way against the CF-3 mint:
   `AdminSettle` delivers a `P_M` signature the **buyer** uses to redeem, and the
   order reaches `CompletedByAdmin` only once the watcher observes the spend
   before `locktime`; `AdminCancel` delivers a `P_M` signature the **seller**
   uses to reclaim and the order reaches `CanceledByAdmin`.
2. Mostro's `P_M` signature over the escrow is produced **only** during dispute
   resolution, is worthless alone (the winner must add its own signature), and
   is delivered via `CashuPmSignature`; a repeated `AdminSettle` before
   `locktime` re-delivers it.
3. A seller-wins resolution refunds `2 * order.fee` to `P_S` through
   `refund_cashu_fee`, single-shot; a cooperative cancel racing the admin cancel
   yields one terminal status and one refund.
4. **Near-locktime & post-`locktime` rules are enforced (§4B, §4C):**
   - `AdminTakeDispute` reports the real `cashu_escrow_locktime` (and remaining
     time) as the hard deadline.
   - Before `locktime`, `AdminSettle` and `AdminCancel` against `SPENT` proofs
     are refused without changing status; `SettledByAdmin` never becomes
     `CompletedByAdmin` automatically without an observed spend before
     `locktime`.
   - Pre-`locktime` guardian auto-opens buyer `Dispute` on `FiatSent` and
     `SettledHoldInvoice` (skipping `SettledHoldInvoice` if `check_state`
     already shows `SPENT` before `locktime`); at `locktime`, `Active` closes to
     `Status::Canceled` (`Action::Canceled`, NIP-33 `canceled`) and expired
     `Dispute`/`SettledByAdmin` emit only a rate-limited `warn!` (no daemon DMs).
   - At or after `locktime`, `AdminSettle` and `AdminCancel` are accepted from
     `Dispute` or `SettledByAdmin` as signatureless administrative closure:
     `AdminSettle` with `SPENT` → `CompletedByAdmin` with best-effort fee
     collection; `AdminCancel` re-runs `check_state` right before the CAS and
     aborts/rejects if proofs flipped from `UNSPENT` to `SPENT`.
5. **Decision `3A`:** `SettledByAdmin` is non-terminal in Cashu mode (and
   unchanged in Lightning mode); all three terminal-status definitions
   (`src/db.rs`, `src/app/bond/db.rs`, `src/app/maintenance.rs`) are unified
   under a single mode-aware helper, and `payer/db.rs`, `health/cashu_mint.rs`,
   and `cashu_restore.rs` agree with it.
6. A settle/cancel against a never-locked escrow returns
   `CashuEscrowNotLocked`. `Dispute` is accepted from `SettledHoldInvoice` in
   Cashu mode and rejected there with Cashu disabled.
7. With Cashu disabled, behaviour is identical to `main`; existing tests pass
   unmodified. `fmt`/`clippy -D warnings`/`test` green.

---

## 9. Cross-track obligations satisfied / raised

| Obligation | Defined in | Track D does |
|------------|-----------|--------------|
| Dispute-near-locktime solver alert (real `cashu_escrow_locktime` hard deadline) | Track A §4B, Decision 6 | **Executed** (TD-2) |
| Late `P_M` signature must not finalise a dispute the winner cannot complete | Track A §4B (made concrete here, §4B) | **Executed** (TD-3: pre-sign `check_state`, finalisation by observed spend before `locktime`) |
| Two-threshold locktime guardian (`escrow_auto_dispute_margin_hours`, auto-`Dispute`, `Active → Canceled`, no daemon DMs) | Decision 6 (§4C) | **Executed** (`POSTLOCK`) |
| Post-`locktime` signatureless administrative closure (3 mandatory rules) | Decision 6 (§4B(5)) | **Executed** (TD-3) |
| `SettledByAdmin` non-terminal in Cashu mode; unify 3 terminal-status copies | Decision 3 (`3A`, §5D) | **Executed** (TD-3) |
| Fee refund on dispute-resolved-for-seller | Track A §4A / §10; contract in Track C §4.3 | **Executed** (TD-3 calls `refund_cashu_fee`) |
| `Dispute` admitted from `SettledHoldInvoice` in Cashu mode | Track B §9 | **Executed** (TD-2 & `POSTLOCK`) |
| Watcher finalises `SettledByAdmin → CompletedByAdmin` | Track B §9 | **Executed** (TD-3, §5D) |
| Every blocked admin/dispute action has an owner | CF-5 §6 matrix | **Executed** (TD-2/TD-3 unblock all dispute actions; `AddBondInvoice` stays permanently blocked) |

---

## 10. After Track D — lifting the entry gate (Decision 2B)

With Tracks A–D and `POSTLOCK` merged, a `[cashu] enabled = true` node can run
the complete trade lifecycle — create, take, lock, release, cooperatively
cancel, auto-dispute before `locktime`, and resolve disputes including
post-`locktime` administrative closure — entirely on ecash, with Mostro as a
non-custodial coordinator over user escrow funds.

Per **Decision 2 (`2B`)** (see [`01-fundamentals.md`](./01-fundamentals.md) §6),
the `#1111` entry gate (`[cashu].unsafe_allow_incomplete_trades` and
`maintenance_mode = "true"`) is **not** lifted until **both** the complete
lifecycle above **and** real fee + dev-fee collection (`#832` adapted to
`1A + F1` plus [`06-revenue-store.md`](./06-revenue-store.md) `D1`) are merged
and verified end-to-end.
