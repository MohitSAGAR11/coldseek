// Draws a search reply. Expects data that reply.js has already checked.

import { byId, el } from "./dom.js";
import { formatBytes, formatCount, formatDuration, formatMonth, plural, tickLabels } from "./format.js";
import { paperUrl } from "./reply.js";
import { waterfall } from "./waterfall.js";

/** Names for what the engine reads. Unknown stages are shown as they come. */
const STAGES = {
  freshness: "Freshness check",
  open: "Open the index",
  codes: "Vector codes",
  postings: "Keyword postings",
  rerank: "Rerank vectors",
  docs: "Documents",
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
    el("h3", {}, el("a", { href: paperUrl(hit.id) }, hit.title)),
    el("p", { class: "details" }, ...details.map((d) => el("span", {}, d))),
    el("p", { class: "abstract" }, hit.text));
}

/** One sentence that says what was found and what it cost. */
export function summarize(reply, query, filtered) {
  const { hits, trace } = reply;
  if (hits.length === 0) {
    const hint = filtered ? "Try a wider year range or all categories." : "Try other words, or match by vector.";
    return `No paper matches “${query}”. ${hint}`;
  }
  const cost = trace.round_trips === 0
    ? "with nothing read from object storage"
    : `with ${plural(trace.round_trips, "round trip")} to object storage and ${formatBytes(trace.bytes_fetched)} read`;
  return `${plural(hits.length, "paper")} for “${query}” in ${formatDuration(trace.total_us)}, ${cost}.`;
}

/** `runs` holds the latest cached and cold run of the same search, if any. */
export function drawTrace(run, runs) {
  const { trace, embed_us: embedding } = run.reply;
  byId("trace-title").textContent = run.fresh ? "Storage reads, cold run" : "Storage reads";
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
    ...(runs.cached && runs.cold ? [comparison(runs)] : []),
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
      ...groups.map((group) => el("tbody", {}, groupHead(group), ...group.rows.map((row) => readRow(row, lines()))))));
}

function groupHead({ trip, rows }) {
  const name = trip === null ? "No round trip, all from the cache" : `Round trip ${trip}`;
  const together = rows.length > 1 ? ` (${rows.length} reads at once)` : "";
  return el("tr", {}, el("th", { scope: "rowgroup", colspan: "3", class: "trip" }, name + together));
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
    el("td", { class: "size" }, formatBytes(row.bytes), ...parts.map((part) => el("small", {}, part))));
}

function comparison({ cached, cold }) {
  const row = (name, { reply: { trace } }) => el("tr", {},
    el("th", { scope: "row" }, name),
    el("td", {}, formatDuration(trace.total_us)),
    el("td", {}, formatCount(trace.round_trips)),
    el("td", {}, formatBytes(trace.bytes_fetched)));
  return el("table", { class: "comparison" },
    el("caption", {}, "This search with and without the cache"),
    el("thead", {}, el("tr", {}, ...["Run", "Search time", "Round trips", "Bytes read"].map((h) => el("th", { scope: "col" }, h)))),
    el("tbody", {}, row("Cache allowed", cached), row("Cold", cold)));
}
