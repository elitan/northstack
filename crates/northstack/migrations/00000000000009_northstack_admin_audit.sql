-- northstack: admin audit/activity log. Managed by the framework; do not edit.
CREATE TABLE northstack_admin_audit (
    id          INTEGER   PRIMARY KEY AUTOINCREMENT,
    actor       TEXT      NOT NULL,
    action      TEXT      NOT NULL,
    target_type TEXT      NOT NULL DEFAULT '',
    target_id   TEXT      NOT NULL DEFAULT '',
    detail      TEXT      NOT NULL DEFAULT '',
    created_at  TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);

CREATE INDEX northstack_admin_audit_created ON northstack_admin_audit (created_at DESC, id DESC);
