// The search form, the page address and the request body are three views of the
// same state: { query, mode, from, to, category }.

export const MODES = ["hybrid", "vector", "text"];
/** Of the oldest paper. */
export const FIRST_YEAR = 1990;
export const RESULT_COUNT = 10;
const MAX_QUERY_LENGTH = 500;

/** Returns { state } or { errors: { field: message } }. */
export function readForm({ query, mode, from, to, category }, thisYear) {
  const errors = {};
  const text = query.trim();
  if (!text) errors.query = "Type what you are looking for first.";
  if (text.length > MAX_QUERY_LENGTH) errors.query = `Keep the search under ${MAX_QUERY_LENGTH} characters.`;

  const years = { from: parseYear(from, thisYear), to: parseYear(to, thisYear) };
  for (const field of ["from", "to"]) {
    if (Number.isNaN(years[field])) errors.years = `Use years between ${FIRST_YEAR} and ${thisYear}.`;
  }
  if (!errors.years && years.from && years.to && years.from > years.to) {
    errors.years = "The first year has to be before the last one.";
  }
  if (Object.keys(errors).length) return { errors };
  return { state: { query: text, mode: MODES.includes(mode) ? mode : "hybrid", ...years, category: category || null } };
}

/** null when empty, NaN when unusable. */
function parseYear(value, thisYear) {
  const text = String(value ?? "").trim();
  if (!text) return null;
  const year = /^\d{4}$/.test(text) ? Number(text) : NaN;
  return year >= FIRST_YEAR && year <= thisYear ? year : NaN;
}

export function buildFilter({ from, to, category }) {
  const parts = [];
  if (from || to) parts.push({ range: { attr: "year", gte: from, lte: to } });
  if (category) parts.push({ eq: { attr: "categories", value: category } });
  if (parts.length === 0) return null;
  return parts.length === 1 ? parts[0] : { and: parts };
}

export function buildBody(state, fresh) {
  return { query: state.query, mode: state.mode, k: RESULT_COUNT, filter: buildFilter(state), probes: null, fresh };
}

export function toParams({ query, mode, from, to, category }) {
  const params = new URLSearchParams({ q: query });
  if (mode !== "hybrid") params.set("mode", mode);
  if (from) params.set("from", from);
  if (to) params.set("to", to);
  if (category) params.set("cat", category);
  return params;
}

/** Raw form values. They come from a link, so `readForm` still has to check them. */
export function fromParams(params) {
  const get = (name) => params.get(name) ?? "";
  return { query: get("q"), mode: get("mode"), from: get("from"), to: get("to"), category: get("cat") };
}
