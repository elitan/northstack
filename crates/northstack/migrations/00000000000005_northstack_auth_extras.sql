-- northstack: OAuth accounts and verification tokens (password reset, OAuth state).
CREATE TABLE northstack_accounts (
    provider          TEXT      NOT NULL,
    provider_user_id  TEXT      NOT NULL,
    user_id           UUID      NOT NULL REFERENCES northstack_users(id) ON DELETE CASCADE,
    created_at        TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00')),
    PRIMARY KEY (provider, provider_user_id)
);

CREATE INDEX northstack_accounts_user ON northstack_accounts (user_id);

CREATE TABLE northstack_verifications (
    token_hash  BLOB      PRIMARY KEY NOT NULL,
    kind        TEXT      NOT NULL CHECK (kind IN ('password_reset', 'oauth_state')),
    user_id     UUID      REFERENCES northstack_users(id) ON DELETE CASCADE,
    payload     TEXT      NOT NULL DEFAULT '',
    expires_at  TIMESTAMP NOT NULL,
    created_at  TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);

CREATE INDEX northstack_verifications_expires ON northstack_verifications (expires_at);
