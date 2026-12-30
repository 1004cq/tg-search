CREATE TABLE link_checks (
  resource_id bigint PRIMARY KEY REFERENCES resources(id) ON DELETE CASCADE,
  checked timestamptz NOT NULL DEFAULT now(),
  failures int NOT NULL DEFAULT 0
);
CREATE INDEX directory_candidates ON resources(id)
 WHERE active AND kind IN ('频道','群组') AND url ~ '^https://t[.]me/[a-z0-9_]+$';
CREATE INDEX recent_opens ON opens(opened);
