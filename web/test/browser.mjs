// Drives the page in the installed Chrome against mock.mjs.
//
//   npm install && npm run browser -- <directory for screenshots>

import assert from "node:assert/strict";
import { mkdir } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { chromium } from "playwright-core";

import { startMock } from "./mock.mjs";

const AXE = createRequire(import.meta.url).resolve("axe-core/axe.min.js");
const SHOTS = process.argv[2] ?? join(tmpdir(), "coldseek-screenshots");
const WIDTHS = [360, 768, 1280];
await mkdir(SHOTS, { recursive: true });
const chrome = await chromium.launch({ channel: "chrome" });
let failures = 0;

/** Opens the page and fails the check on any script error or unexpected request. */
async function check(name, options, steps) {
  const mock = await startMock(options);
  const context = await chrome.newContext({
    viewport: { width: options.width ?? 1280, height: 900 }, colorScheme: options.scheme ?? "light", reducedMotion: "reduce",
  });
  const page = await context.newPage();
  const problems = [];
  page.on("pageerror", (error) => problems.push(`script error: ${error}`));
  page.on("request", (request) => {
    const { origin } = new URL(request.url());
    if (![new URL(mock.url).origin, mock.apiOrigin].includes(origin)) problems.push(`external request: ${request.url()}`);
  });
  page.on("console", (message) => {
    // Failed requests are part of several checks, and the browser logs them.
    if (message.type() === "error" && !message.text().startsWith("Failed to load resource")) problems.push(message.text());
  });
  try {
    await page.goto(mock.url + (options.query ?? ""));
    await steps(page, mock);
    assert.deepEqual(problems, []);
    console.log(`ok      ${name}`);
  } catch (error) {
    failures += 1;
    console.log(`FAILED  ${name}\n${error.message}`);
    await page.screenshot({ path: join(SHOTS, `failed-${name.replaceAll(/\W+/g, "-")}.png`), fullPage: true });
  } finally {
    await context.close();
    mock.close();
  }
}

const text = (page, selector) => page.locator(selector).innerText();
const seen = (page, words) => page.getByText(words).first().waitFor({ timeout: 8_000 });

async function search(page, query) {
  await page.fill("#query", query);
  await page.press("#query", "Enter");
}

async function accessible(page) {
  await page.evaluate(await (await import("node:fs/promises")).readFile(AXE, "utf8"));
  const { violations } = await page.evaluate(() => globalThis.axe.run());
  assert.deepEqual(violations.map((v) => `${v.id}: ${v.nodes.map((n) => n.target).join(" ")}`), []);
}

async function fits(page) {
  const { scroll, client } = await page.evaluate(() => ({ scroll: document.documentElement.scrollWidth, client: document.documentElement.clientWidth }));
  assert.ok(scroll <= client, `page is ${scroll}px wide in a ${client}px window`);
}

// Looks, at every width in both colour schemes.

for (const scheme of ["light", "dark"]) {
  for (const width of WIDTHS) {
    const shot = (page, state) => page.screenshot({ path: join(SHOTS, `${state}-${width}-${scheme}.png`), fullPage: true });
    await check(`results and both runs, ${width}px ${scheme}`, { width, scheme }, async (page) => {
      await search(page, "graph colouring");
      await seen(page, "Round trip 1");
      await shot(page, "cached");
      await page.click("#cold");
      await seen(page, "Storage reads, cold run");
      await fits(page);
      await accessible(page);
      await shot(page, "results");
    });
    await check(`waking with a recording, ${width}px ${scheme}`, { width, scheme, awake: false, recorded: true }, async (page) => {
      await seen(page, "The server is waking up");
      await seen(page, "not live");
      await fits(page);
      await accessible(page);
      await shot(page, "waking");
    });
  }
}

// Behaviour

await check("first visit without a recording", {}, async (page) => {
  await seen(page, "Results appear here");
  await page.waitForFunction(() => document.querySelector("#paper-count").textContent === "11");
  assert.equal(await page.locator("#notice").isVisible(), false);
  await accessible(page);
  await page.screenshot({ path: join(SHOTS, "empty-1280-light.png"), fullPage: true });
});

await check("a damaged recording is ignored", { awake: false, recorded: "damaged" }, async (page) => {
  await seen(page, "The server is waking up");
  assert.equal(await page.locator("#recorded").isVisible(), false);
  await seen(page, "Results appear here");
});

await check("keyboard only", {}, async (page, mock) => {
  await page.keyboard.press("Tab");
  assert.equal(await page.evaluate(() => document.activeElement.id), "query");
  await page.keyboard.type("graph colouring");
  await page.keyboard.press("Enter");
  await seen(page, "Round trip 1");
  await page.focus("input[name=mode]:checked");
  await page.keyboard.press("ArrowRight");
  assert.equal(await page.locator("input[name=mode]:checked").inputValue(), "vector");
  await page.focus("#cold");
  await page.keyboard.press("Enter");
  await seen(page, "This search with and without the cache");
  assert.deepEqual(mock.searches.map((s) => s.fresh), [false, true]);
  const outline = await page.evaluate(() => getComputedStyle(document.activeElement).outlineWidth);
  assert.equal(outline, "2px");
});

await check("results link to arXiv and filters reach the server", {}, async (page, mock) => {
  await page.fill("#from", "2005");
  await page.selectOption("#category", "math.CO");
  await search(page, "graph colouring");
  await seen(page, "10 papers for “graph colouring”");
  assert.equal(await page.locator("#hits a").first().getAttribute("href"), "https://arxiv.org/abs/0704.1269");
  assert.deepEqual(mock.searches[0].filter, {
    and: [{ range: { attr: "year", gte: 2005, lte: null } }, { eq: { attr: "categories", value: "math.CO" } }],
  });
  assert.match(page.url(), /\?q=graph\+colouring&from=2005&cat=math\.CO$/);
  await page.goBack();
  await page.goForward();
  await seen(page, "10 papers for “graph colouring”");
});

await check("a link with a query searches right away", { query: "?q=graph+colouring&mode=text" }, async (page, mock) => {
  await seen(page, "10 papers for “graph colouring”");
  assert.equal(mock.searches[0].mode, "text");
});

await check("an empty query and impossible years are explained", {}, async (page, mock) => {
  await page.click("button[type=submit]");
  await seen(page, "Type what you are looking for first.");
  assert.equal(await page.evaluate(() => document.activeElement.id), "query");
  await page.fill("#from", "2020");
  await page.fill("#to", "2010");
  await search(page, "graphs");
  await seen(page, "The first year has to be before the last one.");
  assert.equal(await page.locator("#query-error").isVisible(), false);
  assert.equal(mock.searches.length, 0);
  await accessible(page);
});

for (const [query, words] of [
  ["none", "No paper matches “none”"],
  ["limited", "Try again in 12 seconds."],
  ["broken", "a reply this page can't read"],
  ["crash", "Something went wrong on the server."],
  ["invalid", "The server refused this search: query is not <b>valid</b>"],
  ["slow", "Still searching."],
]) {
  await check(`message for "${query}"`, {}, async (page) => {
    await search(page, query);
    await seen(page, words);
    if (query === "slow") await seen(page, "10 papers for “slow”");
    if (query === "limited") await page.screenshot({ path: join(SHOTS, "limited-1280-light.png"), fullPage: true });
  });
}

await check("markup in papers stays text", {}, async (page) => {
  await search(page, "hostile");
  await seen(page, "A title with markup");
  assert.match(await text(page, "#hits h3"), /^<img src=x onerror/);
  assert.equal(await page.locator("#hits img, #hits script, #hits b").count(), 0);
  assert.equal(await page.evaluate(() => globalThis.hacked), undefined);
  assert.match(await page.locator("#hits a").getAttribute("href"), /^https:\/\/arxiv\.org\/abs\/x%22/);
  await fits(page);
});

await check("a search made while the server sleeps runs once it is up", { awake: false, recorded: true }, async (page, mock) => {
  await seen(page, "The server is waking up");
  await search(page, "planar graphs");
  await seen(page, "Your search runs as soon as it is up.");
  mock.awake = true;
  await seen(page, "10 papers for “planar graphs”");
  assert.equal(await page.locator("#recorded").isVisible(), false);
  assert.equal(await page.locator("#notice").isVisible(), false);
});

await check("a server that goes away mid-session is waited for", {}, async (page, mock) => {
  await search(page, "graph colouring");
  await seen(page, "Round trip 1");
  mock.awake = false;
  await search(page, "planar graphs");
  await seen(page, "Your search runs as soon as it is up.");
  mock.awake = true;
  await seen(page, "10 papers for “planar graphs”");
});

await check("only the newest search is shown", {}, async (page) => {
  await search(page, "slow");
  await search(page, "graph colouring");
  await seen(page, "10 papers for “graph colouring”");
  await page.waitForTimeout(5_000);
  assert.match(await text(page, "#summary"), /graph colouring/);
  assert.equal(await page.locator("#notice").isVisible(), false);
});

await chrome.close();
console.log(failures ? `${failures} failed` : `all passed, screenshots in ${SHOTS}`);
process.exitCode = failures ? 1 : 0;
