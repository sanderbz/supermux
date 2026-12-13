-- Copies of delivered agent messages waiting to be posted to a configured URL
-- (`[[forward]]` in config.toml, see agents/forward.rs). One row per rule and
-- delegation; the worker posts it and retries until the receiver answers or the
-- row is a day old.
CREATE TABLE forward_outbox (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    rule          TEXT    NOT NULL,
    delegation_id INTEGER NOT NULL,
    from_session  TEXT    NOT NULL,
    to_session    TEXT    NOT NULL,
    text          TEXT    NOT NULL,
    status        TEXT    NOT NULL DEFAULT 'queued', -- queued | sent | duplicate | failed | expired | dropped
    attempts      INTEGER NOT NULL DEFAULT 0,
    next_try_at   INTEGER NOT NULL,
    last_error    TEXT,
    created_at    INTEGER NOT NULL,
    done_at       INTEGER,
    UNIQUE (rule, delegation_id)
);
CREATE INDEX idx_forward_outbox_due ON forward_outbox (status, next_try_at);
