-- A session that keeps no history on this machine: Claude Code writes no
-- transcript for it, and supermux keeps no copy of its terminal once it stops.
-- Set on create only. 0 = every existing row (transcripts on, as always).
ALTER TABLE sessions ADD COLUMN no_history INTEGER NOT NULL DEFAULT 0;
