# Cashu Escrow — Track A: Lock / Escrow Setup

**Status:** Draft for review · **Target:** `main` (**requires `mostro-core ≥ 0.18.0`**
for `Payload::CashuEscrowRequest`) ·
**Depends on:** Fundamentals **CF-1, CF-2, CF-4, CF-5** (see
[`01-fundamentals.md`](./01-fundamentals.md)) · **Feature flag:** `[cashu].enabled`

> **Pending approval.** This spec follows Decisions 1, 4 and 5 of `#1176`,
> which are proposals pending maintainer approval, not closed decisions. It will
> be revised if a proposal is rejected or amended.

Track A is the **first functional Cashu flow**: the seller locks the trade amount
in a Cashu 2-of-3 multisig token, Mostro validates and records it, and the order
advances so the buyer can send fiat. It is "box 2" of the sequence diagram in
[`../CASHU_ESCROW_ARCHITECTURE.md`](../CASHU_ESCROW_ARCHITECTURE.md). It touches
the most fundamentals pieces of any track, so writing it also **validates that
the foundation is correctly dimensioned** — see §11.

This document assumes Fundamentals is implemented and merged. It only adds
behaviour *inside the Cashu branch*; the Lightning path is never changed.

---

## 1. Goal and scope

### Goal
Make a `cashu`-mode node able to **lock escrow** for a taken order:
1. When an order is taken, ask the **seller** to lock funds in a 2-of-3 token
   (instead of paying a Lightning hold invoice).
2. Accept the seller's `AddCashuEscrow` submission, **fully validate** the token
   against the mint and the order's trade keys, **atomically** persist it and
   advance the order, and **notify the buyer** to send fiat.

### In scope
- The `add_cashu_escrow_action` handler (validation + atomic lock + notify).
- The Cashu branch of `take_sell` / `take_buy` that emits the escrow request.
- **Fee collection — funder-pays-at-lock (Option 2) with deferred redeem
  (`F1`).** The seller locks the **full** Mostro fee as a second, separate token
  in the same `AddCashuEscrow` step; the daemon validates it and persists it in
  the lock CAS, but **redeems it only when the order reaches `Success` or
  `CompletedByAdmin`**. This is the only fee model Track A implements (see §4A).
- Restore/monitor of in-flight locked escrows after a restart.

### Out of scope (other tracks / future)
- **Release** (seller hands the buyer the redeem signature) → Track B.
- **Cooperative cancel** → Track C. **Dispute resolution** (`P_M` signs) → Track D.
- **Alternative fee models.** Splitting the fee back onto the buyer (a separate
  buyer-paid token gated at `FiatSent`), per-order fee negotiation, or any
  fee-on-the-fiat-side scheme are **not** implemented here. Track A commits to
  Option 2 (funder pays the whole fee at lock); other models are future work.
  The *refund-on-non-success* mechanics for the fee token are specified here as
  an obligation but executed by Tracks C/D (see §4A). Under `F1` a refund is
  always the *unredeemed* path, because the fee is only redeemed on success.

---

## 2. Where Track A sits — flow and state transitions

```mermaid
sequenceDiagram
    participant S as Seller
    participant M as Mostro (cashu mode)
    participant B as Buyer
    participant Mint as Cashu Mint

    Note over S,B: Order already taken — Mostro holds both trade pubkeys
    M->>S: WaitingSellerToPay (Payload::CashuEscrowRequest)<br/>lock <amount> + fee at <mint_url>
    S->>Mint: Swap unencumbered ecash → 2-of-3 escrow token + P2PK P_M fee token
    S->>M: AddCashuEscrow { token, fee_token, mint_url, P_B, P_S, P_M }
    M->>Mint: verify_escrow_token + verify_fee_token<br/>(condition + mint + amount + DLEQ + unspent)
    M->>M: update_order_cashu_escrow (atomic CAS: WaitingPayment → Active,<br/>persists cashu_escrow_locktime and the fee token)
    M->>B: CashuEscrowLocked carrying Payload::CashuLockProof (escrow token)<br/>+ "send fiat" notification
```

**State transition (the only one Track A performs):**
`WaitingPayment` → `Active`, gated by the CF-4 compare-and-set so the token, the
escrow locktime and the fee token are persisted and the status advanced in a
single `UPDATE` (no lock-without-advance window, replay-safe). The
`expected_status`/`new_status` pair passed to the CAS must match whatever the take
flow sets when waiting for the seller to fund — the Cashu analogue of "seller paid
the hold invoice → Active".

> **Why the seller, not the buyer, submits the lock:** in a Cashu trade the buyer
> redeems the locked token themselves later (with two signatures), so — unlike the
> Lightning flow — the buyer never provides a payout invoice. The `add-invoice`
> (buyer-invoice) step is simply **absent** in Cashu mode. Track A wires the
> seller-funds path; it does not touch `add_invoice.rs`.

---

## 3. What Track A consumes from Fundamentals

This is the dependency contract. If any row is missing or shaped differently when
Track A starts, fundamentals was under-specified (that is the point of writing
this now — see §11).

| Needs | From | Exact item |
|-------|------|------------|
| Mode + mint config | CF-1, #1046 | `Settings::is_cashu_enabled()`, `Settings::escrow_mode()`, the order's `cashu_mint_url` |
| Token validation | CF-2 | `CashuClient::verify_escrow_token(token, p_b, p_s, p_m, expected_amount, min_locktime)` (2-of-3 **plus** the `locktime`/`refund=[P_S]` seller-recovery path, §4B), `verify_2of3_condition`, `check_state`, `verify_token_dleq`, `cashu_pubkey_from_xonly_hex` |
| Locktime floor | CF-1 | `get_cashu().escrow_locktime_days` (default 15) → `min_locktime = now + days` (§4B) |
| Persisted locktime | TB-1 | `orders.cashu_escrow_locktime`, written by the lock CAS and read by `TB-1`, `TD-2`, `TD-3` and the Decision 6 guardian (§4B) |
| Fee-token validation | CF-2 | `CashuClient::verify_fee_token(token, p_m, expected_fee, escrow_locktime)` (new, §4A) |
| Fee realisation | #832 (CF-2 surface) | `CashuClient::sign_with_pm(proofs)` + a mint swap, run at `Success`/`CompletedByAdmin` by the pending-redeem job — never at lock (§4A) |
| Fee amount | existing | `util::get_fee(amount)` → `order.fee` (per-party half); fee token value = `2 * order.fee` |
| Atomic lock | CF-4 / TB-1 | `db::update_order_cashu_escrow(pool, order_id, mint_url, token, escrow_locktime, locked_at, expected_status, new_status) -> Result<bool>` — #832 extends it with `fee_token` in `update_order_cashu_escrow_with_fee` (§4A) |
| In-flight discovery | CF-4 | `db::find_locked_cashu_orders(pool)` |
| Client handle | CF-5 | `AppContext::cashu_client() -> Option<&Arc<CashuClient>>` |
| Dispatch seam | CF-5 | `AddCashuEscrow` routed to `add_cashu_escrow_action` (a CF-5 stub Track A fills in) — see §11 |
| Mint connectivity | CF-5 | mint connected at boot in cashu mode |

Protocol:
- **Already on `main` (`mostro-core 0.17.5`).** `Action::AddCashuEscrow` carrying
  `Payload::CashuLockProof(CashuLockProof)`, where `CashuLockProof = { token,
  mint_url, buyer_pubkey, seller_pubkey, mostro_pubkey, fee_token }` —
  `fee_token: Option<String>` (the seller-funded fee token, §4A) since 0.14.0;
  `Action::CashuEscrowLocked`;
  `CantDoReason::{InvalidCashuToken, CashuMintUnavailable, InvalidMintUrl,
  CashuEscrowNotLocked}`; `Order.{cashu_mint_url, cashu_escrow_token,
  cashu_escrow_locked_at}`.
- **New in `mostro-core ≥ 0.18.0` (Decision 5).** `Action::WaitingSellerToPay`
  carries the dedicated `Payload::CashuEscrowRequest` instead of a bare
  `Payload::Order` (see §5), so the escrow request has a first-class shape and
  `SmallOrder` stays lean.
  - **Breaking note:** this changes the payload of `WaitingSellerToPay` in Cashu
    mode and breaks deserialization in Cashu clients older than 0.18. It must be
    announced in the `mostro-core 0.18.0` release notes.

**Track A requires `mostro-core ≥ 0.18.0`.** The daemon already has the
`0.17.5` surface (`AddCashuEscrow`/`CashuLockProof`/`CashuEscrowLocked`, the
needed `CantDoReason`s and the `fee_token` field); 0.18.0 adds only
`Payload::CashuEscrowRequest`, which this track emits in
`show_cashu_escrow_request`.

---

## 4. The lock handler — `add_cashu_escrow_action`

New file `src/app/add_cashu_escrow.rs`. The handler is the Cashu analogue of the
"seller funds the escrow" step. Validation ordering matters: **validate fully
before mutating any state**, then commit atomically — the same discipline applied
to `release_action` (compute/verify first, persist second, notify last).

**Algorithm:**

1. **Resolve order & request id.** `get_order(&msg, pool)`; reject if not found.
2. **Authorise the sender.** The submitter MUST be the order's **seller trade
   key**: `order.get_seller_pubkey()? == event.sender`, else
   `CantDo(InvalidPeer)`. (Same identity check shape as `release_action`.)
3. **Check status.** The order must be in the "waiting for seller to fund" status
   (`WaitingPayment`); otherwise `CantDo(NotAllowedByStatus)`.
3b. **Replay recovery (the one exception to step 3).** An order this handler
   already locked — `cashu_escrow_locked_at` set **and** status still `Active` —
   is a *replay*, not a stray request: step 10's notifications are sent after
   the commit, so a crash (or a lost send queue) in between leaves the escrow
   funded and the buyer never cued to send fiat, while step 3 would reject every
   retry. If the submitted token equals the stored one, **re-send the step-10
   notifications — including the buyer's `Payload::CashuLockProof` — and return
   `Ok(())`**: no mint round-trip, no second write. A
   *different* token on an already-locked order ⇒ `CantDo(InvalidCashuToken)`
   (a second funding the escrow can never honour). The exception is deliberately
   scoped to `Active`: a locked order that has moved on (`FiatSent`, `Success`,
   …) falls through to the step-3 rejection, so a stale "escrow locked, send
   fiat" is never replayed onto an advanced trade. Only the seller trade key
   (step 2) can reach this path.
4. **Extract the proof.** `Payload::CashuLockProof(proof)`; absent ⇒
   `CantDo(InvalidCashuToken)`. (`MessageKind::verify()` already guarantees the
   payload shape, but the handler re-checks defensively.)
5. **Bind the mint.** `proof.mint_url` MUST equal the order's
   `cashu_mint_url` (both normalised); else `CantDo(InvalidMintUrl)`. The
   escrow goes on the mint the maker chose and the node accepted at creation
   (issue #1046), never another one, even one the node also allows. An order
   without a mint is rejected the same way. The token is then validated with
   that mint's client from `ctx.cashu_mints()`.
6. **Bind the pubkeys to THIS order.** Convert each hex pubkey with
   `cashu_pubkey_from_xonly_hex`:
   - `proof.buyer_pubkey` MUST equal the order's **buyer trade pubkey**
     (`order.get_buyer_pubkey()?`).
   - `proof.seller_pubkey` MUST equal the order's **seller trade pubkey**
     (`event.sender`).
   - `proof.mostro_pubkey` MUST equal Mostro's arbitrator key (`my_keys`).
   Any mismatch ⇒ `CantDo(InvalidCashuToken)`. This is the security core:
   the 2-of-3 must lock to the keys Mostro already holds for this order, never
   attacker-chosen keys.
6b. **Reject a token already escrowed by another order.** The 2-of-3 commits to
   `{P_B, P_S, P_M}` — trade keys, not an order id — so step 6 cannot tell this
   order apart from another one that reuses the same trade keys, and the mint
   reports the proofs unspent until the first redeem: without a guard both
   orders validate the same token and go `Active` against a single redeemable
   escrow. `db::cashu_escrow_token_in_use(pool, &proof.token, order.id)` ⇒
   `CantDo(InvalidCashuToken)`, checked here so the seller gets a clear reason
   before the mint round-trip. The CF-4 CAS (step 8) repeats the predicate as a
   `NOT EXISTS` leg, which is what actually closes the check-then-act race
   between two concurrent submissions; a `false` CAS whose token turns out to be
   held elsewhere is reported as `InvalidCashuToken` rather than a silent no-op.
   This is *token-level* uniqueness — proof-level (`Y = hash_to_curve(secret)`)
   uniqueness, which also catches a token re-serialised around the same proofs,
   arrives with TA-1f's `cashu_fee_proofs` table (§4A) and should be extended to
   the escrow token there.
7. **Validate the token against the mint.**
   `ctx.cashu_client()` → `verify_escrow_token(&proof.token, p_b, p_s, p_m,
   expected_amount, min_locktime)`. This composes: 2-of-3 condition (exactly 2 sigs
   over the three expected pubkeys) **with the seller-recovery locktime** (`locktime`
   present, `refund = [P_S]`, `n_sigs_refund = 1`, and
   `locktime >= now + cashu.escrow_locktime_days` — §4B), mint binding,
   amount, NUT-12 DLEQ (proofs really issued by the mint), and NUT-07 unspent
   check. Map failures: malformed/condition → `CantDo(InvalidCashuToken)`;
   mint unreachable → `CantDo(CashuMintUnavailable)`. `expected_amount` is the
   order amount per the fee policy in §4A.
   **Every proof must carry the same spending conditions.** The token is built
   by the seller's client, which the daemon does not trust, and NUT-11 applies
   each proof's own secret: a proof with an earlier `locktime` can be reclaimed
   by the seller alone before the others. `verify_escrow_token` therefore
   rejects the token with `CantDo(InvalidCashuToken)` unless **all** proofs
   share one `locktime`, the same three pubkeys with `n_sigs = 2`, and the same
   `refund = [P_S]` with `n_sigs_refund = 1`. Otherwise a token mixing a 15-day
   proof with a 60-day proof could make the `FiatSent` guard (Track B §4) trust
   the later value while most of the escrow is already reclaimable.
   **Extract the escrow locktime** from the validated token here (the single
   value every proof shares); it is written to `orders.cashu_escrow_locktime` by
   the step-8 CAS (§4B).
8. **Atomically lock + advance.**
   `db::update_order_cashu_escrow(pool, order.id, &proof.mint_url, &proof.token,
   escrow_locktime, now, /*expected*/ WaitingPayment, /*new*/ Active)`. If it
   returns `false`
   (status changed concurrently, or escrow already locked — replay), log and
   return `Ok(())` without notifying (idempotent; same pattern as the
   `rows_affected() == 0` guard in `release_action`) — **unless** the zero rows
   are a lost race that left this submission's token unaccepted, in which case
   it is a rejection. Two such races: the token was locked onto another order
   (the §6b case), or a concurrent submission locked *this* order with a
   **different** token. Both ⇒ `CantDo(InvalidCashuToken)`, because answering
   `Ok(())` would leave the seller believing an untouched, still-unspent token
   is escrowed. A duplicate delivery of the token that actually won, and a
   status that simply moved on, stay no-ops.
9. **Publish the updated order event** (kind 38383) via `update_order_event`, as
   the LN funding path does, so the order's public state stays consistent.
10. **Notify the buyer.** Enqueue `Action::CashuEscrowLocked` to the buyer
    carrying `Payload::CashuLockProof` with the **complete escrow token**
    (Decision 4), plus the existing "send fiat" notification, so the buyer learns
    the escrow is live and the fiat phase can begin. The same payload is resent on
    the step-3b replay. **No daemon locktime reminder is ever sent:** preventive
    `locktime` warnings are the client's exclusive responsibility (Decision 4),
    because `mostro-core` has no `Action` for them.

All notifications happen **after** the successful CAS — never before — so a
validation or persistence failure leaves the order exactly as it was and the
seller can retry.

> **Fee handling slots between steps 7 and 8** — the second token (the Mostro
> fee token, `1A`) is validated alongside the escrow token (after step 7) and
> persisted by the **same** CAS (step 8), but it is **not redeemed here**: under
> `F1` the redeem happens only at `Success`/`CompletedByAdmin`. See §4A.

---

## 4A. Fee collection — funder-pays-at-lock (`1A`), redeemed on success (`F1`)

### Why a dedicated mechanism is unavoidable

In the Lightning flow Mostro collects its fee **because it is in the money
path**: it receives a hold invoice for `amount + seller_fee` and pays the buyer
`amount - buyer_fee`, keeping the difference. The Cashu model deliberately
removes Mostro from the money path — the 2-of-3 token is redeemed **in full** by
the buyer (with `SIG_INPUTS` the redeemer chooses its own outputs), and on the
happy path Mostro is neither a signer nor a relay of the release. Therefore:

> **Mostro cannot skim a fee output from the escrow token.** A non-signer cannot
> force an output in a NUT-11 spend; `SIG_ALL` does not help because the two
> happy-path signers are buyer + seller, not Mostro. The fee must be a
> **separate payment**, gated by a protocol step Mostro controls.

Option 2 takes the simplest such path: the **funder (the seller) pays the entire
Mostro fee, as a second token, at the moment it locks the escrow.** There is
exactly one collection point (`AddCashuEscrow`) and one gate, and it never
depends on the buyer's later cooperation.

Decision 1 then splits *accepting* the fee from *realising* it:

- **`1A` — the shape.** The fee token is P2PK **1-of-1 to `P_M`**, carrying
  `locktime = fee_locktime` and `refund = [P_S]` with `n_sigs_refund = 1`, so the
  seller can recover it alone if Mostro never redeems.
- **`F1` — the timing.** Mostro validates and persists the fee token at lock, but
  **only redeems it at the mint when the order reaches `Success` or
  `CompletedByAdmin`** (the pending-redeem job of `#832`). Charging and refunding
  are therefore mutually exclusive by order state, which is what lets Track C
  drop its *redeemed* refund path entirely.

### Amounts (exact)

Mostro's per-order fee helper is unchanged: `util::get_fee(amount)` returns
`round(mostro.fee * amount / 2)` — i.e. **one party's half**, persisted as
`order.fee`. The total Mostro fee is therefore `2 * order.fee`.

| Token | Locked to | Value | Who funds | On success |
|-------|-----------|-------|-----------|------------|
| **Escrow** | 2-of-3 `{P_B, P_S, P_M}` | `order.amount` | seller | buyer redeems (Track B) |
| **Fee** | P2PK 1-of-1 `P_M`, plus `locktime` + `refund = [P_S]` (`n_sigs_refund = 1`) | `2 * order.fee` | seller | Mostro redeems **at `Success`/`CompletedByAdmin`**, never at lock (`F1`) |

- The **escrow** token value stays `order.amount` exactly — the §4 step-7 check
  is unchanged. The buyer redeems the full amount; **no buyer fee is deducted**,
  because nothing can deduct from a token the buyer redeems freely.
- The **fee** token carries the **whole** Mostro fee (`2 * order.fee`, both
  halves), because the buyer pays none. Using `2 * order.fee` (rather than
  recomputing `round(mostro.fee * amount)`) keeps the number bit-identical to the
  value already stored on the order and used everywhere else.
- **`fee_locktime` is exact and deterministic:**
  `fee_locktime >= escrow_token.locktime + cashu.fee_locktime_margin_hours`.
  The comparison is always against the **escrow token's real locktime** (the
  seller may have set it longer than the configured floor), never against
  `now + escrow_locktime_days`. `cashu.fee_locktime_margin_hours` defaults to
  **24** and is **published in the info event (kind 38385)** so daemon and
  clients compute the same value; a missing/non-conforming `locktime` or
  `refund != [P_S]` is rejected by `verify_fee_token`.
- Seller's total outlay = `order.amount + 2 * order.fee`.

> **Economic consequence (must be documented for operators).** Relative to
> Lightning, where the seller pays `amount + order.fee` and the buyer effectively
> pays `order.fee`, Option 2 shifts the buyer's half onto the seller: the seller
> pays **both** halves (`amount + 2*order.fee`) and the buyer pays nothing. The
> *total* Mostro revenue (`2 * order.fee`) and the **dev-fee accounting are
> unchanged** — `util::get_dev_fee` still operates on the total Mostro fee, carved
> from Mostro's earnings exactly as today. Only the buyer/seller split moves.

A node MAY instead charge only the seller's half (`order.fee`) and accept half
revenue in Cashu mode; that is a one-constant change to the expected fee-token
value and is left as an operator-policy note, not a separate code path. The
spec'd default is the **full** fee, to match "the same fee set in
`settings.toml`".

### Protocol shape — already released, reused unchanged

`CashuLockProof` has carried `fee_token: Option<String>` since **`mostro-core
0.14.0`** and that field ships today in **0.17.5**; Track A reuses it unchanged.
The `AddCashuEscrow` arm of `MessageKind::verify()` stays exactly as it is: it is
a **protocol-shape** check with no access to `Settings`, so it cannot know whether
this node charges a fee. Presence and amount of `fee_token` are therefore
**daemon-side, order-dependent** checks in `add_cashu_escrow_action` following
the stored `order.fee` (where `util::get_fee` rounds per-party half fees to an
integer, so a tiny order can have `order.fee == 0` even when `mostro.fee > 0`):
- when **`order.fee > 0`** (`expected_fee = 2 * order.fee > 0`), a `None`,
  mis-valued, `locktime`-less or wrong-`refund` fee token is rejected with
  `CantDo(CashuSignatureMissing)` / `CantDo(InvalidCashuToken)`;
- when **`order.fee == 0`** (`2 * order.fee == 0`), no fee is owed: `fee_token`
  MUST be `None` (the fee check is skipped), and any non-`None` `fee_token` is
  rejected with `CantDo(InvalidCashuToken)` so a seller never accidentally locks
  sats on a fee-free order.

The only new protocol item Track A needs is on the request side, not the proof
side: `Action::WaitingSellerToPay` carries `Payload::CashuEscrowRequest` in
`mostro-core ≥ 0.18.0` instead of a bare `Payload::Order` (Decision 5, §5). No
other `mostro-core` edit is required by this track.

### CashuClient addition (CF-2 surface)

One new verification method, mirroring `verify_escrow_token` but for the
single-key fee token:

```rust
/// Validate a `1A` fee token: P2PK 1-of-1 to `P_M`, `locktime` present and
/// `>= escrow_locktime + fee_locktime_margin_hours`, `refund == [P_S]` with
/// `n_sigs_refund == 1`, value == expected_fee, NUT-02 swap input fee strictly
/// less than `expected_fee` (`expected_fee > nut02_swap_input_fee`), mint
/// advertises NUT-09 restore support (required for crash-safe `F1` swap
/// recovery), bound to the configured mint, DLEQ valid (NUT-12), unspent
/// (NUT-07). Returns the parsed Token on success.
async fn verify_fee_token(
    &self,
    token: &str,
    p_m: PublicKey,
    p_s: PublicKey,
    expected_fee: u64,
    escrow_locktime: u64,
    fee_locktime_margin_hours: u64,
) -> Result<Token, Error>;
```

It reuses the same primitives `verify_escrow_token` composes, including the
rule that **every proof carries the same conditions** (one `fee_locktime`, the
same pubkey and `refund`; §4 step 7); the differences are
**exactly one** required signing pubkey (`P_M`), the seller `refund` key, the
computed `fee_locktime` floor, the expected amount, the NUT-02 net-positive swap
check (`expected_fee > nut02_swap_input_fee` so a micro-split token cannot consume
its entire value in input fees), and verifying that the mint advertises **NUT-09**
restore support (`06-revenue-store.md` §5.1).

### Realising the fee — a deferred, fee-only wallet capability (`F1`)

Redeeming the fee means Mostro must **sign with `P_M`** via `sign_with_pm` and
swap at the mint for fresh ecash. This is the one place the daemon stops being
purely a *coordinator* and performs a *wallet* op — but **strictly on its own
revenue, never on user escrow funds**. The non-custodial guarantee is untouched:
the `order.amount` stays in the 2-of-3 the daemon can never move alone; only the
separately-funded fee (already Mostro's money once the trade completes) is
redeemed.

Under `F1` that redeem runs **only when the order reaches `Success` or
`CompletedByAdmin`**, driven by the cashu-mode pending-redeem job, so a lock that
never completes never charges anything and Track C needs no *redeemed* refund
path. The lazy per-mint revenue wallet that receives the swapped proofs is
specified in `06-revenue-store.md` (`D1`).

### Handler algorithm — what §4 gains

Insert into `add_cashu_escrow_action`:

- **After step 7 (escrow validated), validate the fee token.** Branch on the
  stored `order.fee`:
  - **`order.fee == 0`** (`2 * order.fee == 0`): if `proof.fee_token.is_some()` ⇒
    `CantDo(InvalidCashuToken)`; otherwise skip fee validation.
  - **`order.fee > 0`**: extract `proof.fee_token`; if absent ⇒
    `CantDo(CashuSignatureMissing)`. Else
    `cashu_client.verify_fee_token(&fee_token, p_m, p_s, 2 * order.fee as u64,
    escrow_locktime, cashu.fee_locktime_margin_hours)`. Map failures the same way
    as the escrow token (malformed/condition/amount/`locktime`/`refund` ⇒
    `InvalidCashuToken`; mint unreachable ⇒ `CashuMintUnavailable`).
  **All required tokens must be valid before any state changes** — same
  validate-fully-then-commit discipline as §4.
- **Step 8 (CAS) also persists the fee token and the escrow locktime.** `#832`
  ships a migration adding `cashu_fee_token` + `cashu_fee_redeemed_at` to
  `orders` and extends the lock CAS with `fee_token` and
  `cashu_escrow_locktime` parameters, so both are written **in the same atomic
  UPDATE** that advances the status. Rationale (crash-safety): the fee is
  redeemed long after the CAS (at `Success`/`CompletedByAdmin`); if the token
  lived only in memory, a crash would leave a correctly-locked order whose fee is
  unrecoverable **and undetectable** — and the replay guard below would correctly
  refuse a second submission, closing the recovery path forever. Persisting it in
  the CAS makes the later redeem retryable from the DB.
- **Cross-order reuse guard (same transaction).** Nothing in the fee token
  binds it to *this* order — it is P2PK to the node-wide `P_M`, unlike the
  escrow token whose 2-of-3 embeds per-order trade keys — so
  `verify_fee_token`'s unspent check only stops *sequential* reuse. Two
  concurrent `AddCashuEscrow` for two same-fee orders could both validate the
  same token before the first redeem (TOCTOU), leaving one order `Active` with
  an uncollectable fee. `#832` therefore records each fee-proof
  `Y = hash_to_curve(secret)` (the same identifier NUT-07 uses) in a
  `cashu_fee_proofs (y PRIMARY KEY, order_id, created_at)` table, inserted in
  the same transaction as the CAS; a UNIQUE violation ⇒
  `CantDo(InvalidCashuToken)`. (A cryptographic alternative — requiring an
  `order_id` tag inside the P2PK secret — is cleaner but needs client-side
  coordination; documented as future hardening, not `#832`.)
- **No redeem at lock (`F1`).** The handler never signs or swaps the fee token.
  The cashu-mode **pending-redeem job** selects
  `status IN (Success, CompletedByAdmin) AND cashu_fee_token IS NOT NULL AND
  cashu_fee_redeemed_at IS NULL`, redeems each row (`sign_with_pm` + swap) with
  bounded concurrency and stamps `cashu_fee_redeemed_at` on success. A failed
  redeem never rolls back the trade and is retried on the next tick with
  exponential backoff per mint (the analogue of the LN payment-retry job).
- **Idempotency / replay.** A replayed `AddCashuEscrow` finds the CAS matching
  zero rows (already `Active`) → no-op, no second redeem. The same fee token
  submitted for a *different* order hits the `cashu_fee_proofs` uniqueness
  guard → rejected cleanly. Never double-charge, never double-accept.

### Refund obligation (executed by Tracks C/D)

Under `F1`, a trade only charges the fee when it completes. On interactive
non-success paths (cooperative cancel after lock, or a dispute resolved for the
seller), the daemon **refunds the seller promptly** via the **unredeemed path**:
Mostro runs `sign_with_pm(fee_token)` and delivers the `P_M` signatures to the
seller, who swaps the fee proofs itself (`refund_cashu_fee` in Tracks C/D). When
an abandoned `Active` order instead reaches `escrow_locktime` with no fiat ever
sent and closes to `Status::Canceled` (Decision 6, `05-track-d-dispute.md` §4C),
no daemon refund call is needed: the seller reclaims the fee unilaterally once
the fee token's actual `fee_locktime` passes via the `1A` `refund = [P_S]` path.

### `F1` risks proposed for acceptance and the `1A` self-service fallback

Deferring the redeem to success has two **known** risks, **proposed to be
accepted** in `#1176` (pending maintainer approval), both documented for
operators:

1. If a mint stays unreachable for the whole `fee_locktime_margin_hours` window
   after `escrow_locktime`, the seller can reclaim the fee. This never touches
   user escrow funds — only Mostro's own revenue.
2. If the buyer redeems late (after `locktime`), the mint's answer is ambiguous
   and the watcher does not auto-close the order; a solver closes it with the
   post-`locktime` closure of Decision 6, collecting the fee **best-effort**.

The `1A` `locktime` + `refund = [P_S]` (`n_sigs_refund = 1`) is what makes the
first risk bounded: once `fee_locktime` passes, the seller recovers the fee
**unilaterally**, so the daemon's refund above is the fast path rather than the
sole recovery route.

### Open-mint nodes (`mint_urls = []`) with a fee

A node with `mostro.fee > 0` may still run with `mint_urls = []` (any public
mint), respecting #1047. `validate_cashu_settings` **does not block it**, but the
startup `warn!`, `settings.tpl.toml` and `06-revenue-store.md` must state both
risks explicitly:

- **dust** left below the per-mint melt threshold;
- **fee evasion**: a seller who operates their own mint can issue valid-DLEQ
  proofs and then refuse the `F1` swap or the `D1` melt, making the fee
  effectively optional on unapproved mints.

Instantiation of the per-mint revenue wallet is therefore **lazy** (only when a
fee is actually collected at `Success`/`CompletedByAdmin`), so an open node does
not pay connection or DoS cost for mints it never earns on.

### What Option 2 does *not* solve

A seller and buyer who collude out-of-band could agree the seller funds a
*smaller* escrow and settles the rest off-protocol, starving Mostro of the fee —
but only by the seller under-funding, which the buyer would have to accept (they
receive less). The realistic evasion is the **seller** simply not taking orders
on a fee-charging node. This is acceptable for the trust-based communities the
Cashu mode targets, and is the honest price of removing Mostro from the money
path. It is **strictly better** than the buyer-side fee (Option 1), where an
honest-looking buyer can skip its fee at `FiatSent` after the seller is already
committed.

---

## 4B. Seller-recovery locktime on the escrow token

### Decision

The 2-of-3 escrow token carries a **`locktime` + `refund = [P_S]`** so the seller
can reclaim the funds **alone** after the locktime **if Mostro disappears *and* the
buyer refuses to cooperate**. Without it a plain 2-of-3 has no escape hatch: if the
arbitrator key `P_M` is gone and the buyer won't sign, the funds are locked
forever. The horizon is configurable: **`cashu.escrow_locktime_days`, default 15**
(CF-1).

### Construction (NUT-11)

The seller builds the P2PK secret with:
- `data = P_S`, `pubkeys = [P_B, P_M]`, `n_sigs = 2` — the 2-of-3, unchanged.
- `locktime = now + cashu.escrow_locktime_days`, `refund = [P_S]`,
  `n_sigs_refund = 1`.

NUT-11 then exposes two **independent** pathways:
- **Before locktime:** the normal 2-of-3 (any 2 of `P_S`/`P_B`/`P_M`). Happy path
  (Track B) and dispute (Track D) are unaffected.
- **After locktime:** the *refund* pathway — `P_S` alone (1 sig) reclaims. This is
  the seller's recovery.

> `refund = [P_S]` is **mandatory**, not cosmetic: NUT-11 says a token with a
> `locktime` but **no** `refund` tag becomes spendable by **anyone** without a
> signature once it expires. A missing/empty refund tag must be rejected.

### What `verify_escrow_token` enforces (the security floor)

The locktime is double-edged: once it passes, the seller can reclaim the sats **even
if the buyer already sent fiat**. A malicious seller who set a *short* locktime
could stall past it and keep both the sats and the fiat. So the daemon never accepts
an arbitrary locktime — it enforces:
1. `locktime` present and `>= now + cashu.escrow_locktime_days` (the floor). The
   seller MAY set it **longer** (slow marketplace trades), never shorter.
2. `refund == [P_S]` exactly (the order's seller trade key) and `n_sigs_refund == 1`
   — never an attacker-chosen key.

The floor must comfortably exceed the worst-case settlement + dispute window; 15
days is generous for that while still letting a node that wants a marketplace extend
it per trade.

### Persisted `cashu_escrow_locktime` column (TB-1)

The validated locktime is **extracted once and persisted** as a nullable
`INTEGER` on `orders`, `cashu_escrow_locktime`, written atomically by the lock
CAS (`update_order_cashu_escrow*`) in the very same `UPDATE` that stores the
token and advances the status (§4 step 8). `#832` keeps the column in the same
write when it extends the CAS into `update_order_cashu_escrow_with_fee`.

Rationale: the locktime is read on every tick of the Decision 6 guardian, by the
`FiatSent` guard (`TB-1`), and by `TD-2`/`TD-3`. Parsing the stored token each
time would re-do NUT-11 work on a hot scheduler path; an indexed column keeps
those reads a plain SQLite query.

For orders created before the migration on development nodes
(`cashu_escrow_token IS NOT NULL` and `cashu_escrow_locktime IS NULL`), the
daemon **backfills or lazily falls back**: it parses `cashu_escrow_token`, fills
the column, and only then evaluates the guards. Neither `TB-1` nor the guardian
may silently skip such rows.

### Buyer obligation

The buyer must **redeem before the locktime** (with the seller's release signature —
Track B — or `P_M`'s dispute signature — Track D). The locktime is in the token, so
the **client** surfaces it and warns the buyer as it approaches. The daemon sends
**no** expiry reminder: preventive `locktime` warnings are the client's exclusive
responsibility (Decision 4), because `mostro-core` has no `Action` for them. Once
the buyer redeems, the token is spent and the locktime is moot.

### Consequence for the marketplace motivation

This makes the escrow **time-bounded** rather than indefinite — a deliberate
trade-off for recoverability. The 15-day default (extendable per trade by the
seller) keeps the long-lived/marketplace use case viable while guaranteeing the
seller is never *permanently* locked out when Mostro and the buyer both go silent.

### Daemon-side remaining-locktime guards (cross-track obligation)

The buyer-side warning is **not** a sufficient defence on its own, because the
seller controls the fiat-side timing. Concrete attack: the seller stalls the
pre-payment phase ("bank problems", re-negotiation) until little locktime
remains, lets the buyer send fiat on day 13 of 15, goes silent, and reclaims
via the refund path on day 15 — keeping both the fiat and the sats without
failing a single protocol check. A dispute opened on day 14 doesn't save the
buyer: human resolution (Track D) can easily take longer than the remaining
window, and a `P_M` signature delivered after the seller reclaims is
worthless.

The daemon therefore enforces the remaining window at the points it controls —
the same philosophy as the LN flow's server-side hold-invoice expiry handling
(never trust the client to watch the clock):

1. **`FiatSent` guard (Track B).** Reject `FiatSent` with a clear `CantDo`
   when `locktime - now < escrow_settlement_margin_days` (a new
   `#[serde(default)]` key on `CashuSettings`, default **3**, added by Track B
   alongside its `FiatSent` branch — not needed during foundation). This cuts
   the attack at the root: fiat can never be sent inside the danger window.
2. **Dispute-open alert (Track D).** A dispute opened with less remaining
   locktime than the resolution SLA flags the solver with priority (and is
   logged): late `P_M` signatures are useless.
3. **Monitor (TA-3).** The locked-escrow monitor surfaces approaching locktimes
   to the operator (log/health) so a stuck trade is visible. It does **not** DM
   the buyer: buyer-facing `locktime` warnings are the client's responsibility
   (Decision 4).

---

## 5. `take_sell` / `take_buy` — the Cashu branch

`take_sell_action` / `take_buy_action` keep one handler each; they branch on
`Settings::escrow_mode()` near the point where the Lightning path creates the
seller hold invoice:

- **Lightning (unchanged):** create the hold invoice, ask the seller to pay it.
- **Cashu (`mostro-core ≥ 0.18.0`):** instead emit `Action::WaitingSellerToPay`
  carrying the dedicated **`Payload::CashuEscrowRequest`** (Decision 5) — never a
  bare `Payload::Order`, so `SmallOrder` stays lean. The payload carries
  everything needed to build both tokens:
  - `order: SmallOrder` — the order, as always;
  - `fee_amount` — `2 * order.fee`, to lock separately (§4A);
  - `mint_url` — the order's mint;
  - `mostro_pubkey` — `P_M`;
  - `min_escrow_locktime_days` — `cashu.escrow_locktime_days` (§4B), so the
    seller sets `locktime = now + days` with `refund = [P_S]`;
  - `fee_locktime_margin_hours` — `cashu.fee_locktime_margin_hours` (default
    `24`), so the seller computes
    `fee_locktime >= escrow_token.locktime + margin` exactly as the daemon will
    verify it (§4A).
  The buyer trade pubkey `P_B` travels in `SmallOrder`'s trade-key fields as it
  does today.
  - **Breaking note:** this changes the payload of `WaitingSellerToPay` in Cashu
    mode and breaks deserialization in Cashu clients older than 0.18; it must be
    announced in the `mostro-core 0.18.0` release notes.
  (This is the rewritten `show_cashu_escrow_request(...)` helper.) The order is
  left in `WaitingPayment`, exactly where the CAS in step 8 expects it.
  The helper **claims the `Pending → WaitingPayment` transition atomically**
  (`claim_order_status` in `src/db.rs`) before it writes anything: two concurrent takes
  both pass the caller's in-memory `check_status`, and the loser's full-row
  write is built from a copy read before either ran — it would drag the status
  back with its own trade keys and null every column its stale copy does not
  carry, including a `cashu_escrow_token` step 8 may already have persisted.
  The claim also refuses any order whose escrow is already funded. The loser
  gets `CantDo(NotAllowedByStatus)` and changes nothing. When `fee_amount > 0`,
  the seller's client builds **two** tokens — the 2-of-3 escrow and the `1A` fee
  token — and submits both in `AddCashuEscrow`; when `fee_amount == 0`, it omits
  `fee_token` (`None`) and submits only the escrow token.

The buyer-invoice request that the Lightning flow issues is **skipped** in Cashu
mode (the buyer redeems ecash directly later).

These two files are **owned by Track A** — no other track edits them, so there is
no cross-track conflict here.

---

## 6. PR breakdown (atomic, backwards-compatible)

Track A is three core PRs (TA-1, TA-1f, TA-2) plus one optional hardening PR
(TA-3). Each is off-by-default and leaves `main` shippable. TA-1f is **not**
optional for any nonzero-fee deployment: it carries the crash-safe fee
persistence and `cashu_fee_proofs` anti-reuse guard §4A relies on — a
`mostro.fee > 0` node must not enable cashu mode before TA-1f is merged (fold
it into TA-1 if that ordering is hard to guarantee).

### TA-1 · `add_cashu_escrow_action` handler
Fill in the CF-5 stub for `AddCashuEscrow` in its **own** file
`src/app/add_cashu_escrow.rs`: the full validation algorithm (§4), the CF-4
atomic CAS, the order-event publish, and the buyer notification (followed by the
Decision 4 PR so `CashuEscrowLocked` carries `Payload::CashuLockProof` with the
complete escrow token, both on initial lock and on the step-3b replay).
Unit-tested against the CF-3 mint (valid lock → `Active` + buyer notified; each
rejection path; replay → idempotent no-op).
*Depends on CF-2, CF-3, CF-4, CF-5 (CF-3 supplies the mint harness TA-1 is
unit-tested against). Conflict surface: new file only.*

### TA-1f · Fee token (`1A + F1`) + `Payload::CashuEscrowRequest`
The fee half of TA-1, separable for review (`#832`). Five pieces:
1. **`mostro-core` ≥ 0.18.0 (Decision 5):** `CashuLockProof.fee_token:
   Option<String>` already ships in `0.17.5` (added in `0.14.0`); `0.18.0` adds
   `Payload::CashuEscrowRequest` for `WaitingSellerToPay` (§5).
2. **Config & info event:** `[cashu].fee_locktime_margin_hours` (default `24`),
   published in the info event (kind 38385), plus a startup `warn!` when
   `mostro.fee > 0 && mint_urls.is_empty()` explaining both *dust* and **fee
   evasion on seller-operated mints** (§4A, `settings.tpl.toml`).
3. **CF-2 surface:** `CashuClient::verify_fee_token(token, p_m, p_s,
   expected_fee, escrow_locktime, fee_locktime_margin_hours)` enforcing `1A`
   (`locktime >= escrow_locktime + fee_locktime_margin_hours` and
   `refund == [P_S]`, `n_sigs_refund == 1`), plus the fee-only redeem
   (`sign_with_pm` + swap), unit-tested against the CF-3 mint.
4. **Persistence + anti-reuse + deferred redeem (`F1`, §4A):** the fee migration
   (`cashu_fee_token`, `cashu_fee_redeemed_at` on `orders`; new
   `cashu_fee_proofs` table), `update_order_cashu_escrow_with_fee` extending
   `TB-1`'s CAS (retaining `cashu_escrow_locktime` in the same atomic `UPDATE`),
   and the cashu-mode pending-redeem job selecting
   `status IN (Success, CompletedByAdmin) AND cashu_fee_token IS NOT NULL AND
   cashu_fee_redeemed_at IS NULL` with bounded concurrency and per-mint
   exponential backoff. This is the crash-safety + TOCTOU half; it is **not**
   optional.
5. **Handler:** validate the `1A` fee token after the escrow token, persist it
   in the CAS, and **do not redeem at lock** (`F1`). Tests: valid `1A` fee →
   `Active` with `cashu_fee_token` persisted and `cashu_fee_redeemed_at IS NULL`;
   once the order reaches `Success`/`CompletedByAdmin`, the pending-redeem job
   redeems the fee and stamps `cashu_fee_redeemed_at`; missing, mis-valued,
   short-`locktime`, or wrong-`refund` `fee_token` when `order.fee > 0` (or a
   supplied `fee_token` when `order.fee == 0`) → rejected, order unchanged;
   replay → no double-charge; the same fee token on a
   second order → rejected (`Y`-uniqueness); open-mint startup `warn!` logged
   when `mostro.fee > 0 && mint_urls.is_empty()`.
*Depends on `mostro-core ≥ 0.18.0` + CF-2 + TA-1 + `#1136` + `#831` + `TB-1`
(for `cashu_escrow_locktime`) + Decision 4 PR. Conflict surface:
`add_cashu_escrow.rs`, `cashu/mod.rs` (additive method), `migrations/`,
`db.rs`, `scheduler.rs` (additive, cashu-gated), `util.rs`, `config/`.*

### TA-2 · `take_*` escrow request
Add the Cashu branch to `take_sell_action` / `take_buy_action` and the
`show_cashu_escrow_request` helper, so a taken order asks the seller to lock
instead of to pay a hold invoice (upgraded in `#832` to emit
`Payload::CashuEscrowRequest` once `mostro-core ≥ 0.18.0` lands). Completes the
lock flow end-to-end with TA-1.
TA-2 also **unblocks `NewOrder`** in `dispatch_cashu` (routing it to
`handle_message_action_no_ln`, per the CF-5 action-ownership matrix): order
creation touches no escrow, but unblocking it any earlier than the take flow
would populate the book with untakeable orders — the orphan-order hazard
CF-5's rationale warns about. Creatable and takeable ship together.
Until the post-lock tracks and revenue store land (Decision 2B), that routing
sits behind the entry gate: `NewOrder`, `TakeBuy`, `TakeSell` and
`AddCashuEscrow` are refused with `CantDo(InvalidAction)` unless
`[cashu].unsafe_allow_incomplete_trades` is set (development only; see
[`01-fundamentals.md`](./01-fundamentals.md) §6, *Entry gate until the post-lock
tracks land*).
*Depends on CF-1, CF-5 (and TA-1 for a full e2e test). Conflict surface:
`take_sell.rs`, `take_buy.rs`, `util.rs` — Track-A-owned.*

### TA-3 · Restore / monitor in-flight locks (optional, recommended)
On startup in cashu mode, use `db::find_locked_cashu_orders` to re-hydrate
in-flight escrows (and optionally re-`check_state` them), mirroring the
`find_held_invoices` resubscribe the Lightning path does. Keeps locked escrows
visible across restarts and surfaces approaching locktimes to the operator
(log/health) — it never sends buyer-facing locktime DMs (client responsibility,
Decision 4).
*Depends on CF-4, CF-5. Conflict surface: `main.rs`/restore module — small,
additive, cashu-gated.*

---

## 7. Issues table — sequential vs parallel

| ID | Title | Depends on | Parallel with | Conflict surface | Risk |
|----|-------|-----------|---------------|------------------|------|
| **TA-1** | `add_cashu_escrow_action` handler (validate + atomic lock + notify; Decision 4 PR adds `CashuLockProof` to `CashuEscrowLocked`) | CF-2, CF-3, CF-4, CF-5 | TA-2 (until e2e) | new `src/app/add_cashu_escrow.rs` | Medium (crypto + state) |
| **TA-1f** | Fee token `1A + F1` (`verify_fee_token`, `fee_locktime_margin_hours`, persistence/anti-reuse, deferred pending-redeem job, `Payload::CashuEscrowRequest`, open-mint `warn!`) | `mostro-core ≥ 0.18.0`, CF-2, TA-1, TB-1, `#1136`, `#831` | Track B/C/D (rebase on shared files) | `add_cashu_escrow.rs`, `cashu/mod.rs`, `migrations/`, `db.rs`, `scheduler.rs`, `util.rs`, `config/` | Medium (crypto + revenue) |
| **TA-2** | `take_sell`/`take_buy` Cashu escrow request | CF-1, CF-5 | TA-1 | `take_*.rs`, `util.rs` | Low-Medium |
| **TA-3** | Restore/monitor in-flight locked escrows (operator log/health) | CF-4, CF-5 | TA-1, TA-2 | `main.rs`/restore (additive) | Low |

**Sequencing:** TA-1 and TA-2 can be developed in parallel (different files) and
merged in either order; the **end-to-end** lock test needs both, so whichever
merges second carries the e2e test. TA-3 is independent and can land any time
after CF-4 + CF-5. Relative to other tracks, **all of Track A is parallel with
Tracks B/C/D** — it only edits its own files plus the pre-wired CF-5 stub.

---

## 8. Definition of Done

1. A `cashu`-mode node, after an order is taken, asks the seller to lock a 2-of-3
   escrow (`Payload::CashuEscrowRequest`, `mostro-core ≥ 0.18.0`) and accepts a
   valid `AddCashuEscrow`, advancing `WaitingPayment → Active` and notifying the
   buyer with `CashuEscrowLocked` carrying `Payload::CashuLockProof` (complete
   escrow token, Decision 4) — verified end-to-end against the CF-3 mint.
2. Every rejection path returns the correct `CantDoReason` and leaves the order
   unchanged (wrong sender, wrong status, wrong mint, pubkey mismatch, malformed
   token, mint unavailable, double-spent, replay, **missing, mis-valued,
   short-`locktime` or wrong-`refund` `fee_token` when `order.fee > 0`, or an
   unexpected `fee_token` when `order.fee == 0`**).
3. The lock is atomic and idempotent: a concurrent submission matches zero rows
   and is a safe no-op, a sequential retry of an already-locked escrow replays
   the notifications (including `Payload::CashuLockProof`) instead of being
   rejected (§4 step 3b), the same token is never escrowed by two orders (§4
   step 6b), and **the fee token is never redeemed twice**.
3b. The seller-funded `1A` fee token (`2 * order.fee`, P2PK to `P_M` with
   `fee_locktime >= escrow_token.locktime + cashu.fee_locktime_margin_hours` and
   `refund = [P_S]`) is validated and persisted at lock and redeemed **only**
   when the order reaches `Success` or `CompletedByAdmin` (`F1`, §4A). Mostro's
   total revenue equals the Lightning-mode `2 * order.fee` minus any NUT-02 input
   fee the mint charges on the fee-token swap (`net_fee_sats`,
   `06-revenue-store.md` §5.1); revenue storage and
   dev-fee payout (`D1`) are specified in
   [`06-revenue-store.md`](./06-revenue-store.md). Open-mint nodes
   (`mint_urls = []`) with `mostro.fee > 0` are permitted and log a startup
   `warn!` explicitly explaining both *dust* and **fee evasion on
   seller-operated mints**. The refund-on-non-success obligation (unredeemed
   path only under `F1`) is documented for Tracks C/D.
3c. The fee token and `cashu_escrow_locktime` are persisted in the same atomic
   write as the lock, so a deferred `F1` redeem interrupted by a crash or mint
   outage is retried by the scheduler (with durable pre-swap NUT-13 recovery per
   [`06-revenue-store.md`](./06-revenue-store.md) §5.1) until
   `cashu_fee_redeemed_at` is stamped; and the same fee token is never accepted
   for two orders (`cashu_fee_proofs` uniqueness) — both verified by tests
   (§6 TA-1f).
4. With Cashu disabled, behaviour is identical to `main`; existing tests pass
   unmodified.
5. `cargo fmt --check`, `clippy -D warnings`, `cargo test`, and the mint-backed
   integration tests are green.

---

## 9. Principles inherited from Fundamentals

All four merge gates from [`01-fundamentals.md`](./01-fundamentals.md) §2 apply
unchanged: off-by-default & behaviour-preserving, atomic & shippable, additive
only, and inert-until-enabled. One reviewed exception to "no schema change":
TA-1f ships the fee-persistence migration (§4A) — additive columns plus one new
table, both unreachable while Cashu is off. Track A otherwise adds behaviour
**only** inside the cashu branch; the Lightning lock/funding path is
untouched.

---

## 10. Cross-track obligations (contract summary)

Obligations Track A *defines* but other PRs *execute* — each owning track's
Definition of Done must reference its row:

| Obligation | Defined in | Executed by |
|------------|-----------|-------------|
| Fee refund on every non-success path (`2 * order.fee` to `P_S`; unredeemed path only under `F1`) | §4A | Tracks C/D + integration |
| Revenue store: lazy per-mint wallet (independent NUT-13 seed), `F1` redeem, `D1` dev-fee melt, operator withdrawal | §4A | [`06-revenue-store.md`](./06-revenue-store.md) |
| Persisted `cashu_escrow_locktime` column (+ `NULL` backfill/fallback) | §4B | Track B (`TB-1`) & `#832` |
| `FiatSent` rejected when remaining locktime < `escrow_settlement_margin_days` | §4B | Track B (`TB-1`) |
| Dispute-near-locktime solver alert (`cashu_escrow_locktime` hard deadline) | §4B | Track D (`TD-2`) |
| Locked-escrow monitor (operator log/health only) | §4B | TA-3 (`#831`) |
| Buyer-facing preventive `locktime` warnings | §4B (Decision 4) | Clients (`mostro-cli` / Mostro Mobile) — never the daemon |
| `dispatch_cashu` action→owner matrix (no ownerless actions) | 01 §6 (CF-5) | every track |

---

## 11. Gaps found while writing this track (feedback into Fundamentals)

Writing Track A surfaced the following — fold these into the fundamentals spec
**before** freezing it:

### G-1 · `dispatch_cashu` must route to per-action handlers, not an in-`app.rs` match
**Problem.** Fundamentals CF-5 describes `dispatch_cashu` as a `match` (in
`app.rs`) that returns `InvalidAction` for blocked actions. If every track later
edits its arm of that match, `app.rs` becomes a **cross-track merge-conflict
hotspot** — breaking the "tracks edit disjoint files" guarantee.

**Fix (update CF-5).** Apply the "stub every integration point in foundation"
principle, but keep CF-5 inside its **own** files. In CF-5:
- `run_cashu`'s `dispatch_cashu` maps **every** trade action to
  `CantDo(InvalidAction)` by default — a single central **dispatch stub** in
  CF-5-owned `app.rs`, which is what keeps cashu mode inert. This default is the
  frozen seam; tracks do not edit it.
- create `src/app/add_cashu_escrow.rs` with a stub `add_cashu_escrow_action`
  returning `InvalidAction` — the one new integration point that has no existing
  owner.

CF-5 does **not** add `is_cashu_enabled()` guards to the existing trade handler
files (`take_*`, `release`, `cancel`, `admin_*`). Those files are **track-owned**
(e.g. `take_*` is Track-A-owned per §7), so guarding them from CF-5 would
reintroduce the very cross-track overlap this fix avoids. Instead, each track adds
its **own** handler's cashu branch and wires that handler into `dispatch_cashu`
when it implements it — replacing the default `InvalidAction` for exactly the
actions it owns. The §6 allow-list (`Orders`, `LastTradeIndex`, `UserInfo`, `RestoreSession`,
`TradePubkey` → `no_ln`) is unaffected — only the *mechanism* for the
blocked/escrow actions changes. The complete **action→owner matrix** now lives
in fundamentals §6 (CF-5): no blocked action may be left without an owner or an
explicit permanently-blocked decision — otherwise the tracks can complete and
still leave cashu mode unable to trade (e.g. an ownerless `NewOrder`).

### G-2 · `expected_amount` / fee policy — PROPOSED (Decision 1: `1A + F1 + D1`, pending approval in `#1176`)
**Problem.** `verify_escrow_token` needs an `expected_amount`, but whether the
locked token includes the Mostro fee (and who bears it) was undecided — the arch
doc listed Cashu fee collection as open.

**Proposed resolution (Decision 1 — `1A + F1 + D1`, pending approval in `#1176`).** **Option 2 — funder pays at lock,
with `1A` locktime/refund, deferred `F1` redeem, and `D1` revenue store** (§4A).
The escrow token locks `order.amount` exactly (no fee folded in — folding fails
because the buyer redeems the token freely with `SIG_INPUTS`). The **whole**
Mostro fee (`2 * order.fee`, both halves) is funded by the seller as a
**separate `1A`** P2PK-1-of-1-`P_M` token carrying
`fee_locktime >= escrow_token.locktime + cashu.fee_locktime_margin_hours`
(default `24`, published in kind 38385) and `refund = [P_S]` (`n_sigs_refund = 1`)
in the same `AddCashuEscrow`. The daemon validates and persists it at lock, and
**redeems it only when the order reaches `Success` or `CompletedByAdmin` (`F1`)**
— never at lock. This keeps total revenue and dev-fee accounting identical to
Lightning while eliminating the *redeemed* refund path in Track C; the only
shift is that the seller bears the buyer's half too.

**Cost.**
- `CashuLockProof.fee_token: Option<String>` already shipped in `mostro-core
  0.14.0` (current `0.17.5`); `Payload::CashuEscrowRequest` lands in
  **`mostro-core ≥ 0.18.0`** (Decision 5) so `WaitingSellerToPay` carries the
  fee amount, `min_escrow_locktime_days`, and `fee_locktime_margin_hours`
  without bloating `SmallOrder`.
- The TA-1f (`#832`) fee-persistence migration (crash-safety + cross-order
  `cashu_fee_proofs` anti-reuse, §4A) and the deferred pending-redeem job.
- The lazy per-mint revenue store and NUT-05 Melt dev-fee pipeline (`D1`),
  specified in [`06-revenue-store.md`](./06-revenue-store.md) (Mostro's own
  earned revenue only; user escrow funds stay strictly non-custodial).
- Refund of the unredeemed fee on non-success paths is an obligation handed to
  Tracks C/D (§10), backed by the `1A` self-service `refund = [P_S]` fallback
  once `fee_locktime` passes.

### G-3 · Confirm the take-flow status the CAS expects
**Problem.** The CF-4 CAS takes `expected_status`/`new_status`. Track A assumes
`WaitingPayment → Active`. CF-5/Track A must confirm the take flow actually leaves
a Cashu order in `WaitingPayment` (and not `WaitingBuyerInvoice`, which is skipped
in Cashu mode).

**Fix.** Pin the exact status the Cashu take flow sets in TA-2, and pass the
matching pair to the CAS. No new fundamentals surface needed — just an agreed
constant.

**Protocol sufficiency (`mostro-core 0.17.5` / `≥ 0.18.0`):** `mostro-core
0.17.5` already provides `AddCashuEscrow`, `CashuLockProof` (including
`fee_token`), `CashuEscrowLocked`, and the needed `CantDoReason`s — enough for
TA-1, TA-2, and the Decision 4 `CashuEscrowLocked` payload PR. **`mostro-core ≥
0.18.0`** adds `Payload::CashuEscrowRequest` (Decision 5), which `#832` (TA-1f)
adopts in `show_cashu_escrow_request`. On the daemon side, Track A adds
`CashuClient::verify_fee_token`, the `cashu_escrow_locktime` column (introduced
in `TB-1` and preserved by `#832`), and the deferred `F1` fee-redeem job backed
by [`06-revenue-store.md`](./06-revenue-store.md) (`D1`).
