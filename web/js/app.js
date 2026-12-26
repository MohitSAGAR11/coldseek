// Connects the form, the server and the drawing code.

import { API_BASE, NAMESPACE } from "../config.js";
import { CATEGORIES } from "./categories.js";
import { byId, el, setMessage } from "./dom.js";
import { formatCount, formatDate } from "./format.js";
import { isRecording } from "./reply.js";
import { buildBody, buildFilter, fromParams, readForm, toParams } from "./request.js";
import { Server } from "./server.js";
import { drawHits, drawTrace, summarize } from "./view.js";

const EXAMPLES = [
  "gravitational waves from merging neutron stars",
  "why language models make things up",
  "lower bounds for graph colouring",
];
const SLOW_AFTER_MS = 3_000;
const NOTHING_YET = "Results appear here. Pick an example above or type your own search.";

const server = new Server(API_BASE, NAMESPACE);
const form = byId("search");

/** The last live search, with its latest cached and cold run. */
let shown = null;
let showingRecording = false;
let awake = false;
/** Set while waiting for the server: { answered: Promise<boolean>, since }. */
let waking = null;
/** True while a search waits for the server to wake up. */
let queued = false;
let current = new AbortController();
let clock = null;

// Notices

function notify(text, { action = null, since = null } = {}) {
  clearInterval(clock);
  setMessage(byId("notice-text"), text);
  byId("notice").hidden = !text;
  const button = byId("notice-action");
  button.hidden = !action;
  button.textContent = action?.label ?? "";
  button.onclick = action?.run ?? null;
  // Outside of the status text, so that screen readers don't hear every second.
  const seconds = byId("notice-clock");
  const tick = () => (seconds.textContent = `${Math.round((performance.now() - since) / 1000)} s so far`);
  seconds.textContent = "";
  if (since !== null) {
    tick();
    clock = setInterval(tick, 1000);
  }
}

function explain(result, retry) {
  const again = { label: "Try again", run: retry };
  switch (result.problem) {
    case "rate_limited":
      return notify(result.seconds
        ? `That was more searches than this small server allows. Try again in ${result.seconds} seconds.`
        : "That was more searches than this small server allows. Wait a moment and try again.", { action: again });
    case "timeout":
      return notify("The server took longer than a minute, so this search was stopped.", { action: again });
    case "rejected":
      return notify(result.message ? `The server refused this search: ${result.message}` : "The server refused this search.");
    case "malformed":
      return notify("The server sent a reply this page can't read. The page may be out of date, so try reloading it.", { action: again });
    case "failed":
      return notify("Something went wrong on the server. The search didn't run.", { action: again });
    default:
      return notify("The server isn't answering. It may be down, or your connection may be.", { action: again });
  }
}

// Waking the server

/** Resolves to true when the server is up. Calls made meanwhile share one wait. */
function wake() {
  if (!waking) {
    const answered = server.waitUntilAwake(announceWaking).then((up) => {
      awake = up;
      waking = null;
      if (up) showPaperCount();
      return up;
    });
    waking = { answered, since: null };
  }
  return waking.answered;
}

function announceWaking(since) {
  waking.since = since;
  const next = queued ? " Your search runs as soon as it is up." : "";
  notify(`The server is waking up. It runs on a free plan that sleeps when nobody uses it, and starting can take about a minute.${next}`, { since });
}

/** Before the first search, so that the first one doesn't have to wait. */
async function wakeInAdvance() {
  const up = await wake();
  if (queued || isBusy()) return; // The search shows its own messages.
  if (up) notify("");
  else explain({ problem: "unreachable" }, wakeInAdvance);
}

async function showPaperCount() {
  const count = await server.paperCount();
  if (count) byId("paper-count").textContent = formatCount(count);
}

// Searching

async function search(state, fresh) {
  current.abort();
  current = new AbortController();
  const { signal } = current;
  const retry = () => search(state, fresh);

  busy(true);
  notify("");
  const slow = setTimeout(() => notify("Still searching.", { since: performance.now() - SLOW_AFTER_MS }), SLOW_AFTER_MS);
  let result = awake ? await server.search(buildBody(state, fresh), signal) : { ok: false, problem: "unreachable" };
  clearTimeout(slow);
  if (result.problem === "cancelled" || signal.aborted) return;

  if (result.problem === "unreachable") {
    // Probably asleep. Wait for it, then run the search once more.
    awake = false;
    queued = true;
    if (waking?.since != null) announceWaking(waking.since);
    const up = await wake();
    if (signal.aborted) return;
    queued = false;
    notify("");
    if (up) result = await server.search(buildBody(state, fresh), signal);
    if (result.problem === "cancelled" || signal.aborted) return;
  }

  busy(false);
  if (!result.ok) {
    if (!shown && !showingRecording) byId("summary").textContent = NOTHING_YET;
    return explain(result, retry);
  }
  notify("");
  show(state, { fresh, reply: result.reply, clientMs: result.clientMs });
}

function isBusy() {
  return byId("output").hasAttribute("data-busy");
}

function busy(on) {
  if (on && !shown && !showingRecording) byId("summary").textContent = "Searching.";
  byId("output").toggleAttribute("data-busy", on);
  byId("output").setAttribute("aria-busy", String(on));
}

function show(state, run) {
  const same = shown && JSON.stringify(shown.state) === JSON.stringify(state);
  shown = { state, runs: { ...(same ? shown.runs : {}), [run.fresh ? "cold" : "cached"]: run } };
  showingRecording = false;
  setMessage(byId("recorded"), "");
  draw(state, run, shown.runs);
}

function draw(state, run, runs) {
  byId("summary").textContent = summarize(run.reply, state.query, buildFilter(state) !== null);
  byId("jump").hidden = false;
  drawHits(run.reply.hits, state.mode);
  drawTrace(run, runs);
}

// The form

function formValues() {
  const data = new FormData(form);
  return Object.fromEntries(["query", "mode", "from", "to", "category"].map((name) => [name, data.get(name) ?? ""]));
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
  const { state, errors = {} } = readForm(formValues(), new Date().getFullYear());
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

/** Repeats the search on screen, so both runs can be compared. */
function runCold() {
  const state = shown?.state ?? checkedForm();
  if (state) search(state, true);
}

function openAddress() {
  fillForm(fromParams(new URLSearchParams(location.search)));
  if (!form.elements.query.value) return false;
  const state = checkedForm();
  if (state) search(state, false);
  return true;
}

// The recording

async function showRecording() {
  let file;
  try {
    const response = await fetch("./recorded.json");
    if (!response.ok) return;
    file = await response.json();
  } catch {
    return; // No usable recording. The page works without it.
  }
  if (!isRecording(file) || shown) return;
  const { request, runs, recorded_at: date, setup } = file;
  const asRun = (r) => r && { fresh: r.fresh, reply: r.response, clientMs: r.client_ms };
  const [cold, cached] = [asRun(runs.find((r) => r.fresh)), asRun(runs.find((r) => !r.fresh))];
  showingRecording = true;
  // So that the same search can be repeated live with one click.
  if (!form.elements.query.value) fillForm({ query: request.query, mode: request.mode });
  setMessage(byId("recorded"), `Recorded on ${formatDate(date)}, not live. The search was “${request.query}” (${request.mode}), run on ${setup}.`);
  draw({ query: request.query, mode: request.mode }, cold ?? cached, { cold, cached });
}

// Start

for (const [field, categories] of Object.entries(CATEGORIES)) {
  const options = Object.entries(categories).map(([id, name]) => el("option", { value: id }, `${name} (${id})`));
  byId("category").append(el("optgroup", { label: field }, ...options));
}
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
byId("cold").addEventListener("click", runCold);
addEventListener("popstate", openAddress);

byId("summary").textContent = NOTHING_YET;
if (!openAddress()) {
  showRecording();
  wakeInAdvance();
}
