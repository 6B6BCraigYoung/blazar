-- Look events up by kind through an index instead of scanning payload text.
-- `type` is the payload's top-level "type" (what EntryKind serializes as its
-- tag). It is VIRTUAL (the only kind ALTER TABLE can add), so it costs no row
-- space; the indexes below store it. A payload that is not valid JSON gets
-- NULL instead of failing every read.
ALTER TABLE events ADD COLUMN type TEXT GENERATED ALWAYS AS (
    CASE WHEN json_valid(payload) THEN json_extract(payload, '$.type') END
) VIRTUAL;
CREATE INDEX idx_events_session_type ON events(session_id, type, seq);
CREATE INDEX idx_events_type_ts ON events(type, ts);

-- Running token totals per session, so usage pages no longer read every
-- token_usage event. Sums count a field only when it holds a JSON number, as
-- the usage readers did (input/output/cache_read as non-negative integers,
-- cost_usd as any number); a missing or other-typed field counts as 0.
CREATE TABLE session_usage (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    calls      INTEGER NOT NULL DEFAULT 0,
    input      INTEGER NOT NULL DEFAULT 0,
    output     INTEGER NOT NULL DEFAULT 0,
    cache_read INTEGER NOT NULL DEFAULT 0,
    cost_usd   REAL    NOT NULL DEFAULT 0
) STRICT;

INSERT INTO session_usage (session_id, calls, input, output, cache_read, cost_usd)
SELECT session_id, COUNT(*),
       SUM(CASE WHEN json_type(payload, '$.input') = 'integer' AND json_extract(payload, '$.input') >= 0
                THEN json_extract(payload, '$.input') ELSE 0 END),
       SUM(CASE WHEN json_type(payload, '$.output') = 'integer' AND json_extract(payload, '$.output') >= 0
                THEN json_extract(payload, '$.output') ELSE 0 END),
       SUM(CASE WHEN json_type(payload, '$.cache_read') = 'integer' AND json_extract(payload, '$.cache_read') >= 0
                THEN json_extract(payload, '$.cache_read') ELSE 0 END),
       SUM(CASE WHEN json_type(payload, '$.cost_usd') IN ('integer', 'real')
                THEN json_extract(payload, '$.cost_usd') ELSE 0 END)
FROM events WHERE type = 'token_usage'
GROUP BY session_id;

-- Every insert path (write_event and direct inserts alike) keeps the totals
-- current. Rows skipped by ON CONFLICT DO NOTHING fire no trigger. Events are
-- never deleted one by one; deleting a session cascades to its totals.
CREATE TRIGGER events_session_usage AFTER INSERT ON events
WHEN NEW.type = 'token_usage'
BEGIN
    INSERT INTO session_usage (session_id, calls, input, output, cache_read, cost_usd)
    VALUES (
        NEW.session_id, 1,
        CASE WHEN json_type(NEW.payload, '$.input') = 'integer' AND json_extract(NEW.payload, '$.input') >= 0
             THEN json_extract(NEW.payload, '$.input') ELSE 0 END,
        CASE WHEN json_type(NEW.payload, '$.output') = 'integer' AND json_extract(NEW.payload, '$.output') >= 0
             THEN json_extract(NEW.payload, '$.output') ELSE 0 END,
        CASE WHEN json_type(NEW.payload, '$.cache_read') = 'integer' AND json_extract(NEW.payload, '$.cache_read') >= 0
             THEN json_extract(NEW.payload, '$.cache_read') ELSE 0 END,
        CASE WHEN json_type(NEW.payload, '$.cost_usd') IN ('integer', 'real')
             THEN json_extract(NEW.payload, '$.cost_usd') ELSE 0 END)
    ON CONFLICT (session_id) DO UPDATE SET
        calls      = calls + 1,
        input      = input + excluded.input,
        output     = output + excluded.output,
        cache_read = cache_read + excluded.cache_read,
        cost_usd   = cost_usd + excluded.cost_usd;
END;
