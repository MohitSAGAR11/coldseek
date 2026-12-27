// Drives the page in the installed Chrome against mock.mjs.
//
//   npm install && npm run browser -- <directory for screenshots> [<pattern for the names of the checks>]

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
const ONLY = process.argv[3] ? new RegExp(process.argv[3]) : /./;
const chrome = await chromium.launch({ channel: "chrome" });
let failures = 0;

/** Opens the page and fails the check on any script error or unexpected request. */
async function check(name, options, steps) {
  if (!ONLY.test(name)) return;
  const mock = await startMock(options);
  const context = await chrome.newContext({
    viewport: { width: options.width ?? 1280, height: options.height ?? 900 }, colorScheme: options.scheme ?? "light", reducedMotion: options.motion ?? "reduce",
  });
  const page = await context.newPage();
  if (options.clock) await page.clock.install();
  if (options.hidden) await page.addInitScript(hideTab);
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
    assert.deepEqual([...problems, ...mock.unknown], []);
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

/** Runs in the page. Chrome driven by a script never hides a tab by itself. */
function hideTab() {
  let state = "hidden";
  Object.defineProperty(document, "visibilityState", { get: () => state });
  globalThis.showTab = () => {
    state = "visible";
    document.dispatchEvent(new Event("visibilitychange"));
  };
}

const text = (page, selector) => page.locator(selector).innerText();
const seen = (page, words) => page.getByText(words).first().waitFor({ timeout: 15_000 });
const inWindow = (page, selector) => page.evaluate((wanted) => {
  const { top, bottom } = document.querySelector(wanted).getBoundingClientRect();
  return top >= 0 && bottom <= innerHeight;
}, selector);
const focused = (page) => page.evaluate(() => document.activeElement.id || document.activeElement.textContent);
const STARTING = "The server is starting, which takes about a minute.";
const LIVE = "The server is up now, and this search just ran live.";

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
    const look = (state, options, steps) => check(`${state}, ${width}px ${scheme}`, { width, scheme, ...options }, async (page, mock) => {
      await steps(page, mock);
      await fits(page);
      await accessible(page);
      await page.screenshot({ path: join(SHOTS, `${state.replaceAll(" ", "-")}-${width}-${scheme}.png`), fullPage: true });
    });
    await look("first visit", { recorded: true }, (page) => seen(page, "This is a recording from"));
    await look("results from the cache", {}, async (page) => {
      await search(page, "graph coloring");
      await seen(page, "10 papers for “graph coloring” in 39 ms, all from the server's cache.");
      await seen(page, "From the server's cache");
    });
    await look("results", {}, async (page) => {
      await search(page, "graph coloring");
      await seen(page, "From the server's cache");
      await page.click("#cold");
      await seen(page, "What this search read without the cache");
    });
    await look("waking up", { awake: false, recorded: true }, async (page) => {
      await seen(page, STARTING);
      await seen(page, "This is a recording from");
    });
    await look("budget used up", { recorded: true }, async (page) => {
      await search(page, "spent");
      await page.getByRole("button", { name: "Try again" }).waitFor();
    });
  }
}

// Behaviour

await check("first visit without a recording", {}, async (page, mock) => {
  await seen(page, "Results appear here");
  assert.equal(await page.locator("#notice").isVisible(), false);
  assert.equal(await page.locator("#cold").isVisible(), false);
  assert.deepEqual([mock.pings, mock.searches.length], [1, 0]);
  await accessible(page);
  await page.screenshot({ path: join(SHOTS, "no-recording-1280-light.png"), fullPage: true });
});

await check("a damaged recording is ignored", { awake: false, recorded: "damaged" }, async (page, mock) => {
  await seen(page, STARTING);
  assert.equal(await page.locator("#recorded").isVisible(), false);
  assert.doesNotMatch(await text(page, "#notice"), /recorded/);
  await seen(page, "Results appear here");
  mock.awake = true;
  await seen(page, "The server is up now.");
  assert.equal(mock.searches.length, 0);
});

await check("the recording can be run live, with and without the cache", { recorded: true }, async (page, mock) => {
  await seen(page, "This is a recording from");
  await seen(page, "The same search with and without the cache");
  await page.click("#cold");
  await seen(page, "What this search read without the cache");
  await page.locator("#recorded").waitFor({ state: "hidden" });
  // A live run next to a recorded one would compare two different machines.
  assert.equal(await page.locator(".comparison").count(), 0);
  assert.deepEqual(mock.searches.map((s) => [s.query, s.fresh]), [["approximate nearest neighbor search", true]]);
});

for (const height of [900, 640]) {
  await check(`a phone shows right away that the server is starting, ${height}px high`, { width: 360, height, awake: false, recorded: true }, async (page) => {
    await seen(page, STARTING);
    assert.ok(await inWindow(page, "#notice-text"), "the message is below the first screen");
    // On a phone the button is far below the place for messages.
    await search(page, "planar graphs");
    await page.locator("#recorded-run").scrollIntoViewIfNeeded();
    await page.click("#cold");
    await seen(page, "Your search runs as soon as it is up.");
    assert.ok(await inWindow(page, "#notice-text"), "the message is out of sight");
  });
}

await check("nothing in the timeline is cut off", { height: 640, recorded: true }, async (page) => {
  await seen(page, "This is a recording from");
  const { scroll, client } = await page.evaluate(() => ({ scroll: document.querySelector("#trace").scrollHeight, client: document.querySelector("#trace").clientHeight }));
  assert.ok(scroll <= client, `${scroll}px of content in ${client}px`);
});

for (const width of [1280, 360]) {
  await check(`keyboard only, ${width}px`, { width, recorded: true }, async (page, mock) => {
    await seen(page, "This is a recording from");
    const stops = [];
    for (let i = 0; i < 40; i += 1) {
      await page.keyboard.press("Tab");
      if (await page.evaluate(() => document.activeElement === document.body)) break;
      stops.push(await focused(page));
      const visible = await page.evaluate(() => {
        const node = document.activeElement;
        // The choices are drawn by the element after the input.
        const outline = getComputedStyle(node.type === "radio" ? node.nextElementSibling : node);
        return outline.outlineStyle !== "none" && parseFloat(outline.outlineWidth) >= 1;
      });
      assert.ok(visible, `focus on "${stops.at(-1)}" can't be seen`);
    }
    for (const stop of ["query", "Search", "coloring planar graphs", "from", "to", "category", "recorded-run", "cold"]) {
      assert.ok(stops.includes(stop), `"${stop}" can't be reached`);
    }

    await page.focus("#query");
    await page.keyboard.press("ControlOrMeta+a");
    await page.keyboard.type("graph coloring");
    await page.keyboard.press("Enter");
    await seen(page, "10 papers for “graph coloring”");
    assert.equal(await focused(page), "query");
    await page.focus("input[name=mode]:checked");
    await page.keyboard.press("ArrowRight");
    assert.equal(await page.locator("input[name=mode]:checked").inputValue(), "vector");
    await page.focus("#cold");
    await page.keyboard.press("Enter");
    await seen(page, "The same search with and without the cache");
    assert.deepEqual(mock.searches.map((s) => s.fresh), [false, true]);
    assert.equal(await focused(page), "cold");
  });
}

await check("a comparison with an empty cache is explained", {}, async (page) => {
  const note = "The cache didn't have everything yet. Search again to see the difference.";
  for (const [query, count] of [["new", 1], ["graph coloring", 0]]) {
    await search(page, query);
    await seen(page, `for “${query}”`);
    await page.click("#cold");
    await seen(page, "The same search with and without the cache");
    assert.equal(await page.getByText(note).count(), count);
  }
});

await check("a button that goes away hands the focus on", { recorded: true }, async (page) => {
  await seen(page, "This is a recording from");
  await page.focus("#recorded-run");
  await page.keyboard.press("Enter");
  await page.locator("#recorded").waitFor({ state: "hidden" });
  assert.equal(await focused(page), "papers");
});

await check("nothing moves", { motion: "no-preference", recorded: true }, async (page) => {
  await seen(page, "This is a recording from");
  await search(page, "graph coloring");
  await page.locator("#recorded").waitFor({ state: "hidden" });
  assert.equal(await page.evaluate(() => document.getAnimations().length), 0);
});

await check("results link to arXiv and filters reach the server", {}, async (page, mock) => {
  await page.fill("#from", "2005");
  await page.selectOption("#category", { label: "Discrete mathematics (cs.DM)" });
  await search(page, "graph coloring");
  await seen(page, "10 papers for “graph coloring”");
  assert.equal(await page.locator("#hits a").first().getAttribute("href"), "https://arxiv.org/abs/1609.07228");
  assert.deepEqual(mock.searches[0].filter, {
    and: [{ range: { attr: "year", gte: 2005, lte: null } }, { eq: { attr: "categories", value: "cs.DM" } }],
  });
  assert.equal(mock.searches[0].k, 10);
  assert.match(page.url(), /\?q=graph\+coloring&from=2005&cat=cs\.DM$/);
  await page.goBack();
  await page.goForward();
  await seen(page, "10 papers for “graph coloring”");
});

await check("formulas in titles are readable", {}, async (page) => {
  await search(page, "graph coloring");
  await seen(page, "Approximate nearest neighbor search for ℓₚ-spaces (2 < p < ∞) via embeddings");
});

await check("a link with a query searches right away", { query: "?q=graph+coloring&mode=text" }, async (page, mock) => {
  await seen(page, "10 papers for “graph coloring”");
  assert.equal(mock.searches[0].mode, "text");
});

await check("an empty query and impossible years are explained", {}, async (page, mock) => {
  await page.click("button[type=submit]");
  await seen(page, "Type what you are looking for first.");
  assert.equal(await focused(page), "query");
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
  ["limited", "more searches in a short time than one visitor can make. Try again in 12 seconds."],
  ["spent", "all visitors together have used it up for now. It refills by itself. Try again in about 3 minutes."],
  ["missing", "aren't available on the server right now"],
  ["busy", "as many searches as it can right now"],
  ["broken", "a reply this page can't read"],
  ["crash", "Something went wrong on the server"],
  ["invalid", "The server refused this search: query is not <b>valid</b>"],
  ["slow", "Still searching."],
]) {
  await check(`message for "${query}"`, {}, async (page) => {
    await search(page, query);
    await seen(page, words);
    if (query === "slow") await seen(page, "10 papers for “slow”");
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

await check("a spent allowance offers the recording, once", { recorded: true }, async (page, mock) => {
  await seen(page, "This is a recording from");
  await search(page, "graph coloring");
  await page.locator("#recorded").waitFor({ state: "hidden" });
  await search(page, "spent");
  await page.getByRole("button", { name: "Show a recorded search" }).click();
  await seen(page, "This is a recording from");
  assert.equal(await page.locator("#notice").isVisible(), false);
  await search(page, "spent");
  await page.getByRole("button", { name: "Try again" }).waitFor();
  assert.equal(await page.getByRole("button", { name: "Show a recorded search" }).count(), 0);
  assert.equal(mock.pings, 1);
});

// Waking up

await check("a visitor who only watches gets the search live once the server is up", { awake: false, recorded: true }, async (page, mock) => {
  await seen(page, "Meanwhile, here is a recorded search.");
  await seen(page, "15 minutes without visitors, and nothing is lost");
  assert.equal(await page.locator("#output[data-busy]").count(), 0);
  mock.awake = true;
  await seen(page, LIVE);
  assert.equal(await page.locator("#recorded").isVisible(), false);
  assert.deepEqual(mock.searches.map((s) => s.query), ["approximate nearest neighbor search"]);
});

await check("a host that holds the first request is asked once", { awake: false, holds: true, recorded: true }, async (page, mock) => {
  await seen(page, STARTING);
  await page.waitForTimeout(6_000);
  assert.equal(mock.pings, 1);
  mock.awake = true;
  await seen(page, LIVE);
  assert.equal(mock.pings, 1);
});

await check("a server that refuses is asked every few seconds", { awake: false }, async (page, mock) => {
  await seen(page, STARTING);
  await page.waitForTimeout(9_000);
  assert.ok(mock.pings >= 2 && mock.pings <= 4, `${mock.pings} calls`);
});

await check("a search typed meanwhile isn't taken over", { awake: false, recorded: true }, async (page, mock) => {
  await seen(page, STARTING);
  await seen(page, "This is a recording from");
  await page.fill("#query", "something el");
  mock.awake = true;
  await seen(page, "The server is up now.");
  assert.equal(mock.searches.length, 0);
  assert.equal(await page.inputValue("#query"), "something el");
});

for (const [name, query] of [["made while the server sleeps", ""], ["from a link", "?q=planar+graphs"]]) {
  await check(`a search ${name} runs once it is up`, { awake: false, recorded: true, query }, async (page, mock) => {
    await seen(page, STARTING);
    await seen(page, "This is a recording from");
    if (!query) await search(page, "planar graphs");
    await seen(page, "Your search runs as soon as it is up.");
    assert.equal(await page.inputValue("#query"), "planar graphs");
    mock.awake = true;
    await seen(page, "10 papers for “planar graphs”");
    assert.equal(await page.locator("#recorded").isVisible(), false);
    assert.equal(await page.locator("#notice").isVisible(), false);
    assert.equal(mock.searches.length, 1);
  });
}

await check("a server that goes away mid-session is waited for", {}, async (page, mock) => {
  await search(page, "graph coloring");
  await seen(page, "From the server's cache");
  mock.awake = false;
  await search(page, "planar graphs");
  await seen(page, "Your search runs as soon as it is up.");
  // The results of the search before stay, and aren't dimmed for a minute.
  await seen(page, "10 papers for “graph coloring”");
  mock.awake = true;
  await seen(page, "10 papers for “planar graphs”");
});

await check("a tab in the background doesn't wake the server", { hidden: true, recorded: true }, async (page, mock) => {
  await seen(page, "This is a recording from");
  await page.waitForTimeout(2_500);
  assert.equal(mock.pings, 0);
  await page.evaluate(() => globalThis.showTab());
  await page.waitForTimeout(500);
  assert.equal(mock.pings, 1);
});

await check("an open page doesn't keep the server awake", { clock: true, recorded: true }, async (page, mock) => {
  await search(page, "graph coloring");
  await seen(page, "10 papers for “graph coloring”");
  const before = mock.pings;
  await page.clock.runFor("01:00:00");
  assert.deepEqual([mock.pings, mock.searches.length], [before, 1]);
  // After an hour it is asleep, so the page checks before it searches.
  await search(page, "planar graphs");
  await seen(page, "10 papers for “planar graphs”");
  assert.deepEqual([mock.pings, mock.searches.length], [before + 1, 2]);
});

await check("only the newest search is shown", {}, async (page) => {
  await search(page, "slow");
  await search(page, "graph coloring");
  await seen(page, "10 papers for “graph coloring”");
  await page.waitForTimeout(5_000);
  assert.match(await text(page, "#summary"), /graph coloring/);
  assert.equal(await page.locator("#notice").isVisible(), false);
});

await chrome.close();
console.log(failures ? `${failures} failed` : `all passed, screenshots in ${SHOTS}`);
process.exitCode = failures ? 1 : 0;
