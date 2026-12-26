// Everything that talks to the network. Failures come back as plain values,
// because each kind needs its own message on the page.

import { isSearchReply } from "./reply.js";

/** Short, so a sleeping server is announced quickly. Later pings wait longer. */
const FIRST_PING_TIMEOUT_MS = 2_500;
const HEALTH_TIMEOUT_MS = 8_000;
const HEALTH_PAUSE_MS = 2_000;
const GIVE_UP_AFTER_MS = 180_000;
const SEARCH_TIMEOUT_MS = 60_000;
/** Render answers with these while a sleeping server starts. */
const STARTING_STATUSES = new Set([502, 503, 504]);

export class Server {
  constructor(base, namespace, { fetch = globalThis.fetch.bind(globalThis), now = () => performance.now(), sleep = wait } = {}) {
    this.root = base.replace(/\/+$/, "");
    this.ns = `${this.root}/v1/ns/${encodeURIComponent(namespace)}`;
    this.fetch = fetch;
    this.now = now;
    this.sleep = sleep;
  }

  /**
   * Resolves to true once the server answers, or false after three minutes.
   * `onWaiting` runs once, if the first ping isn't answered in time.
   */
  async waitUntilAwake(onWaiting = () => {}) {
    const started = this.now();
    if (await this.isAwake(FIRST_PING_TIMEOUT_MS)) return true;
    onWaiting(started);
    while (this.now() - started < GIVE_UP_AFTER_MS) {
      await this.sleep(HEALTH_PAUSE_MS);
      if (await this.isAwake(HEALTH_TIMEOUT_MS)) return true;
    }
    return false;
  }

  async isAwake(timeout) {
    try {
      const response = await this.fetch(`${this.root}/healthz`, { signal: AbortSignal.timeout(timeout) });
      return response.ok && (await response.json()).status === "ok";
    } catch {
      // Refused, timed out or not JSON: not awake yet, whichever it was.
      return false;
    }
  }

  /** The number of papers, or null. The page works without it. */
  async paperCount() {
    try {
      const response = await this.fetch(`${this.ns}/stats`, { signal: AbortSignal.timeout(HEALTH_TIMEOUT_MS) });
      const { documents } = await response.json();
      return response.ok && Number.isInteger(documents) && documents > 0 ? documents : null;
    } catch {
      return null;
    }
  }

  /**
   * Resolves to { ok: true, reply, clientMs } or { ok: false, problem, ... },
   * where problem is one of: cancelled, timeout, unreachable, rate_limited,
   * rejected, failed, malformed.
   */
  async search(body, signal) {
    const started = this.now();
    let response;
    let text;
    try {
      response = await this.fetch(`${this.ns}/search`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(body),
        signal: AbortSignal.any([signal, AbortSignal.timeout(SEARCH_TIMEOUT_MS)]),
      });
      text = await response.text();
    } catch (error) {
      if (signal.aborted) return { ok: false, problem: "cancelled" };
      return { ok: false, problem: error.name === "TimeoutError" ? "timeout" : "unreachable" };
    }
    const clientMs = this.now() - started;
    if (STARTING_STATUSES.has(response.status)) return { ok: false, problem: "unreachable" };
    if (response.status === 429) return { ok: false, problem: "rate_limited", seconds: retryAfter(response) };
    const json = parse(text);
    if (response.status >= 400 && response.status < 500) {
      const message = json?.error?.message;
      return { ok: false, problem: "rejected", message: typeof message === "string" ? message : null };
    }
    if (!response.ok) return { ok: false, problem: "failed" };
    if (!isSearchReply(json)) return { ok: false, problem: "malformed" };
    return { ok: true, reply: json, clientMs };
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
