// Example app smoke test (deleted by `just remove-example`): one pass through
// every pattern the notes app shows. Create, background job, URL filters,
// optimistic toggle, edit, delete with redirect, not-found from the API.
import { expect, test } from "@playwright/test";

test("notes: create, count, filter, edit, delete", async ({ page }) => {
  const title = `Smoke ${Date.now()}`;
  await page.goto("/");

  // Create; the form clears and the background job fills in the word count.
  await page.getByLabel("Title").fill(title);
  await page.getByLabel("Body").fill("one two three");
  await page.getByRole("button", { name: "Add note" }).click();
  await expect(page.getByLabel("Title")).toHaveValue("");
  const row = page.locator("li", { hasText: title });
  await expect(row).toContainText("3 words", { timeout: 15_000 });

  // Search lives in the URL and survives a reload.
  await page.getByLabel("Search notes").fill(title);
  await expect(page).toHaveURL(/\?q=Smoke/);
  await page.reload();
  await expect(row).toBeVisible();

  // Navigating back to "/" clears the search box instead of snapping back.
  await page.getByRole("link", { name: "Notes", exact: true }).click();
  await expect(page).toHaveURL(/\/$/);
  await expect(page.getByLabel("Search notes")).toHaveValue("");
  await page.waitForTimeout(350);
  await expect(page).toHaveURL(/\/$/);

  // Toggle done, then filter on it.
  // click(), not check(): the box is controlled, so it can flash back for a frame
  // before the optimistic state renders. The assertions below wait for the result.
  await row.getByLabel("Done").click();
  await expect(row.getByLabel("Done")).toBeChecked();
  await expect(row).toHaveClass(/done/);
  await page.getByLabel("Filter").selectOption("done");
  await expect(page).toHaveURL(/status=done/);
  await expect(row).toBeVisible();

  // Open, edit title and body, save, and verify word count updates on the detail page.
  await row.getByRole("link", { name: title }).click();
  await expect(page).toHaveURL(/\/notes\/[0-9a-f-]{36}$/);
  const url = page.url();
  // The URL changes before the page does, and the list has a "Title" field too.
  await expect(page.getByLabel("Title")).toHaveValue(title);
  await page.getByLabel("Title").fill(`${title} edited`);
  await page.getByLabel("Body").fill("one two three four five");
  await page.getByRole("button", { name: "Save" }).click();
  await expect(page.getByText("Saved")).toBeVisible();
  await expect(page.getByText("5 words")).toBeVisible({ timeout: 15_000 });

  // Delete: back to the list, and the old URL is a 404 from the API.
  await page.getByRole("button", { name: "Delete" }).click();
  await expect(page).toHaveURL(/\/$/);
  await expect(page.getByRole("heading", { name: "Notes" })).toBeVisible();
  await page.goto(url);
  await expect(page.getByRole("heading", { name: "Not found" })).toBeVisible();
});

test("notes: live SSE updates across two tabs", async ({ browser }) => {
  const ctx = await browser.newContext();
  const tabA = await ctx.newPage();
  const tabB = await ctx.newPage();
  try {
    const tabBSse = tabB.waitForResponse(
      (r) => new URL(r.url()).pathname === "/events" && r.status() === 200,
    );
    await tabA.goto("/");
    await tabB.goto("/");
    await expect(tabA.getByRole("heading", { name: "Notes" })).toBeVisible();
    await expect(tabB.getByRole("heading", { name: "Notes" })).toBeVisible();
    await tabBSse;

    const title = `Realtime ${Date.now()}`;
    await tabA.getByLabel("Title").fill(title);
    await tabA.getByRole("button", { name: "Add note" }).click();

    // Tab B updates automatically via SSE without reloading.
    const rowB = tabB.locator("li", { hasText: title });
    await expect(rowB).toBeVisible({ timeout: 5_000 });

    // Deleting in Tab A removes the note in Tab B via SSE as well.
    await tabA.locator("li", { hasText: title }).getByRole("link", { name: title }).click();
    await tabA.getByRole("button", { name: "Delete" }).click();
    await expect(rowB).toHaveCount(0, { timeout: 5_000 });
  } finally {
    await ctx.close();
  }
});

/** Runs in the page before the app: a fake server with one note whose job died. */
function installDeadJob() {
  const note = (id: string) => ({
    id, title: `Note ${id}`, body: "", done: false, priority: "normal",
    wordCount: null as number | null, updatedAt: "2026-01-01T00:00:00Z",
  });
  const fake = { notes: [note("1")], sent: { list: 0, stats: 0 } };
  Object.assign(window, { fake });
  window.EventSource = class extends EventTarget {
    close() {}
  } as unknown as typeof EventSource;
  window.fetch = async (input) => {
    const name = String(input).split("notes.")[1];
    if (name === "list" || name === "stats") fake.sent[name] += 1;
    if (name === "create") fake.notes = [note(String(fake.notes.length + 1)), ...fake.notes];
    const uncounted = fake.notes.filter((n) => n.wordCount === null).length;
    const stats = { total: fake.notes.length, done: 0, words: 0, uncounted };
    return Response.json(name === "list" ? { notes: fake.notes } : name === "stats" ? stats : fake.notes[0]);
  };
}
declare const fake: { notes: { wordCount: number | null }[]; sent: { list: number; stats: number } };

test("notes: polling for a word count slows down, gives up, and starts again for a new note", async ({ page }) => {
  await page.addInitScript(installDeadJob);
  await page.clock.install({ time: new Date("2026-01-01T00:00:00Z") });
  await page.goto("/");
  await expect(page.locator("li")).toContainText("not counted yet");
  await page.clock.pauseAt(new Date("2026-01-01T06:00:00Z")); // hours later: it has given up

  /** Let `ms` pass, and the page handle the answers. */
  const wait = async (ms: number) => {
    await page.clock.runFor(ms);
    await page.evaluate(async () => {
      for (let i = 0; i < 20; i++) {
        await new Promise((resolve) => {
          const { port1, port2 } = new MessageChannel();
          port1.onmessage = resolve;
          port2.postMessage(0);
        });
      }
    });
    await page.clock.runFor(1);
  };
  /** The requests sent while `ms` pass; each poll is answered before the next step. */
  const during = async (ms: number, step: number) => {
    const before = await page.evaluate(() => ({ ...fake.sent }));
    for (let passed = 0; passed < ms; passed += step) await wait(step);
    const after = await page.evaluate(() => ({ ...fake.sent }));
    return [after.list - before.list, after.stats - before.stats];
  };
  const addNote = async (total: number) => {
    await page.getByLabel("Title").fill("New");
    await page.getByRole("button", { name: "Add note" }).click();
    await expect(async () => {
      await wait(1);
      expect(await page.locator("li").count()).toBe(total);
    }).toPass();
  };
  await wait(1);
  expect(await during(10_000, 2_500)).toEqual([0, 0]);

  await addNote(2);
  for (const sent of await during(1_000, 250)) expect(sent).toBeGreaterThanOrEqual(3);
  await during(30_000, 2_500);
  for (const sent of await during(3_000, 250)) expect(sent).toBeLessThanOrEqual(1);
  await during(45_000, 2_500);
  expect(await during(10_000, 2_500)).toEqual([0, 0]);

  // Another one, whose job finishes: its count shows at the next poll.
  await addNote(3);
  await page.evaluate(() => (fake.notes = fake.notes.map((n, i) => (i === 0 ? { ...n, wordCount: 7 } : n))));
  await wait(250);
  await expect(page.locator("li").first()).toContainText("7 words");
});
