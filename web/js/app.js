// Connects the form, the server and the drawing code.

import { API_BASE, NAMESPACE } from "../config.js";
import { CATEGORIES } from "./categories.js";
import { byId, el, handOverFocus, setMessage } from "./dom.js";
import { formatDate } from "./format.js";
import { explain, waking as wakingMessage } from "./messages.js";
import { notify } from "./notice.js";
import { isRecording } from "./reply.js";
import { buildBody, buildFilter, fromParams, readForm, toParams } from "./request.js";
import { Server } from "./server.js";
import { drawHits, drawTrace, summarize } from "./view.js";

const EXAMPLES = ["hallucination in large language models", "approximate nearest neighbor search", "coloring planar graphs"];
const SLOW_AFTER_MS = 3_000;
const NOTHING_YET = "Results appear here. Pick an example above or type your own search.";
const UNREACHABLE = { ok: false, problem: "unreachable" };

const server = new Server(API_BASE, NAMESPACE, { visible });
const form = byId("search");

/** What is drawn: { state, runs: { cached, cold }, recorded }. */
let screen = null;
/** Set while waiting for the server: { done: Promise<{ up, waited }>, since }. */
let waking = null;
/** True from the start of a search until its result or its error is shown. */
let searching = false;
/** True while a search waits for the server to wake up. */
let queued = false;
let current = new AbortController();

/** Resolves once somebody can see the page. */
function visible() {
  if (document.visibilityState === "visible") return Promise.resolve();
  return new Promise((resolve) => {
    document.addEventListener("visibilitychange", function check() {
      if (document.visibilityState !== "visible") return;
      document.removeEventListener("visibilitychange", check);
      resolve();
    });
  });
}

// Waking the server

/** Resolves to { up, waited }. Calls made meanwhile share one wait. */
function wake() {
  if (!waking) {
    const state = { since: null, done: null };
    state.done = server.waitUntilAwake((since) => {
      state.since = since;
      announceWaking();
    }).then((up) => {
      waking = null;
      return { up, waited: state.since !== null };
    });
    waking = state;
  }
  return waking.done;
}

/** Called again whenever the message has something new to say. */
async function announceWaking() {
  if (waking?.since == null) return;
  busy(false);
  notify(wakingMessage({ queued, recorded: screen?.recorded }), { since: waking.since, reveal: queued });
  if (!screen && (await showRecording())) announceWaking();
}

/** Before the first search, so that the first one doesn't have to wait. */
async function wakeInAdvance() {
  const { up, waited } = await wake();
  if (searching) return; // The search shows its own messages.
  if (!up) return notify(explain(UNREACHABLE), { actions: [{ label: "Try again", run: wakeInAdvance }] });
  notify("");
  if (!waited) return;
  // Someone who watched the recording while waiting gets the real thing. If they
  // have started to type something else, they decide when to search.
  const live = screen?.recorded && sameState(readValues().state, screen.state);
  if (live) await search(screen.state, false);
  if (searching || byId("notice-text").textContent) return; // Something else has happened meanwhile.
  notify(live ? "The server is up now, and this search just ran live." : "The server is up now.");
}

// Searching

async function search(state, fresh) {
  current.abort();
  current = new AbortController();
  const { signal } = current;

  searching = true;
  queued = false;
  notify("");
  busy(true);
  let result = server.isLikelyAwake() ? await ask(state, fresh, signal) : UNREACHABLE;
  if (signal.aborted) return;
  if (result.problem === "unreachable") {
    // Probably asleep. Wait for it, then run the search once more.
    queued = true;
    announceWaking();
    const { up } = await wake();
    if (signal.aborted) return;
    queued = false;
    notify("");
    busy(true);
    if (up) result = await ask(state, fresh, signal);
    if (signal.aborted) return;
  }
  searching = false;
  busy(false);
  if (!result.ok) return showProblem(result, () => search(state, fresh), signal);
  notify("");
  show(state, { fresh, reply: result.reply, clientMs: result.clientMs });
}

async function ask(state, fresh, signal) {
  const started = performance.now();
  const slow = setTimeout(() => notify("Still searching.", { since: started, reveal: true }), SLOW_AFTER_MS);
  const result = await server.search(buildBody(state, fresh), signal);
  clearTimeout(slow);
  return result;
}

async function showProblem(result, retry, signal) {
  if (!screen) byId("summary").textContent = NOTHING_YET;
  const again = { label: "Try again", run: retry };
  const instead = { label: "Show a recorded search", run: () => showRecording().then(() => notify("")) };
  const helpless = ["budget_used_up", "not_found"].includes(result.problem);
  const recorded = helpless && !screen?.recorded && (await recording());
  if (signal.aborted) return;
  const actions = result.problem === "rejected" ? [] : [...(recorded ? [instead] : []), again];
  notify(explain(result), { actions, reveal: true });
}

function busy(on) {
  if (!screen) byId("summary").textContent = on ? "Searching." : NOTHING_YET;
  byId("output").toggleAttribute("data-busy", on);
  byId("output").setAttribute("aria-busy", String(on));
}

function show(state, run) {
  const before = screen && !screen.recorded && sameState(screen.state, state) ? screen.runs : {};
  screen = { state, runs: { ...before, [run.fresh ? "cold" : "cached"]: run }, recorded: false };
  handOverFocus(byId("recorded"));
  byId("recorded").hidden = true;
  draw(run);
}

function draw(run) {
  const { state, runs } = screen;
  byId("summary").textContent = summarize(run.reply, state.query, buildFilter(state) !== null);
  byId("jump").hidden = false;
  byId("rerun").hidden = false;
  drawHits(run.reply.hits, state.mode);
  drawTrace(run, runs);
}

const sameState = (a, b) => JSON.stringify(a) === JSON.stringify(b);

// The recording

let recordingFile = null;

/** The recorded search, or null. The page works without one. */
function recording() {
  recordingFile ??= fetch("./recorded.json")
    .then((response) => (response.ok ? response.json() : null))
    .then((file) => (isRecording(file) ? file : null))
    .catch(() => null);
  return recordingFile;
}

/** Resolves to true if the recording is on screen afterwards. */
async function showRecording() {
  const before = screen;
  const file = await recording();
  if (!file || screen !== before) return Boolean(screen?.recorded);
  const { request, runs, recorded_at: date, setup } = file;
  const state = { query: request.query, mode: request.mode, from: null, to: null, category: null };
  const asRun = (r) => ({ fresh: r.fresh, reply: r.response, clientMs: r.client_ms });
  const [cold, cached] = [true, false].map((fresh) => runs.find((r) => r.fresh === fresh)).map((r) => r && asRun(r));
  screen = { state, runs: { cold, cached }, recorded: true };
  if (!form.elements.query.value) fillForm(state);
  byId("recorded-text").textContent = `This is a recording from ${formatDate(date)}, not a live result. The search “${request.query}” ran on ${setup}.`;
  byId("recorded").hidden = false;
  draw(cold ?? cached);
  return true;
}

// The form

function readValues() {
  const data = new FormData(form);
  const values = Object.fromEntries(["query", "mode", "from", "to", "category"].map((name) => [name, data.get(name) ?? ""]));
  return readForm(values, new Date().getFullYear());
}

function fillForm(values) {
  for (const name of ["query", "from", "to"]) form.elements[name].value = values[name] ?? "";
  form.elements.mode.value = values.mode || "hybrid";
  form.elements.category.value = values.category ?? "";
  // A category that isn't in the list, from an edited link.
  if (form.elements.category.selectedIndex < 0) form.elements.category.value = "";
}

/** Reads the form and shows what is wrong with it. Returns null if anything is. */
function checkedForm() {
  const { state, errors = {} } = readValues();
  setMessage(byId("query-error"), errors.query);
  setMessage(byId("years-error"), errors.years);
  form.elements.query.setAttribute("aria-invalid", String(Boolean(errors.query)));
  for (const name of ["from", "to"]) form.elements[name].setAttribute("aria-invalid", String(Boolean(errors.years)));
  if (errors.query) form.elements.query.focus();
  else if (errors.years) form.elements.from.focus();
  return state ?? null;
}

function submit() {
  const state = checkedForm();
  if (!state) return;
  history.pushState(null, "", `?${toParams(state)}`);
  search(state, false);
}

function openAddress() {
  fillForm(fromParams(new URLSearchParams(location.search)));
  if (!form.elements.query.value) return false;
  const state = checkedForm();
  if (state) search(state, false);
  return true;
}

// Start

byId("category").append(...CATEGORIES.map(([id, name]) => el("option", { value: id }, `${name} (${id})`)));
for (const query of EXAMPLES) {
  const button = el("button", { type: "button" }, query);
  button.addEventListener("click", () => {
    form.elements.query.value = query;
    submit();
  });
  byId("examples").append(" ", button);
}
form.addEventListener("submit", (event) => {
  event.preventDefault();
  submit();
});
// Both repeat what is on screen, whatever the form says by now.
byId("cold").addEventListener("click", () => search(screen.state, true));
byId("recorded-run").addEventListener("click", () => search(screen.state, false));
addEventListener("popstate", openAddress);

byId("summary").textContent = NOTHING_YET;
if (!openAddress()) {
  showRecording();
  wakeInAdvance();
}
