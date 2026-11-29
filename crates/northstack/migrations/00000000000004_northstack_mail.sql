-- northstack: captured/dev emails. Managed by the framework; do not edit.
CREATE TABLE northstack_emails (
    id          INTEGER   PRIMARY KEY,
    recipient   TEXT      NOT NULL,
    sender      TEXT      NOT NULL,
    subject     TEXT      NOT NULL,
    text_body   TEXT      NOT NULL,
    html_body   TEXT,
    status      TEXT      NOT NULL DEFAULT 'captured'
                CHECK (status IN ('captured', 'sent')),
    created_at  TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00'))
);

CREATE INDEX northstack_emails_created ON northstack_emails (created_at DESC);
