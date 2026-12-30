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

-- pg_trgm cannot narrow a leading-wildcard pattern with only two characters.
-- Index adjacent Han characters, ignoring numbers, Latin text and punctuation.
CREATE OR REPLACE FUNCTION tg_han_pairs(input text)
RETURNS text[] LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE AS $$
    SELECT ARRAY(
        SELECT substr(run[1], pos, 2)
        FROM regexp_matches(input COLLATE "C", '[一-鿿]{2,}', 'g') AS run
        CROSS JOIN LATERAL generate_series(1, char_length(run[1]) - 1) AS pos
    )
$$;
CREATE INDEX IF NOT EXISTS resources_han_pairs ON resources USING gin (tg_han_pairs(body));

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

-- Each statement contributes at most one cache invalidation per nonempty
-- transition table. PostgreSQL gives upserts separate insert/update tables.
CREATE OR REPLACE FUNCTION tg_enqueue_batch() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO search_outbox(resource_id) SELECT id FROM changed
    ON CONFLICT (resource_id) DO UPDATE SET revision = DEFAULT;
    IF FOUND THEN
        UPDATE search_epoch SET version=DEFAULT;
    END IF;
    RETURN NULL;
END;
$$;

DO $$
BEGIN
    IF NOT EXISTS (SELECT FROM pg_trigger WHERE tgrelid = 'resources'::regclass
                   AND tgname = 'tg_search_insert') THEN
        LOCK TABLE resources IN SHARE ROW EXCLUSIVE MODE;
        IF EXISTS (SELECT FROM pg_trigger WHERE tgrelid = 'resources'::regclass
                   AND tgname = 'tg_search_change') THEN
            -- Existing installations already have a populated queue.
            DROP TRIGGER tg_search_change ON resources;
        ELSE
            INSERT INTO search_outbox(resource_id) SELECT id FROM resources
            ON CONFLICT DO NOTHING;
        END IF;
        CREATE TRIGGER tg_search_insert AFTER INSERT ON resources
            REFERENCING NEW TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION tg_enqueue_batch();
        CREATE TRIGGER tg_search_update AFTER UPDATE ON resources
            REFERENCING NEW TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION tg_enqueue_batch();
        CREATE TRIGGER tg_search_delete AFTER DELETE ON resources
            REFERENCING OLD TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION tg_enqueue_batch();
    END IF;
END;
$$;
