// Holds the `GET /events` stream. It runs in a SharedWorker, so all tabs of a
// browser use one connection: over HTTP/1.1 a browser opens at most 6 per host,
// and a stream per tab would leave none for page loads and API calls. Where
// SharedWorker is missing, each page runs this code itself (see
// realtime-connection.ts).

/** Page -> hub. `here` is sent every few seconds; the first one joins. */
export type ToHub = { type: "here" | "leave" | "wake" } | { type: "restart"; id: string };

/** Hub -> page. `lost`: reconnecting. `refused`: not logged in, not retrying. */
export type FromHub =
  | { type: "alive" | "lost" | "refused" }
  | { type: "restarted"; id: string }
  /** The worker holds this Web Lock for as long as it lives. */
  | { type: "lock"; name: string }
  | { type: "connected" | "invalidate" | "event" | "resync"; data: string };

/** Tells every hub of this browser that the session cookie changed. */
export const SESSION_CHANNEL = "northstack-session";

const FORWARDED = ["invalidate", "event", "resync"] as const;
/** How long opening the stream may take. */
const CONNECT_TIMEOUT = 20_000;
/** Forget tabs not heard from (crashed). Hidden tabs still report every minute. */
const TAB_TIMEOUT = 5 * 60_000;

type Tab = {
  seen: number;
  /** Gets events. False until a stream opened with the cookie this page loaded with. */
  live: boolean;
  /** Something was sent before it was live. */
  missed: boolean;
};

/** Start a hub for the stream at `url`. Returns the function that connects a page to it. */
export function startHub(url: string): (port: MessagePort) => void {
  const tabs = new Map<MessagePort, Tab>();
  let stream: EventSource | null = null;
  /** A connection being opened; it replaces `stream` if it has another identity. */
  let candidate: EventSource | null = null;
  let scope: string | undefined;
  let keepalive = 0;
  let openedAt = 0;
  let failures = 0;
  let lastRestart = "";
  let retryTimer: ReturnType<typeof setTimeout> | undefined;
  let silenceTimer: ReturnType<typeof setTimeout> | undefined;
  let connectTimer: ReturnType<typeof setTimeout> | undefined;

  function broadcast(message: FromHub): void {
    for (const port of tabs.keys()) port.postMessage(message);
  }

  function closeStream(): void {
    clearTimeout(silenceTimer);
    stream?.close();
    stream = null;
  }

  function closeCandidate(): void {
    clearTimeout(connectTimer);
    candidate?.close();
    candidate = null;
  }

  function closeAll(): void {
    clearTimeout(retryTimer);
    retryTimer = undefined;
    closeStream();
    closeCandidate();
  }

  /** Every try waits longer, and randomly, so a restarted server isn't hit by all browsers at once. */
  function retry(): void {
    clearTimeout(retryTimer);
    const delay = Math.min(15_000, 1_000 * 2 ** failures) * (0.5 + 1.5 * Math.random());
    failures += 1;
    retryTimer = setTimeout(connect, delay);
  }

  function lost(): void {
    closeStream();
    broadcast({ type: "lost" });
    // A stream that ended right away counts as one more failure.
    if (Date.now() - openedAt > 10_000) failures = 0;
    if (!candidate) retry();
  }

  /** The server sends something at least every `keepalive` ms; silence means a dead connection. */
  function heard(): void {
    clearTimeout(silenceTimer);
    if (keepalive > 0) silenceTimer = setTimeout(lost, 2 * keepalive + 5_000);
  }

  function admit(port: MessagePort, tab: Tab, data: string): void {
    tab.live = true;
    port.postMessage({ type: "connected", data } satisfies FromHub);
    if (tab.missed) port.postMessage({ type: "resync", data: "{}" } satisfies FromHub);
    tab.missed = false;
  }

  /**
   * Open a connection with the current cookie. If a stream is already open and
   * has the same identity it stays, otherwise the new one takes over.
   */
  function connect(): void {
    clearTimeout(retryTimer);
    retryTimer = undefined;
    closeCandidate();
    const es = new EventSource(url);
    candidate = es;
    connectTimer = setTimeout(() => void failed(es), CONNECT_TIMEOUT);

    es.addEventListener("connected", (ev) => {
      if (es !== candidate) return;
      const data = (ev as MessageEvent<string>).data;
      const hello = JSON.parse(data) as { scope?: string; keepalive_ms?: number };
      clearTimeout(connectTimer);
      candidate = null;
      const same = stream !== null && hello.scope !== undefined && hello.scope === scope;
      if (same) {
        es.close();
      } else {
        closeStream();
        stream = es;
        scope = hello.scope;
        keepalive = hello.keepalive_ms ?? 0;
        openedAt = Date.now();
        heard();
      }
      for (const [port, tab] of tabs) if (!same || !tab.live) admit(port, tab, data);
    });
    for (const type of FORWARDED) {
      es.addEventListener(type, (ev) => {
        if (es !== stream) return;
        heard();
        const message: FromHub = { type, data: (ev as MessageEvent<string>).data };
        for (const [port, tab] of tabs) {
          if (tab.live) port.postMessage(message);
          else tab.missed = true;
        }
      });
    }
    es.addEventListener("ping", () => {
      if (es === stream) heard();
    });
    // EventSource would retry a dropped connection by itself, but at a fixed
    // pace, and it gives up for good on an error status (a proxy's 502).
    es.onerror = () => {
      if (es === stream) lost();
      else if (es === candidate) void failed(es);
    };
  }

  async function failed(es: EventSource): Promise<void> {
    clearTimeout(connectTimer);
    // CLOSED: the server answered, but not with a stream. EventSource hides the status.
    const refused = es.readyState === EventSource.CLOSED;
    es.close();
    const status = refused ? await headStatus(url) : 0;
    if (es !== candidate) return;
    candidate = null;
    // The cookie may have changed since `stream` opened, so don't keep that one either.
    closeStream();
    if (status === 401 || status === 403) {
      // Try again after a login (`restart`) or when a page loads (`here`).
      failures = 0;
      broadcast({ type: "refused" });
    } else {
      broadcast({ type: "lost" });
      retry();
    }
  }

  function restart(id: string): void {
    if (id === lastRestart) return; // told by both the page and the channel
    lastRestart = id;
    failures = 0;
    closeAll();
    broadcast({ type: "restarted", id });
    if (tabs.size > 0) connect();
  }

  function remove(port: MessagePort): void {
    tabs.delete(port);
    if (tabs.size === 0) closeAll();
  }

  if (typeof BroadcastChannel !== "undefined") {
    new BroadcastChannel(SESSION_CHANNEL).onmessage = (ev: MessageEvent<string>) => restart(ev.data);
  }

  return (port) => {
    port.onmessage = (ev: MessageEvent<ToHub>) => {
      const message = ev.data;
      if (message.type === "leave") {
        remove(port);
      } else if (message.type === "restart") {
        restart(message.id);
      } else if (message.type === "wake") {
        if (retryTimer !== undefined) connect();
      } else {
        const now = Date.now();
        const tab = tabs.get(port);
        port.postMessage({ type: "alive" } satisfies FromHub);
        if (tab) {
          tab.seen = now;
        } else {
          // A page load may come with another login (e.g. back from an OAuth
          // provider), so check the identity with a new connection.
          tabs.set(port, { seen: now, live: false, missed: false });
          connect();
        }
        for (const [other, { seen }] of tabs) if (now - seen > TAB_TIMEOUT) remove(other);
      }
    };
  };
}

function headStatus(url: string): Promise<number> {
  return fetch(url, { method: "HEAD", signal: AbortSignal.timeout(CONNECT_TIMEOUT) }).then(
    (res) => res.status,
    () => 0,
  );
}

// In the worker: its name is the stream's URL.
if ("onconnect" in globalThis) {
  const worker = globalThis as unknown as {
    name: string;
    onconnect: (ev: MessageEvent) => void;
  };
  const attach = startHub(worker.name);
  const lock = `northstack-realtime-${Math.random()}`;
  const ports: MessagePort[] = [];
  let locked = false;
  const tellLock = (port: MessagePort) =>
    port.postMessage({ type: "lock", name: lock } satisfies FromHub);
  worker.onconnect = (ev) => {
    const port = ev.ports[0]!;
    attach(port);
    if (locked) tellLock(port);
    else ports.push(port);
  };
  // Missing on plain HTTP; pages then notice a dead worker because it stops answering.
  navigator.locks
    ?.request(lock, () => {
      locked = true;
      ports.splice(0).forEach(tellLock);
      return new Promise(() => {}); // never let go
    })
    .catch(() => {});
}
