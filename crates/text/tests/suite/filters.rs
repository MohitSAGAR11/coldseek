use coldseek_core::{AttrValue, Attrs, Filter};
use coldseek_text::{FilterIndex, build_filters};
use proptest::prelude::*;
use roaring::RoaringBitmap;

use crate::common::store;

async fn filter_index(rows: &[Attrs]) -> FilterIndex {
    let (blobs, file) = store(&build_filters(rows).unwrap());
    FilterIndex::open(&blobs, &file).await.unwrap()
}

fn expected(rows: &[Attrs], filter: &Filter) -> RoaringBitmap {
    rows.iter().zip(0u32..).filter(|(attrs, _)| filter.matches(attrs)).map(|(_, row)| row).collect()
}

fn int(n: i64) -> AttrValue {
    AttrValue::Int(n)
}
fn text(s: &str) -> AttrValue {
    AttrValue::Str(s.into())
}
fn list(items: &[&str]) -> AttrValue {
    AttrValue::List(items.iter().map(|s| (*s).to_owned()).collect())
}
fn eq(value: AttrValue) -> Filter {
    Filter::Eq { attr: "x".into(), value }
}

/// One attribute holding every type in turn, and two rows without it.
fn mixed_rows() -> Vec<Attrs> {
    let values = [
        int(5),
        text("5"),
        list(&["5"]),
        list(&["a", "b"]),
        list(&["b", "a"]),
        list(&["a", "a"]),
        list(&[]),
        text("a"),
    ];
    let with = values.into_iter().map(|v| Attrs::from([("x".to_owned(), v)]));
    with.chain([Attrs::new(), Attrs::from([("other".to_owned(), int(5))])]).collect()
}

#[tokio::test]
async fn equality_keeps_types_and_list_order_apart() {
    let rows = mixed_rows();
    let index = filter_index(&rows).await;
    for (filter, want) in [
        (eq(int(5)), vec![0]),
        (eq(text("5")), vec![1, 2]),
        (eq(text("a")), vec![3, 4, 5, 7]),
        (eq(list(&["a", "b"])), vec![3]),
        (eq(list(&["a", "a"])), vec![5]),
        (eq(list(&["a"])), vec![]),
        (eq(list(&[])), vec![6]),
        (eq(list(&["zzz"])), vec![]),
        (Filter::In { attr: "x".into(), values: vec![int(5), text("5"), list(&["b", "a"])] }, vec![0, 1, 2, 4]),
        (Filter::In { attr: "x".into(), values: vec![] }, vec![]),
        (Filter::Range { attr: "x".into(), gte: None, lte: None }, vec![0]),
        (Filter::Not(Box::new(eq(text("a")))), vec![0, 1, 2, 6, 8, 9]),
        (Filter::And(vec![]), (0..10).collect()),
        (Filter::Or(vec![]), vec![]),
        (Filter::Eq { attr: "nowhere".into(), value: int(5) }, vec![]),
    ] {
        assert_eq!(index.eval(&filter).iter().collect::<Vec<_>>(), want, "{filter:?}");
        assert_eq!(expected(&rows, &filter).iter().collect::<Vec<_>>(), want, "reference disagrees: {filter:?}");
    }
}

#[tokio::test]
async fn ranges_are_exact_at_the_ends_of_the_integer_type() {
    let values = [i64::MIN, i64::MIN + 1, -1, 0, 1, i64::MAX - 1, i64::MAX];
    let rows: Vec<Attrs> = values.iter().map(|n| Attrs::from([("x".to_owned(), int(*n))])).collect();
    let index = filter_index(&rows).await;
    let bounds = values.iter().map(|v| Some(*v)).chain([None, Some(-100), Some(100)]);
    for gte in bounds.clone() {
        for lte in bounds.clone() {
            let filter = Filter::Range { attr: "x".into(), gte, lte };
            assert_eq!(index.eval(&filter), expected(&rows, &filter), "{gte:?}..={lte:?}");
        }
    }
}

#[tokio::test]
async fn ranges_agree_when_every_row_has_its_own_value() {
    let rows: Vec<Attrs> =
        (0..5000i64).map(|i| Attrs::from([("t".to_owned(), int((i * 7919) % 5003 * 1000))])).collect();
    let index = filter_index(&rows).await;
    for (gte, lte) in [(0, 0), (1000, 2_500_000), (999, 1001), (4_000_000, 9_000_000), (10, 5)] {
        let filter = Filter::Range { attr: "t".into(), gte: Some(gte), lte: Some(lte) };
        assert_eq!(index.eval(&filter), expected(&rows, &filter));
    }
}

#[tokio::test]
async fn no_rows_and_no_attributes_are_fine() {
    let empty = filter_index(&[]).await;
    assert!(empty.eval(&Filter::Not(Box::new(eq(int(1))))).is_empty());
    let bare = filter_index(&[Attrs::new(), Attrs::new()]).await;
    assert_eq!(bare.eval(&Filter::Not(Box::new(eq(int(1))))).len(), 2);
    assert!(bare.memory_bytes() > 0);
}

fn value() -> impl Strategy<Value = AttrValue> {
    let word = prop_oneof![Just("a"), Just("b"), Just("c"), Just("1"), Just("")].prop_map(str::to_owned);
    prop_oneof![
        prop_oneof![-3i64..4, Just(i64::MIN), Just(i64::MAX)].prop_map(AttrValue::Int),
        word.clone().prop_map(AttrValue::Str),
        proptest::collection::vec(word, 0..4).prop_map(AttrValue::List),
    ]
}

fn name() -> impl Strategy<Value = String> {
    prop_oneof![Just("x"), Just("y"), Just("z"), Just("")].prop_map(str::to_owned)
}

fn filter() -> impl Strategy<Value = Filter> {
    let bound = || proptest::option::of(-4i64..5);
    let leaf = prop_oneof![
        (name(), value()).prop_map(|(attr, value)| Filter::Eq { attr, value }),
        (name(), proptest::collection::vec(value(), 0..4)).prop_map(|(attr, values)| Filter::In { attr, values }),
        (name(), bound(), bound()).prop_map(|(attr, gte, lte)| Filter::Range { attr, gte, lte }),
    ];
    leaf.prop_recursive(4, 24, 4, |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 0..4).prop_map(Filter::And),
            proptest::collection::vec(inner.clone(), 0..4).prop_map(Filter::Or),
            inner.prop_map(|f| Filter::Not(Box::new(f))),
        ]
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    #[test]
    fn bitmaps_agree_with_the_reference_on_every_row(
        // Tiled past 64 rows, so both row-set encodings are exercised.
        rows in proptest::collection::vec(proptest::collection::btree_map(name(), value(), 0..4), 0..30),
        copies in 1usize..8,
        filters in proptest::collection::vec(filter(), 1..12),
    ) {
        let rows: Vec<Attrs> = std::iter::repeat_n(rows, copies).flatten().collect();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let index = rt.block_on(filter_index(&rows));
        for filter in &filters {
            prop_assert_eq!(index.eval(filter), expected(&rows, filter), "{:?}", filter);
        }
    }
}
