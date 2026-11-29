-- northstack: user blocking support for /_admin ops. Managed by the framework; do not edit.
ALTER TABLE northstack_users ADD COLUMN blocked_at TIMESTAMP;
ALTER TABLE northstack_users ADD COLUMN blocked_reason TEXT;
