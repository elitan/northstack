-- northstack: flat ID-addressed file metadata. Managed by the framework; do not edit.
CREATE TABLE northstack_files (
    id           UUID      PRIMARY KEY NOT NULL,
    filename     TEXT      NOT NULL DEFAULT '',
    content_type TEXT      NOT NULL DEFAULT 'application/octet-stream',
    size_bytes   INTEGER   NOT NULL,
    public       BOOLEAN   NOT NULL DEFAULT false,
    uploaded_by  UUID      REFERENCES northstack_users(id) ON DELETE SET NULL,
    org_id       UUID      REFERENCES northstack_orgs(id) ON DELETE SET NULL,
    created_at   TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);

CREATE INDEX northstack_files_org  ON northstack_files (org_id);
CREATE INDEX northstack_files_user ON northstack_files (uploaded_by);
