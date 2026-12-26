//! Finds realistic filters that keep about a given share of the documents.

use std::collections::HashMap;

use coldseek_core::{AttrValue, Attrs, Filter};
use serde::Serialize;

/// Things a visitor could pick on the page: a category, a year, or both.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Candidate {
    Category(String),
    Year(i64),
    CategoryInYear(String, i64),
}

impl Candidate {
    fn filter(&self) -> Filter {
        let category = |c: &String| Filter::Eq { attr: "categories".into(), value: AttrValue::Str(c.clone()) };
        let year = |y: &i64| Filter::Eq { attr: "year".into(), value: AttrValue::Int(*y) };
        match self {
            Self::Category(c) => category(c),
            Self::Year(y) => year(y),
            Self::CategoryInYear(c, y) => Filter::And(vec![category(c), year(y)]),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PickedFilter {
    pub wanted_selectivity: f64,
    /// What the filter really keeps, which is never exactly what was asked for.
    pub selectivity: f64,
    pub matching: u64,
    pub filter: Filter,
}

/// Counts every candidate while documents stream past.
#[derive(Default)]
pub struct FilterCounts {
    total: u64,
    counts: HashMap<Candidate, u64>,
}

impl FilterCounts {
    pub fn add(&mut self, attrs: &Attrs) {
        self.total += 1;
        let year = match attrs.get("year") {
            Some(AttrValue::Int(y)) => Some(*y),
            _ => None,
        };
        let categories: &[String] = match attrs.get("categories") {
            Some(AttrValue::List(c)) => c,
            _ => &[],
        };
        let mut found: Vec<Candidate> = year.map(Candidate::Year).into_iter().collect();
        for category in categories {
            found.push(Candidate::Category(category.clone()));
            found.extend(year.map(|y| Candidate::CategoryInYear(category.clone(), y)));
        }
        for candidate in found {
            *self.counts.entry(candidate).or_default() += 1;
        }
    }

    /// The candidate closest to the wanted share, measured as a ratio, so 0.05%
    /// and 0.2% are equally far from 0.1%.
    pub fn closest(&self, wanted: f64) -> Option<PickedFilter> {
        let share = |count: u64| count as f64 / self.total as f64;
        let distance = |count: u64| (share(count) / wanted).ln().abs();
        let (candidate, count) =
            self.counts.iter().min_by(|a, b| distance(*a.1).total_cmp(&distance(*b.1)).then(a.0.cmp(b.0)))?;
        Some(PickedFilter {
            wanted_selectivity: wanted,
            selectivity: share(*count),
            matching: *count,
            filter: candidate.filter(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paper(year: i64, categories: &[&str]) -> Attrs {
        let categories = categories.iter().map(|c| c.to_string()).collect();
        Attrs::from([("year".into(), AttrValue::Int(year)), ("categories".into(), AttrValue::List(categories))])
    }

    /// 1000 papers: 100 in cs.DB, 10 in math.CO, one of those from 1999.
    fn papers() -> Vec<Attrs> {
        (0..1000)
            .map(|i| match i {
                0 => paper(1999, &["math.CO"]),
                1..10 => paper(2024, &["math.CO", "cs.LG"]),
                10..110 => paper(2023, &["cs.DB", "cs.LG"]),
                _ => paper(2024, &["cs.LG"]),
            })
            .collect()
    }

    fn counts() -> FilterCounts {
        let mut counts = FilterCounts::default();
        papers().iter().for_each(|p| counts.add(p));
        counts
    }

    #[test]
    fn picks_the_filter_nearest_to_each_target() {
        for (wanted, matching) in [(0.1, 100), (0.01, 10), (0.001, 1)] {
            let picked = counts().closest(wanted).unwrap();
            assert_eq!(picked.matching, matching, "{wanted}");
            assert!((picked.selectivity - wanted).abs() < 1e-9);
        }
    }

    #[test]
    fn the_count_agrees_with_what_the_filter_matches() {
        for wanted in [0.5, 0.1, 0.05, 0.01, 0.001] {
            let picked = counts().closest(wanted).unwrap();
            let matched = papers().iter().filter(|p| picked.filter.matches(p)).count();
            assert_eq!(picked.matching, matched as u64);
        }
    }

    #[test]
    fn equal_candidates_are_chosen_the_same_way_every_time() {
        let first = counts().closest(0.1).unwrap().filter;
        assert!((0..20).all(|_| counts().closest(0.1).unwrap().filter == first));
    }

    #[test]
    fn no_documents_means_no_filter() {
        assert!(FilterCounts::default().closest(0.1).is_none());
    }
}
