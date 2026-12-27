//! Damaged bytes must surface as `Error::Corrupt`: never a panic or a wrong answer.

mod common;

use coldseek_core::{ContainerWriter, Error, FileRef, container::kind};
use coldseek_vector::{BuildParams, BuiltVectors, Matrix, SearchParams, build};
use common::{Topics, file_ref, reopen};
use proptest::prelude::*;

const ALL: SearchParams = SearchParams { k: 400, probes: usize::MAX, rerank: usize::MAX };

fn sample() -> (Matrix, BuiltVectors) {
    common::limit_threads();
    let vectors = Topics::new(4, 24, 1).sample(400, 2);
    let built = build(&vectors, &BuildParams::default()).unwrap();
    (vectors, built)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().build().unwrap()
}

/// Opens the bytes and runs a search that reads every block.
fn read_everything(bytes: Vec<u8>, vectors: &Matrix, built: &BuiltVectors) -> Result<usize, Error> {
    runtime().block_on(async {
        let (blobs, index) = reopen(bytes, &file_ref(built)).await;
        let out = index?.search(&blobs, &blobs, vectors.row(0), &ALL, None).await?;
        Ok(out.hits.len())
    })
}

#[test]
fn undamaged_bytes_read_back_every_row() {
    let (vectors, built) = sample();
    assert_eq!(read_everything(built.file.bytes.to_vec(), &vectors, &built).unwrap(), 400);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    #[test]
    fn any_flipped_byte_is_reported(position in any::<proptest::sample::Index>(), flip in 1u8..=255) {
        let (vectors, built) = {
            static ONCE: std::sync::OnceLock<(Matrix, BuiltVectors)> = std::sync::OnceLock::new();
            ONCE.get_or_init(sample)
        };
        let mut bytes = built.file.bytes.to_vec();
        let at = position.index(bytes.len());
        bytes[at] ^= flip;
        let result = read_everything(bytes, vectors, built);
        prop_assert!(matches!(result, Err(Error::Corrupt(_))), "byte {at}: {result:?}");
    }
}

#[test]
fn swapped_records_are_reported_even_though_each_one_is_intact() {
    let (vectors, built) = sample();
    let bytes = &built.file.bytes;
    // The file ends with one record per row: scale, 24 dimensions padded to 64, checksum.
    let record = 4 + 64 + 4;
    let split = bytes.len() - record;
    let mut swapped = bytes.to_vec();
    swapped[split - record..split].copy_from_slice(&bytes[split..]);
    swapped[split..].copy_from_slice(&bytes[split - record..split]);
    assert_ne!(swapped, bytes[..]);
    assert!(matches!(read_everything(swapped, &vectors, &built), Err(Error::Corrupt(_))));
}

#[test]
fn truncated_files_are_reported() {
    let (vectors, built) = sample();
    let len = built.file.bytes.len();
    for keep in [0, 1, 100, built.file.hot_len as usize - 1, built.file.hot_len as usize, len - 1] {
        let result = read_everything(built.file.bytes[..keep].to_vec(), &vectors, &built);
        assert!(matches!(result, Err(Error::Corrupt(_))), "kept {keep} of {len}: {result:?}");
    }
}

#[test]
fn a_manifest_that_disagrees_with_the_file_is_reported() {
    let (_, built) = sample();
    let mut reference = file_ref(&built);
    reference.len -= 1;
    let (_, index) = runtime().block_on(reopen(built.file.bytes.to_vec(), &reference));
    assert!(matches!(index.err(), Some(Error::Corrupt(_))));
}

#[test]
fn a_file_in_an_older_format_is_refused_by_name() {
    // Version 1 had no version number: its header was dimensions, rows and clusters.
    let header: Vec<u8> = [16u32, 0, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
    let file = ContainerWriter::new(kind::VECTORS)
        .hot(1, header)
        .hot(2, vec![0; 24])
        .hot(3, vec![])
        .hot(4, vec![])
        .cold(5, vec![])
        .cold(6, vec![])
        .finish();
    let reference = FileRef { key: common::KEY.into(), len: file.bytes.len() as u64, hot_len: file.hot_len };
    let (_, index) = runtime().block_on(reopen(file.bytes.to_vec(), &reference));
    let error = index.err().expect("version 1 must not open").to_string();
    assert!(error.contains("version"), "{error}");
}

proptest! {
    /// Checksums only catch damage. A file written by a buggy builder passes them.
    #[test]
    fn nonsense_with_valid_checksums_never_panics(
        version in prop_oneof![9 => Just(2u32), 1 => any::<u32>()],
        shape in proptest::collection::vec(prop_oneof![0u32..4, any::<u32>()], 2..5),
        table in proptest::collection::vec(prop_oneof![0u32..4, any::<u32>()], 0..9),
        lens in proptest::array::uniform4(0usize..200),
    ) {
        let bytes = |v: &[u32]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        let header = [&[version], &shape[..]].concat();
        let file = ContainerWriter::new(kind::VECTORS)
            .hot(1, bytes(&header))
            .hot(2, vec![1; lens[0] / 50 * 24])
            .hot(3, vec![0; lens[1]])
            .hot(4, bytes(&table))
            .cold(5, vec![2; lens[2]])
            .cold(6, vec![3; lens[3]])
            .finish();
        let reference = FileRef { key: common::KEY.into(), len: file.bytes.len() as u64, hot_len: file.hot_len };
        runtime().block_on(async {
            let (blobs, index) = reopen(file.bytes.to_vec(), &reference).await;
            if let Ok(index) = index {
                let dim = shape[0] as usize;
                let query = vec![1.0 / (dim.max(1) as f32).sqrt(); dim];
                let _ = index.search(&blobs, &blobs, &query, &ALL, None).await;
            }
        });
    }
}
