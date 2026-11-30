-- Fresh installation only, after OpenFGA 1.23.0 schema revision 6 and before tuple requests.
CREATE SCHEMA ironloom_grants;
REVOKE ALL ON SCHEMA ironloom_grants FROM PUBLIC;
CREATE TABLE ironloom_grants.configuration (
    singleton boolean PRIMARY KEY CHECK (singleton),
    source_schema text NOT NULL,
    format integer NOT NULL CHECK (format = 1)
);
INSERT INTO ironloom_grants.configuration VALUES (true, current_schema(), 1);
-- Views expose only binding IDs and the pinned schema revision, never relationship contents.
DO $$ BEGIN
    EXECUTE format('CREATE VIEW ironloom_grants.stores AS SELECT id FROM %I.store WHERE deleted_at IS NULL', current_schema());
    EXECUTE format('CREATE VIEW ironloom_grants.version AS SELECT version_id,is_applied FROM %I.goose_db_version ORDER BY id DESC LIMIT 1', current_schema());
END $$;
CREATE TABLE ironloom_grants.heads (
    store text PRIMARY KEY,
    sequence bigint NOT NULL DEFAULT 0 CHECK (sequence >= 0)
);
CREATE TABLE ironloom_grants.changes (
    store text NOT NULL,
    sequence bigint NOT NULL CHECK (sequence > 0),
    PRIMARY KEY (store, sequence)
);
CREATE FUNCTION ironloom_grants.append_changes() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
DECLARE affected text; next_sequence bigint;
BEGIN
    -- Pinned OpenFGA writes a single store per transaction. Sort every statement's stores too.
    FOR affected IN SELECT DISTINCT store FROM new_changes ORDER BY store LOOP
        INSERT INTO ironloom_grants.heads(store) VALUES (affected) ON CONFLICT DO NOTHING;
        PERFORM sequence FROM ironloom_grants.heads WHERE store = affected FOR UPDATE;
    END LOOP;
    FOR affected IN SELECT DISTINCT store FROM new_changes ORDER BY store LOOP
        UPDATE ironloom_grants.heads SET sequence = sequence + 1 WHERE store = affected
            RETURNING sequence INTO next_sequence;
        INSERT INTO ironloom_grants.changes VALUES (affected, next_sequence);
        -- Only opaque store identity; never relationship payloads or API outcomes.
        PERFORM pg_notify('ironloom_grant_changes', affected);
    END LOOP;
    RETURN NULL;
END $$;
REVOKE ALL ON FUNCTION ironloom_grants.append_changes() FROM PUBLIC;
DO $$ BEGIN
    EXECUTE format('CREATE TRIGGER ironloom_grant_changes AFTER INSERT ON %I.changelog REFERENCING NEW TABLE AS new_changes FOR EACH STATEMENT EXECUTE FUNCTION ironloom_grants.append_changes()', current_schema());
END $$;
