-- northstack: authentication (users and sessions). Managed by the framework; do not edit.
CREATE TABLE northstack_users (
    id            UUID      PRIMARY KEY NOT NULL,
    email         TEXT      NOT NULL UNIQUE,
    name          TEXT      NOT NULL DEFAULT '',
    password_hash TEXT      NOT NULL,
    created_at    TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);

CREATE TABLE northstack_sessions (
    token_hash    BLOB      PRIMARY KEY NOT NULL,
    user_id       UUID      NOT NULL REFERENCES northstack_users(id) ON DELETE CASCADE,
    expires_at    TIMESTAMP NOT NULL,
    created_at    TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);

CREATE INDEX northstack_sessions_user    ON northstack_sessions (user_id);
CREATE INDEX northstack_sessions_expires ON northstack_sessions (expires_at);
