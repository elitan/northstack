-- northstack: backup history. Managed by the framework; do not edit.
CREATE TABLE northstack_backups (
    id          INTEGER   PRIMARY KEY,
    key         TEXT      NOT NULL UNIQUE,
    size_bytes  INTEGER   NOT NULL,
    status      TEXT      NOT NULL DEFAULT 'ok' CHECK (status IN ('ok', 'failed')),
    error       TEXT,
    created_at  TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);

CREATE INDEX northstack_backups_created ON northstack_backups (created_at DESC);
