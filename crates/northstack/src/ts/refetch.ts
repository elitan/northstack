import { focusManager, type Query, type QueryClient } from "@tanstack/react-query";

/** At most one refetch per query starts every ROUND ms because of changes made elsewhere. */
const ROUND = 250;
/** A refetch that hangs this long while newer changes wait is restarted (then twice as long, and so on). */
const PATIENCE = 10_000;
/** Longest pause between attempts while the server keeps failing. */
const MAX_BACKOFF = 30_000;

/** What the screen knows about one query, as numbers of the changes announced so far. */
type Progress = {
  /** The last change announced for this query. */
  change: number;
  /** The last change announced when the running (or latest) fetch started. */
  reading: number;
  /** The last change known to be in the data. */
  shown: number;
  /** When the latest fetch started. */
  started: number;
  /** Don't start before this: waiting for our own mutation, or backing off. */
  notBefore: number;
  patience: number;
  failures: number;
  timer: ReturnType<typeof setTimeout> | undefined;
};

/**
 * Refetches queries after changes made elsewhere (`GET /events`), however fast
 * they come. Per query: a change is fetched at once, changes that arrive close
 * together share a fetch, and a fetch isn't cancelled because of a new change
 * (unless it hangs: PATIENCE); it is followed by one more, since it may have
 * read the old data. So the page keeps updating under load, and always ends
 * with the final data.
 * Hidden pages only mark queries stale; they refetch when shown.
 */
export function createRefetcher(client: QueryClient, isTransient: (error: unknown) => boolean) {
  const cache = client.getQueryCache();
  const progress = new WeakMap<Query, Progress>();
  let changes = 0;
  let mutations = 0;
  /** When a mutation of this page was last answered, and the last change the server had announced then. */
  let answered = { instance: "", change: 0, time: 0 };

  function progressOf(query: Query): Progress {
    let p = progress.get(query);
    if (!p) {
      p = { change: 0, reading: 0, shown: 0, started: -Infinity, notBefore: 0, patience: PATIENCE, failures: 0, timer: undefined };
      progress.set(query, p);
    }
    return p;
  }

  /** Do what this query needs next, if anything. Safe to call at any time. */
  function plan(query: Query, p: Progress): void {
    clearTimeout(p.timer);
    if (p.shown === p.change) return;
    const fetching = query.state.fetchStatus !== "idle";
    if (fetching && p.reading === p.change) return;
    // A fetch that read old data has just marked the query fresh: undo that, so
    // it's refetched when it is next on screen (a new mount, or the page shown).
    if (!fetching) query.invalidate();
    if (!onScreen(query)) return;
    const at = fetching ? p.started + p.patience : Math.max(p.started + ROUND, p.notBefore);
    // Always a timer, so events that arrive in one chunk share the fetch.
    p.timer = setTimeout(() => start(query, p), Math.max(0, at - performance.now()));
  }

  function start(query: Query, p: Progress): void {
    if (!onScreen(query)) return;
    const fetching = query.state.fetchStatus !== "idle";
    if (fetching) {
      if (p.reading === p.change) return;
      p.patience *= 2;
    }
    query.fetch(undefined, { cancelRefetch: fetching }).catch(() => {}); // the listener below handles errors
  }

  cache.subscribe((event) => {
    if (event.type !== "updated") return;
    const { query, action } = event;
    const p = progressOf(query);
    if (action.type === "fetch") {
      p.reading = p.change;
      p.started = performance.now();
      return;
    }
    if (action.type === "success") {
      if (action.manual) return;
      p.shown = p.reading;
      p.failures = 0;
    } else if (action.type === "error") {
      if (isTransient(action.error)) {
        p.notBefore = performance.now() + Math.min(MAX_BACKOFF, 1000 * 2 ** p.failures++);
      } else {
        p.shown = p.reading; // the server's answer, e.g. NOT_FOUND
      }
    } else if (action.type !== "setState") {
      return; // setState: a fetch was cancelled because its page went away
    }
    plan(query, p);
  });

  // TanStack refetches stale queries when the page is shown; this covers those
  // that were still fetching.
  focusManager.subscribe(() => {
    for (const query of cache.getAll()) plan(query, progressOf(query));
  });

  return {
    /**
     * Something changed elsewhere: `"notes"`, `"notes.list"`, or `"*"` for
     * everything. `at` is the change's number (see `mutating`).
     */
    changed(keys: string[], at?: string): void {
      changes += 1;
      const now = performance.now();
      const { instance, change } = parseAt(at);
      const beforeAnswer = instance === answered.instance && change <= answered.change;
      const queries = new Set(
        keys.flatMap((key) =>
          cache.findAll(key === "" || key === "*" ? undefined : { queryKey: key.split(".") }),
        ),
      );
      for (const query of queries) {
        const p = progressOf(query);
        if (beforeAnswer && p.started >= answered.time && p.reading === p.change) {
          // Announced before the answer, and the latest fetch started after it:
          // that fetch includes this change.
          const { fetchStatus, status } = query.state;
          if (p.shown === p.change && fetchStatus === "idle" && status === "success") p.shown = changes;
          p.reading = changes;
        } else if (p.reading === p.change) {
          // The first change since the last fetch started. While a mutation of
          // this page is running, it's probably that mutation's own echo, and
          // the mutation refetches when it's done: give it a moment.
          p.notBefore = mutations > 0 ? now + ROUND : 0;
        } else if (p.failures > 0) {
          p.notBefore = 0; // the server is back
        }
        p.change = changes;
        plan(query, p);
      }
    },
    /**
     * Sends the request of a mutation made by this page. Its response says
     * which changes were announced before it (`x-northstack-realtime`).
     */
    async mutating<T>(send: (init: { onResponse: (res: Response) => void }) => Promise<T>): Promise<T> {
      mutations += 1;
      try {
        return await send({
          onResponse(res) {
            const at = parseAt(res.headers.get("x-northstack-realtime"));
            if (!at.instance || (at.instance === answered.instance && at.change < answered.change)) return;
            answered = { ...at, time: performance.now() };
          },
        });
      } finally {
        mutations -= 1;
      }
    },
  };
}

/** `<instance>.<number>`: numbers only compare within one server instance. */
function parseAt(at: string | null | undefined): { instance: string; change: number } {
  const [instance, change] = (at ?? "").split(".");
  return instance && change ? { instance, change: Number(change) } : { instance: "", change: Infinity };
}

/** Whether a component on a visible page shows this query (and wants it refetched). */
function onScreen(query: Query): boolean {
  return focusManager.isFocused() && query.isActive() && !query.isStatic();
}
