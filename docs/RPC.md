# Mostro RPC Interface

This document describes the RPC interface for direct admin communication with Mostro daemon.

## Overview

The RPC interface provides a direct communication method for admin operations, complementing the existing Nostr-based communication. This is particularly useful for:

- Local development and debugging
- Admin applications that need low-latency access
- Systems like Start9 or Umbrel that prefer direct communication

## Configuration

Add the following section to your `settings.toml` (keys are required; fields have Rust Default implementations but must be present):

```toml
[rpc]
# Enable RPC server for direct admin communication (required key; default=false)
enabled = true
# RPC server listen address (required key; default="127.0.0.1")
listen_address = "127.0.0.1"
# RPC server port (required key; default=50051)
port = 50051
```

## Available Admin Operations

The RPC interface supports the following admin operations:

### 1. Cancel Order

Cancel an order as an admin. Two cases are accepted:

- An order in `dispute`: the assigned solver's resolution. The escrow hold
  invoice is cancelled (funds return to the seller), the dispute is closed as
  `seller-refunded`, both parties are notified, and the optional
  `BondResolution` is applied. A hold invoice LND already canceled (CLTV
  expiry refunded the seller) or does not know (the daemon now runs against a
  different node, `[lightning].allow_node_change = true`) is treated as done,
  so stale disputes can still be closed; only a transient LND failure aborts
  the cancel. In the different-node case the seller's HTLC is still held by
  the old node and is refunded there when it expires, not by this call; the
  daemon logs a warning saying so. Bond releases tolerate the unknown invoice
  the same way, but a `slash_*` (a settle) cannot be executed on a different
  node: the bond stays `locked`, is counted by `GetMaintenanceStatus`
  (`open_bonds`) and has to be marked `failed` by hand.
- An order still pre-trade — `pending`, or `waiting-taker-bond` while a
  taker is mid-bond — with no escrow: an **operator** cancel.
  The row flips to `canceled-by-admin`, the maker and any bonded prospective
  taker receive `AdminCanceled`, taker bonds are released and the maker bond
  is resolved at range close (released, or settled once if a slice was
  slashed). Only the daemon key is allowed — i.e. this RPC; a solver sending
  `AdminCancel` over Nostr for a pending order is refused with
  `NotAuthorized`. Use it to drain open range-order maker bonds ahead of a
  Lightning node migration instead of waiting for `max_expiration_days`
  (see `docs/MAINTENANCE_MODE_LN_MIGRATION.md` §5). A take that commits
  concurrently wins: the cancel then fails with `NotAllowedByStatus` and the
  order continues.

Any other status is refused with `NotAllowedByStatus`.

**Request:**

- `order_id`: UUID of the order to cancel
- `request_id`: Optional request identifier
- `pretrade_only`: Optional. When `true` the daemon refuses any order that is
  not still `pending` / `waiting-taker-bond` (`success = false` with the
  order's status in `error_message`) instead of falling through to the
  dispute-resolution cancel. Operator tooling that means "cancel this pending
  order" — `mostro-cli admcancelpending` — sets it, so a mistyped id is
  refused instead of closing a dispute. Unknown fields are dropped on the
  wire (proto3), so a daemon older than this field silently ignores it.

**Response:**

- `success`: Boolean indicating operation success
- `error_message`: Optional error message if operation failed

### 2. Settle Order

Settle a disputed order as an admin.

**Request:**

- `order_id`: UUID of the order to settle
- `request_id`: Optional request identifier

**Response:**

- `success`: Boolean indicating operation success
- `error_message`: Optional error message if operation failed

### 3. Add Solver

Add a new dispute solver.

**Request:**

- `solver_pubkey`: Public key of the solver to add (in bech32 format)
- `request_id`: Optional request identifier

**Response:**

- `success`: Boolean indicating operation success
- `error_message`: Optional error message if operation failed

### 4. Take Dispute

Take a dispute for resolution.

**Request:**

- `dispute_id`: UUID of the dispute to take
- `request_id`: Optional request identifier

**Response:**

- `success`: Boolean indicating operation success
- `error_message`: Optional error message if operation failed

### 5. Validate Database Password

Kept for backward compatibility with older clients. The SQLite database is **not** encrypted and this RPC does **not** validate any password; it always succeeds.

**Request:**

- `password`: Ignored (kept in the protobuf for compatibility only)

**Response:**

- `success`: Always `true`
- `error_message`: Always `None`

### 6. Get Version

Retrieve the Mostro daemon version.

**Request:**

- No parameters required

**Response:**

- `version`: String containing the daemon version (from CARGO_PKG_VERSION)

### 7. Set Maintenance Mode

Enable or disable maintenance ("drain") mode. While enabled the daemon answers `new-order`, `take-buy` and `take-sell` with `cant-do` reason `maintenance_mode` and persists nothing for them; every action on an existing order, every admin action and every scheduler job keeps working so open escrow can finish on the current Lightning node. The flag is stored in the `daemon_state` table and survives restarts. See `docs/MAINTENANCE_MODE_LN_MIGRATION.md`.

**Loopback only.** This mutating call is refused with `PERMISSION_DENIED` unless the peer address is a loopback address (`127.0.0.0/8` or `::1`). Requests without peer information are refused with `INTERNAL`. A forwarder (SSH tunnel, sidecar, reverse proxy) shows up as a loopback peer, so if the port is reachable through one, configure `[rpc].auth_token` (see [Authentication](#authentication)).

**Request:**

- `enabled`: `true` to enter maintenance mode, `false` to leave it
- `reason`: Optional free text stored with the flag (shown by `GetMaintenanceStatus`, never published)
- `request_id`: Optional request identifier for tracking

**Response:**

- `success`: Boolean indicating whether the flag was persisted and applied
- `error_message`: Error details if the write failed

### 8. Get Maintenance Status

The maintenance flag plus the counters of what is still bound to the connected Lightning node. Poll it while draining: once `drained` is `true` the daemon can be stopped and pointed at a different node.

**Request:**

- `request_id`: Optional request identifier for tracking

**Response:**

- `enabled`: Current maintenance flag
- `reason`: The text given on the last enable, if any
- `since`: Unix seconds of the last enable; absent while disabled
- `counters`:
  - `escrowed_orders`: orders with a hold invoice in a non-terminal status
  - `inflight_payouts`: buyer payouts in flight (`settled-hold-invoice` with a payout hash)
  - `inflight_dev_fees`: dev-fee payouts claimed or in flight (marker set, not yet paid); a merely unpaid dev fee is not node-bound and is not counted
  - `open_bonds`: bond hold invoices still open (`requested` / `locked`)
  - `pending_bond_payouts`: bonds waiting for, or in the middle of, their payout
  - `pending_orders`: informational — pending orders hold no escrow and do not block a switch
- `drained`: `true` when every counter except `pending_orders` is zero
- `ln_node_pubkey`: identity pubkey of the connected Lightning node (empty if unknown)
- `stored_ln_node_pubkey`: pubkey persisted by the boot node-identity guard, once that ships

### 9. Revoke Reputation Imports

Reverse the reputation imports made with an issuer key after that key was compromised (see [REPUTATION_PORTABILITY.md](REPUTATION_PORTABILITY.md), "Revoking an issuer key"). Remove the key from `[reputation_import]` and restart with the updated settings first, so no new import is accepted with it, then call this. The RPC warns when the key is still trusted by the running daemon; it does not remove it from the trust list, and keeping it trusted permits users to import with it again.

Each import made with the key is reversed exactly — its ratings and its share of the average come off, the shown date goes back to the earliest of the native date and the remaining imports — and its row is deleted, so the user can import again with an attestation from the issuer's new key. Native ratings received in the meantime are kept. Imports signed by the issuer's other keys are untouched. Concurrent calls claim each receipt by deleting it before updating the user in the same transaction, so they neither reverse nor count it twice. Transactions are per import, not across the entire RPC batch.

Every reversal is logged. Updated kind 38384 rating events are queued for the revoked receipt's trade key and the trade keys recorded on the identity's remaining imports, since their displayed aggregates also changed. Publication uses strictly increasing timestamps per node author and trade key. Delivery occurs on the next `user_rates_sent_interval_seconds` tick (default: 3600 seconds), is best effort, and is lost if the daemon restarts before sending. Trade-key aliases not recorded in these receipts are not enumerated.

The affected maker's orders in `pending` or `waiting-taker-bond` are queued for the existing orderbook reconciler, so their kind 38383 `rating` tags are refreshed too. It reloads current order state before publishing; active trades and other makers' orders are not queued by this RPC. The reconciler runs every 60 seconds and waits for 120 seconds without an order publication before sending. Relay failures use its existing retry limit; its queue is also in memory. A successful RPC response confirms the database reversals, not relay delivery.

The selection is by key and by **this node's import time**, never by the attestation's `created_at`, which whoever holds the key chooses: an attestation backdated to before the cutoff but imported after it is still revoked.

**Loopback only**, like `SetMaintenanceMode`. When `[rpc].auth_token` is configured, the bearer token is required as well; without it, only the loopback restriction applies.

**Request:**

- `issuer_key`: The compromised key, npub or hex
- `imported_after`: Optional Unix time; only imports this node recorded at or after it. Absent: every import made with the key. Use the earliest moment the key may have leaked
- `reason`: Optional free text for the log
- `request_id`: Optional request identifier for tracking

**Response:**

- `success`: Whether the revocation ran
- `error_message`: Error details, e.g. a key that does not parse
- `revoked`: How many imports were reversed

### 10. Rebind Reputation Export

Move the identity an account's reputation export is bound to (see [REPUTATION_PORTABILITY.md](REPUTATION_PORTABILITY.md), "Rebinding"). A user moves it themselves with a rebind authorisation signed by the bound identity; this is for one who lost that identity and cannot sign. The move is a compare-and-set on the current binding, and it is logged with both identities and the reason.

A rebind revokes nothing already issued: attestations the old identity holds stay valid until they expire, and what it imported elsewhere stays there.

**Loopback only**, like `SetMaintenanceMode`.

**Request:**

- `identity`: The account, the identity whose reputation this node exports, npub or hex
- `new_identity`: The identity to bind it to, npub or hex
- `reason`: Why; required
- `request_id`: Optional request identifier for tracking

**Response:**

- `success`: Whether the binding moved
- `error_message`: Error details, e.g. an unknown account or a binding that changed meanwhile
- `previous_identity`: The identity it was bound to before, if any

## Protocol Details

The RPC interface uses gRPC with Protocol Buffers. The service definition is:

```protobuf
service AdminService {
  rpc CancelOrder(CancelOrderRequest) returns (CancelOrderResponse);
  rpc SettleOrder(SettleOrderRequest) returns (SettleOrderResponse);
  rpc AddSolver(AddSolverRequest) returns (AddSolverResponse);
  rpc TakeDispute(TakeDisputeRequest) returns (TakeDisputeResponse);
  rpc ValidateDbPassword(ValidateDbPasswordRequest) returns (ValidateDbPasswordResponse);
  rpc GetVersion(GetVersionRequest) returns (GetVersionResponse);
  rpc SetMaintenanceMode(SetMaintenanceModeRequest) returns (SetMaintenanceModeResponse);
  rpc RevokeReputationImports(RevokeReputationImportsRequest) returns (RevokeReputationImportsResponse);
  rpc RebindReputationExport(RebindReputationExportRequest) returns (RebindReputationExportResponse);
  rpc GetMaintenanceStatus(GetMaintenanceStatusRequest) returns (GetMaintenanceStatusResponse);
}
```

With [`grpcurl`](https://github.com/fullstorydev/grpcurl):

```bash
grpcurl -plaintext -import-path proto -proto admin.proto \
  -d '{"enabled": true, "reason": "LN node migration"}' \
  127.0.0.1:50051 mostro.admin.v1.AdminService/SetMaintenanceMode

grpcurl -plaintext -import-path proto -proto admin.proto \
  127.0.0.1:50051 mostro.admin.v1.AdminService/GetMaintenanceStatus

# Operator cancel of a pending order (add -H only when auth_token is set)
grpcurl -plaintext -import-path proto -proto admin.proto \
  -H 'authorization: Bearer <token>' \
  -d '{"order_id": "<uuid>"}' \
  127.0.0.1:50051 mostro.admin.v1.AdminService/CancelOrder
```

`mostro-cli admcancel` is **not** this RPC: it sends `AdminCancel` over Nostr
signed with `ADMIN_NSEC`, so it reaches the pending-order path only when that
key is the daemon's own.

## Client Implementation Example

Here's an example of how to create a gRPC client for the Mostro admin RPC:

```rust
use tonic::transport::Channel;
use mostro::rpc::admin::{admin_service_client::AdminServiceClient, CancelOrderRequest};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let channel = Channel::from_static("http://127.0.0.1:50051")
        .connect()
        .await?;
    
    let mut client = AdminServiceClient::new(channel);
    
    let request = tonic::Request::new(CancelOrderRequest {
        order_id: "550e8400-e29b-41d4-a716-446655440000".to_string(),
        request_id: Some("12345".to_string()),
        pretrade_only: None,
    });
    
    let response = client.cancel_order(request).await?;
    
    if response.get_ref().success {
        println!("Order cancelled successfully");
    } else {
        println!("Failed to cancel order: {:?}", response.get_ref().error_message);
    }
    
    Ok(())
}
```

## Authentication

Optional. Set a shared secret in `settings.toml`:

```toml
[rpc]
auth_token = "a-long-random-string"
```

When set, every mutating RPC (`CancelOrder`, `SettleOrder`, `AddSolver`, `TakeDispute`, `SetMaintenanceMode`, `RevokeReputationImports`, `RebindReputationExport`) must carry the gRPC metadata header `authorization: Bearer <token>`; a missing or wrong token is refused with `PERMISSION_DENIED` before anything is read or written. The comparison is constant-time. Read-only calls (`GetVersion`, `GetMaintenanceStatus`, `ValidateDbPassword`) are not affected. When unset, the bind address is the only protection, so it must be a loopback address: with `enabled = true`, a non-loopback `listen_address` and no `auth_token` (or an empty one), `mostrod` refuses to start.

```bash
grpcurl -plaintext -import-path proto -proto admin.proto \
  -H 'authorization: Bearer a-long-random-string' \
  -d '{"enabled": true}' \
  127.0.0.1:50051 mostro.admin.v1.AdminService/SetMaintenanceMode
```

## Security Considerations

- The RPC server listens on localhost by default for security
- Set `[rpc].auth_token` whenever the port is reachable through anything other than the local machine (tunnel, sidecar, non-loopback bind); the peer address alone is not authorization. A non-loopback bind without a token is refused at startup, but a tunnel or sidecar in front of a loopback bind cannot be detected
- `SetMaintenanceMode`, `RevokeReputationImports` and `RebindReputationExport` additionally refuse non-loopback peers
- The RPC interface provides the same admin capabilities as Nostr-based commands
- Only enable the RPC server in trusted environments

## Debugging

When RPC is enabled, you'll see log messages like:

```text
INFO mostro::rpc::server: Starting RPC server on 127.0.0.1:50051
INFO mostro::rpc::server: RPC server started successfully
```

Admin operations will be logged:

```text
INFO mostro::rpc::service: Received cancel order request for order: 550e8400-e29b-41d4-a716-446655440000
```

## Integration with Existing Nostr Commands

The RPC interface reuses the existing admin command handlers, ensuring consistency between RPC and Nostr-based operations:

- `AdminCancel` → `CancelOrder` RPC
- `AdminSettle` → `SettleOrder` RPC  
- `AdminAddSolver` → `AddSolver` RPC
- `AdminTakeDispute` → `TakeDispute` RPC

Both interfaces share the same business logic and database operations.
