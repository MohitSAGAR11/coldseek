//! Attribute filters. `matches` is the reference semantics: the bitmap index in
//! the text crate must agree with it on every input, and is tested against it.

use serde::{Deserialize, Serialize};

use crate::{AttrValue, Attrs, Error, Result};

const MAX_DEPTH: usize = 8;
const MAX_NODES: usize = 128;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Filter {
    /// Equal, or for a list attribute, contains.
    Eq {
        attr: String,
        value: AttrValue,
    },
    /// Any of the values, with `Eq` semantics for each.
    In {
        attr: String,
        values: Vec<AttrValue>,
    },
    /// Inclusive integer range. Non-integers never match.
    Range {
        attr: String,
        gte: Option<i64>,
        lte: Option<i64>,
    },
    And(Vec<Filter>),
    Or(Vec<Filter>),
    Not(Box<Filter>),
}

impl Filter {
    /// Bounds depth and size, so a hostile request cannot exhaust the stack.
    pub fn validate(&self) -> Result<()> {
        fn walk(f: &Filter, depth: usize, nodes: &mut usize) -> Result<()> {
            *nodes += 1;
            if depth > MAX_DEPTH || *nodes > MAX_NODES {
                return Err(Error::invalid("filter is too deep or too large"));
            }
            match f {
                Filter::And(fs) | Filter::Or(fs) => fs.iter().try_for_each(|f| walk(f, depth + 1, nodes)),
                Filter::Not(f) => walk(f, depth + 1, nodes),
                Filter::In { values, .. } if values.len() > MAX_NODES => {
                    Err(Error::invalid("too many values in filter"))
                }
                _ => Ok(()),
            }
        }
        walk(self, 1, &mut 0)
    }

    /// Missing attributes match nothing, so `Not(Eq ..)` includes them.
    pub fn matches(&self, attrs: &Attrs) -> bool {
        match self {
            Self::Eq { attr, value } => attrs.get(attr).is_some_and(|have| eq(have, value)),
            Self::In { attr, values } => attrs.get(attr).is_some_and(|have| values.iter().any(|v| eq(have, v))),
            Self::Range { attr, gte, lte } => match attrs.get(attr) {
                Some(AttrValue::Int(n)) => gte.is_none_or(|g| *n >= g) && lte.is_none_or(|l| *n <= l),
                _ => false,
            },
            Self::And(fs) => fs.iter().all(|f| f.matches(attrs)),
            Self::Or(fs) => fs.iter().any(|f| f.matches(attrs)),
            Self::Not(f) => !f.matches(attrs),
        }
    }
}

fn eq(have: &AttrValue, want: &AttrValue) -> bool {
    match (have, want) {
        (AttrValue::List(items), AttrValue::Str(s)) => items.contains(s),
        _ => have == want,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paper() -> Attrs {
        Attrs::from([
            ("year".into(), AttrValue::Int(2024)),
            ("categories".into(), AttrValue::List(vec!["cs.DB".into(), "cs.IR".into()])),
        ])
    }
    fn cat(s: &str) -> Filter {
        Filter::Eq { attr: "categories".into(), value: AttrValue::Str(s.into()) }
    }

    #[test]
    fn list_equality_means_contains() {
        assert!(cat("cs.DB").matches(&paper()));
        assert!(!cat("math.CO").matches(&paper()));
    }

    #[test]
    fn range_is_inclusive_on_both_ends() {
        let r = |gte, lte| Filter::Range { attr: "year".into(), gte, lte }.matches(&paper());
        assert!(r(Some(2024), Some(2024)));
        assert!(!r(Some(2025), None));
        assert!(!r(None, Some(2023)));
    }

    #[test]
    fn missing_attribute_matches_nothing_but_not_includes_it() {
        assert!(!cat("cs.DB").matches(&Attrs::new()));
        assert!(Filter::Not(Box::new(cat("cs.DB"))).matches(&Attrs::new()));
    }

    /// Ignoring `gt` would return papers that the caller asked to leave out.
    #[test]
    fn a_misspelled_field_is_an_error() {
        let parse = |json| serde_json::from_str::<Filter>(json);
        assert!(parse(r#"{"range":{"attr":"year","gte":2020}}"#).is_ok());
        assert!(parse(r#"{"range":{"attr":"year","gt":2020}}"#).is_err());
        assert!(parse(r#"{"eq":{"attr":"year","value":2020,"not":true}}"#).is_err());
    }

    #[test]
    fn deep_filters_are_rejected() {
        let deep = (0..20).fold(cat("x"), |f, _| Filter::Not(Box::new(f)));
        assert!(matches!(deep.validate(), Err(Error::InvalidInput(_))));
        assert!(cat("x").validate().is_ok());
    }
}
