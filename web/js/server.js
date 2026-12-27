// Everything that talks to the network. Failures come back as plain values,
// because each kind needs its own message on the page.
//
// The free plan stops the server after 15 minutes without a request. The page
// calls it only when a visitor is there to see the answer, and never just to
// keep it running.

import { isSearchReply } from "./reply.js";

/** A server that is up answers well within this, so after it the visitor is told. */
const ANNOUNCE_AFTER_MS = 1_000;
/** Long, because the host may hold a request until the server is up. */
const HEALTH_TIMEOUT_MS = 30_000;
const FIRST_PAUSE_MS = 3_000;
const LONGEST_PAUSE_MS = 10_000;
const GIVE_UP_AFTER_MS = 180_000;
const SEARCH_TIMEOUT_MS = 60_000;
/** A little less than the 15 minutes after which it is stopped. */
const AWAKE_FOR_MS = 14 * 60_000;
/** What the host answers while the server isn't running. */
const STARTING_STATUSES = new Set([502, 503, 504]);

export class Server {
  constructor(base, namespace, {
    fetch = globalThis.fetch.bind(globalThis), now = () => performance.now(), date = Date.now, sleep = wait, visible = async () => {},
  } = {}) {
    this.root = base.replace(/\/+$/, "");
    this.searchUrl = `${this.root}/v1/ns/${encodeURIComponent(namespace)}/search`;
    Object.assign(this, { fetch, now, date, sleep, visible });
    this.answeredAt = -Infinity;
  }

  /** False if a search would probably have to wait for the server to start. */
  isLikelyAwake() {
    return this.date() - this.answeredAt < AWAKE_FOR_MS;
  }

  /**
   * Resolves to true once the server answers, or false after three minutes.
   * `onWaiting` runs once, if the server isn't up right away.
   */
  async waitUntilAwake(onWaiting = () => {}) {
    await this.visible();
    let started = this.now();
    const first = this.isAwake();
    if (await Promise.race([first, this.sleep(ANNOUNCE_AFTER_MS)])) return true;
    onWaiting(started);
    if (await first) return true;
    for (let pause = FIRST_PAUSE_MS; this.now() - started < GIVE_UP_AFTER_MS; pause = Math.min(pause * 1.5, LONGEST_PAUSE_MS)) {
      await this.sleep(pause);
      const hiddenSince = this.now();
      await this.visible();
      started += this.now() - hiddenSince;
      if (await this.isAwake()) return true;
    }
    return false;
  }

  async isAwake() {
    try {
      const response = await this.fetch(`${this.root}/healthz`, { signal: AbortSignal.timeout(HEALTH_TIMEOUT_MS) });
      const up = response.ok && (await response.json()).status === "ok";
      if (up) this.answeredAt = this.date();
      return up;
    } catch {
      // Refused, timed out or not JSON: not awake yet, whichever it was.
      return false;
    }
  }

  /**
   * Resolves to { ok: true, reply, clientMs } or { ok: false, problem, ... },
   * where problem is one of: cancelled, timeout, unreachable, busy, rate_limited,
   * budget_used_up, not_found, rejected, failed, malformed.
   */
  async search(body, signal) {
    const started = this.now();
    let response;
    let text;
    try {
      response = await this.fetch(this.searchUrl, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(body),
        signal: AbortSignal.any([signal, AbortSignal.timeout(SEARCH_TIMEOUT_MS)]),
      });
      text = await response.text();
    } catch (error) {
      if (signal.aborted) return { ok: false, problem: "cancelled" };
      return this.unanswered(error.name === "TimeoutError" ? "timeout" : "unreachable");
    }
    const clientMs = this.now() - started;
    const json = parse(text);
    // Only the server itself answers with an error code.
    if (STARTING_STATUSES.has(response.status) && !json?.error?.code) return this.unanswered("unreachable");
    this.answeredAt = this.date();
    if (!response.ok) return { ok: false, ...problem(response, json?.error) };
    return isSearchReply(json) ? { ok: true, reply: json, clientMs } : { ok: false, problem: "malformed" };
  }

  unanswered(problem) {
    this.answeredAt = -Infinity;
    return { ok: false, problem };
  }
}

function problem(response, error) {
  switch (response.status) {
    case 429: return { problem: error?.code === "budget_used_up" ? "budget_used_up" : "rate_limited", seconds: retryAfter(response) };
    case 404: return { problem: "not_found" };
    case 503: return { problem: "busy" };
    case 504: return { problem: "timeout" };
    default:
      if (response.status >= 500) return { problem: "failed" };
      return { problem: "rejected", message: typeof error?.message === "string" ? error.message : null };
  }
}

function retryAfter(response) {
  const seconds = Number(response.headers.get("retry-after"));
  return Number.isFinite(seconds) && seconds > 0 ? Math.ceil(seconds) : null;
}

function parse(text) {
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

function wait(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}
