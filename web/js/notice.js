// The one line above the results that says what is going on.

import { byId, el, handOverFocus } from "./dom.js";

let clock = null;

/**
 * `actions` are { label, run }. With `since`, the seconds since then are counted.
 * `reveal` scrolls to the message, for a visitor who pressed a button further down.
 */
export function notify(text, { actions = [], since = null, reveal = false } = {}) {
  clearInterval(clock);
  // Setting the same text again would make screen readers repeat it.
  if (byId("notice-text").textContent !== text) byId("notice-text").textContent = text;
  handOverFocus(byId("notice"));
  byId("notice").hidden = !text;
  byId("notice-actions").replaceChildren(...actions.map(button));
  // Outside of the status text, so that screen readers don't hear every second.
  const seconds = byId("notice-clock");
  const tick = () => (seconds.textContent = `${Math.round((performance.now() - since) / 1000)} s so far`);
  seconds.textContent = "";
  if (since !== null) {
    tick();
    clock = setInterval(tick, 1000);
  }
  if (reveal) byId("notice").scrollIntoView({ block: "nearest" });
}

function button({ label, run }) {
  const node = el("button", { type: "button" }, label);
  node.addEventListener("click", run);
  return node;
}
