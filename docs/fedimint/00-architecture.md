# Fedimint Escrow — Architecture

This document describes how `mostrod` can hold trade escrow in a Fedimint federation, using the [Fedimint escrow module](https://github.com/fedimint/fedimint-escrow), a standalone repository under the Fedimint organization that will be released along with Fedimint v0.14.0. The design is written against that release, and its digest test vectors move with it. Mostro acts only as a coordinator and arbiter: it never holds ecash and never submits a transaction that moves funds.

It is a design document. It adds no code and changes no behavior. The engineering plan is in [`01-fundamentals.md`](./01-fundamentals.md), and the trade flows (lock, release, cancel, dispute) get their own track documents afterwards.

## Context & Motivation

Fedimint escrow is an additional, opt-in escrow mode. A node runs in one escrow mode at a time. In Fedimint mode the node does not need a Lightning node.

### Use Cases

1. **Communities that already run a federation.** A Fedimint federation is community custody: a group of guardians holds the funds and its members hold ecash there. A Mostro node that serves such a community can let trades settle inside the federation they already trust.
2. **Disputes with a record and a deadline.** When a party engages the arbiter, the federation records it as consensus state, with a deadline (`resolve_by`) set from federation time. If the arbiter says nothing before that deadline, the contract's own fallback applies. The daemon does not have to keep its own timers for this.
3. **A clear success signal.** A contract that reaches `Released` by the funder's release means the buyer was paid in that same transaction. There is no later step to wait for and no state to guess.
4. **Keys stay in the Mostro app.** The module supports delegated authorization: the per-order trade key signs one small digest, and a disposable Fedimint client submits the transaction.

### What to be aware of

- **Module status.** The module is new: it has no release yet (it ships with Fedimint v0.14.0), no audit, and a single maintainer. The reader library this design uses, `fedimint-escrow-reader`, lives in the same repository and ships in the same release, so Mostro cannot depend on a published version until that release exists (see [Module Dependencies](#module-dependencies)).
- **The funds sit with a federation.** If a threshold of its guardians colluded, they could censor or steal ecash. Choosing which federations a node accepts is part of the node's policy.
- **The seller has no unilateral way out.** The funder can only get the funds back through the recipient's refund, an arbiter ruling, or the contract's fallback, so a seller's funds depend on the buyer or on the node. [Trust Model](#trust-model) analyses the cases. Until it is solved, this is a blocker for production use.
- **Privacy.** The federation lists contracts by key, and a node's arbiter and fee keys are the same in every contract, so anyone can enumerate the contracts a node arbitrates through `list_contract_by_key`. Lightning escrow is not listable this way, so this is a privacy regression. Trade keys are per order, so the contracts do not reveal who the parties are.
- Federation time moves in one-minute steps, so a timeout is never exact.
- Both parties need a Fedimint client, and the seller pays a small federation fee when the contract is created (see [Fees](#fees)).

## The Module in One Page

The federation enforces the rules of an `EscrowContract` and verifies signatures. It does not know who the parties are or what the trade is about.

- **Roles.** The funder locks the ecash and signs the release. The recipient receives the ecash and signs a refund if the deal is cancelled. The arbiter decides disputes, and can be a single key or a FROST group key. Fee keys share the arbiter fee, at most 16 of them.
- **Terms in the contract.** `funder_key`, `recipient_key`, `arbiter_key`, `arbiter_fee_key[]`, `amount`, `arbiter_fee`, `timeout`, `resolution_period`, `default_fallback`, `federation_id`, `contract_hash` and `status`. The `contract_hash` commits to every term except `status` and `escrow_id`.
- **Resolutions.** Every action after creation is an `EscrowInput { escrow_id, resolution, delegation? }`:

| Resolution | When | Effect |
|---|---|---|
| `FunderRelease` | `Active`, funder signed `Release` | `Released`; the recipient is paid in the same transaction |
| `RecipientRefund` | `Active`, recipient signed `Refund` | `Refunded`; the funder is paid in the same transaction |
| `ArbiterEngaged` | `Active`, federation time ≥ `timeout`, a party signed `Engage` | `Disputed { resolve_by = now + resolution_period }` |
| `ArbiterOutcome` | `Disputed`, time ≤ `resolve_by`, the current arbiter signed the outcome | `Released`, `Refunded` or `Split`, and a **claim pool** is written |
| `ResolveFallbackPolicy` | `Disputed`, time > `resolve_by`, the caller is a party | next successor arbiter, or the final fallback |
| `ClaimPayout` | the claim pool has an entry for the key | the entry is paid and removed |

- **Public endpoints.** `get_contract`, `get_claim_amount`, `list_contract_by_key` and `consensus_unix_time`.
- **Signed digests.** Signatures are BIP-340 over a `sha256` preimage (resolution, engage and delegation messages). The module publishes six test vectors, which are the conformance fixture for every implementation, Mostro's included (FF-2 in `01-fundamentals.md`).

In Mostro, `funder_key` is the seller's **per-order trade key** and `recipient_key` the buyer's. `arbiter_key` is the node's dedicated arbiter key, `arbiter_fee_key[]` the operator's fee key, and `escrow_id` with `federation_id` are stored on the `Order` as its public reference to the escrow. Trade keys are per order so that a key reused across escrows cannot link them.

## Components

```mermaid
flowchart LR
  subgraph Clients["Mostro clients (buyer / seller)"]
    APP["Mostro app<br/>trade keys, Nostr DMs"]
    FC["Fedimint client + escrow module<br/>(disposable, holds the user's ecash)"]
    APP <-->|"digest_to_sign / delegation"| FC
  end
  subgraph Node["Mostro node (Fedimint mode, no LND)"]
    MD["mostrod<br/>coordinator + arbiter signer"]
    RD["escrow-reader library<br/>read-only, inside mostrod"]
    OP["Operator fee client<br/>claims arbiter fees"]
    MD -->|"FederationReader trait"| RD
  end
  FED[("Fedimint federation<br/>+ escrow module")]
  NOSTR(("Nostr relays"))
  APP <-->|"NIP-44 kind-14"| NOSTR
  MD <-->|"NIP-44 kind-14"| NOSTR
  FC -->|"create / release / refund / engage / claim"| FED
  RD -->|"get_contract, consensus_unix_time"| FED
  OP -->|"claim_payout (fee key)"| FED
```

- **`mostrod`** stays a coordinator. It reads contract state, checks it against the order, advances the order, and signs a ruling when a solver decides. It never holds ecash and never submits a federation transaction.
- **Federation reader.** `fedimint-escrow-reader`, a small read-only library from the `fedimint-escrow` repository, compiled into `mostrod` behind a Cargo feature, so operators run nothing extra. It is only the read path of a Fedimint client: an `EscrowReader` is built from an invite code, downloads the federation config (checked against the federation id in the invite), and then asks the guardians for a contract, a claim pool or the federation time, accepting an answer only when a threshold of guardians give the same one. It has no database, signs nothing and cannot spend. `mostrod` only knows it through the `FederationReader` trait, so tests use a mock and a separate reader process stays possible. Buyers do not rely on the node's reader: they verify the contract themselves (see [What Clients Have to Do](#what-clients-have-to-do)).
- **Operator fee client.** A regular Fedimint client with the escrow module. Its fee key goes into every contract, and it claims the arbiter fees with `claim_payout`.
- **Mostro clients** include a Fedimint client. With delegated authorization the trade key stays in the Mostro app.

The admin gRPC server needs a Lightning client, so it is not started in Fedimint mode. Solvers work through the Nostr admin actions (`AdminTakeDispute`, `AdminSettle`, `AdminCancel`).

## Trust Model

| Party | Can | Cannot |
|---|---|---|
| **Federation** (guardians, by threshold) | enforce the contract rules; censor or steal ecash if a threshold colludes | see who the parties are or what the trade is |
| **Mostro** | sign one ruling per disputed contract as the arbiter; verify and forward a release signature; read contracts | move funds; submit fund-moving inputs; create or cancel a contract; rule on a contract that is not `Disputed`; redirect a payout |
| **Seller (funder)** | lock funds; sign `Release`; engage the arbiter after `timeout` | take the funds back alone |
| **Buyer (recipient)** | sign `Refund`; engage the arbiter after `timeout`; collect a release | collect without the funder's release or an arbiter ruling |
| **Any key of the contract** | submit a ruling signature | change who gets paid |

- **A ruling is not a bearer instrument.** It only fixes the outcome, and the claim pool it writes pays the contract's own keys, so Mostro can send it to both parties and any key of the contract can submit it.
- **Release and refund signatures are bearer signatures** until the contract leaves `Active`. Mostro sees the release signature but cannot use it, because the input must be signed by the buyer's key. The buyer should submit it at once, since a floating release loses against an arbiter engagement.
- **Operator conflict of interest.** An operator who is also a guardian of the federation named in an order is arbiter and enforcer at once. Nothing on-chain links a guardian to a Mostro arbiter key, so this is documented and left to operators.

### When the seller's funds depend on the buyer or the node

Bonds are excluded in this mode, and the module has no unilateral refund for the funder. Three cases follow:

1. **The buyer takes the order and disappears after the seller locks.** The seller waits for `timeout` (24 hours at least by default), engages the arbiter, needs a solver to rule, and receives `amount − arbiter_fee`. The buyer pays nothing.
2. **The node is down past `resolve_by`.** The fallback applies. With `split` the seller recovers half, and a buyer who never sent fiat can trigger the fallback and keep the other half. With `refund`, a seller who already received fiat can engage, wait out a silent arbiter and take the sats back.
3. **The arbiter key is lost or rotated away.** Every contract that names it has no arbiter (see [Keys](#keys)).

No default fallback is safe for both sides, so the default stays `split`. The way to take node availability out of fund safety is `swap`: the contract names up to three backup arbiters, run by someone other than the node operator, who take over when the arbiter is silent. If every one of them stays silent, the contract ends in a refund to the seller. A node warns at startup when its fallback is not `swap`. Case 1 remains: it needs either a unilateral funder refund in the module or a buyer bond in this mode. **Until one of them exists, Fedimint mode is for communities that accept these risks and is not ready for production.**

## Safety Rules

These hold for every track and are what each PR in this series is checked against.

- **S1. The federation is the source of truth.** `Order.status` is a projection of the contract (see [Projection](#projection-contract-state-to-mostro-status)). When the two disagree, the contract wins, and the order is corrected by observing the federation, never by trusting a client message.
- **S2. Mostro never submits fund-moving inputs.** It signs digests and reads state.
- **S3. A ruling is signed only for a contract that was just re-read and found `Disputed`, with federation time not past `resolve_by`, and at most once.** The `contract_hash`, `escrow_id` and `federation_id` come from that read. After `resolve_by` the federation refuses a ruling. Mostro never signs two different rulings for one contract: the first valid one submitted wins.
- **S4. Federation time decides deadlines.** Timeout and `resolve_by` comparisons use `consensus_unix_time`, not the node clock. A federation time of 0 means the guardians have not voted yet, and counts as unavailable (S5).
- **S5. Fail closed.** Every transition that depends on the state of the contract reads it first, through the reader. If the federation or the reader is unreachable, the transition is refused, no signature is produced, and the order stays where it was. Every reader call has a timeout, because handlers run inside the event loop and a slow federation must not stall other trades, and a read that fails because the guardians disagree, such as the federation time at a minute boundary, counts as unavailable and is retried. Transitions that depend only on Mostro's own state, such as a maker cancelling a pending order, do not need the reader.
- **S6. One escrow, one order.** A `(federation_id, escrow_id)` pair backs at most one order. A contract binds trade keys and an amount, not an order id, so without this rule two orders with the same keys and amount could be validated against one contract.
- **S7. Validate fully, commit atomically, publish the order event, then notify.** If the publication fails after the commit, the order is handed to the orderbook reconciler (see [Order events](#order-events)).

## Action Changes & Handlers

In Fedimint mode the action handlers branch on the escrow mode. The Lightning path is not touched.

| Action | Handler | Responsibility in Fedimint mode |
| --- | --- | --- |
| `NewOrder` | `src/app/order.rs` | Check that the federation the maker chose is on the node's list and store it on the order (the same place that checks the mint on a Cashu node). A node that is not in Fedimint mode refuses an order that names a federation. |
| `TakeBuy` / `TakeSell` | `src/app/take_*.rs` | Instead of a hold invoice, send the seller a `FedimintEscrowRequest` with the exact terms Mostro will accept, including the arbiter fee and how long the seller has to get the contract accepted. |
| `AddFedimintEscrow` | `src/app/add_fedimint_escrow.rs` | Check that the sender is the seller's trade key, read the contract through the reader (if it is not visible yet, answer `FedimintEscrowNotFound` and the seller retries), validate it with `check_contract`, move the order `WaitingPayment → Active` with an atomic update, publish the order event, and notify both parties. If the contract belongs to this order but fails a term, and its arbiter key is one the node holds, attach it without locking it (see [Creation and lock](#creation-and-lock)). A repeated message for a locked escrow re-sends the notifications and tries the publication again. |
| `FiatSent` | `src/app/fiat_sent.rs` | Read the contract and require it to be `Active`, then advance `Active → FiatSent` and notify the seller. If the reader is unreachable, the buyer retries. |
| `Release` | `src/app/release.rs` | Read the contract and require it to be `Active`. Verify the funder's release signature carried in the message against the contract, advance `FiatSent → SettledHoldInvoice`, and forward the signature to the buyer in `Released`. |
| `Cancel` | `src/app/cancel.rs` | The buyer signs a `Refund` and hands it to the seller, who submits it. Mostro marks the order cancelled when it observes the refund on the federation. |
| `Dispute` | `src/app/dispute.rs` | Move the order to `Dispute`. After `timeout`, a party engages the arbiter on the federation themselves. |
| `AdminSettle` / `AdminCancel` | `src/app/admin_*.rs` | Re-read the contract, require `Disputed`, sign the resolution digest with the arbiter key and send the signature to both parties. |

## Lifecycle

### Creation and lock

```mermaid
sequenceDiagram
    participant S as Seller app
    participant M as Mostro
    participant F as Federation
    participant B as Buyer app

    Note over S,B: Order taken. Mostro holds both trade pubkeys.
    M->>S: FedimintEscrowRequest { exact terms Mostro will accept }
    S->>F: create_escrow(funder=P_S, recipient=P_B, arbiter=P_M, fee keys, amount, timeout, ...)
    F-->>S: escrow_id, contract_hash (the contract is readable once the transaction is accepted)
    S->>M: AddFedimintEscrow { federation_id, escrow_id, contract_hash }
    M->>F: get_contract(escrow_id), consensus_unix_time (via the reader)
    M->>M: check_contract(...), then WaitingPayment -> Active
    M->>B: FedimintEscrowLocked (verify the contract, then send fiat)
```

The contract exists on the federation before Mostro has seen it. If Mostro then rejects it, the seller's sats are already locked in a contract they cannot undo alone. Two things keep that from happening to an honest seller: the escrow request spells out exactly which terms Mostro accepts, and clients run the same validation before they create the contract (FF-2 and Track A); and the time between creating the contract and having it accepted is allowed for in the timeout bound (see [Time](#time)). `create_escrow` returns the `escrow_id` as soon as it has submitted the transaction, so the seller's app waits until the contract is accepted (`subscribe_escrow_creation` reports `Active`) before it sends `AddFedimintEscrow`.

If acceptance fails anyway, because a term is wrong or the seller was late, Mostro tells the seller which term failed. When the contract's funder, recipient and federation are the order's, and its arbiter key is one the node holds (current or retired), Mostro also attaches the contract to the order without locking it, storing its id, hash and arbiter key. The seller can then recover in two ways. The buyer's app signs a `Refund` for that escrow, which the seller submits as `RecipientRefund`. If the buyer does not, the seller engages the arbiter after `timeout` and opens a `Dispute` on the order, which Track D accepts for an order with an attached, unlocked escrow, and the solver rules `Refund` with the key the node holds. A contract that cannot be attached, because its keys are not the order's or its arbiter key is not one the node holds, has no solver path, since the node could not sign for it. Only the buyer's refund, or the fallback after `timeout` and `resolution_period`, can recover it. While an attached contract is unresolved, the order refuses a second contract, so the first one's id is never lost. The order can lock another contract once the attached one reads as resolved on the federation.

### Fiat sent and release

1. The buyer sends `FiatSent` to Mostro. Mostro checks that the contract is still `Active` and advances `Active → FiatSent`.
2. The seller signs the `Release` digest with their trade key and sends the signature in the `Release` message. Mostro checks that the contract is still `Active`, verifies the signature, advances `FiatSent → SettledHoldInvoice` and forwards the signature to the buyer in `Released`. The order therefore only reaches `SettledHoldInvoice` with a verified signature on record, and a buyer who needs to dispute is never left without one.
3. The buyer submits `FunderRelease` and receives the ecash in that same transaction.
4. A watcher observes `Released` by `FunderRelease` and moves the order to `Success`, which makes the trade rateable. The buyer can submit the release before the seller's message reaches Mostro, and that message can be lost, so the watcher does this from whichever of `Active`, `FiatSent`, `SettledHoldInvoice` or `Dispute` the order is in, and closes the dispute if there is one.

`SettledHoldInvoice` keeps its usual meaning, "the seller did their part and the buyer is not paid yet", so the public NIP-33 status mapping stays as it is.

### Range orders

A range order lets several takers each take a slice of one offer. Every slice is its own order with its own contract. Mostro creates the remainder as a new pending order from the maker's `NextTrade` key, as it does today, and which message carries the key depends on who the maker is. For a sell range order it is the seller's `Release` (in `FedimintRelease.next_trade`). For a buy range order it is the buyer maker's `FiatSent`, which Mostro stores and uses when the order completes. If the watcher moves a sell range order to `Success` without the seller's `Release` ever arriving, the remainder is not created, because the seller can no longer send it. Track B decides how to handle that case.

### Cooperative cancel

The buyer signs the `Refund` digest and hands it to the seller, who submits `RecipientRefund` and gets the ecash back in that transaction. Mostro observes `Refunded` by `RecipientRefund`. When Mostro marks the order `CooperativelyCanceled`, relative to the federation fact, belongs to Track C.

### Dispute

1. A party sends `Dispute` to Mostro. Once federation time reaches `timeout`, the party **submits `ArbiterEngaged` to the federation**, signing the engage digest. Mostro cannot engage for them.
2. A solver takes the dispute as usual. A ruling is only possible while the contract is `Disputed`. Before that, `AdminSettle` and `AdminCancel` return a `CantDo`.
3. The solver rules `Release` (buyer wins, `AdminSettle`) or `Refund` (seller wins, `AdminCancel`). Mostro re-reads the contract (S3), signs the resolution digest with the arbiter key, and sends the signature to both parties.
4. Any key of the contract submits `ArbiterOutcome`. This writes the claim pool: the winner gets `amount - arbiter_fee` and the fee keys share `arbiter_fee`.
5. Each key claims its own entry with `ClaimPayout`. The operator claims the fee.
6. If the arbiter stays silent past `resolve_by`, either party can trigger the fallback. No fee is paid in that case.

The module also supports `Split` rulings. Mostro's admin actions only express "buyer wins" and "seller wins", so the daemon does not issue splits. A split can still happen as the fallback.

### Projection: contract state to Mostro status

| Contract status | Mostro `Status` | Observed by |
|---|---|---|
| `Active` | `Active`, `FiatSent` or `SettledHoldInvoice`, driven by Mostro messages | |
| `Disputed { .. }` | `Dispute` | watcher, dispute handlers |
| `Released` by `FunderRelease` | `Success`, from `Active`, `FiatSent`, `SettledHoldInvoice` or `Dispute` | release watcher |
| `Refunded` by `RecipientRefund` | `CooperativelyCanceled`, from the same four states | watcher |
| `Released` or `Refunded` by `ArbiterRuling` | `SettledByAdmin` once the ruling is recorded; `CompletedByAdmin` or `CanceledByAdmin` once the winner's claim is consumed | dispute watcher |
| any status by `Fallback { silent_arbiter }` | defined by Track D | dispute watcher |

The table is a mapping and Track D owns the final rows. The rule it follows: terminal Mostro statuses are reached by observing the federation, never by a client message alone. The federation can get ahead of Mostro, because parties submit to it directly and Mostro's own messages can fail or arrive late, so the watcher reconciles a verified contract fact from any non-terminal order state it is compatible with.

### Order events

A status change that the public mapping shows is also published as a replaceable NIP-33 order event, built from the order row. The mapping stays as it is today, so the ordinary `Active`, `FiatSent`, `SettledHoldInvoice` and `Dispute` transitions publish nothing, and the transitions the mapping does show are the ones that publish. The Fedimint handlers commit first, so a failed publication never undoes a transition. Two things recover a missing event:

- **The orderbook reconciler.** When no relay accepts the event, or only some do, the failure is recorded for the reconciler (`mark_orderbook_publish_failed`). The publish call returns as soon as one relay accepts, but a callback that runs once every relay has answered records the rejections, so a partial failure is queued too. The send path of `update_order_event` records a failure itself. A handler that sends an event another way marks the order explicitly, as `release_action` does for a child order. The reconciler runs once a minute and republishes the event from the stored order, but only for an order not published for 120 seconds (`ORDERBOOK_QUIESCENT_SECS`), so it cannot overwrite a publication still in flight. Each failed republish adds to the order's attempt count, and the reconciler gives up at `MAX_ORDERBOOK_REPUBLISH_ATTEMPTS` (5 today). Publishing the event twice is harmless.
- **A repeated `AddFedimintEscrow`.** For an order that is already locked, it re-sends the notifications and tries the publication again. If that fails too, the order is marked again, and the failure adds to the attempt count while the order is still queued.

This recovery is best effort and not durable:

- The reconciler keeps its queue in memory, so a restart after a failed publication clears it. The reconciler does not retry the lost entry on its own, and the public order book can keep the last published state until the event expires (NIP-40). A repeated `AddFedimintEscrow` can still publish the event for a lock, but the other transitions have no such repeat. Making this durable would need the node to store each order's last published stamp, and this design does not require that.
- After the attempt limit the reconciler logs one warning and drops the order from its queue, so relays that keep refusing the event can leave the book behind until it expires. The count starts again only once the entry is gone.

In both cases the order and the escrow are already in their new state and funds are not affected. Only the public order book is behind.

## Time

| Term | Meaning | Set by | What Mostro enforces |
|---|---|---|---|
| `timeout` | Absolute unix time. Before it only release or refund work. From it, a party may engage the arbiter. | the seller, at creation | `now + timeout_min ≤ timeout ≤ now + timeout_max`, in federation time |
| `resolution_period` | Seconds the arbiter has to rule once engaged (at least 10 minutes in the module). | the seller | within `[resolution_period_min, resolution_period_max]` |
| `resolve_by` | `engage_time + resolution_period`. | the federation | solver alerts (Track D) |

Every guardian votes with its own clock, and the federation time is the highest value a threshold of guardians has reached, rounded down to a full minute. Client-side checks can be slightly off, and the federation always decides. Mostro reads the time through the reader and allows a small tolerance on the bounds. Until the first votes are in, the federation time is 0, and Mostro treats that as not available.

**A dispute cannot be ruled before `timeout`.** A party can open a dispute with Mostro at any time, but the contract only accepts the arbiter's ruling once a party has engaged the arbiter, and that is only possible from `timeout` on. The node's `timeout_min` is therefore also the earliest a solver can settle a dispute.

**Time between creating a contract and having it accepted.** A timeout that was exactly `timeout_min` at creation is shorter by the time Mostro checks it, so a strict lower bound would reject an honest seller after their funds are locked. The escrow request gives the seller the full `timeout_min` to create with and says how long they have to get the contract accepted (`accept_window_secs`, the waiting-payment window `expiration_seconds`). At acceptance, Mostro lowers the bound by that window: `timeout ≥ now + timeout_min − accept_window_secs`, plus the usual tolerance. The upper bound is not relaxed. The cost is that `timeout_min` is guaranteed only to within one window, which is short next to it.

The funder can never reclaim funds alone: the contract only leaves `Active` by a funder release, a recipient refund, or an arbiter engagement. A seller who stalls cannot take the sats back, and an abandoned trade keeps the sats locked until `timeout` plus a dispute, which `timeout_max` bounds.

## Contract Terms a Node Accepts

A node publishes its policy in the info event and rejects any contract that deviates from it. The validation lives in one pure function that the daemon and the clients share (FF-2).

| Term | Rule |
|---|---|
| `federation_id` | equals the order's federation and is on the node's allow-list |
| `status` | `Active` |
| `funder_key` / `recipient_key` | the x-only forms equal the order's seller / buyer trade key |
| `arbiter_key` | the x-only form equals the node's current arbiter key |
| `arbiter_fee_key` | exactly `[node fee key]` |
| `amount` | `order.amount × 1000` msats exactly |
| `arbiter_fee` | exactly the fee the node computes for the amount (see [Fees](#fees)) |
| `timeout` | within the policy bounds, with the lower bound lowered by the accept window (see [Time](#time)) |
| `resolution_period` | within the policy bounds |
| `default_fallback` | equals the node's policy: `refund`, `split` or `swap` with exactly the node's backup arbiters, whose fees follow the same rule rounded down to whole sats |
| `contract_hash` | equals the hash in the seller's message (the federation already checked it against the terms) |
| `(federation_id, escrow_id)` | not already attached to another order (S6) |

Keys are compared x-only, as the module does. The escrow request tells clients to use the `02`-prefixed form, so that digests covering all 33 bytes agree everywhere.

## Keys

| Key | Where it lives | Notes |
|---|---|---|
| buyer and seller trade keys | Mostro clients | one per escrow; the module treats Nostr x-only keys as `02‖x` |
| **arbiter key** | `mostrod` | a dedicated key loaded from an environment variable at startup, never the node's Nostr key, which signs every event the node publishes. In the contract it is `02‖x`, and BIP-340 signing only uses x. |
| **fee key** | the operator's Fedimint client (`get_arbiter_fee_pubkey`) | configured as a public key. It **must differ** from the arbiter key, because the module requires every key in a contract to be distinct. |

Contracts keep the arbiter key they were created with. To rotate, the operator makes the new key current and keeps the old one as retired until no open contract names it. The node refuses to start while an open contract names an arbiter key it does not hold, because that contract would have no arbiter. Because the operator's client claims the fees itself, the daemon needs no wallet and no delegation to be paid.

## Fees

Three fees are involved. The arbiter fee is a term of the contract, the federation fee is charged by the federation when the contract is created, and the Mostro platform fee is not handled by the escrow at all.

**Arbiter fee.** A term of the contract. It is paid only when the arbiter rules, it comes out of `amount`, and it is split equally between the fee keys. A release, a refund or a fallback pays none, because nobody did any work. The winner of a ruled dispute therefore receives `amount - arbiter_fee`. The seller does not choose the amount. The node computes it from the trade amount (`arbiter_fee_bps` of it, with a floor of `min_arbiter_fee_msats`), states it in the escrow request, and accepts the contract only if `arbiter_fee` is exactly that value. Without this, a seller could set the fee close to the whole amount.

**Federation fee.** The federation charges one fee, when the contract is created: a base amount plus a small amount per key in the contract. The defaults are 1 sat plus 100 msat per key, so a contract with the funder, recipient, arbiter and one fee key costs 1.4 sat. It does not depend on `amount`. Every later action is free, so a buyer with an empty wallet can still collect. The client that creates the contract pays `amount` plus this fee, which in Mostro is the seller's client. The fee is not a term of the contract, so it does not change the amount Mostro checks, and a contract that Mostro rejects has already paid it. Apps show the seller `amount + total_fee` using a fee quote from the escrow client (`get_escrow_fee_quote`).

**Mostro platform fee.** The `mostro.fee` setting is a fee on the trade itself. The escrow cannot take it: a release pays the recipient the full contract amount in one transaction. In this first version Fedimint mode therefore charges no platform fee. `mostro.fee` must be `0` while the mode is enabled, and the dev fee, a share of the platform fee, is zero with it. Collecting a platform fee is its own track (`06`).

## What Clients Have to Do

| Step | Client work |
|---|---|
| Choose a federation | The maker names a federation in `new-order` (`fedimint_federation_id`), picked from the node's info event. |
| Lock | Validate the request terms locally. Quote the federation fee (`get_escrow_fee_quote`, RPC `get_creation_fee_quote`) and show the seller `amount + total_fee`, where `num_keys` is 3 + the fee keys + Σ(1 + the fee keys of each successor). Call `create_escrow(funder_key = P_S, ...)`; the timeout is a duration, which the client turns into a deadline from federation time. Wait until the contract is accepted, then send `AddFedimintEscrow`. |
| Before fiat | The buyer's app reads the contract through its own Fedimint client or its own `escrow-reader`, never through Mostro, and checks that its status is `Active` and that the keys, amount, arbiter fee, timeout, resolution period and fallback match the order, and checks the status again right before it sends fiat. It sends fiat only if they match. A lock notification can arrive late, after the contract was refunded, with terms that still match, so the status check is not optional. |
| Release | The seller signs the `Resolution(Release)` digest with the trade key and sends it to Mostro in `Release`. |
| Collect | The buyer takes the signature from `Released`, asks `digest_to_sign` for the `Delegation(FunderRelease, P_B)` digest, signs it and calls `resolve_escrow` on the same client, because the key that signs the transaction is derived per client. The federation charges nothing for this, so the buyer's client needs no ecash of its own. |
| Cancel | The buyer signs `Resolution(Refund)`, and the seller submits `RecipientRefund`. |
| Dispute | After `timeout`, sign the `Engage` and `Delegation(ArbiterEngaged)` digests and call `engage_arbiter`. |
| Ruling | Any key of the contract submits `ArbiterOutcome`, then each key calls `ClaimPayout`. |
| Payout | The ecash lands in the **client that submitted**, and the app has to move it onward. |

Apps should recompute every digest themselves and sign only when it matches the one the client returned. A TypeScript/WASM digest library tested against the same vectors is the matching client-side deliverable.

## Module Dependencies

Everything the design needs from the module exists in the `fedimint-escrow` repository:

- **`fedimint-escrow-reader`**, for the node's reads. `EscrowReader::connect_with(registry, invite)` builds a reader, and it offers `contract`, `get_claim_pool`, `contracts_by_key` and `federation_unix_time` (which fails with `TimeNotAvailable` until the guardians have voted, the 0 of S4).
- **The client**, for the apps: `digest_to_sign`, `create_escrow`, `get_escrow_fee_quote` (RPC `get_creation_fee_quote`), `resolve_escrow`, `engage_arbiter`, `claim_payout` and the delegation support.
- **`fedimint-escrow-common`**, for the contract types and the six digest test vectors.

None of it is published yet. It ships with the module in the Fedimint v0.14.0 release, so Mostro pins that release (a git tag until it is published), and Track A's client work starts from it.

## Protocol Additions (`mostro-core`)

The Fedimint protocol surface does not exist in `mostro-core` yet, so it ships first as its own release (FF-0). Everything is additive and optional on the wire.

- `Action::{FedimintEscrowRequest, AddFedimintEscrow, FedimintEscrowLocked}`. Track D adds an action to deliver a ruling.
- `Payload::{FedimintEscrowTerms, FedimintLockProof, FedimintRelease}`, plus a ruling payload in Track D. `FedimintRelease` carries the release signature and, for a range order, the `NextTrade` key.
- `CantDoReason::{InvalidFedimintContract, FedimintEscrowNotFound, FedimintFederationUnavailable, InvalidFederation, FedimintEscrowNotLocked, FedimintNotDisputed}`.
- `Order.{fedimint_federation_id, fedimint_escrow_id, fedimint_contract_hash, fedimint_arbiter_key, fedimint_escrow_locked_at}` and `SmallOrder.fedimint_federation_id` (the maker's choice). The read-only escrow block of `OrderInfo` comes with Track A in its own release.

## Out of Scope and Future Work

- The platform fee mechanism (own track), and a unilateral funder refund or a buyer bond, which the production blocker above needs.
- A FROST arbiter consortium of solvers, and coordination with backup arbiters run by other operators.
- A standalone reader process with an HTTP wrapper, for operators who want the Fedimint crates out of the daemon.
- Split rulings from the solver UI, arbiter discovery, and guardian conflict-of-interest checks.
- The admin gRPC API in Fedimint mode, which needs a Lightning client today.
