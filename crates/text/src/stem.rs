//! Function words and plural folding.
//!
//! Function words are dropped because each would cost a posting per document,
//! for a score close to zero. A query made only of them finds nothing by
//! keyword, which the vector half of a hybrid search covers.
//!
//! Stemming only folds plurals (Harman's "S" stemmer with a few irregulars).
//! Stronger stemmers merge terms that science keeps apart, such as "universal"
//! and "universe", and matching by meaning is the vector index's job.

pub(crate) fn is_stopword(word: &str) -> bool {
    matches!(
        word,
        "a" | "also"
            | "an"
            | "and"
            | "are"
            | "as"
            | "at"
            | "be"
            | "been"
            | "but"
            | "by"
            | "can"
            | "could"
            | "did"
            | "do"
            | "does"
            | "for"
            | "from"
            | "had"
            | "has"
            | "have"
            | "how"
            | "if"
            | "in"
            | "into"
            | "is"
            | "it"
            | "its"
            | "may"
            | "no"
            | "not"
            | "of"
            | "on"
            | "or"
            | "our"
            | "should"
            | "so"
            | "such"
            | "than"
            | "that"
            | "the"
            | "their"
            | "them"
            | "then"
            | "there"
            | "these"
            | "they"
            | "this"
            | "those"
            | "to"
            | "was"
            | "we"
            | "were"
            | "what"
            | "when"
            | "where"
            | "which"
            | "while"
            | "who"
            | "why"
            | "will"
            | "with"
            | "would"
    )
}

const IRREGULAR: [(&str, &str); 12] = [
    ("analyses", "analysis"),
    ("automata", "automaton"),
    ("axes", "axis"),
    ("criteria", "criterion"),
    ("hypotheses", "hypothesis"),
    ("indices", "index"),
    ("matrices", "matrix"),
    ("phenomena", "phenomenon"),
    ("simplices", "simplex"),
    ("spectra", "spectrum"),
    ("vertices", "vertex"),
    ("vortices", "vortex"),
];

/// Words this short are more often names and abbreviations than plurals.
const MIN_PLURAL: usize = 4;

/// Folds a plural onto its singular, in place. Terms with digits or non-ASCII
/// letters are identifiers or names, and stay as they are.
pub(crate) fn fold_plural(word: &mut String) {
    if word.len() < MIN_PLURAL || !word.bytes().all(|b| b.is_ascii_lowercase()) {
        return;
    }
    if let Some((_, singular)) = IRREGULAR.iter().find(|(plural, _)| plural == word) {
        word.replace_range(.., singular);
    } else if word.ends_with("ies") && word.len() > MIN_PLURAL {
        word.truncate(word.len() - 3);
        word.push('y');
    } else if ["xes", "shes", "sses"].iter().any(|end| word.ends_with(end)) {
        word.truncate(word.len() - 2);
    } else if word.ends_with('s') && !["ss", "us", "is"].iter().any(|end| word.ends_with(end)) {
        word.truncate(word.len() - 1);
    }
    // "caches" and "approaches" have lost only their "s" here. Dropping the "e"
    // from the singular "cache" as well makes every form meet.
    if word.ends_with("che") {
        word.truncate(word.len() - 1);
    }
}
