// Framework test (not copied into apps): a page whose code didn't load can be
// opened once the server or the network is back, also after a deploy. Browsers
// load and remember modules in their own way, so nothing is intercepted: this
// builds a small app, twice, and serves it with a server that fails on request.
import { expect as baseExpect, test as base, type BrowserContext, type Page } from "@playwright/test";
import { cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { basename, extname, join, resolve } from "node:path";
import { build } from "vite";

const expect = baseExpect.configure({ timeout: 30_000 });

const shared = (name: string) => `
  import { Shared } from "../shared";
  export default () => <><h1 title="the page ${name}">${name}</h1><Shared /></>;`;
const files = (release: string) => ({
  "app/layout.tsx": `
    import { useEffect, useState } from "react";
    import type { LayoutProps } from "northstack";
    export default function Layout({ children }: LayoutProps) {
      const [typed, setTyped] = useState("");
      return <main><input aria-label="note" value={typed} onChange={(e) => setTyped(e.target.value)} />
        <a href="/a">to a</a> <a href="/b">to b</a> <a href="/">to home</a> {children}</main>;
    }`,
  "app/page.tsx": `export default () => <h1>Home</h1>;`,
  "app/loading.tsx": `export default () => <p>Loading</p>;`,
  // With localStorage.auto, an error page that retries by itself.
  "app/error.tsx": `
    import { useEffect } from "react";
    import type { ErrorProps } from "northstack";
    export default function ErrorPage({ retry }: ErrorProps) {
      useEffect(() => {
        if (!localStorage.auto) return;
        const timer = setTimeout(retry, 20);
        return () => clearTimeout(timer);
      });
      return <><h1>Failed</h1><button onClick={retry}>Try again</button></>;
    }`,
  // Two pages that import the same file, so it's a file of its own.
  "app/shared.tsx": `export const Shared = () => <p>shared, release ${release}</p>;`,
  "app/a/page.tsx": shared("a"),
  "app/b/page.tsx": shared("b"),
});

async function buildApp(release: string): Promise<string> {
  const web = resolve(import.meta.dirname, "..");
  const root = mkdtempSync(join(tmpdir(), "northstack-page-files-"));
  for (const f of ["northstack", "index.html", "package.json", "tsconfig.json", "vite.config.ts"]) {
    cpSync(join(web, f), join(root, f), { recursive: true });
  }
  symlinkSync(join(web, "node_modules"), join(root, "node_modules"));
  for (const [file, code] of Object.entries(files(release))) {
    mkdirSync(join(root, file, ".."), { recursive: true });
    writeFileSync(join(root, file), code);
  }
  await build({ root, configFile: join(root, "vite.config.ts"), logLevel: "error" });
  return root;
}

const TYPES: Record<string, string> = { ".js": "text/javascript", ".css": "text/css", ".html": "text/html" };

class Server {
  /** Requests for this file fail. */
  broken = "";
  how: 500 | "dropped" = "dropped";
  /** Not even index.html is served. */
  down = false;
  /** Requests for this file wait for `release`. */
  hold = "";
  held: (() => void)[] = [];
  requests: string[] = [];
  url = "";
  readonly #http = createServer((req, res) => {
    const { pathname } = new URL(req.url!, "http://x");
    const name = basename(pathname);
    // What the browser asks for by itself is none of our business.
    if (name === "favicon.ico" || pathname === "/events") return void res.writeHead(404).end();
    this.requests.push(extname(pathname) ? name : "index.html");
    const answer = () => this.#answer(pathname, name, req, res);
    if (this.hold && name === this.hold) this.held.push(answer);
    else answer();
  });

  constructor(public root: string) {}
  #answer(pathname: string, name: string, req: IncomingMessage, res: ServerResponse) {
    if (this.down || (this.broken && name === this.broken)) {
      return void (this.how === 500 ? res.writeHead(500).end() : req.socket.destroy());
    }
    const file = join(this.root, "dist", extname(pathname) ? pathname : "index.html");
    if (!existsSync(file)) return void res.writeHead(404).end();
    res.writeHead(200, {
      "content-type": TYPES[extname(file)] ?? "application/octet-stream",
      "cache-control": pathname.startsWith("/assets/") ? "public, max-age=31536000, immutable" : "no-cache",
    });
    res.end(readFileSync(file));
  }
  release() {
    this.hold = ""; // browsers ask again after a dropped answer
    for (const answer of this.held.splice(0)) answer();
  }
  async start() {
    // Not localhost: that's two addresses, and another program may have this port on the other one.
    await new Promise<void>((done) => this.#http.listen(0, "127.0.0.1", done));
    this.url = `http://127.0.0.1:${(this.#http.address() as AddressInfo).port}`;
  }
  async stop() {
    this.#http.closeAllConnections();
    await new Promise((done) => this.#http.close(done));
  }
  /** The built file that contains `text`. */
  file(text: string): string {
    const dir = join(this.root, "dist/assets");
    return readdirSync(dir).find((f) => f.endsWith(".js") && readFileSync(join(dir, f), "utf8").includes(text))!;
  }
  /** How often index.html was served or asked for. */
  get pages() {
    return this.requests.filter((r) => r === "index.html").length;
  }
}

const test = base.extend<{ server: Server }, { releases: string[] }>({
  releases: [
    async ({}, use) => {
      const roots = [await buildApp("1"), await buildApp("2")];
      await use(roots);
      for (const root of roots) rmSync(root, { recursive: true });
    },
    { scope: "worker" },
  ],
  server: async ({ releases }, use) => {
    const server = new Server(releases[0]!);
    await server.start();
    await use(server);
    await server.stop();
  },
});
test.setTimeout(120_000);

const heading = (page: Page, name: string) => page.getByRole("heading", { name, exact: true });
const go = (page: Page, name: string) => page.getByRole("link", { name: `to ${name}`, exact: true }).click();
const loading = (page: Page) => page.getByText("Loading", { exact: true });
const tryAgain = (page: Page) => page.getByRole("button", { name: "Try again" }).click();

/** The home page, with something typed into the layout: a reload would lose it. */
async function home(page: Page, server: Server) {
  await page.goto(server.url);
  await expect(heading(page, "Home")).toBeVisible();
  await page.getByLabel("note").fill("typed");
  server.requests = [];
}
const keptTyped = (page: Page) => expect(page.getByLabel("note")).toHaveValue("typed");
/** The page has been loaded again. */
const reloaded = (page: Page) => expect(page.getByLabel("note")).toHaveValue("");

async function opensWhenBackOnline(page: Page, context: BrowserContext, server: Server) {
  await home(page, server);
  await context.setOffline(true);
  await go(page, "a");
  await expect(heading(page, "Failed")).toBeVisible();
  await context.setOffline(false);
}

test("a page first opened offline opens when the network is back", async ({ page, context, server }) => {
  await opensWhenBackOnline(page, context, server);
  await expect(heading(page, "a")).toBeVisible();
  await expect(page.getByText("shared, release 1")).toBeVisible();
  await keptTyped(page);
  expect(server.pages).toBe(0);
});

test("back online while the server still fails: the error stays, without a reload", async ({ page, context, server }) => {
  server.broken = server.file("shared, release");
  await opensWhenBackOnline(page, context, server);
  await expect.poll(() => server.requests).toContain(server.broken);
  await expect(heading(page, "Failed")).toBeVisible();
  await keptTyped(page);
  expect(server.pages).toBe(0);
});

for (const how of [500, "dropped"] as const) {
  test(`a file that a page imports failed (${how}): Try again opens the page`, async ({ page, server }) => {
    await home(page, server);
    server.broken = server.file("shared, release");
    server.how = how;
    await go(page, "a");
    await expect(heading(page, "Failed")).toBeVisible();
    server.broken = "";
    await tryAgain(page);
    await expect(heading(page, "a")).toBeVisible();
    await go(page, "b"); // imports the same file
    await expect(heading(page, "b")).toBeVisible();
  });
}

test("a page whose file a deploy removed: Try again gets the new release", async ({ page, server, releases }) => {
  await home(page, server);
  server.root = releases[1]!;
  await go(page, "a");
  await expect(heading(page, "Failed")).toBeVisible();
  await keptTyped(page);
  expect(server.pages).toBe(0); // only a click reloads
  await tryAgain(page);
  await expect(heading(page, "a")).toBeVisible();
  await expect(page.getByText("shared, release 2")).toBeVisible();
  await expect(page).toHaveURL(`${server.url}/a`);
});

test("a file that keeps failing: one reload per click, none by itself", async ({ page, server }) => {
  await home(page, server);
  server.broken = server.file("shared, release");
  server.how = 500;
  await go(page, "a");
  await expect(heading(page, "Failed")).toBeVisible();
  for (const click of [1, 2]) {
    if (click === 2) await page.getByLabel("note").fill("typed");
    server.requests = [];
    await tryAgain(page);
    await reloaded(page);
    await expect(heading(page, "Failed")).toBeVisible();
    // The check for a server that answers, and the reload.
    expect(server.pages).toBe(2);
  }
});

test("the server is down: Try again keeps the error page", async ({ page, server }) => {
  await home(page, server);
  server.down = true;
  await go(page, "a");
  await expect(heading(page, "Failed")).toBeVisible();
  await tryAgain(page);
  await expect.poll(() => server.pages).toBeGreaterThan(0); // the check
  await expect(heading(page, "Failed")).toBeVisible();
  await keptTyped(page);
  server.down = false;
  await tryAgain(page);
  await expect(heading(page, "a")).toBeVisible();
});

// Once React has shown loading.tsx, it holds the page back until 300 ms have passed,
// unless the router announces that the code is there. Here 300 ms never pass.
for (const how of ["the network is back", "Try again"]) {
  test(`${how}: what comes shows at once, an error or the page`, async ({ page, context, server }) => {
    const clicked = how === "Try again";
    await page.addInitScript(() => {
      const { setTimeout } = window;
      const short = (run: () => void, ms = 0) => (ms > 20 && document.title === "no time passes" ? 0 : setTimeout(run, ms));
      Object.assign(window, { setTimeout: short });
    });
    await home(page, server);
    const file = server.file("the page a");
    if (clicked) server.broken = file;
    else await context.setOffline(true);
    await go(page, "a");
    await expect(heading(page, "Failed")).toBeVisible();
    await page.evaluate(() => {
      const now = performance.now();
      performance.now = () => now;
      document.title = "no time passes";
    });
    const again = async () => {
      server.hold = file;
      if (clicked) await tryAgain(page);
      else {
        await context.setOffline(true);
        await context.setOffline(false);
      }
      await expect(loading(page)).toBeVisible();
      await expect.poll(() => server.held.length).toBeGreaterThan(0);
    };

    await again();
    server.down = true;
    server.release();
    await expect(heading(page, "Failed")).toBeVisible();
    await expect(loading(page)).toHaveCount(0);

    server.down = false;
    server.broken = "";
    await again();
    server.release();
    await expect(heading(page, "a")).toBeVisible();
    await expect(loading(page)).toHaveCount(0);
    await keptTyped(page);
  });
}

test("an error page that retries by itself doesn't reload over and over", async ({ page, server }) => {
  // Nobody clicks here, but what Playwright runs in the page (for a trace, say) counts as a click.
  await page.addInitScript(() => {
    localStorage.auto = "1";
    Object.defineProperty(navigator, "userActivation", { value: { isActive: false } });
  });
  server.broken = server.file("the page a");
  server.how = 500;
  await page.goto(`${server.url}/a`);
  const tries = () => server.requests.filter((r) => r === server.broken).length;
  await expect.poll(tries).toBeGreaterThan(5);
  expect(server.pages).toBe(1);
});
