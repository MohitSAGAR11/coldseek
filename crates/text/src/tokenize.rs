//! Text to terms. Documents and queries go through the same code, because a
//! term split differently on the two sides can never match.
//!
//! Rules, chosen for scientific abstracts:
//! - Lowercase, fold accents, and split on anything that is not a letter or a
//!   digit. Scripts written without spaces therefore become one long term.
//! - A hyphenated compound gives its parts. If authors also write it closed up
//!   ("GPT-4", "k-means", "non-linear"), it gives the closed form too. Doing
//!   that for every compound would bloat the dictionary with "graphbased".
//! - Decimals stay whole, so "3.5" is not a 3 and a 5.
//! - LaTeX markup disappears and Greek letters are spelled out (see `latex`).
//! - Function words go and plurals fold onto singulars (see `stem`).

use crate::{latex, stem};

/// Longer terms are cut. Nobody types one, and one length byte is then enough
/// in the dictionary.
pub(crate) const MAX_TERM_BYTES: usize = 48;

/// First halves that are written both with a hyphen and without.
const PREFIXES: [&str; 24] = [
    "anti", "auto", "bi", "co", "de", "hyper", "inter", "intra", "macro", "meta", "micro", "multi", "nano", "non",
    "over", "post", "pre", "pseudo", "re", "semi", "sub", "super", "un", "under",
];
const MAX_COMPOUND_PARTS: usize = 3;

/// Lowercased terms in order, duplicates kept. The one tokenizer used for
/// documents and queries alike.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for_each_term(text, |term| out.push(term.to_owned()));
    out
}

/// As `tokenize`, without allocating a string per term.
pub(crate) fn for_each_term(text: &str, mut emit: impl FnMut(&str)) {
    let mut words = Words { rest: text };
    let mut compound = Compound::default();
    let mut word = String::with_capacity(MAX_TERM_BYTES);
    while let Some(hyphenated) = words.next(&mut word) {
        compound.push(&word);
        emit_word(&mut word, &mut emit);
        if !hyphenated {
            if compound.is_written_closed() {
                emit_word(&mut compound.joined, &mut emit);
            }
            compound.clear();
        }
    }
}

fn emit_word(word: &mut String, emit: &mut impl FnMut(&str)) {
    if !stem::is_stopword(word) {
        stem::fold_plural(word);
        emit(word);
    }
}

/// Words joined by hyphens so far.
#[derive(Default)]
struct Compound {
    joined: String,
    parts: usize,
    first: usize,
    last: usize,
}

impl Compound {
    fn push(&mut self, word: &str) {
        self.last = self.joined.len();
        push_bounded(&mut self.joined, word);
        self.parts += 1;
        if self.parts == 1 {
            self.first = self.joined.len();
        }
    }

    fn clear(&mut self) {
        self.joined.clear();
        self.parts = 0;
    }

    fn is_written_closed(&self) -> bool {
        if !(2..=MAX_COMPOUND_PARTS).contains(&self.parts) {
            return false;
        }
        let (first, last) = (&self.joined[..self.first], &self.joined[self.last..]);
        let starts_with_digit = |s: &str| s.starts_with(|c: char| c.is_ascii_digit());
        if starts_with_digit(first) {
            // "3-D", but not "1990-1995" or "2-dimensional".
            return last.len() == 1 && !starts_with_digit(last);
        }
        first.chars().count() == 1 || PREFIXES.contains(&first) || starts_with_digit(last)
    }
}

/// Appends as much as fits, cutting between characters.
fn push_bounded(word: &mut String, more: &str) {
    for c in more.chars() {
        if word.len() + c.len_utf8() > MAX_TERM_BYTES {
            return;
        }
        word.push(c);
    }
}

struct Words<'a> {
    rest: &'a str,
}

impl Words<'_> {
    /// Reads the next word into `word`. `Some(true)` means a hyphen ties it to
    /// the word after it, `None` that the text has ended.
    fn next(&mut self, word: &mut String) -> Option<bool> {
        word.clear();
        // A spelled-out Greek letter takes digits ("beta2") but no letters.
        let mut greek = false;
        while let Some(c) = self.rest.chars().next() {
            if let Some(name) = self.greek_at(c) {
                if !word.is_empty() {
                    return Some(false);
                }
                let (name, len) = name;
                self.advance(len);
                if let Some(name) = name {
                    word.push_str(name);
                    greek = true;
                }
                continue;
            }
            if greek && c.is_alphabetic() {
                return Some(false);
            }
            if self.take_word_part(c, word) {
                continue;
            }
            self.advance(c.len_utf8());
            if !word.is_empty() {
                return Some(is_hyphen(c) && self.rest.starts_with(starts_word));
            }
        }
        (!word.is_empty()).then_some(false)
    }

    /// A Greek letter in either notation, or a markup command (no name).
    fn greek_at(&self, c: char) -> Option<(Option<&'static str>, usize)> {
        match c {
            '\\' if latex::accent(self.rest).is_none() => latex::command(self.rest),
            _ if c.is_ascii() => None,
            _ => latex::greek_letter(c).map(|name| (Some(name), c.len_utf8())),
        }
    }

    /// Consumes whatever continues the current word. False if nothing does.
    fn take_word_part(&mut self, c: char, word: &mut String) -> bool {
        if c.is_ascii_alphanumeric() {
            push_bounded(word, c.to_ascii_lowercase().encode_utf8(&mut [0; 4]));
            self.advance(1);
            return true;
        }
        if let '\\' | '{' = c
            && let Some((letters, len)) = latex::accent(self.rest)
        {
            push_bounded(word, &letters.to_ascii_lowercase());
            self.advance(len);
            return true;
        }
        if word.is_empty() && !c.is_alphanumeric() {
            return false;
        }
        match c {
            '}' | '$' | '_' => {
                let Some((digits, len)) = latex::subscript(self.rest) else { return false };
                push_bounded(word, digits);
                self.advance(len);
                true
            }
            '.' => {
                let digit = |b: Option<&u8>| b.is_some_and(u8::is_ascii_digit);
                let decimal = digit(word.as_bytes().last()) && digit(self.rest.as_bytes().get(1));
                if decimal {
                    push_bounded(word, ".");
                    self.advance(1);
                }
                decimal
            }
            '\'' | '’' => self.take_possessive(c),
            // Combining accents and soft hyphens sit inside words.
            '\u{300}'..='\u{36f}' | '\u{ad}' => {
                self.advance(c.len_utf8());
                true
            }
            _ if c.is_alphanumeric() => {
                push_folded(word, c);
                self.advance(c.len_utf8());
                true
            }
            _ => false,
        }
    }

    /// Drops the "'s" of "Newton's".
    fn take_possessive(&mut self, quote: char) -> bool {
        let after = &self.rest[quote.len_utf8()..];
        let possessive = after.starts_with(['s', 'S']) && !after[1..].starts_with(char::is_alphanumeric);
        if possessive {
            self.advance(quote.len_utf8() + 1);
        }
        possessive
    }

    fn advance(&mut self, bytes: usize) {
        self.rest = &self.rest[bytes..];
    }
}

fn starts_word(c: char) -> bool {
    c.is_alphanumeric() || c == '\\'
}

/// The hyphen, its Unicode variants, and the en dash of "Bose–Einstein".
fn is_hyphen(c: char) -> bool {
    matches!(c, '-' | '\u{2010}' | '\u{2011}' | '\u{2013}')
}

fn push_folded(word: &mut String, c: char) {
    for lower in c.to_lowercase() {
        match latex::fold(lower) {
            Some(plain) => push_bounded(word, plain),
            // Lowercasing can itself produce a combining accent, as for 'İ'.
            None if lower.is_alphanumeric() => push_bounded(word, lower.encode_utf8(&mut [0; 4])),
            None => {}
        }
    }
}
