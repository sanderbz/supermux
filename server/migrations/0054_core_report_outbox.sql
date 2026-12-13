-- Reports a session sends to `max` with supermux-message, mirrored to MaxMax
-- Core (agents/core_report.rs). One row per delegation; the worker posts it and
-- retries until Core answers or the row is a day old.
CREATE TABLE core_report_outbox (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    delegation_id INTEGER NOT NULL UNIQUE,
    from_session  TEXT    NOT NULL,
    text          TEXT    NOT NULL,
    status        TEXT    NOT NULL DEFAULT 'queued', -- queued | sent | duplicate | failed | expired
    attempts      INTEGER NOT NULL DEFAULT 0,
    next_try_at   INTEGER NOT NULL,
    last_error    TEXT,
    created_at    INTEGER NOT NULL,
    done_at       INTEGER
);
CREATE INDEX idx_core_report_outbox_due ON core_report_outbox (status, next_try_at);
