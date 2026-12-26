import assert from "node:assert/strict";
import { test } from "node:test";

import { Server } from "../js/server.js";
import { reply } from "./fixture.js";

/** A server whose clock only moves while it sleeps. `answers` are used in turn, the last one forever. */
function fake(...answers) {
  const calls = [];
  let time = 0;
  const fetch = async (url, options) => {
    calls.push({ url, options });
    const answer = answers.length > 1 ? answers.shift() : answers[0];
    if (answer instanceof Error) throw answer;
    return answer.clone();
  };
  const sleep = async (ms) => void (time += ms);
  return { server: new Server("http://api/", "test", { fetch, now: () => time, sleep }), calls };
}

const json = (body, init) => new Response(JSON.stringify(body), init);
const refused = new TypeError("Failed to fetch");
const never = new AbortController().signal;

test("an awake server is noticed without a waiting message", async () => {
  const { server, calls } = fake(json({ status: "ok" }));
  let waited = false;
  assert.equal(await server.waitUntilAwake(() => (waited = true)), true);
  assert.equal(waited, false);
  assert.equal(calls[0].url, "http://api/healthz");
});

test("a sleeping server is announced once and then pinged until it answers", async () => {
  const page = new Response("<html>starting</html>");
  const { server, calls } = fake(refused, new Response("", { status: 503 }), page, json({ status: "ok" }));
  let announced = 0;
  assert.equal(await server.waitUntilAwake(() => (announced += 1)), true);
  assert.deepEqual([announced, calls.length], [1, 4]);
});

test("waiting ends after three minutes", async () => {
  const { server, calls } = fake(refused);
  assert.equal(await server.waitUntilAwake(), false);
  assert.ok(calls.length > 10 && calls.length < 200);
});

test("a search returns the checked reply", async () => {
  const { server, calls } = fake(json(reply()));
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
    [new Response("", { status: 502 }), { problem: "unreachable" }],
    [json({}, { status: 429, headers: { "retry-after": "7" } }), { problem: "rate_limited", seconds: 7 }],
    [json({}, { status: 429 }), { problem: "rate_limited", seconds: null }],
    [json({ error: { code: "invalid_input", message: "k is too large" } }, { status: 400 }), { problem: "rejected", message: "k is too large" }],
    [new Response("<h1>", { status: 404 }), { problem: "rejected", message: null }],
    [json({ error: {} }, { status: 500 }), { problem: "failed" }],
    [new Response("not json"), { problem: "malformed" }],
    [json({ hits: [{}] }), { problem: "malformed" }],
  ];
  for (const [answer, expected] of cases) {
    assert.deepEqual(await fake(answer).server.search({}, never), { ok: false, ...expected });
  }
});

test("a search the visitor replaced is not an error", async () => {
  const controller = new AbortController();
  controller.abort();
  const { server } = fake(new DOMException("aborted", "AbortError"));
  assert.deepEqual(await server.search({}, controller.signal), { ok: false, problem: "cancelled" });
});

test("the paper count is optional", async () => {
  assert.equal(await fake(json({ documents: 1200 })).server.paperCount(), 1200);
  for (const answer of [refused, json({}), json({ documents: 5 }, { status: 500 }), new Response("x")]) {
    assert.equal(await fake(answer).server.paperCount(), null);
  }
});
