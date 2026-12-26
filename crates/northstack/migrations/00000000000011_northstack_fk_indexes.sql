-- northstack: indexes for foreign keys. Managed by the framework; do not edit.
-- Deleting an org or user makes SQLite look up every row that references it.
-- Without an index on the referencing column, each lookup reads the whole table
-- while holding the write lock. Rows without a reference stay out of the index.
CREATE INDEX northstack_sessions_org        ON northstack_sessions (active_org_id)  WHERE active_org_id IS NOT NULL;
CREATE INDEX northstack_org_invites_inviter ON northstack_org_invites (invited_by)  WHERE invited_by IS NOT NULL;
CREATE INDEX northstack_verifications_user  ON northstack_verifications (user_id)   WHERE user_id IS NOT NULL;
