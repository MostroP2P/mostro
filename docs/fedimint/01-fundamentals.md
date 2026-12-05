# Fedimint Escrow — Fundamentals (Foundation Milestone)

**Status:** Draft for review · **Target:** `main` ·
**Feature flag:** `[fedimint].enabled`, defaults to `false`

This document is the engineering plan for the **foundation** of Fedimint escrow in `mostrod`. It does not implement any trade flow. Its single goal is to put every shared scaffold in place, on `main`, **without changing how the daemon behaves today**, so that the feature tracks (lock / release / cooperative cancel / dispute) can afterwards be built on disjoint files.

Read [`00-architecture.md`](./00-architecture.md) first for the model, the trust assumptions and the trade lifecycle. This document assumes it.

---

## 1. Goals and non-goals

### Goals
- Land all **shared, conflict-prone scaffolding** for Fedimint on `main` in small PRs, each independently reviewable and shippable.
- After the milestone: a node configured with `[fedimint] enabled = true` **boots without LND** and runs, whether or not its federations can be reached. Every trade action is rejected with `CantDo(InvalidAction)`. No trade can be completed yet.
- Keep `mostrod` behaviourally identical when Fedimint is **off**.
- Leave the feature tracks free to work in parallel.

### Non-goals (explicitly out of scope here)
- Any trade flow: lock, release, cancel, dispute. Those are the feature tracks (docs 02–05).
- The platform fee mechanism (`00-architecture.md`, Fees). The foundation requires `mostro.fee == 0` in this mode instead.
- Changes to the Lightning or Cashu flows beyond additive seams and the "no LND" gates (FF-4).
- FROST consortium support, arbiter discovery and bonds.
- Testing against a live federation. The escrow module and the reader live in the `fedimint-escrow` repository, which already runs its own federation tests. Mostro tests its own logic against a mock reader and does not run a federation in its CI (see §6, FF-2).

---

## 2. Non-negotiable principles (merge gates)

Every PR in this milestone is reviewed against these. A PR that cannot satisfy all four is mis-scoped and must be split.

1. **Off-by-default, behaviour-preserving.** With `[fedimint]` absent or `enabled = false`, the daemon behaves exactly as it does on `main` today. This is verified by the existing test suite staying green *unmodified* (tests may be *added*, not *changed to accommodate new behaviour*). The one exception is a mechanical compile fix, such as naming a new field in a struct literal, which the PR must call out.
2. **Atomic and shippable.** Each PR is self-contained and leaves `main` releasable. No PR depends on a *future* PR to compile or pass CI.
3. **Additive only.** New modules, new config keys, new DB helper functions. No existing public signature changes in a way that affects the other escrow modes. **One reviewed exception:** FF-3 ships a single additive migration (new nullable columns and one partial unique index), because the Fedimint escrow columns do not exist yet. The schema is frozen after FF-3, and no track adds a migration for escrow fields.
4. **Inert until wired.** New code added before the integration PR (`FF-4`) must be unreachable at runtime (dead-but-tested library code). The single PR that makes Fedimint code reachable is `FF-4`, and even then only the *boot path*. All *handlers* still return "not implemented".

---

## 3. Baseline

### Already on `main` (reused, not re-implemented)

| Item | Where | How Fedimint uses it |
|---|---|---|
| `EscrowBackend` seam and its stub | `src/escrow.rs` | Left alone. No new trait methods; handlers branch on the escrow mode (§4.7). |
| `CashuSettings` (`deny_unknown_fields`) and `Settings::{get_cashu, is_cashu_enabled}` | `config/types.rs`, `config/settings.rs` | `FedimintSettings` follows the same shape, including `deny_unknown_fields`. |
| `EscrowMode { Lightning, Cashu }` | `config/types.rs` | Gains a `Fedimint` variant (FF-1). |
| `accept_event` / `finalize_dispatch` (shared event prologue and error tail) | `src/app.rs` | Reused as they are. `run_fedimint` differs from `run_cashu` only in the dispatch call. |
| `dispatch_cashu` allow-list and the action-ownership matrix | `src/app.rs` | `dispatch_fedimint` uses the same rule (FF-4). |
| `InfoEscrow` and `escrow_tags` | `src/nip33.rs` | Gains a `Fedimint` variant (FF-4). |
| `CashuMints::connect_configured` (an unreachable mint is a warning, not a boot failure) | `src/cashu/mints.rs` | Same approach for connecting federations. |
| `AppContext::with_cashu_mints`, `with_maintenance` | `src/app/context.rs` | `with_fedimint` follows the same pattern. |
| `MaintenanceState::load_for_cashu` | `src/app/maintenance.rs` | Fedimint mode has the same need: there is no LND to resync. |
| Admin RPC server not started when there is no Lightning client, with a warning | `src/main.rs` | Same behaviour and warning. |

### Not on `main` (owned by this milestone)

| Item | PR |
|---|---|
| Fedimint protocol surface in `mostro-core` | **FF-0** (separate repo and release) |
| `[fedimint]` settings, `EscrowMode::Fedimint`, validation | FF-1 |
| `FederationReader` trait, reader client, contract rules, digests, mock | FF-2 |
| `fedimint_*` columns and DB helpers | FF-3 |
| Boot, `run_fedimint`, context, scheduler gating | FF-4 |

> **Design consequence:** the protocol and the schema have to land before the daemon work, so this foundation is slightly larger than a milestone that starts with both already on `main`. The risk surface stays contained the same way: everything except FF-4 is dead-but-tested library code.

---

## 4. Locked design decisions (do not re-litigate per PR)

1. **Global mode switch, not per-order.** A node runs in exactly one escrow mode, `lightning` (default), `cashu` or `fedimint`, fixed in `settings.toml`. In `fedimint` mode the LND connector is **not initialised** at boot.
2. **The maker chooses the federation; the node gates it.** Each order names its federation, and the node publishes the order only if that federation is in `[fedimint].federations`. There is **no open mode** where any federation is accepted: connecting a daemon to an arbitrary federation is both a resource problem and a trust problem.
3. **Coordinator and arbiter signer, not a wallet.** The daemon reads contracts, validates them, advances orders and signs rulings. It never holds ecash and never submits a federation transaction (safety rule S2).
4. **Trade keys for funder and recipient.** The node's Nostr key is the arbiter key. A separate, operator-held fee key (a public key in config) receives arbiter fees.
5. **Modes are mutually exclusive.** `fedimint.enabled` together with `cashu.enabled` or `anti_abuse_bond.enabled` is a hard config error at startup.
6. **`mostro-core` extension first (FF-0).** The new actions, payloads and reasons carry the `Fedimint` prefix. The daemon depends on a released version of the crate.
7. **No new escrow trait.** Handlers branch on `Settings::escrow_mode()`, and `EscrowBackend` keeps its current shape.
8. **Federation access goes through a trait.** `FederationReader` hides how contract state is fetched. The first implementation talks to a read-only reader service over HTTP/JSON, which keeps the `fedimint-*` crates out of `mostrod`.
9. **Federation time decides deadlines** (safety rule S4).
10. **No platform fee yet.** `mostro.fee == 0` is required while Fedimint mode is enabled.
11. **Mock-based testing.** Mostro's tests run against a mock `FederationReader`. What a real federation does is tested in the `fedimint-escrow` repository.

---

## 5. Foundation milestone — overview

Five PRs. FF-0 is a prerequisite in another repository. FF-1 to FF-3 are independent of one another (FF-3 needs FF-0 for the `Order` fields). FF-4 is the integration join and merges last and alone.

```mermaid
flowchart TD
  subgraph W0["Wave 0 — prerequisite (mostro-core repo)"]
    FF0["FF-0 · mostro-core release<br/>actions, payloads, CantDo, Order/SmallOrder fields"]
  end
  subgraph W1["Wave 1 — parallel"]
    FF1["FF-1 · Config + EscrowMode::Fedimint<br/>(validation, no wiring)"]
    FF2["FF-2 · fedimint library<br/>reader trait, reader client, contract rules,<br/>digests + vectors, mock"]
    FF3["FF-3 · Migration + DB helpers<br/>(lock CAS, uniqueness)"]
  end
  subgraph W2["Wave 2 — integration (merges last)"]
    FF4["FF-4 · Boot + run_fedimint + AppContext<br/>+ scheduler gating"]
  end
  FF0 --> FF3
  FF0 --> FF4
  FF1 --> FF4
  FF2 --> FF4
  FF3 --> FF4
  FF4 --> DONE["Foundation done:<br/>node boots in fedimint mode,<br/>trade actions blocked"]
```

**Reading the graph:** the critical path is `FF-0 → (FF-1, FF-2, FF-3) → FF-4`. FF-3 and FF-4 are the only PRs that wait for the `mostro-core` release. FF-4 gets the new `mostro-core` pin from FF-3, so FF-3 merges before it.

---

## 6. PR specifications

Each PR below lists: **scope**, **files**, **what it must NOT do**, **backwards-compat guarantee**, **tests**, **dependencies**, and **conflict surface**.

### FF-0 · `mostro-core` protocol release (Wave 0, other repository)

**Scope.** The additive protocol surface from `00-architecture.md`. Bump the crate version, then pin it in the daemon `Cargo.toml` as part of the first daemon PR that needs it (FF-3).

**Files (`mostro-core`).**
- `message.rs`: `Action::{FedimintEscrowRequest, AddFedimintEscrow, FedimintEscrowLocked}`; `Payload::FedimintEscrowTerms(FedimintEscrowTerms)` and `Payload::FedimintLockProof(FedimintLockProof)`; `MessageKind::verify()` arms (payload-shape checks only).
- `error.rs`: `CantDoReason::{InvalidFedimintContract, FedimintEscrowNotFound, FedimintFederationUnavailable, InvalidFederation, FedimintEscrowNotLocked, FedimintNotDisputed}`.
- `order.rs`: `Order.{fedimint_federation_id, fedimint_escrow_id, fedimint_contract_hash, fedimint_escrow_locked_at}` (all `Option`), `SmallOrder.fedimint_federation_id`. `OrderInfo` is **not** changed here. Its escrow block comes with Track A, so no full `OrderInfo` literal in the daemon breaks when FF-3 bumps the pin.

**Payload shapes** (all strings are hex; amounts are in msats).

```rust
pub struct FedimintEscrowTerms {          // Mostro → seller
    pub federation_id: String,
    pub amount_msats: u64,
    pub buyer_pubkey: String,             // P_B, x-only hex (use 02‖x in the contract)
    pub arbiter_pubkey: String,           // node arbiter key
    pub arbiter_fee_keys: Vec<String>,    // exactly the node's fee key(s)
    pub arbiter_fee_msats: u64,           // the exact fee the contract must carry
    pub timeout_min_secs: u64,  pub timeout_max_secs: u64,   // bounds at creation
    pub accept_window_secs: u64,          // time the seller has to get the contract accepted
    pub resolution_min_secs: u64, pub resolution_max_secs: u64,
    pub default_fallback: String,         // same syntax as FallbackPolicy::from_str
}

pub struct FedimintLockProof {            // seller → Mostro
    pub federation_id: String,
    pub escrow_id: String,
    pub contract_hash: String,            // consistency check against the contract
}
```

**Must NOT.** Change any existing variant, field or `verify()` arm. Change the signature of `SmallOrder::new` or of any other constructor the daemon calls (the daemon's tests call `SmallOrder::new` with its current arguments); the new fields start as `None` inside the constructor.

**Backwards-compat guarantee.** The new fields are `Option` or `#[serde(default)]` and are skipped when absent, so existing wire fixtures serialise byte-identically.

**Tests.** Round-trips; a legacy JSON without the new keys deserialises to `None`; the existing `verify()` tests stay green unmodified.

**Dependencies.** None. **Conflict surface.** `mostro-core` only.

---

### FF-1 · Config and escrow mode (no boot change)

**Scope.** Fedimint configuration and escrow-mode resolution, with validation. Nothing reads it at runtime except config validation.

**Files.**
- `src/config/types.rs`: `FedimintSettings` and the `EscrowMode::Fedimint` variant.
- `src/config/settings.rs`: `pub fedimint: Option<FedimintSettings>` (`#[serde(default)]`), `Settings::{get_fedimint, is_fedimint_enabled}`. `escrow_mode()` returns `Fedimint` when enabled. Add `Settings::uses_lnd()` (true when the mode is `Lightning`), **defined but not yet called**.
- `src/config/util.rs`: validation in `validate_mostro_settings` (rules below) and the temporary startup gate.
- `src/config/wizard.rs`, `settings.tpl.toml`: a commented `[fedimint]` block.

```toml
[fedimint]
enabled = false
# Federations a maker may choose. invite_code is what the reader uses to join.
federations = [
  { invite_code = "fed11..." },
]
# Base URL of the read-only federation reader. Use https unless the reader runs on this machine.
reader_url = "http://127.0.0.1:8484"
# Public key of the operator's Fedimint client (get_arbiter_fee_pubkey). Must differ
# from the node key. 64-hex x-only or 66-hex compressed.
arbiter_fee_pubkey = ""
# Policy a contract must satisfy.
# The arbiter fee is a share of the trade amount, paid only if the arbiter rules.
arbiter_fee_bps = 100
min_arbiter_fee_msats = 1000
escrow_timeout_min_hours = 24
escrow_timeout_max_hours = 168
resolution_period_min_hours = 72
resolution_period_max_hours = 720
default_fallback = "split:5000:5000"     # refund | split:<f>:<r>
```

**Validation** (all startup-fatal when `enabled`):
- every `invite_code` parses, there is at least one federation, and federation ids are distinct;
- `reader_url` is an `https` URL, or an `http` URL whose host is loopback (`localhost`, `127.0.0.0/8` or `::1`). The daemon trusts what the reader reports, so a remote reader has to be authenticated by TLS, and certificate validation cannot be turned off;
- `arbiter_fee_pubkey` parses, and its x-only form differs from the node key (the module requires every contract key to be distinct);
- `600 ≤ resolution_period_min ≤ resolution_period_max` (in seconds; 600 is the module's minimum) and `escrow_timeout_min ≤ escrow_timeout_max`;
- `1 ≤ arbiter_fee_bps ≤ 1000` and `min_arbiter_fee_msats ≥ 1`;
- `default_fallback` parses and satisfies `FallbackPolicy::is_valid` (splits add up to 10 000 bps);
- not combined with `cashu.enabled` or `anti_abuse_bond.enabled`;
- **`mostro.fee == 0`** (until the fee track).

**Temporary startup gate.** Until FF-4 wires the boot path, `main.rs` would ignore `[fedimint]` and start a Lightning node, with no sign that the setting was dropped. FF-1 therefore adds one check, kept apart from the validation above, that rejects `enabled = true` at startup with `Fedimint escrow mode is not available yet`. FF-4 deletes it in the same PR that adds the boot branch. The validation functions are tested directly, so the tests for the enabled block do not go through the gate.

**Must NOT.** Touch `main.rs`, the scheduler, `AppContext` or any handler. `deny_unknown_fields` applies, so a misspelled key fails fast instead of being ignored.

**Backwards-compat guarantee.** `[fedimint]` absent ⇒ `get_fedimint() == None` ⇒ `is_fedimint_enabled() == false` ⇒ `escrow_mode()` is `Lightning` or `Cashu` exactly as before.

**Tests.** Absent, disabled and enabled blocks; every validation rule above, positive and negative; mutual exclusion; unknown-key rejection; the temporary gate rejects an enabled block. Existing `EscrowMode` matches must still compile (add the new arm, or use `uses_lnd()` where "not Lightning" is what is meant).

**Dependencies.** None. **Conflict surface.** `config/*`, `settings.tpl.toml` (additive). **Parallel with.** FF-2, FF-3.

---

### FF-2 · `fedimint` library

**Scope.** A self-contained module, `src/fedimint/`. Pure library, **not wired into the daemon**. It has five parts, all unit-testable offline:

1. **`FederationReader` trait and view types** (`mod.rs`).
2. **Reader client** (`sidecar.rs`): the HTTP/JSON implementation of the trait. It refuses plain HTTP to a non-loopback host, as a second line of defence behind the config validation.
3. **Contract rules** (`rules.rs`): `check_contract`.
4. **Digests** (`digest.rs`): the three message preimages and the arbiter signature, checked against the published vectors.
5. **Mock** (`mock.rs`, `#[cfg(test)]` or a `test-util` feature): an in-memory reader, so FF-4 and the later tracks can test handlers without a federation.

**Files.**
- `src/main.rs`: `pub mod fedimint;` only.
- `Cargo.toml`: the HTTP client and hashing crates already in the tree. **No `fedimint-*` crates.**
- `tests/fixtures/fedimint/`: JSON examples of `ContractView` and `ClaimPoolView` (an active contract, a disputed one, one per terminal status). The reader's own tests in the `fedimint-escrow` repository can check their output against the same files, which is how the two repositories stay in agreement on the format.

**Trait.**

```rust
#[async_trait]
pub trait FederationReader: Send + Sync {
    fn federation_id(&self) -> &str;                                   // 64 hex
    async fn consensus_time(&self) -> Result<u64, ReaderError>;        // unix secs
    async fn get_contract(&self, escrow_id: &str)
        -> Result<Option<ContractView>, ReaderError>;
    async fn get_claim_pool(&self, escrow_id: &str)
        -> Result<Option<ClaimPoolView>, ReaderError>;
}

pub enum ReaderError { Unavailable(String), Protocol(String) }
```

`ContractView` is **Mostro's own versioned type** (`schema_version = 1`), not Fedimint's internal serialization. It carries `escrow_id`, `federation_id`, `funder_key`, `recipient_key`, `arbiter_key`, `arbiter_fee_keys[]`, `amount_msats`, `arbiter_fee_msats`, `contract_hash`, `timeout`, `resolution_period`, `default_fallback` (`Refund | Split{..} | SwapArbiter{successors}`) and `status` (`Active | Disputed{resolve_by, swaps_used} | Released | Refunded | Split`). Each terminal status carries `{ by, at }`, where `by` is `FunderRelease`, `RecipientRefund`, `ArbiterRuling{arbiter}` or `Fallback{silent_arbiter}`. The reader does the translation, which keeps Mostro independent of Fedimint's serialization.

**Reader API** (implemented in the `fedimint-escrow` repository).

| Method | Path | Purpose |
|---|---|---|
| `POST` | `/v1/federations` `{invite_code}` | join a federation (idempotent); returns `federation_id` |
| `GET` | `/v1/federations/{id}/time` | `consensus_unix_time` |
| `GET` | `/v1/federations/{id}/contracts/{escrow_id}` | `ContractView`, or 404 |
| `GET` | `/v1/federations/{id}/claims/{escrow_id}` | `ClaimPoolView`, or 404 |

The escrow client module already offers `get_contract` and `get_claim_pool` through its module RPC. The federation time is only an internal method of the client today (`federation_unix_time`), so the reader needs it exposed.

**Contract rules.**

```rust
pub struct ExpectedTerms {            // derived by Mostro from the order and the node, never from the seller's message
    pub federation_id: String,
    pub seller_trade_key: PublicKey,  pub buyer_trade_key: PublicKey,
    pub arbiter_key: PublicKey,       pub arbiter_fee_keys: Vec<PublicKey>,
    pub amount_msats: u64,
    pub arbiter_fee_msats: u64,       // computed by arbiter_fee_msats() below
}
pub struct Policy { /* from FedimintSettings and `expiration_seconds`, in seconds, msats and bps */ }

/// `max(amount × arbiter_fee_bps / 10 000, min_arbiter_fee_msats)`, rounded down.
/// Used both for the escrow request and for `check_contract`.
pub fn arbiter_fee_msats(policy: &Policy, amount_msats: u64) -> u64;

pub fn check_contract(
    view: &ContractView, expected: &ExpectedTerms, policy: &Policy, federation_now: u64,
) -> Result<(), ContractRejection>;
```

It enforces every row of the "Contract Terms a Node Accepts" table in `00-architecture.md` except uniqueness (checked in the DB), with a small tolerance (120 s) on the time bounds. The lower bound on `timeout` is lowered by the accept window (`expiration_seconds`), as described in the Time section of `00-architecture.md`, and `arbiter_fee` must equal the computed fee exactly. Each `ContractRejection` variant says whether it is a term mismatch or a federation mismatch. The mapping to `InvalidFedimintContract` and `InvalidFederation` is written in Track A, because those reasons come with the FF-0 release that FF-2 does not wait for.

**Digests.** `resolution_digest`, `engage_digest` and `delegation_digest` build the preimages described in the module docs and hash them. `sign_resolution(keypair, digest)` is BIP-340 over the digest **without hashing it again**. The fixture inputs are: federation id `11` repeated 32 times, escrow id `22` repeated 32 times, contract hash `33` repeated 32 times, actor `02c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5` (the key of secret 2) and submitter `02f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9` (the key of secret 3).

| Message | Digest |
|---|---|
| engage | `55a48e0860db686e536d446f4f4fadb8a20e6bcc92065f3bb2540e80db8f2e4e` |
| resolution, `Release` | `5f71112ab659a6212f33ac565ee2f97532ad0f5c0142268e30b33f997ce3e2e2` |
| resolution, `Refund` | `d20a3c04e9631df3ce93f357b9e99dc3d78216301f7e14f76e12ec505d29c4a8` |
| resolution, `Split` 2500 / 7500 | `a35db741d9b13daedf71d1e2eb1d738d3400472d7501b3dbfe408f49e17d4910` |
| delegation, `FunderRelease` | `9ba97dba337c248d000cb1da224c685dd73d961d540be70dbc32a1f30af9f65b` |
| delegation, `ClaimPayout` | `d25f411da221ad65be13743c31e2090c15448f72b5fe81b272b6e7746f54e529` |

Mostro only signs resolutions, but all six vectors go into the tests so the library works as a full conformance check.

**Must NOT.** Be called from any handler, `AppContext` or the boot path. Contact any host other than loopback in any test.

**Backwards-compat guarantee.** An unreferenced module and no new heavy dependencies.

**Tests.** Everything runs offline, with plain `#[test]` and `#[tokio::test]`.
- `check_contract`: accept a valid contract; reject every mismatched term (each key, the amount, an arbiter fee that differs from the computed one in either direction, the timeout and resolution bounds, the fallback, a status other than `Active`, the wrong federation, a duplicate or extra fee key); the `02` and `03` forms of the same key compare equal.
- The timeout lower bound: a contract created at exactly `timeout_min` passes when it is checked up to one accept window plus the 120 s tolerance later, and fails one second after that. The arbiter fee function respects its floor and rounds down.
- Digests: the six vectors above, and a signature that verifies against the arbiter key's x-only form for a node key with odd Y.
- Reader client against a small HTTP server on loopback: it refuses `http` for a non-loopback host, 404 gives `None`, a 5xx or a timeout gives `Unavailable`, a malformed body gives `Protocol`, and every request has a timeout.
- The JSON fixtures parse into `ContractView` and `ClaimPoolView`.

**Dependencies.** None. **Conflict surface.** A new module, the fixtures and one `mod` line. **Parallel with.** FF-1, FF-3.

---

### FF-3 · Migration and DB helpers

**Scope.** The schema for the Fedimint escrow and the helpers over it. This is the only migration in the milestone.

**Migration `fedimint_escrow_fields`** (additive):

```sql
ALTER TABLE orders ADD COLUMN fedimint_federation_id TEXT;
ALTER TABLE orders ADD COLUMN fedimint_escrow_id TEXT;
ALTER TABLE orders ADD COLUMN fedimint_contract_hash TEXT;
ALTER TABLE orders ADD COLUMN fedimint_escrow_locked_at INTEGER;
-- Safety rule S6: one escrow, one order.
CREATE UNIQUE INDEX idx_orders_fedimint_escrow
  ON orders (fedimint_federation_id, fedimint_escrow_id)
  WHERE fedimint_escrow_id IS NOT NULL;
```

**Helpers (`src/db.rs`).**
- `update_order_fedimint_escrow(pool, order_id, federation_id, escrow_id, contract_hash, locked_at, expected_status, new_status) -> Result<LockOutcome, MostroError>` is one atomic `UPDATE … WHERE id = ? AND status = ? AND fedimint_escrow_locked_at IS NULL`. `LockOutcome` is `Locked`, `NoMatch` or `EscrowTaken`. A unique-index violation is reported as `EscrowTaken` (the concurrent-reuse race), which is distinct from `NoMatch` (no row matched). `NoMatch` is ambiguous: the status moved on, it was a replay, or the order was locked with a different escrow in the meantime. Track A's lock handler re-reads the order to tell these apart, as `classify_zero_row_cas` does in the Cashu lock handler.
- `fedimint_escrow_in_use(pool, federation_id, escrow_id, order_id) -> Result<bool, _>` is the cheap pre-check done before the federation round trip.
- `find_locked_fedimint_orders(pool) -> Result<Vec<Order>, _>` selects `WHERE fedimint_escrow_locked_at IS NOT NULL`, with **no status predicate**. The lock update advances the status in the same write, so a status filter would skip rows that were legitimately locked and have already moved on.

**Must NOT.** Alter existing columns or migrations, or be called from a hot path.

**Backwards-compat guarantee.** The columns are nullable, so existing rows and queries are unaffected. The `mostro-core` version pin (FF-0) is bumped in this PR. FF-0 adds no field to a struct that the daemon builds with a full literal (`OrderInfo` is deliberately left for Track A), so the bump needs no other source edit. Before bumping, check with `rg 'OrderInfo \{' src`. If FF-0 changed it anyway, name the new field in every production and test literal, which is the mechanical exception in principle 1.

**Tests.** On in-memory SQLite: the lock update succeeds once and is idempotent on replay; a status mismatch gives `NoMatch`; the same escrow on a second order gives `EscrowTaken`; `find_locked_fedimint_orders` includes a locked order that has already moved to `FiatSent`. Existing DB tests pass unmodified.

**Dependencies.** FF-0. **Conflict surface.** `db.rs` (additive), `migrations/`, `Cargo.toml` (version pin). **Parallel with.** FF-1, FF-2.

---

### FF-4 · Boot, `run_fedimint`, `AppContext`, scheduler gating (integration)

**Scope.** The single integration PR. A Fedimint-mode node **boots and runs** with no LND and routes events through an event loop in which every trade action returns `CantDo(InvalidAction)`. At boot it tries to reach each configured federation through the reader, but nothing depends on that succeeding: an unreachable reader or federation is a warning, and the node keeps running. This is what makes the PR testable without a federation. It is deliberately small: anything that is only useful once orders exist (the federation list in the info event, order tags, `AdminOrderInfo` details) belongs to Track A.

**Files.**
- `src/fedimint/registry.rs` (new): `FedimintFederations`. `connect_configured(settings, connector)` takes the way of reaching a federation as a parameter. In production the connector is the reader client from FF-2, which asks the reader to join the federation. In tests it returns mock readers. Each reachable federation is kept as one `FederationReader` per federation id. An unreachable one is a **warning, not a boot failure**: orders on it fail with `FedimintFederationUnavailable` until it is back.
- `src/app/context.rs`: `with_fedimint(Arc<FedimintFederations>)` and an accessor `fedimint()`. Contexts for the other modes leave it `None`.
- `src/main.rs`: after the Cashu block, `if Settings::is_fedimint_enabled()` skips `LndConnector::new()` and the LN probe, connects the federations, warns if `[rpc].enabled` (same message as in Cashu mode), calls `install_spam_gate()`, loads the maintenance state the same way Cashu mode does (there is no LND to resync), builds the context, calls `start_scheduler`, and returns `run_fedimint(ctx).await`. The Lightning and Cashu branches are untouched. `main()` cannot be driven from a test, so the Fedimint branch builds its context in a separate function that takes the connector as a parameter, and the tests call that function. Before it connects anything, the branch refuses to start while the database still shows open Lightning escrow (the `escrowed_orders`, `inflight_payouts`, `inflight_dev_fees`, `open_bonds` and `pending_bond_payouts` counters of `drain_counters`), because nothing in Fedimint mode could settle it. Pending orders hold no funds and are not counted; Track A's take handler refuses an order that names no federation. Switching modes on a reused database therefore needs the node to be drained first.
- `src/app.rs`: `run_fedimint(ctx)` and `dispatch_fedimint`. It does **not** copy the loop prologue. It calls `accept_event` and `finalize_dispatch`. See the dispatch rule below.
- `src/scheduler.rs`: the gates that mean "no LND" currently read `!is_cashu_enabled()`. Switch them to `uses_lnd()` so Fedimint mode skips the Lightning jobs. Mode-agnostic jobs (expiry, rates, info publication) keep running, but the bond-release block in `job_expire_pending_older_orders` is a "no LND" gate and moves to `uses_lnd()` too: a database reused from an earlier Lightning run can still hold bond rows, and the release helpers need LND. **Audit every `is_cashu_enabled()` call site.** Each one is either "no LND" (move to `uses_lnd()`) or "Cashu-specific" (leave it).
- `src/config/util.rs`: delete the temporary startup gate from FF-1, together with its test.
- `src/nip33.rs`: an `InfoEscrow::Fedimint` variant that only advertises `escrow_mode = "fedimint"` and leaves out every Lightning tag. The info event is published in every mode, so without this a Fedimint node would publish Lightning data and clients would read it as a Lightning node. Track A adds the federation list.
- `src/app/add_fedimint_escrow.rs` (new): a stub `add_fedimint_escrow_action` that returns `InvalidAction`. It is **owned by Track A**, which replaces the body. The routing is frozen here.

**Dispatch rule (closed for the foundation).** An allow-list of escrow-independent actions that neither create nor advance an order.

- **Allowed** (through `handle_message_action_no_ln`): `Orders`, `LastTradeIndex`, `UserInfo`, `RestoreSession`, `TradePubkey`, `ImportReputation`, `ExportReputation`.
- **Routed to a stub:** `AddFedimintEscrow` goes to `add_fedimint_escrow_action`, and Track A fills it in.
- **Blocked** with `CantDo(InvalidAction)`: everything else, including `NewOrder`, `TakeBuy` and `TakeSell`. Without an escrow behind them, these would fill the order book with orders that can never be taken to completion. `dispatch_fedimint` has to refuse everything else explicitly, because `handle_message_action_no_ln` answers an unknown action with `Ok` and a log line, not with an error.

**Action-ownership matrix (merge gate for the tracks).** No blocked action may be left without an owner or an explicit "permanently blocked" decision.

| Action | Unblocked by | Final routing |
|---|---|---|
| `NewOrder`, `TakeBuy`, `TakeSell` | **Track A** (bundled, so orders are creatable and takeable together) | `handle_message_action_no_ln`; the take handlers branch to `show_fedimint_escrow_request` |
| `AddFedimintEscrow` | **Track A** | `add_fedimint_escrow_action` |
| `AdminOrderInfo` | **Track A** (it reports the escrow of an order) | `admin_order_info_action` with no Lightning client |
| `FiatSent`, `Release`, `RateUser` | **Track B** | Fedimint branches; `Success` is reached only through the watcher |
| `Cancel` | **Track C** | Fedimint cancel handler; unfunded-take timeout job |
| `Dispute`, `AdminTakeDispute`, `AdminSettle`, `AdminCancel` | **Track D** | Fedimint dispute handlers; ruling delivery |
| `AdminAddSolver` | **Track D** | `handle_message_action_no_ln` |
| `DeclarePayer` | not decided | blocked, as in Cashu mode today (the code notes it is not routed there yet) |
| `PayInvoice` | **never** | permanently `InvalidAction`, as in the existing router |
| `AddInvoice` | **never**, there is no buyer-invoice step | permanently `InvalidAction` |
| `AddBondInvoice` | **never**, bonds and Fedimint are mutually exclusive | permanently `InvalidAction` |
| `AddCashuEscrow` | **never** in this mode | permanently `InvalidAction` |
| platform-fee actions | **fee track** | not defined yet |

**Must NOT.** Implement any handler body. Change the Lightning or Cashu boot paths in any observable way. Join a federation in Lightning or Cashu mode. Publish any Fedimint order tag, or any Fedimint info tag other than `escrow_mode`.

**Backwards-compat guarantee.** With Fedimint disabled, `main.rs` takes the existing branches and calls `run` or `run_cashu` as today. The scheduler gates evaluate to the same booleans as before (`uses_lnd()` is `true` exactly where `!is_cashu_enabled()` was). The existing `app.rs` and scheduler tests pass **unmodified**.

**Tests.** None of them needs a federation or a running reader. They use the mock reader from FF-2, or a connector that always fails.
- The Fedimint context builder returns a context without an LND client, once with mock readers and once with a connector that fails for every federation (it still returns, with a warning), and `escrow_mode()` resolves to `Fedimint`.
- The Fedimint info event carries `escrow_mode = "fedimint"` and no Lightning tag, and the existing Lightning and Cashu info tests pass unmodified.
- A blocked action yields `CantDo(InvalidAction)`, every allow-listed action reaches its handler, and `AddFedimintEscrow` reaches the stub.
- The scheduler skips Lightning jobs in Fedimint mode and runs them otherwise.
- The registry keeps the reachable federations and skips the unreachable ones.
- A database with open Lightning escrow is refused, and a drained one is accepted.
- A config with `[fedimint] enabled = true` now passes startup.

**Dependencies.** FF-0, FF-1, FF-2 and FF-3 are all hard prerequisites. FF-3 carries the `mostro-core` pin, which FF-4 needs for the new action variants. **Conflict surface.** `main.rs`, `app.rs`, `app/context.rs`, `scheduler.rs`, `config/util.rs` (the gate), the high-traffic files, which is why it merges **last and alone**. **Parallel with.** Nothing in this milestone, it is the join point.

---

## 7. Issues table — sequential vs parallel

> These become the GitHub issues for the milestone. The IDs are stable references for cross-linking PRs. "Wave" indicates merge ordering, and everything in a wave can be worked on and merged in any order relative to its wave-mates.

| ID | Title | Wave | Depends on | Can run in parallel with | Conflict-prone files | Risk |
|----|-------|------|-----------|--------------------------|----------------------|------|
| **FF-0** | `mostro-core` Fedimint surface | 0 | — | everything else (other repo) | `mostro-core` | Low |
| **FF-1** | Config + `EscrowMode::Fedimint` + validation | 1 | — | FF-2, FF-3 | `config/*`, template | Low |
| **FF-2** | `fedimint` library: reader, reader client, rules, digests, mock | 1 | — | FF-1, FF-3 | new `src/fedimint/` | Medium (security rules) |
| **FF-3** | Migration + DB helpers | 1 | FF-0 | FF-1, FF-2 | `db.rs`, `migrations/` | Low-Medium (schema) |
| **FF-4** | Boot + `run_fedimint` + context + scheduler gating | 2 | FF-0, FF-1, FF-2, FF-3 | — | `main.rs`, `app.rs`, `context.rs`, `scheduler.rs`, `config/util.rs` | Medium |

### Critical path
`FF-0` → (`FF-1` + `FF-2` + `FF-3`) → `FF-4`. FF-2 is the longest pole and should start first. FF-0 is done in the `mostro-core` repository in parallel and gates FF-3.

### Suggested assignment
- Dev A → **FF-1**, then **FF-4**.
- Dev B → **FF-2** (the reader client, rules and digests), starting first.
- Dev C → **FF-0** and **FF-3**, then reviews **FF-4**.

---

## 8. Milestone Definition of Done

The foundation is complete when **all** hold:

1. `FF-0`…`FF-4` are merged, each as its own PR.
2. A node with `[fedimint] enabled = true` **boots**, logs that it is in Fedimint mode, warns about any federation it cannot reach, and runs `run_fedimint` **without an LND node**. This is checked in tests with mock readers, and by hand with the reader switched off.
3. In Fedimint mode every trade action returns `CantDo(InvalidAction)`, the allow-listed actions work, and there are no panics or half-states.
4. With Fedimint disabled, `mostrod` is behaviourally identical to before, and the pre-existing test suite passes unmodified.
5. `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` are green.
6. The mutual exclusion with Cashu and bonds, and the `mostro.fee == 0` rule, are enforced and tested.
7. The digest module reproduces all published vectors.

At that point the feature tracks (docs 02–05) can start.

---

## 9. Risks and mitigations

| Risk | Mitigation |
|------|------------|
| `FF-4` touches the hottest files | Merge it last and alone, keep the Lightning and Cashu branches byte-identical, reuse `accept_event` and `finalize_dispatch`, and require a focused review |
| Changing the "no LND" gates changes behaviour by accident | `uses_lnd()` is defined and unit-tested in FF-1, FF-4 audits and classifies every `is_cashu_enabled()` site, and the existing tests stay unmodified |
| The daemon trusts the reader, so a compromised or buggy reader could report a contract that does not exist | The reader is single-purpose and read-only, runs on the same machine or behind HTTPS with certificate validation, and `check_contract` is pure and reviewed. An embedded API client behind a Cargo feature is the fallback if this is not enough |
| The reader's output and Mostro's `ContractView` drift apart, and nothing in Mostro's CI would notice | The shared JSON fixtures in FF-2. The reader's own tests in the `fedimint-escrow` repository check their output against the same files |
| A seller locks a contract that Mostro then rejects, and cannot undo it | The escrow request states the exact terms, clients run the same `check_contract`, `timeout_max` bounds the lock-up, and Track A documents the recovery (the buyer's refund, or an engagement after `timeout`) |
| Federation time differs from the node clock | All deadlines use federation time (S4), the bounds have a tolerance, and the reader exposes `consensus_time` |
| A `mostro-core` release is slow to land | FF-1 and FF-2 do not depend on it. Only FF-3 and FF-4 wait |
| The reader service does not exist yet | The trait and the mock let every PR land and be tested. The reader ships from the `fedimint-escrow` repository against the documented API |
| The mode is switched on a database that still has open Lightning escrow or bond rows | The FF-4 boot check refuses to start until the node is drained, and the bond-release gate moves to `uses_lnd()` |
| `[fedimint] enabled = true` is set before FF-4 and the node silently runs as a Lightning node | The temporary startup gate from FF-1 refuses to start, and FF-4 removes it |
| A contract that was valid at creation fails the node's timeout bound at acceptance, with the seller's funds already locked | The lower bound is lowered by the accept window, the request tells the seller how long they have, and Track A specifies the recovery routes (`00-architecture.md`, Lifecycle) |
| The escrow module in the linked branch lacks the federation time call and the creation fee quote | Both are listed as prerequisites in `00-architecture.md`, and Track A's client work starts from a module release that has them |
| The operator is also a guardian of the chosen federation | Documented in `00-architecture.md` (Trust Model). Enforcement is out of scope |

---

## 10. Interface contracts to freeze on day one

So the Wave 1 PRs can proceed before each other merges, agree these signatures first (the bodies can follow):

- **`FederationReader`**, `ContractView`, `ClaimPoolView` and `ReaderError` (FF-2).
- **`check_contract`**, `ExpectedTerms`, `Policy` and `ContractRejection` (FF-2).
- **`Settings::{get_fedimint, is_fedimint_enabled, escrow_mode, uses_lnd}`** and `FedimintSettings` (FF-1).
- **`db::{update_order_fedimint_escrow, fedimint_escrow_in_use, find_locked_fedimint_orders}`** and `LockOutcome` (FF-3).
- **`AppContext::fedimint()`** (FF-4), so tracks can mock the federations.
- **The reader API** in the FF-2 table (consumed by FF-2, implemented in the escrow repository).
- **The `mostro-core` payload shapes** in FF-0.

---

## 11. Out of scope → next documents

The trade flows are specified separately and depend only on this milestone:

- **02 · Track A — Lock** (`FedimintEscrowRequest`, `AddFedimintEscrow`, the take branch, the `NewOrder` and take unblock, replay recovery (including a retry of a failed order-event publication, `00-architecture.md`, Order events), the recovery path for a rejected contract, the mapping of `ContractRejection` to `CantDoReason`, the federation check in `order_action` (where a Cashu node checks the mint), the refusal to take an order that names no federation, the rest of the info tags and the order tags that tell clients which federations a node accepts, the `AdminOrderInfo` escrow block, which needs its own `mostro-core` release). Depends on FF-1 to FF-4. A real trade also needs the reader from the `fedimint-escrow` repository to be running, so Track A is the first place where that service is required. The reader and the fee quote both need changes in the escrow module (`00-architecture.md`, Module Changes This Design Depends On).
- **03 · Track B — Release** (`FiatSent`, `Release` including the remainder of a range order, the contract watcher, rating). Depends on FF-4.
- **04 · Track C — Cooperative cancel** and the unfunded-take timeout. Depends on FF-4.
- **05 · Track D — Dispute** (engagement observation, ruling signature and delivery, claim observation, fallback status mapping). Depends on FF-2 and FF-4.
- **06 · Fee track** (the platform fee), once the collection mechanism is designed.

Each will get its own document in the same shape (scope → per-PR specs → issues table → Definition of Done) once the fundamentals are approved.
