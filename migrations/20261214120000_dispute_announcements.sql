-- Announcements the escrow-deadline guardian still owes for the disputes it
-- opened (#1139).
--
-- Solvers learn about such a dispute only from its kind-38386 event, and a
-- disputed order is no longer one of the guardian's `fiat-sent` candidates,
-- so nothing else would find it again. A row is written in the same
-- transaction that moves the order to `dispute`, and every guardian pass,
-- also the first after a restart, works off what is left. The event and
-- each party's notice count as done only once a relay has accepted them;
-- the row is deleted when all three are, or once the dispute no longer
-- needs announcing (the order left `dispute`, or the dispute closed).
CREATE TABLE IF NOT EXISTS dispute_announcements (
  dispute_id     char(36) PRIMARY KEY NOT NULL, -- disputes.id (uuid)
  order_id       char(36) NOT NULL,             -- orders.id (uuid)
  buyer_notified  integer NOT NULL DEFAULT 0,   -- 1 once a relay accepted the buyer's notice
  seller_notified integer NOT NULL DEFAULT 0,   -- 1 once a relay accepted the seller's notice
  created_at     integer NOT NULL,              -- unix seconds, announcement order
  attempted_at   integer NOT NULL DEFAULT 0     -- unix seconds of the last attempt; least recent goes first
);
