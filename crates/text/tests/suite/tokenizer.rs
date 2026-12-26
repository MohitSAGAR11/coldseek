use coldseek_text::tokenize;
use proptest::prelude::*;

fn check(text: &str, expected: &[&str]) {
    assert_eq!(tokenize(text), expected, "tokens of {text:?}");
}

/// Both spellings must share at least one term, or one never finds the other.
fn meet(a: &str, b: &str) {
    let (left, right) = (tokenize(a), tokenize(b));
    assert!(left.iter().any(|t| right.contains(t)), "{a:?} -> {left:?} and {b:?} -> {right:?} share nothing");
}

#[test]
fn lowercases_splits_and_keeps_duplicates() {
    check("Graph search, GRAPH Search!", &["graph", "search", "graph", "search"]);
}

#[test]
fn drops_function_words() {
    check("The theory of the graph", &["theory", "graph"]);
    check("what is this", &[]);
}

#[test]
fn hyphenated_words_are_found_by_their_parts() {
    check("graph-based", &["graph", "based"]);
    check("state-of-the-art", &["state", "art"]);
}

#[test]
fn compounds_written_both_ways_meet() {
    check("covid-19", &["covid", "19", "covid19"]);
    check("GPT-4", &["gpt", "4", "gpt4"]);
    check("gpt-3.5", &["gpt", "3.5", "gpt3.5"]);
    meet("GPT4", "gpt-4");
    meet("autoencoder", "auto-encoders");
    meet("nonlinear", "non-linear");
    meet("kmeans", "k-means");
    meet("3D", "3-D");
    meet("ResNet50", "ResNet-50");
}

#[test]
fn identifiers_and_formulas_stay_whole() {
    check("H2O", &["h2o"]);
    check("H$_2$O", &["h2o"]);
    check("$H_2$O and MoS$_{2}$", &["h2o", "mos2"]);
    check("H₂O", &["h2o"]);
    check("arXiv 1706.03762", &["arxiv", "1706.03762"]);
}

#[test]
fn latex_and_unicode_greek_agree() {
    check("$\\alpha$", &["alpha"]);
    check("α", &["alpha"]);
    check("$\\Lambda$CDM", &["lambda", "cdm"]);
    check("ΛCDM", &["lambda", "cdm"]);
    check("$\\varepsilon$", &["epsilon"]);
    check("$\\beta_2$", &["beta2"]);
}

#[test]
fn latex_markup_is_not_a_word() {
    check("$\\mathcal{O}(n \\log n)$", &["o", "n", "n"]);
    check("\\emph{sparse} \\left( x \\right)", &["sparse", "x"]);
}

#[test]
fn accents_fold_in_every_notation() {
    for spelling in ["Schrödinger", "Schro\u{308}dinger", "Schr\\\"odinger", "Schr\\\"{o}dinger", "Schr{\\\"o}dinger"]
    {
        check(spelling, &["schrodinger"]);
    }
    assert_eq!(tokenize("Erd\\H{o}s Poincar\\'e S{\\o}rensen Weiß"), tokenize("Erdos Poincare Sorensen Weiss"));
}

#[test]
fn plurals_meet_their_singular() {
    for (one, many) in [
        ("network", "networks"),
        ("query", "queries"),
        ("index", "indexes"),
        ("index", "indices"),
        ("matrix", "matrices"),
        ("class", "classes"),
        ("cache", "caches"),
        ("approach", "approaches"),
        ("size", "sizes"),
        ("LLM", "LLMs"),
        ("spectrum", "spectra"),
    ] {
        assert_eq!(tokenize(one), tokenize(many), "{one} / {many}");
    }
}

#[test]
fn stemming_leaves_words_that_only_look_plural() {
    check("gauss analysis virus gas Newton's", &["gauss", "analysis", "virus", "gas", "newton"]);
}

#[test]
fn token_length_is_bounded_even_for_wide_characters() {
    for text in ["a".repeat(10_000), "é".repeat(10_000), "漢".repeat(10_000)] {
        let tokens = tokenize(&text);
        assert_eq!(tokens.len(), 1);
        assert!(tokens[0].len() <= 48);
    }
}

fn messy() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        any::<String>(),
        "[a-zA-Z0-9]{0,6}",
        "[\\\\{}$_^'\"~.\\-]{1,4}",
        "[αΛςµéßøİǅﬁ₂²漢\u{308}\u{ad}]{1,3}",
        Just("\\H{o}".to_owned()),
        Just("$_{2".to_owned()),
    ];
    proptest::collection::vec(piece, 0..12).prop_map(|p| p.concat())
}

proptest! {
    #[test]
    fn any_input_gives_bounded_lowercase_tokens(text in messy()) {
        for token in tokenize(&text) {
            prop_assert!(!token.is_empty() && token.len() <= 48, "{:?}", token);
            prop_assert_eq!(token.to_lowercase(), token);
        }
    }

    #[test]
    fn case_never_matters_for_ascii(text in "[a-zA-Z0-9 .,'-]{0,60}") {
        prop_assert_eq!(tokenize(&text.to_uppercase()), tokenize(&text.to_lowercase()));
    }
}
