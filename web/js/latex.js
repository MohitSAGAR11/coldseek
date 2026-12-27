// Turns the LaTeX that authors leave in titles and abstracts into plain text.
// The result is a string and goes into the page as a text node.
//
// It only converts what it knows. An unknown command in running text is copied
// as it is, and one inside a formula leaves that whole formula as it is, because
// half a formula can say something else than the author wrote.

import {
  ACCENTS, LETTERS, MARKS, OPERATORS, RELATIONS, SHORTHAND, SPACES, STYLES, SUBSCRIPTS, SUPERSCRIPTS, SWITCHES, SYMBOLS,
  WORDS, blackboard,
} from "./symbols.js";

const MAYBE_LATEX = /[\\${~]|``|''|--/;
/** Deeper nesting than any real paper, and well below what the call stack holds. */
const MAX_DEPTH = 40;

export function readable(source) {
  return MAYBE_LATEX.test(source) ? prose(source, 0) : source;
}

// Running text

function prose(source, depth) {
  let out = "";
  let i = 0;
  while (i < source.length) {
    const step = proseStep(source, i, depth);
    out += step?.text ?? source[i];
    i = step?.end ?? i + 1;
  }
  return out;
}

/** What starts at `i` as { text, end }, or null for an ordinary character. */
function proseStep(source, i, depth) {
  switch (source[i]) {
    case "\\": return command(source, i, depth, prose) ?? copied(source, i);
    case "$": return dollars(source, i, depth);
    case "{": return braces(source, i, depth);
    // Ties words together. In front of a number it means "about".
    case "~": return /[\p{L}\d.)]/u.test(source[i - 1] ?? "") ? { text: " ", end: i + 1 } : null;
    case "`": return source[i + 1] === "`" ? { text: "“", end: i + 2 } : null;
    case "'": return source[i + 1] === "'" ? { text: "”", end: i + 2 } : null;
    case "-": return dashes(source, i);
    default: return null;
  }
}

function dashes(source, i) {
  const [run] = /^-+/.exec(source.slice(i, i + 5));
  // Not "--verbose".
  const option = /[\s([]/.test(source[i - 1] ?? " ") && /\S/.test(source[i + run.length] ?? " ");
  if (run.length < 2 || run.length > 3 || option) return { text: run, end: i + run.length };
  return { text: run.length === 2 ? "–" : "—", end: i + run.length };
}

/** An unknown command with its arguments, unchanged. */
function copied(source, i) {
  let end = i + 1 + commandName(source, i).length;
  for (let next = group(source, end); next; next = group(source, end)) end = next.end;
  return { text: source.slice(i, end), end };
}

/** Braces around letters only group them. Around anything else they may be a set. */
function braces(source, i, depth) {
  const found = group(source, i);
  if (!found || depth >= MAX_DEPTH) return null;
  const { body, end } = found;
  const inner = prose(body, depth + 1);
  const styled = body.startsWith("\\") && inner !== body;
  const besideLetter = /\p{L}/u.test(source[i - 1] ?? "") || /\p{L}/u.test(source[end] ?? "");
  const word = /^\p{L}+$/u.test(body) && (besideLetter || /^\p{Lu}./u.test(body));
  return { text: styled || word ? inner.trim() : `{${inner}}`, end };
}

function dollars(source, i, depth) {
  const mark = source[i + 1] === "$" ? "$$" : "$";
  const from = i + mark.length;
  let end = source.indexOf("$", from);
  while (end > 0 && source[end - 1] === "\\") end = source.indexOf("$", end + 1);
  if (end < 0) return null;
  const body = source.slice(from, end);
  // "$5 and $10" is money. A formula has no space inside its dollars, or has
  // something in it that prose doesn't.
  const loose = /^\s|\s$|^$/.test(body) && !/[\\^_]/.test(body);
  if (loose || /\d/.test(source[end + 1] ?? "")) return null;
  const closed = end + mark.length;
  return { text: formula(body, depth) ?? source.slice(i, closed), end: closed };
}

// Formulas

/** The formula as plain text, or null if any part of it is unknown. */
function formula(source, depth = 0) {
  if (depth >= MAX_DEPTH) return null;
  let out = "";
  let i = 0;
  while (i < source.length) {
    const step = formulaStep(source, i, depth, out);
    if (!step) return null;
    out += step.text;
    i = step.end;
  }
  return out.replace(/\s+/g, " ").replace(/([([{⟨]) /g, "$1").replace(/ (?=[)\]}⟩,])/g, "").trim();
}

function formulaStep(source, i, depth, before) {
  const c = source[i];
  if (c === "\\") return command(source, i, depth, formula, before);
  if (c === "^" || c === "_") return script(source, i, depth);
  if (c === "{") {
    const found = group(source, i);
    const text = found && formula(found.body, depth + 1);
    return text === null ? null : { text, end: found.end };
  }
  if ("}&$#%".includes(c)) return null;
  return { text: c === "'" ? "′" : c === "~" ? " " : c, end: i + 1 };
}

function script(source, i, depth) {
  const found = argument(source, i + 1);
  const text = found && formula(found.body, depth + 1);
  if (text === null) return null;
  return { text: source[i] === "^" ? raised(text) : lowered(text), end: found.end };
}

function raised(text) {
  if (text === "∘") return "°";
  if (/^(′+|\*|†|)$/.test(text)) return text;
  return asScript(text, SUPERSCRIPTS, "^");
}

const lowered = (text) => (text ? asScript(text, SUBSCRIPTS, "_") : "");

/** Small characters where Unicode has all of them, otherwise ^x, ^word or ^(a+b). */
function asScript(text, small, sign) {
  const tight = text.replace(/ (?=[^\p{L}\d])|(?<=[^\p{L}\d]) /gu, "");
  // Whole words in tiny letters are hard to read.
  const characters = [...tight];
  if (characters.every((c) => small.has(c)) && !/\p{L}{3}/u.test(tight)) return characters.map((c) => small.get(c)).join("");
  return /^([\p{L}\d]+|.)$/u.test(tight) ? sign + tight : `${sign}(${tight})`;
}

// Commands, for both

/**
 * The command at `i` as { text, end }, or null if it is unknown. `inside`
 * converts arguments the way the surrounding text is converted.
 */
function command(source, i, depth, inside, before = "") {
  const name = commandName(source, i);
  const end = i + 1 + name.length;
  const math = inside === formula;
  if (depth >= MAX_DEPTH || !name) return null;

  if (!math && ACCENTS.has(name)) return accent(source, i, name, end);
  if (!math && SHORTHAND.has(name)) return { text: SHORTHAND.get(name), end };
  if (!math && name === "i" && source.startsWith(".e.", end)) return { text: "i", end };
  if (!math && LETTERS.has(name)) return { text: LETTERS.get(name), end: letterEnd(source, end) };
  if (SPACES.has(name)) return { text: SPACES.get(name), end };
  if ("%&_#$".includes(name)) return { text: name, end };
  if ("{}|".includes(name)) return { text: name === "|" ? "‖" : name, end };
  if (SWITCHES.has(name)) return switched(source, end, name, depth, inside);
  if (STYLES.has(name)) return styled(source, end, name, depth, inside);
  if (!math && (name === "(" || name === "[")) return bracketed(source, i, end, name, depth);
  return symbol(source, end, name, math, before) ?? withArguments(source, end, name, depth, inside, before);
}

function commandName(source, i) {
  return /^(?:[a-zA-Z]+|[^])/.exec(source.slice(i + 1, i + 40))?.[0] ?? "";
}

const pastEmptyBraces = (source, end) => (source.startsWith("{}", end) ? end + 2 : end);
/** The space in "Stra\ss e" only ends the command. */
const letterEnd = (source, end) => (/^ \p{L}/u.test(source.slice(end, end + 3)) ? end + 1 : pastEmptyBraces(source, end));

function accent(source, i, name, end) {
  const quoted = name === '"' && !/\S/.test(source[i - 1] ?? " ") && /^([^"\\]*)\\"(?![\p{L}{])/u.exec(source.slice(end, end + 200));
  if (quoted) return { text: `"${quoted[1]}"`, end: end + quoted[0].length };
  // "the user\'s input", but not the Polish letter in "\L o\'s-Tarski".
  if (name === "'" && /[a-z]/.test(source[i - 1] ?? "") && /^(s|t|re|ll|ve) /.test(source.slice(end, end + 3))) return { text: "'", end };
  const found = argument(source, end);
  if (!found) return null;
  const letter = { "\\i": "i", "\\j": "j" }[found.body.trim()] ?? found.body.trim();
  if (letter === "" && "~^".includes(name)) return { text: name, end: found.end };
  const accented = (letter + ACCENTS.get(name)).normalize("NFC");
  return [...letter].length === 1 && [...accented].length === 1 ? { text: accented, end: pastEmptyBraces(source, found.end) } : null;
}

function switched(source, end, name, depth, inside) {
  // `\it{ab initio}` is wrong LaTeX, but common.
  const found = /^[a-z]{2}$/.test(name) || name === "cal" ? group(source, skipSpace(source, end)) : null;
  if (!found) return { text: "", end: source[skipSpace(source, end)] === "." && name.length > 3 ? skipSpace(source, end) + 1 : skipSpace(source, end) };
  const text = inside(found.body, depth + 1);
  return text === null ? null : { text: text.trim(), end: found.end };
}

function styled(source, end, name, depth, inside) {
  const found = argument(source, end);
  if (!found) return null;
  const words = name.startsWith("text") || name.endsWith("box");
  const text = words ? prose(found.body, depth + 1) : inside(found.body, depth + 1);
  return text === null ? null : { text, end: found.end };
}

function bracketed(source, i, end, name, depth) {
  const close = source.indexOf(name === "(" ? "\\)" : "\\]", end);
  const text = close < 0 ? null : formula(source.slice(end, close), depth + 1);
  if (close < 0) return null;
  return { text: text ?? source.slice(i, close + 2), end: close + 2 };
}

function symbol(source, end, name, math, before) {
  if (!math) {
    const known = SYMBOLS.get(name) ?? OPERATORS.get(name) ?? RELATIONS.get(name);
    return known ? { text: known, end } : null;
  }
  const next = skipSpace(source, end);
  if (RELATIONS.has(name)) return { text: ` ${RELATIONS.get(name)} `, end: next };
  if (OPERATORS.has(name)) return { text: OPERATORS.get(name), end: /\s$/.test(before) ? end : next };
  if (SYMBOLS.has(name)) return { text: SYMBOLS.get(name), end: /[\p{L}\d\\]/u.test(source[next] ?? "") ? next : end };
  return WORDS.has(name) ? word(source, end, name, before) : null;
}

function word(source, end, text, before) {
  const next = skipSpace(source, end);
  const left = /[\p{L}\d)′]$/u.test(before) ? " " : "";
  const right = /[\p{L}\d\\]/u.test(source[next] ?? "") ? " " : "";
  return { text: left + text + right, end: right ? next : end };
}

function withArguments(source, end, name, depth, inside, before) {
  const first = argument(source, end);
  if (!first) return null;
  const math = inside === formula;
  const convert = (found, how = inside) => (found ? how(found.body, depth + 1) : null);
  const done = (text, last = first) => (text === null ? null : { text, end: last.end });
  switch (name) {
    case "url": return done(first.body);
    case "cite": case "citep": case "citet": return math ? null : done(`[${first.body}]`);
    case "footnote": return math ? null : done(prefixed(" ", convert(first), (note) => `(${note.trim()})`));
    case "unicode": return done(character(first.body));
    case "textsuperscript": return done(/^\d+$/.test(first.body) ? raised(first.body) : convert(first));
    case "href": case "textcolor": {
      const second = argument(source, first.end);
      return done(convert(second), second);
    }
    case "mathbb": case "Bbb": return done(blackboard(first.body.trim()));
    case "operatorname": {
      const text = convert(first, formula);
      return text === null ? null : word(source, first.end, text, before);
    }
    case "sqrt": return source[end] === "[" ? null : done(prefixed("√", convert(first, formula)));
    case "frac": case "tfrac": case "dfrac": case "binom": {
      const second = argument(source, first.end);
      const [top, bottom] = [convert(first, formula), convert(second, formula)];
      if (top === null || bottom === null) return null;
      return done(name === "binom" ? `(${top} choose ${bottom})` : fraction(top, bottom, before), second);
    }
    case "pmod": return math ? done(prefixed(" ", convert(first), (n) => `(mod ${n})`)) : null;
    default: return MARKS.has(name) && math ? done(marked(convert(first), MARKS.get(name))) : null;
  }
}

function prefixed(sign, text, wrap = grouped) {
  return text === null ? null : sign + wrap(text);
}

function fraction(top, bottom, before) {
  // "2 1/2", because 21/2 is another number.
  return `${/[\p{L}\d)]$/u.test(before) ? " " : ""}${grouped(top)}/${grouped(bottom)}`;
}

const grouped = (text) => (/^[\p{L}\d.′]*$/u.test(text) ? text : `(${text})`);

function marked(letter, mark) {
  return letter !== null && [...letter].length === 1 ? (letter + mark).normalize("NFC") : null;
}

/** MathJax's \unicode{x2013}. ASCII is left alone: there is no reason to write it this way. */
function character(code) {
  const number = Number(/^x[0-9a-f]{2,5}$/i.test(code) ? `0${code}` : NaN);
  return number >= 0xa0 && number <= 0x10ffff && !(number >= 0xd800 && number <= 0xdfff) ? String.fromCodePoint(number) : null;
}

// Reading arguments

function skipSpace(source, i) {
  while (/\s/.test(source[i] ?? "")) i += 1;
  return i;
}

/** The balanced braces that start exactly at `i`, as { body, end }. */
function group(source, i) {
  if (source[i] !== "{") return null;
  let open = 0;
  for (let at = i; at < source.length; at += 1) {
    if (source[at] === "\\") at += 1;
    else if (source[at] === "{") open += 1;
    else if (source[at] === "}" && --open === 0) return { body: source.slice(i + 1, at), end: at + 1 };
  }
  return null;
}

/** What a command takes: a group, another command, or one character. */
function argument(source, from) {
  const i = skipSpace(source, from);
  if (i >= source.length || source[i] === "}" || source[i] === "$") return null;
  if (source[i] === "{") return group(source, i);
  if (source[i] !== "\\") return { body: String.fromCodePoint(source.codePointAt(i)), end: i + (source.codePointAt(i) > 0xffff ? 2 : 1) };
  const name = commandName(source, i);
  let end = i + 1 + name.length;
  if (!name) return null;
  // `x^\text{core}` and `\bar\mathbf{x}`: the inner command brings its own argument.
  if (STYLES.has(name) || MARKS.has(name) || name === "mathbb") end = argument(source, end)?.end ?? end;
  return { body: source.slice(i, end), end };
}
