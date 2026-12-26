import { useEffect, useRef, useSyncExternalStore } from "react";
import { clientBaseUrl } from "./client";
import { queryClient, setSessionChangeHandler } from "./react";

/** Connection state of the shared Server-Sent Events stream (`GET /events`). */
export type RealtimeStatus = "idle" | "connecting" | "open" | "reconnecting";

type EventListener = (data: unknown) => void;

let source: EventSource | null = null;
let status: RealtimeStatus = "idle";
let refs = 0;
let openedOnce = false;
let closeTimer: ReturnType<typeof setTimeout> | null = null;
let retryTimer: ReturnType<typeof setTimeout> | null = null;
let failures = 0;

const statusListeners = new Set<() => void>();
const eventListeners = new Map<string, Set<EventListener>>();

function setStatus(next: RealtimeStatus): void {
  if (status === next) return;
  status = next;
  for (const listener of statusListeners) listener();
}

function getStatus(): RealtimeStatus {
  return status;
}

function subscribeStatus(listener: () => void): () => void {
  statusListeners.add(listener);
  return () => statusListeners.delete(listener);
}

const eventsUrl = () => `${clientBaseUrl()}/events`;

function openSource(): void {
  if (source || typeof EventSource === "undefined") return;
  setStatus(openedOnce ? "reconnecting" : "connecting");
  const es = new EventSource(eventsUrl());
  source = es;

  es.addEventListener("connected", () => {
    if (source !== es) return;
    const isReconnect = openedOnce;
    openedOnce = true;
    failures = 0;
    setStatus("open");
    if (isReconnect) {
      void queryClient.invalidateQueries();
    }
  });

  es.addEventListener("invalidate", (ev) => {
    if (source !== es) return;
    let parsed: unknown;
    try {
      parsed = JSON.parse((ev as MessageEvent<string>).data);
    } catch {
      return;
    }
    if (!parsed || typeof parsed !== "object" || !("keys" in parsed)) return;
    const keys = (parsed as { keys?: unknown }).keys;
    if (!Array.isArray(keys)) return;
    for (const key of keys) {
      if (typeof key !== "string") continue;
      if (key === "" || key === "*") {
        void queryClient.invalidateQueries();
      } else {
        void queryClient.invalidateQueries({ queryKey: key.split(".") });
      }
    }
  });

  es.addEventListener("resync", () => {
    if (source !== es) return;
    void queryClient.invalidateQueries();
  });

  es.addEventListener("event", (ev) => {
    if (source !== es) return;
    let parsed: unknown;
    try {
      parsed = JSON.parse((ev as MessageEvent<string>).data);
    } catch {
      return;
    }
    if (!parsed || typeof parsed !== "object") return;
    const { name, data } = parsed as { name?: unknown; data?: unknown };
    if (typeof name !== "string") return;
    const listeners = eventListeners.get(name);
    if (listeners) {
      for (const fn of [...listeners]) {
        try {
          fn(data);
        } catch (err) {
          console.error(`northstack realtime handler error (${name}):`, err);
        }
      }
    }
    const wildcards = eventListeners.get("*");
    if (wildcards) {
      const payload: RealtimeEvent = { name, data };
      for (const fn of [...wildcards]) {
        try {
          fn(payload);
        } catch (err) {
          console.error("northstack realtime handler error (*):", err);
        }
      }
    }
  });

  es.onerror = () => {
    if (source !== es) return;
    // EventSource reconnects by itself after a dropped connection, but gives up
    // on an error status, such as the 502 of a proxy during a deploy.
    if (es.readyState === EventSource.CLOSED) {
      source = null;
      retry();
    }
    setStatus("reconnecting");
  };
}

/**
 * Ask until the server serves the stream again, waiting longer after every
 * failure, and a random time so that not all pages come back at once.
 */
function retry(): void {
  const delay = Math.min(15_000, 1_000 * 1.5 ** failures) * (0.5 + 1.5 * Math.random());
  failures += 1;
  const timer = setTimeout(async () => {
    // EventSource doesn't tell the status, so ask for it first.
    const signal = AbortSignal.timeout(20_000);
    const res = await fetch(eventsUrl(), { method: "HEAD", signal }).catch(() => null);
    if (retryTimer !== timer) return; // closed or reopened meanwhile
    retryTimer = null;
    if (res?.ok && res.headers.get("content-type")?.startsWith("text/event-stream")) {
      openedOnce = true; // refetch what changed meanwhile
      openSource();
    } else if (res && (res.ok || res.status === 401 || res.status === 403)) {
      // Not logged in, or no realtime on this server: retrying won't help. A
      // login or a page load opens the stream again.
      openedOnce = false;
      failures = 0;
      setStatus("idle");
    } else {
      retry();
    }
  }, delay);
  retryTimer = timer;
}

function closeSource(): void {
  if (closeTimer !== null) {
    clearTimeout(closeTimer);
    closeTimer = null;
  }
  if (retryTimer !== null) {
    clearTimeout(retryTimer);
    retryTimer = null;
  }
  if (source) {
    source.close();
    source = null;
  }
  openedOnce = false;
  failures = 0;
  setStatus("idle");
}

function connectRealtime(): () => void {
  if (closeTimer !== null) {
    clearTimeout(closeTimer);
    closeTimer = null;
  }
  refs += 1;
  if (!source && retryTimer === null) openSource();

  let released = false;
  return () => {
    if (released) return;
    released = true;
    refs = Math.max(0, refs - 1);
    if (refs === 0 && closeTimer === null) {
      // Short grace period avoids tear-down/reopen churn under React StrictMode
      // and route transitions.
      closeTimer = setTimeout(() => {
        closeTimer = null;
        if (refs === 0) closeSource();
      }, 50);
    }
  };
}

function reconnectRealtime(): void {
  if (refs === 0 && !source) return;
  closeSource();
  if (refs > 0) openSource();
}

setSessionChangeHandler(reconnectRealtime);

function onEvent<T = unknown>(name: string, handler: (data: T) => void): () => void {
  let set = eventListeners.get(name);
  if (!set) {
    set = new Set();
    eventListeners.set(name, set);
  }
  const wrapped: EventListener = (data) => handler(data as T);
  set.add(wrapped);
  return () => {
    set.delete(wrapped);
    if (set.size === 0) eventListeners.delete(name);
  };
}

/** Payload passed to `useRealtime("*", handler)` listeners. */
export type RealtimeEvent<T = unknown> = {
  name: string;
  data: T;
};

export type RealtimeOptions = {
  /** Whether to keep the SSE stream open. Defaults to `true`. */
  enabled?: boolean;
};

/**
 * Keep the shared SSE connection (`GET /events`) open while mounted so
 * `Realtime::invalidate*` automatically refetches queries, and return the live
 * connection status.
 */
export function useRealtime(options?: RealtimeOptions): RealtimeStatus;
/**
 * Subscribe to every named server event pushed by `Realtime::publish*` as
 * `{ name, data }` while keeping the shared SSE stream open.
 */
export function useRealtime(
  event: "*",
  handler: (event: RealtimeEvent) => void,
  options?: RealtimeOptions,
): RealtimeStatus;
/**
 * Subscribe to a named server event pushed by `Realtime::publish*` while
 * keeping the shared SSE stream open.
 */
export function useRealtime<T = unknown>(
  event: string,
  handler: (data: T) => void,
  options?: RealtimeOptions,
): RealtimeStatus;
export function useRealtime(
  eventOrOptions?: string | RealtimeOptions,
  handler?: (data: never) => void,
  maybeOptions?: RealtimeOptions,
): RealtimeStatus {
  const event = typeof eventOrOptions === "string" ? eventOrOptions : undefined;
  const options = typeof eventOrOptions === "string" ? maybeOptions : eventOrOptions;
  const enabled = options?.enabled ?? true;
  const latest = useRef<EventListener | undefined>(undefined);
  latest.current = handler as EventListener | undefined;

  useEffect(() => {
    if (!enabled) return;
    const disconnect = connectRealtime();
    const unsub = event ? onEvent(event, (data) => latest.current?.(data)) : undefined;
    return () => {
      unsub?.();
      disconnect();
    };
  }, [event, enabled]);

  return useSyncExternalStore(subscribeStatus, getStatus, () => "idle");
}
