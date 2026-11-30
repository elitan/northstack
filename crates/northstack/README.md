# northstack

**The batteries-included full-stack framework in one binary.**
Rust (`axum`, `sqlx`), React with Next.js-style folder routing + Tailwind CSS v4 & shadcn/ui, and SQLite — typed end to end from the database to the browser.

```sh
cargo install northstack --locked
northstack new my-app && cd my-app
just dev        # http://localhost:5173
```

## Batteries included

- **Typed end to end** — SQLite schema → generated Rust structs & enums (`gen-db`) → compile-time checked SQL (`sqlx`) → generated TypeScript `api.*` client & React hooks (`gen-ts`).
- **Auth & OAuth 2.0** — Argon2id passwords, `HttpOnly` sessions, CSRF protection, password reset, and Google / GitHub / custom OAuth 2.0.
- **Organizations & RBAC** — multi-tenant workspaces, `Owner` / `Admin` / `Member` roles, active org switching, and email invites.
- **Background jobs & Cron** — transactional SQLite job queue, retries with backoff, dead-letter queue, UTC cron schedules, and a dedicated CPU thread pool.
- **Transactional email** — job-queued delivery via Resend or webhooks, plus automatic local database capture in dev.
- **File uploads & S3 storage** — flat UUID-addressed `/files` with org/user access control, local disk in dev, and a pure-Rust S3 / R2 / Tigris / MinIO SigV4 client.
- **Automated live SQLite backups** — scheduled `VACUUM INTO` snapshots with S3/local retention, `app backup`, and `app restore --latest`.
- **Embedded `/_admin` dashboard** — live telemetry, jobs, cron, user & org lifecycle (create, edit, password reset, block, impersonate, invites), files, dev mailbox, read-only SQLite table explorer with secret redaction, backups, and an admin audit log.
- **Tailwind CSS v4 & shadcn/ui** — preconfigured in every new app with Zinc theme primitives ready in `web/components/ui/`.

This crate is both the framework (the library your app's server depends on) and the `northstack` CLI. An app pins one exact version in `Cargo.toml`; `just upgrade` moves it to a newer release and prints the upgrade notes.

Documentation: [GUIDE.md](GUIDE.md) (written into every app as `docs/northstack.md`) and <https://github.com/elitan/northstack>.
