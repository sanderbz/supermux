-- Browser control for every agent. 'one' (the default, and every existing row)
-- keeps today's meaning: the binding belongs to the agent that claimed it.
-- 'all' is the owner-only "All my agents" capability: one pairing that any
-- agent on this server may use, on every website except blocked sites, with
-- no 24 h expiry (it lasts until the owner turns it off). It is only ever
-- created with scope 'all', so the claimant trigger of 0050 revokes it too.
-- Additive only: reverting the code leaves these columns unused.
ALTER TABLE browser_feedback_pairings ADD COLUMN agents TEXT NOT NULL DEFAULT 'one' CHECK(agents IN ('one','all'));
ALTER TABLE browser_feedback_bindings ADD COLUMN agents TEXT NOT NULL DEFAULT 'one' CHECK(agents IN ('one','all'));
