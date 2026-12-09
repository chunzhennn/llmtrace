CREATE TABLE IF NOT EXISTS session_prefix_index (
    scope_hash bytea NOT NULL,
    state_hash bytea NOT NULL,
    session_id uuid NOT NULL REFERENCES trace_sessions(id) ON DELETE CASCADE,
    trace_id uuid NOT NULL REFERENCES request_traces(id) ON DELETE CASCADE,
    turn_depth integer NOT NULL,
    state_kind smallint NOT NULL,
    had_error boolean NOT NULL DEFAULT false,
    last_seen timestamptz NOT NULL,
    PRIMARY KEY (scope_hash, state_hash)
);

CREATE INDEX IF NOT EXISTS idx_session_prefix_last_seen
    ON session_prefix_index (last_seen);

CREATE INDEX IF NOT EXISTS idx_session_prefix_session_id
    ON session_prefix_index (session_id);

ALTER TABLE request_traces
    ADD COLUMN IF NOT EXISTS reused_message_count integer NOT NULL DEFAULT 0;
