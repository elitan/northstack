#!/usr/bin/env bash
# `northstack check` (`just check`): the one command agents run. Regenerates
# everything in the right order and checks it, printing only what failed and how
# to fix it. Runs in the app root; $NORTHSTACK is the northstack CLI.
#
#   check           fast loop: migrate, gen-db, compile, gen-ts, typecheck
#   check --full    + format, lint, tests, offline query cache, frontend build
#   check --ci      like --full, but verifies generated files instead of
#                              writing them (fails if someone forgot to regenerate)
#   --no-reload                don't restart the running dev server
#
# If the dev server is running (`just dev`), a passing check restarts the api
# with the new binary and returns only once it is ready, so whatever you call
# or open next runs the code you just wrote.
#
# Exit code 0 means everything passed.

set -uo pipefail
: "${NORTHSTACK:?run this through the northstack CLI}"

# Homebrew's rustup is keg-only; find it even if it isn't on PATH.
if ! command -v cargo >/dev/null && [[ -x /opt/homebrew/opt/rustup/bin/cargo ]]; then
  export PATH="/opt/homebrew/opt/rustup/bin:$PATH"
fi

MODE="check"
RELOAD=1
RUN_E2E=0
for arg in "$@"; do
  case "$arg" in
    --full) MODE="full" ;;
    --ci) MODE="ci"; RELOAD=0 ;;
    --e2e) RUN_E2E=1 ;;
    --no-reload) RELOAD=0 ;;
    *) echo "unknown argument: $arg" >&2; exit 2 ;;
  esac
done

# .env is already loaded by the CLI (without overriding variables already set).
export CARGO_TERM_COLOR=never NO_COLOR=1

LOG="$(mktemp)"
BG_DIR="$(mktemp -d)"
cleanup() {
  local pids; pids=$(jobs -p 2>/dev/null || true)
  [[ -n "$pids" ]] && kill $pids 2>/dev/null || true
  wait 2>/dev/null || true
  [[ -L server/.sqlx ]] && rm -f server/.sqlx
  rm -f "$LOG"
  rm -rf "$BG_DIR"
}
trap cleanup EXIT
START=$(date +%s)
STEP_NO=0

report_fail() {
  local name="$1" hint="$2" elapsed="$3" log="$4"
  printf 'FAIL %-10s %ss\n\n' "$name" "$elapsed"
  # Keep the output short: diagnostics only, no progress noise.
  local filtered
  filtered=$(grep -vE '^\s*(Compiling|Checking|Finished|Running|Downloaded|Downloading|Updating|Blocking|Locking|Adding|warning: unused manifest)' "$log" \
    | grep -vE '^\s*$' || true)
  printf '%s\n' "$filtered" | head -n 80
  local lines; lines=$(printf '%s\n' "$filtered" | wc -l | tr -d ' ')
  [[ $lines -gt 80 ]] && echo "... ($lines lines total; showing the first 80)"
  printf '\nhow to fix: %s\n' "$hint"
  printf '\nFAILED at step %d (%s) after %ss\n' "$STEP_NO" "$name" "$(( $(date +%s) - START ))"
  exit 1
}

# step <name> <hint> <command...>
step() {
  local name="$1" hint="$2"; shift 2
  STEP_NO=$((STEP_NO + 1))
  local t0=$(date +%s)
  if "$@" >"$LOG" 2>&1; then
    printf 'ok   %-10s %ss\n' "$name" "$(( $(date +%s) - t0 ))"
  else
    report_fail "$name" "$hint" "$(( $(date +%s) - t0 ))" "$LOG"
  fi
}

# bg_start <name> <command...> / bg_wait <name> <hint>: overlap non-Cargo steps
# (tsc, vite, rustfmt --check) with Cargo lint so they add zero wall-clock time.
bg_start() {
  local name="$1"; shift
  (
    local t0=$(date +%s) rc=0
    "$@" >"$BG_DIR/$name.log" 2>&1 || rc=$?
    printf '%s %s\n' "$rc" "$(( $(date +%s) - t0 ))" >"$BG_DIR/$name.meta"
  ) &
  eval "BG_PID_${name}=$!"
}

bg_wait() {
  local name="$1" hint="$2" pid
  eval "pid=\$BG_PID_${name}"
  wait "$pid" || true
  STEP_NO=$((STEP_NO + 1))
  local rc elapsed
  read -r rc elapsed <"$BG_DIR/$name.meta"
  if [[ "$rc" == "0" ]]; then
    printf 'ok   %-10s %ss\n' "$name" "$elapsed"
  else
    report_fail "$name" "$hint" "$elapsed" "$BG_DIR/$name.log"
  fi
}

# The server embeds web/dist; it must exist before the first compile (the
# frontend build fills it). build.rs also creates it, but only when it runs.
mkdir -p web/dist

CI_FLAG=""
[[ $MODE == "ci" ]] && CI_FLAG="--check"

northstack() { "$NORTHSTACK" "$@"; }
app() { "${CARGO_TARGET_DIR:-target}/debug/app" "$@"; }

step migrate \
  "Fix the migration SQL. Never edit a migration that was already applied; add a new one. In development, 'just db-reset' starts over." \
  northstack migrate

step gen-db \
  "Rust types are generated from the database into server/src/db/schema.rs (and column types for the sqlx macros into server/sqlx.toml). In CI: run 'just check' locally and commit both. For unsupported types, change the column's declared type." \
  northstack gen-db $CI_FLAG
# Warnings (a foreign key without an index) don't fail the check; show them.
sed -n '/^warning: /,$p' "$LOG"

step compile \
  "Fix the errors above. 'error returned from database' means a query doesn't match the schema; the current schema is in server/src/db/schema.rs. 'no built-in mapping found' means a computed column (count, sum, CASE, a subquery) needs its type: 'count(*) AS \"total!: i64\"' (! = never null)." \
  cargo build -q -p server --bin app --message-format short

step gen-ts \
  "TypeScript types are generated from Rust into web/northstack. In CI: run 'just check' locally and commit the changes." \
  app gen-ts $CI_FLAG

if [[ $MODE != "ci" && ! -d web/node_modules ]]; then
  install_web() { (cd web && bun install --silent); }
  step deps \
    "Installing frontend dependencies failed. Run 'cd web && bun install' to see why." \
    install_web
fi

typecheck() {
  (cd web && bunx tsc -b --pretty false)
}
web_build() {
  (cd web && bunx vite build --logLevel error)
}
web_build_and_e2e() {
  (cd web && bunx vite build --logLevel error) &&
    E2E_SKIP_BUILD=1 "$NORTHSTACK" e2e
}

if [[ $MODE == "check" ]]; then
  step typecheck \
    "The frontend no longer matches the API. Current API types: web/northstack/types/ and web/northstack/procedures.ts. Update the React code; never edit generated files." \
    typecheck

  if [[ $RELOAD == 1 && -f .dev/active ]]; then
    step reload \
      "The api compiled but crashed on startup. Read the log lines above (full log: .dev/api.log), fix, and run 'just check' again." \
      "$NORTHSTACK" dev reload
  fi

  printf '\nall checks passed in %ss (run with --full before committing)\n' "$(( $(date +%s) - START ))"
  exit 0
fi

# Overlap read-only / frontend checks (and optional e2e) with Cargo lint/test
# since none of them contend on Cargo's target/ lock or target/debug/app.
bg_start typecheck typecheck
if [[ $RUN_E2E == 1 ]]; then
  bg_start e2e web_build_and_e2e
else
  bg_start build web_build
fi
if [[ $MODE == "ci" ]]; then
  bg_start format cargo fmt --all --check
else
  step format "rustfmt failed; fix the syntax error above." cargo fmt --all
fi

step lint \
  "Fix the clippy findings above. Warnings are errors." \
  cargo clippy -q --workspace --all-targets --message-format short -- -D warnings

bg_wait typecheck \
  "The frontend no longer matches the API. Current API types: web/northstack/types/ and web/northstack/procedures.ts. Update the React code; never edit generated files."
if [[ $MODE == "ci" ]]; then
  bg_wait format "Run 'just fmt' and commit."
fi

if [[ $RELOAD == 1 && -f .dev/active ]]; then
  step reload \
    "The api compiled but crashed on startup. Read the log lines above (full log: .dev/api.log), fix, and run 'just check' again." \
    "$NORTHSTACK" dev reload
fi

# `cargo test --workspace` always spawns `rustdoc --test` for every library
# crate even when all doc blocks are `ignore` or non-Rust, which adds 10s+ on
# Rust 1.95+. Include `--doc` whenever any workspace source contains a runnable
# or compileable doctest (or block/attribute doc comment); otherwise run
# `--lib --bins --tests`.
has_doctests() {
  local files=() f
  while IFS= read -r f; do
    files+=("$f")
  done < <(find . -path './target' -prune -o -path '*/node_modules' -prune -o -path '*/src/*' -name '*.rs' -print 2>/dev/null)
  [[ ${#files[@]} -eq 0 ]] && return 1
  awk '
    FNR == 1 { in_fence = 0 }
    /^[[:space:]]*\/(\*\*|\*!)/ || /#\[!?doc[[:space:]]*=/ { found = 1; exit }
    /^[[:space:]]*\/\/[\/!][[:space:]]*(```|~~~)/ {
      if (!in_fence) {
        in_fence = 1
        tag = $0
        sub(/^[[:space:]]*\/\/[\/!][[:space:]]*(```|~~~)[[:space:]]*/, "", tag)
        sub(/[[:space:]]*$/, "", tag)
        if (tag !~ /(^|,)ignore(,|$)/ && tag !~ /^(text|plain|sql|sh|bash|shell|zsh|json|toml|yaml|yml|ts|tsx|js|jsx|html|css|http|md|markdown|diff|console|env|dockerfile)$/) {
          found = 1; exit
        }
      } else {
        in_fence = 0
      }
    }
    END { exit !found }
  ' "${files[@]}"
}

TEST_ARGS=(--workspace)
if ! has_doctests; then
  TEST_ARGS+=(--lib --bins --tests)
fi

step test \
  "A test failed. Read the assertion above, fix the code (or the test if the behavior change is intended)." \
  cargo test -q "${TEST_ARGS[@]}"

# The offline query cache (.sqlx/) is built against a freshly migrated
# database, never the dev one: sqlx records some types from the rows it finds
# (an empty table and one with data can give different files), and CI checks
# it against an empty database.
#
# `cargo sqlx prepare` touches target root `.rs` mtimes to force macro
# re-expansion. When only `server/` uses `sqlx::query*!` macros (the standard
# northstack layout, including this framework repo), run `cargo sqlx prepare`
# inside `server/` via a temporary `.sqlx -> ../.sqlx` symlink so unrelated
# workspace crates (`crates/northstack`, `cli`) and their tests aren't dirtied
# or re-checked. Fall back to `--workspace` if another workspace crate adds
# compile-time SQLx macros, and always restore touched root mtimes afterward.
sqlx_cache() {
  local target_dir="${CARGO_TARGET_DIR:-target}"
  local db="$target_dir/sqlx-prepare.db"
  mkdir -p "$(dirname "$db")"
  rm -f "$db" "$db-wal" "$db-shm"
  local abs_db; abs_db="$(cd "$(dirname "$db")" && pwd)/$(basename "$db")"
  local ts_dir; ts_dir="$(mktemp -d)"
  local tracked=() f i=0
  for f in server/build.rs server/src/lib.rs server/src/main.rs server/src/bin/*.rs server/tests/*.rs server/tests/*/main.rs \
           cli/src/main.rs crates/*/build.rs crates/*/src/lib.rs crates/*/src/main.rs crates/*/src/bin/*.rs crates/*/tests/*.rs crates/*/tests/*/main.rs; do
    if [[ -f "$f" ]]; then
      touch -r "$f" "$ts_dir/$i"
      tracked+=("$f")
      i=$((i + 1))
    fi
  done

  local server_only=1
  if [[ -d server ]]; then
    local manifest dir
    for manifest in */Cargo.toml crates/*/Cargo.toml; do
      [[ -f "$manifest" ]] || continue
      dir="$(dirname "$manifest")"
      [[ "$dir" == "server" ]] && continue
      if grep -rhE --include='*.rs' 'sqlx::query(_as|_scalar)?!' "$dir/src" "$dir/tests" 2>/dev/null \
           | grep -qvE '^\s*//'; then
        server_only=0
        break
      fi
    done
  else
    server_only=0
  fi

  # `cargo sqlx prepare` touches server/build.rs and server/src/lib.rs to force
  # proc-macro re-expansion, overwriting server's fingerprints and libserver.rmeta
  # with newer timestamps than `app`, clippy, and test binaries we just built
  # (and on Cargo 1.94+ replacing target/debug/build/server/<hash>/out/*.rlib).
  # Snapshot server's debug metadata/fingerprints first and restore afterward so
  # the next compile/lint/test stays fresh (and cached CI builds stay warm).
  local snap_dir=""
  local dbg_dir="$target_dir/debug"
  if [[ $server_only == 1 && ( -d "$dbg_dir/.fingerprint" || -d "$dbg_dir/build/server" ) ]]; then
    snap_dir="$(mktemp -d)"
    if [[ -d "$dbg_dir/build/server" ]]; then
      cp -a "$dbg_dir/build/server" "$snap_dir/build_server"
    fi
    if [[ -d "$dbg_dir/.fingerprint" ]]; then
      mkdir -p "$snap_dir/.fingerprint" "$snap_dir/build" "$snap_dir/deps"
      local fp hash dep
      for fp in "$dbg_dir/.fingerprint"/server-*; do
        [[ -e "$fp" ]] || continue
        cp -a "$fp" "$snap_dir/.fingerprint/"
        hash="${fp##*-}"
        [[ -e "$dbg_dir/build/server-$hash" ]] && cp -a "$dbg_dir/build/server-$hash" "$snap_dir/build/"
        for dep in "$dbg_dir/deps/libserver-$hash.rmeta" "$dbg_dir/deps/server-$hash.d"; do
          [[ -e "$dep" ]] && cp -a "$dep" "$snap_dir/deps/"
        done
      done
    fi
  fi

  local rc=0
  if ! DATABASE_URL="sqlite:$abs_db" "$NORTHSTACK" migrate >/dev/null; then
    rc=$?
  elif [[ $server_only == 1 && ! -e server/.sqlx ]]; then
    # In write mode, ensure root .sqlx exists so the symlink target is valid.
    if [[ "${1:-}" != "--check" ]]; then
      mkdir -p .sqlx
    fi
    ln -s ../.sqlx server/.sqlx
    (cd server && DATABASE_URL="sqlite:$abs_db" cargo sqlx prepare "$@" -- --all-targets) || rc=$?
    rm -f server/.sqlx
  else
    DATABASE_URL="sqlite:$abs_db" cargo sqlx prepare --workspace "$@" -- --all-targets || rc=$?
  fi

  if [[ -n "$snap_dir" ]]; then
    if [[ -d "$snap_dir/build_server" ]]; then
      rm -rf "$dbg_dir/build/server"
      mv "$snap_dir/build_server" "$dbg_dir/build/server"
    fi
    if [[ -d "$snap_dir/.fingerprint" ]]; then
      local p base
      for p in "$snap_dir/.fingerprint"/*; do
        [[ -e "$p" ]] || continue
        base="$(basename "$p")"
        rm -rf "$dbg_dir/.fingerprint/$base"
        cp -a "$p" "$dbg_dir/.fingerprint/$base"
      done
      for p in "$snap_dir/build"/*; do
        [[ -e "$p" ]] || continue
        base="$(basename "$p")"
        rm -rf "$dbg_dir/build/$base"
        cp -a "$p" "$dbg_dir/build/$base"
      done
      for p in "$snap_dir/deps"/*; do
        [[ -e "$p" ]] || continue
        cp -a "$p" "$dbg_dir/deps/"
      done
    fi
    rm -rf "$snap_dir"
  fi

  for i in "${!tracked[@]}"; do
    touch -r "$ts_dir/$i" "${tracked[$i]}"
  done
  rm -rf "$ts_dir"
  return "$rc"
}
if [[ $MODE == "ci" ]]; then
  step sqlx-cache "The offline query cache (.sqlx/) is stale. Run 'just verify' locally and commit .sqlx/." \
    sqlx_cache --check
else
  step sqlx-cache "Refreshing .sqlx/ failed; make sure sqlx-cli is installed." \
    sqlx_cache
fi

if [[ $RUN_E2E == 1 ]]; then
  bg_wait e2e "The frontend build or browser E2E tests failed; see the output above."
else
  bg_wait build "The frontend build failed; see the error above."
fi

printf '\nall checks passed in %ss\n' "$(( $(date +%s) - START ))"
