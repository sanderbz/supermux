-- A session's own agent binary (absolute path), used instead of the provider's
-- command on PATH when the session starts. Empty = the PATH default (every
-- existing row). Set on create or through PATCH .../config; applied at the next
-- start. Codex sessions only for now.
ALTER TABLE sessions ADD COLUMN agent_bin TEXT NOT NULL DEFAULT '';
