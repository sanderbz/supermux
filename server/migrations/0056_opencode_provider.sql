-- no-transaction
-- Allow 'opencode' (OpenCode CLI) as a session provider.
--
-- Same method as 0023_kimi_provider.sql, for the same reason: SQLite cannot
-- ALTER a CHECK in place, and rebuilding `sessions` would cascade-delete its
-- children. Only the CHECK text changes; no row is touched.
PRAGMA writable_schema = ON;

UPDATE sqlite_master
   SET sql = replace(
       sql,
       'provider IN (''claude'', ''codex'', ''kimi'', ''shell'')',
       'provider IN (''claude'', ''codex'', ''kimi'', ''opencode'', ''shell'')')
 WHERE type = 'table' AND name = 'sessions';

PRAGMA writable_schema = RESET;
