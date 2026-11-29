-- northstack: organizations/workspaces. Managed by the framework; do not edit.
CREATE TABLE northstack_orgs (
    id          UUID      PRIMARY KEY NOT NULL,
    name        TEXT      NOT NULL,
    slug        TEXT      NOT NULL UNIQUE,
    created_at  TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);

CREATE TABLE northstack_org_members (
    org_id      UUID      NOT NULL REFERENCES northstack_orgs(id) ON DELETE CASCADE,
    user_id     UUID      NOT NULL REFERENCES northstack_users(id) ON DELETE CASCADE,
    role        TEXT      NOT NULL CHECK (role IN ('owner', 'admin', 'member')),
    created_at  TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00')),
    PRIMARY KEY (org_id, user_id)
);

CREATE INDEX northstack_org_members_user ON northstack_org_members (user_id);

CREATE TABLE northstack_org_invites (
    token_hash  BLOB      PRIMARY KEY NOT NULL,
    org_id      UUID      NOT NULL REFERENCES northstack_orgs(id) ON DELETE CASCADE,
    email       TEXT      NOT NULL,
    role        TEXT      NOT NULL CHECK (role IN ('owner', 'admin', 'member')),
    invited_by  UUID      REFERENCES northstack_users(id) ON DELETE SET NULL,
    expires_at  TIMESTAMP NOT NULL,
    created_at  TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);

CREATE INDEX northstack_org_invites_org     ON northstack_org_invites (org_id);
CREATE INDEX northstack_org_invites_expires ON northstack_org_invites (expires_at);

ALTER TABLE northstack_sessions ADD COLUMN active_org_id UUID REFERENCES northstack_orgs(id) ON DELETE SET NULL;
