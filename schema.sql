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
