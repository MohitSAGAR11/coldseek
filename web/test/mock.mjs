// A page server and a stand-in for the API, on two ports like in production.
// The papers are real arXiv metadata, but every number in a trace is made up.
//
// The query text picks the behaviour: "none", "limited", "spent", "missing",
// "busy", "broken", "crash", "invalid", "slow", "new" (not in the cache),
// "hostile", anything else succeeds.

import { readFile } from "node:fs/promises";
import http from "node:http";
import { extname, join, normalize } from "node:path";
import { fileURLToPath } from "node:url";

import { recording } from "./fixture.js";

const WEB = fileURLToPath(new URL("..", import.meta.url));
const TYPES = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".svg": "image/svg+xml", ".json": "application/json" };
const PAPERS = JSON.parse(await readFile(new URL("papers.json", import.meta.url), "utf8"));

const read = (trip, stage, file, start_us, took_us, requests, bytes, cache_hits) =>
  ({ trip, stage, key: `ns/arxiv/segments/01/${file}`, requests, bytes, cache_hits, start_us, took_us });

function trace(fresh) {
  const reads = fresh
    ? [
        read(1, "freshness", "manifest", 60, 41_300, 4, 0, 0),
        read(1, "codes", "vectors", 400, 31_200, 12, 2_310_000, 0),
        read(1, "postings", "text", 450, 24_800, 5, 212_000, 0),
        read(2, "rerank", "vectors", 34_100, 22_400, 18, 451_200, 0),
        read(3, "docs", "docs", 58_300, 19_100, 8, 324_600, 0),
      ]
    : [
        read(1, "freshness", "manifest", 60, 38_900, 4, 0, 0),
        read(1, "codes", "vectors", 400, 900, 0, 0, 32),
        read(1, "postings", "text", 450, 300, 0, 0, 5),
        read(2, "rerank", "vectors", 2_100, 1_300, 0, 0, 120),
        read(3, "docs", "docs", 4_100, 200, 0, 0, 10),
      ];
  return {
    total_us: fresh ? 78_600 : 39_400,
    round_trips: fresh ? 3 : 2,
    bytes_fetched: reads.reduce((sum, r) => sum + r.bytes, 0),
    reads,
    vectors_scanned: 31_904,
    wal_docs_scanned: 0,
  };
}

function hits() {
  return PAPERS.slice(0, 10).map((paper, i) => ({
    ...paper, score: 1 / (60 + i), vector_rank: i + 1, text_rank: i % 3 === 2 ? null : 11 - i,
  }));
}

const HOSTILE = [{
  id: 'x"><script>window.hacked=1</script>',
  score: 1,
  title: '<img src=x onerror="window.hacked=1"> A title with markup',
  text: `<script>window.hacked=1</script> $\\frac{a}{b}$ ${"unbroken".repeat(60)}`,
  attrs: { year: 2024, month: 13, primary: "<b>cs.CR</b>", categories: ["<b>cs.CR</b>"] },
  vector_rank: null, text_rank: 1,
}];

function answer({ query, fresh }) {
  const error = (code, message) => ({ error: { code, message } });
  const found = { hits: hits(), trace: trace(fresh), embed_us: 340 };
  switch (query) {
    case "none": return [200, { ...found, hits: [] }];
    case "limited": return [429, error("rate_limited", "slow down"), { "retry-after": "12" }];
    case "spent": return [429, error("budget_used_up", "used up"), { "retry-after": "130" }];
    case "missing": return [404, error("not_found", "no such namespace")];
    case "busy": return [503, error("overloaded", "busy"), { "retry-after": "1" }];
    case "broken": return [200, { hits: [{ id: 5 }] }];
    case "crash": return [500, error("internal", "internal error")];
    case "invalid": return [400, error("invalid_input", "query is not <b>valid</b>")];
    case "new": return [200, { ...found, trace: trace(true) }];
    case "hostile": return [200, { ...found, hits: HOSTILE }];
    default: return [200, found];
  }
}

const listen = (server) => new Promise((resolve) => server.listen(0, "127.0.0.1", () => resolve(server.address().port)));
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/**
 * `awake` and `recorded` can be changed while running. A sleeping server refuses
 * connections, or keeps them open until it is up if `holds` is set.
 * `searches` collects request bodies, `pings` counts health checks.
 */
export async function startMock({ awake = true, recorded = false, holds = false } = {}) {
  const state = { awake, recorded, searches: [], pings: 0, unknown: [], close: null, url: null };

  const api = http.createServer(async (request, response) => {
    const send = (status, body, headers = {}) => {
      response.writeHead(status, { "content-type": "application/json", "access-control-allow-origin": "*",
        "access-control-allow-headers": "content-type", "access-control-expose-headers": "retry-after", ...headers });
      response.end(body === null ? "" : JSON.stringify(body));
    };
    if (request.method === "OPTIONS") return send(204, null);
    if (request.url === "/healthz") state.pings += 1;
    while (!state.awake && holds && !request.socket.destroyed) await pause(50);
    if (!state.awake) return request.socket.destroy();
    if (request.url === "/healthz") return send(200, { status: "ok" });
    if (request.url !== "/v1/ns/arxiv/search") {
      state.unknown.push(request.url);
      return send(404, { error: { code: "not_found", message: "no such route" } });
    }
    let text = "";
    for await (const chunk of request) text += chunk;
    const body = JSON.parse(text);
    state.searches.push(body);
    const reply = answer(body);
    await pause(body.query === "slow" ? 4_500 : (reply[1].trace?.total_us ?? 0) / 1000);
    send(...reply);
  });
  const apiPort = await listen(api);

  // Under a sub-path, the way GitHub Pages serves a project.
  const page = http.createServer(async (request, response) => {
    const path = new URL(request.url, "http://x").pathname;
    const send = (status, type, body) => response.writeHead(status, { "content-type": type }).end(body);
    if (path === "/coldseek/config.js") {
      return send(200, "text/javascript", `export const API_BASE = "http://127.0.0.1:${apiPort}"; export const NAMESPACE = "arxiv";`);
    }
    if (path === "/coldseek/recorded.json" && state.recorded) {
      const runs = [true, false].map((fresh) => ({ fresh, client_ms: fresh ? 131 : 64, response: { hits: hits(), trace: trace(fresh), embed_us: 340 } }));
      const file = recording({ request: { query: "approximate nearest neighbor search", mode: "hybrid", filter: null }, runs });
      return send(200, "application/json", state.recorded === "damaged" ? "{" : JSON.stringify(file));
    }
    if (!path.startsWith("/coldseek/") || path.startsWith("/coldseek/test/")) return send(404, "text/plain", "not found");
    const file = normalize(join(WEB, path.slice("/coldseek/".length) || "index.html"));
    try {
      send(200, TYPES[extname(file)] ?? "application/octet-stream", await readFile(file));
    } catch {
      send(404, "text/plain", "not found");
    }
  });
  const pagePort = await listen(page);

  state.url = `http://127.0.0.1:${pagePort}/coldseek/`;
  state.apiOrigin = `http://127.0.0.1:${apiPort}`;
  state.close = () => {
    for (const server of [api, page]) {
      server.closeAllConnections();
      server.close();
    }
  };
  return state;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const { url } = await startMock({ recorded: process.argv.includes("--recorded"), awake: !process.argv.includes("--asleep") });
  console.log(url);
}
