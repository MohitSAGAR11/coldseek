// What the page says when something doesn't go as usual.

import { formatWait } from "./format.js";

/** For a failed search. `result` comes from `Server.search`. */
export function explain({ problem, seconds = null, message = null }) {
  switch (problem) {
    case "budget_used_up":
      return `This demo runs on a free storage allowance, and all visitors together have used it up for now. It refills by itself. Try again in ${formatWait(seconds)}.`;
    case "rate_limited":
      return `That was more searches in a short time than one visitor can make. Try again in ${formatWait(seconds)}.`;
    case "busy":
      return "The server is answering as many searches as it can right now. Try again in a moment.";
    case "not_found":
      return "The papers behind this page aren't available on the server right now. That is a problem with the demo, not with your search.";
    case "timeout":
      return "The search took too long and was stopped.";
    case "rejected":
      return message ? `The server refused this search: ${message}` : "The server refused this search.";
    case "malformed":
      return "The server sent a reply this page can't read. The page may be out of date, so try reloading it.";
    case "failed":
      return "Something went wrong on the server, and the search didn't run.";
    default:
      return "The server isn't answering. It may be down, or your connection may be.";
  }
}

/** While the server starts. The last sentence depends on what the visitor sees and asked for. */
export function waking({ queued = false, recorded = false }) {
  const why = "The server is starting, which takes about a minute. Its free plan stops it after 15 minutes without visitors, and nothing is lost because all data is in object storage.";
  if (queued) return `${why} Your search runs as soon as it is up.`;
  return recorded ? `${why} Meanwhile, here is a recorded search. It runs live as soon as the server is up.` : why;
}
