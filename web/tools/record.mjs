// Records a real search for the page to show while the server wakes up.
//
//   node web/tools/record.mjs <API base URL> <namespace> "<setup>" "<query>"
//
// <setup> says where the server runs, for example "a free server in Frankfurt".

import { writeFile } from "node:fs/promises";

import { isRecording } from "../js/reply.js";
import { buildBody } from "../js/request.js";
import { Server } from "../js/server.js";

const [base, namespace, setup, query] = process.argv.slice(2);
if (!query) {
  console.error('usage: node web/tools/record.mjs <API base URL> <namespace> "<setup>" "<query>"');
  process.exit(2);
}

const server = new Server(base, namespace);
if (!(await server.waitUntilAwake(() => console.error("waiting for the server to wake up")))) {
  throw new Error(`${base} does not answer`);
}

const state = { query, mode: "hybrid", from: null, to: null, category: null };
const { fresh: _, ...request } = buildBody(state, false);
async function run(fresh) {
  const result = await server.search(buildBody(state, fresh), new AbortController().signal);
  if (!result.ok) throw new Error(`search failed: ${JSON.stringify(result)}`);
  return result;
}

// Fills the cache, which a run that skips it doesn't do.
await run(false);
const runs = [];
for (const fresh of [true, false]) {
  const result = await run(fresh);
  if (result.reply.hits.length === 0) throw new Error("this query finds nothing, pick another one");
  runs.push({ fresh, client_ms: Math.round(result.clientMs), response: result.reply });
}

const file = { schema: 1, recorded_at: new Date().toISOString(), setup, request, runs };
if (!isRecording(file)) throw new Error("the page would not accept this recording");
const target = new URL("../recorded.json", import.meta.url);
await writeFile(target, JSON.stringify(file));
console.log(`wrote ${target.pathname}`);
