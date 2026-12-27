// Framework test (not copied into apps): when another user or organization
// becomes active, nothing loaded before may show, and a login leads back to the
// page that asked for it. A query that failed is asked again on the next visit.
// And a page in a layout that loads data opens as soon as it can, and so does
// anything loading.tsx stood in for. The example has no login and no such
// layout, so this builds a small app with the framework's client and pages of
// its own. The test answers for the server, and only when it wants to, so
// nothing depends on how fast anything is.
import { expect as baseExpect, test as base, type BrowserContext, type Page, type Route } from "@playwright/test";
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { extname, join, resolve } from "node:path";
import { build } from "vite";

const expect = baseExpect.configure({ timeout: 30_000 });

const FILES = {
  "app/layout.tsx": `
    import { useRealtime, type LayoutProps } from "northstack";
    import { query } from "../northstack/react";
    const me = query("auth.me" as never) as any;
    export default function Layout({ children }: LayoutProps) {
      useRealtime();
      me.useQuery(null);
      return <main><a href="/">to home</a> <a href="/a">to a</a> <a href="/b">to b</a> <a href="/c">to c</a> <a href="/d">to d</a> {children}</main>;
    }`,
  "app/page.tsx": `
    import { Actions } from "./actions";
    export default () => <><h1>Home</h1><Actions /></>;`,
  "app/not-found.tsx": `export default () => <h1>Not found</h1>;`,
  "app/loading.tsx": `export default () => <p>Loading</p>;`,
  "app/login/page.tsx": `
    import type { PageProps } from "northstack";
    import { Actions } from "../actions";
    export default ({ searchParams }: PageProps) => <><h1>Login</h1><Actions next={searchParams.next} /></>;`,
  // Pages behind a login: a and b in a layout that loads data, c and d without one.
  "app/(in)/layout.tsx": `
    import type { LayoutProps } from "northstack";
    import { query } from "../../northstack/react";
    const header = query("test.header" as never) as any;
    export default ({ children }: LayoutProps) => <><p>header: {header.useQuery(null)}</p>{children}</>;`,
  // A layout with a part of its own that loads two things, one after the other.
  "app/p/layout.tsx": `
    import { Suspense } from "react";
    import { useParams, type LayoutProps } from "northstack";
    import { query } from "../../northstack/react";
    const one = query("test.one" as never) as any;
    const two = query("test.two" as never) as any;
    function Part() {
      const { id } = useParams();
      return <p>part {id}: {two.useQuery([id, one.useQuery(id)])}</p>;
    }
    export default ({ children }: LayoutProps) => <><Suspense fallback="part…"><Part /></Suspense>{children}</>;`,
  "app/p/[id]/page.tsx": `
    import type { PageProps } from "northstack";
    export default ({ params }: PageProps) => <><h1>Item {params.id}</h1><a href="/p/2">to 2</a></>;`,
  ...Object.fromEntries(
    ["(in)/a", "(in)/b", "c"].map((dir) => {
      const name = dir.at(-1);
      const up = "../".repeat(dir.split("/").length);
      return [
        `app/${dir}/page.tsx`,
        `
    import { query } from "${up}../northstack/react";
    import { Actions } from "${up}actions";
    const data = query("test.${name}" as never) as any;
    export default () => <><h1>${name}: {data.useQuery(null)}</h1><Actions /></>;`,
      ];
    }),
  ),
  // Two queries at once: "d: ann@1" if both are Ann's, "d: ann@1 and bob@1" if they're mixed.
  "app/d/page.tsx": `
    import { useQueries } from "northstack";
    import { query } from "../../northstack/react";
    import { Actions } from "../actions";
    const [d1, d2] = ["test.d1", "test.d2"].map((name) => query(name as never) as any);
    export default () => {
      const who = useQueries(d1.query(null), d2.query(null));
      return <><h1>d: {[...new Set(who)].join(" and ")}</h1><Actions /></>;
    };`,
  // Parts that load their data when a button is pressed: one query, three
  // siblings with a query each, and ten queries in one component.
  "app/parts/page.tsx": `
    import { useState } from "react";
    import { useQueries, type PageProps } from "northstack";
    import { query } from "../../northstack/react";
    import { Actions } from "../actions";
    const q = query("test.part" as never) as any;
    const One = ({ id }: { id: string }) => <p>one {id}: {q.useQuery(id)}</p>;
    const All = ({ ids }: { ids: string[] }) => <p>all: {useQueries(...ids.map((id) => q.query(id))).join(" ")}</p>;
    const TEN = Array.from({ length: 10 }, (_, i) => String(i));
    export default ({ searchParams }: PageProps) => {
      const [open, setOpen] = useState("");
      return <>
        <h1>Parts</h1>
        {["one", "siblings", "all"].map((name) => <button key={name} onClick={() => setOpen(name)}>open {name}</button>)}
        <a href="/parts?q=x">to x</a>
        {open === "one" && <One id="1" />}
        {open === "siblings" && ["1", "2", "3"].map((id) => <One key={id} id={id} />)}
        {open === "all" && <All ids={TEN} />}
        {searchParams.q && <One id={searchParams.q} />}
        <Actions />
      </>;
    };`,
  // A button per mutation, once with useMutation and once with call. \`next\` in
  // the page's localStorage is where to go afterwards.
  "app/actions.tsx": `
    import { navigate, sessionChanged } from "northstack";
    import { mutation, queryClient } from "../northstack/react";
    const names = ["auth.login", "auth.signup", "auth.logout", "auth.resetPassword", "orgs.create",
      "orgs.setActive", "orgs.acceptInvite", "orgs.removeMember", "own.login"];
    const all = names.map((name) => ({ name, rpc: mutation(name as never) as any }));
    function done(next?: string) {
      const loaded = queryClient.getQueryCache().getAll().filter((q) => q.state.data !== undefined);
      localStorage.loadedInOnSuccess = String(loaded.length);
      const to = localStorage.next ?? next;
      if (to) navigate(to);
    }
    function Action({ name, rpc, next }: { name: string; rpc: any; next?: string }) {
      const own = name === "own.login";
      const input = { userId: localStorage.userId ?? "me" };
      const m = rpc.useMutation({ onSuccess: () => { if (own) sessionChanged(); done(next); } });
      return <>
        <button onClick={() => m.mutate(input)}>{name}</button>
        <button onClick={async () => { await rpc.call(input); done(next); }}>{name}.call</button>
        {m.error && <p>failed: {m.error.message}</p>}
      </>;
    }
    export const Actions = ({ next }: { next?: string }) => <>{all.map((a) => <Action key={a.name} next={next} {...a} />)}</>;`,
};

/** Runs in every page before the app: live updates the test sends itself, and requests that can't be aborted. */
function inPage() {
  const streams: EventTarget[] = [];
  Object.assign(window, { streams });
  window.EventSource = class extends EventTarget {
    static CLOSED = 2;
    readyState = 1;
    constructor() {
      super();
      streams.push(this);
    }
    close() {
      this.readyState = 2;
    }
  } as unknown as typeof EventSource;
  // So that an answer to the previous user does arrive.
  const realFetch = window.fetch;
  window.fetch = (input, init) => realFetch(input, { ...init, signal: undefined });
}
declare const streams: EventTarget[];

const TYPES: Record<string, string> = { ".js": "text/javascript", ".css": "text/css", ".html": "text/html" };

/** The server: every query returns who asked, e.g. "ann@1" (the user and the organization). */
class Server {
  user: string | null = null;
  org = 1;
  loginFails = false;
  /** What every query gets instead of the data: this status, or no answer at all. */
  fails: 404 | 500 | "dropped" | null = null;
  /** Queries wait for \`release\`. */
  hold = false;
  held: { name: string; who: string; answer: () => Promise<void> }[] = [];
  queries: string[] = [];
  /** How many queries have failed because of `fails`. */
  failed = 0;
  /** The app's files that were requested. */
  files: string[] = [];

  constructor(readonly dist: string) {}

  handle = async (route: Route) => {
    const { pathname } = new URL(route.request().url());
    if (!pathname.startsWith("/rpc/")) {
      this.files.push(pathname);
      const file = join(this.dist, extname(pathname) ? pathname : "index.html");
      if (!existsSync(file)) return route.fulfill({ status: 404 });
      return route.fulfill({ body: readFileSync(file), contentType: TYPES[extname(file)] });
    }
    const name = pathname.slice("/rpc/".length);
    const unauthorized = () =>
      route.fulfill({ status: 401, json: { code: "UNAUTHORIZED", message: "not logged in" } }).catch(() => {});
    if (name === "auth.me") return route.fulfill({ json: this.user && { user: { id: "me" }, org: null } });
    if (!name.startsWith("test.")) {
      if (name.endsWith("ogin") && this.loginFails) return unauthorized();
      if (name === "auth.logout") this.user = null;
      else if (name.startsWith("auth.") || name === "own.login") this.user = "bob";
      else this.org += 1;
      return route.fulfill({ json: null });
    }
    const who = this.user && `${this.user}@${this.org}`;
    this.queries.push(`${name} ${who}`);
    if (this.fails) {
      const code = this.fails === 404 ? "NOT_FOUND" : "INTERNAL";
      if (this.fails === "dropped") await route.abort("connectionreset");
      else await route.fulfill({ status: this.fails, json: { code, message: "broken" } });
      this.failed += 1;
      return;
    }
    const answer = () => (who ? route.fulfill({ json: who }).catch(() => {}) : unauthorized());
    if (!this.hold) return answer();
    this.held.push({ name, who: String(who), answer });
  };

  /** Answer the queries that wait; from now on, or only those sent as \`who\`. */
  async release(who?: string) {
    if (!who) this.hold = false;
    const now = this.held.filter((h) => !who || h.who === who);
    this.held = this.held.filter((h) => !now.includes(h));
    for (const h of now) await h.answer();
  }
}

const test = base.extend<{ server: Server }, { dist: string }>({
  dist: [
    async ({}, use) => {
      const web = resolve(import.meta.dirname, "..");
      const root = mkdtempSync(join(tmpdir(), "northstack-session-"));
      for (const f of ["northstack", "index.html", "package.json", "tsconfig.json", "vite.config.ts"]) {
        cpSync(join(web, f), join(root, f), { recursive: true });
      }
      symlinkSync(join(web, "node_modules"), join(root, "node_modules"));
      for (const [file, code] of Object.entries(FILES)) {
        mkdirSync(join(root, file, ".."), { recursive: true });
        writeFileSync(join(root, file), code);
      }
      await build({ root, configFile: join(root, "vite.config.ts"), logLevel: "error" });
      await use(join(root, "dist"));
      rmSync(root, { recursive: true });
    },
    { scope: "worker" },
  ],
  server: async ({ context, dist }, use) => {
    const server = new Server(dist);
    await context.addInitScript(inPage);
    await context.route("**/*", server.handle);
    await use(server);
  },
});
test.setTimeout(120_000);

const heading = (page: Page, name: string) => page.getByRole("heading", { name, exact: true });
const press = (page: Page, name: string) => page.getByRole("button", { name, exact: true }).click();
const go = (page: Page, name: string) => page.getByRole("link", { name: `to ${name}`, exact: true }).click();

/** Where the mutations' onSuccess navigates. */
const then = (page: Page, next: string) => page.evaluate((next) => void (localStorage.next = next), next);

/** Ann has seen a, b and c, and is on a. */
async function annOnA(page: Page, server: Server) {
  server.user = "ann";
  await page.goto("/c");
  await expect(heading(page, "c: ann@1")).toBeVisible();
  await go(page, "b");
  await expect(heading(page, "b: ann@1")).toBeVisible();
  await go(page, "a");
  await expect(heading(page, "a: ann@1")).toBeVisible();
}

/** The queries wait for the server, and nothing of Ann's first organization is on screen. */
async function showsNothingOld(page: Page, server: Server) {
  await expect.poll(() => server.held.filter((h) => h.who !== "ann@1").length).toBeGreaterThan(0);
  await expect(page.getByText("ann@1").filter({ visible: true })).toHaveCount(0);
}

/** Answer one query, and let the page do what follows from it. */
async function answerAndSettle(page: Page, held: Server["held"][number]) {
  const arrived = page.waitForResponse(`**/rpc/${held.name}`);
  await held.answer();
  await (await arrived).finished();
  await page.evaluate(async () => {
    for (let i = 0; i < 20; i++) await new Promise((resolve) => setTimeout(resolve));
  });
}

for (const path of ["/a", "/c", "/d"]) {
  test(`${path}: logging in leads back to the page that asked for it`, async ({ page, server }) => {
    await page.goto(path);
    await expect(heading(page, "Login")).toBeVisible();
    await expect(page).toHaveURL(`/login?next=%2F${path.slice(1)}`);
    server.loginFails = true;
    await press(page, "auth.login");
    await expect(page.getByText("failed: not logged in")).toBeVisible();
    server.loginFails = false;
    await press(page, "auth.login");
    await expect(heading(page, `${path.slice(1)}: bob@1`)).toBeVisible();
    await expect(page).toHaveURL(path);
  });
}

const CHANGES: Record<string, string> = {
  "auth.login": "bob@1",
  "auth.signup": "bob@1",
  "auth.resetPassword": "bob@1",
  "orgs.create": "ann@2",
  "orgs.setActive": "ann@2",
  "orgs.acceptInvite": "ann@2",
  "orgs.removeMember": "ann@2",
};
// Not built in: calls sessionChanged() in onSuccess.
const OWN = [["own.login", "bob@1"]] as const;
const BUILT_IN = Object.entries(CHANGES).flatMap(([name, who]) => [[name, who], [`${name}.call`, who]] as const);
for (const [button, who] of [...BUILT_IN, ...OWN]) {
  test(`${button}: the next page shows nothing old`, async ({ page, server }) => {
    await annOnA(page, server);
    await then(page, "/b");
    server.hold = true;
    await press(page, button);
    await expect(page).toHaveURL("/b");
    expect(await page.evaluate(() => localStorage.loadedInOnSuccess)).toBe("0");
    await showsNothingOld(page, server);
    await server.release();
    await expect(heading(page, `b: ${who}`)).toBeVisible();
    await expect(page.getByText(`header: ${who}`)).toBeVisible();
  });
}

for (const button of ["auth.logout", "auth.logout.call"]) {
  test(`${button}, then another user logs in without a reload`, async ({ page, server }) => {
    await annOnA(page, server);
    await then(page, "/login?next=/b");
    await press(page, button);
    await expect(heading(page, "Login")).toBeVisible();
    await page.evaluate(() => localStorage.removeItem("next"));
    server.hold = true;
    await press(page, "auth.login");
    await expect(page).toHaveURL("/b");
    await showsNothingOld(page, server);
    await server.release();
    await expect(heading(page, "b: bob@1")).toBeVisible();
  });

  test(`${button} to a public page stays there`, async ({ page, server }) => {
    await annOnA(page, server);
    await then(page, "/");
    // The new page's code waits until the old page has heard that it's logged out.
    let arrived = () => {};
    const heard = new Promise<void>((resolve) => (arrived = resolve));
    await page.route(/\/assets\/page-/, async (route) => {
      await heard;
      await route.fallback();
    });
    const refused = page.waitForResponse((r) => r.status() === 401);
    await press(page, button);
    await refused;
    await page.evaluate(() => new Promise((resolve) => setTimeout(resolve, 50)));
    arrived();
    await expect(heading(page, "Home")).toBeVisible();
    await expect(page).toHaveURL("/");
  });
}

test("the page on screen hides the old organization's data and loads again", async ({ page, server }) => {
  await annOnA(page, server);
  server.hold = true;
  await press(page, "orgs.setActive");
  await showsNothingOld(page, server);
  await server.release();
  await expect(heading(page, "a: ann@2")).toBeVisible();
  await expect(page.getByText("header: ann@2")).toBeVisible();
});

test("logging out on a page without navigating leads to the login page", async ({ page, server }) => {
  await annOnA(page, server);
  await press(page, "auth.logout");
  await expect(heading(page, "Login")).toBeVisible();
  await expect(page).toHaveURL("/login?next=%2Fa");
});

test("an answer to the previous user that comes late is dropped", async ({ page, server }) => {
  await annOnA(page, server);
  server.hold = true;
  await page.evaluate(() => {
    streams.at(-1)!.dispatchEvent(new MessageEvent("invalidate", { data: `{"keys":["test.a"]}` }));
  });
  await expect.poll(() => server.held.map((h) => `${h.name} ${h.who}`)).toEqual(["test.a ann@1"]);
  await press(page, "auth.login");
  await showsNothingOld(page, server);
  await server.release("bob@1");
  await expect(heading(page, "a: bob@1")).toBeVisible();
  const late = page.waitForResponse("**/rpc/test.a");
  await server.release("ann@1");
  await (await late).finished();
  await go(page, "b");
  await server.release();
  await expect(heading(page, "b: bob@1")).toBeVisible();
  await go(page, "a");
  await expect(heading(page, "a: bob@1")).toBeVisible();
});

test("useQueries: answers to the previous user that come late are dropped", async ({ page, server }) => {
  server.user = "ann";
  await page.goto("/d");
  await expect(heading(page, "d: ann@1")).toBeVisible();
  server.hold = true;
  await page.evaluate(() => {
    streams.at(-1)!.dispatchEvent(new MessageEvent("invalidate", { data: `{"keys":["test"]}` }));
  });
  await expect.poll(() => server.held.map((h) => h.who)).toEqual(["ann@1", "ann@1"]);
  await press(page, "auth.login");
  await showsNothingOld(page, server);
  await expect.poll(() => server.held.map((h) => h.who)).toEqual(["ann@1", "ann@1", "bob@1", "bob@1"]);
  // Ann's first answer comes before Bob's, her second one after.
  const [first, second] = server.held;
  await answerAndSettle(page, first!);
  await expect(page.getByText("ann@1").filter({ visible: true })).toHaveCount(0);
  await server.release("bob@1");
  await expect(heading(page, "d: bob@1")).toBeVisible();
  await answerAndSettle(page, second!);
  await expect(heading(page, "d: bob@1")).toBeVisible();
  await go(page, "home");
  await expect(heading(page, "Home")).toBeVisible();
  await go(page, "d");
  await expect(heading(page, "d: bob@1")).toBeVisible();
});

test("useQueries: a 401 doesn't come back after the login", async ({ page, server }) => {
  server.hold = true;
  await page.goto("/d");
  await expect.poll(() => server.held.map((h) => h.name).sort()).toEqual(["test.d1", "test.d2"]);
  // One 401 is enough for the login page; the other one is still on its way after the login.
  const [first, second] = server.held;
  await first!.answer();
  await expect(heading(page, "Login")).toBeVisible();
  await press(page, "auth.login");
  await expect(page).toHaveURL("/d");
  await expect.poll(() => server.held.filter((h) => h.who === "bob@1").length).toBe(2);
  await answerAndSettle(page, second!);
  await expect(page).toHaveURL("/d");
  await server.release("bob@1");
  await expect(heading(page, "d: bob@1")).toBeVisible();
});

for (const path of ["c", "d"]) {
  test(`${path}: a page still loading when the user changes loads as the new user`, async ({ page, server }) => {
    const all = (who: string) => (path === "d" ? [who, who] : [who]); // d has two queries
    server.user = "ann";
    await page.goto("/");
    server.hold = true;
    await go(page, path);
    await expect.poll(() => server.held.map((h) => h.who)).toEqual(all("ann@1"));
    // Another tab logs in as Bob.
    const other = await page.context().newPage();
    await other.goto("/");
    await press(other, "auth.login");
    await expect.poll(() => server.held.map((h) => h.who)).toEqual([...all("ann@1"), ...all("bob@1")]);
    await server.release();
    await expect(heading(page, `${path}: bob@1`)).toBeVisible();
  });
}

test("back after a switch shows nothing old", async ({ page, server }) => {
  await annOnA(page, server);
  await press(page, "orgs.setActive");
  await expect(heading(page, "a: ann@2")).toBeVisible();
  server.hold = true;
  await page.goBack();
  await expect(page).toHaveURL("/b");
  await showsNothingOld(page, server);
  await server.release();
  await expect(heading(page, "b: ann@2")).toBeVisible();
});

test("other tabs follow", async ({ page, context, server }: { page: Page; context: BrowserContext; server: Server }) => {
  await annOnA(page, server);
  const other = await context.newPage();
  await other.goto("/");
  server.hold = true;
  await press(other, "orgs.setActive");
  await showsNothingOld(page, server);
  await server.release();
  await expect(heading(page, "a: ann@2")).toBeVisible();
  await press(other, "auth.logout");
  await expect(heading(page, "Login")).toBeVisible();
});

test("live updates move to a new connection", async ({ page, server }) => {
  await annOnA(page, server);
  const before = await page.evaluate(() => streams.length);
  await press(page, "orgs.setActive");
  await expect(heading(page, "a: ann@2")).toBeVisible();
  await expect(page.getByText("header: ann@2")).toBeVisible();
  const { length } = server.queries;
  // An event on the old connection does nothing; one on the new connection refetches.
  await page.evaluate((before) => {
    const send = (s: EventTarget, key: string) =>
      s.dispatchEvent(new MessageEvent("invalidate", { data: JSON.stringify({ keys: [key] }) }));
    for (const s of streams.slice(0, before)) send(s, "test.header");
    for (const s of streams.slice(before)) send(s, "test.a");
  }, before);
  await expect.poll(() => server.queries.slice(length)).toEqual(["test.a ann@2"]);
});

// Once React has shown a fallback, it holds the content back until 300 ms have
// passed. The router avoids that, also when a layout takes over 100 ms. In these
// tests such content never appears: long timers don't run after `stopLongTimers`.
async function openTimed(page: Page, server: Server, path: string) {
  server.user = "ann";
  await page.addInitScript(() => {
    const realSetTimeout = window.setTimeout;
    const setTimeout = (run: () => void, ms = 0) =>
      ms > 20 && document.title === "no long timers" ? 0 : realSetTimeout(run, ms);
    Object.assign(window, { setTimeout });
  });
  await page.goto(path);
}
const stopLongTimers = (page: Page) => page.evaluate(() => void (document.title = "no long timers"));
/** From now on no time passes either, so 300 ms are never over, however slow the machine is. */
async function stopTime(page: Page) {
  await stopLongTimers(page);
  await page.evaluate(() => {
    const now = performance.now();
    performance.now = () => now;
  });
}
/** Records in `window.shown` what comes and goes: "loading" and every part of /parts. */
const record = (page: Page) =>
  page.evaluate(() => {
    const shown: string[] = [];
    let last = "";
    const look = () => {
      const visible = [...document.querySelectorAll("main p, body p")].filter((p) => p.getClientRects().length > 0);
      const now = [...new Set(visible.map((p) => p.textContent!.split(":")[0]!))].filter((t) => /^(Loading|one|all)/.test(t)).join(", ");
      if (now !== last) shown.push((last = now) || "-");
    };
    new MutationObserver(look).observe(document, { childList: true, subtree: true, attributes: true, characterData: true });
    Object.assign(window, { shown });
  });
const shown = (page: Page) => page.evaluate(() => (window as unknown as { shown: string[] }).shown);
const loading = (page: Page) => page.getByText("Loading", { exact: true });

test("a part that loads data when it opens shows as soon as its data is there", async ({ page, server }) => {
  await openTimed(page, server, "/parts");
  await expect(heading(page, "Parts")).toBeVisible();
  await stopTime(page);
  await record(page);
  server.hold = true;
  await press(page, "open one");
  await expect(loading(page)).toBeVisible();
  await expect.poll(() => server.held.length).toBe(1);
  await server.release();
  await expect(page.getByText("one 1: ann@1")).toBeVisible();
  await expect(heading(page, "Parts")).toBeVisible();
  expect(await shown(page)).toEqual(["Loading", "one 1"]);
});

test("the next page shows as soon as its data is there after a switch of organization", async ({ page, server }) => {
  await openTimed(page, server, "/a");
  await expect(heading(page, "a: ann@1")).toBeVisible();
  await then(page, "/b");
  await stopTime(page);
  server.hold = true;
  await press(page, "orgs.setActive");
  await expect(loading(page)).toBeVisible();
  await showsNothingOld(page, server);
  await server.release("ann@2"); // the layout's query, and those of the page that was left
  await expect(page.getByText("header: ann@2")).toBeVisible();
  await expect(page.getByText("ann@1").filter({ visible: true })).toHaveCount(0);
  await expect.poll(() => server.held.map((h) => `${h.name} ${h.who}`)).toContain("test.b ann@2");
  await server.release();
  await expect(heading(page, "b: ann@2")).toBeVisible();
});

test("sibling parts whose data arrives one by one appear together, once", async ({ page, server }) => {
  await openTimed(page, server, "/parts");
  await expect(heading(page, "Parts")).toBeVisible();
  await stopTime(page);
  await record(page);
  server.hold = true;
  await press(page, "open siblings");
  await expect.poll(() => server.held.length).toBe(3);
  for (const held of [...server.held].reverse()) {
    await expect(loading(page)).toBeVisible();
    await answerAndSettle(page, held);
  }
  await expect(page.getByText("one 3: ann@1")).toBeVisible();
  expect(await shown(page)).toEqual(["Loading", "one 1, one 2, one 3"]);
});

test("leaving while a part loads: its late answer changes nothing", async ({ page, server }) => {
  await openTimed(page, server, "/parts");
  await expect(heading(page, "Parts")).toBeVisible();
  server.hold = true;
  await press(page, "open one");
  await expect(loading(page)).toBeVisible();
  await expect.poll(() => server.held.length).toBe(1);
  const [late] = server.held;
  server.held = [];
  // The next page is held: its data isn't there yet when the late answer comes.
  await page.evaluate(() => {
    const a = Object.assign(document.createElement("a"), { href: "/c", textContent: "out" });
    document.body.append(a);
    a.click();
  });
  await expect.poll(() => server.held.map((h) => h.name)).toEqual(["test.c"]);
  await answerAndSettle(page, late!);
  await expect(page).toHaveURL("/c");
  await expect(page.getByText("one 1")).toHaveCount(0);
  await server.release();
  await expect(heading(page, "c: ann@1")).toBeVisible();
});

test("a search that changes a query keeps the page until the answer is there", async ({ page, server }) => {
  await openTimed(page, server, "/parts?q=milk");
  await expect(page.getByText("one milk: ann@1")).toBeVisible();
  await stopTime(page);
  await record(page);
  server.hold = true;
  await go(page, "x");
  await expect.poll(() => server.held.length).toBe(1);
  await expect(page.getByText("one milk: ann@1")).toBeVisible();
  await server.release();
  await expect(page.getByText("one x: ann@1")).toBeVisible();
  expect(await shown(page)).toEqual(["one x"]);
});

test("a page in a slow layout opens as soon as its data is there", async ({ page, server }) => {
  await openTimed(page, server, "/");
  await expect(heading(page, "Home")).toBeVisible();
  server.hold = true;
  await go(page, "a");
  await expect.poll(() => server.held.length).toBe(1); // the layout's query
  await page.waitForTimeout(150);
  await expect(heading(page, "Home")).toBeVisible();

  await stopLongTimers(page);
  await server.release("ann@1");
  await expect(page.getByText("header: ann@1")).toBeVisible();
  await expect(page.getByText("Loading", { exact: true })).toBeVisible();
  await expect.poll(() => server.held.length).toBe(1); // the page's query
  await server.release();
  await expect(heading(page, "a: ann@1")).toBeVisible();
});

test("a page's code loads while its layout waits for data", async ({ page, server }) => {
  server.user = "ann";
  await page.goto("/");
  await expect(heading(page, "Home")).toBeVisible();
  server.hold = true;
  const { length } = server.files;
  await go(page, "a");
  await expect.poll(() => server.held.map((h) => h.name)).toEqual(["test.header"]);
  await expect.poll(() => server.files.slice(length)).toEqual([expect.stringMatching(/\/page-.*\.js$/)]);
  await server.release();
  await expect(heading(page, "a: ann@1")).toBeVisible();
  expect(server.files.length).toBe(length + 1);
});

test("a slow part of a layout, in a <Suspense> of its own, shows as soon as its data is there", async ({ page, server }) => {
  await openTimed(page, server, "/p/1");
  await expect(page.getByText("part 1: ann@1")).toBeVisible();
  server.hold = true;
  await go(page, "2");
  await expect.poll(() => server.held.length).toBe(1);
  await page.waitForTimeout(150);
  await expect(heading(page, "Item 1")).toBeVisible();

  await stopLongTimers(page);
  await server.release("ann@1");
  await expect.poll(() => server.held.length).toBe(1);
  await server.release();
  await expect(page.getByText("part 2: ann@1")).toBeVisible();
  await expect(heading(page, "Item 2")).toBeVisible();
});

test("removing somebody else keeps the page", async ({ page, server }) => {
  await annOnA(page, server);
  await page.evaluate(() => void (localStorage.userId = "somebody"));
  await page.reload();
  await expect(heading(page, "a: ann@1")).toBeVisible();
  server.hold = true;
  await press(page, "orgs.removeMember");
  await expect.poll(() => server.held.length).toBeGreaterThan(0);
  await expect(heading(page, "a: ann@1")).toBeVisible();
});

// In a, the layout's query fails as well; c only has its own; d has two.
for (const path of ["a", "c", "d"]) {
  const queries = path === "d" ? 2 : 1;
  // The requests one visit makes: only errors that may go away are tried again, twice.
  for (const [fails, tries] of [[500, 3], ["dropped", 3], [404, 1]] as const) {
    const requests = tries * queries;
    test(`${path}: after a failed load (${fails}) the next visit asks again, and nothing before it`, async ({ page, server }) => {
      server.user = "ann";
      await page.clock.install(); // retries of a 500 wait on the clock
      await page.goto("/");
      server.fails = fails;
      await go(page, path);
      const error = heading(page, fails === 404 ? "Not found" : "Something went wrong");
      // The error shows as soon as one query has failed for good; d's other one
      // may still be at an earlier try. Wait for that, then for one too many.
      const asked = async (count: number) => {
        await expect(async () => {
          await page.clock.runFor(10_000);
          expect(server.failed).toBeGreaterThanOrEqual(count);
        }).toPass();
        await page.clock.runFor(60_000);
        expect(server.queries).toHaveLength(count);
      };
      await expect(async () => {
        await page.clock.runFor(10_000);
        await expect(error).toBeVisible({ timeout: 100 });
      }).toPass();
      await asked(requests);
      await expect(error).toBeVisible();

      // Still broken on the second visit: again no more than one visit's requests.
      await page.goBack();
      await expect(heading(page, "Home")).toBeVisible();
      await go(page, path);
      await expect(async () => {
        await page.clock.runFor(10_000);
        await expect(error).toBeVisible({ timeout: 100 });
      }).toPass();
      await asked(2 * requests);

      server.fails = null;
      await page.goBack();
      await expect(heading(page, "Home")).toBeVisible();
      await go(page, path);
      await expect(heading(page, `${path}: ann@1`)).toBeVisible();
    });
  }

  test(`${path}: Try again asks again`, async ({ page, server }) => {
    server.user = "ann";
    await page.clock.install();
    await page.goto("/");
    server.fails = 500;
    await go(page, path);
    const retry = page.getByRole("button", { name: "Try again" });
    await expect(async () => {
      await page.clock.runFor(10_000);
      await expect(retry).toBeVisible({ timeout: 100 });
    }).toPass();
    server.fails = null;
    await retry.click();
    await expect(async () => {
      await page.clock.runFor(1_000);
      await expect(heading(page, `${path}: ann@1`)).toBeVisible({ timeout: 100 });
    }).toPass();
  });

  test(`${path}: a 401 leads to the login page once`, async ({ page, server }) => {
    await page.goto("/");
    await page.evaluate(() => {
      const replace = history.replaceState.bind(history);
      localStorage.redirects = "0";
      history.replaceState = (...args) => {
        localStorage.redirects = String(Number(localStorage.redirects) + 1);
        replace(...args);
      };
    });
    await go(page, path);
    await expect(heading(page, "Login")).toBeVisible();
    await expect(page).toHaveURL(`/login?next=%2F${path}`);
    expect(server.queries).toHaveLength(queries);
    expect(await page.evaluate(() => localStorage.redirects)).toBe("1");
    await page.goBack();
    await expect(heading(page, "Home")).toBeVisible();
  });
}
