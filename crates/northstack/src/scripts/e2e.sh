#!/usr/bin/env bash
# `northstack e2e` (`just e2e`): browser smoke tests against the real binary.
# Runs in the app root; $NORTHSTACK is the northstack CLI.
#
# Builds the frontend, embeds it in the server binary, starts that binary on
# E2E_PORT (default 3100) with its own database (target/e2e/app.db, reset each run),
# then runs Playwright (web/e2e/*.spec.ts) in headless Chromium.
#
#   just e2e                  all tests
#   just e2e notes            only files matching "notes" (args go to Playwright)

set -euo pipefail
: "${NORTHSTACK:?run this through the northstack CLI}"

if ! command -v cargo >/dev/null && [[ -x /opt/homebrew/opt/rustup/bin/cargo ]]; then
  export PATH="/opt/homebrew/opt/rustup/bin:$PATH"
fi
die() { echo "error: $*" >&2; exit 1; }
: "${DATABASE_URL:?DATABASE_URL is not set (run 'just dev' once, or set it)}"
E2E_DB="sqlite:target/e2e/app.db"
E2E_PORT_NUM="${E2E_PORT:-3100}"
export E2E_URL="http://localhost:$E2E_PORT_NUM"
LOG=target/e2e/app.log
mkdir -p target/e2e

(exec 3<>"/dev/tcp/localhost/$E2E_PORT_NUM") 2>/dev/null && die "port $E2E_PORT_NUM is in use (set E2E_PORT)"

if [[ "${E2E_SKIP_BUILD:-0}" != "1" ]]; then
  echo "build    frontend + binary"
  (cd web && bun run --silent build >/dev/null) || die "frontend build failed (run 'just check')"
  cargo build -q -p server --bin app
  # Downloads headless Chromium on the first run; a no-op after that.
  PW_ARGS=(chromium --only-shell)
  for a in "$@"; do
    case "$a" in --headed|--ui|--debug) PW_ARGS=(chromium) ;; esac
  done
  (cd web && bunx playwright install "${PW_ARGS[@]}" >/dev/null)
fi
# Compile against the dev database (sqlx checks queries); run against the e2e one.
DATABASE_URL="$E2E_DB" "$NORTHSTACK" db-reset --no-reload >/dev/null

echo "start    $E2E_URL (log: $LOG)"
DATABASE_URL="$E2E_DB" PORT="$E2E_PORT_NUM" RUST_LOG=warn "${CARGO_TARGET_DIR:-target}/debug/app" >"$LOG" 2>&1 &
APP=$!
trap 'kill $APP 2>/dev/null || true; wait $APP 2>/dev/null || true' EXIT
for _ in $(seq 1 600); do
  curl -fs "$E2E_URL/readyz" >/dev/null && break
  kill -0 $APP 2>/dev/null || { cat "$LOG" >&2; die "the app exited on start"; }
  sleep 0.05
done
curl -fs "$E2E_URL/readyz" >/dev/null || { cat "$LOG" >&2; die "the app didn't become ready"; }

echo "test     playwright"
if ! (cd web && bunx playwright test "$@"); then
  echo
  echo "app log (last 30 lines of $LOG):"
  tail -30 "$LOG"
  echo
  echo "how to fix: A page doesn't behave as the test expects. Read the failure above;"
  echo "a trace is in web/test-results/ ('cd web && bunx playwright show-trace <file>')."
  echo "Fix the app, or update web/e2e/ if the behavior changed on purpose."
  exit 1
fi
