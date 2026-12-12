-- Consecutive no-route failures of an order's buyer payout (issue #1163).
--
-- Incremented, in the same write that releases the payout claim, by each
-- counted failure where LND found no route within the routing fee cap
-- (FAILURE_REASON_NO_ROUTE, unless the payee was found unreachable). Any
-- other counted failure, and a new invoice from the buyer, set it back to 0.
-- The next payout is escalation step `payout_no_route_streak + 1` of the
-- routing fee cap (`routing_fee_cap_for_attempt`). Orders before this
-- migration start at 0: the first cap.
ALTER TABLE orders ADD COLUMN payout_no_route_streak INTEGER NOT NULL DEFAULT 0;
