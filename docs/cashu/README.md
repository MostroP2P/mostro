# Cashu Escrow — Specification Series

This directory holds the **working specification** for adding the optional
Cashu (NUT-11 P2PK 2-of-3 multisig) escrow mode to `mostrod`. It supersedes the
single high-level document [`../CASHU_ESCROW_ARCHITECTURE.md`](../CASHU_ESCROW_ARCHITECTURE.md),
which remains the canonical *architecture & motivation* reference. The documents
here are the *engineering plan*: how we land the feature on `main` in small,
safe, independently-mergeable pull requests.

## Why a re-plan

The first Cashu attempt was developed on `feat/cashu-mostro-core-0.12` against an
older `mostro-core`. `main` has since moved to `mostro-core 0.17.5` (with a
coordinated **`mostro-core ≥ 0.18.0`** release planned for the remaining
protocol contracts — Decision 5, tracked in `MostroP2P/mostro#1176`), which
already ships the baseline Cashu protocol surface (actions, payloads, order
fields, errors). Re-landing the daemon work cleanly on top of `main` — rather
than force-merging the old branch — keeps `mostrod` untouched while the feature
is off and lets several developers work in parallel.

## The prime directive

> Every PR in this series must merge to `main` **without changing existing
> behaviour while Cashu is disabled**, and `main` must stay shippable after each
> merge. Cashu is **opt-in and defaults to off**. The Lightning hold-invoice flow
> is never modified in a behaviour-changing way.

## Documents

The overarching roadmap and six proposed design decisions (Decisions 1–6) are
tracked publicly in **`MostroP2P/mostro#1176`**. The decisions are
recommendations **pending maintainer approval** in that issue, not closed
decisions: these specifications follow them provisionally and will be revised
if a proposal is rejected or amended.

| # | Document | Scope | Status |
|---|----------|-------|--------|
| 00 | [`../CASHU_ESCROW_ARCHITECTURE.md`](../CASHU_ESCROW_ARCHITECTURE.md) | Architecture, motivation, crypto model, trust model | Reference (aligned with `#1176`) |
| 01 | [`01-fundamentals.md`](./01-fundamentals.md) | **Foundation milestone** (`CF-0`–`CF-5`) + `#1111` entry gate (Decision `2B`) | **Merged (`#795`–`#799`, `#828`)** |
| 02 | [`02-track-a-lock.md`](./02-track-a-lock.md) | Escrow lock / setup (`AddCashuEscrow`), `1A + F1` fee token, Decision 4 & 5 | **In progress (`TA-1`/`TA-2` merged; `#831`/`#832` open)** |
| 03 | [`03-track-b-release.md`](./03-track-b-release.md) | Release happy path (`cashu_escrow_locktime`, `FiatSent` guard, `Release`, watcher) | **Spec aligned (`#1176`)** |
| 04 | [`04-track-c-coop-cancel.md`](./04-track-c-coop-cancel.md) | Cooperative cancel + single-path `F1` fee refund + unfunded-take timeout (`TC-2`) | **Spec aligned (`#1176`)** |
| 05 | [`05-track-d-dispute.md`](./05-track-d-dispute.md) | Dispute resolution (`P_M` signs), Decision `3A`, Decision 6 locktime guardian & post-`locktime` closure | **Spec aligned (`#1176`)** |
| 06 | [`06-revenue-store.md`](./06-revenue-store.md) | Revenue store & dev fee (`F1 + D1`): lazy per-mint CDK wallet, independent NUT-13 seed, NUT-05 Melt, Admin RPC | **Spec aligned (`#1176`)** |

The **fundamentals** document (01) covers the shared scaffolding that is now
merged on `main`. The feature tracks (02–05) and revenue store (06) specify the
remaining work required before lifting the `#1111` entry gate (Decision `2B`).

## How to read this

1. Read [`01-fundamentals.md`](./01-fundamentals.md) for the foundation
   contracts, action-ownership matrix, and the Decision `2B` gate criteria.
2. Check **`MostroP2P/mostro#1176`** for the current wave ordering and active
   PRs.
3. Read the relevant track specification (`02`–`06`) before opening a PR; each
   PR has an explicit **Definition of Done** and **backwards-compatibility
   guarantee** — both are merge gates.
