# Fedimint escrow

Design documents for a Fedimint escrow mode in `mostrod`, where the escrow of a trade is held in a Fedimint federation using the [Fedimint escrow module](https://github.com/fedimint/fedimint-escrow). Mostro acts only as a coordinator and arbiter: it never holds ecash and never submits a transaction that moves funds.

The feature is opt-in (`[fedimint].enabled`, off by default) and a node runs in exactly one escrow mode at a time.

## Status

Draft. Nothing here is implemented yet. The module will be released along with Fedimint v0.14.0 and the design depends on a reader service, listed in [`00-architecture.md`](./00-architecture.md#module-changes-this-design-depends-on). 

## Documents

| Document | What it covers | Status |
|---|---|---|
| [`00-architecture.md`](./00-architecture.md) | The model, the trust assumptions, the safety rules and the trade lifecycle | Draft |
| [`01-fundamentals.md`](./01-fundamentals.md) | The foundation milestone: five small PRs that put the shared scaffolding in place without changing today's behavior | Draft |
| `02-track-a-lock.md` | Order creation, take and escrow lock | Planned |
| `03-track-b-release.md` | Fiat sent, release and the contract watcher | Planned |
| `04-track-c-cancel.md` | Cooperative cancel and the unfunded-take timeout | Planned |
| `05-track-d-dispute.md` | Dispute, rulings, claims and the fallback | Planned |
| `06-fee-track.md` | The platform fee | Planned |

Read `00` first. `01` assumes it, and every track assumes both.
