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
