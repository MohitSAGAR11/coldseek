//! Turns one line of the arXiv metadata snapshot into a document.

use std::borrow::Cow;

use chrono::{Datelike, NaiveDate};
use coldseek_core::{
    AttrValue, Attrs,
    types::{MAX_ID_BYTES, MAX_TEXT_BYTES, MAX_TITLE_BYTES},
};
use serde::{Deserialize, Serialize};

use crate::corpus::DocRow;

#[derive(Deserialize)]
struct Raw<'a> {
    #[serde(borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    title: Option<Cow<'a, str>>,
    #[serde(borrow, rename = "abstract")]
    text: Option<Cow<'a, str>>,
    #[serde(borrow)]
    categories: Option<Cow<'a, str>>,
    #[serde(borrow)]
    versions: Option<Vec<Version<'a>>>,
}

#[derive(Deserialize)]
struct Version<'a> {
    #[serde(borrow)]
    version: Option<Cow<'a, str>>,
    #[serde(borrow)]
    created: Option<Cow<'a, str>>,
}

/// Why a record was left out. Counted and written to the metadata file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reject {
    InvalidJson,
    MissingId,
    MissingTitle,
    MissingAbstract,
    MissingCategories,
    MissingFirstVersion,
    UnreadableDate,
    TooLarge,
}

pub fn parse_record(line: &[u8]) -> Result<DocRow, Reject> {
    let raw: Raw = serde_json::from_slice(line).map_err(|_| Reject::InvalidJson)?;
    let id = cleaned(raw.id).ok_or(Reject::MissingId)?;
    let title = cleaned(raw.title).ok_or(Reject::MissingTitle)?;
    let text = cleaned(raw.text).ok_or(Reject::MissingAbstract)?;
    let categories = cleaned(raw.categories).ok_or(Reject::MissingCategories)?;
    let created = first_version_date(raw.versions.as_deref().unwrap_or_default())?;
    if id.len() > MAX_ID_BYTES || title.len() > MAX_TITLE_BYTES || text.len() > MAX_TEXT_BYTES {
        return Err(Reject::TooLarge);
    }
    Ok(DocRow { id, title, text, attrs: attributes(&categories, created) })
}

fn attributes(categories: &str, created: NaiveDate) -> Attrs {
    let categories: Vec<String> = categories.split(' ').map(str::to_owned).collect();
    // arXiv lists the primary category first.
    let primary = categories[0].clone();
    Attrs::from([
        ("year".into(), AttrValue::Int(created.year().into())),
        ("month".into(), AttrValue::Int(created.month().into())),
        ("primary".into(), AttrValue::Str(primary)),
        ("categories".into(), AttrValue::List(categories)),
    ])
}

/// Every run of whitespace or control characters becomes one space. The source
/// wraps lines at 80 columns, which means nothing here. LaTeX is left alone.
fn cleaned(field: Option<Cow<str>>) -> Option<String> {
    let field = field?;
    let mut out = String::with_capacity(field.len());
    for word in field.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    (!out.is_empty()).then_some(out)
}

fn first_version_date(versions: &[Version]) -> Result<NaiveDate, Reject> {
    let first = versions
        .iter()
        .find(|v| v.version.as_deref() == Some("v1"))
        .or(versions.first())
        .ok_or(Reject::MissingFirstVersion)?;
    first.created.as_deref().and_then(parse_date).ok_or(Reject::UnreadableDate)
}

/// Reads the date in "Mon, 2 Apr 2007 19:18:42 GMT". The weekday and the time
/// are ignored, so a wrong weekday doesn't cost us the paper.
fn parse_date(s: &str) -> Option<NaiveDate> {
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let mut parts = s.split_whitespace().skip_while(|p| !p.starts_with(|c: char| c.is_ascii_digit()));
    let day = parts.next()?.parse().ok()?;
    let name = parts.next()?.get(..3)?.to_ascii_lowercase();
    let month = MONTHS.iter().position(|m| *m == name)? as u32 + 1;
    let year = parts.next().filter(|y| y.len() == 4)?.parse().ok()?;
    NaiveDate::from_ymd_opt(year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Records 0704.0002 and hep-th/9901001-style ids, trimmed to the fields used.
    const REAL: &str = r#"{"id":"0704.0002","submitter":"Louis Theran","title":"Sparsity-certifying Graph Decompositions","comments":"To appear in Graphs and Combinatorics","doi":null,"categories":"math.CO cs.CG","abstract":"  We describe a new algorithm, the $(k,\\ell)$-pebble game with colors, and use\nit obtain a characterization of the family of $(k,\\ell)$-sparse graphs.\n","versions":[{"version":"v1","created":"Sat, 31 Mar 2007 02:26:18 GMT"},{"version":"v2","created":"Sat, 13 Dec 2008 17:26:00 GMT"}],"update_date":"2008-12-13"}"#;

    fn with(from: &str, to: &str) -> Result<DocRow, Reject> {
        assert!(REAL.contains(from), "test fixture no longer contains {from:?}");
        parse_record(REAL.replace(from, to).as_bytes())
    }

    #[test]
    fn a_real_record_becomes_a_document() {
        let doc = parse_record(REAL.as_bytes()).unwrap();

        assert_eq!(doc.id, "0704.0002");
        assert_eq!(doc.title, "Sparsity-certifying Graph Decompositions");
        assert_eq!(doc.attrs["year"], AttrValue::Int(2007));
        assert_eq!(doc.attrs["month"], AttrValue::Int(3));
        assert_eq!(doc.attrs["primary"], AttrValue::Str("math.CO".into()));
        assert_eq!(doc.attrs["categories"], AttrValue::List(vec!["math.CO".into(), "cs.CG".into()]));
    }

    #[test]
    fn latex_survives_and_line_breaks_do_not() {
        let doc = parse_record(REAL.as_bytes()).unwrap();
        assert_eq!(
            doc.text,
            r"We describe a new algorithm, the $(k,\ell)$-pebble game with colors, and use it obtain a characterization of the family of $(k,\ell)$-sparse graphs."
        );
    }

    #[test]
    fn a_wrapped_title_becomes_one_line() {
        let doc = with("Sparsity-certifying Graph", r"Sparsity-certifying\n  Graph\t\u0007").unwrap();
        assert_eq!(doc.title, "Sparsity-certifying Graph Decompositions");
    }

    #[test]
    fn the_date_comes_from_v1_even_when_listed_later() {
        let doc =
            with(r#""version":"v1","created":"Sat, 31 Mar 2007"#, r#""version":"v3","created":"Sat, 31 Mar 2012"#);
        assert_eq!(doc.unwrap().attrs["year"], AttrValue::Int(2012));

        let swapped = with(r#""version":"v2""#, r#""version":"v1""#).unwrap();
        assert_eq!(swapped.attrs["year"], AttrValue::Int(2007));

        let later =
            REAL.replace(r#""version":"v1""#, r#""version":"v9""#).replace(r#""version":"v2""#, r#""version":"v1""#);
        assert_eq!(parse_record(later.as_bytes()).unwrap().attrs["year"], AttrValue::Int(2008));
    }

    #[test]
    fn odd_dates_are_read_or_rejected_never_guessed() {
        let ymd = |s| parse_date(s).map(|d| (d.year(), d.month(), d.day()));
        assert_eq!(ymd("Mon, 2 Apr 2007 19:18:42 GMT"), Some((2007, 4, 2)));
        assert_eq!(ymd("Fri, 2 Apr 2007 19:18:42 GMT"), Some((2007, 4, 2)), "wrong weekday");
        assert_eq!(ymd("29 Feb 2000"), Some((2000, 2, 29)));
        assert_eq!(ymd("Tue, 29 Feb 2001 00:00:00 GMT"), None, "no such day");
        assert_eq!(ymd("Mon, 2 Apr 07 19:18:42 GMT"), None, "two-digit year");
        assert_eq!(ymd("Mon, 2 Avr 2007 19:18:42 GMT"), None);
        assert_eq!(ymd("2007-04-02"), None);
        assert_eq!(ymd(""), None);
    }

    #[test]
    fn unusable_records_say_why() {
        assert_eq!(parse_record(b"{not json"), Err(Reject::InvalidJson));
        assert_eq!(with(r#""id":"0704.0002","#, ""), Err(Reject::MissingId));
        assert_eq!(with("Sparsity-certifying Graph Decompositions", r" \n "), Err(Reject::MissingTitle));
        assert_eq!(with(r#""abstract""#, r#""summary""#), Err(Reject::MissingAbstract));
        assert_eq!(with(r#""math.CO cs.CG""#, "null"), Err(Reject::MissingCategories));
        assert_eq!(with(r#""versions""#, r#""revisions""#), Err(Reject::MissingFirstVersion));
        assert_eq!(with("31 Mar 2007", "31 Xyz 2007"), Err(Reject::UnreadableDate));
        assert_eq!(with("math.CO cs.CG", &"c".repeat(9)).map(|d| d.attrs.len()), Ok(4));
        assert_eq!(with("Graph Decompositions", &"x".repeat(5000)), Err(Reject::TooLarge));
    }
}
