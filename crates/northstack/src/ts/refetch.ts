import type { Query } from "@tanstack/react-query";
import { queryClient } from "./react";

/** At most one refetch per query starts every ROUND ms because of `changed`. */
const ROUND = 250;
/** A refetch that hangs this long while a newer change waits is restarted. If that one hangs too, it gets twice as long, and so on. */
const PATIENCE = 10_000;
const MAX_PATIENCE = 60_000;

type Progress = {
  /** Something changed after the latest fetch started, so it may have read the old data. */
  behind: boolean;
  /** When the latest fetch started. */
  started: number;
  /** How long it may hang: PATIENCE, more after hangs in a row. */
  patience: number;
  timer: ReturnType<typeof setTimeout> | undefined;
  /** When `timer` should fire. */
  due: number;
};

const progress = new WeakMap<Query, Progress>();

function progressOf(query: Query): Progress {
  let p = progress.get(query);
  if (!p) {
    p = { behind: false, started: -Infinity, patience: PATIENCE, timer: undefined, due: 0 };
    progress.set(query, p);
  }
  return p;
}

/**
 * Refetch the queries on the page that match: `"notes"`, `"notes.list"`, or
 * `"*"` for all. For changes made elsewhere, however fast they come. Per
 * query, a change is fetched at once and changes close together share a fetch.
 * A new change doesn't cancel the fetch in flight (when changes come faster
 * than the round trip, none would ever finish); one more follows it, so the
 * page keeps updating and ends with the final data.
 */
export function changed(keys: string[]): void {
  const cache = queryClient.getQueryCache();
  const queries = keys.flatMap((key) =>
    cache.findAll(key === "" || key === "*" ? undefined : { queryKey: key.split(".") }),
  );
  for (const query of new Set(queries)) {
    const p = progressOf(query);
    p.behind = true;
    plan(query, p);
  }
}

/** Schedule the fetch this query needs next, if any. */
function plan(query: Query, p: Progress): void {
  if (!p.behind) return;
  // Also when a fetch that read old data just marked it fresh. If the query
  // isn't on the page, this makes it refetch when it is again.
  query.invalidate();
  const next = p.started + (isFetching(query) ? p.patience : ROUND);
  // Keep a timer that is right already: in a hidden tab Firefox delays every new
  // one by a second, so with steady changes a timer set again each time never fires.
  if (p.timer !== undefined && p.due === next) return;
  clearTimeout(p.timer);
  p.due = next;
  // Always a timer, so events that arrive in one chunk share the fetch.
  p.timer = setTimeout(() => {
    p.timer = undefined;
    if (!p.behind || !query.isActive() || query.isStatic()) return;
    const cancelRefetch = isFetching(query);
    if (cancelRefetch) p.patience = Math.min(p.patience * 2, MAX_PATIENCE);
    query.fetch(undefined, { cancelRefetch }).catch(() => {}); // the query's state has the error
  }, Math.max(0, next - performance.now()));
}

function isFetching(query: Query): boolean {
  return query.state.fetchStatus !== "idle";
}

queryClient.getQueryCache().subscribe((event) => {
  if (event.type !== "updated" || event.action.type === "invalidate") return;
  const p = progressOf(event.query);
  if (event.action.type === "success" && !event.action.manual) p.patience = PATIENCE;
  if (event.action.type === "fetch") {
    p.behind = false;
    p.started = performance.now();
  } else if (!isFetching(event.query)) {
    plan(event.query, p); // the fetch succeeded, failed or was cancelled
  }
});
