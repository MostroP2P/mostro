# Fedimint Escrow — Architecture

This document describes how `mostrod` can hold trade escrow in a Fedimint federation, using the [Fedimint escrow module](https://github.com/Harshdev098/fedimint/blob/escrow_module/docs/escrow_module.md). Mostro acts only as a coordinator and arbiter: it never holds ecash and never submits a transaction that moves funds.

It is a design document. It adds no code and changes no behavior. The engineering plan is in [`01-fundamentals.md`](./01-fundamentals.md), and the trade flows (lock, release, cancel, dispute) get their own track documents afterwards.

## Context & Motivation

Fedimint escrow is an additional, opt-in escrow mode. A node runs in one escrow mode at a time. In Fedimint mode the node does not need a Lightning node.

### Use Cases

1. **Communities that already run a federation.** A Fedimint federation is community custody: a group of guardians holds the funds and its members hold ecash there. A Mostro node that serves such a community can let trades settle inside the federation they already trust.

2. **Disputes with a record and a deadline.** When a party engages the arbiter, the federation records it as consensus state, with a deadline (`resolve_by`) set from federation time. If the arbiter says nothing before that deadline, the contract's own fallback applies: a refund, a split, or a switch to a backup arbiter. The daemon does not have to keep its own timers for this.

3. **A clear success signal.** On the happy path, a contract that reaches `Released` by the funder's release means the buyer was paid in that same transaction. There is no later step to wait for and no state to guess.

4. **Keys stay in the Mostro app.** The module supports delegated authorization: the per-order trade key signs one small digest, and a disposable Fedimint client submits the transaction. The trade key never has to leave the app.

### What to be aware of

- The funds sit with a federation. If a threshold of its guardians colluded, they could censor or steal ecash. Choosing which federations a node accepts is part of the node's policy.
- Neither party can take the funds back alone. The funder can only get them back through the recipient's refund signature, an arbiter ruling, or the contract's fallback.
- Federation time moves in one-minute steps, so a timeout is never exact.
- Both parties need a Fedimint client to create, release, refund or claim.
- The seller pays a small federation fee when the contract is created, on top of the trade amount (see [Fees](#fees)).

## The Module in One Page

The federation enforces the rules of an `EscrowContract` and verifies signatures. It does not know who the parties are or what the trade is about.

- **Roles.** The funder locks the ecash and signs the release. The recipient receives the ecash and signs a refund if the deal is cancelled. The arbiter decides disputes, and can be a single key or a FROST group key (the federation sees one public key either way). Fee keys share the arbiter fee, at most 16 of them.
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
- **Signed digests.** Signatures are BIP-340 over a `sha256` preimage (resolution, engage and delegation messages). The module publishes six test vectors, and they are the conformance fixture for every implementation, Mostro's included (see FF-2 in `01-fundamentals.md`).

### Roles in Mostro

| Escrow module | Mostro |
|---|---|
| `funder_key` | the seller's **per-order trade key** |
| `recipient_key` | the buyer's **per-order trade key** |
| `arbiter_key` | the Mostro node's arbiter key (a single key for now; a FROST key for a solver pool is future work) |
| `arbiter_fee_key[]` | the operator's fee key (see [Fees](#fees)) |
| `escrow_id` + `federation_id` | stored on the `Order`, the order's public reference to the escrow |

Per-order trade keys are used for the same reason they are used everywhere else in Mostro: a key reused across escrows would link them, because the federation indexes contracts by key.

## Module Map (Proposed)

```mermaid
flowchart LR
  subgraph Runtime[src/]
    MAIN[src/main.rs]
    APP[src/app.rs]
    A_APP[src/app/*]
    FED[src/fedimint/]
    DB[src/db.rs]
  end

  MAIN --> APP
  APP --> A_APP
  APP --> DB
  APP --> FED
```

- Entry: `src/main.rs` skips the Lightning connector when the node runs in Fedimint mode and connects to the configured federations instead.
- Fedimint: `src/fedimint/` holds everything the daemon needs to talk about a contract. It has the `FederationReader` trait, a client for the reader service, the contract validation rules, and the digest and signature code.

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
    RD["Federation reader<br/>read-only"]
    OP["Operator fee client<br/>claims arbiter fees"]
    MD -->|"FederationReader (HTTP/JSON)"| RD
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
- **Federation reader.** A small read-only service that runs next to `mostrod`. It talks to the federation and answers three questions as JSON over HTTP: what is this contract, what is in this claim pool, and what time is it for the federation. `mostrod` only knows it through the `FederationReader` trait, which keeps the Fedimint crates out of the daemon. The daemon trusts what the reader reports, so if the reader runs on another machine, `mostrod` connects over HTTPS and validates the certificate. Plain HTTP is only accepted for a reader on the same machine (loopback).
- **Operator fee client.** A regular Fedimint client with the escrow module, run by the operator. Its fee key goes into every contract, and it claims the arbiter fees with `claim_payout`. The daemon only needs its public key.
- **Mostro clients** include a Fedimint client. With delegated authorization the trade key stays in the Mostro app.

The admin gRPC server needs a Lightning client, so it is not started in Fedimint mode. Solvers work through the Nostr admin actions (`AdminTakeDispute`, `AdminSettle`, `AdminCancel`).

## Trust Model

| Party | Can | Cannot |
|---|---|---|
| **Federation** (guardians, by threshold) | enforce the contract rules; censor or steal ecash if a threshold of guardians colludes | see who the parties are or what the trade is |
| **Mostro** | sign one ruling per disputed contract as the arbiter; read contracts | move funds; submit fund-moving inputs; create or cancel a contract; rule on a contract that is not `Disputed`; redirect a payout |
| **Seller (funder)** | lock funds; sign `Release`; engage the arbiter after `timeout` | take the funds back alone |
| **Buyer (recipient)** | sign `Refund`; engage the arbiter after `timeout`; collect a release | collect without the funder's release or an arbiter ruling |
| **Any key of the contract** | submit a ruling signature | change who gets paid |

A few consequences:

- **A ruling is not a bearer instrument.** A ruling only fixes the outcome, and the claim pool it writes pays the contract's own keys. Mostro can therefore send a signed ruling to both parties, and any key of the contract (a party, the arbiter, or a fee key) can submit it.
- **Release and refund signatures are bearer signatures** until the contract leaves `Active`. The recipient should submit a release as soon as they get it. A release that is still floating around loses against an arbiter engagement.
- **Operator conflict of interest.** An operator who is also a guardian of the federation named in an order is arbiter and enforcer at once. Nothing on-chain links a guardian to a Mostro arbiter key today, so this is documented and left to operators.

## Safety Rules

These hold for every track and are what each PR in this series is checked against.

- **S1. The federation is the source of truth.** `Order.status` is a projection of the contract (see [Projection](#projection-contract-state-to-mostro-status)). When the two disagree, the contract wins, and the order is corrected by observing the federation, never by trusting a client message.
- **S2. Mostro never submits fund-moving inputs.** It signs digests and reads state.
- **S3. A ruling is signed only for a contract that was just re-read and found `Disputed`, with federation time not past `resolve_by`, and at most once.** The `contract_hash`, `escrow_id` and `federation_id` come from that read, never from a message. After `resolve_by` the federation refuses a ruling and the fallback applies. Mostro never signs two different rulings for one contract: whichever valid ruling is submitted first wins.
- **S4. Federation time decides deadlines.** Timeout and `resolve_by` comparisons use `consensus_unix_time`, not the node clock. A federation time of 0 means the guardians have not voted yet, and counts as unavailable (S5).
- **S5. Fail closed.** Every transition that depends on the state of the contract reads the contract first, through the reader. If the federation or the reader is unreachable, the transition is refused, no signature is produced, and the order stays where it was. Retrying is safe. Transitions that depend only on Mostro's own state, such as a maker cancelling a pending order, do not need the reader.
- **S6. One escrow, one order.** A `(federation_id, escrow_id)` pair backs at most one order. A contract binds trade keys and an amount, not an order id, so without this rule two orders with the same keys and amount could be validated against the same contract.
- **S7. Validate fully, commit atomically, publish the order event, then notify.** If the publication fails after the commit, the order is handed to the orderbook reconciler (see [Order events](#order-events)).

## Action Changes & Handlers

In Fedimint mode the action handlers branch on the escrow mode. The Lightning path is not touched.

| Action | Handler | Responsibility in Fedimint mode |
| --- | --- | --- |
| `NewOrder` | `src/app/order.rs` | Check that the federation the maker chose is on the node's list and store it on the order (the same place that checks the mint on a Cashu node). A node that is not in Fedimint mode refuses an order that names a federation. |
| `TakeBuy` / `TakeSell` | `src/app/take_*.rs` | Instead of a hold invoice, send the seller a `FedimintEscrowRequest` with the exact terms Mostro will accept, including the arbiter fee and how long the seller has to get the contract accepted. |
| `AddFedimintEscrow` | `src/app/add_fedimint_escrow.rs` | Check that the sender is the seller's trade key, read the contract through the reader (if it is not visible yet, answer `FedimintEscrowNotFound` and the seller retries), validate it with `check_contract`, move the order `WaitingPayment → Active` with an atomic update, publish the order event, and notify both parties: the buyer gets the cue to send fiat, and the seller gets an acknowledgement. A repeated message for an escrow that is already locked re-sends the notifications and tries the publication again. |
| `FiatSent` | `src/app/fiat_sent.rs` | Read the contract and require it to be `Active`, then advance `Active → FiatSent` and notify the seller. If the reader is unreachable, the buyer retries. |
| `Release` | `src/app/release.rs` | Read the contract and require it to be `Active`, then advance `FiatSent → SettledHoldInvoice` and notify the buyer. The funder's release signature goes from seller to buyer directly; Mostro does not need it. |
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
    M->>B: FedimintEscrowLocked (send fiat)
```

The contract exists on the federation before Mostro has seen it. If Mostro then rejects it, the seller's sats are already locked in a contract they cannot undo alone. Two things keep that from happening to an honest seller:

- The escrow request spells out exactly which terms Mostro accepts, including the arbiter fee, and clients run the same validation before they create the contract (FF-2 and Track A).
- The time that passes between creating the contract and having it accepted is allowed for in the timeout bound (see [Time](#time)).

`create_escrow` returns the `escrow_id` as soon as it has submitted the transaction, before the federation has accepted it. The seller's app waits until the contract is accepted (`subscribe_escrow_creation` reports `Active`) before it sends `AddFedimintEscrow`. Sent earlier, Mostro cannot find the contract yet.

If acceptance fails anyway, for example because the seller waited longer than the window, the contract can still be read by its id and the seller has a way back that does not need Mostro to accept it. The buyer's app can sign a `Refund` for that escrow, which the seller submits as `RecipientRefund`. Failing that, the seller engages the arbiter after `timeout` and a solver rules a refund. Mostro tells the seller which term failed, and Track A specifies the exact messages and the solver path.

### Fiat sent and release

1. The buyer sends `FiatSent` to Mostro. Mostro checks that the contract is still `Active` and advances `Active → FiatSent`.
2. The seller signs the `Release` digest with their trade key and sends it to the buyer over the P2P channel. They also send `Release` to Mostro, which checks that the contract is still `Active` and advances `FiatSent → SettledHoldInvoice`.
3. The buyer submits `FunderRelease` and receives the ecash in that same transaction.
4. A watcher observes `Released` by `FunderRelease` and moves the order to `Success`, which makes the trade rateable. The buyer can submit the release before the seller's `Release` message reaches Mostro, and that message can also be lost, so the watcher does this from whichever of `Active`, `FiatSent`, `SettledHoldInvoice` or `Dispute` the order is in, and closes the dispute if there is one.

`SettledHoldInvoice` keeps its usual meaning, "the seller did their part and the buyer is not paid yet", so the public NIP-33 status mapping and every status consumer stay as they are.

### Range orders

A range order lets several takers each take a slice of one offer. Every slice is its own order with its own contract. When the seller sends `Release`, Mostro creates the remainder as a new pending order, using the `NextTrade` key in the seller's message, exactly as it does today. If the buyer redeems the release and the watcher moves the order to `Success` without that message ever arriving, the remainder is not created, because the seller can no longer send `Release`. Track B decides how to handle that case.

### Cooperative cancel

The buyer signs the `Refund` digest and hands it to the seller, who submits `RecipientRefund` and gets the ecash back in that transaction. Mostro observes `Refunded` by `RecipientRefund`. The details of when Mostro marks the order `CooperativelyCanceled`, relative to the federation fact, belong to Track C.

### Dispute

1. A party sends `Dispute` to Mostro. Once federation time reaches `timeout`, the party **submits `ArbiterEngaged` to the federation**, signing the engage digest. Mostro cannot engage for them. The party's own signature is what moves the contract to `Disputed { resolve_by }`.
2. A solver takes the dispute as usual. A ruling is only possible while the contract is `Disputed`. Before that, `AdminSettle` and `AdminCancel` return a `CantDo`.
3. The solver rules `Release` (buyer wins, `AdminSettle`) or `Refund` (seller wins, `AdminCancel`). Mostro re-reads the contract (S3), signs the resolution digest with the arbiter key, and sends the signature to both parties.
4. Any key of the contract submits `ArbiterOutcome`; the submitter does not have to be the winner. This writes the claim pool: the winner gets `amount - arbiter_fee` and the fee keys share `arbiter_fee`.
5. Each key claims its own entry with `ClaimPayout`. The operator claims the fee.
6. If Mostro stays silent past `resolve_by`, either party can trigger the fallback. No fee is paid in that case.

The module also supports `Split` rulings. Mostro's admin actions only express "buyer wins" and "seller wins", so the daemon does not issue splits. A split can still happen as the `default_fallback`.

### Projection: contract state to Mostro status

| Contract status | Mostro `Status` | Observed by |
|---|---|---|
| `Active` | `Active`, `FiatSent` or `SettledHoldInvoice`, driven by Mostro messages | |
| `Disputed { .. }` | `Dispute` | watcher, dispute handlers |
| `Released` by `FunderRelease` | `Success`, from `Active`, `FiatSent`, `SettledHoldInvoice` or `Dispute` | release watcher |
| `Refunded` by `RecipientRefund` | `CooperativelyCanceled`, from the same four states | watcher |
| `Released` or `Refunded` by `ArbiterRuling` | `SettledByAdmin` once the ruling is recorded; `CompletedByAdmin` or `CanceledByAdmin` once the winner's claim is consumed (see `get_claim_amount`) | dispute watcher |
| any status by `Fallback { silent_arbiter }` | defined by Track D | dispute watcher |

The table is a mapping, not a function of one field, and Track D owns the final rows. The rule it follows is the one that matters: terminal Mostro statuses are reached by observing the federation, never by a client message alone. The federation can get ahead of Mostro, because parties submit to it directly and Mostro's own messages can fail or arrive late. The watcher therefore reconciles a verified contract fact from any non-terminal order state it is compatible with, not only from the state the happy path would have reached.

### Order events

Every status change is also published as a replaceable NIP-33 order event, built from the order row. The database commit comes first and is what the node relies on, so a failed publication never undoes a transition. Two things recover a missing event:

- **The orderbook reconciler.** When a handler or the watcher commits a status change and the publication fails (the call errors, or the relays refuse the event), it marks the order with `mark_orderbook_publish_failed`, which the node already uses for other order events. The reconciler republishes the event from the stored order on its next runs, up to a fixed number of attempts (`MAX_ORDERBOOK_REPUBLISH_ATTEMPTS`, 5 today). The event is replaceable and built from the row, so publishing it twice is harmless.
- **A repeated `AddFedimintEscrow`.** For an order that is already locked, it re-sends the notifications and tries the publication again. If that fails too, the order is marked again, which gives it a fresh set of attempts.

This recovery is best effort and not durable:

- The reconciler keeps its queue in memory, so a daemon restart after a failed publication clears it. Nothing republishes the event afterwards, and the public order book can keep the last published state until the event expires (NIP-40). Making this durable would need the node to store each order's last published stamp, and this design does not require that.
- After the attempt limit the reconciler logs one warning and drops the order from its queue. Later runs do not republish it, so relays that keep refusing the event can leave the order book behind until the event expires. A later failed publication for the same order queues it again with a new set of attempts.

In both cases the order and the escrow are already in their new state and funds are not affected. Only the public order book is behind. Every track uses this path for the transitions it commits.

## Time

| Term | Meaning | Set by | What Mostro enforces |
|---|---|---|---|
| `timeout` | Absolute unix time. Before it only release or refund work. From it, a party may engage the arbiter. | the seller, at creation | `now + timeout_min ≤ timeout ≤ now + timeout_max`, in federation time |
| `resolution_period` | Seconds the arbiter has to rule once engaged (at least 10 minutes in the module). | the seller | within `[resolution_period_min, resolution_period_max]` |
| `resolve_by` | `engage_time + resolution_period`. | the federation | solver alerts (Track D) |

Every guardian votes with its own clock, and the federation time is the highest value a threshold of guardians has reached, rounded down to a full minute. Client-side checks can therefore be slightly off, and the federation always decides. Mostro reads the time through the reader and allows a small tolerance on the bounds. Until the first votes are in, the federation time is 0, and Mostro treats that as not available.

**A dispute cannot be ruled before `timeout`.** A party can open a dispute with Mostro at any time, but the contract only accepts the arbiter's ruling once a party has engaged the arbiter, and that is only possible from `timeout` on. The node's `timeout_min` is therefore also the earliest a solver can settle a dispute. It has to be long enough for a normal fiat payment and short enough that this wait is acceptable.

**Time between creating a contract and having it accepted.** The seller creates the contract first, and Mostro checks it later. A timeout that was exactly `timeout_min` at creation is shorter by then, so a strict lower bound would reject an honest seller after their funds are locked. The rules are:

- The escrow request gives the seller the full `timeout_min` to create with, and says how long they have to get the contract accepted (`accept_window_secs`). That is the waiting-payment window (`expiration_seconds`), the same time after which a take with no escrow expires.
- At acceptance, Mostro lowers the bound by that window: `timeout ≥ now + timeout_min − accept_window_secs`, plus the usual tolerance. A seller who creates the contract promptly and submits it within the window always passes.
- The upper bound is not relaxed, because time passing only brings `timeout` closer.
- The cost is that `timeout_min` is guaranteed only to within one window, which is short next to `timeout_min`.

If acceptance fails anyway, [Creation and lock](#creation-and-lock) describes how the seller gets the funds back.

The funder can never reclaim funds alone: the contract only leaves `Active` by a funder release, a recipient refund, or an arbiter engagement. That shapes the cases to plan for:

- **A seller who stalls.** They cannot take the sats back. After `timeout` the buyer engages, and the arbiter rules or the fallback applies.
- **A silent arbiter with a seller-favouring fallback.** If `default_fallback` is `Refund`, a seller who was already paid in fiat can engage and wait out a silent arbiter to get the sats back. For that reason the node dictates the fallback (see the next section). A split is the default, and `SwapArbiter` to a backup arbiter is the stronger option for production.
- **A trade that is abandoned.** The seller's sats stay locked until `timeout` plus a dispute. `timeout_max` bounds how long a seller can lock their own funds, and `timeout_min` has to cover a realistic fiat payment window.

## Contract Terms a Node Accepts

A node publishes its policy in the info event and rejects any contract that deviates from it. The validation lives in one pure function that the daemon and the clients share (FF-2).

| Term | Rule |
|---|---|
| `federation_id` | equals the order's federation and is on the node's allow-list |
| `status` | `Active` |
| `funder_key` | its x-only form equals the order's seller trade key |
| `recipient_key` | its x-only form equals the order's buyer trade key |
| `arbiter_key` | its x-only form equals the node's arbiter key |
| `arbiter_fee_key` | exactly `[node fee key]` |
| `amount` | `order.amount × 1000` msats exactly |
| `arbiter_fee` | exactly the fee the node computes for the amount (see [Fees](#fees)) |
| `timeout` | within the policy bounds, with the lower bound lowered by the accept window (see [Time](#time)) |
| `resolution_period` | within the policy bounds |
| `default_fallback` | equals the node's policy; `SwapArbiter` successors must be keys the node lists, and each successor's fee follows the same rule as `arbiter_fee` |
| `contract_hash` | equals the hash in the seller's message (the federation already checked the hash against the terms when it accepted the contract) |
| `(federation_id, escrow_id)` | not already attached to another order (S6) |

Keys are compared x-only, as the module does. The escrow request tells clients to use the `02`-prefixed form, so that digests covering all 33 bytes agree everywhere.

## Keys

| Key | Where it lives | Notes |
|---|---|---|
| buyer and seller trade keys | Mostro clients | one per escrow; the module treats Nostr x-only keys as `02‖x` |
| **arbiter key** | `mostrod` | the node's Nostr key. In the contract it is `02‖x`, and BIP-340 signing only uses x. A dedicated arbiter key can replace it later without changing the contract format. |
| **fee key** | the operator's Fedimint client (`get_arbiter_fee_pubkey`, child 1 of the module root secret) | configured in `settings.toml` as a public key. It **must differ** from the arbiter key, because the module requires every key in a contract to be distinct. |

Because the operator's client claims the fees itself, the daemon needs no wallet and no delegation to be paid.

The arbiter key and the fee key are the same in every contract of a node, and the federation lists contracts by key, so anyone can list the contracts a node arbitrates. Trade keys are per order, so those contracts do not reveal who the parties are.

## Fees

Three fees are involved. The arbiter fee is a term of the contract, the federation fee is charged by the federation when the contract is created, and the Mostro platform fee is not handled by the escrow at all.

**Arbiter fee.** This is a term of the contract (`arbiter_fee`). It is paid only when the arbiter rules, it comes out of `amount`, and it is split equally between the fee keys. A release, a refund or a fallback pays no arbiter fee, because nobody did any work. Since it comes out of `amount`, the winner of a ruled dispute receives `amount - arbiter_fee` rather than the full amount. The seller does not choose the amount. The node computes it from the trade amount (`arbiter_fee_bps` of it, with a floor of `min_arbiter_fee_msats`), states it in the escrow request, and accepts the contract only if `arbiter_fee` is exactly that value. Without this, a seller could set the fee close to the whole amount, and the winner of a dispute would receive almost nothing. The operator's fee key is the one in every contract, so the operator collects the fee with its own client. This is how dispute work gets paid.

**Federation fee.** The federation charges one fee, when the contract is created: a base amount plus a small amount per key in the contract. The defaults are 1 sat plus 100 msat per key, so a contract with the funder, recipient, arbiter and one fee key costs 1.4 sat. It does not depend on `amount`. Every later action (release, refund, engage, ruling, fallback, swap, claim) is free, so a buyer with an empty wallet can still collect, and a small claim entry is not eaten by a fee. The client that creates the contract pays `amount` plus this fee. In Mostro that is the seller's client, so the seller needs a little more than the trade amount. The fee is not a term of the contract, so it does not change the amount Mostro checks. It is charged when the contract is created, so a contract that Mostro rejects has already paid it. Apps show the seller `amount + total_fee` before they pay, using a fee quote from the escrow client (`create_escrow_fee_quote`). That quote comes with the federation fee change in the escrow module, see [Module Changes This Design Depends On](#module-changes-this-design-depends-on).

**Mostro platform fee.** The `mostro.fee` setting is a fee on the trade itself. The escrow cannot take it: a release pays the recipient the full contract amount in one transaction, and the module has no place to deduct anything for a third party on the happy path. In this first version Fedimint mode therefore charges no platform fee. `mostro.fee` must be `0` while the mode is enabled, and the dev fee, which is a share of the platform fee, is zero with it. Collecting a platform fee on Fedimint trades is its own track (`06`), to be written once the mechanism is designed.

## What Clients Have to Do

For each step, the Mostro client needs to do the following.

| Step | Client work |
|---|---|
| Choose a federation | The maker names a federation in `new-order` (`fedimint_federation_id`), picked from the node's info event. |
| Lock | Validate the request terms locally. Quote the federation fee (`create_escrow_fee_quote`, RPC `get_creation_fee_quote`, which needs the module change listed below) and show the seller `amount + total_fee`, where `num_keys` is 3 + the fee keys + Σ(1 + the fee keys of each successor). Call `create_escrow(funder_key = P_S, ...)`; the timeout is a duration, which the client turns into a deadline from federation time. Wait until the contract is accepted, then send `AddFedimintEscrow`. |
| Release | The seller gets the digest for `Resolution(Release)`, signs it with the trade key and sends it to the buyer. |
| Collect | The buyer signs the `Delegation(FunderRelease, P_B)` digest and calls `resolve_escrow` with the release signature. The federation charges nothing for this, so the buyer's client needs no ecash of its own. |
| Cancel | The buyer signs `Resolution(Refund)`, and the seller submits `RecipientRefund`. |
| Dispute | After `timeout`, sign the `Engage` and `Delegation(ArbiterEngaged)` digests and call `engage_arbiter`. |
| Ruling | Any key of the contract submits `ArbiterOutcome`, then each key calls `ClaimPayout`. |
| Payout | The ecash lands in the **client that submitted**, and the app has to move it onward (Lightning, an ecash transfer). |

Apps should recompute every digest themselves and sign only when it matches the one the client returned. The module docs describe the check. A TypeScript/WASM digest library tested against the same vectors is the matching client-side deliverable.

## Module Changes This Design Depends On

The escrow module in the `escrow_module` branch linked above does not provide everything this design uses. These changes are prerequisites, and they are made in the escrow module, not in Mostro:

- **Federation time in the client.** The reader needs the federation time. The client module has it only as an internal method today (`federation_unix_time`), and its RPC offers `get_contract` and `get_claim_pool` but no time call.
- **The creation fee quote.** `create_escrow_fee_quote(amount, num_keys)` and its RPC `get_creation_fee_quote` come with the federation fee. The RPC dispatcher of that branch does not have them yet, so a client cannot quote the fee until that change is released.

Track A's client work starts from a module release that contains both.

## Protocol Additions (`mostro-core`)

The Fedimint protocol surface does not exist in `mostro-core` yet, so it ships first as its own release (FF-0). Everything is additive and optional on the wire.

- `Action::{FedimintEscrowRequest, AddFedimintEscrow, FedimintEscrowLocked}`. Track D adds an action to deliver a ruling.
- `Payload::{FedimintEscrowTerms, FedimintLockProof}`, plus a ruling payload in Track D.
- `CantDoReason::{InvalidFedimintContract, FedimintEscrowNotFound, FedimintFederationUnavailable, InvalidFederation, FedimintEscrowNotLocked, FedimintNotDisputed}`.
- `Order.{fedimint_federation_id, fedimint_escrow_id, fedimint_contract_hash, fedimint_escrow_locked_at}` and `SmallOrder.fedimint_federation_id` (the maker's choice).
- The read-only Fedimint escrow block of `OrderInfo`, used by `admin-order-info`, comes with Track A in its own release.

## Out of Scope and Future Work

- The platform fee mechanism (own track).
- A FROST arbiter consortium of solvers, share recovery, and per-member rulings records.
- An embedded read-only API client behind a Cargo feature, if the reader service turns out to be awkward to run.
- Split rulings from the solver UI.
- Guardian and arbiter conflict-of-interest checks, arbiter bonds and capacity limits across apps, and discovery of eligible arbiters.
- A multi-federation order book in clients.
- The admin gRPC API in Fedimint mode, which needs a Lightning client today.
