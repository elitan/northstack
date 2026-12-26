// Framework test (not copied into apps): when queries refetch after changes
// made elsewhere. The app's page runs against a small server in this file that
// answers /events and /rpc, so each test decides when a change is announced and
// how long a query takes, and sees every request. The rest comes from the app.
import { createServer, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { expect, test as base, type Page } from "@playwright/test";

const APP = process.env.E2E_URL ?? "http://localhost:3100";
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

class Backend {
  /** The data: `notes.stats` returns it as the total, `notes.list` as the only note's title. */
  value = 0;
  /** How long each query takes. It reads `value` when it starts. */
  delay = { list: 0, stats: 0 };
  /** While set, `notes.stats` doesn't answer. */
  statsHeld: Promise<void> | undefined;
  failing = false;
  /** Whether a mutation's own `invalidate` event reaches the page after its response. */
  lateEcho = false;
  sent = { list: 0, stats: 0 };
  aborted = 0;
  changes = 0;
  streams = new Set<ServerResponse>();
  server = createServer(async (req, res) => {
    const json = (status: number, body: unknown) =>
      res.writeHead(status, { "content-type": "application/json" }).end(JSON.stringify(body));
    if (req.url === "/events") {
      res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
      res.write("retry: 100\n\nevent: connected\ndata: {}\n\n");
      this.streams.add(res);
      res.on("close", () => this.streams.delete(res));
    } else if (req.url === "/rpc/notes.create") {
      // Like the server: commit, announce, then respond.
      this.value += 1;
      this.changes += 1;
      const at = `server.${this.changes}`;
      const echo = () => this.send("invalidate", { keys: ["notes"], at });
      if (!this.lateEcho) echo();
      await sleep(50);
      res.setHeader("x-northstack-realtime", at);
      json(200, {});
      if (this.lateEcho) setTimeout(echo, 20);
    } else if (req.url === "/rpc/notes.list" || req.url === "/rpc/notes.stats") {
      const name = req.url === "/rpc/notes.list" ? "list" : "stats";
      const value = this.value;
      this.sent[name] += 1;
      res.on("close", () => (this.aborted += res.writableFinished ? 0 : 1));
      if (this.failing) return json(500, { code: "INTERNAL", message: "failing" });
      await sleep(this.delay[name]);
      if (name === "stats") await this.statsHeld;
      const note = { id: "1", title: `Version ${value}`, body: "", done: false, priority: "normal", wordCount: 1 };
      json(200, name === "list" ? { notes: [note] } : { total: value, done: 0, words: 0 });
    } else {
      const from = await fetch(APP + req.url);
      res.writeHead(from.status, { "content-type": from.headers.get("content-type") ?? "" });
      res.end(Buffer.from(await from.arrayBuffer()));
    }
  });

  send(event: string, data: unknown) {
    for (const stream of this.streams) stream.write(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`);
  }
  change() {
    this.value += 1;
    this.changes += 1;
    this.send("invalidate", { keys: ["notes"], at: `server.${this.changes}` });
  }
  reset() {
    this.sent = { list: 0, stats: 0 };
    this.aborted = 0;
  }
}

const test = base.extend<{ backend: Backend }>({
  backend: async ({ page }, use) => {
    const backend = new Backend();
    await new Promise<void>((r) => backend.server.listen(0, "127.0.0.1", r));
    await page.goto(`http://127.0.0.1:${(backend.server.address() as AddressInfo).port}/`);
    await expect(page.getByText("0 notes ·")).toBeVisible();
    await expect.poll(() => backend.streams.size).toBe(1);
    await sleep(300); // the page load's own fetches no longer count as recent
    backend.reset();
    await use(backend);
    backend.server.closeAllConnections();
    backend.server.close();
  },
});

/** The page shows the current data in both queries. */
async function expectCurrent(page: Page, backend: Backend, timeout = 5_000) {
  await expect(page.getByText(`${backend.value} notes ·`)).toBeVisible({ timeout });
  await expect(page.getByRole("link", { name: `Version ${backend.value}`, exact: true })).toBeVisible({ timeout });
}

async function setVisibility(page: Page, state: "visible" | "hidden") {
  await page.evaluate((state) => {
    Object.defineProperty(document, "visibilityState", { value: state, configurable: true });
    document.dispatchEvent(new Event("visibilitychange", { bubbles: true }));
  }, state);
}

test("one change: each query refetches once", async ({ page, backend }) => {
  backend.change();
  await expectCurrent(page, backend);
  await sleep(500);
  expect(backend.sent).toEqual({ list: 1, stats: 1 });
});

test("changes faster than the round trip: the page keeps updating, nothing is cancelled", async ({ page, backend }) => {
  backend.delay = { list: 200, stats: 200 };
  const total = page.getByText(/^\d+ notes ·/);
  const seen = new Set<string | null>();
  const start = Date.now();
  for (let i = 0; i < 30; i++) {
    backend.change();
    await sleep(50);
    seen.add(await total.textContent());
  }
  expect(seen.size).toBeGreaterThan(2);
  await expectCurrent(page, backend); // the last change came during a fetch
  expect(backend.aborted).toBe(0);
  expect(backend.sent.list).toBeLessThanOrEqual((Date.now() - start) / 250 + 2);
});

test("a slow query doesn't hold back the others", async ({ page, backend }) => {
  let release = () => {};
  backend.statsHeld = new Promise((r) => (release = r));
  for (let i = 0; i < 10; i++) {
    backend.change();
    await sleep(50);
  }
  await expect(page.getByRole("link", { name: "Version 10", exact: true })).toBeVisible();
  expect(backend.sent.stats).toBe(1);
  release();
  await expectCurrent(page, backend);
  expect(backend.sent.stats).toBe(2);
  expect(backend.aborted).toBe(0);
});

test("a hidden page refetches once, when it is shown", async ({ page, backend }) => {
  backend.delay = { list: 200, stats: 200 };
  backend.change();
  await expect.poll(() => backend.sent.stats).toBe(1);
  await setVisibility(page, "hidden"); // while a fetch of the old data runs
  for (let i = 0; i < 5; i++) {
    backend.change();
    await sleep(100);
  }
  expect(backend.sent).toEqual({ list: 1, stats: 1 });
  await setVisibility(page, "visible");
  await expectCurrent(page, backend);
  await sleep(500);
  expect(backend.sent).toEqual({ list: 2, stats: 2 });
});

for (const lateEcho of [false, true]) {
  test(`a mutation of this page refetches once, echo ${lateEcho ? "after" : "before"} the response`, async ({ page, backend }) => {
    backend.lateEcho = lateEcho;
    await page.getByLabel("Title").fill("x");
    await page.getByRole("button", { name: "Add note" }).click();
    await expectCurrent(page, backend);
    await sleep(700);
    expect(backend.sent).toEqual({ list: 1, stats: 1 });
    expect(backend.aborted).toBe(0);

    backend.change(); // someone else's change right after isn't mistaken for the echo
    await expectCurrent(page, backend);
  });
}

test("refetches that fail are tried again until the page is current", async ({ page, backend }) => {
  backend.failing = true;
  backend.change();
  await expect.poll(() => backend.sent.stats, { timeout: 8_000 }).toBeGreaterThanOrEqual(3); // the query's own retries
  backend.failing = false;
  await expectCurrent(page, backend, 8_000);
});

test("resync and reconnect catch up with missed changes", async ({ page, backend }) => {
  backend.delay = { list: 200, stats: 200 };
  backend.change();
  await expect.poll(() => backend.sent.stats).toBe(1);
  backend.value += 1; // missed, during a fetch
  backend.send("resync", {});
  await expectCurrent(page, backend);

  for (const stream of backend.streams) stream.destroy();
  backend.value += 1; // missed, while disconnected
  await expectCurrent(page, backend);
  expect(backend.aborted).toBe(0);
});
