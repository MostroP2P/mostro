-- Announcements the escrow-deadline guardian still owes for the disputes it
-- opened (#1139).
--
-- Solvers learn about such a dispute only from its kind-38386 event, and a
-- disputed order is no longer one of the guardian's `fiat-sent` candidates,
-- so nothing else would find it again. A row is written in the same
-- transaction that moves the order to `dispute`, and every guardian pass,
-- also the first after a restart, announces what is left. It is deleted
-- once a relay has accepted the event, or once the dispute no longer needs
-- one (closed, or taken by a solver, whose take published it).
CREATE TABLE IF NOT EXISTS dispute_announcements (
  dispute_id       char(36) PRIMARY KEY NOT NULL, -- disputes.id (uuid)
  order_id         char(36) NOT NULL,             -- orders.id (uuid)
  parties_notified integer NOT NULL DEFAULT 0,    -- 1 once both parties' DMs are queued
  created_at       integer NOT NULL               -- unix seconds, announcement order
);
