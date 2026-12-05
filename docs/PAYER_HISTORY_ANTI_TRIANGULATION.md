# Payment Sender Verification & Payment-Account History — Anti-Triangulation Implementation Spec

**Status:** Draft for review · **Target:** `main` (`mostro-core 0.14.5` → needs a
`mostro-core` minor release, see §6) · **Feature flag:** `[payer_history].enabled`,
defaults to `false`

This document turns the
[anti-triangulation specification](https://gist.github.com/grunch/bf70cb2b3cadaa85d4374c40ab17b8d3)
into an engineering plan for `mostrod`, `mostro-core` and the protocol book. The
gist defines *what* the mechanism is and *why* it preserves Mostro's privacy
model; this document defines *how* it is built: the exact protocol surface, the
database schema, where each hook lands in the daemon, the authorization rules,
the client contract, the test plan and the PR breakdown.

Read the gist first. Its numbered sections are referenced here as `gist §N`.

---

## 1. Context — the problem we are attacking

### 1.1 The triangulation scam

Three participants:

- **Seller** — a legitimate Mostro user selling sats.
- **Attacker** — a malicious Mostro buyer.
- **Victim** — an unrelated third party, outside Mostro.

The attacker advertises something for sale outside Mostro (a phone, tickets,
furniture). The victim agrees to buy it. The attacker then takes a Mostro sell
order and, instead of paying the seller, gives the **seller's** fiat payment
details to the victim as "where to pay for the item". The victim pays the
seller. The seller sees the right amount at the right time, releases the sats
to the attacker, and is left holding a payment from somebody who never agreed
to buy bitcoin — and who will, sooner or later, dispute it with their bank or
report the seller for fraud.

### 1.2 Why the obvious fixes are not enough

| Mitigation | Why it fails (gist §5–§6) |
|---|---|
| A per-trade payment reference (`MOSTRO-8F21`) | The attacker simply tells the victim to use that reference. Possession of the reference proves nothing about *who* is paying. |
| Buyer declares the payer account, seller checks it matches | The attacker collects the victim's account details *before* taking the order and declares those. The incoming payment matches perfectly. |

Declared details + a matching sender therefore **cannot** prove that the
sender is the Mostro buyer. They only prove that the buyer knew, in advance,
which account the money would come from.

### 1.3 The asymmetry we can exploit

A legitimate buyer reuses one or a handful of fiat accounts across many
trades. A triangulation attacker must burn a *fresh* third-party account on
(almost) every trade — that is their business model. So the question Mostro
can usefully answer is not

> "Does this bank account belong to this person?"

but

> "Has **this Mostro user** already completed successful trades from **these
> same payment details**?"

A positive answer (many successful trades, over months, against many different
counterparties) is expensive to fake. A negative answer is exactly what a
triangulation attack looks like — and it is also what every honest first-time
user looks like, which is why this is a **risk signal, never an automatic
block** (gist §20, §33).

### 1.4 Two independent signals

The seller's client ends up showing two separate checks before release:

1. **Sender match** — does the fiat sender shown by the seller's bank match
   the details the buyer declared? (Client-side, human-verified.)
2. **Payment-account history** — how much successful history does *this
   buyer* have with *this payment identity*, and how experienced were the
   counterparties behind it? (Computed privately by `mostrod`, returned as
   four aggregate counters.)

A sophisticated attacker can satisfy (1). They cannot cheaply satisfy (2).

---

## 2. Goals and non-goals

### Goals
- Give the seller an aggregate, order-scoped history signal for the buyer's
  declared payment identity: `successful_trades`, `distinct_counterparties`,
  `experienced_counterparties`, `first_success_at`, `last_success_at`.
- Harden the counterparty signal against Sybil farming: separately count the
  counterparties that were already *experienced* on this node when they traded
  with the buyer, under node-configurable thresholds (D-7) — a flat one-hop
  signal, deliberately not recursive reputation.
- Let the seller's client verify that the payment details it received from the
  buyer are the same ones the buyer committed to Mostro (hash consistency).
- Build history **only** from trades that reach `Status::Success`.
- Never publish payer details, payment hashes or history on Nostr.
- Never expose a "same user?" oracle or any cross-trade linkage to
  counterparties (gist §12, §29).
- Keep `mostrod` behaviour-preserving while the flag is off: no new action,
  message, tag or history row is observable by users or relays. The few
  pieces that run regardless of the flag, and why none of them is
  observable, are listed in D-10.
- Remain compatible with Full Privacy Mode (no crash, no leak, honest "no
  history available" signal — see §4 D-4).

### Non-goals
- Proving legal ownership of an account, KYC/AML, or any government identity.
- Deciding for the seller. Mostro provides information, not permission.
- Validating or canonicalising payment data **on the daemon**. Plaintext
  payer data never reaches `mostrod` (§4 D-2).
- A structured payment-method registry in `mostro-core`. `payment_method`
  stays the free-form string it is today; canonicalisation rules live in the
  protocol book (§7).
- Cross-instance portability of history, privacy-preserving proofs, scoring
  — future work (gist §37, §18 here).

---

## 3. Baseline — how `mostrod` works today (facts this design builds on)

Everything in this section is verified against `main` and `mostro-core 0.14.5`.
File references are to this repository unless marked `$CORE`
(`~/.cargo/registry/src/*/mostro-core-0.14.5/`).

### 3.1 Identity model

| Fact | Where |
|---|---|
| Every message carries a **trade key** (`event.sender`) and an **identity / master key** (`event.identity`). The master key is the only durable per-user handle the daemon has. | `$CORE/src/transport.rs` (`UnwrappedMessage`), `handle_message_action_no_ln` in `src/app.rs` |
| `users.pubkey` (PRIMARY KEY) is the master key. A `users` row is created **only** when `identity != sender`. | `migrations/20231005195154_users.sql`, `handle_message_action_no_ln` in `src/app.rs` |
| `orders.master_buyer_pubkey` / `master_seller_pubkey` hold the identity keys; `buyer_pubkey` / `seller_pubkey` the trade keys. | `migrations/20221222153301_orders.sql`, `Order` buyer/seller pubkey helpers in `src/util.rs` |
| **Full Privacy Mode is structural, not a flag**: the client never sends the identity key, so `identity == sender` and `master_*_pubkey == *_pubkey`. No `users` row, no trade-index continuity, reputation reads as zero, rating a full-privacy counterpart is a silent no-op. | `Order` identity-key documentation in `$CORE/src/order.rs` (doc comment), `Order::is_full_privacy_order` usage in `src/util.rs`, `rate_user_action` in `src/app/rate_user.rs`, `Order::is_full_privacy_order` in `$CORE/src/order.rs` (`is_full_privacy_order`) |

**Consequence:** in Full Privacy Mode Mostro has *no* cross-trade continuity
for the buyer at all. The gist's "how Mostro identifies continuity between a
user's trade keys is an implementation detail" resolves, on this codebase, to:
*continuity = `master_buyer_pubkey`, which exists only in reputation mode.*

### 3.2 What Mostro relays between the parties

- The only counterparty data Mostro forwards today is a pubkey plus an optional
  reputation snapshot, via `Payload::Peer(Peer { pubkey, reputation })`
  (`fiat_sent_action` in `src/app/fiat_sent.rs`, `enqueue_order_msg` peer payload handling in `src/util.rs`).
- There is **no** buyer→seller payment-info channel through Mostro.
  `Action::SendDm` hits the `_` catch-all in `handle_message_action_no_ln` in `src/app.rs` and is ignored;
  peer chat is a pure client feature (`$CORE/src/chat/`, protocol `chat.md`).
- `orders.payment_method` is an unvalidated free-form string, public on the
  kind-38383 event as the multi-value `pm` tag (`info_to_tags` / order tag generation in `src/nip33.rs`).
- `Action::FiatSent` carries no payload except the optional `NextTrade`
  (`fiat_sent_action` in `src/app/fiat_sent.rs`).

### 3.3 Where "trade completed successfully" is known

There is **exactly one** writer of `Status::Success` for a normal trade:
`payment_success` in `src/app/release.rs`. It performs a CAS
`UPDATE orders SET status=?, event_id=? WHERE id=? AND status='settled-hold-invoice'`
and treats `rows_affected()==0` as "another task already finalised this order —
do not repeat side effects". It is reached from the in-process payout watcher
(`release` watcher in `src/app/release.rs`), from crash-recovery reconciliation (`payment_success` reconciliation in `src/app/release.rs`) and,
via `do_payment`, from admin settle (`admin_settle_action` in `src/app/admin_settle.rs`) and the
retry job (`scheduler` retry job in `src/scheduler.rs`).

The Cashu track defines a *different* success path — the release watcher in
`docs/cashu/03-track-b-release.md §5C` — which is not implemented yet. See §13.

### 3.4 What is public on Nostr

Kind 38383 (order) carries no pubkeys; kind 38384 (rating) is keyed by the rated
user's pubkey and carries only rating aggregates; kind 38385 (info) carries
node policy tags (e.g. `bond_policy_tags` from `src/nip33.rs`). Nothing about
fiat accounts exists on any event and this feature must keep it that way.

### 3.5 Existing patterns we reuse

| Pattern | Example |
|---|---|
| Party authorisation is open-coded per handler against `event.sender` | `fiat_sent_action` buyer check in `src/app/fiat_sent.rs` (`InvalidPubkey`), `release_action` seller check in `src/app/release.rs` (`InvalidPeer`) |
| Post-success, order-scoped, once-only authorisation | `rate_user_action` in `src/app/rate_user.rs` + `claim_order_rating_flag` CAS (`claim_order_rating_flag` in `src/db.rs`) |
| Opt-in feature section with `Option<…Settings>` and `#[serde(default)]` | `AntiAbuseBondSettings` (`AntiAbuseBondSettings` in `src/config/types.rs`), `Settings.anti_abuse_bond` (`Settings.anti_abuse_bond` in `src/config/settings.rs`) |
| Feature-owned module with its own `db.rs` | `src/app/bond/{mod,db,model,flow,…}.rs` |
| Migration with a long `--` design header and per-column comments | `migrations/20260423120000_anti_abuse_bond.sql` |
| Node policy advertised on the info event | `bond_policy_tags` (`bond_policy_tags` / info tags in `src/nip33.rs`) |
| Handler tests with in-memory sqlite + `TestContextBuilder` + `queued_actions_for(order_id)` | `fiat_sent_action` tests in `src/app/fiat_sent.rs` |

---

## 4. Locked design decisions (do not re-litigate per PR)

**D-1 · History subject = `orders.master_buyer_pubkey`.** It is the only
durable per-user handle the daemon has (§3.1). No new identity mechanism is
introduced.

**D-2 · Plaintext payer details never touch `mostrod`.** The buyer sends the
plaintext to the seller over the existing peer channel (protocol `chat.md`, or a
NIP-44 DM to the seller's trade key). Only the 32-byte `payment_hash` is sent
to Mostro. Mostro cannot leak, log or be subpoenaed for what it never receives.
This is stricter than gist §26 ("whenever possible store only the hash") and
costs nothing because the client already has a direct channel to the
counterparty.

The hash itself is **not** stored either. It is an unkeyed SHA-256 of
low-entropy account details (a CBU/CVU, an alias, a phone number), so anyone
can recompute it from a candidate account; stored next to the buyer's
identity key, a leaked or subpoenaed database would answer "does this npub pay
from account X?" instantly, and enumerating a national account space is a
matter of hours. The history tables therefore key every row by
`payer_key = HMAC-SHA256(node_secret, "mostro-payer-history-key-v1" ‖ payment_hash)`
(lowercase hex), with `node_secret` the node's Nostr secret key bytes, which
never enter the database. The node computes `payer_key` from the raw hash it
receives, so lookups need no extra input; without the node secret a stored
row cannot be tested against candidates. The wire still carries the raw
`payment_hash`, because the seller verifies it against the sender it sees.
The cost: rotating the node secret makes every stored row unreachable, so the
boot-time recompute discards the history when it detects a new secret
(§10.7). The open declaration table (`order_payer_declarations`) keeps the
raw hash, since the seller must receive it; it is short-lived and pruned
(§10.6). This protects against a party holding the database only, not
against the operator, who holds the secret.

**D-3 · Hash consistency is enforced by the seller's client, assisted by
Mostro.** Mostro forwards the buyer-committed `payment_hash` to the seller. The
seller's client recomputes the hash from the plaintext it received off-band and
flags a mismatch locally. Mostro never compares plaintext to anything.

**D-4 · Full Privacy Mode buyers get an honest "no history" answer, and nothing
is stored for them.** When `order.is_full_privacy_order()` reports the buyer
side as full-privacy, Mostro returns `buyer_mode: "full_privacy"` with zero
counters and **does not** write history rows (they could never be matched
again and would only link a hash to a trade key in the DB). Clients must render
this as *"history is unavailable for this buyer"*, not as *"new account"*.
Hash-only (user-agnostic) history is explicitly deferred to §18.
A full-privacy buyer's client declares the **order-bound** hash
(`sha256("mostro-payer-order-v1|" + order_id + "|" + canonical)`,
`mostro_core::payer::order_bound_payment_hash`), never the reusable one: the
same account would otherwise give the same hash on every order and let the
node link trade keys the mode keeps apart. The daemon cannot tell the two
constructions apart and needs no change; the seller's client recomputes the
order-bound form when the push reports `buyer_mode = "full_privacy"`.

**D-5 · History increments in exactly one place: the `Success` CAS in
`payment_success`.** The increment runs only when `rows_affected()==1`, inside
the same function, and is idempotent by construction (the declaration row is
consumed atomically, §10.4). Any future success path (Cashu watcher, §13) must
call the same helper. The write **fails open**: the buyer is already paid when
it runs, so a failing history write never holds the order back from `Success`;
that one trade is simply not recorded (§10.5).

**D-6 · Disputed trades do not build history.** If `order.buyer_dispute` or
`order.seller_dispute` is set when the order reaches `Success`, the
declaration is discarded without incrementing. Rationale: a trade that needed a
solver is not clean evidence of a healthy buyer↔account relationship, and this
removes the cheapest "farm history while disputing" path. Revisit with data
(§17).

**D-7 · Counterparties are stored as a keyed hash, not as pubkeys, and carry
a monotone "experienced" qualification snapshot.**
`counterparty_id = sha256("mostro-payer-history-cp-v1" ‖ node_secret ‖ master_seller_pubkey)`
where `node_secret` is the node's Nostr secret key bytes. The history tables
alone cannot be joined back to `users`/`orders` without the node key, and a
full-privacy seller (whose master key is a fresh trade key) simply counts as a
new counterparty each time — which is the conservative direction.

**Experienced counterparty.** A distinct counterparty counts as *experienced*
for a `(buyer, payment_hash)` pair when, **at the moment a trade with that
pair reaches `Success`**, the seller already had — counting only history that
existed **before** that trade:

- at least `experienced_min_trades` (`N`) successful, undisputed Mostro
  trades; and
- at least `experienced_min_days` (`D`) operating days since its first such
  trade.

Qualification is computed from the `orders` table (§10.1) — the seller's whole
node-side record, including trades that predate this feature — not from the
history tables, so sellers never need the feature enabled to qualify. The
trade being recorded **never** counts toward its own counterparty's
qualification, and — an explicit, documented anti-Sybil choice — trades the
seller previously made **with the same buyer identity** do not count either:
without that exclusion a two-key Sybil (a seller bot that only ever trades
with the attacker's own buyer) qualifies at zero external cost; with it, the
fake seller must build real history with third parties. Because qualification
is therefore buyer-relative, the flag is stored on the
`(user_pubkey, payer_key, counterparty_id)` row (§9), which is buyer-scoped
by construction. Full-privacy sellers never qualify: their master key is a
fresh trade key, so their qualifying history is always zero — the same
conservative direction as above.

The flag is **monotone under a fixed threshold policy**; changes to `N` or `D`
trigger a full recomputation. While `(N, D)` stay put, the flag is evaluated
only when a success is recorded: a counterparty stored with `experienced = 0`
is upgraded to `1` only when a *subsequent* successful trade with the same
`(buyer, payment_hash)` pair happens after the seller has crossed the
thresholds; it is never flipped retroactively merely because the seller's
record improved later, and it never flips back.

`N` and `D` are **node policy, not protocol constants**: operators set them in
`[payer_history]` (§8.1, defaults 5 and 30) and they are advertised on the
info event (§8.3) so clients can explain the metric without hard-coding
thresholds.

**Threshold changes re-evaluate every stored snapshot.** The `(N, D)` pair the
snapshots were evaluated under is persisted next to them (§9). When the node
boots with a different pair, `mostrod` recomputes `experienced` for **every**
row from `orders` under the new policy and rewrites the stored pair (§10.7) —
rows go 0→1 when thresholds are lowered and 1→0 when they are raised, no
matter how the value was originally set. Without this, a threshold change
would leave a mixed population — some rows scored under the old policy, some
under the new — that the info-event tags (§8.3) advertise as if it were
uniform, and no client could tell which rows meant what. The alternative of
freezing `N` and `D` after first use was rejected: an operator must be able to
tighten a policy that is not working. Monotonicity is therefore a property
*within* a policy generation, not across policy changes; recomputation is the
only moment a `1` can become a `0`.

This is deliberately a flat, one-hop signal. It is **not** recursive
reputation: a counterparty's own `experienced_counterparties` value plays no
part in its qualification, and no graph scoring, PageRank or Web-of-Trust
weighting is applied.

**D-8 · Push, then pull.** Mostro *pushes* the history to the seller right
after `fiat-sent-ok`. A seller→Mostro *query* action exists for session
restore and clients that missed the push; it returns the same object and is
subject to the same authorization (§11). The push makes the MVP useful with
zero new client-initiated traffic; the pull is cheap because it reuses the same
code path.

**D-9 · Additive protocol surface only.** New `Action` variants, new `Payload`
variants, new `CantDoReason` variants. `SmallOrder` is **not** touched — it is
`#[serde(deny_unknown_fields)]` and positional (`SmallOrder` in `$CORE/src/order.rs`),
so any new field would break every existing client. `FiatSentOk` keeps its
`Payload::Peer` unchanged.

**D-10 · Off by default, inert when off.** The feature is opt-in: `enabled`
defaults to `false`, and a missing `[payer_history]` section means disabled
(§8.2). "Inert" has a precise meaning here. The flag gates everything the
feature *does*. Three supporting pieces run regardless of it, on purpose.

*What the flag gates.* With `[payer_history]` absent or `enabled = false`:

- `declare-payer` and `payment-history` answer `cant-do invalid_action`;
- `fiat-sent` is untouched: no `require_declaration` gate (even when
  `require_declaration = true`, since `payer_declaration_required()` implies
  `enabled`), and no `payer-declared` / `payment-history` push;
- the success hook (§10.5) does not run, so no row is inserted or updated in
  any of the four payer tables;
- `payment_success` keeps today's ordering: it publishes the `Success`
  revision, then runs the guarded `UPDATE`. The build → commit → publish
  path (§10.5) is taken only when the feature is on. That path is not free:
  a restart between commit and publish leaves the relays showing a stale
  revision until NIP-40 expiration, because `PENDING_ORDERBOOK_REPUBLISH` is
  process-local (open question 5). Today's ordering recovers from a restart
  at the same point, because the order is still non-terminal and the
  existing retry jobs pass over it again. A disabled node must not take on
  that window for a feature it does not run;
- the threshold recomputation (§10.7) does not run;
- the info event carries no payer-history tags (§8.3).

*What runs regardless of the flag, and why none of it is observable:*

1. **The migration (§9) always applies.** It creates four empty tables and
   the nullable `orders.success_at` column. `run_migrations` has no
   conditional migrations, and a schema that depended on the flag would turn
   enabling the feature into a schema change on a live node.
2. **The `Success` CAS always stamps `orders.success_at` (§10.5),** as one
   more bind on the guarded `UPDATE` in either ordering. Correctness
   requires it. §10.7 reads `success_at IS NULL` as "succeeded before every
   snapshot". If the stamp were gated, every order that succeeded after the
   migration while the feature was off would carry `NULL`, and would be
   counted into snapshots it actually postdates. That is the exact bug
   `success_at` exists to prevent. The column is never sent anywhere (§9).
3. **The prune job (§10.6) is spawned regardless of the flag.** It only
   deletes, and it is what removes declarations stranded when an operator
   turns the feature off mid-trade (below). Its `DELETE` is driven by
   `order_payer_declarations`, not by `orders` (§10.6). So on a node that
   never enabled the feature, each 60 s pass reads one empty table and never
   scans `orders`.

*Turning the feature off after it has been used:*

- Stored history is kept as it is, and nothing reads it: `payment-history`
  answers `invalid_action` and nothing is pushed. An operator who wants the
  data gone deletes the rows by hand (an admin purge is §18).
- A declaration for an order that is in flight when the flag goes off is
  never consumed. If the order reaches `Success` while the flag is off, the
  hook does not run and the trade does not count. The prune job deletes the
  declaration once the order is terminal.
- Trades completed while the feature is off never enter a buyer's payer
  history, and there is no backfill when it is turned back on. They do count
  toward seller qualification (D-7), which reads `orders`. That is why
  item 2 above must not be gated.
- Turning the feature back on resumes from the kept rows. If `(N, D)` changed
  while it was off, §10.7 recomputes at that boot, as it does for any change.

**D-11 · Mostro never blocks on history.** The only enforcement knob is
`require_declaration` (default `false`), which rejects `fiat-sent` when no
declaration exists. Even then the seller always keeps the final decision
(gist §20).

**D-12 · Domain-separated hash.** `payment_hash = sha256("mostro-payer-v1|" ‖ canonical_payment_data)`.
The gist specifies a bare `sha256(canonical)`; the fixed prefix costs nothing
and guarantees the value is useless outside this protocol (no accidental reuse
as an identifier elsewhere). Clients must agree on this exact prefix (§7).

---

## 5. Trade flow with the feature

Sell-order flow (buyer is the taker; the maker-buyer flow is symmetric — what
matters is only *which side is the buyer*):

```text
 Buyer (B)                      mostrod (M)                        Seller (S)
   |                               |                                  |
   |  take-sell / add-invoice ...  |   ... hold invoice paid ...      |
   |<----------- Active ---------->|<----------- Active ------------->|
   |                               |                                  |
   |  [client] canonicalise payer  |                                  |
   |  details, h = payment_hash    |                                  |
   |                               |                                  |
   |  declare-payer {h, pm} ------>|  validate, upsert declaration    |
   |<-- payer-declared {h, pm} ----|--- payer-declared {h, pm} ------>|  (S learns h)
   |                               |                                  |
   |  ===== plaintext payer details, peer channel (chat / DM) ======>|  (M never sees it)
   |                               |                                  |
   |  fiat-sent ------------------>|  (optional: require declaration) |
   |<-- fiat-sent-ok {peer} -------|--- fiat-sent-ok {peer} --------->|
   |                               |--- payment-history {stats} ----->|  PUSH (D-8)
   |                               |                                  |
   |                               |<-- payment-history (query) ------|  PULL, optional
   |                               |--- payment-history {stats} ----->|
   |                               |                                  |
   |                               |   S checks: sender == declared?  |
   |                               |   S reads history tiers          |
   |                               |<-- release  (or dispute) --------|
   |                               |                                  |
   |<-- purchase-completed --------|  Success CAS ok ──► record_payer_success (D-5)
```

### 5.1 Status matrix

| Action | Who | Allowed order status | Effect |
|---|---|---|---|
| `declare-payer` | buyer trade key | `WaitingPayment`, `WaitingBuyerInvoice`, `Active` | upsert declaration (last write wins) |
| `declare-payer` | buyer | `FiatSent` or later | `cant-do not_allowed_by_status` (frozen) |
| `payment-history` (push) | Mostro → seller | emitted inside `fiat_sent_action` after `fiat-sent-ok` | — |
| `payment-history` (query) | seller trade key | `FiatSent`, `Dispute`, `SettledHoldInvoice` | same object as push before success |
| `payment-history` (query) | seller trade key | `Success` | `cant-do not_found` after the declaration is consumed |
| success hook | daemon | `SettledHoldInvoice → Success` CAS | history += 1, counterparty qualification snapshot (D-7), declaration consumed |
| prune | scheduler | order in a terminal non-success status | declaration deleted |

`Active` is the normal declaration window. The two `Waiting*` statuses are
allowed so a client can collect the payer details during the same screen where
it collects the invoice, before the hold invoice is paid; nothing is
irreversible at that point.

---

## 6. Protocol changes (`mostro-core`)

These require a `mostro-core` **minor** release (`0.15.0` or `0.14.6` per the
project's versioning habit); `mostrod` PRs then bump the dependency. All
additions follow the existing serde conventions: `Action` is `kebab-case`,
`Payload` and `CantDoReason` are `snake_case`
(`Action`, `Payload` and `CantDoReason` in `$CORE/src/message.rs` / `$CORE/src/error.rs`).

### 6.1 `Action` (`$CORE/src/message.rs`)

```rust
/// Buyer → Mostro: commit to the payer identity (hash only) for this order.
DeclarePayer,
/// Mostro → buyer (ack) and Mostro → seller (forward): the committed hash.
PayerDeclared,
/// Seller → Mostro: request the aggregate history for this order.
/// Mostro → seller: the aggregate history (push after fiat-sent, or reply).
PaymentHistory,
```

Wire names: `declare-payer`, `payer-declared`, `payment-history`. Append at the
end of the enum (there is no wasm ABI on `Action`, but keeping declaration
order stable is house style).

### 6.2 `Payload` (`$CORE/src/message.rs`)

```rust
/// Buyer's commitment to the fiat payer identity for one order.
/// Carries only the hash; the plaintext goes buyer → seller off-band.
PayerDeclaration(PayerDeclaration),
/// Aggregate, order-scoped history of (buyer, payment_hash).
PaymentHistory(PaymentHistory),
```

```rust
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct PayerDeclaration {
    /// sha256("mostro-payer-v1|" || canonical_payment_data), 64 lowercase hex.
    pub payment_hash: String,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct PaymentHistory {
    /// Echo of the buyer-committed hash, so the seller's client can compare
    /// it with the hash it computes from the plaintext it received.
    pub payment_hash: String,
    /// "reputation" — counters are meaningful.
    /// "full_privacy" — counters are always zero; history is *unavailable*.
    pub buyer_mode: BuyerMode,
    /// Number of orders that reached `success` for (buyer, payment_hash).
    pub successful_trades: u32,
    /// Number of distinct sellers among those orders (keyed hash, see D-7).
    pub distinct_counterparties: u32,
    /// How many of those distinct counterparties were already *experienced*
    /// (D-7) at the time of their successful trade with this
    /// (buyer, payment_hash) pair. Thresholds are node policy, advertised
    /// on the info event (§8.3).
    pub experienced_counterparties: u32,
    /// Unix seconds of the first / last successful trade; `None` when
    /// `successful_trades == 0`.
    pub first_success_at: Option<i64>,
    pub last_success_at: Option<i64>,
}

#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BuyerMode { Reputation, FullPrivacy }
```

Wire keys: `payer_declaration`, `payment_history`.

### 6.3 `CantDoReason` (`$CORE/src/error.rs`)

```rust
/// `payment_hash` is not 64 lowercase hex chars.
InvalidPaymentHash,
/// `fiat-sent` refused because the node requires a prior `declare-payer`.
PayerNotDeclared,
```

Wire names: `invalid_payment_hash`, `payer_not_declared`. Existing reasons are
reused for everything else: `invalid_action` (feature off), `not_found` (order),
`invalid_pubkey` (not the buyer), `invalid_peer` (not the seller),
`not_allowed_by_status`, `invalid_payload`.

In practice `invalid_payload` is unreachable for `declare-payer`:
`MessageKind::verify()` (§6.4) already requires a `PayerDeclaration`
payload, and the daemon drops a message that fails `verify()` without a
reply. The handler keeps the check as a second line of defence. The
`trade_index` field is not used by these actions; clients send `null`.

### 6.4 `MessageKind::verify()` matrix (`MessageKind::verify()` in `$CORE/src/message.rs`)

The match is exhaustive on `Action`; add:

| Action | Requires |
|---|---|
| `DeclarePayer` | `id.is_some()` and `payload == Some(Payload::PayerDeclaration(_))` |
| `PayerDeclared` | `id.is_some()`; payload `PayerDeclaration` (Mostro-authored, lenient) |
| `PaymentHistory` | `id.is_some()`; payload `None` (query) **or** `PaymentHistory(_)` (reply/push) |

### 6.5 Wire examples (v2 transport, decrypted content tuple)

Buyer → Mostro:

```json
[
  {"order": {"version": 2, "request_id": 981231, "trade_index": null,
             "id": "4f1c…", "action": "declare-payer",
             "payload": {"payer_declaration": {
               "payment_hash": "9b0e…c1"}}}},
  "<trade-key signature>",
  ["<identity pubkey>", "<identity proof signature>"]
]
```

Mostro → buyer ack:

```json
[
  {"order": {"version": 2, "request_id": 981231, "trade_index": null,
             "id": "4f1c…", "action": "payer-declared",
             "payload": {"payer_declaration": {
               "payment_hash": "9b0e…c1"}}}},
  null, null
]
```

Mostro → seller forward (unsolicited, so `request_id` is null):

```json
[
  {"order": {"version": 2, "request_id": null, "trade_index": null,
             "id": "4f1c…", "action": "payer-declared",
             "payload": {"payer_declaration": {
               "payment_hash": "9b0e…c1"}}}},
  null, null
]
```

Mostro → seller, pushed immediately after `fiat-sent-ok`:

```json
[
  {"order": {"version": 2, "request_id": null, "trade_index": null,
             "id": "4f1c…", "action": "payment-history",
             "payload": {"payment_history": {
               "payment_hash": "9b0e…c1",
               "buyer_mode": "reputation",
               "successful_trades": 47,
               "distinct_counterparties": 29,
               "experienced_counterparties": 11,
               "first_success_at": 1762128000,
               "last_success_at": 1787654321}}}},
  null, null
]
```

Seller → Mostro query: same wrapper, `"action": "payment-history"`,
`"payload": null`, signed by the seller's trade key. Reply as above with the
`request_id` echoed.

Full-privacy buyer:

```json
{"payment_history": {"payment_hash": "9b0e…c1", "buyer_mode": "full_privacy",
  "successful_trades": 0, "distinct_counterparties": 0,
  "experienced_counterparties": 0,
  "first_success_at": null, "last_success_at": null}}
```

No declaration at all (feature on, buyer never declared): the push is **not**
sent; a query answers `cant-do not_found`. Clients treat "no `payment-history`
message by release time" as its own (bad) signal.

---

## 7. Canonicalisation and `payment_hash` (client contract)

The daemon never sees plaintext (D-2), so canonicalisation is a **client
contract** that must be identical across clients or the same account yields
different hashes and history silently fragments. It is therefore specified in
the protocol book (new chapter `payer_declaration.md`, §15), not in code here.
Summary of the contract:

1. **Canonical string** = fields joined by `|`, in the fixed order defined per
   method, each field normalised as:
   - Unicode NFKC, then uppercase;
   - strip all whitespace, hyphens, dots and slashes from *identifier* fields
     (IBAN, CBU/CVU, account number, tax id);
   - collapse runs of whitespace to one space in *name* fields, trim;
   - before NFKC, the input may only hold repertoire code points, whitespace
     and combining marks U+0300–U+036F (NFKC can map an unassigned code point
     into the repertoire in a newer Unicode version);
   - "whitespace" is exactly the Unicode `White_Space` set, and after these
     steps every code point must lie in U+0020–U+007E, U+00A0–U+017F or
     U+0218–U+021B (stable NFKC and case mappings across Unicode versions);
     anything else has no canonical form, so on a node requiring
     declarations the buyer's client checks this before taking the order;
   - country codes ISO-3166 alpha-2, currency ISO-4217.
2. **Method prefix** = `<COUNTRY>|<METHOD>` (e.g. `AR|CVU`, `EU|SEPA`), so
   identical account numbers under different rails never collide.
3. **Hash**, by buyer mode, hex, lowercase:
   - reputation mode: `sha256("mostro-payer-v1|" + canonical)` (D-12);
   - full-privacy mode: the order-bound
     `sha256("mostro-payer-order-v1|" + order_id + "|" + canonical)` (D-4),
     so the node cannot link the buyer's orders.
4. Apart from that full-privacy exception, the hash MUST NOT include order id,
   trade key, timestamps or salt (gist §9) — those would make it unique per
   trade and defeat history.

Examples (canonical → hashed):

```text
AR|CVU|0000003100012345678901|27123456789
EU|SEPA|DE89370400440532013000|ALICE SMITH
```

`DE89 3704 0044 0532 0130 00` and `DE89370400440532013000` canonicalise to the
same string.

**Low-entropy warning.** A bank account + name is guessable by anyone who
already knows the account; the hash is not a secret, it is an *identifier that
must never be published*. This is exactly why D-2/D-10 keep it off Nostr and
why the node DB is the only place it lives.

Methods that cannot expose a sender (cash, gift cards, vouchers) have no
canonical form; clients MUST NOT declare a payer for them and SHOULD tell the
seller that sender verification is unavailable (gist §34).

PIX is deliberately not in the registry: a PIX key identifies the account that
*receives* a transfer, so a buyer's own key is not sender data the seller can
check, and a PIX receipt shows the payer only partly (name, institution, a
masked CPF/CNPJ). It needs an entry built from payer fields the seller can
read in full before clients may declare it.

---

## 8. Daemon — configuration and node policy advertisement

### 8.1 `settings.tpl.toml`

```toml
# Payment-account history / anti-triangulation (docs/PAYER_HISTORY_ANTI_TRIANGULATION.md).
# Opt-in, disabled by default. Mostro only ever stores a SHA-256 of the
# buyer's canonicalised payer details, keyed by the buyer's identity key.
#
# [payer_history]
# # Turning this off later keeps the stored history but stops reading and
# # writing it; trades completed while it is off never enter it (docs D-10).
# enabled = false
# # When true, `fiat-sent` is rejected with `payer_not_declared` unless the
# # buyer sent `declare-payer` first. Leave false unless your market relies
# # on sender-verifiable rails only.
# require_declaration = false
# # "Experienced counterparty" thresholds (D-7): a seller qualifies for a
# # buyer's history when, at the moment a trade with that buyer succeeds, it
# # already had >= experienced_min_trades successful, undisputed trades with
# # OTHER buyers ...
# experienced_min_trades = 5
# # ... and its first such trade was >= experienced_min_days days ago.
# experienced_min_days = 30
# # Changing either threshold re-evaluates EVERY stored snapshot under the new
# # pair on the next restart (docs §10.7), so the advertised policy and the
# # stored data never disagree. The change takes effect at restart, not on
# # save.
```

### 8.2 `src/config/types.rs`

```rust
/// Payment-account history (anti-triangulation). Opt-in; when `enabled`
/// is false the feature is inert in the sense of D-10: no new action,
/// message, tag or history row.
/// See `docs/PAYER_HISTORY_ANTI_TRIANGULATION.md`.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct PayerHistorySettings {
    #[serde(default)]
    pub enabled: bool,
    /// Reject `fiat-sent` when no `declare-payer` was received for the order.
    #[serde(default)]
    pub require_declaration: bool,
    /// "Experienced counterparty" thresholds (D-7). Node policy, advertised
    /// on the info event; NOT part of the protocol.
    #[serde(default = "default_experienced_min_trades")]
    pub experienced_min_trades: u32,
    #[serde(default = "default_experienced_min_days")]
    pub experienced_min_days: u32,
}

const fn default_experienced_min_trades() -> u32 { 5 }
const fn default_experienced_min_days() -> u32 { 30 }

// `Default` is implemented by hand, NOT derived: `#[serde(default = "...")]`
// only runs during deserialization, so a derived `Default` would silently
// produce `experienced_min_trades = 0` / `experienced_min_days = 0` — a
// policy where every counterparty qualifies as experienced. These helpers are
// the single source of truth for both paths.
impl Default for PayerHistorySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            require_declaration: false,
            experienced_min_trades: default_experienced_min_trades(),
            experienced_min_days: default_experienced_min_days(),
        }
    }
}
```

A unit test pins both construction paths to the same values (§14):

```rust
#[test]
fn payer_history_defaults_match_documented_thresholds() {
    // Arrange / Act
    let from_default = PayerHistorySettings::default();
    let from_serde: PayerHistorySettings = toml::from_str("").unwrap();

    // Assert
    assert_eq!(from_default.experienced_min_trades, 5);
    assert_eq!(from_default.experienced_min_days, 30);
    assert_eq!(from_serde.experienced_min_trades, 5);
    assert_eq!(from_serde.experienced_min_days, 30);
    assert!(!from_default.enabled);
}
```

`Settings` gains `#[serde(default)] pub payer_history: Option<PayerHistorySettings>`
(`src/config/settings.rs`, next to `anti_abuse_bond`) and three helpers mirroring
`is_cashu_enabled()`:

```rust
pub fn is_payer_history_enabled() -> bool
pub fn payer_declaration_required() -> bool   // implies enabled
pub fn payer_history_experience_thresholds() -> (u32, u32)   // (min_trades, min_days), defaults 5/30
```

### 8.3 Info event (kind 38385)

`info_to_tags` in `src/nip33.rs` appends `payer_history_tags(settings)`:

| Tag | Value |
|---|---|
| `payer_history_enabled` | `"true"` (only when enabled) |
| `payer_declaration_required` | `"true"` / `"false"` (only when enabled) |
| `payer_history_experienced_min_trades` | decimal string, e.g. `"5"` (only when enabled) |
| `payer_history_experienced_min_days` | decimal string, e.g. `"30"` (only when enabled) |

When the feature is disabled or absent, `info_to_tags` emits no payer-history tags, preserving disabled-mode output byte-for-byte. A node in Cashu mode emits none either, whatever `[payer_history]` says: its dispatch answers `declare-payer` and `payment-history` with `invalid_action` (§13), so advertising the feature would promise clients something the node refuses. Clients treat missing tags as disabled, and read the threshold tags to explain the `experienced_counterparties` metric (D-7) without hard-coding node policy.

---

## 9. Daemon — data model

Two migrations in the house style (long `--` header explaining *why*,
per-column comments): `migrations/20261002120000_payer_history.sql` with the
four new tables and an index on `orders(master_seller_pubkey)`, and
`migrations/20261002120100_order_success_at.sql` with the one additive,
nullable column on `orders` (`success_at`, justified in the block below). The
column gets a file of its own because the migration reconciler in `src/db.rs`
special-cases only migrations made purely of `ADD COLUMN` statements, the same
shape as `payout_claimed_at`. **No** change to `users`. The index serves
`seller_experience` (§10.1), which otherwise scans `orders` on every recorded
success and once per snapshot in §10.7.

```sql
-- Per-order commitment. Short-lived: consumed on success, pruned on any other
-- terminal status. Holds the ONLY copy of a hash that is not yet history.
CREATE TABLE IF NOT EXISTS order_payer_declarations (
  order_id        char(36)  PRIMARY KEY NOT NULL,  -- orders.id (uuid)
  payment_hash    char(64)  NOT NULL,              -- sha256 hex, lowercase
  declared_at     integer   NOT NULL,              -- unix secs of last upsert
  buyer_pubkey    char(64),                        -- orders.buyer_pubkey when declared; a later buyer never inherits the row
  history_snapshot text                            -- PaymentHistory JSON frozen at fiat-sent (§10.3); every later query returns it
);

-- Aggregate history. One row per (buyer identity key, payment hash), keyed by
-- payer_key = HMAC-SHA256(node secret, domain || payment_hash), never by the
-- hash itself (D-2). Written ONLY from the Success CAS in
-- release::payment_success.
CREATE TABLE IF NOT EXISTS payer_history (
  user_pubkey        char(64) NOT NULL,  -- orders.master_buyer_pubkey (reputation mode only)
  payer_key          char(64) NOT NULL,  -- payer_key(node secret, payment_hash), lowercase hex
  first_success_at   integer  NOT NULL,
  last_success_at    integer  NOT NULL,
  successful_trades  integer  NOT NULL DEFAULT 0,
  PRIMARY KEY (user_pubkey, payer_key)
);

-- Distinct-counterparty set. counterparty_id is a keyed hash (D-7), never a pubkey.
-- `experienced` is the D-7 qualification snapshot taken at success time; while
-- the threshold policy is unchanged it may flip 0→1 on a LATER success with
-- the same triple, never retroactively and never back. A change to (N, D)
-- rewrites the whole column under the new policy (§10.7).
CREATE TABLE IF NOT EXISTS payer_history_counterparties (
  user_pubkey        char(64) NOT NULL,
  payer_key          char(64) NOT NULL,
  counterparty_id    char(64) NOT NULL,
  first_success_at   integer  NOT NULL,
  last_success_at    integer  NOT NULL,              -- newest success with this triple; the instant §10.7 re-evaluates at
  experienced        integer  NOT NULL DEFAULT 0,    -- 1 = counterparty qualified (D-7)
  policy_gen         integer  NOT NULL,              -- generation of (N, D) this row's `experienced` was evaluated under
  PRIMARY KEY (user_pubkey, payer_key, counterparty_id)
);

-- Threshold policy the `experienced` column was last evaluated under (D-7).
-- Single row (id = 1). Its only purpose is to detect a configuration change
-- across restarts so §10.7 can recompute instead of leaving a mixed
-- population of old-policy and new-policy snapshots.
CREATE TABLE IF NOT EXISTS payer_history_policy (
  id                     integer PRIMARY KEY CHECK (id = 1),
  generation             integer NOT NULL,  -- bumped on every (N, D) change; stamped into policy_gen
  experienced_min_trades integer NOT NULL,
  experienced_min_days   integer NOT NULL,
  evaluated_at           integer NOT NULL,  -- unix secs of the last (re)evaluation
  node_key_id            text               -- node_key_id() of the secret the counterparty ids were checked under; NULL until the first recompute
);

-- The ONE change to `orders`: an immutable "when did this order reach Success"
-- stamp, written by the same guarded UPDATE that performs the Success CAS and
-- never touched again. Without it a retroactive re-evaluation (§10.7) can only
-- filter on the CURRENT `status = 'success'`, which silently counts trades that
-- succeeded AFTER the snapshot being recomputed — the flag would then depend on
-- when the recompute ran rather than on the trade's own history.
-- NULL for every order that reached Success before this migration; those all
-- predate every snapshot, so §10.7 treats NULL as "succeeded before any
-- snapshot", which is exact rather than an approximation.
ALTER TABLE orders ADD COLUMN success_at integer;
```

Notes
- `distinct_counterparties` is `COUNT(*) WHERE policy_gen <> -1` on the
  counterparty table (`-1` marks a row §10.7 could not resolve) and
  `experienced_counterparties` is
  `COUNT(*) WHERE experienced = 1 AND policy_gen = <current generation>`; not
  denormalised (the counterparty write is an upsert keyed by the triple, so
  both counts are exact).
- **`policy_gen` is what makes the advertised policy honest.** A row whose
  generation is stale is still counted in `distinct_counterparties` but
  **never** in `experienced_counterparties`; a row §10.7 could not resolve
  (generation `-1`) is counted in neither. So a
  seller reading the info-event tags (§8.3) is never shown a count that mixes
  old-policy and new-policy values: an unresolvable row degrades the count
  downwards (less trust), which is the conservative direction this document
  takes everywhere else.
- `last_success_at` on the counterparty table exists only for §10.7: a
  recomputation must re-evaluate each snapshot **at the instant it was last
  taken**, and the `payer_history` row's `last_success_at` is per
  `(user, hash)`, not per counterparty.
- `payer_history_policy` holds node policy, not user data; its `generation` is
  read once per `load_history` (a single-row lookup) and never leaves the node.
- `orders.success_at` is derived from data the node already has (it is the
  moment of a transition it performs itself) and is never sent anywhere: it is
  not in `order_to_tags`, so no kind-38383 field changes (D-9).
- No foreign keys: `orders` rows outlive declarations, and the bond tables set
  the precedent of not declaring FKs.
- Sizes are trivial (two 64-char keys per successful trade).
- **Retention:** declarations are ephemeral (§10.5). History rows are kept
  indefinitely in the MVP; an admin RPC to purge a `user_pubkey` is listed in
  §18.
- The existing migration reconciler (`run_migrations` in `src/db.rs`) only special-cases
  `ADD COLUMN`; plain `CREATE TABLE IF NOT EXISTS` needs nothing extra.
- **The migration is unconditional** (D-10, item 1): it applies on every
  node, whether `[payer_history]` is enabled or not. With the feature off,
  nothing inserts or updates a row in the four payer tables, and the only
  write this feature adds is `orders.success_at`. On a database that never
  enabled the feature, the tables are therefore empty. On one that did, the
  history and policy rows stay as they were, and the prune job (§10.6) may
  delete declarations of terminal orders.

---

## 10. Daemon — handlers and hooks

New module `src/app/payer/` (`mod.rs`, `db.rs`, `declare.rs`, `history.rs`,
`success.rs`), following `src/app/bond/`. All functions return
`Result<_, MostroError>` and map sqlx errors to
`MostroInternalErr(ServiceError::DbAccessError(..))`.

### 10.1 Shared helpers (`src/app/payer/db.rs`)

Functions that may run inside the Success CAS transaction take a
`&mut SqliteConnection` (pass `&mut *tx`) rather than a generic
`sqlx::Executor`, which is consumed by its first query.

```rust
pub struct PayerDeclarationRow { pub order_id: Uuid, pub payment_hash: String,
                                 pub declared_at: i64 }

// A take that rolls back to `pending` (taker timeout, taker cancel) voids
// the declaration: `db::update_order_to_initial_state` deletes it in the same
// transaction, so the next take starts with none even under the same trade
// key. As a second guard, every declaration records the order's buyer trade
// key when it was made, and reads ignore a row made by a previous buyer.
pub async fn upsert_declaration(pool, order_id: Uuid, hash: &str, now: i64)
    -> Result<(), MostroError>;                         // INSERT … ON CONFLICT(order_id) DO UPDATE
pub async fn find_declaration(pool, order_id: Uuid)     // only the current buyer's row
    -> Result<Option<PayerDeclarationRow>, MostroError>;
pub async fn take_declaration(conn: &mut SqliteConnection, order_id: Uuid)
    -> Result<Option<PayerDeclarationRow>, MostroError>; // DELETE … RETURNING (idempotency token);
                                                         // a previous buyer's row is deleted, reads None

pub struct HistoryCounters { pub successful_trades: u32,
                             pub distinct_counterparties: u32,
                             pub experienced_counterparties: u32,  // COUNT(*) WHERE experienced = 1
                             pub first_success_at: Option<i64>,
                             pub last_success_at: Option<i64> }

/// `experienced_counterparties` counts only rows carrying the CURRENT policy
/// generation, so a stale row can never inflate a count advertised under the
/// live thresholds (§9, §10.7).
/// Both take the raw declared hash and look rows up by its `payer_key` (D-2).
pub async fn load_history(pool, node_keys: &Keys, user_pubkey: &str, hash: &str)
    -> Result<HistoryCounters, MostroError>;
pub async fn bump_history(conn: &mut SqliteConnection, node_keys: &Keys, user_pubkey, hash,
                                 counterparty_id, experienced: bool, policy_gen: i64, now)
    -> Result<(), MostroError>;   // upsert payer_history + counterparty upsert (SQL below)

/// Counterparty qualification input (D-7). Reads `orders`, NOT the history
/// tables: the seller's whole node-side record counts, including trades that
/// predate this feature. Excludes `current_order` (already `Success` inside
/// the CAS transaction — the trade being recorded never counts) and every
/// trade with `buyer_pubkey` (only trades with OTHER buyers qualify — the
/// documented anti-Sybil choice, D-7).
pub struct SellerExperience { pub qualifying_trades: u32,
                              pub first_qualifying_at: Option<i64> }
/// `as_of`: the snapshot instant, which must see only the trades that had
/// already reached Success at that instant: the success being recorded on the
/// live path (§10.5), the stored `last_success_at` on the recompute path
/// (§10.7). `None` drops the bound and is not used by either path.
pub async fn seller_experience(conn: &mut SqliteConnection,
    seller_master_pubkey: &str, buyer_pubkey: &str, current_order: Option<Uuid>,
    as_of: Option<i64>)
    -> Result<SellerExperience, MostroError>;
pub async fn prune_declarations_for_terminal_orders(pool) -> Result<u64, MostroError>;

/// Threshold policy the stored `experienced` snapshots were evaluated under
/// (D-7, §10.7). `None` when the feature has never run on this database.
pub async fn load_experience_policy(pool) -> Result<Option<ExperiencePolicy>, MostroError>;
pub struct ExperiencePolicy { pub generation: i64, pub min_trades: u32, pub min_days: u32,
                              pub node_key_id: Option<String> }
/// Bumps `generation` and returns the new value.
pub async fn store_experience_policy(conn: &mut SqliteConnection, node_key_id: &str,
                                     min_trades: u32, min_days: u32, now: i64)
    -> Result<i64, MostroError>;
/// Generation to stamp into snapshots taken right now (§10.5). Seeds the
/// policy row from the live config on first use so the success path never
/// races the boot-time recompute. If the stored policy holds other
/// thresholds (changed, not yet recomputed), returns
/// `UNRECOMPUTED_POLICY_GENERATION` (0, never a real generation), so the
/// snapshot stays out of every experienced count until §10.7 re-evaluates it.
pub async fn current_policy_generation(conn: &mut SqliteConnection, node_keys: &Keys,
                                       thresholds: (u32, u32), now: i64)
    -> Result<i64, MostroError>;
/// Recompute the whole `experienced` column under `(min_trades, min_days)`.
/// Runs in one transaction with `store_experience_policy`; see §10.7.
pub async fn recompute_experienced(pool, node_keys: &Keys, min_trades: u32, min_days: u32, now: i64)
    -> Result<RecomputeOutcome, MostroError>;   // { changed, unresolved, discarded } row counts
```

`bump_history`'s counterparty write — under a fixed threshold policy the
qualification flag is monotone (D-7): it can only ever go 0→1, on a later
success, never back. Only the recomputation of §10.7 may lower it.

```sql
INSERT INTO payer_history_counterparties
  (user_pubkey, payer_key, counterparty_id, first_success_at, last_success_at,
   experienced, policy_gen)
VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6)
ON CONFLICT(user_pubkey, payer_key, counterparty_id)
DO UPDATE SET -- MIN/MAX, not assignment: a success stamped earlier can
              -- commit after a later one, and must not move either bound.
              first_success_at = MIN(first_success_at, excluded.first_success_at),
              last_success_at  = MAX(last_success_at, excluded.last_success_at),
              -- MAX() only when the stored value was evaluated under the SAME
              -- generation; a row left stale by §10.7 is overwritten outright,
              -- because the old-policy 1 must not survive into the new policy.
              experienced     = CASE WHEN policy_gen = excluded.policy_gen
                                     THEN MAX(experienced, excluded.experienced)
                                     ELSE excluded.experienced END,
              policy_gen      = excluded.policy_gen;
```

A success therefore also *repairs* a stale row: the current trade is
re-evaluated under the live policy, so the row rejoins the current generation
and starts counting again.

`seller_experience`:

```sql
SELECT COUNT(*) AS n, MIN(COALESCE(success_at, created_at)) AS first_at
  FROM orders
 WHERE master_seller_pubkey = ?1
   AND status = 'success'
   AND buyer_dispute = 0 AND seller_dispute = 0   -- "successful" means undisputed, as in D-6
   AND id <> ?2                        -- the trade being recorded never counts (D-7)
   AND master_buyer_pubkey <> ?3       -- trades with THIS buyer do not qualify (D-7)
   -- `as_of` is the snapshot instant on both paths: the success being
   -- recorded (§10.5) and the stored `last_success_at` (§10.7). On the live
   -- path it keeps a success stamped later but committed first out of the
   -- count, so live and recomputed snapshots agree.
   AND (?4 IS NULL OR success_at IS NULL OR success_at < ?4)
```

The `as_of` bound is strict. Stamps have second resolution, so a success
stamped in the same second as the snapshot cannot be ordered against it: it
may have committed just before the snapshot's trade or just after. Leaving
it out means a recompute can under-count such a trade and lower a flag the
live path set, but it can never raise a flag on a trade that came later,
which is the direction that matters for an anti-Sybil signal.

The **age** term (`D`) dates each trade from its `success_at`: dating it from
`created_at` would credit an offer that sat in the book for weeks before
completing with that whole wait. Orders that succeeded before the
`success_at` migration have no stamp and fall back to `created_at`, which
overstates their age by the trade's own duration; that only affects legacy
rows and keeps the query to a single table.

The `as_of` term is a different matter, and it is why `orders.success_at`
exists (§9). `status = 'success'` is the order's *current* status, so
re-evaluating an old snapshot against it would count trades that only reached
Success **after** that snapshot was taken — the recomputed flag would depend on
when the operator happened to restart the daemon. Filtering on the immutable
`success_at` removes that dependence. Orders that succeeded before the
migration carry `success_at IS NULL`; since no snapshot predates the migration
either, they are unambiguously older than every snapshot and are counted, so
the filter is exact rather than an approximation.

Validation helper, used by the handler *and* by `bump_history`:

```rust
pub fn validate_payment_hash(h: &str) -> Result<(), MostroError> {
    let ok = h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if ok { Ok(()) } else { Err(MostroCantDo(CantDoReason::InvalidPaymentHash)) }
}
```

### 10.2 `declare_payer_action` (`src/app/payer/declare.rs`)

Wired in `handle_message_action_no_ln` (`handle_message_action_no_ln` in `src/app.rs`) as
`Action::DeclarePayer => declare_payer_action(ctx, msg, event, my_keys)`.

```rust
pub async fn declare_payer_action(ctx: &AppContext, msg: Message,
    event: &UnwrappedMessage, my_keys: &Keys) -> Result<(), MostroError> {
    if !Settings::is_payer_history_enabled() {
        return Err(MostroCantDo(CantDoReason::InvalidAction));            // D-10
    }
    let order = get_order(&msg, ctx.pool()).await?;                       // not_found
    if order.get_buyer_pubkey().ok() != Some(event.sender) {              // same check as `fiat_sent_action` buyer check in `src/app/fiat_sent.rs`
        return Err(MostroCantDo(CantDoReason::InvalidPubkey));
    }
    let status = order.get_order_status()?;
    if !matches!(status, Status::WaitingPayment | Status::WaitingBuyerInvoice | Status::Active) {
        return Err(MostroCantDo(CantDoReason::NotAllowedByStatus));      // frozen after fiat-sent
    }
    let decl = match msg.get_inner_message_kind().get_payload() {
        Some(Payload::PayerDeclaration(d)) => d.clone(),
        _ => return Err(MostroCantDo(CantDoReason::InvalidPayload)),
    };
    validate_payment_hash(&decl.payment_hash)?;
    db::upsert_declaration(ctx.pool(), order.id, &decl.payment_hash,
                           Timestamp::now().as_u64() as i64).await?;

    let request_id = msg.get_inner_message_kind().request_id;
    let payload = Some(Payload::PayerDeclaration(decl));
    enqueue_order_msg(request_id, Some(order.id), Action::PayerDeclared,
                      payload.clone(), event.sender, None).await;            // ack to buyer
    if let Ok(seller) = order.get_seller_pubkey() {                          // forward hash to seller
        enqueue_order_msg(None, Some(order.id), Action::PayerDeclared,
                          payload, seller, None).await;
    }
    Ok(())
}
```

Design notes
- Re-declaration overwrites. The seller receives every version, but forwards
  carry no sequence and relays may reorder them, so the last one received is
  provisional; the hash `payment-history` echoes (frozen at `fiat-sent`) is
  authoritative. There is no partial-update path.
- The seller may not exist yet in `WaitingBuyerInvoice` for a maker-buyer
  order whose taker has not paid — `get_seller_pubkey()` failing is not an
  error; the seller will get the hash with the `payment-history` push later.
- No spam-gate change: the sender is already in the known-keys lane as a
  party to a non-terminal order (`is_known_pubkey` in `src/db.rs`).

### 10.3 Push from `fiat_sent_action` and the optional gate

In `src/app/fiat_sent.rs`, after the `Active` status check and the buyer check and **before** the status transition:

```rust
if Settings::payer_declaration_required()
    && payer::db::find_declaration(pool, order.id).await?.is_none() {
    return Err(MostroCantDo(CantDoReason::PayerNotDeclared));
}
```

After `order_updated.update(pool).await?` succeeds and before returning:

```rust
if Settings::is_payer_history_enabled() {
    match payer::history::build_for_order(pool, ctx.keys(), &order_updated).await {
        Ok(Some(h)) => {
            enqueue_order_msg(None, Some(order_updated.id), Action::PaymentHistory,
                              Some(Payload::PaymentHistory(h)), seller_pubkey, None).await;
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("payer history push skipped for order {}: {e}",
                                  order_updated.id),
    }
}
```

`build_for_order` returns `None` when there is no declaration (no push, see
§6.5). The push is only queued after the local `FiatSent` transition is durable;
a history lookup failure after that point is logged and **must not** fail
`fiat_sent_action`.

### 10.4 `payment_history_action` — the seller query (`src/app/payer/history.rs`)

Wired as `Action::PaymentHistory => payment_history_action(ctx, msg, event, my_keys)`.

```rust
pub async fn payment_history_action(ctx, msg, event, _my_keys) -> Result<(), MostroError> {
    if !Settings::is_payer_history_enabled() { return Err(MostroCantDo(CantDoReason::InvalidAction)); }
    let order = get_order(&msg, ctx.pool()).await?;
    if order.get_seller_pubkey().ok() != Some(event.sender) {              // seller only, §11
        return Err(MostroCantDo(CantDoReason::InvalidPeer));
    }
    match order.get_order_status()? {
        Status::FiatSent | Status::Dispute | Status::SettledHoldInvoice => {}
        Status::Success => return Err(MostroCantDo(CantDoReason::NotFound)),
        _ => return Err(MostroCantDo(CantDoReason::NotAllowedByStatus)),
    }
    let history = build_for_order(ctx.pool(), ctx.keys(), &order).await?
        .ok_or(MostroCantDo(CantDoReason::NotFound))?;                     // buyer never declared
    enqueue_order_msg(msg.get_inner_message_kind().request_id, Some(order.id),
        Action::PaymentHistory, Some(Payload::PaymentHistory(history)), event.sender, None).await;
    Ok(())
}

pub async fn build_for_order(pool, node_keys: &Keys, order: &Order)
    -> Result<Option<PaymentHistory>, MostroError> {
    let Some(decl) = db::find_declaration(pool, order.id).await? else { return Ok(None) };
    let (normal_buyer_idkey, _) = order.is_full_privacy_order()?;
    let Some(user) = normal_buyer_idkey else {
        return Ok(Some(PaymentHistory::unavailable(decl.payment_hash)));   // D-4: all counters zero
    };
    let h = db::load_history(pool, node_keys, &user, &decl.payment_hash).await?;
    Ok(Some(PaymentHistory { payment_hash: decl.payment_hash, buyer_mode: BuyerMode::Reputation,
        successful_trades: h.successful_trades,
        distinct_counterparties: h.distinct_counterparties,
        experienced_counterparties: h.experienced_counterparties,
        first_success_at: h.first_success_at, last_success_at: h.last_success_at }))
}
```

`build_for_order` freezes its first result, which is the `fiat-sent` push,
in `order_payer_declarations.history_snapshot`, and every later query returns
that snapshot. A live aggregate would change while the order waits in
`fiat-sent`, `dispute` or `settled-hold-invoice` whenever the buyer finished
another trade with the same account, so a polling seller could watch the
buyer's other activity land. Two cases re-take it later: if the push could
not be built (it is warn-only, §10.3), the first query takes the snapshot,
as of that query; and a policy recompute at boot (§10.7, step 6) discards
the snapshots, so the next query re-takes them under the advertised policy.

A seller restoring a session might re-query in `Status::Success`, but the
declaration row is consumed on success (§10.5), so the handler answers
`not_found` — the seller already received the push at `fiat-sent` time and
the value would now include the trade just completed, which is a different
(and confusing) number. Keep it simple: *post-success queries return
`not_found`.* (Listed in §17 as an open question if client authors want
otherwise.)

### 10.5 Success hook (`src/app/payer/success.rs`) — **D-5**

Called from `payment_success` in `src/app/release.rs` **only** on the
`rows_affected() == 1` branch, inside the Success transaction before commit and
before the `PurchaseCompleted` enqueue.

**Wiring `payment_success` when the feature is on: build, commit, then
publish.** With the feature off, `payment_success` keeps today's
publish-then-update path, plus the `success_at` bind (D-10). Today
`payment_success` calls `update_order_event(my_keys, Status::Success, order)`,
which *builds and publishes* the kind-38383 revision, and only then runs the
guarded `UPDATE`. Publishing before persisting is the house pattern and is
safe today because the DB write is a single statement whose failure is
converged by the orderbook reconciler (`update_order_event_if_quiescent` in
`src/util.rs`). This hook breaks that assumption: the history write can fail
*after* the `Success` event has reached the relays, so the transaction rolls
back while every peer has already been told the trade succeeded. PH-4
therefore splits build from publish:

```rust
// release.rs — build the Success revision, DO NOT publish it yet.
let (order_updated, success_event) =
    match build_order_event(my_keys, Status::Success, order).await {
        Ok(built) => built,
        Err(_) => return Ok(false),   // unchanged: keep the marker for reconciliation
    };

let mut tx = pool.begin().await.map_err(...)?;

// The same guarded UPDATE as today, now inside the transaction and also
// stamping the immutable Success instant (§9) the recompute of §10.7 needs.
let result = sqlx::query(
    "UPDATE orders SET status = ?, event_id = ?, success_at = ? WHERE id = ? AND status = ?")
    /* … binds unchanged, plus now() … */
    .execute(&mut *tx).await.map_err(...)?;

if result.rows_affected() == 0 {
    tx.rollback().await.ok();         // unchanged: another task finalized it, no notifications
    return Ok(true);
}

if Settings::is_payer_history_enabled() {
    // A savepoint: a failure undoes only the history rows, logs at `error`,
    // and the Success below still commits (fail-open, D-5).
    let mut savepoint = tx.begin().await.map_err(...)?;
    match payer::success::record_payer_success(&mut savepoint, ctx.keys(), &order_updated).await {
        Ok(()) => savepoint.commit().await.map_err(...)?,
        Err(e) => {
            savepoint.rollback().await.map_err(...)?;
            tracing::error!("payer history write failed, trade not recorded: {e}");
        }
    }
}

// Arm the republish queue BEFORE the commit: from here on the DB is the
// truth and the relays are behind, so the order must be queued for the
// orderbook reconciler even if the publish below never runs (panic, task
// cancellation, a `?` added later). `publish_order_event` clears the entry
// on a fully successful send, exactly as `update_order_event` does today.
mark_orderbook_publish_failed_at(order_updated.id, stamp.generation);

// Nothing is externally visible before the commit. If it fails, the order is
// still `settled-hold-invoice`: take the arming back (an entry that also
// counts a real publish failure stays queued) and let the caller retry.
if let Err(e) = tx.commit().await {
    disarm_orderbook_publish_failure(order_updated.id, stamp.generation);
    return Err(e);
}

// Committed: count the payout for the health event at the time LND settled
// it, exactly as the feature-off path does after its CAS, and before the
// publish, which waits on a relay.
count_payout_success(ctx, succeeded_at);

// Only now: publish the orderbook revision and notify the buyer.
publish_order_event(success_event, stamp, order_updated.id).await;
enqueue_order_msg(None, Some(order_updated.id), Action::PurchaseCompleted, None, buyer_pubkey, None).await;
enqueue_order_msg(request_id, Some(order_updated.id), Action::Rate, None, buyer_pubkey, None).await;
```

**The commit → side-effects window.** Between `tx.commit()` and the three calls
below it the order is `Success` in the database while the relays and the
message queue are not yet caught up. In-process that window is covered: the
republish entry is armed before the commit, and the reconciler
(`job_orderbook_reconciler` in `src/scheduler.rs`) republishes the current DB
state on its next pass. A **daemon restart inside the window is not**
recovered, and this document does not claim otherwise: both
`PENDING_ORDERBOOK_REPUBLISH` and `MESSAGE_QUEUES` (`src/util.rs`) are
process-local — the reconciler's own comment states the queue "is process-local,
so at startup it is always empty". A crash there loses the `PurchaseCompleted`
and `Rate` notifications, and the buyer must re-read the order state on
reconnect.

That is **not a regression introduced here**: today `enqueue_order_msg` already
runs after the guarded `UPDATE` at `payment_success` in `src/app/release.rs`,
with the identical window and the identical loss, and every other handler in
the daemon follows the same in-memory-queue pattern. What this section *does*
change is the direction of the divergence — the DB now leads the relays instead
of trailing them, which is the safe direction: an order that is `Success` on
disk and stale on the wire converges on the next reconciler pass, whereas the
old order of operations could advertise a `Success` that was rolled back and
never existed.

Closing the restart window properly means a **durable outbox** — persisting the
event and the two messages in the same transaction and draining them
idempotently from a scheduler job, keyed by order id so a redelivery is a
no-op. That is the right fix and it is deliberately **out of scope for PH-4**:
it touches every publisher and every `enqueue_order_msg` call site in the
daemon, not this feature's path, and doing it here would make an opt-in
anti-triangulation feature the vehicle for a daemon-wide delivery rewrite. It
is filed as open question 5 (§17) with the failure-injection coverage it needs.

`build_order_event` / `publish_order_event` are the two halves of the existing
`update_order_event_stamped` (`src/util.rs`), split with no behavioural change
for the other twenty-odd call sites: `update_order_event` becomes
`build_order_event(...).await` followed immediately by `publish_order_event(...)`.
The `created_at` stamp is still taken in the build half, so the monotonic
orderbook registry and the reconciler's quiescence window keep working exactly
as they do today; the only difference for `payment_success` is that a few
milliseconds of database work now sit between the stamp and the send. A
transactional outbox (persist the event in the same transaction, publish from
a scheduler job) is the equivalent alternative and is deliberately deferred:
it would touch every publisher in the daemon, not just this path.

The invariant PH-4 must hold, and must test: **no failure before `tx.commit()`
produces an externally visible `Success`** — not on the relays, not in the
message queue.

```rust
// `conn` is the Success CAS transaction (`&mut *tx`). `thresholds` comes from
// the context's `[payer_history]` section, and `now` is the instant the CAS
// stamped into `orders.success_at`, so both writes record the same moment.
pub async fn record_payer_success(
    conn: &mut SqliteConnection,
    node_keys: &Keys,
    order: &Order,
    thresholds: (u32, u32),
    now: i64,
) -> Result<(), MostroError> {
    // Idempotency token: the declaration row can be consumed exactly once.
    let Some(decl) = db::take_declaration(conn, order.id).await? else {
        return Ok(());                                           // nothing to do / already done
    };
    if order.buyer_dispute || order.seller_dispute {                   // D-6
        return Ok(());                                           // declaration discarded
    }
    let (buyer_idkey, _) = order.is_full_privacy_order()?;
    let Some(user) = buyer_idkey else {
        return Ok(());                                           // D-4: nothing stored
    };
    let seller_master = order.get_master_seller_pubkey()
        .map(|k| k.to_string()).unwrap_or_else(|_| order.seller_pubkey.clone().unwrap_or_default());
    let cp = counterparty_id(node_keys, &seller_master);               // D-7
    // D-7 qualification snapshot. The CAS has already flipped this order to
    // Success *inside this transaction*, so the current trade must be excluded
    // explicitly: it never counts toward its own counterparty's qualification.
    // Only history that predates this trade — and only trades with OTHER
    // buyers — qualifies.
    let exp = db::seller_experience(conn, &seller_master, &user, Some(order.id), Some(now)).await?;
    // N trades AND first one at least D days before `now`.
    let experienced = is_experienced(&exp, thresholds.0, thresholds.1, now);
    // The generation stamps WHICH policy this snapshot was taken under, so a
    // later threshold change can tell it apart from rows it could not
    // re-evaluate (§9, §10.7). Seeded from `thresholds` on first use.
    let gen = db::current_policy_generation(conn, node_keys, thresholds, now).await?;
    db::bump_history(conn, node_keys, &user, &decl.payment_hash, &cp, experienced, gen, now).await
}

pub fn counterparty_id(node_keys: &Keys, seller_master_pubkey: &str) -> String {
    use bitcoin::hashes::{sha256, Hash, HashEngine};   // already a dependency (`src/util.rs`)
    let mut eng = sha256::Hash::engine();
    eng.input(b"mostro-payer-history-cp-v1");
    eng.input(node_keys.secret_key().as_secret_bytes());
    eng.input(seller_master_pubkey.as_bytes());
    sha256::Hash::from_engine(eng).to_string()          // lowercase hex
}
```

Why this is safe
- `payment_success` may be reached twice (watcher + reconciler, §3.3). The
  CAS guarantees only one caller enters the `rows_affected()==1` branch, and
  `take_declaration` (DELETE … RETURNING) guarantees at most one increment
  even if that invariant were ever broken.
- The history write fails open. When it runs, LND has already paid the buyer,
  and the payout retry paths would retry a failed finalization forever: a
  persistent error (a SQL bug, a corrupt row, schema drift) would hold a paid
  order in `settled-hold-invoice`, unrateable and blocking the maintenance
  drain. So the write runs in a savepoint of the CAS transaction: a failure
  rolls back only the history rows, is logged at `error`, and the `Success`
  commits without them. The declaration the rollback restores belongs to a
  terminal order, so the prune job (§10.6) removes it. The cost is one trade
  missing from one buyer's history, which only understates it.
- The hook itself performs no write to `orders`; `seller_experience` only
  *reads* it, inside the same transaction. The single `orders` write is
  `success_at`, added as one more bind to the existing guarded `UPDATE` — it
  therefore respects the "no full-row writes after success" rule documented at
  `payment_success` in `src/app/release.rs` (the rule bans full-row
  `Order::update`, which clobbers columns owned by concurrent tasks; this is a
  column-scoped write inside the CAS itself, like `status` and `event_id`) and
  is written exactly once, in the same statement that makes the order
  terminal.
- `is_payer_history_enabled()` selects the path. When it is on, the
  build → commit → publish ordering above runs, with `record_payer_success`
  inside the transaction. When it is off, today's publish-then-update path
  runs unchanged, so a disabled node does not take on the restart window of
  open question 5 (D-10). The `success_at` bind is on the guarded `UPDATE`
  in **both** paths (D-10, item 2). A disabled node must still stamp it, or
  the trades it completes while the feature is off would read as
  pre-migration (`NULL`) in a later §10.7 pass.
- The `experienced` flag is monotone under a fixed threshold policy (D-7): the
  counterparty upsert keeps `experienced = MAX(experienced, excluded.experienced)`
  (§10.1), so a later success can upgrade 0→1 but nothing downgrades 1→0, and
  rows from past trades are never re-evaluated unless a new success lands — no
  retroactive upgrades. The one exception is an operator changing `N` or `D`,
  which recomputes the whole column at boot (§10.7); the success path itself
  never lowers a flag.
- `CompletedByAdmin` / admin settle reach `Success` through the same
  `do_payment → payment_success` path and are covered; the dispute flags
  (D-6) decide whether they count.

### 10.6 Pruning (`src/scheduler.rs`)

A job, `job_prune_payer_declarations`, every `expiration`-class interval
(reuse the 60 s cadence of `job_process_dev_fee_payment`). It is spawned
unconditionally: outside the `!is_cashu_enabled()` block in
`start_scheduler`, because declarations exist in both modes, and **not**
behind `is_payer_history_enabled()` (D-10, item 3). It runs:

```sql
DELETE FROM order_payer_declarations
 WHERE EXISTS (SELECT 1 FROM orders o
                WHERE o.id = order_payer_declarations.order_id
                  AND o.status IN (<TERMINAL_ORDER_STATUSES>))
```

The query must be correlated, and must **not** be written as
`order_id IN (SELECT id FROM orders WHERE status IN (...))`. `orders.status`
has no index, so SQLite plans the `IN` form as a `SCAN orders` on every
pass, whatever the size of the declarations table. Because this job also
runs on nodes that never enabled the feature, that would be a full scan of
`orders` every 60 s for nothing. The correlated form scans
`order_payer_declarations` (empty, or a handful of in-flight rows) and looks
up each order by its primary key.

`TERMINAL_ORDER_STATUSES` already exists at `TERMINAL_ORDER_STATUSES` in `src/db.rs`. While the
feature is on, Success rows are consumed in §10.5 before this job can see
them, so the job removes declarations from cancelled / expired /
admin-cancelled orders. While it is off, the hook never runs, so the job also
removes the declaration of an order that reached `Success`. That declaration
was made before the operator turned the feature off, and its trade does not
count (D-10). Range-order children are separate orders with separate
declarations; nothing special.

### 10.7 Threshold changes — full recomputation (**D-7**)

`experienced` is a snapshot, so a change to `N` or `D` invalidates every stored
snapshot at once. `mostrod` detects that at boot and rebuilds the column rather
than leaving old-policy and new-policy rows side by side. A change of node key
triggers it too: every history row is keyed by the node secret (`payer_key`,
D-2, and `counterparty_id`, D-7), so under a new secret no declaration can
reach the stored rows again, and the recompute **discards both history
tables** before re-evaluating. A buyer's history then starts over on that
node. The policy row records `node_key_id`, a
domain-separated hash of the node secret the last recompute ran under, for that
reason; the public key would not do, since `s` and `n - s` share it while
`counterparty_id` hashes the secret bytes.

Called once from startup (`src/main.rs`, right after `run_migrations`), only
when the feature is enabled:

```rust
if Settings::is_payer_history_enabled() {
    let (min_trades, min_days) = Settings::payer_history_experience_thresholds();
    let node_key_id = payer::node_key_id(&my_keys);   // hash of the secret, not its pubkey
    match db::load_experience_policy(&pool).await? {
        Some(p) if (p.min_trades, p.min_days) == (min_trades, min_days)
            && p.node_key_id.as_deref() == Some(node_key_id.as_str()) => {}   // unchanged: nothing to do
        Some(_) | None => {
            let outcome =
                db::recompute_experienced(&pool, &my_keys, min_trades, min_days, now).await?;
            tracing::info!(
                "payer_history: experience policy {min_trades}/{min_days} under the current node key; \
                 recomputed snapshots, {} row(s) changed",
                outcome.changed
            );
            // outcome.unresolved is logged at warn (count only), step 4 below.
        }
    }
}
```

`recompute_experienced` runs in a single transaction:

0. When the stored policy recorded a `node_key_id` other than the current
   one, delete every row of `payer_history_counterparties` and
   `payer_history`. Every seed records the key (`current_policy_generation`
   included), so a row with none predates that, proves nothing either way and
   keeps them.
1. `store_experience_policy` bumps `generation` and records the new `(N, D)`.
   Every row re-evaluated below is stamped with that new generation; the rows
   this pass cannot re-evaluate are stamped `-1` instead (step 4).
2. Build the `counterparty_id → master_seller_pubkey` map. The stored ids are
   keyed hashes (D-7) and cannot be inverted, so the map is built *forward*:
   scan the distinct `master_seller_pubkey` values in `orders` and hash each
   one with `counterparty_id(node_keys, …)`. The node key is stable and
   `orders` rows are never deleted, so on a normal node every stored id is
   covered.
3. For each `payer_history_counterparties` row, re-evaluate the D-7 predicate
   **at `last_success_at`** — the instant the snapshot belongs to — with
   `seller_experience(..., as_of = Some(last_success_at))` (§10.1) and the
   current-order exclusion dropped (the recorded trade is already in the past).
   `as_of` filters on the immutable `orders.success_at`, so the pass sees only
   the trades that had actually reached Success at that instant, not the ones
   that reached it later. Because a seller's qualifying history only grows,
   evaluating at the newest success with that triple reproduces exactly the
   `MAX()` the success path would have accumulated under the new thresholds.
   Write `experienced` **and** the new `policy_gen` for every row resolved this
   way — including the rows whose value did not change, so that "resolved" and
   "current generation" stay the same set.
4. A row whose `counterparty_id` is **not** in the map (an imported database;
   a rotated node key already discarded the rows in step 0) cannot be
   re-evaluated. It keeps its `experienced` value
   and is stamped `policy_gen = -1` (`UNRESOLVED_POLICY_GENERATION`), which
   keeps it out of every count taken under the new policy (§9): not in
   `experienced_counterparties`, and not in `distinct_counterparties` either,
   because a later trade with the same seller hashes to a new id under the new
   key and would otherwise count that seller twice. Its trades still count in
   `successful_trades`. The count a seller sees is therefore always evaluated
   under exactly the thresholds the info event advertises — an unresolvable
   row can only understate it.
   The pass logs the number of unresolvable rows at `warn` (never their
   contents), because on a healthy node that number is zero and anything else
   means the node key changed under a populated database.
5. Such a row is not repaired by later trades: under the new key the same
   seller hashes to a different `counterparty_id`, so its next success with
   this buyer and hash creates a new row, which counts normally, and the old
   row stays at `-1`. Only if the node returns to the old secret does a later
   recompute resolve it again. (A row that is merely *stale*, left at an old
   generation with its id still resolvable, is repaired by the next success
   with the same triple: the `bump_history` upsert overwrites both columns,
   §10.1.)

6. In the same transaction, every frozen payment-history snapshot
   (`order_payer_declarations.history_snapshot`, §10.4) is discarded: it holds
   an `experienced_counterparties` value taken under the previous policy. The
   next `payment-history` query of a still-open order re-takes it under the
   policy the info event now advertises.

Properties this gives:

- **Deterministic.** The result depends only on `orders`, the node key and
  `(N, D)` — not on the order in which successes happened to be recorded, not
  on the previous value of the flag, and not on when the operator restarted the
  daemon. Lowering thresholds upgrades stale `0`s; raising them downgrades `1`s
  that no longer qualify.
- **Atomic.** Generation, policy row and column are rewritten in one
  transaction, so a crash mid-recompute leaves the *old* generation recorded
  and the job runs again at the next boot. A partially-applied recompute is
  never observable, and there is no moment where the new `(N, D)` is advertised
  while the column still holds only old-policy values.
- **Consistent with the info event.** §8.3 advertises `(N, D)`; after this job
  every snapshot *counted* under those tags was evaluated under exactly the
  advertised pair. That is the invariant `policy_gen` buys: not that every row
  could be recomputed, but that no row which could not be recomputed is ever
  counted as if it had been.
- **Cheap and bounded.** It is one pass over the counterparty table plus one
  aggregate per distinct `(seller, buyer)` pair, on a table that grows by one
  row per successful trade, and it runs only when the operator edits the
  config. It is not scheduled, not exposed as an action, and never runs on the
  hot path.
- **Not a privacy change.** Only data the node already holds is read; no new
  column, no new counter and no new wire field.

The first boot after PH-1 finds no policy row and therefore recomputes once
(over an empty table), which also seeds `payer_history_policy`.

### 10.8 Cashu dispatch

`dispatch_cashu` in `src/app.rs` currently rejects every action outside its
allow-list. `DeclarePayer` and `PaymentHistory` are **not** added there in the
MVP (the Cashu release path does not exist yet); see §13.

---

## 11. Authorization and privacy analysis

### 11.1 Who can learn what

| Party | Learns | Never learns |
|---|---|---|
| Seller (via Mostro) | buyer's committed `payment_hash` for **this order**; aggregate counters for **this** (buyer, hash) pair — including how many of the buyer's past counterparties met the node's experience policy (D-7), as a bare count; whether the buyer is in full-privacy mode (already visible today through `Peer.reputation == None`) | buyer identity key, other trade keys, other order ids, which sellers were the counterparties, any single counterparty's qualification status, any hash other than the one the buyer chose to commit to this order |
| Buyer | nothing new about the seller | — |
| Solver, in a dispute | the plaintext payer details, when a party discloses the chat's conversation key: they travel over the peer chat, which is the dispute transcript | the hash's history, unless shown the `payment-history` message |
| Mostro node | `(master_buyer_pubkey, payer_key)` association + counters, where `payer_key` is keyed by the node secret (D-2); the raw `payment_hash` of open orders only; keyed counterparty hashes; per-counterparty qualification snapshots (derived from `orders`, which the node already holds) | plaintext payer details (D-2) |
| Public relays | nothing | everything in this feature |

### 11.2 Why there is no oracle

- The only query is `payment-history` and it takes **no parameters** beyond
  the order id. The `(user, hash)` pair is resolved server-side from the
  order. A seller cannot ask about a hash the buyer did not commit to this
  order, nor about a user who is not their counterparty in this order.
- Repeating the query only returns a fresher snapshot of the same buyer and
  hash (another success of that pair, or a restart with new thresholds, can
  change it); it leaks nothing about anyone else.
- The seller already possesses the plaintext (the buyer sent it); learning
  its hash is not new information.
- The seller cannot distinguish "buyer B used account X before" from "some
  user used account X before" — they only see counters for the buyer they are
  *currently* trading with, which is exactly gist §29.
- There is no `same_user(a, b)` primitive and none is introduced (gist §12).
- History rows are keyed by `payer_key` (D-2), so an exported DB cannot be
  brute-forced back to "this buyer pays from account X" without the node
  secret.
- Counterparty identities are keyed hashes (D-7) too. They protect less,
  since `orders` already holds the master pubkeys in the clear.
- The experienced count is computed from `orders` — data the node already
  holds — and is returned only as an aggregate, never per counterparty. The
  query takes no parameters, so a seller cannot turn it into an "is seller X
  experienced?" probe about a third party; they only ever learn how many of
  *this* buyer's past counterparties qualified.

### 11.3 Residual risks (accepted for the MVP)

| Risk | Mitigation / status |
|---|---|
| Node DB compromise. | History rows hold `payer_key`, which cannot be tested against candidate accounts without the node secret (D-2); only the raw hashes of currently open orders are exposed. A compromise of the node secret as well (same host, same backup) reopens the brute force: keep `settings.toml` / `MOSTRO_NSEC_PRIVKEY` out of database backups. History is inherently a node-side function; a node that wants less retention can purge (§18). |
| Node operator. | Holds the secret and can brute-force its own history. Accepted: the operator is already trusted with `orders`. |
| Buyer colludes with sellers to farm history. | Needs real successful trades with real sats, distinct counterparties and elapsed time (gist §32); tiers in §12 weight all four. Qualifying as an *experienced* counterparty additionally requires N prior successes with **other** buyers over D days (D-7), so a closed two-party Sybil ring no longer counts. |
| Victim happens to be a Mostro user with history on the same account. | Only a problem under hash-only history (§18); D-1 keys on the *buyer's* identity, so the victim's history is not attributed to the attacker. |
| Buyer declares a hash but sends different plaintext to the seller. | Seller's client recomputes and flags mismatch (D-3); treated like a sender mismatch — recommend dispute. |
| Buyer in full-privacy mode gets no history forever. | Deliberate (D-4). Sellers who care can prefer reputation-mode buyers; clients must word it as "unavailable", not "new". |

---

## 12. Client contract and UX guidance

Normative for clients that opt in (checked via the info-event tags, §8.3).

**Buyer side**
1. When the order is taken and `payer_history_enabled` is true, show a
   "payment sender" form for the method in use, explaining why (gist §21).
2. Canonicalise, hash (§7; order-bound in full-privacy mode, D-4), send
   `declare-payer`. Keep the plaintext locally. Wait for the `payer-declared`
   ack with the request's `request_id` and re-send if it does not arrive: on a
   node that does not require declarations, a `fiat-sent` that overtakes the
   declaration closes the window and the late declaration is refused.
3. Send the plaintext to the seller over the peer channel (chat or DM),
   telling the buyer that a solver reads it if the trade goes to dispute.
4. Send `fiat-sent` only after the ack of step 2. Before it, confirm: *"Did you send the payment from the account
   declared for this trade?"*
5. If `fiat-sent` answers `payer_not_declared`, go back to step 1.

**Seller side**
1. On `payer-declared`, store the hash for the order as provisional. On
   receiving the plaintext from the buyer, recompute; once fiat is reported
   sent, compare it with the hash `payment-history` echoes (query it if the
   push has not arrived) and show a hard warning if it differs.
2. On `payment-history` (push or reply), render two independent blocks:
   *Sender match* (manual confirmation) and *Payment-account history*.
3. In the history block, render `experienced_counterparties` alongside the raw
   counters, e.g. *"N of the buyer's past counterparties were already
   experienced on this node when they traded with them"*. Read the thresholds
   from the info-event tags (§8.3) — they are node policy (D-7), do not
   hard-code them.
4. Never auto-release; never auto-refuse. The release screen shows both blocks
   above `[Release]` / `[Dispute]` (gist §22).
5. The push is a separate message that can arrive late or not at all (a
   relay can drop it; Mostro skips it when it cannot build the history). If
   it has not arrived once fiat is reported sent, send the `payment-history`
   query, and show *"Buyer did not declare a payment sender"* as its own
   warning only when that query answers `not_found` while the order is still
   `fiat-sent`.
6. Operators must not set `require_declaration` while accepting payment
   methods that have no canonical form (cash, gift cards): a buyer paying that
   way could never report fiat as sent.

**Suggested tiers** (client policy, not protocol):

| Tier | Condition (all of) | Wording |
|---|---|---|
| 🟢 Established | `successful_trades ≥ 5`, `distinct_counterparties ≥ 3`, `experienced_counterparties ≥ 1`, `now - first_success_at ≥ 30 days` (i.e. `first_success_at ≤ now - 30 days`; the field is a Unix timestamp, so the comparison is on the *age*, not on the raw value) | "Established payment account" |
| 🟡 Limited | `successful_trades ≥ 1` and not Established | "Limited payment history" |
| 🔴 New | `successful_trades == 0` (`buyer_mode == reputation`) | "No previous successful trades with this account" |
| ⚪ Unavailable | `buyer_mode == full_privacy` | "History unavailable (buyer trades in full-privacy mode)" |

Requiring ≥ 1 experienced counterparty keeps a fresh Sybil cluster from
reaching *Established* by trading only with itself: at least one counterparty
must already have had real history with third parties at trade time (D-7).

Forbidden wording: "verified owner", "verified account", "trusted account"
(gist §33).

---

## 13. Cashu mode — cross-track obligation

The Cashu release track (`docs/cashu/03-track-b-release.md §5C`) makes a
scheduler watcher the **only** path to `Success`. When that lands it MUST call
`payer::success::record_payer_success` on its own `SettledHoldInvoice → Success`
CAS success branch, and `dispatch_cashu` MUST add `DeclarePayer | PaymentHistory`
to its routing once `FiatSent` is routed there. Until then the feature is
Lightning-only; `Settings` validation SHOULD warn (not fail) at boot when both
`[cashu].enabled` and `[payer_history].enabled` are set, and the Cashu info
event carries no payer-history tags (§8.3).

---

## 14. Test plan

All tests are in-file `#[cfg(test)]` modules using the existing scaffolding
(`create_test_pool`, `TestContextBuilder`, `queued_actions_for(order_id)` —
`fiat_sent_action` test scaffolding in `src/app/fiat_sent.rs`). Coverage target for the new module: ≥ 80 %.

**`mostro-core`**
- Round-trip serde for the three actions / two payloads / two reasons; exact
  wire strings (`declare-payer`, `payer_declaration`, `invalid_payment_hash`);
  `PaymentHistory` round-trips with `experienced_counterparties` (older
  clients simply ignore the unknown key — the struct has no
  `deny_unknown_fields`).
- `MessageKind::verify()` accepts / rejects the matrix in §6.4.

**`declare_payer_action`**
- feature off → `invalid_action`; unknown order → `not_found`.
- seller sends it → `invalid_pubkey`; non-party → `invalid_pubkey`.
- each status in §5.1 (allowed vs `not_allowed_by_status`).
- bad hash (wrong length, uppercase, non-hex) → `invalid_payment_hash`;
  wrong payload → `invalid_payload`.
- happy path: row upserted, `PayerDeclared` queued to buyer (with request_id)
  and seller (without); re-declaration overwrites and re-notifies.
- maker-buyer order with no seller yet: only the buyer ack is queued.

**`fiat_sent_action` integration**
- feature off: byte-identical behaviour (existing tests unchanged).
- feature on, no declaration, `require_declaration=false`: no push, order
  moves to `FiatSent`.
- `require_declaration=true`, no declaration → `payer_not_declared`, status
  unchanged.
- with declaration: `FiatSentOk`×2 **and** one `PaymentHistory` to the seller
  with zero counters; with seeded history rows the counters are returned.
- full-privacy buyer: push has `buyer_mode = full_privacy`, zero counters.

**`payment_history_action`**
- buyer queries → `invalid_peer`; wrong statuses → `not_allowed_by_status`;
  no declaration → `not_found`; happy path echoes `request_id`.

**`record_payer_success`**
- increments `successful_trades`, sets first/last, inserts counterparty;
  second call is a no-op (row consumed).
- same buyer+hash, two different sellers → `distinct_counterparties == 2`;
  same seller twice → `1`.
- `buyer_dispute = 1` → declaration consumed, no history row.
- full-privacy buyer → declaration consumed, no history row.
- `counterparty_id` is deterministic for a key and differs across keys.
- seller below the thresholds → counterparty row stored with `experienced = 0`
  and `experienced_counterparties` reads 0; a seller with ≥ N qualifying
  trades whose first qualifying trade is ≥ D days old → `experienced = 1`.
- the trade being recorded never counts: a seller whose N-th qualifying trade
  is the current one does NOT qualify (D-7).
- buyer-relative exclusion: a seller whose prior successes were all with this
  same buyer identity does NOT qualify, however many there were (D-7).
- disputed past trades count neither toward N nor toward D.
- upgrade path: a first success stores `experienced = 0`; once the seller has
  crossed the thresholds with other buyers, a later success with the same
  (buyer, hash, counterparty) triple flips the stored flag to 1, and the
  `MAX()` upsert never flips it back.
- no retroactivity: the seller crossing the thresholds *after* a trade leaves
  previously stored rows at `experienced = 0` until another success lands.

**`recompute_experienced`** (§10.7)
- unchanged `(N, D)` between boots → the job does not run and no row is
  touched.
- lowering `N` (or `D`) upgrades rows stored as `experienced = 0` that now
  qualify; raising it downgrades rows stored as `1` that no longer do — the
  1→0 direction is the one the success path can never produce.
- re-evaluation happens at each row's `last_success_at`, not at "now": a
  seller who qualified only *after* the last recorded success stays at `0`.
- the recompute is idempotent — running it twice with the same `(N, D)`
  changes nothing the second time — and independent of insertion order.
- `payer_history_policy` is written in the same transaction: an injected
  failure mid-recompute leaves both the old policy row and the old column
  values, so the next boot retries.
- no history row stores the declared `payment_hash`; the same declaration
  finds its row again under the same node secret, and nothing under another.
- a recompute under a node secret other than the stored `node_key_id`
  discards both history tables.
- a `counterparty_id` with no matching `master_seller_pubkey` in `orders`
  (simulated imported database) keeps its `experienced` value, is stamped
  `policy_gen = -1` (`UNRESOLVED_POLICY_GENERATION`), is logged, and is not
  zeroed.
- such an unresolved row is counted in **neither** `distinct_counterparties`
  nor `experienced_counterparties`, including the case where its stored value
  is `1`: `load_history` must never mix a value evaluated under the old
  thresholds into a count advertised under the new ones, and a later trade
  with the same seller under the new key must not count that seller twice.
  Its trades still count in `successful_trades`.
- a later success with the same seller under the new key creates a new
  counterparty row that counts once, while the `-1` row stays excluded.
- `as_of` correctness: a seller trade that reached `Success` **after** the
  snapshot's `last_success_at` does not count toward that snapshot, even though
  its current `status` is `'success'` — the recomputed flag must not depend on
  when the recompute ran. An order with `success_at IS NULL` (pre-migration)
  does count.
- first boot on an empty database seeds the policy row without error.
- feature disabled → the job never runs, even with a different `(N, D)` in the
  config.

**`payment_success` wiring** (extend `src/app/release.rs` tests with the
`PayoutStatusLookup` stub pattern, `payment_success` tests in `src/app/release.rs`)
- history recorded in the same transaction as the CAS-success branch only; the
  "already finalised" branch records nothing.
- fail-open: with the history write forced to fail, before or after its first
  row, the order still reaches `Success`, is published and notified, and no
  history row is kept; the restored declaration is pruned.
- the happy path publishes exactly one `Success` revision, after the commit,
  and the existing `payment_success` tests pass unmodified.
- the `build_order_event` / `publish_order_event` split leaves every other
  call site byte-identical: the existing `update_order_event` tests
  (`src/util.rs`) pass unmodified.
- the CAS stamps `success_at` exactly once: the committed branch sets it, the
  "already finalised" branch leaves the existing value untouched, and a second
  `payment_success` on the same order does not move it.
- post-commit boundary: with `publish_order_event` forced to fail (or skipped
  entirely, simulating a panic in the window), the order is queued in
  `PENDING_ORDERBOOK_REPUBLISH` because the entry is armed **before** the
  commit, and `reconcile_orderbook_once` republishes the `Success` revision on
  its next pass.
- the restart case is explicitly **not** covered and must not be asserted as
  working: it needs the durable outbox of open question 5.

**Scheduler**
- prune deletes declarations of cancelled/expired orders and leaves active
  ones.
- prune runs with the feature disabled: a declaration whose order reached
  `Success` while the flag was off is deleted, and no history row is
  written for it.
- `EXPLAIN QUERY PLAN` for the prune `DELETE` does not contain
  `SCAN orders`. This guards against rewriting it into the uncorrelated `IN`
  form (§10.6).

**Disabled mode** (D-10)
- on a fresh database with `[payer_history]` absent, `payment_success` still
  stamps `orders.success_at` and leaves all four payer tables empty (DB
  asserted).
- with the feature off, `payment_success` publishes the `Success` revision
  before the guarded `UPDATE`, as on `main`. With it on, it publishes after
  the commit (§10.5).
- `require_declaration = true` with `enabled = false` does not gate
  `fiat-sent`.
- off after on: history rows written while the feature was on are still
  present, untouched, after a success with the flag off; `payment-history`
  answers `invalid_action`.
- on → off → on: a success after re-enabling increments the kept row
  (`successful_trades` goes from the pre-disable value to that value + 1);
  the success completed while the flag was off is not counted.

**Info event**
- tags absent when disabled and present only when enabled (`src/nip33.rs` tests next to
  `bond_policy_tags`), including the two threshold tags.

**`PayerHistorySettings` defaults** (§8.2)
- `PayerHistorySettings::default()` and deserialising an empty/absent
  `[payer_history]` section both yield `experienced_min_trades = 5` and
  `experienced_min_days = 30` — the manual `Default` impl exists precisely
  because `#[derive(Default)]` would give `0`/`0`, i.e. "everyone is
  experienced".

---

## 15. PR breakdown (atomic, backwards-compatible)

| ID | Repo | Scope | Depends on |
|---|---|---|---|
| **PH-0** | `mostro-core` | §6: actions, payloads, reasons, `verify()` arms, serde tests. Release. | — |
| **PH-1** | `mostrod` | Bump `mostro-core`; config section + helpers (§8.1–8.2); migration (four tables + `orders.success_at`) + `src/app/payer/db.rs` with unit tests (§9, §10.1). Nothing wired. | PH-0 |
| **PH-2** | `mostrod` | `declare_payer_action` + dispatch arm + tests (§10.2). | PH-1 |
| **PH-3** | `mostrod` | `fiat_sent` gate + push, `payment_history_action` + dispatch arm, `build_for_order` (§10.3–10.4). | PH-2 |
| **PH-4** | `mostrod` | `build_order_event` / `publish_order_event` split in `src/util.rs` (no behaviour change), `record_payer_success` + commit-then-publish `payment_success` wiring when enabled (today's path kept when disabled, plus the `success_at` bind) + prune job (§10.5–10.6). | PH-1 (parallel with PH-2/3) |
| **PH-5** | `mostrod` | Info-event tags (§8.3), threshold-change recomputation at boot (§10.7), `docs/README.md` link, `ORDERS_AND_ACTIONS.md` row, Cashu boot warning (§13). | PH-1 |
| **PH-6** | `protocol` | New chapter `payer_declaration.md` (§6.5 examples, §7 canonicalisation registry with AR/EU/BR/… entries), `SUMMARY.md`, `message_suggestions_for_actions.md` reasons, `other_events.md` info tags. | PH-0 |

Critical path: PH-0 → PH-1 → PH-2 → PH-3. PH-4, PH-5 and PH-6 run in parallel
after PH-1 / PH-0. Each `mostrod` PR must keep the existing suite green
**unmodified** (tests may be added, not changed).

---

## 16. Definition of Done

- [ ] With `[payer_history]` absent, `cargo test` passes with no test edited,
      and `declare-payer` / `payment-history` answer `invalid_action`.
- [ ] With `[payer_history]` absent, a full trade against a test node with a
      fresh database shows the same client-visible messages, kind-38383 /
      38385 tags and publish-then-update ordering as `main`. Afterwards the
      four payer tables are empty and the order's `success_at` is set
      (D-10).
- [ ] Turning the feature off after a successful trade keeps that buyer's
      history rows unchanged. Turning it back on, the next success
      increments the same row (D-10).
- [ ] With the feature on, the §5 flow works end-to-end against a test node:
      buyer declares, seller receives `payer-declared` and a `payment-history`
      push at `fiat-sent`, a second successful trade from the same account
      shows `successful_trades = 1`, `distinct_counterparties = 1`,
      `experienced_counterparties = 0` (the seller is below the thresholds).
- [ ] Seeding the seller with ≥ `experienced_min_trades` undisputed successes
      against *other* buyers, the oldest ≥ `experienced_min_days` days old,
      makes the next success report `experienced_counterparties = 1`; a seller
      whose prior successes were all with this same buyer stays at 0 (D-7),
      and a seller who crosses the thresholds only *after* the trade stays at
      0 until another success is recorded.
- [ ] Editing `experienced_min_trades` / `experienced_min_days` and restarting
      re-evaluates **every** stored snapshot under the new pair (§10.7): rows
      go 0→1 when the thresholds are lowered and 1→0 when they are raised, the
      log line reports the number of rows changed, `payer_history_policy`
      matches the config, and a second restart with the same values is a
      no-op.
- [ ] After a node secret change, the first boot with the feature on discards
      the payer history and logs it.
- [ ] After a threshold change on a database holding a snapshot whose
      `counterparty_id` no longer resolves (imported database), that row keeps
      its value, is stamped `policy_gen = -1`, is reported in the `warn` line,
      and is excluded from both `experienced_counterparties` and
      `distinct_counterparties`.
- [ ] A full-privacy buyer yields `buyer_mode = full_privacy` and writes no
      history rows (DB asserted).
- [ ] With the payer-history write forced to fail, no `Success` revision
      reaches the relays and no `PurchaseCompleted` / `Rate` message is
      enqueued: the order stays `SettledHoldInvoice` and is retried (§10.5).
- [ ] No new field appears on kinds 38383 / 38384; 38385 gains the §8.3
      tags only when `[payer_history].enabled = true` (`nip33` tests).
- [ ] `grep -rn "payment_hash" src/app/payer` shows no `tracing::` call that
      logs a hash at `info` or above.
- [ ] `cargo clippy --all-targets --all-features` clean; `cargo fmt` clean.
- [ ] Protocol book chapter merged and linked from `docs/README.md`.

---

## 17. Open questions (decide in review, not in code)

1. **D-6 scope.** Should a dispute resolved *in the buyer's favour* by a solver
   count as success? Current answer: no (conservative). Alternative: count it
   but not its counterparty.
2. **Post-success query.** §10.4 returns `not_found` after `Success`. If
   client authors need the "as seen at release time" snapshot for restored
   sessions, keep the declaration row until prune instead of consuming it,
   and use `payer_history.last_success_at < order.taken_at` — more state, more
   edge cases. Default: keep the simple rule.
3. **`require_declaration` granularity.** Global only in the MVP. Per-order
   (a maker flag on the 38383 event) would let sellers opt in individually
   but needs a new public tag; defer.
4. **Recomputation trigger.** §10.7 runs at boot, on detecting a changed
   `(N, D)`. An operator who edits `settings.toml` without restarting keeps
   serving old-policy snapshots under newly advertised tags until the next
   restart. Options: hook it to the existing config-reload path, or add an
   admin action. Default for the MVP: boot only, documented in
   `settings.tpl.toml`.
5. **Durable outbox for post-commit side effects.** `PENDING_ORDERBOOK_REPUBLISH`
   and `MESSAGE_QUEUES` (`src/util.rs`) are both process-local, so a daemon
   restart between a committed transition and its publish/enqueue loses them —
   a pre-existing, daemon-wide property that §10.5 documents rather than fixes.
   The fix is to persist the orderbook event and the outgoing messages in the
   transaction that commits the transition and drain them idempotently from a
   scheduler job, keyed by order id so redelivery is a no-op, with
   failure-injection coverage at each boundary. It belongs in its own PR
   because it touches every publisher and every `enqueue_order_msg` call site;
   this feature must not be the vehicle for it. Until then, clients re-read
   order state on reconnect, as they already must.

---

## 18. Future extensions (explicitly out of scope)

- **Hash-only history for full-privacy buyers** (`any user × hash`). Gives
  full-privacy buyers *some* signal but attributes the victim's own Mostro
  history to an attacker who targets a Mostro user; needs a separate risk
  analysis and a distinct `buyer_mode` value.
- **Admin RPC** to purge history for a `user_pubkey` / a `payment_hash`
  (retention policy, GDPR-style requests).
- **Economic weighting** (sats volume, age decay) and rotation warnings
  ("this buyer has used N distinct accounts in the last 30 days").
- **Cross-instance attestations** — must not introduce a global reusable
  identifier (gist §37).
- **Method-specific canonicalisation registry** as versioned data in the
  protocol repo so clients can update rules without a release.
- **Seller-side declaration** (symmetric protection for buyers against
  "pay to a third-party account" scams) — same tables, role-swapped.

---

## 19. Summary

The mechanism combines **sender verification** (done by the seller, assisted by
a hash forwarded through Mostro) with **payment-identity continuity** (four
aggregate counters computed by Mostro from successful trades only, one of them
a buyer-relative "was this counterparty already experienced?" snapshot — D-7).
On this codebase it maps to: three additive `mostro-core` variants, one
migration with four private tables and one nullable `orders.success_at`
stamp, one new handler module, a short hook on
the single `Success` CAS, a prune job, four info-event tags and one protocol
chapter. All of it sits behind a flag that is off by default. When the flag
is off, nothing the feature adds can be seen by users or relays. The only
things still running are the schema, the `success_at` stamp and the prune
job (D-10). A triangulation attacker can still make
the sender match; they cannot cheaply make `successful_trades = 47,
distinct_counterparties = 29, experienced_counterparties = 11,
first_success_at = nine months ago`.
