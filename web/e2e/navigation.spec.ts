// Moving between pages in the example app (deleted by `just remove-example`).
import { expect, test, type Page } from "@playwright/test";

const loading = (page: Page) => page.getByText("Loading…", { exact: true });
const about = (page: Page) => page.getByRole("heading", { name: "About" });
const notes = (page: Page) => page.getByRole("heading", { name: "Notes" });

/** Open the notes list, then stop the page's clock: timers only run in `clock.runFor`. */
async function openWithStoppedClock(page: Page) {
  await page.clock.install();
  await page.goto("/");
  await expect(notes(page)).toBeVisible();
  await page.clock.pauseAt(new Date(Date.now() + 60_000));
}

test("a page that loads fast replaces the old one without loading.tsx", async ({ page }) => {
  await openWithStoppedClock(page);
  await page.evaluate(() => {
    const seen = () => document.body.innerText.includes("Loading…") && (document.title = "saw loading.tsx");
    new MutationObserver(seen).observe(document.body, { childList: true, subtree: true });
  });
  // No timer runs, so this only passes if nothing holds the finished page back.
  await page.getByRole("link", { name: "About", exact: true }).click();
  await expect(about(page)).toBeVisible();
  await expect(page).toHaveTitle(/^About/);
});

test("a slow page shows loading.tsx after 100 ms and can be left again", async ({ page }) => {
  let release = () => {};
  const released = new Promise<void>((resolve) => (release = resolve));
  await openWithStoppedClock(page);
  await page.route(/\/assets\/page-/, async (route) => {
    await released;
    await route.continue();
  });

  // The URL changes at once; the old page stays for the first 100 ms.
  const requested = page.waitForRequest(/\/assets\/page-/);
  await page.getByRole("link", { name: "About", exact: true }).click();
  await expect(page).toHaveURL(/\/about$/);
  await requested; // React is waiting for the page now
  await page.clock.runFor(90);
  await expect(notes(page)).toBeVisible();
  await expect(loading(page)).toHaveCount(0);
  await page.clock.runFor(20);
  await expect(loading(page)).toBeVisible();
  await expect(notes(page)).toHaveCount(0);

  await page.goBack();
  await expect(notes(page)).toBeVisible();
  await page.clock.runFor(1_000);
  await expect(notes(page)).toBeVisible();

  await page.getByRole("link", { name: "About", exact: true }).click();
  release();
  await expect(about(page)).toBeVisible();
});

test("the last of several quick clicks wins", async ({ page }) => {
  await page.goto("/");
  await expect(notes(page)).toBeVisible();
  await page.evaluate(() => {
    for (const href of ["/about", "/", "/about", "/nope", "/about"]) {
      const a = Object.assign(document.createElement("a"), { href });
      document.body.append(a);
      a.click();
      a.remove();
    }
  });
  await expect(about(page)).toBeVisible();
  await expect(page).toHaveURL(/\/about$/);
});

test("scrolls to the top with the new page, and back restores the position", async ({ page }) => {
  await page.setViewportSize({ width: 800, height: 300 });
  await page.goto("/");
  await expect(notes(page)).toBeVisible();
  await page.evaluate(() => scrollTo(0, 150));
  await page.getByRole("link", { name: "About", exact: true }).click();
  await expect(about(page)).toBeVisible();
  expect(await page.evaluate(() => scrollY)).toBe(0);
  await page.goBack();
  await expect(notes(page)).toBeVisible();
  await expect.poll(() => page.evaluate(() => scrollY)).toBe(150);
});

/** Open the notes list, then fail to open About because its code doesn't load. */
async function openAboutOffline(page: Page) {
  let offline = true;
  await page.goto("/");
  await expect(notes(page)).toBeVisible();
  await page.route(/\/assets\/page-/, (route) => (offline ? route.abort() : route.continue()));
  await page.getByRole("link", { name: "About", exact: true }).click();
  await expect(page.getByRole("heading", { name: "Something went wrong" })).toBeVisible();
  return { goOnline: () => (offline = false) };
}

test("a page whose code failed to load works after Try again", async ({ page }) => {
  const { goOnline } = await openAboutOffline(page);
  goOnline();
  await page.getByRole("button", { name: "Try again" }).click();
  await expect(about(page)).toBeVisible();
});

test("a page whose code failed to load works on the next visit", async ({ page }) => {
  const { goOnline } = await openAboutOffline(page);
  await page.getByRole("link", { name: "Notes", exact: true }).click();
  await expect(notes(page)).toBeVisible();
  goOnline();
  await page.getByRole("link", { name: "About", exact: true }).click();
  await expect(about(page)).toBeVisible();
});

test("a double click on a link adds one history entry", async ({ page }) => {
  await page.goto("/");
  await expect(notes(page)).toBeVisible();
  // Both clicks land before the page changes.
  await page.getByRole("link", { name: "About", exact: true }).evaluate((a: HTMLElement) => {
    a.click();
    a.click();
  });
  await expect(about(page)).toBeVisible();
  await page.goBack();
  await expect(notes(page)).toBeVisible();
});

test("a page opens while the old one keeps updating", async ({ page, request }) => {
  const created = await request.post("/rpc/notes.create", {
    data: { title: `Busy ${Date.now()}`, body: "", priority: "normal" },
  });
  const note = await created.json();
  // A list that takes a while to render.
  await page.route(/\/rpc\/notes\.list/, (route) => {
    const row = (i: number) => ({ ...note, wordCount: 0, id: i ? `${note.id}-${i}` : note.id });
    return route.fulfill({ json: { notes: Array.from({ length: 1_000 }, (_, i) => row(i)) } });
  });
  await page.goto("/");
  await page.getByRole("link", { name: note.title }).first().click();
  await expect(page.getByRole("button", { name: "Delete" })).toBeVisible();

  // Every change of the title makes React start over with the page it's rendering,
  // for up to 5 seconds. Messages take turns with React's own, so none gets through.
  const ms = await page.evaluate(async () => {
    const title = document.querySelector<HTMLInputElement>("form input")!;
    const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    const { port1, port2 } = new MessageChannel();
    const start = performance.now();
    document.querySelector<HTMLElement>("header a[href='/']")!.click();
    return new Promise<number>((resolve) => {
      let n = 0;
      port1.onmessage = () => {
        if (!title.isConnected) return resolve(performance.now() - start);
        setValue.call(title, `title ${n++}`);
        title.dispatchEvent(new Event("input", { bubbles: true }));
        port2.postMessage(null);
      };
      port2.postMessage(null);
    });
  });
  await expect(notes(page)).toBeVisible();
  expect(ms).toBeLessThan(4_500);
});
