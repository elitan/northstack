# Changelog

Every release of northstack. `just upgrade` prints the sections for all the
versions it moves an app past, so each one says exactly what an app must
change, under **Upgrade**, as steps an agent can follow.

Every change that affects apps adds a line under **Unreleased** in the same
commit (CI checks this). A release turns **Unreleased** into the new
version's section (`python3 scripts/release.py`).

## Unreleased

## 0.6.0

- A page whose code didn't load recovers. A page first opened while offline kept
  its error page until the user pressed "Try again"; now it opens by itself when
  the network is back. "Try again" also never worked when a deploy had removed
  the page's file, or in Safari when a file that the page imports had failed. If
  it fails again after a click, the browser now reloads the page, provided that
  the server answers. A reload loses state kept in layouts.

  **Upgrade:** nothing to do.

- What `loading.tsx` stands in for appears as soon as its data is there. When a
  part of a page that loads its own data was opened (a panel, a tab), and after
  switching the organization or user from another page, `loading.tsx` stayed for
  at least 300 ms, also when the data took 5 ms.

  **Upgrade:** nothing to do. Optional: opening such a part replaces the page
  with `loading.tsx` and loses the scroll position. To keep the page on screen
  meanwhile, open it with `startTransition(() => setOpen(true))`, with
  `startTransition` from `"react"`.

## 0.5.0

- Emails survive a longer outage of the mail provider. When sending failed, it
  was tried 5 times over two and a half minutes, and then the email was dead in
  `/_admin` until somebody retried it. Now it is tried 10 times over about 85
  minutes. Emails queued before the upgrade keep their 5 tries. An address that
  can never work is also tried 10 times, and a password reset that arrives late
  may have expired (after an hour).

  **Upgrade:** nothing to do.

- File uploads on a slow connection no longer fail. `POST /files` (`uploadFile`)
  ended with a 408 after `REQUEST_TIMEOUT_SECS` (30 s), so a 25 MB file needed
  about 7 Mbit/s. That variable no longer applies to it. An upload now ends
  when no data arrives for 30 s, or when it takes longer than 30 s plus a
  second per 50 KB (0.4 Mbit/s), and the 408 says why.

  **Upgrade:** nothing to do. If a proxy in front of the app limits how long a
  request may take, that limit still applies to uploads.

- Backing up and restoring no longer fail with a large database or a slow
  connection to S3. `app restore` gave up after 60 s in total, which at
  100 Mbit/s is a backup of about 750 MB; now it only gives up when S3 sends
  nothing for 60 s, and it writes to disk as it downloads instead of holding
  the backup in memory. `app backup` had the same 60 s for its upload; it now
  gets another second per 250 KB, like every upload with `Storage::put`.
  "Run backup" in `/_admin` was cut off by `REQUEST_TIMEOUT_SECS`, without a
  record; it now runs until it's done and is recorded, also when you close the
  page. Only one backup of a database runs at a time in a process: a second
  click says so, and a scheduled backup waits. Scheduled backups still have
  5 minutes in total (about 2.5 GB at 100 Mbit/s, see "Backups" in the guide).

  **Upgrade:** nothing to do.

- An app stopped right after it started always closes its database. Before, the
  cleanup that runs at the start could leave a connection open, and with it the
  `-wal` file. Nothing was lost: SQLite reads that file on the next start.

  **Upgrade:** nothing to do.

- A page in a layout that loads data opens one round trip sooner: its code now
  loads while the layout waits for its data, not after.

  **Upgrade:** nothing to do.

- Background jobs start right after they are enqueued. A worker that had just
  been woken slept for up to 400 ms without noticing new jobs, so a job that
  followed another within half a second, such as the next step of a pipeline,
  typically waited 50 ms and up to 400 ms. It now starts within a few
  milliseconds. Workers check for jobs more often while jobs keep coming, which
  costs a little CPU per job, and a transaction that enqueues thousands of jobs
  takes longer (3,000 jobs: about 25 ms), which other writes wait for. A write
  transaction (`northstack::db::begin`) that has waited long for it then goes
  before its first jobs; single writes straight to the pool don't. Scheduling a
  job for later (`run_at` in the future) no longer wakes the workers.

  **Upgrade:** nothing to do.

- Deleting expired rows no longer blocks the app. The hourly cleanup (also run
  at startup) of finished jobs, expired sessions, invites, verifications and
  old emails, and `/_admin`'s job purge, deleted everything in one statement:
  with a million rows, other writes waited for seconds or failed. They now
  delete small batches with pauses in between and stop on shutdown. A large
  cleanup or purge takes longer in total; a purge that outlives the request
  timeout keeps running and is still in the audit log.

  **Upgrade:** nothing to do.

- Claiming background jobs no longer slows down as the queue grows. Each claim
  used to read and sort every ready job while holding the database's write
  lock, so a large backlog drained slowly and delayed the app's own writes. It
  now reads only the few jobs it takes. Jobs still start in `run_at` order.

  **Upgrade:** nothing to do.

- Idle workers no longer read the whole jobs table on every poll after a
  backlog. The check for ready jobs could switch to a full scan when SQLite's
  statistics were saved while many jobs were waiting; with 300,000 finished
  jobs that took about 70 ms per poll, and now takes under 0.1 ms.

  **Upgrade:** nothing to do.

- Deleting an organization or user no longer reads every session, invite and
  password-reset token while holding the write lock: a new framework migration
  (`00000000000011_northstack_fk_indexes.sql`) indexes
  `northstack_sessions.active_org_id`, `northstack_org_invites.invited_by` and
  `northstack_verifications.user_id`. With 1M sessions and 1M invites a delete
  takes milliseconds instead of about a second, and other writes no longer
  wait seconds for it.

  **Upgrade:** nothing to do. The migration runs on the first start (or with
  `app migrate`), and the app isn't ready until it's done: instant for small
  databases, about 4-11 s with 1M sessions and 1M invites. With tables
  that big, deploy at a quiet time, because writes from a version that's still
  running wait and fail after 5 s. If you start `app serve` and `app worker`
  separately, run `app migrate` to completion first, or the second one exits
  with "database is locked" and has to be restarted.

- Fixed: with S3 storage, only the first 1,000 stored files were listed. With
  more files than that under the backup prefix, `app restore --latest` could
  restore an old backup instead of the newest, and `BACKUP_KEEP` could leave
  too many. `Storage::list` now returns every file.

  **Upgrade:** nothing to do. If you used `app restore --latest` with more than
  1,000 backups in S3, check that you got the newest one. The next backup
  deletes the old ones beyond `BACKUP_KEEP` that were missed before.

- Stalled downloads can't block other requests to S3. In an app that turns on
  `reqwest`'s `http2` feature (it's on by default), a storage server that
  speaks HTTP/2 got all requests over one connection, and three clients that
  stopped reading a large file were enough to hang the rest. S3 requests now
  always use HTTP/1.1. A download is also checked against the file's recorded
  size when the S3 server doesn't send a `Content-Length`, so one that was cut
  off fails instead of looking complete.

  **Upgrade:** nothing to do.

- The embedded frontend is gzipped once per file instead of on every request,
  and served from the binary without copying. Responses now have a
  `Content-Length`, and an `ETag`, so `index.html` and other files outside
  `assets/` answer `304 Not Modified` when the browser already has them. Fonts
  (`woff`, `woff2`), video, audio and zip files are no longer gzipped: they are
  compressed already.

  **Upgrade:** nothing to do.

- Live updates (`useRealtime`) keep the page updating however fast changes
  arrive. Each `invalidate` used to cancel the refetch in flight and start a
  new one, so when changes came faster than the round trip, no refetch ever
  finished. Now, per query, a change is fetched at once, changes that arrive
  close together share a refetch (at most one starts every 250 ms), and a
  refetch in flight isn't cancelled for a new change (unless it hangs for 10 s)
  but followed by one more, so the page ends with the final data. Hidden tabs
  keep refetching too, but browsers may delay it. In our tests a hidden Firefox
  tab with a change every 200 ms refetched about once a second, and hidden
  Chromium tabs with a change every 2 s skipped some, with gaps of up to 50 s on
  a busy machine. A tab that is shown again fetches at once what it's missing.

  **Upgrade:** nothing to do.

- Pages open as soon as their code and data are there. Before, every page that
  had to load anything showed `loading.tsx` for at least 300 ms, also on the
  first page load. Now the old page stays for up to 100 ms and `loading.tsx`
  only shows after that. The new page scrolls to the top when it appears, not
  before. In that time the old page still runs: a timer in it that calls
  `navigate("?...")` changes the new page's URL.

  **Upgrade:** in `web/e2e/*.spec.ts`, find every click or `navigate` after
  which the test only waits for the URL (`toHaveURL`) or for `loading.tsx`, and
  wait for something only the new page shows before using the page. The URL now
  changes up to 100 ms before the page does, so a test could fill in a field on
  the old page. In the example's `notes.spec.ts`, add
  `await expect(page.getByLabel("Title")).toHaveValue(title);` after
  `const url = page.url();`. Nothing else to do.

- A double click on a link adds one entry to the browser's history, not two, so
  "back" leaves the page with one press. The same goes for `navigate` to the
  current URL.

  **Upgrade:** nothing to do.

- A page whose code failed to load (a dropped connection) loads again on "Try
  again" or the next visit. Before, it stayed broken until a full reload.

  **Upgrade:** nothing to do.

- Big RPC responses no longer block other requests while they are compressed:
  from 32 KB they are gzipped on a blocking thread instead of a runtime thread.
  Gzip is also about twice as fast for all big responses.

  **Upgrade:** nothing to do.

- Shutdown has a deadline. After SIGTERM/SIGINT, requests in flight get
  `SHUTDOWN_TIMEOUT_SECS` (new, default `5`) to finish; then the app closes the
  database (at most 3 s) and exits without them. Before, one client that
  stopped reading a response or an `/events` stream, or that sent half its
  headers, kept the process alive until the platform killed it: downtime on
  every deploy. Running jobs still get 30 s. With `PORT=0` the "http listening"
  log line now shows the real port.

  **Upgrade:** nothing to do, unless requests that take longer than 5 s must
  survive a deploy: then set `SHUTDOWN_TIMEOUT_SECS` higher, and your
  platform's stop timeout (`docker run --stop-timeout`, 10 s by default) at
  least 5 s above it.

- The user, organization, file and running job lists in `/_admin` stay fast on
  big databases: they read from indexes instead of sorting the whole table.
  A new framework migration (`00000000000010_northstack_admin_lists.sql`)
  indexes `created_at` in `northstack_users`, `northstack_orgs` and
  `northstack_files`.

  **Upgrade:** nothing to do. The migration runs on the first start (or with
  `app migrate`): a few seconds with 1M users and 1M files, well under a second
  with 100,000. For big databases, follow the advice in the entry on deleting an
  organization or user: this migration needs the same care.

- Realtime: live updates come back after `GET /events` answered with an error
  status, such as a proxy's `502` during a deploy. Before, they stopped until
  the page was reloaded. The page retries at random times, waiting longer after
  every failed try, and refetches its queries once the stream is back. After a
  `401` or `403` it doesn't retry.

  **Upgrade:** nothing to do.

- `GET /files/{id}` streams from local disk and S3 instead of reading the whole
  file into memory first, so the download starts at once and memory no longer
  grows with the file size. It answers `Range` requests (`206`/`416`,
  `If-Range`), so seeking in a video or resuming a download only sends the part
  that's needed, sends an `ETag` (`If-None-Match` gets a `304`), and `HEAD`
  no longer reads the file. Only text formats (`text/*`, JSON, XML, CSV, ...)
  are gzipped now; PDFs, videos, archives and unknown types are sent as they are,
  with their `Content-Length`. If the storage connection breaks midway, the
  download now fails after it started (the client sees an incomplete response)
  instead of answering `500`. Access rules, `Content-Disposition` and
  `Cache-Control` are unchanged.

  **Upgrade:** nothing to do.

- New: `useQueries` loads several queries at once and returns their data in
  order, never undefined. Separate `useQuery` calls in one component load one
  after another, a full round trip each, because the first one suspends the
  component. With 5 queries and a 50 ms round trip, opening such a page takes
  about 120 ms instead of 340 ms. Every query in `api` has a new `.query()` for
  it, with the same arguments as `.useQuery()`. Errors, `NOT_FOUND`, the
  redirect to `/login`, polling and refetching work as with `useQuery`; an
  error shows as soon as one query fails.

  **Upgrade:** nothing to do: existing pages keep working unchanged. Optional,
  for faster pages:

  1. List the files with several queries:
     `grep -rc "useQuery(" web/app web/components --include="*.tsx" | grep -v ":[01]$"`
  2. In each, look for one component (or hook) that calls `useQuery` two or
     more times. One call in each of several components is fine: those already
     load at the same time.
  3. Take the calls whose input and options don't use another query's result,
     and replace them with one call. Keep the order and the arguments:

     ```tsx
     // before
     const { projects } = api.projects.list.useQuery({ q });
     const stats = api.projects.stats.useQuery(null, { refetchInterval: 5000 });

     // after, with `useQueries` imported from "northstack"
     const [{ projects }, stats] = useQueries(
       api.projects.list.query({ q }),
       api.projects.stats.query(null, { refetchInterval: 5000 }),
     );
     ```

  4. Leave a query whose input needs another one's data as a `useQuery` after
     it. Also leave queries after a check that must stop them, such as
     `if (!me) notFound()`: in `useQueries` they are sent anyway.

- After a login, logout or switch of organization, nothing of the previous user
  or organization shows any more. In 0.4.0 and earlier, a page visited before the
  change could show the previous user's or organization's data until it had
  loaded again, and for as long as it stayed open if the new user wasn't allowed
  to load it; other open tabs kept showing the old data too. Now all loaded data
  is forgotten before `onSuccess` runs, the page on screen shows `loading.tsx`
  and loads again, and other tabs follow. `mutateAsync` and `.call` of these
  mutations no longer wait until the page has loaded again.

  **Upgrade:** with the built-in `api.auth.*` and `api.orgs.*`, nothing to do.
  If the app has its own login, logout or switch of user or organization, import
  `sessionChanged` from `"northstack"` and call `sessionChanged();` in the
  `onSuccess` of each of those mutations, before `navigate(...)`.

- A query that failed is asked again the next time the user visits the page. In
  0.4.0 and earlier, a page whose first load failed (a server error, a dropped
  connection, `NOT_FOUND`, `UNAUTHORIZED`) kept showing that error on later
  visits without asking the server, until a reload or 5 minutes without a visit.
  That could also keep a user on `/login` after logging in. An error or
  `UNAUTHORIZED` from a query in a `layout.tsx` now also shows `error.tsx` or
  leads to `/login`; before, the whole page went blank.

  **Upgrade:** nothing to do.

- `just check` warns about foreign keys without an index, and the guide shows
  the right index for lists in an organization. The guide's earlier advice (an
  index that matches the `ORDER BY`) made SQLite read other organizations' rows
  to find one organization's list. A missing index also makes each delete of an
  organization, user or file read the whole table while other writes wait. The
  warning doesn't fail the check.

  **Upgrade:**
  1. Run `just check` and read the `warning:` lines after `ok   gen-db`. Each
     names a column and prints a `CREATE INDEX` line.
  2. Run `just migration add_foreign_key_indexes` and put those lines in the new
     file. If the app lists the table's rows filtered by that column, the
     columns after it must be the list's `ORDER BY` columns, in the same order
     and direction: `(org_id, created_at DESC, id DESC)` for `WHERE org_id = $1
     ORDER BY created_at DESC, id DESC`.
  3. Look at the other lists that filter by `org_id` or `user_id` too (in
     `server/src/features/*/db.rs`): the check can't see an index that has the
     filter column but lacks the sort columns. Give those an index like the one
     in step 2.
  4. In the same migration, `DROP INDEX` an old index with only the `ORDER BY`
     columns (like `(created_at DESC, id DESC)`) if no list without that filter
     uses it.
  5. Run `just check` again; the warnings are gone. On a large table the
     migration takes a few seconds and other writes wait, so deploy it at a
     quiet time.

- Logins, signups and password changes no longer wait for the app's CPU work.
  Passwords were hashed on the same threads as `northstack::cpu::spawn`, so a
  report that took 10 s on a server with 2 cores made every login take 10 s, and
  one task that uses `par_iter` held up logins on any number of cores. Password
  hashing no longer uses that pool: it has as many threads of its own, but at
  most 4, because each hash in progress takes about 19 MB of memory. When CPU
  work and many logins run at the same time, they now share the cores instead of
  taking turns.

  **Upgrade:** nothing to do. `CPU_THREADS` still sets the size of the
  `cpu::spawn` pool. With more than 5 cores, a burst of logins takes a bit longer
  than before, and less memory.

- Uploads and backups to S3 no longer block other requests while the file is
  hashed for the signature: from 64 KB that happens on a blocking thread instead
  of a runtime thread. On a server with one core, a 25 MB upload could stop
  every other request for 0.1 s or more, and a backup for as long as it took to
  hash the whole database. Files uploaded through `POST /files` and backups are
  also no longer copied in memory before they are stored, so a backup needs
  about half as much.

  **Upgrade:** nothing to do.

- Tables that were nearly empty at the last clean shutdown keep using their
  indexes when they grow quickly. SQLite saved "this table has 1 row" and then
  read whole tables, for up to about 30 minutes after a launch or an import:
  the session lookup of every signed-in request, the job claim, and app queries
  alike. `northstack::db::connect` now makes saved statistics (`sqlite_stat1`)
  say at least 100 rows; those of bigger tables are unchanged.

  **Upgrade:** nothing to do. Existing databases are corrected when the app
  opens them.

## 0.4.0

- Built-in realtime server push via Server-Sent Events (`App::realtime(Realtime::new())`):
  adds `GET /events` (fail-closed `401` when `App::auth` is enabled unless
  `Realtime::allow_anonymous()` is set, with `X-Accel-Buffering: no`,
  non-compressed streaming, keepalives, lag `resync`, and clean SIGTERM
  shutdown), `ctx.realtime()` in RPC procedures, `Realtime::{invalidate,
  invalidate_many, invalidate_user, invalidate_user_many, invalidate_org,
  invalidate_org_many, publish, publish_user, publish_org, subscribers}`, and
  the `useRealtime` hook (`useRealtime(opts?)` for live query invalidation and
  `useRealtime(event, handler, opts?)` for named server events) plus
  `RealtimeStatus`, `RealtimeEvent`, and `RealtimeOptions` in `"northstack"`
  (with automatic TanStack Query invalidation, reconnect resync, and automatic
  stream reconnect after auth/org session mutations). Also proxies `/events` in
  `web/vite.config.ts` during `just dev` and enables live multi-tab sync in the
  example notes app.

  **Upgrade:** if you enable `App::realtime` during `just dev`, add
  `"/events": api` to `server.proxy` in `web/vite.config.ts`. Otherwise nothing
  to do.

## 0.3.0

- Updated `GUIDE.md`, crate `README.md`, and app template docs (`AGENTS.md`,
  `README.md`) to document the full batteries-included stack and all `/_admin`
  capabilities (fail-closed auth, password reset, file controls, pending
  invites, queue/mailbox hygiene, backup downloads, read-only SQLite explorer,
  and audit log).

  **Upgrade:** nothing to do.

- Expanded `/_admin` with 8 built-in operations & inspection features:
  - **Set / reset user password** (`POST /_admin/api/users/{id}/password`) in
    the User sheet, with one-click password generation and optional session
    revocation.
  - **File visibility toggle & delete** (`POST /_admin/api/files/{id}/visibility`
    and `POST /_admin/api/files/{id}/delete`, removing both the `northstack_files`
    row and the underlying `Storage` blob).
  - **Pending organization invites** (`GET /_admin/api/orgs/{id}/invites` and
    `POST /_admin/api/orgs/{id}/invites/{hash}/revoke`) in the Organization
    sheet.
  - **Sidebar sign-out button** (shown automatically when signed in with the
    admin token cookie, wired to `POST /_admin/api/logout`).
  - **Bulk queue & mailbox hygiene**: two-click confirm `Purge done` /
    `Clear dead` (`POST /_admin/api/jobs/purge`) and `Clear mailbox`
    (`POST /_admin/api/emails/clear`).
  - **Download backup snapshots** (`GET /_admin/api/backups/{id}/download`)
    directly from the Backups table.
  - **Read-only Database Table Explorer** (`Database` tab, `G D`,
    `GET /_admin/api/db/tables` and `GET /_admin/api/db/tables/{name}`) with
    app/system table grouping, live search, pagination, row inspector sheet,
    and automatic redaction of sensitive columns (`password_hash`, `token_hash`,
    `access_token`, `refresh_token`).
  - **Admin Activity / Audit Log** (`Activity` tab, `G A`,
    `GET /_admin/api/audit`, backed by `northstack_admin_audit` migration)
    recording actor, action, target, and detail for every mutating `/_admin`
    action.

  **Upgrade:** nothing to do.

- Create users and organizations directly from `/_admin` (`POST /_admin/api/users`
  and `POST /_admin/api/orgs`): `+ New user` (email, name, optional Argon2id
  password with one-click generator, optional initial org & role) and `+ New org`
  (name, auto-generated editable slug, optional initial owner) sheets in the
  Users & Orgs tab and `⌘K` command dialog.

  **Upgrade:** nothing to do.

- Fixed two CLI/codegen issues:
  - `dep_spec()` in the `northstack` CLI now recognizes `git` dependencies in
    `[workspace.dependencies]` (just like `path` dependencies) and parses the
    `version` key specifically in inline tables instead of taking the first
    quoted string.
  - `gen-ts` no longer emits unused transitive field-type imports into
    `web/northstack/procedures.ts` for container return/input types such as
    `Option<AuthSession>` or `Vec<T>`, and now imports generic type arguments
    for generic named types (e.g. `Page<Order>`), keeping TypeScript's
    `noUnusedLocals: true` green.

  **Upgrade:** nothing to do.

- Moved both `/_admin` and the `web/` app template to a clean **shadcn/ui Zinc**
  theme:
  - `/_admin` now uses standard shadcn/ui Zinc colors, subtle rounded cards,
    badges, dialogs, and sans-serif typography (light, dark, and system themes)
    with full-width responsive layouts, URL hash routing (`#overview`, `#jobs`,
    etc.), `/` search focus with inline clear buttons, focus-safe 5s live
    polling, actionable job ordering (`dead` → `running` → `queued` → `done`),
    soonest-first cron schedules with summary cards, newest-first full-height
    Mailbox with smart detected-link Open/Copy bar, quick file URL/download row
    actions, backup `app restore` CLI copy, grouped `⌘K` command dialog, and
    dirty-checked user/org edit sheets.
  - New apps created with `northstack new` come preconfigured with Tailwind CSS
    v4 (`@tailwindcss/vite`), `web/components.json`, `web/lib/utils.ts` (`cn`),
    core shadcn/ui primitives under `web/components/ui/` (`Button`, `Input`,
    `Textarea`, `Badge`, `Card`, `Label`, `Select`), and Zinc light/dark theme
    tokens in `web/app/styles.css` (preserved by `just remove-example`).

  **Upgrade:** `/_admin` updates automatically. Existing apps keep their current
  `web/` styling; to adopt Tailwind CSS + shadcn/ui in an existing app, run
  `cd web && bun add tailwindcss @tailwindcss/vite clsx tailwind-merge class-variance-authority lucide-react`,
  add `tailwindcss()` and the `@/` alias to `web/vite.config.ts` /
  `web/tsconfig.json`, and copy `web/components.json`, `web/lib/utils.ts`,
  `web/components/ui/`, and `web/app/styles.css`.

- User and organization management in `/_admin` (adds `blocked_at` /
  `blocked_reason` migration on `northstack_users`): click any user to edit
  profile, impersonate (1h session cookie), revoke sessions, block/unblock
  (immediately invalidates active sessions and blocks password/OAuth login), or
  delete; click any organization to edit name/slug, add/remove members, change
  roles, or delete.

  **Upgrade:** nothing to do.

- Redesigned `/_admin` ops console with a tight, `0px`-radius Rust/terminal UI:
  OLED-black dark mode & crisp light mode (`auto`/`light`/`dark`), ferric-rust
  `::` module breadcrumbs & active indicators, pinned TUI bottom statusline
  (live 5s polling, SQLite WAL telemetry, uptime, hotkeys), `⌘K` command
  palette (`G O/J/C/U/F/M/B`, `R`), unified hairline telemetry strip, job queue
  health bar, slide-over inspector drawers (`rustc`-style error diagnostics,
  syntax-highlighted JSON payloads, org member roles, file previews),
  split-pane Mailbox with sandboxed HTML preview, new **Files** tab with
  extension badges (`/_admin/api/files`), richer cron schedules with next-run
  countdowns (`/_admin/api/cron/details`), and org members API
  (`/_admin/api/orgs/{id}/members`).

  **Upgrade:** nothing to do.

- Faster local and CI builds: strip `cargo run` package env vars
  (`CARGO_MANIFEST_DIR`, `CARGO_PKG_*`, etc.) before CLI scripts run nested
  `cargo` commands (eliminating redundant `ring`/`rustls`/`northstack`
  rebuilds), enable `sqlx/sqlx-toml` on `northstack` so `cli` and `server`
  share one compiled dependency graph, scope `cargo sqlx prepare` to `server/`
  when no other workspace crate uses SQLx query macros and preserve source
  mtimes and `server` build fingerprints (across both classic and Cargo 1.94+
  `target/debug/build/<pkg>` layouts) across it, run `gen-ts` directly
  against the compiled binary, only trigger `server/build.rs` on `web/dist`
  changes in release builds, eagerly load layout modules and wrap same-route
  search/filter updates in React `startTransition` in the router (removing
  unnecessary Suspense fallback flashes on filter/search changes), install headless
  Chromium (`--only-shell`) in `just e2e` when running headless, overlap
  frontend/format (and optional `--e2e`) checks with Cargo lint/test in
  `just verify` / `just ci`, skip `rustdoc --test` when no workspace crate has
  runnable doctests, support `E2E_SKIP_BUILD=1` and faster readiness
  polling in `just e2e`, and optimize `.github/workflows/ci.yml` with `mold`,
  `CARGO_PROFILE_DEV_DEBUG=0`, multi-tier Rust caching with content-hashed
  mtime restoration, Playwright caching, and overlapped E2E.

  **Upgrade:** nothing to do.

- Flat ID-addressed file uploads and downloads (`App::files(Files::from_env())`):
  adds `northstack_files` migration, `POST /files`, `GET /files/{id}`, and
  `DELETE /files/{id}` HTTP routes, server-side `files::{put, meta, get, delete}`,
  and frontend `uploadFile`, `fileUrl`, `deleteFile`, and `UploadedFile` helpers
  in `"northstack"`. Blobs are stored flat in `Storage` under their UUIDv7 (no
  directories); when `App::auth` is enabled, private files are scoped to the
  active organization (B2B) or uploader (B2C when `org_id` is `NULL`). Also
  proxies `/files`, `/auth`, and `/_admin` in `web/vite.config.ts` during `just dev`.

  **Upgrade:** if you use `App::files`, OAuth (`/auth`), or `/_admin` during
  `just dev`, add `"/files": api`, `"/auth": api`, and `"/_admin": api` to
  `server.proxy` in `web/vite.config.ts`. Otherwise nothing to do.

- Built-in ops / admin dashboard (`App::admin(Admin::new())`) at `/_admin`:
  fail-closed by default (authorizes via `ADMIN_TOKEN`, `Admin::allow(|user| ...)`,
  or `Admin::allow_localhost()`), with views and actions for overview stats,
  jobs (inspect & retry dead jobs), cron triggers, users & orgs, captured
  mailbox, and on-demand backups.

  **Upgrade:** nothing to do.

- Built-in SQLite backups (`App::backups(BackupConfig::from_env())`): live
  `VACUUM INTO` snapshots uploaded to S3/local [`Storage`], retention pruning
  (`BACKUP_KEEP`), daily cron schedule (`BACKUP_SCHEDULE`), history in
  `northstack_backups`, and `app backup` / `app restore [--latest | <key>]`
  binary subcommands.

  **Upgrade:** nothing to do.

- Built-in file storage (`northstack::Storage`): local disk in development
  (`data/storage` / `STORAGE_DIR`) and pure-Rust AWS SigV4 S3-compatible object
  storage (`S3_BUCKET`, `S3_ENDPOINT`, `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY`,
  `S3_REGION`) with `put`, `get`, `delete`, `exists`, `list`, and `presign_get`.

  **Upgrade:** nothing to do.

- Password reset, password change, invite emails, and OAuth 2.0 login (Google /
  GitHub / custom providers): adds `northstack_accounts` and
  `northstack_verifications` migrations, `auth.requestPasswordReset`,
  `auth.resetPassword`, `auth.changePassword`, `auth.providers`, automatic
  invite email enqueueing in `orgs.invite`, and `GET /auth/oauth/{provider}` +
  callback routes via `Auth::oauth_google` / `oauth_github` / `oauth_from_env`.

  **Upgrade:** nothing to do.

- Built-in transactional email (`northstack::mail`): adds `northstack_emails`
  migration, `mail::enqueue` (delivered by the built-in `northstack.send_email`
  job), `Mailer` with local DB capture (dev/tests) plus Resend (`RESEND_API_KEY`)
  and HTTP webhook (`MAIL_WEBHOOK_URL`) transports, and `mail::sent(&pool)` for
  tests and the dev mailbox.

  **Upgrade:** nothing to do.

- Built-in organizations/workspaces (`Auth::new().organizations()`): adds
  `northstack_orgs`, `northstack_org_members`, and `northstack_org_invites`
  migrations, `active_org_id` on sessions, `ctx.org()`/`ctx.require_org()` and
  `org.require_role(...)`, and typed `orgs.list`/`orgs.create`/`orgs.setActive`/
  `orgs.members`/`orgs.updateRole`/`orgs.removeMember`/`orgs.invite`/
  `orgs.acceptInvite` procedures.

  **Upgrade:** nothing to do.

- Built-in authentication (`App::auth(Auth::new())`): adds `northstack_users`
  and `northstack_sessions` migrations, Argon2id password hashing on the CPU
  pool, database-backed `HttpOnly; SameSite=Lax` session cookies, `Origin` CSRF
  checks, typed `auth.signup`/`auth.login`/`auth.logout`/`auth.me` procedures,
  `ctx.user()`/`ctx.require_user()`, router redirect to `/login` on
  `UNAUTHORIZED`, and a cookie jar in `testing::Client`.

  **Upgrade:** nothing to do.

## 0.2.2

- `gen-db` only treats single-column `INTEGER PRIMARY KEY` as implicitly
  `NOT NULL` (composite integer primary keys now respect nullability); job
  completion/retry/dead updates now check the attempt number so a stale worker
  whose lease expired cannot overwrite a reclaimed attempt; `gen-ts` now writes
  into a staging directory and only updates changed files so `just check`
  doesn't disrupt a running Vite server or leave `web/northstack/` half-written.

  **Upgrade:** nothing to do.

- `App::run` now binds the HTTP listener before starting background workers and
  cron, and supports IPv6 `HOST` addresses (`::`, `::1`); `Cron::run` no longer
  skips consecutive 1-second slots or delays shutdown by 1 s; the missing-frontend
  404 message now points to `just build` / `just dev` instead of `just web`.

  **Upgrade:** nothing to do.

- The frontend router no longer crashes on malformed percent-encoded URLs or
  paths starting with `//`, and lets same-page `#hash` links scroll natively;
  the RPC client falls back cleanly when a non-2xx JSON response isn't an
  `RpcError`.

  **Upgrade:** nothing to do.

- `just check` now installs missing `web/node_modules` outside CI, finds
  Homebrew's keg-only `rustup` on macOS, and counts filtered diagnostic lines
  accurately; `just remove-example` only removes the example migration and
  reloads a running dev API with the rebuilt binary; `just migration` rejects
  an empty name.

  **Upgrade:** nothing to do.

- `just e2e` no longer reloads a running `just dev` API onto the e2e database
  or clobbers `PORT` (`db-reset` now accepts `--no-reload`).

  **Upgrade:** nothing to do.

## 0.2.1

- `northstack new` resolves the app's `Cargo.lock` before the first commit, so
  the first build no longer leaves `Cargo.lock` modified (which made
  `just upgrade` refuse to run).

  **Upgrade:** nothing to do.

## 0.2.0

- New apps' CI (`.github/workflows/ci.yml`) uses `actions/checkout@v7` and
  `actions/upload-artifact@v7`, which run on Node.js 24 (GitHub deprecated
  Node.js 20 for actions).

  **Upgrade:** in `.github/workflows/ci.yml`, replace `actions/checkout@v4`
  with `actions/checkout@v7` and `actions/upload-artifact@v4` with
  `actions/upload-artifact@v7`.

## 0.1.0

First release: the Rust server (RPC, background jobs, cron, SQLite), the React
frontend with folder routing and generated types, and the `northstack` CLI
(`new`, `check`, `dev`, `e2e`, `new-feature`, `upgrade`, database commands).

**Upgrade:** nothing to do.
