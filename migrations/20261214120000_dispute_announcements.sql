-- Announcements the escrow-deadline guardian still owes for the disputes it
-- opened (#1139).
--
-- Solvers learn about such a dispute only from its kind-38386 event, and a
-- disputed order is no longer one of the guardian's `fiat-sent` candidates,
-- so nothing else would find it again. A row is written in the same
-- transaction that moves the order to `dispute`, and every guardian pass,
-- also the first after a restart, works off what is left. The parties'
-- notices go through the reply queue once, like every other message of
-- Mostro; the event counts as done only once a relay has accepted the
-- dispute's current revision. The row is deleted then, or once the dispute
-- no longer needs announcing (it is gone, or its order left `dispute`).
CREATE TABLE IF NOT EXISTS dispute_announcements (
  dispute_id       char(36) PRIMARY KEY NOT NULL, -- disputes.id (uuid)
  order_id         char(36) NOT NULL,             -- orders.id (uuid)
  parties_notified integer NOT NULL DEFAULT 0,    -- 1 once both parties' notices are queued
  created_at       integer NOT NULL,              -- unix seconds, announcement order
  attempted_at     integer NOT NULL DEFAULT 0     -- unix seconds of the last attempt; least recent goes first
);
