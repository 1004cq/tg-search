ALTER TABLE resources
  ADD COLUMN chat_id bigint,
  ADD COLUMN post_id bigint,
  ADD COLUMN quality int NOT NULL DEFAULT 50 CHECK(quality BETWEEN 0 AND 100),
  ADD COLUMN active boolean NOT NULL DEFAULT true,
  ADD COLUMN fingerprint text GENERATED ALWAYS AS
    (md5(lower(regexp_replace(title || ' ' || description, '\s+', ' ', 'g')))) STORED,
  ADD UNIQUE(chat_id,post_id);
CREATE INDEX resources_content ON resources(fingerprint);
CREATE INDEX resources_titles ON resources USING gin(lower(title) gin_trgm_ops);
CREATE TABLE sources(
    chat_id bigint PRIMARY KEY, username text, title text,
    checked timestamptz, failures int NOT NULL DEFAULT 0,
    members bigint NOT NULL DEFAULT 0, paused boolean NOT NULL DEFAULT false
);
CREATE TABLE category_epoch(kind text PRIMARY KEY, version uuid DEFAULT gen_random_uuid());
CREATE FUNCTION tg_touch_categories() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO category_epoch(kind) SELECT DISTINCT kind FROM affected ORDER BY kind
    ON CONFLICT(kind) DO UPDATE SET version=DEFAULT;
    RETURN NULL;
END;
$$;
CREATE TRIGGER category_insert AFTER INSERT ON resources REFERENCING NEW TABLE AS affected
 FOR EACH STATEMENT EXECUTE FUNCTION tg_touch_categories();
CREATE TRIGGER category_delete AFTER DELETE ON resources REFERENCING OLD TABLE AS affected
 FOR EACH STATEMENT EXECUTE FUNCTION tg_touch_categories();
CREATE TRIGGER category_before_edit AFTER UPDATE ON resources REFERENCING OLD TABLE AS affected
 FOR EACH STATEMENT EXECUTE FUNCTION tg_touch_categories();
CREATE TRIGGER category_after_edit AFTER UPDATE ON resources REFERENCING NEW TABLE AS affected
 FOR EACH STATEMENT EXECUTE FUNCTION tg_touch_categories();
INSERT INTO category_epoch(kind) SELECT DISTINCT kind FROM resources;

ALTER TABLE search_outbox ADD COLUMN queued timestamptz NOT NULL DEFAULT now(),
  ADD COLUMN attempts int NOT NULL DEFAULT 0, ADD COLUMN available timestamptz DEFAULT now();
CREATE INDEX search_ready ON search_outbox(available,revision);
CREATE OR REPLACE FUNCTION tg_enqueue_batch() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO search_outbox(resource_id) SELECT id FROM changed
    ON CONFLICT (resource_id) DO UPDATE SET revision=DEFAULT, attempts=0,queued=now(),
      available=CASE WHEN search_outbox.available IS NULL THEN now() ELSE search_outbox.available END;
    IF FOUND THEN UPDATE search_epoch SET version=DEFAULT; END IF;
    RETURN NULL;
END;
$$;
-- Inbox payloads are removed after successful delivery. A retained key prevents redelivery.
CREATE TABLE inbox(
    id bigint PRIMARY KEY, lane bigint NOT NULL, payload jsonb, attempts int DEFAULT 0,
    available timestamptz DEFAULT now(), received timestamptz DEFAULT now(), last_error text
);
CREATE INDEX inbox_ready ON inbox(available,id) WHERE payload IS NOT NULL;
CREATE INDEX inbox_order ON inbox(lane,id) WHERE payload IS NOT NULL AND available IS NOT NULL;
CREATE TABLE sessions(
    key bigint, kind int, owner_id bigint NOT NULL, chat bigint NOT NULL,
    query text NOT NULL, ids bigint[] NOT NULL, expires timestamptz DEFAULT now()+interval '30 minutes',
    PRIMARY KEY(key,kind)
);
CREATE INDEX session_expiry ON sessions(expires);
CREATE TABLE moderation(
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, actor bigint NOT NULL, action text NOT NULL,
    url text NOT NULL, detail jsonb NOT NULL, state text DEFAULT 'pending',
    created timestamptz DEFAULT now(), reviewer bigint
);
CREATE UNIQUE INDEX pending_review ON moderation(action,url) WHERE state='pending';
CREATE TABLE audit(id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    actor bigint, action text, target text, created timestamptz DEFAULT now());
CREATE TABLE history_optin(user_id bigint PRIMARY KEY);
CREATE TABLE history(user_id bigint REFERENCES history_optin ON DELETE CASCADE,
    term text, searched timestamptz DEFAULT now(),PRIMARY KEY(user_id,term));
ALTER TABLE search_votes ADD COLUMN voted_at timestamptz NOT NULL DEFAULT now();
CREATE INDEX recent_votes ON search_votes(voted_at);
CREATE TABLE opens(resource_id bigint REFERENCES resources ON DELETE CASCADE, voter text,
    opened timestamptz DEFAULT now(), PRIMARY KEY(resource_id,voter));
CREATE TABLE settings (key text PRIMARY KEY, data jsonb NOT NULL);
