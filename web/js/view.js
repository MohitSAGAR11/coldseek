// Draws a search reply. Expects data that reply.js has already checked.

import { byId, el } from "./dom.js";
import { formatBytes, formatCount, formatDuration, formatMonth, plural, tickLabels } from "./format.js";
import { readable } from "./latex.js";
import { paperUrl } from "./reply.js";
import { waterfall } from "./waterfall.js";

/** Plain names for what the engine reads. Unknown stages are shown as they come. */
const STAGES = {
  freshness: "Check for updates",
  open: "Open the index",
  codes: "Compressed vectors",
  postings: "Keyword lists",
  rerank: "Precise vectors",
  docs: "Titles and abstracts",
};

export function drawHits(hits, mode) {
  byId("hits").replaceChildren(...hits.map((hit) => el("li", {}, paper(hit, mode))));
}

function paper(hit, mode) {
  const { year, month, categories, primary } = hit.attrs;
  const listed = Array.isArray(categories) ? categories.join(", ") : primary;
  const details = [hit.id, listed, formatMonth(year, month)].filter((part) => typeof part === "string" && part);
  if (mode === "hybrid") {
    if (hit.vector_rank) details.push(`vector rank ${hit.vector_rank}`);
    if (hit.text_rank) details.push(`keyword rank ${hit.text_rank}`);
  }
  return el("article", {},
    el("h3", {}, el("a", { href: paperUrl(hit.id) }, readable(hit.title))),
    el("p", { class: "details" }, ...details.map((d) => el("span", {}, d))),
    el("p", { class: "abstract" }, readable(hit.text)));
}

/** One sentence that says what was found and what it cost. */
export function summarize(reply, query, filtered) {
  const { hits, trace } = reply;
  if (hits.length === 0) {
    const hint = filtered ? "Try a wider year range or all categories." : "Try other words, or match by vector.";
    return `No paper matches “${query}”. ${hint}`;
  }
  const cost = isAllCached(trace)
    ? "all from the server's cache"
    : `with ${plural(trace.round_trips, "round trip")} to object storage and ${formatBytes(trace.bytes_fetched)} read`;
  return `${plural(hits.length, "paper")} for “${query}” in ${formatDuration(trace.total_us)}, ${cost}.`;
}

/** The check for changes goes to storage on every search, so it doesn't count. */
function isAllCached(trace) {
  return trace.reads.every((r) => r.requests === 0 || r.stage === "freshness");
}

/** `runs` holds the latest cached and cold run of the same search, if any. */
export function drawTrace(run, runs) {
  const { trace, embed_us: embedding } = run.reply;
  byId("trace-title").textContent = run.fresh ? "What this search read without the cache" : "What this search read";
  const requests = trace.reads.reduce((sum, r) => sum + r.requests, 0);
  const cached = trace.reads.reduce((sum, r) => sum + r.cache_hits, 0);
  const facts = [
    ["Search time", formatDuration(trace.total_us)],
    ["Round trips", formatCount(trace.round_trips)],
    ["Bytes read", formatBytes(trace.bytes_fetched)],
    ["Requests", formatCount(requests)],
    ["Cache hits", formatCount(cached)],
    ["Browser waited", formatDuration(run.clientMs * 1000)],
  ];
  const waiting = trace.wal_docs_scanned > 0 ? ` and ${plural(trace.wal_docs_scanned, "paper")} not indexed yet` : "";
  byId("trace-body").replaceChildren(
    el("dl", { class: "facts" }, ...facts.map(([name, value]) => el("div", {}, el("dt", {}, name), el("dd", {}, value)))),
    trace.reads.length ? chart(trace) : el("p", { class: "empty" }, "This search needed no reads."),
    el("p", { class: "help" }, `Compared ${plural(trace.vectors_scanned, "vector")}${waiting}. Turning the query into a vector took ${formatDuration(embedding)} on top.`),
    ...(runs.cached && runs.cold ? comparison(runs) : []),
  );
}

function chart(trace) {
  const { ticks, groups } = waterfall(trace);
  const lines = () => ticks.map((t) => el("i", { class: "tick", style: { left: `${t.left}%` } }));
  const labels = tickLabels(ticks.map((t) => t.us)).map((label, i) => el("span", { style: { left: `${ticks[i].left}%` } }, label));
  const head = el("thead", {}, el("tr", {},
    el("th", { scope: "col" }, "Read"),
    el("th", { scope: "col", class: "axis" }, el("span", { class: "visually-hidden" }, "Time"), el("div", { class: "plot", "aria-hidden": "true" }, ...labels)),
    el("th", { scope: "col", class: "size" }, "Fetched")));
  return el("div", { class: "chart" },
    el("p", { class: "legend" }, el("span", { class: "storage" }, "Object storage"), el("span", { class: "cache" }, "Cache")),
    el("table", {},
      el("caption", { class: "visually-hidden" }, "Reads made by this search, grouped by round trip"),
      head,
      ...groups.map((group) => el("tbody", {}, groupHead(group, trace, groups), ...group.rows.map((row) => readRow(row, lines()))))));
}

function groupHead({ kind, trip, rows }, trace, groups) {
  let name = "From the server's cache";
  if (kind === "trip") name = `Round trip ${trip}${rows.length > 1 ? `, ${rows.length} reads at once` : ""}`;
  if (kind === "check") {
    // The check is a chain of its own. Its length is only known when nothing else was slower.
    const alone = !groups.some((g) => g.kind === "trip") && trace.round_trips > 0;
    name = `Alongside the search${alone ? `, ${plural(trace.round_trips, "round trip")}` : ""}`;
  }
  return el("tr", {}, el("th", { scope: "rowgroup", colspan: "3", class: "trip" }, name));
}

function readRow(row, lines) {
  const parts = [];
  if (row.requests > 0) parts.push(plural(row.requests, "request"));
  if (row.cacheHits > 0) parts.push(`${formatCount(row.cacheHits)} cached`);
  return el("tr", {},
    el("th", { scope: "row", title: row.key }, STAGES[row.stage] ?? row.stage),
    el("td", { class: "bar" }, el("div", { class: "plot" }, ...lines,
      el("i", { class: row.source, style: { left: `${row.left}%`, width: `${row.width}%` } }),
      el("span", { style: { left: `${row.left + row.width}%` } }, formatDuration(row.took)))),
    el("td", { class: "size" }, row.bytes > 0 ? formatBytes(row.bytes) : null, ...parts.map((part) => el("small", {}, part))));
}

function comparison({ cached, cold }) {
  const row = (name, { reply: { trace } }) => el("tr", {},
    el("th", { scope: "row" }, name),
    el("td", {}, formatDuration(trace.total_us)),
    el("td", {}, formatCount(trace.round_trips)),
    el("td", {}, formatBytes(trace.bytes_fetched)));
  const table = el("table", { class: "comparison" },
    el("caption", {}, "The same search with and without the cache"),
    el("thead", {}, el("tr", {}, ...["Run", "Search time", "Round trips", "Bytes read"].map((h) => el("th", { scope: "col" }, h)))),
    el("tbody", {}, row("With the cache", cached), row("Without it", cold)));
  if (isAllCached(cached.reply.trace)) return [table];
  return [table, el("p", { class: "help" }, "The cache didn't have everything yet. Search again to see the difference.")];
}
