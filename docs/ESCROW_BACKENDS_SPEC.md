# Escrow Backends — Implementation Spec

**Status:** Proposed, nothing implemented · **Tracking issue:** #1204 ·
**Base reviewed:** `main` at `2ce4f96`

This document specifies how `mostrod` becomes agnostic to the escrow backend:
Lightning (LND), Cashu and any future backend sit behind one interface, and a
node changes from one to another through maintenance mode. Each task below is
meant to be one small pull request.

It supersedes §4.7 of [`cashu/01-fundamentals.md`](./cashu/01-fundamentals.md)
(keep `EscrowBackend` shaped like a hold invoice and branch handlers on
`escrow_mode`). It does not reopen the six closed decisions of #1176, nor §4.1
of that document: a node still runs exactly one backend.

---

## 1. Goal

Running a Mostro node should not require managing Lightning channels. Cashu is
the first way to remove that; others may follow. Each must be an addition to
the daemon, not another set of branches through it.

**Success criterion.** A new backend touches only:

1. its own module, `src/escrow/<name>/`;
2. its configuration section and one arm in the factory;
3. the contract test suite, which must also run against it.

If its users fund an escrow in a way the protocol cannot express, it also needs
a `mostro-core` message and client support. No refactor of the daemon removes
that cost.

### 1.1 Out of scope

- Two backends active at once, or a backend chosen per order.
- Implementing a new backend, including Fedimint (#1141).
- Anti-abuse bonds on Cashu.
- New order statuses, or any change to the wire protocol.

---

## 2. Principles (merge gates)

1. **Lightning behaviour does not change** in phases 0–4 and 6. Phase 5 adds
   one refusal to start, in a case that strands funds today.
2. **`main` stays releasable** after every pull request.
3. **Move or change, never both** in one pull request.
4. **Assertions are not edited.** Test doubles may change when a type they use
   changes; what a test asserts may not. A wrong assertion is fixed in its own
   pull request.
5. **Payout claiming and reconciliation are moved, not rewritten.** That code
   prevents double payments.
6. **No speculative surface.** The interface contains only what Lightning or
   Cashu uses.

---

## 3. Where `main` is today

| Finding | Where | Consequence |
|---|---|---|
| `EscrowBackend` has the shape of a hold invoice | `src/escrow.rs` | `CashuBackend` can only be a stub |
| LND gRPC types are used in 19 files outside `src/lightning/` | handlers, scheduler, bonds, health, RPC | Handlers reason in LND's vocabulary |
| 23 calls to `LndConnector::new()` in production code outside `src/lightning/` | `src/scheduler.rs`, `src/util.rs`, `src/main.rs`, `src/app/release.rs`, `src/app/bond/`, `src/app/health/` | No other node can be injected |
| Nine partial traits | `EscrowBackend`, `CancelLightning`, `SettleLightning`, `HoldInvoiceProbe`, `BondInvoiceLookup`, `PayoutSender`, `PayoutStatusLookup`, `OrderInfoLightning`, `RouteProbe` | The seams exist, repeated and without a common design |
| Cashu is separated by `is_cashu_enabled()` and a second loop | `src/main.rs`, `src/app.rs`, `src/scheduler.rs`, `src/app/take_buy.rs`, `src/app/take_sell.rs`, `src/app/bond/flow.rs` | Every backend would add a branch in each place |
| The boot guard only compares LND identities | `src/main.rs`, `src/app/maintenance.rs` | A change of backend is not guarded (§6.1) |

---

## 4. Central idea

The mistake to avoid is an interface that pretends every escrow is the same.
Backends differ in **who can move the funds**:

| Question | Lightning (LND) | Cashu 2-of-3 |
|---|---|---|
| How is it funded? | The seller pays an invoice `mostrod` creates | The seller builds a token and sends it to `mostrod` |
| Who releases? | `mostrod` alone, with the preimage | The seller signs for the buyer; `mostrod` signs only in a dispute |
| Who pays the buyer? | `mostrod`, with a separate payment that can fail | Nobody: the buyer redeems |
| Who collects the fee? | It stays in the node | `mostrod` redeems a separate token at the end |
| What happens at the deadline? | The HTLC returns to the seller | The seller can reclaim alone |

The engine returns these differences as **data**. A handler reacts to the
result, never to the name of the backend.

---

## 5. Architecture

```text
 handlers · scheduler · admin RPC · health
        │                      │
        ▼                      ▼
  EscrowEngine            payout service ──► only when the result says the daemon pays
        │                      │
   ┌────┴─────┬───────┐        │
   ▼          ▼       ▼        │
Lightning   Cashu   future     │
   │          └─► CashuMints   │
   └─► HoldInvoices ◄── bonds  │
       Payments ◄──────────────┘
       NodeStatus
          ▲
     LND adapter (the only code that knows fedimint_tonic_lnd)
```

- **`EscrowEngine`** is the escrow of one order. Handlers use only this.
- **Lightning ports** (`HoldInvoices`, `Payments`, `NodeStatus`) are what a
  Lightning node offers. The Lightning engine, payouts and bonds use them.
  Another hold-invoice provider implements only the ports and reuses the whole
  Lightning engine.

### 5.1 `EscrowEngine`

A sketch. Names and signatures are frozen only at the checkpoint of phase 4.

```rust
#[async_trait]
pub trait EscrowEngine: Send + Sync {
    fn kind(&self) -> EscrowKind;
    fn capabilities(&self) -> Capabilities;

    /// What the seller must be asked for in order to fund the escrow.
    async fn open(&self, terms: &TradeTerms) -> Result<Funding, EscrowError>;

    /// Validate funding the user sends (Cashu). Lightning: `Unsupported`.
    async fn accept_funding(
        &self,
        terms: &TradeTerms,
        proof: FundingProof,
    ) -> Result<EscrowRef, EscrowError>;

    /// Move the funds towards the buyer, or back to the seller.
    async fn release(&self, escrow: &EscrowRef, by: Authority) -> Result<Resolution, EscrowError>;
    async fn refund(&self, escrow: &EscrowRef, by: Authority) -> Result<Resolution, EscrowError>;

    /// Called once the order has completed. Cashu redeems the fee token here
    /// (#1176, Decision 1). Lightning: nothing to do.
    async fn finalize(&self, escrow: &EscrowRef) -> Result<(), EscrowError>;

    async fn state(&self, escrow: &EscrowRef) -> Result<EscrowState, EscrowError>;
    async fn deadline(&self, escrow: &EscrowRef) -> Result<Option<Deadline>, EscrowError>;
}

pub enum Funding {
    PayInvoice { bolt11: String, escrow: EscrowRef },
    SubmitProof { request: FundingRequest },
}

pub enum Resolution {
    /// The funds have moved.
    Done { payout: PayoutDuty },
    /// They had already moved: a retry is not an error.
    AlreadyDone { payout: PayoutDuty },
    /// `mostrod` has done its part and somebody else must act. `artifact` is
    /// what has to reach them, such as a signature.
    AwaitingParty { party: Party, artifact: Option<Artifact> },
}

pub enum PayoutDuty { DaemonPays, PartyRedeems, None }

/// Who authorises the move. The engine decides whether that is enough.
pub enum Authority { Seller, Cooperative, Solver, Timeout }
```

### 5.2 Contract

1. **Errors separate "nothing happened" from "unknown"** (`Rejected` and
   `Unknown`). A timeout while settling is `Unknown`: the caller asks `state`
   before it tries again.
2. **`release`, `refund` and `finalize` are idempotent.**
3. **The engine never touches** order statuses, the database or Nostr. It moves
   or verifies funds; the caller decides the rest.
4. **Handlers never read `kind()`.** Only the factory, configuration, the info
   event, the boot guard and logs may.
5. **Secrets do not leak.** Preimages, tokens and signatures appear neither in
   `Debug` output nor in errors.

### 5.3 Capabilities

They validate the configuration and decide which jobs start. They are not a way
to hide an `if cashu` in a handler.

```rust
pub struct Capabilities {
    pub bonds: bool,                   // needs HoldInvoices
    pub daemon_pays_buyer: bool,       // starts payout and reconciliation jobs
    pub daemon_resolves_alone: bool,   // false on 2-of-3
    pub deadline_clock: DeadlineClock, // Blocks | Time
}
```

"Bonds and Cashu are mutually exclusive" stays true, but is derived from
`bonds`.

### 5.4 Events

Today each order opens its own subscription, and `invoice_subscribe`
(`src/util.rs`) translates LND states. Engines will publish neutral events
(`Funded`, `Released`, `Refunded`, `Expired`) on one channel with one consumer,
which calls the flows in `src/flow.rs`. Lightning feeds it from invoice
subscriptions, Cashu by polling the mint.

Events **may repeat or be lost**. `state()` is the truth, and reconciliation at
boot and on a timer closes the gaps.

### 5.5 Persistence

No table is added and no data moves. `hash`, `preimage` and the `cashu_*`
columns stay the source of truth for their backends. Because a node never holds
orders of two backends (§6), nothing has to record which backend owns an order.

A future backend stores its data in a table of its own, not in new columns of
`orders`.

The one new value is `escrow_backend` in the existing `daemon_state` table: the
backend the node last ran with.

---

## 6. Changing backend

**A node changes backend only when no order is left unfinished.** There is no
drain in which the old backend runs beside the new one.

This extends [`MAINTENANCE_MODE_LN_MIGRATION.md`](./MAINTENANCE_MODE_LN_MIGRATION.md),
which already does this from one LND node to another.

### 6.1 What is missing today

| Gap | Effect |
|---|---|
| The Cashu boot path returns before the node-identity guard runs | A node goes from LND to Cashu with Lightning escrow still open |
| `drain_counters` finds escrow through `orders.hash` | An order funded with a Cashu token is not counted |
| A settled order whose payout failed, and a bond payout not yet sent, count as drained | True for another LND, which can pay them. False for a backend without Lightning |
| Pending orders do not block | A Lightning order names no mint, so a Cashu node cannot serve it |
| The admin RPC does not start in Cashu mode | Maintenance cannot be turned on or off there. A node drained on LND stays in maintenance after it restarts on Cashu |

### 6.2 When a node is empty

`GetMaintenanceStatus` keeps `drained`, with its current meaning for LND → LND.
It gains `ready_for_backend_change`, which is true when all of these are zero:

- orders in any non-terminal status, `pending` included, whatever their
  `failed_payment`;
- bonds that hold an HTLC;
- bond payouts owed, sent or not. A `failed` bond counts while its claim window
  is open, because a new invoice from the winner returns it to `pending-payout`;
- dev fee payments claimed or in flight;
- Cashu fee tokens still to be settled, whatever the status of their order: due
  for collection on a completed order, or owed back to the seller on a cancelled
  one, whether or not the refund was claimed.

A fee token stops counting when it is redeemed, when it is refunded, or when its
own `fee_locktime` passes. From then on the seller can reclaim it alone
(#1176, Decision 1) and nothing records that they did, so counting it any longer
could block the node forever. The columns arrive with #832 and `TC-1`, and the
counter with them (tasks 7.3 and 7.5).

Dev fees that are due but not yet attempted are reported and do not block. No
user is owed them. `failed` bonds past their claim window are reported too: the
operator pays them by hand from any wallet, and the row stays as the record.

The list of terminal statuses must be the single, mode-aware source that
Decision 3 of #1176 asks for. `SettledByAdmin` is not terminal on Cashu.

### 6.3 Boot guard

It runs before any backend is connected and reads only the database.

| Stored backend | Configured backend | Unfinished work | Result |
|---|---|---|---|
| none | any | none | Record it, start |
| none | matches all the unfinished work | some | Record it, start |
| none | differs from any of it | some | **Refuse**, print the counters |
| same | same | any | Start |
| different | — | none | Record it, enter maintenance, start |
| different | — | some | **Refuse**, print the counters |
| unknown to this binary | — | any | **Refuse** |

"None" is a node upgrading to the first version with this guard. "Unfinished
work" is everything §6.2 counts, not only open orders: a payout can still be
owed when every order is terminal. Each item says which backend it belongs to.
A bond and its payout are always **Lightning**. An order, `pending` and unfunded
ones included, and its dev fee or fee token are:

- **Cashu** if the order has `cashu_mint_url` or `cashu_escrow_token`. The mint
  is stored when the order is created, before any funding.
- **Lightning** otherwise. A Lightning node rejects an order that names a mint,
  and `hash` only appears once the order is taken.

The node refuses to start when its unfinished work belongs to different
backends, or when one order carries both `hash` and Cashu data. No configuration
is accepted then: the operator finishes the work of one backend with the release
that was running before, and upgrades afterwards.

The recorded value changes only when the node is allowed to start, so going
back to the old configuration always works.

**There is no override.** `allow_node_change` keeps its meaning for LND → LND
and does not apply here.

An operator who lost the LND node first follows the disaster recovery of
`MAINTENANCE_MODE_LN_MIGRATION.md`. What is still owed to users then falls in
two groups:

- **Never sent, or failed for certain** (no `payout_payment_hash`): settled
  orders with `failed_payment`, and bond payouts. That procedure leaves them
  out, because another LND can pay them, but they block a backend change.
  Either start `mostrod` against another LND node, in maintenance, and let its
  jobs pay, or pay them by hand.
- **Sent, result unknown** (`payout_payment_hash` set). Only the lost node knew
  the result, so these are always closed by hand.

Waiting is not always enough on another LND node. An order that has used up
`payment_attempts` is no longer retried: the buyer has to send a new invoice,
which resets the count, or be paid by hand. If the buyer does not answer, the
order stays open and the node cannot change backend yet. A bond payout needs the
winner's invoice; unclaimed, it becomes `forfeited` when its claim window ends.

**By hand** means with the daemon stopped, in this order: confirm with the
recipient that no earlier attempt arrived, pay what is owed from any wallet, keep
the proof, and mark the row terminal (`completed-by-admin` for an order,
`slashed` for a bond). If an earlier attempt did arrive, skip the payment. If it
cannot be confirmed either way, neither pay nor close the row.

### 6.4 Operator procedure

1. Announce the window. The longest wait is `max_expiration_days` plus any open
   dispute.
2. `SetMaintenanceMode{enabled: true}`. New orders and takes are refused.
3. Poll `GetMaintenanceStatus` until `ready_for_backend_change`. Pending orders
   expire, or are cancelled with `CancelOrder`. Disputes are resolved.
   **Keep the old backend online throughout.**
4. Stop `mostrod` and back up `mostro.db`.
5. Change the backend in `settings.toml`.
6. Start. The node is in maintenance, whatever the flag was.
7. Check the info event and the connection to the new backend.
8. `SetMaintenanceMode{enabled: false}`, then complete one small test trade.
9. Only now retire the old backend.

---

## 7. Phases

Sizes are relative: S, M, L. Tasks in a phase are in order unless noted.

### Phase 0 — Safety net (S)

Can start now. It only adds tests and documentation.

- [ ] **0.1** Characterization tests for release: success, failed payout, retry,
      repeated release.
- [ ] **0.2** The same for cooperative cancel, `admin-settle`, `admin-cancel`
      and the escrow deadline.
- [ ] **0.3** The same for restart with a held invoice and with a payout in
      flight.
- [ ] **0.4** Note in `cashu/01-fundamentals.md` §4.7 and `cashu/README.md` that
      this spec supersedes it. After #1177.

**Done when** each flow above has a test that passes on `main`, and known
defects they pin are linked to their issue.

### Phase 1 — Neutral types (M)

Starts once the pull requests of §8.1 are merged or closed.

- [ ] **1.1** Own types for invoice state, payment status, failure reason and
      node information, converted inside `src/lightning/`.
- [ ] **1.2** Replace the LND types in handlers: `src/app.rs`,
      `src/app/release.rs`, `src/app/cancel.rs`, `src/app/add_invoice.rs`,
      `src/app/admin_*.rs`.
- [ ] **1.3** Replace them in `src/scheduler.rs`, `src/util.rs` and
      `src/app/dev_fee.rs`.
- [ ] **1.4** Replace them in `src/app/bond/`, `src/app/health/` and `src/rpc/`.
- [ ] **1.5** CI check that fails when `fedimint_tonic_lnd` appears outside
      `src/lightning/`.

**Done when** 1.5 is green with no exceptions.

### Phase 2 — Lightning ports (M)

- [ ] **2.1** `HoldInvoices`. Absorbs `CancelLightning`, `SettleLightning`,
      `HoldInvoiceProbe`, `BondInvoiceLookup` and the methods of
      `EscrowBackend`.
- [ ] **2.2** `Payments`. Absorbs `PayoutSender`, `PayoutStatusLookup`,
      `RouteProbe`. It stays the **single** way out for sats, so the gate that
      [`PAYMENT_CIRCUIT_BREAKER.md`](./PAYMENT_CIRCUIT_BREAKER.md) puts in
      `send_payment` keeps covering every payment.
- [ ] **2.3** `NodeStatus`: identity, sync state, height, channel facts.
- [ ] **2.4** `OrderInfoLightning` and the remaining signatures.

One trait per pull request where possible.

**Done when** no function outside `src/lightning/` and the boot code takes an
`LndConnector`.

### Phase 3 — Injection (M)

- [ ] **3.1** Establish what happens to a shared client when LND restarts.
      Connecting on every use may be hiding outages today. The result is written
      in this document before 3.2.
- [ ] **3.2** Factory that builds the ports once and places them in
      `AppContext`.
- [ ] **3.3** Handlers and bonds use them instead of `LndConnector::new()`.
- [ ] **3.4** Scheduler, health and RPC do the same. Covers the connection half
      of #813.

No global `Mutex` around the client: one slow payment would block every other
order. The connector is cheap to clone; clone it per operation.

**Done when** only the factory connects.

### Phase 4 — Lightning engine (L)

- [ ] **4.1** `EscrowEngine` and its types, `FakeEscrow` for tests, and the
      contract suite of §5.2.
- [ ] **4.2** `LightningEscrow` on the ports, passing the suite. Not wired.
- [ ] **4.3** Release uses the engine.
- [ ] **4.4** `admin-settle` and `admin-cancel` use it.
- [ ] **4.5** Cooperative cancel uses it.
- [ ] **4.6** Funding uses it (`take-buy`, `take-sell`, `add-invoice`).
- [ ] **4.7** The escrow deadline uses it.
- [ ] **4.8** Remove `EscrowBackend` and `CashuBackend`.
- [ ] **4.9** **Checkpoint.** On a branch that is not merged, implement Cashu
      release and dispute on the engine, including the fee token and the
      administrative close after the locktime (#1176, Decisions 1 and 6). If a
      handler has to know it is Cashu, the trait is wrong and is corrected here.

**Done when** handlers depend only on `EscrowEngine`, and the checkpoint result
is recorded in #1204 with the final trait.

### Phase 5 — Backend change (M)

5.1–5.3 depend on no other phase and can land early. 5.4 needs phase 3 and 5.5
needs 4.4. The guard is split between 5.3 and 5.4 so that the refusals, which
protect funds, do not wait for the RPC, and no node is put in maintenance before
its operator can lift it.

- [ ] **5.1** Single mode-aware list of terminal statuses (#1176, Decision 3).
- [ ] **5.2** Counters of §6.2 and `ready_for_backend_change` in
      `GetMaintenanceStatus`.
- [ ] **5.3** `escrow_backend` in `daemon_state` and the boot guard of §6.3, for
      both boot paths, with one test per row of the table and per rule that
      classifies unfinished work. Until 5.4, a change that is allowed does
      **not** force maintenance, and a change to Cashu is refused while the
      operator's maintenance is on, because nothing could lift it there. The
      error says to lift it on the old backend just before stopping; the guard
      still refuses if an order came in meanwhile.
- [ ] **5.4** Start the admin RPC in every mode, at least with the maintenance
      calls. In the same pull request, an allowed change starts in maintenance
      and the temporary refusal of 5.3 is removed.
- [ ] **5.5** `CancelOrder` and `SettleOrder` over RPC through the engine, so
      that a Cashu node can be emptied too.
- [ ] **5.6** Runbook of §6.4 and the recovery of §6.3 in `LIGHTNING_OPS.md` and
      `RPC.md`. After 5.4, which its last steps need.

**Done when** a regtest node goes LND → Cashu → LND by the runbook, and refuses
each change while an order is open. The way back needs phase 7 to test with
funded Cashu orders.

### Phase 6 — Events and one loop (M)

- [ ] **6.1** Neutral event channel and its consumer.
- [ ] **6.2** Lightning publishes to it; `invoice_subscribe` is removed.
- [ ] **6.3** Reconciliation at boot and on a timer. This is where #1078 is
      fixed, in its own pull request.
- [ ] **6.4** Scheduler jobs start according to `Capabilities`.
- [ ] **6.5** `run` and `run_cashu` become one loop.

**Done when** there is one loop and no backend check in the scheduler.

### Phase 7 — Cashu on the engine (L)

This is the remaining daemon work of #1176, whose checklist stays authoritative.
It can run beside phases 5 and 6 once the checkpoint has passed.

- [ ] **7.1** Move the existing lock behind `accept_funding`.
- [ ] **7.2** `FiatSent` guard of `TB-1`, and `TB-2`: release and its watcher.
- [ ] **7.3** #832: fee token, collected in `finalize`. Adds the fee tokens due
      for collection to the counters of §6.2, with a test that they block a
      change and stop blocking after `fee_locktime`.
- [ ] **7.4** `TD-2` and the locktime guardian.
- [ ] **7.5** `TC-1`: cooperative cancel. Adds the fee refunds owed to the same
      counters, including those not yet claimed.
- [ ] **7.6** `TD-3`: resolution by a solver.
- [ ] **7.7** Remove `is_cashu_enabled()` from handlers.

**Done when** Cashu passes the contract suite and no handler checks the mode.
Opening the entry gate remains governed by Decision 2 of #1176.

### Phase 8 — Guide (S)

- [ ] **8.1** `docs/ADDING_AN_ESCROW_BACKEND.md`.
- [ ] **8.2** Review the trait and remove what nobody uses.

**Done when** someone who did not take part can follow the guide to a backend
that passes the contract suite.

---

## 8. Coordination with open work

### 8.1 Merge or close before phase 1

| Pull request | Why it comes first |
|---|---|
| #1155 (closes #1139) | Touches `src/escrow.rs`, `src/flow.rs`, the scheduler and most handlers |
| #1178 (part of #1163) | `src/app/release.rs` |
| #1198 | `src/app/bond/`, `src/app/cancel.rs` |
| #1136 | The Cashu lock; #1176 already puts it first |
| #831 | `src/main.rs`, `src/db.rs`, Cashu restore |
| #1177 | Rewrites the Cashu specs that task 0.4 annotates |

**#832** is not a blocker. It is stacked on #831 and belongs to Wave 3 of #1176:
task 7.3. **#1024** and **#1025** are a stack that touches `release.rs` and the
scheduler; if they are not in by phase 4, they rebase.

### 8.2 Cashu work

| Continues now | Waits for the checkpoint (4.9) |
|---|---|
| Step 0, #1136, #831 | `FiatSent` guard of `TB-1` |
| Decision 4 pull request | `TB-2` |
| `mostro-core` 0.18, protocol book, clients | `TC-1` |
| `TB-1` migration and configuration | `TD-2`, `TD-3` |
| `TC-2`, `TD-1` | Locktime guardian |

---

## 9. Does it fit other backends?

A paper check, not a plan. Rows marked * come from reading documentation or
code, without running it.

| Backend | `open` | `release` | Buyer payout | Fit |
|---|---|---|---|---|
| LND | `PayInvoice` | `Done` | `DaemonPays` | Yes |
| Cashu 2-of-3 | `SubmitProof` | `AwaitingParty` | `PartyRedeems` | Yes, to be proven at 4.9 |
| Alby Hub over NWC * | `PayInvoice` | `Done` | `DaemonPays` | Likely: ports only |
| Fedimint * | `SubmitProof` | to be confirmed | `PartyRedeems` | Likely; compare with #1141 |
| phoenixd * | — | — | — | Not as escrow: it has no hold invoices |

---

## 10. Risks

| Risk | Mitigation |
|---|---|
| Breaking the path that moves real money | Phase 0 first; small pull requests; the `ortsom/money-path` check; a regtest run with LND before each release |
| Paying twice, or losing a payment | Principle 5; `Unknown` is never retried blindly |
| A trait designed for imaginary backends | Principle 6; the checkpoint uses the second real backend |
| Long branches in conflict | §8.1 first; one phase at a time in the shared files |
| Delaying Cashu | Only the tasks in the right column of §8.2 wait |
| A node that never empties because of one order | Disputes are closed by a solver and pending orders by the operator; the status shows what is left |
