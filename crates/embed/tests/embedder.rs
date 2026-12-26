//! Runs against a four-word model written to a temporary directory, so the tests
//! need neither a download nor a fixture file.

use std::{fs, path::Path};

use coldseek_core::Error;
use coldseek_embed::{Embedder, document_text};
use safetensors::{Dtype, tensor::TensorView};
use serde_json::json;
use tempfile::TempDir;

const MODEL_DIM: usize = 4;
/// Row order: [PAD], [UNK], cold, seek, zero, broken.
const ROWS: [[f32; MODEL_DIM]; 6] =
    [[0.0; 4], [9.0, 9.0, 9.0, 9.0], [3.0, 4.0, 12.0, 0.0], [0.0, 5.0, 0.0, 12.0], [0.0; 4], [f32::NAN, 1.0, 1.0, 1.0]];

fn write_model(dir: &Path) {
    let special = |id: u32, content: &str| {
        json!({"id": id, "content": content, "single_word": false, "lstrip": false,
               "rstrip": false, "normalized": false, "special": true})
    };
    let tokenizer = json!({
        "version": "1.0", "truncation": null, "padding": null,
        "added_tokens": [special(0, "[PAD]"), special(1, "[UNK]")],
        "normalizer": {"type": "BertNormalizer", "clean_text": true, "handle_chinese_chars": true,
                       "strip_accents": null, "lowercase": true},
        "pre_tokenizer": {"type": "BertPreTokenizer"},
        "post_processor": null, "decoder": null,
        "model": {"type": "WordPiece", "unk_token": "[UNK]", "continuing_subword_prefix": "##",
                  "max_input_chars_per_word": 100,
                  "vocab": {"[PAD]": 0, "[UNK]": 1, "cold": 2, "seek": 3, "zero": 4, "broken": 5}}
    });
    let bytes: Vec<u8> = ROWS.iter().flatten().flat_map(|x| x.to_le_bytes()).collect();
    let table = TensorView::new(Dtype::F32, vec![ROWS.len(), MODEL_DIM], &bytes).unwrap();
    fs::write(dir.join("model.safetensors"), safetensors::serialize([("embeddings", table)], &None).unwrap()).unwrap();
    fs::write(dir.join("tokenizer.json"), tokenizer.to_string()).unwrap();
    fs::write(dir.join("config.json"), json!({"normalize": true, "hidden_dim": MODEL_DIM}).to_string()).unwrap();
}

fn embedder(dim: usize) -> (TempDir, Embedder) {
    let dir = tempfile::tempdir().unwrap();
    write_model(dir.path());
    let embedder = Embedder::load(dir.path(), dim).unwrap();
    (dir, embedder)
}

fn texts(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn assert_close(got: &[f32], want: &[f32]) {
    assert_eq!(got.len(), want.len());
    assert!(got.iter().zip(want).all(|(g, w)| (g - w).abs() < 1e-6), "{got:?} is not {want:?}");
}

#[test]
fn full_width_vectors_are_unit_length() {
    let (_dir, embedder) = embedder(4);
    assert_eq!(embedder.dim(), 4);
    let out = embedder.encode(&texts(&["cold"])).unwrap();
    assert_close(&out[0], &[3.0 / 13.0, 4.0 / 13.0, 12.0 / 13.0, 0.0]);
}

#[test]
fn shorter_vectors_are_truncated_then_normalized_again() {
    let (_dir, embedder) = embedder(2);
    let out = embedder.encode(&texts(&["Cold", "seek", "cold seek"])).unwrap();
    assert_close(&out[0], &[0.6, 0.8]);
    assert_close(&out[1], &[0.0, 1.0]);
    let norm = (3.0_f32 * 3.0 + 9.0 * 9.0).sqrt();
    assert_close(&out[2], &[3.0 / norm, 9.0 / norm]);
}

#[test]
fn text_without_known_tokens_is_invalid_input() {
    let (_dir, embedder) = embedder(4);
    for text in ["", "   ", "\u{1f980}", "xylophone", "\0", "zero"] {
        let got = embedder.encode(&texts(&[text]));
        assert!(matches!(got, Err(Error::InvalidInput(_))), "{text:?} gave {got:?}");
    }
}

#[test]
fn a_nan_in_the_model_never_reaches_the_caller() {
    let (_dir, embedder) = embedder(4);
    assert!(matches!(embedder.encode(&texts(&["broken"])), Err(Error::InvalidInput(_))));
}

#[test]
fn a_batch_error_names_the_text_that_failed() {
    let (_dir, embedder) = embedder(4);
    let err = embedder.encode(&texts(&["cold", "seek", "???"])).unwrap_err();
    assert!(err.to_string().contains("text 2"), "{err}");
}

#[test]
fn unknown_words_do_not_dilute_known_ones() {
    let (_dir, embedder) = embedder(4);
    let out = embedder.encode(&texts(&["cold", "cold xylophone"])).unwrap();
    assert_close(&out[0], &out[1]);
}

#[test]
fn an_empty_batch_is_fine() {
    let (_dir, embedder) = embedder(4);
    assert!(embedder.encode(&[]).unwrap().is_empty());
}

#[test]
fn impossible_dimensions_are_rejected_at_load() {
    let dir = tempfile::tempdir().unwrap();
    write_model(dir.path());
    for dim in [0, 5] {
        assert!(matches!(Embedder::load(dir.path(), dim), Err(Error::InvalidInput(_))), "dim {dim}");
    }
}

#[test]
fn a_missing_or_damaged_model_is_an_error_and_not_a_download() {
    let dir = tempfile::tempdir().unwrap();
    // Looks like a Hugging Face repository name, which the crate would download by default.
    assert!(matches!(Embedder::load(Path::new("minishlab/blink-8M"), 4), Err(Error::NotFound(_))));
    assert!(matches!(Embedder::load(dir.path(), 4), Err(Error::NotFound(_))));
    write_model(dir.path());
    fs::write(dir.path().join("model.safetensors"), b"not a model").unwrap();
    assert!(matches!(Embedder::load(dir.path(), 4), Err(Error::Corrupt(_))));
}

#[test]
fn documents_are_embedded_as_title_then_text() {
    assert_eq!(document_text("Cold", "seek"), "Cold\nseek");
    assert_eq!(document_text("", "seek"), "seek");
}
