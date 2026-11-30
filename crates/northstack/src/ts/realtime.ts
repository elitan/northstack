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

function openSource(): void {
  if (source || typeof EventSource === "undefined") return;
  setStatus(openedOnce ? "reconnecting" : "connecting");
  const es = new EventSource(`${clientBaseUrl()}/events`);
  source = es;

  es.addEventListener("connected", () => {
    if (source !== es) return;
    const isReconnect = openedOnce;
    openedOnce = true;
    setStatus("open");
    if (isReconnect) {
      void queryClient.invalidateQueries();
    }
  });

  es.addEventListener("invalidate", (ev) => {
    if (source !== es) return;
    try {
      const parsed = JSON.parse((ev as MessageEvent<string>).data) as { keys?: unknown };
      if (!Array.isArray(parsed.keys)) return;
      for (const key of parsed.keys) {
        if (typeof key !== "string") continue;
        if (key === "" || key === "*") {
          void queryClient.invalidateQueries();
        } else {
          void queryClient.invalidateQueries({ queryKey: key.split(".") });
        }
      }
    } catch {
      // Ignore malformed frames.
    }
  });

  es.addEventListener("resync", () => {
    if (source !== es) return;
    void queryClient.invalidateQueries();
  });

  es.addEventListener("event", (ev) => {
    if (source !== es) return;
    try {
      const parsed = JSON.parse((ev as MessageEvent<string>).data) as {
        name?: unknown;
        data?: unknown;
      };
      if (typeof parsed.name !== "string") return;
      const listeners = eventListeners.get(parsed.name);
      if (listeners) {
        for (const fn of listeners) fn(parsed.data);
      }
      const wildcards = eventListeners.get("*");
      if (wildcards) {
        for (const fn of wildcards) fn({ name: parsed.name, data: parsed.data });
      }
    } catch {
      // Ignore malformed frames.
    }
  });

  es.onerror = () => {
    if (source !== es) return;
    if (es.readyState === EventSource.CLOSED) {
      es.close();
      source = null;
      setStatus("idle");
    } else {
      setStatus("reconnecting");
    }
  };
}

function closeSource(): void {
  if (closeTimer !== null) {
    clearTimeout(closeTimer);
    closeTimer = null;
  }
  if (source) {
    source.close();
    source = null;
  }
  openedOnce = false;
  setStatus("idle");
}

/**
 * Acquire a reference to the shared SSE connection (`GET /events`).
 * Call the returned cleanup function when done; the connection closes once
 * every caller has released its reference.
 */
export function connectRealtime(): () => void {
  if (closeTimer !== null) {
    clearTimeout(closeTimer);
    closeTimer = null;
  }
  refs += 1;
  if (!source) openSource();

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

/** Immediately close the SSE connection regardless of active references. */
export function disconnectRealtime(): void {
  closeSource();
}

/**
 * Re-open the SSE connection if currently active (e.g. after login, logout, or
 * switching the active organization so the server re-reads the session cookie).
 */
export function reconnectRealtime(): void {
  if (refs === 0 && !source) return;
  closeSource();
  if (refs > 0) openSource();
}

setSessionChangeHandler(reconnectRealtime);

/**
 * Subscribe to a named server event pushed by `Realtime::publish*`.
 * Pass `"*"` to receive every event as `{ name, data }`.
 * Returns an unsubscribe function (does not automatically open the stream).
 */
export function onEvent<T = unknown>(name: string, handler: (data: T) => void): () => void {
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

/**
 * Keep the shared SSE connection open while mounted (enabling automatic live
 * query invalidation) and return the live connection status.
 */
export function useRealtime(options?: { enabled?: boolean }): RealtimeStatus {
  const enabled = options?.enabled ?? true;
  useEffect(() => {
    if (!enabled) return;
    return connectRealtime();
  }, [enabled]);
  return useSyncExternalStore(subscribeStatus, getStatus, () => "idle");
}

/**
 * Subscribe to a named server event while mounted (and keep the SSE connection
 * open). Pass `"*"` to receive `{ name, data }` for every event.
 */
export function useEvent<T = unknown>(
  name: string,
  handler: (data: T) => void,
  options?: { enabled?: boolean },
): void {
  const enabled = options?.enabled ?? true;
  const latest = useRef(handler);
  latest.current = handler;

  useEffect(() => {
    if (!enabled) return;
    const disconnect = connectRealtime();
    const unsub = onEvent<T>(name, (data) => latest.current(data));
    return () => {
      unsub();
      disconnect();
    };
  }, [name, enabled]);
}
