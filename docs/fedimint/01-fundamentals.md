# Fedimint Escrow — Fundamentals (Foundation Milestone)

**Status:** Draft for review · **Target:** `main` · **Feature flag:** `[fedimint].enabled`, defaults to `false`

This document is the engineering plan for the **foundation** of Fedimint escrow in `mostrod`. It does not implement any trade flow. Its single goal is to put every shared scaffold in place, on `main`, **without changing how the daemon behaves today**, so that the feature tracks (lock / release / cooperative cancel / dispute) can afterwards be built on disjoint files. Read [`00-architecture.md`](./00-architecture.md) first for the model, the trust assumptions and the lifecycle. This document assumes it.

---

## 1. Goals and non-goals

**Goals.**
- Land all shared, conflict-prone scaffolding for Fedimint in small PRs, each independently reviewable and shippable.
- After the milestone, a node with `[fedimint] enabled = true` **boots without LND** and runs, whether or not its federations can be reached, and every trade action returns `CantDo(InvalidAction)`.
- Keep `mostrod` behaviourally identical when Fedimint is **off**.

**Non-goals.**
- Any trade flow (docs 02–05), the platform fee (`mostro.fee == 0` is required instead), FROST arbiters and bonds.
- Changes to the Lightning or Cashu flows beyond additive seams and the "no LND" gates (FF-4).
- Testing against a live federation. The module and the reader library live in the `fedimint-escrow` repository, whose `escrow-tests` run the reader against a real federation. Mostro tests against a mock reader.

---

## 2. Non-negotiable principles (merge gates)

A PR that cannot satisfy all four is mis-scoped and must be split.

1. **Off-by-default, behaviour-preserving.** With `[fedimint]` absent or `enabled = false`, the daemon behaves exactly as it does today, verified by the existing test suite staying green *unmodified* (tests may be *added*). The one exception is a mechanical compile fix, such as naming a new field in a struct literal, which the PR must call out.
2. **Atomic and shippable.** Each PR leaves `main` releasable and depends on no *future* PR to compile or pass CI.
3. **Additive only.** New modules, config keys and DB helpers. **One reviewed exception:** FF-3 ships a single additive migration (nullable columns and one partial unique index), because the Fedimint columns do not exist yet. The schema is frozen after FF-3.
4. **Inert until wired.** New code before FF-4 is unreachable at runtime. FF-4 is the only PR that makes Fedimint code reachable, and even then only the boot path: every handler still returns "not implemented".

---

## 3. Baseline

Already on `main` and reused, not re-implemented:

| Item | Where | How Fedimint uses it |
|---|---|---|
| `EscrowBackend` seam | `src/escrow.rs` | Left alone. No new trait methods; handlers branch on the escrow mode. |
| `CashuSettings`, `Settings::{get_cashu, is_cashu_enabled, escrow_mode}`, `EscrowMode` | `config/` | `FedimintSettings` follows the same shape. `EscrowMode` gains `Fedimint`. |
| `accept_event`, `finalize_dispatch`, the `dispatch_cashu` allow-list | `src/app.rs` | Reused. `run_fedimint` differs from `run_cashu` only in the dispatch call. |
| `InfoEscrow`, `escrow_tags` | `src/nip33.rs` | Gains a `Fedimint` variant. |
| `CashuMints::connect_configured`, `AppContext::with_cashu_mints`, `MaintenanceState::load_for_cashu` | `cashu/`, `app/` | Same patterns for federations, the context and the maintenance state. |
| Admin RPC not started without a Lightning client | `src/main.rs` | Same behaviour and warning. |

Owned by this milestone: the protocol surface in `mostro-core` (FF-0), config (FF-1), `src/fedimint/` (FF-2), schema and DB helpers (FF-3), boot and wiring (FF-4).

---

## 4. Locked design decisions (do not re-litigate per PR)

1. **Global mode switch, not per-order.** A node runs in exactly one mode, `lightning` (default), `cashu` or `fedimint`, fixed in `settings.toml`. In `fedimint` mode the LND connector is not initialised.
2. **The maker chooses the federation; the node gates it.** Each order names its federation, and the node publishes it only if it is in `[fedimint].federations`. There is no open mode: connecting a daemon to an arbitrary federation is both a resource and a trust problem.
3. **Coordinator and arbiter signer, not a wallet.** The daemon reads contracts, validates them, advances orders and signs rulings. It never holds ecash and never submits a federation transaction.
4. **Keys.** Trade keys for funder and recipient, a **dedicated arbiter key** (never the node's Nostr key), and an operator-held fee key (a public key in config).
5. **Modes are mutually exclusive.** `fedimint.enabled` with `cashu.enabled` or `anti_abuse_bond.enabled` is a hard config error.
6. **`mostro-core` first (FF-0).** New actions, payloads and reasons carry the `Fedimint` prefix, and the daemon depends on a released crate.
7. **No new escrow trait.** Handlers branch on `Settings::escrow_mode()`.
8. **Federation access goes through a trait.** `FederationReader` hides how contract state is fetched. The first implementation is the `escrow-reader` library from `fedimint-escrow`, compiled in behind the `fedimint` Cargo feature, so operators run nothing extra and a build without the feature has no Fedimint crates.
9. **Federation time decides deadlines**, and **no platform fee yet** (`mostro.fee == 0`).

---

## 5. Foundation milestone — overview

Five PRs. FF-0 is a prerequisite in the `mostro-core` repository. FF-1, FF-2 and FF-3 are independent of one another (FF-3 needs FF-0 for the `Order` fields). FF-4 is the integration join and merges last and alone. It gets the `mostro-core` pin from FF-3, so FF-3 merges before it. The critical path is `FF-0 → FF-3 → FF-4`, with FF-2 the longest pole.

---

## 6. PR specifications

Each PR lists its scope, files, what it must **not** do, tests, dependencies and conflict surface.

### FF-0 · `mostro-core` protocol release (other repository)

**Scope.** The additive protocol surface from `00-architecture.md`. Bump the crate version. The first daemon PR that needs it (FF-3) pins it.

**Files.**
- `message.rs`: `Action::{FedimintEscrowRequest, AddFedimintEscrow, FedimintEscrowLocked}`; `Payload::{FedimintEscrowTerms, FedimintLockProof, FedimintRelease}`; `MessageKind::verify()` arms (payload shape only).
- `error.rs`: `CantDoReason::{InvalidFedimintContract, FedimintEscrowNotFound, FedimintFederationUnavailable, InvalidFederation, FedimintEscrowNotLocked, FedimintNotDisputed}`.
- `order.rs`: `Order.{fedimint_federation_id, fedimint_escrow_id, fedimint_contract_hash, fedimint_arbiter_key, fedimint_escrow_locked_at}` (all `Option`) and `SmallOrder.fedimint_federation_id`. `OrderInfo` is **not** changed here, so no full `OrderInfo` literal in the daemon breaks when FF-3 bumps the pin.

```rust
pub struct FedimintEscrowTerms {        // Mostro → seller. Keys are x-only hex, amounts msats.
    pub federation_id: String, pub amount_msats: u64,
    pub buyer_pubkey: String, pub arbiter_pubkey: String, pub arbiter_fee_keys: Vec<String>,
    pub arbiter_fee_msats: u64,         // the exact fee the contract must carry
    pub timeout_min_secs: u64, pub timeout_max_secs: u64,
    pub accept_window_secs: u64,        // time the seller has to get the contract accepted
    pub resolution_min_secs: u64, pub resolution_max_secs: u64,
    pub default_fallback: String,       // refund | split:<f>:<r> | swap:<key>:<fee_sats>:<fee_keys>;...
}
pub struct FedimintLockProof { pub federation_id: String, pub escrow_id: String, pub contract_hash: String }
pub struct FedimintRelease {            // seller → Mostro; Mostro → buyer without next_trade
    pub signature: String,
    pub next_trade: Option<(String, u32)>,   // range orders: the next trade key and index
}
```

**Must NOT.** Change any existing variant, field or `verify()` arm, or the signature of `SmallOrder::new` or any other constructor the daemon calls (its tests call `SmallOrder::new` with the current arguments). New fields start as `None` inside the constructor.

**Tests.** Round-trips; a legacy JSON without the new keys deserialises to `None`; the existing `verify()` tests stay green unmodified.

**Dependencies.** None. **Conflict surface.** `mostro-core` only.

---

### FF-1 · Config and escrow mode (no boot change)

**Scope.** Fedimint configuration and mode resolution, with validation. Nothing reads it at runtime except config validation and secret loading.

**Files.**
- `src/config/types.rs`: `FedimintSettings` and `EscrowMode::Fedimint`. `src/config/settings.rs`: `pub fedimint: Option<FedimintSettings>` (`#[serde(default)]`), `Settings::{get_fedimint, is_fedimint_enabled}`, `escrow_mode()` returning `Fedimint` when enabled, and `Settings::uses_lnd()` (true for `Lightning`), **defined but not yet called**.
- `src/config/secret.rs` and `init_mostro_settings`: load the arbiter keys from the named environment variables, the way the reputation issuer key is loaded.
- `src/config/util.rs`: validation in `validate_mostro_settings` and the temporary startup gate. `src/config/wizard.rs`, `settings.tpl.toml`: a commented `[fedimint]` block.

```toml
[fedimint]
enabled = false
federations = [{ invite_code = "fed11..." }]     # a maker may choose any of these
arbiter_key_env = "MOSTRO_FEDIMINT_ARBITER_KEY"  # dedicated arbiter secret key, never the node key
retired_arbiter_key_envs = []                    # old arbiter keys kept while contracts name them
arbiter_fee_pubkey = ""                          # the operator's fee key (get_arbiter_fee_pubkey)
arbiter_fee_bps = 100                            # arbiter fee: a share of the trade amount
min_arbiter_fee_msats = 1000
escrow_timeout_min_hours = 24
escrow_timeout_max_hours = 168
resolution_period_min_hours = 72
resolution_period_max_hours = 720
default_fallback = "split:5000:5000"             # refund | split:<f>:<r> | swap
allow_lightning_leftovers = false                # see FF-4

[[fedimint.backup_arbiters]]                     # only with default_fallback = "swap", 1 to 3 entries
arbiter_key = "02..."
fee_keys = ["02..."]
```

**Validation** (startup-fatal when `enabled`):
- every `invite_code` parses, there is at least one federation, and federation ids are distinct;
- the arbiter keys load, and their public keys are distinct from each other, from the node key and from `arbiter_fee_pubkey`, which also parses and differs from the node key (the module requires every contract key to be distinct);
- `1 ≤ arbiter_fee_bps ≤ 1000` and `min_arbiter_fee_msats ≥ 1`;
- `600 ≤ resolution_period_min ≤ resolution_period_max` (seconds; 600 is the module's minimum) and `escrow_timeout_min ≤ escrow_timeout_max`;
- `default_fallback` parses. A split satisfies `FallbackPolicy::is_valid`. `swap` needs 1 to 3 backup arbiters, each with at most 16 fee keys, with every key distinct across the arbiter, fee and backup keys. The other fallbacks need none;
- not combined with `cashu.enabled` or `anti_abuse_bond.enabled`, and **`mostro.fee == 0`**.

**Temporary startup gate.** Until FF-4 wires the boot path, `main.rs` would ignore `[fedimint]` and start a Lightning node without saying so. FF-1 therefore adds one check, kept apart from the validation, that rejects `enabled = true` with `Fedimint escrow mode is not available yet`. FF-4 deletes it in the PR that adds the boot branch. The validation functions are tested directly, so those tests do not go through the gate.

**Must NOT.** Touch `main.rs`, the scheduler, `AppContext` or any handler. `deny_unknown_fields` applies.

**Tests.** Absent, disabled and enabled blocks; every rule above, positive and negative; mutual exclusion; unknown-key rejection; the gate. Existing `EscrowMode` matches must still compile (add the arm, or use `uses_lnd()` where "not Lightning" is meant).

**Dependencies.** None. **Conflict surface.** `config/*`, the template. **Parallel with.** FF-2, FF-3.

---

### FF-2 · `fedimint` library

**Scope.** A self-contained module, `src/fedimint/`, **not wired into the daemon**, unit-testable offline: the `FederationReader` trait and view types (`mod.rs`), the adapter over the `escrow-reader` library (`reader.rs`, behind the `fedimint` feature), the contract rules (`rules.rs`), the digests and signature checks (`digest.rs`), and an in-memory mock (`mock.rs`, `#[cfg(test)]` or a `test-util` feature).

**Files.** `src/main.rs` gets `pub mod fedimint;` only. `Cargo.toml` adds `fedimint-escrow-reader` as an **optional** dependency behind the `fedimint` feature, pinned to the release that ships with Fedimint v0.14.0 (a git tag until it is published), so the default build has no `fedimint-*` crates. CI builds and tests both the default build and `--features fedimint`, and the PR checks that the feature builds on Mostro's toolchain. `tests/fixtures/fedimint/` holds JSON examples of `ContractView` and `ClaimPoolView` (active, disputed, one per terminal status) for the mock and the parse tests.

```rust
#[async_trait]
pub trait FederationReader: Send + Sync {
    fn federation_id(&self) -> &str;                                                // 64 hex
    async fn consensus_time(&self) -> Result<u64, ReaderError>;                     // unix secs, never 0
    async fn get_contract(&self, escrow_id: &str) -> Result<Option<ContractView>, ReaderError>;
    async fn get_claim_pool(&self, escrow_id: &str) -> Result<Option<ClaimPoolView>, ReaderError>;
}
pub enum ReaderError { Unavailable(String), Protocol(String) }
```

`ContractView` is Mostro's own versioned type (`schema_version = 1`), not Fedimint's serialization. It carries every contract term and a `status` (`Active | Disputed{resolve_by, swaps_used} | Released | Refunded | Split`), where each terminal status holds `{ by, at }` and `by` is `FunderRelease`, `RecipientRefund`, `ArbiterRuling{arbiter}` or `Fallback{silent_arbiter}`. The adapter does the translation from the module's `EscrowContract`, so Mostro's rules never see Fedimint types. It wraps every call in a timeout (10 s), maps the library's `Config`, `Federation` and `TimeNotAvailable` errors to `Unavailable`, and maps an escrow id or a contract it cannot parse to `Protocol`.

**The reader library** is `fedimint-escrow-reader` in the `fedimint-escrow` repository, and it is already written. `EscrowReader::connect_with(registry, invite)` downloads the client config, which is checked against the federation id in the invite, finds the escrow module's instance id and builds a module API over the guardians. Its calls ask every guardian and accept an answer only when a threshold agree. It has no database and signs nothing. The adapter uses `contract`, `get_claim_pool` and `federation_unix_time`, which fails with `TimeNotAvailable` while the federation time is 0, so `consensus_time` never returns 0. `connect_with` retries with a backoff and can take long when a federation is down, so Mostro always calls it with a timeout, and builds one `ConnectorRegistry` from the client defaults (not the environment) for all federations. A federation without the escrow module fails with `NoEscrowModule`.

**Contract rules.**

```rust
pub struct ExpectedTerms { /* federation, seller and buyer trade keys, current arbiter key, fee keys,
                              amount_msats, arbiter_fee_msats, fallback; derived from the order and the
                              node, never from the seller's message */ }
pub fn arbiter_fee_msats(policy: &Policy, amount_msats: u64) -> u64;   // max(amount × bps / 10 000, floor)
pub fn check_contract(view: &ContractView, expected: &ExpectedTerms, policy: &Policy,
                      federation_now: u64, submitted_hash: &str) -> Result<(), ContractRejection>;
```

It enforces every row of "Contract Terms a Node Accepts" except uniqueness (checked in the DB), including that `submitted_hash` (the hash in the seller's message, the one seller-supplied value it takes) equals the view's `contract_hash`, with a 120 s tolerance on the time bounds and the lower `timeout` bound lowered by the accept window (`expiration_seconds`). A successor's fee is the computed fee rounded down to whole sats, the module's unit. Each `ContractRejection` says whether it is a term or a federation mismatch. Track A maps it to `CantDoReason`, because those reasons come with the FF-0 release that FF-2 does not wait for.

**Digests.** `resolution_digest`, `engage_digest`, `delegation_digest`, `sign_resolution(keypair, digest)` (BIP-340 over the digest **without hashing it again**) and `verify_release_signature(view, signature)`, which checks a seller's release against the contract's funder key. The six test vectors are those of the `fedimint-escrow` release that ships with Fedimint v0.14.0 (inputs: federation id `11`×32, escrow id `22`×32, contract hash `33`×32, actor the key of secret 2, submitter the key of secret 3). If the module changes a digest, the vectors and this library change together.

**Must NOT.** Be called from any handler, `AppContext` or the boot path, or contact a federation in a test.

**Tests.** Plain `#[test]` and `#[tokio::test]`, offline.
- `check_contract` accepts a valid contract and rejects each mismatched term (each key, the amount, an arbiter fee off by any amount, the timeout and resolution bounds, the fallback or its backup arbiters, a status other than `Active`, the wrong federation, a duplicate fee key, a submitted hash that differs from the contract's). The `02` and `03` forms of a key compare equal.
- A contract created at exactly `timeout_min` passes up to one accept window plus the tolerance later and fails one second after. The fee function respects its floor and rounds down.
- The six vectors; a signature that verifies for a key with odd Y; a bad or foreign release signature is refused.
- The adapter maps every contract status, terminal record and fallback of `EscrowContract` to `ContractView`, a federation error maps to `Unavailable`, and a missing contract maps to `None`. These run with `--features fedimint`. The JSON fixtures parse.

**Dependencies.** None. **Conflict surface.** A new module, the fixtures, one `mod` line. **Parallel with.** FF-1, FF-3.

---

### FF-3 · Migration and DB helpers

**Scope.** The schema for the Fedimint escrow and the helpers over it. The only migration in the milestone.

```sql
ALTER TABLE orders ADD COLUMN fedimint_federation_id TEXT;
ALTER TABLE orders ADD COLUMN fedimint_escrow_id TEXT;
ALTER TABLE orders ADD COLUMN fedimint_contract_hash TEXT;
ALTER TABLE orders ADD COLUMN fedimint_arbiter_key TEXT;
ALTER TABLE orders ADD COLUMN fedimint_escrow_locked_at INTEGER;
-- Safety rule S6: one escrow, one order.
CREATE UNIQUE INDEX idx_orders_fedimint_escrow ON orders (fedimint_federation_id, fedimint_escrow_id)
  WHERE fedimint_escrow_id IS NOT NULL;
```

**Helpers (`src/db.rs`).**
- `update_order_fedimint_escrow(..., expected_status, new_status) -> Result<LockOutcome, _>` is one atomic `UPDATE … WHERE id = ? AND status = ? AND fedimint_escrow_id IS NULL`, storing the escrow and the arbiter key. Requiring no escrow id, not just no lock time, is what stops a second contract from replacing an attached one. `LockOutcome` is `Locked`, `NoMatch` or `EscrowTaken` (a unique-index violation, the concurrent-reuse race). `NoMatch` is ambiguous: the status moved on, it was a replay, or the order was locked with a different escrow meanwhile. Track A's handler re-reads the order to tell these apart, as `classify_zero_row_cas` does in the Cashu lock handler.
- `attach_fedimint_escrow(pool, order_id, federation_id, escrow_id, contract_hash, arbiter_key)` records a rejected contract that belongs to the order and names an arbiter key the node holds, without locking it (`fedimint_escrow_locked_at` stays `NULL`), and only while the order has no escrow. `clear_attached_fedimint_escrow(pool, order_id, escrow_id)` removes an attachment that Track A has read as resolved on the federation, and never touches a locked order.
- `fedimint_escrow_in_use(...)` is the cheap pre-check before the federation round trip. `find_locked_fedimint_orders(pool)` selects `fedimint_escrow_locked_at IS NOT NULL` with **no status predicate**, because the lock update advances the status in the same write.

**Must NOT.** Alter existing columns or migrations, or be called from a hot path.

**Backwards compatibility.** The columns are nullable. This PR bumps the `mostro-core` pin. FF-0 adds no field to a struct the daemon builds with a full literal (`OrderInfo` is left for Track A), so the bump needs no other edit. Check with `rg 'OrderInfo \{' src` first, and if FF-0 changed it anyway, name the new field in every literal (the mechanical exception in principle 1).

**Tests.** On in-memory SQLite: the lock update succeeds once and is idempotent on replay; a status mismatch gives `NoMatch`; the same escrow on a second order gives `EscrowTaken`; an attached escrow keeps `locked_at` empty and still blocks reuse; a second lock or attach on an order with an attached escrow is refused and keeps the first; after the attachment is cleared the order can lock; `find_locked_fedimint_orders` includes a locked order already in `FiatSent`. Existing DB tests pass unmodified.

**Dependencies.** FF-0. **Conflict surface.** `db.rs` (additive), `migrations/`, `Cargo.toml`. **Parallel with.** FF-1, FF-2.

---

### FF-4 · Boot, `run_fedimint`, `AppContext`, scheduler gating (integration)

**Scope.** The single integration PR. A Fedimint-mode node **boots and runs** with no LND and routes events through a loop in which every trade action returns `CantDo(InvalidAction)`. At boot it tries to reach each federation through the reader, but nothing depends on that succeeding: an unreachable federation is a warning. That is what makes the PR testable without a federation. Anything only useful once orders exist (the federation list in the info event, order tags, `AdminOrderInfo` details) belongs to Track A.

**Files.**
- `src/fedimint/registry.rs`: `FedimintFederations`. `connect_configured(settings, connector)` takes the way of reaching a federation as a parameter: an `escrow-reader` built from the invite code in production, mock readers in tests. Reachable federations are kept as one `FederationReader` each. Orders on an unreachable one fail with `FedimintFederationUnavailable`, and a federation that was unreachable at boot becomes usable again without a restart when it returns. The connection runs in the background with a timeout, so it never blocks the boot or the event loop, and a federation without the escrow module is refused with an error and not retried. Whether the registry retries periodically or reconnects on demand is left to the FF-2 design.
- `src/app/context.rs`: `with_fedimint(Arc<FedimintFederations>)` and `fedimint()`. Other modes leave it `None`.
- `src/main.rs`: after the Cashu block, `if Settings::is_fedimint_enabled()` runs the Fedimint branch. It skips `LndConnector::new()` and the LN probe, warns if `[rpc].enabled`, calls `install_spam_gate()`, loads the maintenance state as Cashu mode does, builds the context, starts the scheduler and returns `run_fedimint(ctx)`. `main()` cannot be driven from a test, so the branch builds its context in a separate function that takes the connector, and the tests call that. Before connecting anything it checks the database (below) and logs a warning when `default_fallback` is not `swap`. The Lightning and Cashu branches are untouched.
- **Boot check.** The branch refuses to start while the database holds Lightning obligations Fedimint mode could not settle: it has no Lightning node, skips the payout, dev fee and bond jobs, and refuses `AddInvoice` and `AddBondInvoice`. `lightning_leftovers` counts them, and any non-zero count refuses the start: the `escrowed_orders`, `inflight_payouts`, `inflight_dev_fees`, `open_bonds` and `pending_bond_payouts` counters of `drain_counters`; settled orders with a failed buyer payout that is not in flight (`failed_payment` set and no payout hash, the orders `find_failed_payment` selects); completed orders with a positive unpaid `dev_fee` and no payment hash; and bonds in `pending-payout` with or without a payout hash, because they wait for a bond invoice. Pending orders hold no funds and are not counted. `[fedimint].allow_lightning_leftovers = true` logs each leftover and starts anyway, as `[lightning].allow_node_change` does, which also covers a node off mainnet where the dev fee job never runs. The same check refuses to start while a non-terminal order that holds an escrow (`fedimint_escrow_id` set, locked or attached) has a `fedimint_arbiter_key` that is not among the loaded arbiter keys. Orders without an escrow, including every pending order a Lightning run left behind (their column is `NULL` after the migration), are not checked.
- `src/app/maintenance.rs`: the new `lightning_leftovers(pool)`. `drain_counters` is not changed: it deliberately treats a failed buyer payout as movable to another Lightning node, which Fedimint mode cannot do.
- `src/app.rs`: `run_fedimint` and `dispatch_fedimint`. It calls `accept_event` and `finalize_dispatch` and copies no loop prologue.
- `src/scheduler.rs`: the single `if !Settings::is_cashu_enabled()` block in `start_scheduler`, which starts every Lightning job, becomes `if Settings::uses_lnd()`. Mode-agnostic jobs (expiry, rates, the order book reconciler, the relay list) keep running. `job_info_event_send` picks `InfoEscrow::Fedimint`. The bond-release block in `job_expire_pending_older_orders` is also a "no LND" gate and moves to `uses_lnd()`. **Audit every `is_cashu_enabled()` call site**: each is either "no LND" (move it) or "Cashu-specific" (leave it). The take handlers' Cashu branches are Cashu-specific, and Track A adds a Fedimint arm next to them.
- `src/nip33.rs`: an `InfoEscrow::Fedimint` variant that only advertises `escrow_mode = "fedimint"`. Today the info job falls through to the Lightning branch, finds no LN status and publishes no info event, so clients could not see the node's mode. Track A adds the federation list.
- `src/config/util.rs`: delete the FF-1 gate and its test. `src/app/add_fedimint_escrow.rs`: a stub returning `InvalidAction`, **owned by Track A**, whose routing is frozen here.

**Dispatch rule.** An allow-list of escrow-independent actions that neither create nor advance an order. **Allowed** through `handle_message_action_no_ln`: `Orders`, `LastTradeIndex`, `UserInfo`, `RestoreSession`, `TradePubkey`, `ImportReputation`, `ExportReputation`. **Stub:** `AddFedimintEscrow`. **Blocked** with `CantDo(InvalidAction)`: everything else, including `NewOrder`, `TakeBuy` and `TakeSell`, which would fill the book with orders that can never be taken to completion. `dispatch_fedimint` refuses explicitly, because `handle_message_action_no_ln` answers an unknown action with `Ok` and a log line.

**Action-ownership matrix.** No blocked action may lack an owner or a "permanently blocked" decision.

| Action | Unblocked by | Final routing |
|---|---|---|
| `NewOrder`, `TakeBuy`, `TakeSell`, `AddFedimintEscrow`, `AdminOrderInfo` | **Track A** (bundled, so orders are creatable and takeable together) | no-LN router; the take handlers branch to the escrow request |
| `FiatSent`, `Release`, `RateUser` | **Track B** | Fedimint branches; `Success` only through the watcher |
| `Cancel` | **Track C** | cancel handler; unfunded-take timeout job |
| `Dispute`, `AdminTakeDispute`, `AdminSettle`, `AdminCancel`, `AdminAddSolver` | **Track D** | dispute handlers; `Dispute` is also accepted for an order with an attached, unlocked escrow |
| `DeclarePayer` | not decided | blocked, as in Cashu mode today |
| `PayInvoice`, `AddInvoice`, `AddBondInvoice`, `AddCashuEscrow` | **never** | permanently `InvalidAction` |
| platform-fee actions | **fee track** | not defined yet |

**Must NOT.** Implement any handler body, change the Lightning or Cashu boot paths in any observable way, join a federation in the other modes, or publish a Fedimint order tag or any Fedimint info tag other than `escrow_mode`.

**Backwards compatibility.** With Fedimint disabled, `main.rs` takes the existing branches, and `uses_lnd()` is true exactly where `!is_cashu_enabled()` was. The existing `app.rs`, scheduler and info tests pass **unmodified**.

**Tests.** None needs a federation or a running reader (mock reader, or a connector that always fails). The context builder returns a context with no LND client, also when every federation fails (with a warning), and `escrow_mode()` is `Fedimint`. The Fedimint info event carries `escrow_mode = "fedimint"` and no Lightning tag. A blocked action yields `InvalidAction`, each allow-listed action reaches its handler, and `AddFedimintEscrow` reaches the stub. The scheduler skips Lightning jobs in Fedimint mode only. The registry keeps reachable federations, and one whose connector fails first and succeeds later becomes usable. Each kind of leftover refuses the start, a drained database and `allow_lightning_leftovers = true` pass, an unheld arbiter key on an order with an escrow refuses while a pending order without an escrow does not, and an enabled config now passes startup.

**Dependencies.** FF-0, FF-1, FF-2 and FF-3, all hard. **Conflict surface.** `main.rs`, `app.rs`, `app/context.rs`, `app/maintenance.rs`, `scheduler.rs`, `nip33.rs`, `config/util.rs`, which is why it merges **last and alone**.

---

## 7. Issues table

| ID | Title | Depends on | Parallel with | Risk |
|----|-------|-----------|---------------|------|
| **FF-0** | `mostro-core` Fedimint surface | — | everything (other repo) | Low |
| **FF-1** | Config, `EscrowMode::Fedimint`, arbiter keys, validation | — | FF-2, FF-3 | Low |
| **FF-2** | `fedimint` library: reader, rules, digests, mock | — | FF-1, FF-3 | Medium (security rules) |
| **FF-3** | Migration and DB helpers | FF-0 | FF-1, FF-2 | Low-Medium (schema) |
| **FF-4** | Boot, `run_fedimint`, context, scheduler gating | FF-0 to FF-3 | — | Medium |

---

## 8. Milestone Definition of Done

1. `FF-0`…`FF-4` are merged, each as its own PR, and `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` are green.
2. A node with `[fedimint] enabled = true` boots, warns about any federation it cannot reach, and runs `run_fedimint` without LND. This is checked in tests with mock readers, and by hand with the federation unreachable.
3. Every trade action returns `CantDo(InvalidAction)`, and the allow-listed actions work.
4. With Fedimint disabled, `mostrod` is behaviourally identical and the pre-existing tests pass unmodified.
5. Mutual exclusion with Cashu and bonds, the `mostro.fee == 0` rule, the boot check and the digest vectors are enforced and tested.

---

## 9. Risks and mitigations

| Risk | Mitigation |
|------|------------|
| `FF-4` touches the hottest files, and moving the "no LND" gates could change behaviour | Merge it last and alone, reuse `accept_event` and `finalize_dispatch`, audit every `is_cashu_enabled()` site, and keep the existing tests unmodified |
| The daemon trusts the reader library, and its output and `ContractView` can drift apart | The library is read-only and accepts only a threshold of guardians' answers, the adapter is tested against every contract status, `check_contract` is pure, and buyers verify the contract themselves |
| The module and the reader library have no release yet | Mostro pins the Fedimint v0.14.0 release (a git tag until it is published). The trait and the mock let every PR land, and Track A's client work starts from the release |
| A slow or unreachable federation stalls the event loop, because handlers read it inline | Every reader call has a timeout and fails closed (S5), and the connection is made in the background |
| The mode is switched on a database with open Lightning escrow, owed payouts, unpaid dev fees or bonds | The FF-4 boot check refuses to start until they are settled, or the operator sets `allow_lightning_leftovers` |
| `[fedimint] enabled = true` is set before FF-4 and the node silently runs as a Lightning node | The FF-1 gate refuses to start, and FF-4 removes it |
| A contract valid at creation fails the timeout bound at acceptance, or is rejected for another reason, with the seller's funds locked | The accept window, the exact terms in the request, and the attach-and-dispute recovery in `00-architecture.md` |
| Seller funds depend on the buyer or the node, and the arbiter key can be lost | Production blocker analysed in `00-architecture.md`, `swap` with backup arbiters, a dedicated arbiter key and retired keys, and the startup warning |
| A `mostro-core` release is slow to land | Only FF-3 and FF-4 wait for it |

---

## 10. Next documents

The trade flows are specified separately and depend only on this milestone, each in the same shape (scope → per-PR specs → issues table → Definition of Done):

- **02 · Track A — Lock.** The escrow request and `AddFedimintEscrow`, the take branch and the `NewOrder` and take unblock, the federation check in `order_action` and the Fedimint arm in the take handlers (their Cashu branches skip the buyer invoice and emit the escrow request), the refusal to take an order that names no federation, replay recovery with a retry of a failed order-event publication, attaching a rejected contract, the mapping of `ContractRejection` to `CantDoReason`, the rest of the info tags and the order tags, and the `AdminOrderInfo` block (which needs its own `mostro-core` release). Depends on FF-1 to FF-4, and on the module release that contains the reader.
- **03 · Track B — Release.** `FiatSent`, `Release` with the verified signature, the remainder of a range order, the contract watcher, rating. Depends on FF-4.
- **04 · Track C — Cooperative cancel** and the unfunded-take timeout. Depends on FF-4.
- **05 · Track D — Dispute.** Engagement observation, ruling signature and delivery, claim observation, the fallback status mapping, and a dispute for an order with an attached, unlocked escrow. Depends on FF-2 and FF-4.
- **06 · Fee track.** The platform fee, once the collection mechanism is designed.
