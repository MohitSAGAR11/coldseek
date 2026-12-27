// Numbers as people read them. All durations come in as microseconds.

export function formatDuration(us) {
  const ms = us / 1000;
  if (ms >= 10_000) return `${(ms / 1000).toFixed(1)} s`;
  if (ms >= 10) return `${Math.round(ms).toLocaleString("en")} ms`;
  if (ms >= 0.1) return `${ms.toFixed(1)} ms`;
  return us === 0 ? "0 ms" : "under 0.1 ms";
}

export function formatBytes(bytes) {
  const units = ["B", "kB", "MB", "GB"];
  let value = bytes;
  let unit = 0;
  while (value >= 999.5 && unit < units.length - 1) {
    value /= 1000;
    unit += 1;
  }
  return `${unit > 0 && value < 9.95 ? value.toFixed(1) : Math.round(value)} ${units[unit]}`;
}

/** One unit for the whole axis, written once, so labels fit on narrow screens. */
export function tickLabels(ticks) {
  const last = ticks.length - 1;
  const [size, unit] = ticks[last] >= 1000 ? [1000, "ms"] : [1, "µs"];
  return ticks.map((us, i) => (i === last && last > 0 ? `${us / size} ${unit}` : String(us / size)));
}

export function formatCount(n) {
  return n.toLocaleString("en");
}

export function plural(n, one, many = `${one}s`) {
  return `${formatCount(n)} ${n === 1 ? one : many}`;
}

/** How long until a visitor should try again. Null when the server didn't say. */
export function formatWait(seconds) {
  if (seconds === null) return "a moment";
  return seconds <= 90 ? plural(seconds, "second") : `about ${Math.ceil(seconds / 60)} minutes`;
}

const MONTHS = [
  "January", "February", "March", "April", "May", "June",
  "July", "August", "September", "October", "November", "December",
];

/** "March 2007", or just the year when the month is unknown. */
export function formatMonth(year, month) {
  if (!Number.isInteger(year)) return "";
  const name = MONTHS[month - 1];
  return name ? `${name} ${year}` : String(year);
}

export function formatDate(iso) {
  return new Intl.DateTimeFormat("en-GB", { dateStyle: "long", timeZone: "UTC" }).format(new Date(iso));
}
