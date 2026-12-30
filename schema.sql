CREATE EXTENSION IF NOT EXISTS pg_trgm;

CREATE TABLE IF NOT EXISTS resources (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    kind text NOT NULL,
    url text NOT NULL UNIQUE,
    title text NOT NULL,
    description text NOT NULL DEFAULT '',
    body text GENERATED ALWAYS AS
        (lower(title || ' ' || description || ' ' || substr(url, 14))) STORED,
    updated timestamptz NOT NULL DEFAULT clock_timestamp()
);

CREATE INDEX IF NOT EXISTS resources_body ON resources USING gin (body gin_trgm_ops);
CREATE INDEX IF NOT EXISTS resources_recent ON resources (updated DESC, id DESC);
CREATE INDEX IF NOT EXISTS resources_category ON resources (kind, updated DESC, id DESC);

-- One pending entry per resource, including tombstones for deleted rows.
CREATE TABLE IF NOT EXISTS search_outbox (
    resource_id bigint PRIMARY KEY,
    revision bigint GENERATED ALWAYS AS IDENTITY UNIQUE
);

-- Share a transactional cache namespace across bot processes.
CREATE TABLE IF NOT EXISTS search_epoch (
    singleton boolean PRIMARY KEY CHECK(singleton),
    version uuid NOT NULL DEFAULT gen_random_uuid()
);
INSERT INTO search_epoch(singleton) VALUES(true) ON CONFLICT DO NOTHING;

CREATE TABLE IF NOT EXISTS search_votes (
    day date NOT NULL DEFAULT ((now() AT TIME ZONE 'UTC')::date),
    term text NOT NULL,
    voter text NOT NULL,
    PRIMARY KEY(day,term,voter)
);

CREATE OR REPLACE FUNCTION tg_enqueue_search() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO search_outbox(resource_id) VALUES (COALESCE(NEW.id, OLD.id))
    ON CONFLICT (resource_id) DO UPDATE SET revision = DEFAULT;
    UPDATE search_epoch SET version=DEFAULT;
    RETURN NULL;
END;
$$;

DO $$
BEGIN
    IF NOT EXISTS (SELECT FROM pg_trigger WHERE tgrelid = 'resources'::regclass
                   AND tgname = 'tg_search_change') THEN
        CREATE TRIGGER tg_search_change AFTER INSERT OR UPDATE OR DELETE ON resources
        FOR EACH ROW EXECUTE FUNCTION tg_enqueue_search();
        INSERT INTO search_outbox(resource_id) SELECT id FROM resources
        ON CONFLICT DO NOTHING;
    END IF;
END;
$$;
