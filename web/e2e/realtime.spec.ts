// Framework test (not copied into apps): when queries refetch after realtime
// `invalidate` events. Nothing here depends on how fast the machine is: the
// page's clock only moves when a test moves it, and /rpc and /events are
// replaced in the page, so a test announces each change and answers each request.
// (notes.spec.ts tests live updates against the real server.)
import { expect as baseExpect, test as base, type Page } from "@playwright/test";

const expect = baseExpect.configure({ timeout: 30_000 });

type Name = "list" | "stats";
type Held = { name: Name; value: number; answer: (ok: boolean) => void };

/** Runs in the page before the app: a fake server the tests control. */
function installServer() {
  const streams: EventTarget[] = [];
  const server = {
    /** The data: `notes.stats` returns it as the total, `notes.list` as the only note's title. */
    value: 0,
    /** Answer requests at once; otherwise they wait for `answer`. */
    auto: true,
    sent: { list: 0, stats: 0 },
    aborted: 0,
    held: [] as Held[],
    send(event: string, data: unknown) {
      for (const s of streams) s.dispatchEvent(new MessageEvent(event, { data: JSON.stringify(data) }));
    },
  };
  Object.assign(window, { server });

  window.EventSource = class extends EventTarget {
    static CLOSED = 2;
    readyState = 1;
    constructor() {
      super();
      streams.push(this);
      queueMicrotask(() => this.dispatchEvent(new MessageEvent("connected", { data: "{}" })));
    }
    close() {
      this.readyState = 2;
      streams.splice(streams.indexOf(this), 1);
    }
  } as unknown as typeof EventSource;

  const realFetch = window.fetch;
  window.fetch = (input, init) => {
    const name = /\/rpc\/notes\.(list|stats)$/.exec(String(input))?.[1] as Name | undefined;
    if (!name) return realFetch(input, init);
    server.sent[name] += 1;
    return new Promise((resolve, reject) => {
      const value = server.value; // read when the request is sent, like a query that takes a while
      const note = { id: "1", title: `Version ${value}`, body: "", done: false, priority: "normal", wordCount: 1 };
      const data = name === "list" ? { notes: [note] } : { total: value, done: 0, words: 0 };
      const request: Held = {
        name,
        value,
        answer(ok) {
          server.held = server.held.filter((r) => r !== request);
          resolve(Response.json(ok ? data : { code: "INTERNAL", message: "failing" }, { status: ok ? 200 : 500 }));
        },
      };
      init?.signal?.addEventListener("abort", () => {
        server.aborted += 1;
        server.held = server.held.filter((r) => r !== request);
        reject(init.signal?.reason);
      });
      if (server.auto) request.answer(true);
      else server.held.push(request);
    });
  };
}
declare const server: {
  value: number;
  auto: boolean;
  sent: Record<Name, number>;
  aborted: number;
  held: Held[];
  send(event: string, data: unknown): void;
};

class App {
  constructor(readonly page: Page) {}

  /** Something changed elsewhere: the server has new data and says so. */
  change = () =>
    this.page.evaluate(() => {
      server.value += 1;
      server.send("invalidate", { keys: ["notes"] });
    });
  /** Let `ms` pass in the page. */
  wait = (ms: number) => this.page.clock.runFor(ms);
  /** Answer the requests that are waiting, and let the page handle the answers. */
  async answer(name?: Name, ok = true) {
    await this.page.evaluate(
      async ([name, ok]) => {
        for (const r of server.held.filter((r) => !name || r.name === name)) r.answer(ok);
        // Reading a response body takes a few tasks. The message port isn't part of the paused clock.
        for (let i = 0; i < 20; i++) {
          await new Promise((r) => {
            const { port1, port2 } = new MessageChannel();
            port1.onmessage = r;
            port2.postMessage(0);
          });
        }
      },
      [name, ok] as const,
    );
    await this.wait(1);
  }
  requests = () => this.page.evaluate(() => ({ ...server.sent, aborted: server.aborted }));
  async shows(value: number, name?: Name) {
    if (name !== "list") await expect(this.page.getByText(`${value} notes ·`)).toBeVisible();
    if (name !== "stats") await expect(this.page.getByRole("link", { name: `Version ${value}`, exact: true })).toBeVisible();
  }
}

const test = base.extend<{ app: App }>({
  app: async ({ page }, use) => {
    const app = new App(page);
    await page.addInitScript(installServer);
    await page.clock.install({ time: new Date("2026-01-01T00:00:00Z") });
    await page.goto("/");
    await app.shows(0);
    await page.clock.pauseAt(new Date("2026-01-01T06:00:00Z"));
    await page.evaluate(() => {
      server.auto = false;
      server.sent = { list: 0, stats: 0 };
      server.aborted = 0;
    });
    await use(app);
  },
});
test.setTimeout(120_000);

test("one change: each query refetches at once, and only once", async ({ app }) => {
  await app.change();
  await app.wait(1);
  expect(await app.requests()).toEqual({ list: 1, stats: 1, aborted: 0 });
  await app.answer();
  await app.shows(1);
  await app.wait(60_000);
  expect(await app.requests()).toEqual({ list: 1, stats: 1, aborted: 0 });
});

test("changes during a refetch don't cancel it; one more follows", async ({ app }) => {
  await app.change();
  await app.wait(1);
  for (let i = 0; i < 10; i++) {
    await app.change();
    await app.wait(50);
  }
  expect(await app.requests()).toEqual({ list: 1, stats: 1, aborted: 0 });
  await app.answer(); // the data of the first change
  await app.shows(1);
  await app.wait(250);
  expect(await app.requests()).toEqual({ list: 2, stats: 2, aborted: 0 });
  await app.answer();
  await app.shows(11);
  await app.wait(60_000);
  expect(await app.requests()).toEqual({ list: 2, stats: 2, aborted: 0 });
});

test("steady changes refetch every 250 ms, and the last one shows", async ({ app }) => {
  await app.page.evaluate(() => (server.auto = true));
  for (let i = 0; i < 40; i++) {
    await app.change();
    await app.wait(25);
  }
  await app.wait(250);
  await app.shows(40);
  const { list, stats, aborted } = await app.requests();
  expect(aborted).toBe(0);
  for (const sent of [list, stats]) {
    expect(sent).toBeGreaterThanOrEqual(3); // 1000 ms of changes
    expect(sent).toBeLessThanOrEqual(6);
  }
});

test("a slow query doesn't hold back the others", async ({ app }) => {
  for (let i = 1; i <= 3; i++) {
    await app.change();
    await app.wait(250);
    await app.answer("list");
    await app.shows(i, "list");
  }
  expect(await app.requests()).toEqual({ list: 3, stats: 1, aborted: 0 });
  await app.answer("stats");
  await app.wait(250);
  await app.answer("stats");
  await app.shows(3);
  expect(await app.requests()).toEqual({ list: 3, stats: 2, aborted: 0 });
});

test("a change during a refetch that fails is still fetched", async ({ app }) => {
  await app.change();
  await app.wait(1);
  await app.change();
  // The first try and the query's own two retries (after 1 s and 2 s).
  for (const pause of [1_000, 2_000, 250]) {
    await app.answer(undefined, false);
    await app.wait(pause);
  }
  expect(await app.requests()).toEqual({ list: 4, stats: 4, aborted: 0 });
  await app.answer();
  await app.shows(2);
});

test("resync during a refetch: one more follows", async ({ app }) => {
  await app.change();
  await app.wait(1);
  await app.page.evaluate(() => {
    server.value += 1; // the page missed this one
    server.send("resync", {});
  });
  await app.wait(1_000);
  expect(await app.requests()).toEqual({ list: 1, stats: 1, aborted: 0 });
  await app.answer();
  await app.wait(250);
  await app.answer();
  await app.shows(2);
});

test("a change that a page leaves unfetched is fetched when the page is back", async ({ app }) => {
  await app.change();
  await app.wait(1);
  await app.change();
  await app.page.getByRole("link", { name: "About" }).click();
  await expect(app.page.getByRole("link", { name: "Version 0" })).toHaveCount(0);
  await app.page.getByRole("link", { name: "Notes", exact: true }).click();
  await expect.poll(() => app.page.evaluate(() => server.held.map((r) => r.value))).toEqual([2, 2]);
  await app.answer();
  await app.shows(2);
});

test("a hidden page keeps refetching", async ({ app }) => {
  await app.page.evaluate(() => {
    Object.defineProperty(document, "visibilityState", { value: "hidden" });
    document.dispatchEvent(new Event("visibilitychange", { bubbles: true }));
  });
  await app.change();
  await app.wait(1);
  await app.answer();
  await app.shows(1);
});

test("steady changes refetch in a hidden Firefox tab, where every timer takes a second", async ({ app }) => {
  await app.page.evaluate(() => {
    server.auto = true;
    const { setTimeout } = window;
    window.setTimeout = ((run: () => void, ms = 0) => setTimeout(run, Math.max(ms, 1_000))) as typeof window.setTimeout;
  });
  for (let i = 0; i < 25; i++) {
    await app.change();
    await app.wait(200);
  }
  // 5 s of changes: about one refetch every 1.2 s. (None, if every change set the timer again.)
  const { list, stats } = await app.requests();
  expect(list).toBeGreaterThanOrEqual(2);
  expect(stats).toBeGreaterThanOrEqual(2);
  await app.wait(1_000);
  await app.shows(25);
});

test("a refetch that hangs while changes wait is restarted", async ({ app }) => {
  await app.change();
  await app.wait(1);
  await app.wait(60_000);
  expect(await app.requests()).toEqual({ list: 1, stats: 1, aborted: 0 }); // nothing newer to fetch
  await app.answer();
  await app.wait(250);

  // The second hang, long after the first, doesn't have to wait longer.
  for (const hang of [1, 2]) {
    const before = await app.requests();
    await app.change();
    await app.wait(1);
    await app.change();
    await app.wait(9_900);
    expect(await app.requests()).toEqual({ list: before.list + 1, stats: before.stats + 1, aborted: before.aborted });
    await app.wait(200);
    expect(await app.requests()).toEqual({ list: before.list + 2, stats: before.stats + 2, aborted: before.aborted + 2 });
    await app.answer();
    await app.shows(1 + 2 * hang);
    await app.wait(250);
  }
});

test("refetches that hang in a row get more time each, up to a minute", async ({ app }) => {
  await app.change();
  await app.wait(1);
  let sent = 1;
  for (const limit of [10_000, 20_000, 40_000, 60_000, 60_000]) {
    await app.change();
    await app.wait(limit - 1_000);
    expect(await app.requests()).toEqual({ list: sent, stats: sent, aborted: 2 * (sent - 1) });
    await app.wait(1_100);
    sent += 1;
    expect(await app.requests()).toEqual({ list: sent, stats: sent, aborted: 2 * (sent - 1) });
  }
  await app.answer();
  await app.shows(6);
});
