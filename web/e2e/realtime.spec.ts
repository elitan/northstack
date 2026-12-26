// The browser side of realtime (`GET /events`), against a small server that
// serves the app but answers /events itself: who is logged in (a `user`
// cookie), outages and events are under the test's control. Framework test:
// `northstack new` doesn't copy it.
import http from "node:http";
import type { AddressInfo } from "node:net";
import { type BrowserContext, expect, type Page, test } from "@playwright/test";

const APP = new URL(process.env.E2E_URL ?? "http://localhost:3100");

type Stream = { user: string; res: http.ServerResponse };

async function startServer() {
  const streams = new Set<Stream>();
  const state = { status: 200, requests: 0 };
  const agent = new http.Agent({ keepAlive: true });
  const server = http.createServer((req, res) => {
    if (req.url !== "/events") {
      const { host: _, ...headers } = req.headers;
      const up = http.request(
        { host: APP.hostname, port: APP.port, path: req.url, method: req.method, headers, agent },
        (r) => {
          res.writeHead(r.statusCode ?? 502, r.headers);
          r.pipe(res);
        },
      );
      up.on("error", () => res.destroy());
      req.pipe(up);
      return;
    }
    if (req.method === "GET") state.requests += 1;
    const user = /user=(\w+)/.exec(req.headers.cookie ?? "")?.[1] ?? "nobody";
    const status = user === "expired" ? 401 : state.status;
    if (status !== 200 || req.method === "HEAD") {
      res.writeHead(status).end();
      return;
    }
    res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
    res.write(`event: connected\ndata: {"scope":"${user}","keepalive_ms":15000}\n\n`);
    const stream = { user, res };
    streams.add(stream);
    res.on("close", () => streams.delete(stream));
  });
  await new Promise<void>((done) => server.listen(0, "localhost", done));
  return {
    url: `http://localhost:${(server.address() as AddressInfo).port}`,
    state,
    users: () => [...streams].map((s) => s.user),
    invalidate() {
      for (const s of streams) s.res.write(`event: invalidate\ndata: {"keys":["*"]}\n\n`);
    },
    dropStreams() {
      for (const s of streams) s.res.destroy();
    },
    async close() {
      server.closeAllConnections();
      agent.destroy();
      await new Promise((done) => server.close(done));
    },
  };
}

let server: Awaited<ReturnType<typeof startServer>>;
test.beforeEach(async () => {
  server = await startServer();
});
test.afterEach(() => server.close());

const loginAs = (context: BrowserContext, user: string) =>
  context.addCookies([{ name: "user", value: user, url: server.url }]);

async function openTab(context: BrowserContext, status = "open"): Promise<Page> {
  const page = await context.newPage();
  await page.goto(server.url, { timeout: 10_000 });
  await expectStatus(page, status);
  return page;
}

const expectStatus = (page: Page, status: string) =>
  expect(page.locator("[data-realtime]")).toHaveAttribute("data-realtime", status, {
    timeout: 10_000,
  });

/** Runs `action`; the page must refetch its queries because of it. */
async function expectRefetch(page: Page, action: () => unknown): Promise<void> {
  const refetched = page.waitForRequest((r) => r.url().includes("/rpc/"), { timeout: 10_000 });
  await action();
  await refetched;
}

/** What `useMutation` does after `auth.login`, `orgs.setActive`, ... in any tab. */
const announceSessionChange = (page: Page) =>
  page.evaluate(() => new BroadcastChannel("northstack-session").postMessage(String(Math.random())));

test("8 tabs load, mutate and stay live over HTTP/1.1, with one stream", async ({ context }) => {
  const tabs: Page[] = [];
  for (let i = 0; i < 8; i++) tabs.push(await openTab(context));
  await expect.poll(server.users).toEqual(["nobody"]);

  const title = `Tabs ${Date.now()}`;
  await tabs[0]!.getByLabel("Title").fill(title);
  await tabs[0]!.getByRole("button", { name: "Add note" }).click();
  await expect(tabs[0]!.locator("li", { hasText: title })).toBeVisible();
  server.invalidate();
  for (const tab of tabs) await expect(tab.locator("li", { hasText: title })).toBeVisible();

  // Closing the first tab leaves the stream alone.
  const { requests } = server.state;
  await tabs[0]!.close();
  await expectRefetch(tabs[7]!, () => server.invalidate());
  expect(server.state.requests).toBe(requests);
});

test("the stream comes back after an outage and refetches", async ({ context }) => {
  const tab = await openTab(context);
  server.state.status = 502;
  server.dropStreams();
  await expectStatus(tab, "reconnecting");
  await expect.poll(() => server.state.requests).toBeGreaterThan(1); // tried, got the 502
  await expectRefetch(tab, () => (server.state.status = 200));
  await expectStatus(tab, "open");
});

test("after a 401 it waits for a login in any tab", async ({ context }) => {
  await loginAs(context, "expired");
  const first = await openTab(context, "idle");
  const second = await openTab(context, "idle");
  const { requests } = server.state;
  await first.waitForTimeout(3_000);
  expect(server.state.requests).toBe(requests);

  await loginAs(context, "ann");
  await expectRefetch(second, () => announceSessionChange(first));
  await expectStatus(first, "open");
  expect(server.users()).toEqual(["ann"]);
});

test("a session change moves every tab to the new identity", async ({ context }) => {
  await loginAs(context, "ann");
  const first = await openTab(context);
  const second = await openTab(context);
  expect(server.users()).toEqual(["ann"]);

  await loginAs(context, "bob");
  await expectRefetch(second, () => announceSessionChange(first));
  await expect.poll(server.users).toEqual(["bob"]);

  // Without an announcement: a page load after e.g. an OAuth redirect.
  await loginAs(context, "cas");
  await expectRefetch(second, () => first.reload());
  await expect.poll(server.users).toEqual(["cas"]);
  await expectStatus(first, "open");
  await expectStatus(second, "open");
});

test("without SharedWorker every tab has its own stream", async ({ context }) => {
  await context.addInitScript(() => Reflect.deleteProperty(window, "SharedWorker"));
  await loginAs(context, "ann");
  const first = await openTab(context);
  const second = await openTab(context);
  await expect.poll(server.users).toEqual(["ann", "ann"]);

  await loginAs(context, "bob");
  await expectRefetch(second, () => announceSessionChange(first));
  await expect.poll(server.users).toEqual(["bob", "bob"]);
});
