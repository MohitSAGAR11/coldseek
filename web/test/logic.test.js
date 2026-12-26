import assert from "node:assert/strict";
import { test } from "node:test";

import { formatBytes, formatDate, formatDuration, formatMonth, plural, tickLabels } from "../js/format.js";
import { isRecording, isSearchReply, paperUrl } from "../js/reply.js";
import { buildBody, buildFilter, fromParams, readForm, toParams } from "../js/request.js";
import { ticks, waterfall } from "../js/waterfall.js";
import { hit, read, recording, reply } from "./fixture.js";

const form = (overrides) => readForm({ query: "graphs", mode: "hybrid", from: "", to: "", category: "", ...overrides }, 2026);

test("durations and sizes keep about two meaningful digits", () => {
  assert.deepEqual([0, 40, 340, 9_940, 84_400, 1_234_000, 12_340_000].map(formatDuration),
    ["0 ms", "under 0.1 ms", "0.3 ms", "9.9 ms", "84 ms", "1,234 ms", "12.3 s"]);
  assert.deepEqual([0, 999, 1000, 412_345, 999_600, 1_240_000].map(formatBytes),
    ["0 B", "999 B", "1.0 kB", "412 kB", "1.0 MB", "1.2 MB"]);
  assert.equal(plural(1, "round trip"), "1 round trip");
  assert.equal(plural(1200, "round trip"), "1,200 round trips");
});

test("an axis names its unit once", () => {
  assert.deepEqual(tickLabels([0, 20_000, 40_000]), ["0", "20", "40 ms"]);
  assert.deepEqual(tickLabels([0, 500, 1000, 1500]), ["0", "0.5", "1", "1.5 ms"]);
  assert.deepEqual(tickLabels([0, 200, 400]), ["0", "200", "400 µs"]);
  assert.deepEqual(tickLabels([0]), ["0"]);
});

test("dates are readable and tolerate missing parts", () => {
  assert.equal(formatMonth(2007, 3), "March 2007");
  assert.equal(formatMonth(2007, undefined), "2007");
  assert.equal(formatMonth(undefined, 3), "");
  assert.equal(formatDate("2026-12-27T23:30:00Z"), "27 December 2026");
});

test("an empty or endless query is refused", () => {
  assert.match(form({ query: "  \n" }).errors.query, /Type/);
  assert.match(form({ query: "x".repeat(501) }).errors.query, /500/);
  assert.equal(form({ query: "  a  " }).state.query, "a");
});

test("years are checked before they are sent", () => {
  assert.deepEqual(form({ from: "2010", to: "2012" }).state, { query: "graphs", mode: "hybrid", from: 2010, to: 2012, category: null });
  for (const bad of ["12", "1800", "2050", "20x4", "2e3"]) assert.ok(form({ from: bad }).errors.years, bad);
  assert.match(form({ from: "2015", to: "2014" }).errors.years, /before/);
});

test("filters match the server's format", () => {
  assert.equal(buildFilter({ from: null, to: null, category: null }), null);
  assert.deepEqual(buildFilter({ from: 2010, to: null, category: null }), { range: { attr: "year", gte: 2010, lte: null } });
  assert.deepEqual(buildFilter({ from: null, to: 2020, category: "cs.DB" }), {
    and: [{ range: { attr: "year", gte: null, lte: 2020 } }, { eq: { attr: "categories", value: "cs.DB" } }],
  });
  assert.deepEqual(buildBody(form().state, true), { query: "graphs", mode: "hybrid", k: 10, filter: null, probes: null, fresh: true });
});

test("a search survives the trip through the page address", () => {
  const { state } = form({ query: "a&b=c", mode: "text", from: "2001", category: "math.CO" });
  assert.deepEqual(readForm(fromParams(new URLSearchParams(toParams(state).toString())), 2026).state, state);
  assert.equal(readForm(fromParams(new URLSearchParams("q=a&mode=evil")), 2026).state.mode, "hybrid");
});

test("replies are accepted only when complete", () => {
  assert.ok(isSearchReply(reply()));
  assert.ok(isSearchReply(reply({ hits: [] })));
  const broken = [
    null, {}, "ok", reply({ hits: null }), reply({ embed_us: "5" }), reply({ hits: [hit({ title: null })] }),
    reply({ hits: [hit({ attrs: null })] }), reply({ hits: [hit({ vector_rank: 0 })] }),
    reply({ trace: { ...reply().trace, reads: [read({ took_us: -1 })] } }), reply({ trace: undefined }),
  ];
  for (const bad of broken) assert.equal(isSearchReply(bad), false, JSON.stringify(bad));
});

test("a recording needs a date, a setup and complete runs", () => {
  assert.ok(isRecording(recording()));
  const broken = [
    null, [], recording({ schema: 2 }), recording({ recorded_at: "yesterday" }), recording({ setup: undefined }),
    recording({ runs: [] }), recording({ runs: [{ fresh: true, client_ms: 5, response: {} }] }), recording({ request: {} }),
  ];
  for (const bad of broken) assert.equal(isRecording(bad), false, JSON.stringify(bad));
});

test("links keep the slash of old arXiv ids and nothing else unusual", () => {
  assert.equal(paperUrl("2401.00001"), "https://arxiv.org/abs/2401.00001");
  assert.equal(paperUrl("hep-th/9901001"), "https://arxiv.org/abs/hep-th/9901001");
  assert.equal(paperUrl('x"?a=#'), "https://arxiv.org/abs/x%22%3Fa%3D%23");
});

test("axis ticks are round and stay on the axis", () => {
  assert.deepEqual(ticks(84_000), [0, 50_000]);
  assert.deepEqual(ticks(100_000), [0, 50_000, 100_000]);
  assert.deepEqual(ticks(8_000), [0, 2_000, 4_000, 6_000, 8_000]);
  assert.deepEqual(ticks(0), [0]);
  for (const total of [1, 7, 333, 12_345, 9_999_999]) {
    const marks = ticks(total);
    assert.ok(marks.length >= 2 && marks.length <= 5 && marks.at(-1) <= total, `${total}: ${marks}`);
  }
});

test("reads are grouped by round trip and placed on one time axis", () => {
  const reads = [
    read({ trip: 3, stage: "docs", start_us: 600, took_us: 200 }),
    read({ trip: 1, stage: "postings", start_us: 100, took_us: 300 }),
    read({ trip: 1, stage: "codes", start_us: 0, took_us: 500 }),
    read({ trip: 2, stage: "rerank", start_us: 500, took_us: 1, requests: 0, bytes: 0, cache_hits: 4 }),
  ];
  const chart = waterfall({ total_us: 1000, reads });

  assert.deepEqual(chart.groups.map((g) => g.rows.map((r) => r.stage)), [["codes", "postings"], ["rerank"], ["docs"]]);
  // Cached steps aren't round trips, so the numbers match the server's count.
  assert.deepEqual(chart.groups.map((g) => g.trip), [1, null, 2]);
  assert.deepEqual(chart.groups[0].rows.map((r) => [r.left, r.width]), [[0, 50], [10, 30]]);
  assert.equal(chart.groups[1].rows[0].source, "cache");
});

test("bars never leave the axis, whatever the trace says", () => {
  const { total, groups } = waterfall({ total_us: 100, reads: [read({ start_us: 90, took_us: 400 })] });
  assert.equal(total, 490);
  const [bar] = groups[0].rows;
  assert.ok(bar.left + bar.width <= 100);
  assert.deepEqual(waterfall({ total_us: 0, reads: [] }).groups, []);
});
