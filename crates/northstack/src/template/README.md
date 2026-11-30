# {{name}}

A [northstack](https://github.com/elitan/northstack) app: Rust (`axum`, `sqlx`)
on the server, React + Tailwind CSS v4 + shadcn/ui with folder routing in the
browser, typed RPC in between, and SQLite — shipped as one binary.

```sh
just dev        # api :3000 and Vite :5173, in the background
just check      # after every change (migrate, codegen, compile, typecheck)
just verify     # before committing (+ fmt, clippy, tests, build)
```

You need Rust, Bun and `just` (`brew install rustup bun just && rustup default stable`).

- [docs/northstack.md](docs/northstack.md): the framework guide (building a
  feature, auth & orgs, email, file uploads & S3, backups, `/_admin` dashboard,
  Tailwind/shadcn UI, database, testing, deploying).
- [AGENTS.md](AGENTS.md): the rules coding agents follow here.
- `just upgrade`: move to the latest northstack version.

Add more shadcn/ui components anytime from `web/`:

```sh
cd web && bunx shadcn@latest add dialog table dropdown-menu
```

Deploy: `docker build -t app .` gives one ~55 MB image with one binary; the
guide's "Running in production" has the details.
