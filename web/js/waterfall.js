// Turns a query trace into rows ready to draw. No DOM in here.

const MAX_TICKS = 5;

/** Round numbers from 0 up to at most `total`, in microseconds. */
export function ticks(total) {
  if (!(total > 0)) return [0];
  const rough = total / (MAX_TICKS - 1);
  const power = 10 ** Math.floor(Math.log10(rough));
  const step = [1, 2, 5, 10].map((m) => m * power).find((s) => s >= rough);
  return Array.from({ length: Math.floor(total / step + 1e-9) + 1 }, (_, i) => i * step);
}

const percent = (value) => Math.min(100, Math.max(0, value * 100));

/**
 * Groups reads by round trip. Steps served entirely from the cache never went to
 * storage, so they aren't numbered as round trips. The check for changes runs
 * beside the search, as a chain of its own, and gets a group of its own.
 */
export function waterfall(trace) {
  const lastEnd = trace.reads.reduce((end, r) => Math.max(end, r.start_us + r.took_us), 0);
  const total = Math.max(trace.total_us, lastEnd, 1);
  const draw = (reads) => reads.toSorted((a, b) => a.start_us - b.start_us).map((r) => row(r, total));
  const [checks, steps] = [true, false].map((wanted) => trace.reads.filter((r) => (r.stage === "freshness") === wanted));

  const byTrip = [...Map.groupBy(steps, (r) => r.trip)].sort(([a], [b]) => a - b);
  const groups = [];
  let trip = 0;
  for (const [, reads] of byTrip) {
    const last = groups.at(-1);
    if (reads.some((r) => r.requests > 0)) groups.push({ kind: "trip", trip: ++trip, rows: draw(reads) });
    else if (last?.kind === "cache") last.rows.push(...draw(reads));
    else groups.push({ kind: "cache", trip: null, rows: draw(reads) });
  }
  if (checks.length) groups.push({ kind: "check", trip: null, rows: draw(checks) });
  return { total, ticks: ticks(total).map((us) => ({ us, left: percent(us / total) })), groups };
}

function row(read, total) {
  const left = percent(read.start_us / total);
  return {
    stage: read.stage,
    key: read.key,
    source: read.requests > 0 ? "storage" : "cache",
    requests: read.requests,
    cacheHits: read.cache_hits,
    bytes: read.bytes,
    took: read.took_us,
    left,
    width: Math.min(percent(read.took_us / total), 100 - left),
  };
}
