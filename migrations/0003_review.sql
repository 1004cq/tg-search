ALTER TABLE resources ADD COLUMN blocked boolean NOT NULL DEFAULT false;
CREATE INDEX queue_oldest ON search_outbox(queued);
CREATE INDEX queue_retry ON search_outbox(attempts,revision) WHERE available IS NOT NULL;
CREATE INDEX queue_dead ON search_outbox(resource_id) WHERE available IS NULL;
CREATE INDEX requests_by_actor ON moderation(actor,created);
CREATE INDEX history_expiry ON history(searched);
CREATE INDEX inbox_cleanup ON inbox(received) WHERE payload IS NULL;
