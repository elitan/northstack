// A page's end of the browser's shared `GET /events` stream (realtime-worker.ts).
import { type FromHub, SESSION_CHANNEL, startHub, type ToHub } from "./realtime-worker";

/** How often a page reports to the hub and checks that it answers. */
const CHECK_EVERY = 5_000;

/** This page's own hub, if it can't share one. */
let ownHub: ReturnType<typeof startHub> | undefined;

/**
 * Like an `EventSource` for `GET /events`, but shared by all tabs. Dispatches
 * the server's events, plus `lost` (reconnecting; `connected` follows) and
 * `refused` (not logged in; `connected` follows after a login).
 */
export class SharedEventStream extends EventTarget {
  private readonly url: string;
  private port!: MessagePort;
  private shared = false;
  private answered = false;
  private unanswered = 0;
  private restarting = "";
  private lockRequest = new AbortController();
  private readonly timer: ReturnType<typeof setInterval>;
  private readonly listeners = new AbortController();

  constructor(url: string) {
    super();
    this.url = new URL(url, location.href).href;
    this.openShared();
    this.timer = setInterval(this.check, CHECK_EVERY);
    const { signal } = this.listeners;
    const wake = () => {
      if (document.visibilityState === "hidden") return;
      this.send({ type: "wake" });
      if (this.unanswered === 0) this.check();
    };
    document.addEventListener("visibilitychange", wake, { signal });
    window.addEventListener("online", wake, { signal });
    // A page kept for the back button leaves, and joins again when it's shown.
    window.addEventListener("pagehide", () => this.send({ type: "leave" }), { signal });
    window.addEventListener("pageshow", (ev) => ev.persisted && this.check(), { signal });
  }

  close(): void {
    clearInterval(this.timer);
    this.listeners.abort();
    this.detach();
  }

  /** Reopen with the current cookie. Nothing from the old stream arrives after this. */
  restart(id: string): void {
    this.restarting = id;
    this.send({ type: "restart", id });
  }

  private openShared(): void {
    try {
      const worker = new SharedWorker(new URL("./realtime-worker.ts", import.meta.url), {
        type: "module",
        name: this.url,
      });
      // The script didn't load (e.g. blocked by a content security policy).
      worker.onerror = () => {
        if (this.port === worker.port && !this.answered) this.openOwn();
      };
      this.shared = true;
      this.use(worker.port);
    } catch {
      this.openOwn(); // no SharedWorker in this browser
    }
  }

  /** A stream for this page alone. */
  private openOwn(): void {
    if (this.port) this.detach();
    const { port1, port2 } = new MessageChannel();
    ownHub ??= startHub(this.url);
    ownHub(port1);
    this.shared = false;
    this.use(port2);
  }

  private use(port: MessagePort): void {
    this.port = port;
    this.answered = false;
    this.unanswered = 0;
    this.restarting = ""; // a new hub opens its stream with the current cookie
    port.onmessage = (ev: MessageEvent<FromHub>) => this.receive(ev.data);
    this.send({ type: "here" });
  }

  private detach(): void {
    this.lockRequest.abort();
    this.send({ type: "leave" });
    this.port.onmessage = null;
    this.port.close();
  }

  private send(message: ToHub): void {
    this.port.postMessage(message);
  }

  /** Report to the hub, and replace it if it doesn't answer. */
  private readonly check = (): void => {
    if (this.shared && this.unanswered >= 2) {
      if (this.answered) this.replaceWorker();
      else this.openOwn();
      return;
    }
    this.unanswered += 1;
    this.send({ type: "here" });
  };

  /** The worker is gone: its process crashed, maybe with the tab that started it. */
  private replaceWorker(): void {
    this.dispatchEvent(new Event("lost"));
    this.detach();
    this.openShared();
  }

  /** The browser grants this lock once the worker, which holds it, is gone. */
  private watchWorker(lock: string): void {
    this.lockRequest = new AbortController();
    const { signal } = this.lockRequest;
    navigator.locks
      .request(lock, { mode: "shared", signal }, () => {
        if (!signal.aborted) this.replaceWorker();
      })
      .catch(() => {}); // aborted
  }

  private receive(message: FromHub): void {
    this.answered = true;
    this.unanswered = 0;
    if (message.type === "alive") return;
    if (message.type === "lock") {
      this.watchWorker(message.name);
    } else if (message.type === "restarted") {
      if (message.id === this.restarting) this.restarting = "";
      this.dispatchEvent(new Event("lost"));
    } else if (this.restarting === "") {
      const data = "data" in message ? message.data : undefined;
      this.dispatchEvent(new MessageEvent(message.type, { data }));
    }
  }
}

/** Call after a login, logout or org switch: every tab's stream reopens with the new cookie. */
export function announceSessionChange(stream: SharedEventStream | null): void {
  const id = `${Date.now()}-${Math.random()}`;
  stream?.restart(id);
  // Also reaches the other tabs when this page has no stream, or they don't share it.
  if (typeof BroadcastChannel !== "undefined") {
    const channel = new BroadcastChannel(SESSION_CHANNEL);
    channel.postMessage(id);
    channel.close();
  }
}
