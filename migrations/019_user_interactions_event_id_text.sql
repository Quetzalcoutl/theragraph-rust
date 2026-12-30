-- `user_interactions` belongs to the indexer (theragraph-indexer migration 20270101000040 states its shape and its
-- once-or-many rule). Migration 008 here declared event_id as UUID; event ids are text ("{tx}:{event}"), and the indexer
-- declares TEXT. This makes a database built by these migrations agree. A no-op where the column is already text.
DO $$
BEGIN
    IF (SELECT data_type FROM information_schema.columns
        WHERE table_schema = current_schema() AND table_name = 'user_interactions' AND column_name = 'event_id') = 'uuid' THEN
        ALTER TABLE user_interactions ALTER COLUMN event_id TYPE text USING event_id::text;
    END IF;
END
$$;
