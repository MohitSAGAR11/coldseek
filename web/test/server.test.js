import assert from "node:assert/strict";
import { test } from "node:test";

import { Server } from "../js/server.js";
import { reply } from "./fixture.js";

const MINUTE = 60_000;
const refused = new TypeError("Failed to fetch");
const never = new AbortController().signal;
const json = (body, init) => new Response(JSON.stringify(body), init);
const failure = (status, code, headers) => json({ error: { code, message: `about ${code}` } }, { status, headers });
const up = () => json({ status: "ok" });

/**
 * A server with a clock that jumps to the next timer whenever nothing else is
 * left to do. `answer(call, sleep)` returns a response, throws, or waits first.
 */
function fake(answer, options = {}) {
  const calls = [];
  const timers = [];
  let time = 1_000_000;
  const sleep = (ms) => new Promise((resolve) => timers.push({ at: time + ms, resolve }));
  const fetch = async (url, request) => {
    calls.push({ url, request, at: time - 1_000_000 });
    const result = await answer(calls.length, sleep);
    if (result instanceof Error) throw result;
    return result;
  };
  const server = new Server("http://api/", "test", { fetch, now: () => time, date: () => time, sleep, ...options });
  const run = async (promise) => {
    let done = false;
    promise.finally(() => (done = true)).catch(() => {});
    while (!done) {
      await new Promise(setImmediate);
      const next = timers.sort((a, b) => a.at - b.at).shift();
      if (done || !next) break;
      time = Math.max(time, next.at);
      next.resolve();
    }
    return promise;
  };
  return { server, calls, run, sleep, pass: (ms) => (time += ms), elapsed: () => time - 1_000_000 };
}

test("a server that is up is asked once and not announced", async () => {
  const { server, calls, run } = fake(up);
  let waited = false;
  assert.equal(await run(server.waitUntilAwake(() => (waited = true))), true);
  assert.deepEqual([waited, calls.length, calls[0].url], [false, 1, "http://api/healthz"]);
});

test("a held first call is announced after a second and not repeated", async () => {
  // Hosts that sleep may keep the first request open until they are up.
  const { server, calls, run, elapsed } = fake((_, sleep) => sleep(25_000).then(up));
  const announced = [];
  assert.equal(await run(server.waitUntilAwake(() => announced.push(elapsed()))), true);
  assert.deepEqual([announced, calls.length], [[1_000], 1]);
});

test("a server that refuses while it starts is asked less and less often", async () => {
  const { server, calls, run, elapsed } = fake(() => (elapsed() < MINUTE ? refused : up()));
  let announced = 0;
  assert.equal(await run(server.waitUntilAwake(() => (announced += 1))), true);
  assert.equal(announced, 1);
  assert.ok(calls.length >= 5 && calls.length <= 10, `${calls.length} calls in a minute`);
  assert.ok(elapsed() < MINUTE + 11_000, "it is noticed soon after it is up");
});

test("a loading page or an error is not an awake server", async () => {
  const answers = [new Response("", { status: 503 }), new Response("<html>starting</html>"), json({ status: "starting" }, { status: 503 }), up()];
  const { server, calls, run } = fake((n) => answers[n - 1]);
  assert.equal(await run(server.waitUntilAwake()), true);
  assert.equal(calls.length, 4);
});

test("waiting ends after three minutes", async () => {
  const { server, calls, run, elapsed } = fake(() => refused);
  assert.equal(await run(server.waitUntilAwake()), false);
  assert.ok(elapsed() >= 3 * MINUTE && elapsed() < 4 * MINUTE);
  assert.ok(calls.length < 25, `${calls.length} calls`);
});

test("a page nobody looks at doesn't wake the server", async () => {
  let show;
  const visible = () => new Promise((resolve) => (show = resolve));
  const { server, calls, run, pass } = fake(up, { visible });
  const waiting = server.waitUntilAwake();
  await new Promise(setImmediate);
  assert.equal(calls.length, 0);
  // The time in the background doesn't count against the three minutes.
  pass(60 * MINUTE);
  show();
  assert.equal(await run(waiting), true);
  assert.equal(calls.length, 1);
});

test("a server that answered a while ago has probably fallen asleep", async () => {
  const { server, pass } = fake(() => json(reply()));
  assert.equal(server.isLikelyAwake(), false);
  await server.search({}, never);
  assert.equal(server.isLikelyAwake(), true);
  pass(13 * MINUTE);
  assert.equal(server.isLikelyAwake(), true);
  pass(2 * MINUTE);
  assert.equal(server.isLikelyAwake(), false);
});

test("a server that stops answering is no longer taken for awake", async () => {
  const { server } = fake((n) => (n === 1 ? up() : refused));
  await server.waitUntilAwake();
  assert.equal(server.isLikelyAwake(), true);
  await server.search({}, never);
  assert.equal(server.isLikelyAwake(), false);
});

test("a search returns the checked reply", async () => {
  const { server, calls } = fake(() => json(reply()));
  const result = await server.search({ query: "a" }, never);
  assert.equal(result.ok, true);
  assert.equal(result.reply.hits[0].title, "Fixture paper");
  assert.equal(calls[0].url, "http://api/v1/ns/test/search");
});

test("each kind of failure is told apart", async () => {
  const slow = new DOMException("too slow", "TimeoutError");
  const cases = [
    [refused, { problem: "unreachable" }],
    [slow, { problem: "timeout" }],
    // From the host, while the server isn't running.
    [new Response("", { status: 502 }), { problem: "unreachable" }],
    [new Response("<h1>", { status: 503 }), { problem: "unreachable" }],
    // From the server itself, which is therefore awake.
    [failure(503, "overloaded", { "retry-after": "1" }), { problem: "busy" }],
    [failure(504, "timeout"), { problem: "timeout" }],
    [failure(429, "rate_limited", { "retry-after": "7" }), { problem: "rate_limited", seconds: 7 }],
    [json({}, { status: 429 }), { problem: "rate_limited", seconds: null }],
    [failure(429, "budget_used_up", { "retry-after": "130" }), { problem: "budget_used_up", seconds: 130 }],
    [failure(404, "not_found"), { problem: "not_found" }],
    [failure(400, "invalid_input"), { problem: "rejected", message: "about invalid_input" }],
    [new Response("<h1>", { status: 400 }), { problem: "rejected", message: null }],
    [failure(500, "internal"), { problem: "failed" }],
    [new Response("not json"), { problem: "malformed" }],
    [json({ hits: [{}] }), { problem: "malformed" }],
  ];
  for (const [answer, expected] of cases) {
    assert.deepEqual(await fake(() => answer).server.search({}, never), { ok: false, ...expected });
  }
});

test("a search the visitor replaced is not an error", async () => {
  const controller = new AbortController();
  controller.abort();
  const { server } = fake(() => new DOMException("aborted", "AbortError"));
  assert.deepEqual(await server.search({}, controller.signal), { ok: false, problem: "cancelled" });
});
