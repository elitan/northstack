// Framework test (not copied into apps): the page gets its `GET /events` stream
// back after an error status. The test answers for the server while it's
// "down", and moves the page's clock, so it never waits for a retry.
import { expect as baseExpect, type Page, test } from "@playwright/test";

// Generous limits: they only end a test that is broken, on however slow a machine.
test.setTimeout(120_000);
const expect = baseExpect.configure({ timeout: 45_000 });

/** Longer than any wait between two tries. */
const NEXT_TRY = 31_000;

/** Answers /events with `status`, or lets the server do it (200). Lists the requests. */
async function control(page: Page, status: number) {
  const events = { status, requests: [] as string[] };
  await page.route("**/events", async (route) => {
    events.requests.push(`${route.request().method()} ${events.status}`);
    if (events.status === 200) await route.continue();
    else await route.fulfill({ status: events.status });
  });
  await page.clock.install();
  // Or moving the clock would abort the request it has just caused.
  await page.addInitScript(() => {
    AbortSignal.timeout = () => new AbortController().signal;
  });
  return events;
}

async function open(page: Page) {
  await page.goto("/");
  await expect(page.getByText(/^\d+ notes ·/)).toBeVisible(); // its last query to load
}

/** Moves the clock past the next try and waits until the page has made it. */
async function nextTry(page: Page, events: { requests: string[] }) {
  const { length } = events.requests;
  await expect(async () => {
    await page.clock.runFor(NEXT_TRY);
    expect(events.requests.length).toBeGreaterThan(length);
  }).toPass();
}

test("after a 502 the page keeps trying, then refetches and is live again", async ({ page, request }) => {
  const events = await control(page, 502);
  await open(page);
  await expect.poll(() => events.requests).toEqual(["GET 502"]);
  for (let i = 0; i < 3; i++) await nextTry(page, events);
  expect(new Set(events.requests.slice(1))).toEqual(new Set(["HEAD 502"]));

  const refetched = page.waitForRequest("**/rpc/notes.list");
  events.status = 200;
  await nextTry(page, events);
  await refetched; // only the stream's `connected` event causes this
  expect(events.requests.slice(-2)).toEqual(["HEAD 200", "GET 200"]);

  const title = `Reconnect ${Date.now()}`;
  const note = { title, body: "", priority: "high" };
  expect((await request.post("/rpc/notes.create", { data: note })).ok()).toBe(true);
  await expect(page.locator("li", { hasText: title })).toBeVisible();
});

for (const status of [401, 403]) {
  test(`after a ${status} the page stops trying`, async ({ page }) => {
    const events = await control(page, status);
    await open(page);
    await expect.poll(() => events.requests).toEqual([`GET ${status}`]);
    const answered = page.waitForResponse((r) => r.request().method() === "HEAD");
    await nextTry(page, events);
    await (await answered).finished();
    for (let i = 0; i < 5; i++) await page.clock.runFor(NEXT_TRY);
    expect(events.requests).toEqual([`GET ${status}`, `HEAD ${status}`]);
  });
}
