// Framework test (not copied into apps): `useQueries`, on the small app in
// use-queries/ with the generated client. The test answers every request
// itself, so nothing here depends on how fast the machine is.
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { expect as baseExpect, test as base, type Page, type Route } from "@playwright/test";
import { build } from "vite";

const expect = baseExpect.configure({ timeout: 30_000 });
const web = fileURLToPath(new URL("..", import.meta.url));

type Name = "list" | "stats" | "get";
type Code = "BAD_REQUEST" | "INTERNAL" | "NOT_FOUND" | "UNAUTHORIZED";
const STATUS = { BAD_REQUEST: 400, INTERNAL: 500, NOT_FOUND: 404, UNAUTHORIZED: 401 };
const TYPES: Record<string, string> = { js: "text/javascript", html: "text/html" };

class App {
  /** Every request so far, and those that wait for an answer. */
  sent = { list: 0, stats: 0, get: 0 };
  waiting = new Map<Name, Route>();
  /** Answer at once; otherwise requests wait for `answer`. */
  auto = false;

  constructor(readonly page: Page) {}

  async request(route: Route) {
    const name = new URL(route.request().url()).pathname.split(".").pop() as Name;
    this.sent[name] += 1;
    this.waiting.set(name, route);
    if (this.auto) await this.answer(name);
  }
  /** Answer the waiting request: with data (the total counts the answers), or with an error. */
  async answer(name: Name, code?: Code) {
    const data = { list: { notes: [{}, {}] }, stats: { total: this.sent.stats }, get: { title: "Milk" } }[name];
    const json = code ? { code, message: `${name} failed` } : data;
    const route = this.waiting.get(name)!;
    this.waiting.delete(name);
    await route.fulfill({ status: code ? STATUS[code] : 200, json });
  }
  /** Until exactly these requests have arrived and wait for an answer. */
  waitsFor = (...names: Name[]) =>
    expect.poll(() => [...this.waiting.keys()].sort()).toEqual([...names].sort());
  shows = (heading: string) => expect(this.page.getByRole("heading")).toHaveText(heading);
  /** Let the page do what it has to do now (100 rounds of timers). */
  settle = () =>
    this.page.evaluate(async () => {
      for (let i = 0; i < 100; i++) await new Promise((resolve) => setTimeout(resolve));
    });
  open = (path: string) => this.page.goto(path);
}

const test = base.extend<{ app: App }, { files: Map<string, string | Uint8Array> }>({
  files: [
    async ({}, use) => {
      const out = await build({
        root: `${web}/e2e/use-queries`,
        configFile: false,
        logLevel: "error",
        resolve: { alias: [{ find: /^northstack$/, replacement: `${web}/northstack/index.ts` }] },
        build: { write: false },
      });
      if (!("output" in out)) throw new Error("expected one build");
      await use(new Map(out.output.map((f) => [`/${f.fileName}`, f.type === "chunk" ? f.code : f.source])));
    },
    { scope: "worker" },
  ],
  app: async ({ page, files }, use) => {
    const app = new App(page);
    await page.clock.setFixedTime(new Date("2026-01-01T00:00:00Z")); // cached data stays fresh; timers run
    await page.addInitScript(() => {
      const redirects: string[] = [];
      const replaceState = history.replaceState.bind(history);
      history.replaceState = (data, title, url) => {
        redirects.push(String(url));
        replaceState(data, title, url);
      };
      const stream = new EventTarget();
      const invalidate = (key: string) =>
        stream.dispatchEvent(new MessageEvent("invalidate", { data: JSON.stringify({ keys: [key] }) }));
      Object.assign(window, { redirects, invalidate });
      window.EventSource = function () {
        return Object.assign(stream, { close() {} });
      } as unknown as typeof EventSource;
    });
    await page.route("**/*", (route) => {
      const { pathname } = new URL(route.request().url());
      const file = files.has(pathname) ? pathname : "/index.html";
      return route.fulfill({ body: Buffer.from(files.get(file)!), contentType: TYPES[file.split(".").pop()!] });
    });
    await page.route("**/rpc/*", (route) => app.request(route));
    await use(app);
  },
});
declare const redirects: string[];
declare const renders: number;
declare const invalidate: (key: string) => void;

test("sends every request before any is answered", async ({ app }) => {
  await app.open("/three");
  await app.waitsFor("list", "stats", "get");
  for (const name of ["get", "list", "stats"] as const) await app.answer(name);
  await app.shows("2 listed, 1 in total, Milk");
  expect(app.sent).toEqual({ list: 1, stats: 1, get: 1 });
});

test("requests only what isn't cached, and shares its cache with useQuery", async ({ app }) => {
  await app.open("/stats");
  await app.waitsFor("stats");
  await app.answer("stats");
  await app.shows("1 in total");
  await app.page.getByRole("link", { name: "three" }).click();
  await app.waitsFor("list", "get");
  await app.answer("list");
  await app.answer("get");
  await app.shows("2 listed, 1 in total, Milk");
  await app.page.getByRole("link", { name: "stats" }).click();
  await app.shows("1 in total");
  expect(app.sent).toEqual({ list: 1, stats: 1, get: 1 });
});

test("the same query twice: one request, two results", async ({ app }) => {
  await app.open("/twice");
  await app.waitsFor("stats");
  await app.answer("stats");
  await app.shows("1 and 1");
  expect(app.sent.stats).toBe(1);
});

test("one query failing shows error.tsx; Try again requests only that one", async ({ app }) => {
  await app.open("/three");
  await app.waitsFor("list", "stats", "get");
  await app.answer("list");
  await app.answer("get");
  // The first try and two retries (after 1 s and 2 s), as with `useQuery`.
  for (let i = 0; i < 3; i++) {
    await app.waitsFor("stats");
    await app.answer("stats", "INTERNAL");
  }
  await app.shows("Failed: stats failed");
  await app.page.getByRole("button", { name: "Try again" }).click();
  await app.waitsFor("stats");
  await app.answer("stats");
  await app.shows("2 listed, 4 in total, Milk");
  expect(app.sent).toEqual({ list: 1, stats: 4, get: 1 });
});

const FAILURES = { INTERNAL: "Failed: stats failed", NOT_FOUND: "Not found", UNAUTHORIZED: "Log in" } as const;
for (const code of ["INTERNAL", "NOT_FOUND", "UNAUTHORIZED"] as const) {
  test(`a query failing with ${STATUS[code]} doesn't wait for one that hangs`, async ({ app }) => {
    await app.open("/three");
    await app.waitsFor("list", "stats", "get");
    await app.answer("get");
    const tries = code === "INTERNAL" ? 3 : 1;
    for (let i = 0; i < tries; i++) {
      await app.waitsFor("list", "stats");
      await app.answer("stats", code);
    }
    await app.shows(FAILURES[code]);
    await app.waitsFor("list"); // still not answered

    if (code === "UNAUTHORIZED") {
      // The session is over, so the router dropped the hanging one: the next page asks again.
      await app.page.getByRole("link", { name: "list" }).click();
      await expect.poll(() => app.sent.list).toBe(2);
      await app.answer("list");
      await app.shows("2 listed");
      return;
    }

    // The late answer changes nothing on the page, but it is in the cache.
    const answered = app.page.waitForResponse(/notes\.list/);
    await app.answer("list");
    await (await answered).finished();
    await app.settle();
    await app.shows(FAILURES[code]);
    await app.page.getByRole("link", { name: "list" }).click();
    await app.shows("2 listed");
    expect(app.sent).toEqual({ list: 1, stats: tries, get: 1 });
  });
}

test("Try again while a query hangs requests only the failed one, which may fail again", async ({ app }) => {
  await app.open("/three");
  await app.waitsFor("list", "stats", "get");
  await app.answer("get");
  await app.answer("stats", "BAD_REQUEST");
  await app.shows("Failed: stats failed");
  await app.page.getByRole("button", { name: "Try again" }).click();
  await app.waitsFor("list", "stats");
  await app.answer("stats", "NOT_FOUND");
  await app.shows("Not found");
  expect(app.sent).toEqual({ list: 1, stats: 2, get: 1 });
});

test("Try again while a query hangs: the page shows once both have answered", async ({ app }) => {
  await app.open("/three");
  await app.waitsFor("list", "stats", "get");
  await app.answer("get");
  await app.answer("stats", "BAD_REQUEST");
  await app.shows("Failed: stats failed");
  await app.page.getByRole("button", { name: "Try again" }).click();
  await app.waitsFor("list", "stats");
  await app.answer("stats");
  await app.answer("list");
  await app.shows("2 listed, 2 in total, Milk");
  expect(app.sent).toEqual({ list: 1, stats: 2, get: 1 });
});

test("cached data whose refetch failed doesn't make the page render in a loop", async ({ app }) => {
  await app.open("/stats");
  await app.waitsFor("stats");
  await app.answer("stats");
  await app.shows("1 in total");
  await app.page.evaluate(() => invalidate("notes.stats"));
  await app.waitsFor("stats");
  await app.answer("stats", "BAD_REQUEST");
  await app.settle();
  await app.page.getByRole("link", { name: "three" }).click();
  await app.waitsFor("list", "get");
  await app.settle();
  expect(await app.page.evaluate(() => renders)).toBeLessThan(20);
  await app.answer("list");
  await app.answer("get");
  await app.shows("2 listed, 1 in total, Milk");
});

for (const path of ["/three", "/single"]) {
  const hook = path === "/three" ? "useQueries" : "useQuery";
  const others: Name[] = path === "/three" ? ["list", "stats"] : [];

  test(`${hook}: NOT_FOUND shows not-found.tsx`, async ({ app }) => {
    await app.open(path);
    await app.waitsFor("get", ...others);
    for (const name of others) await app.answer(name);
    await app.answer("get", "NOT_FOUND");
    await app.shows("Not found");
    expect(app.sent.get).toBe(1);
  });

  test(`${hook}: a 401 redirects to /login once`, async ({ app }) => {
    await app.open(path);
    await app.waitsFor("get", ...others);
    await app.answer("get", "UNAUTHORIZED");
    for (const name of others) await app.answer(name);
    await app.shows("Log in");
    const urls = await app.page.evaluate(() => redirects);
    expect(urls.map((url) => new URL(url).searchParams.get("next"))).toEqual([path]);
    expect(app.sent.get).toBe(1);
  });
}

test("each query polls with its own interval", async ({ app }) => {
  app.auto = true;
  await app.open("/poll");
  await app.shows("3 in total, Milk");
  const { list } = app.sent;
  await expect.poll(() => app.sent.list).toBeGreaterThan(list + 5);
  expect(app.sent).toMatchObject({ stats: 3, get: 1 });
});

test("a live update refetches only the query it names", async ({ app }) => {
  app.auto = true;
  await app.open("/three");
  await app.shows("2 listed, 1 in total, Milk");
  await app.page.evaluate(() => invalidate("notes.stats"));
  await app.shows("2 listed, 2 in total, Milk");
  expect(app.sent).toEqual({ list: 1, stats: 2, get: 1 });
});

test("results are typed, and wrong uses don't compile", () => {
  try {
    execFileSync("node_modules/.bin/tsc", ["-p", "e2e/use-queries"], { cwd: web, encoding: "utf8" });
  } catch (error) {
    throw new Error((error as { stdout: string }).stdout);
  }
});
