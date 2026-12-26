-- northstack: the /_admin lists, newest first. Managed by the framework; do not edit.
CREATE INDEX northstack_users_created ON northstack_users (created_at DESC);
CREATE INDEX northstack_orgs_created  ON northstack_orgs  (created_at DESC);
CREATE INDEX northstack_files_created ON northstack_files (created_at DESC);
