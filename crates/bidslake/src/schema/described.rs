//! The views that list a table's rows by the images they describe (docs/adr/0003).
//!
//! A table is keyed by the file its rows came from. One whose policy [`Describes`] other files, and
//! names a view for it, gets those rows once more in that view, keyed by each image they are about.
//!
//! Several tables may name the same view. Pipelines put the same kind of rows in files of their
//! own, so each has a table of its own, and the view is where they come together: `timeseries` has
//! a row per volume of a BOLD image, from each pipeline whose table names it. It stacks the tables
//! by column name and converts nothing, so a column has to mean the same in all of them.
//! [`disagreement`] is what makes sure of that.

use super::dynamic::{quote_ident, sql_lit};
use super::ingestion::{Describes, Ingestion};
use super::tabular::TableSpec;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

/// One table that feeds a view, with what the `SELECT` over it needs to know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Source {
    pub table: String,
    /// The association that leads from an image to the file its rows are in.
    pub association: String,
    /// What the row's ordinal counts on the image.
    pub axis: Option<String>,
}

impl Source {
    fn new(table: &str, describes: &Describes) -> Self {
        Self {
            table: table.to_string(),
            association: describes.association.clone(),
            axis: describes.axis.clone(),
        }
    }

    /// The table's rows, keyed by the images they describe.
    fn select(&self) -> String {
        // `row_idx` is absent on an unordered table; `validate_describes` already refuses
        // an `axis` there, so this is the ordinal-less form rather than an error.
        let (ordinal, excluded) = match &self.axis {
            Some(axis) => (
                format!(
                    "       t.row_idx AS {},\n",
                    quote_ident(&format!("{axis}_idx"))
                ),
                "EXCLUDE (file_id, row_idx)",
            ),
            None => (String::new(), "EXCLUDE (file_id)"),
        };
        format!(
            "SELECT fa.source_file_id AS file_id,\n\
             {ordinal}\
             \x20      t.* {excluded},\n\
             \x20      t.file_id AS source_file_id\n\
             FROM {table} t\n\
             JOIN file_associations fa ON fa.target_file_id = t.file_id\n\
             WHERE fa.association_type = {association}",
            table = quote_ident(&self.table),
            association = sql_lit(&self.association),
        )
    }
}

/// Every view that `ingestion` declares, with the tables that feed it in name order.
pub(super) fn views(ingestion: &Ingestion) -> BTreeMap<String, Vec<Source>> {
    let mut views: BTreeMap<String, Vec<Source>> = BTreeMap::new();
    for (view, table, describes) in ingestion.described_views() {
        views
            .entry(view.to_string())
            .or_default()
            .push(Source::new(table, describes));
    }
    views
}

/// The [`views`] of every bundled adapter at once, for finding the tables that an adapter this run
/// was not given has left in a catalog.
pub(super) static BUNDLED: LazyLock<BTreeMap<String, Vec<Source>>> =
    LazyLock::new(|| views(&Ingestion::all_bundled()));

/// The statement that creates `view` over `sources`.
///
/// `BY NAME`, so a column that two tables have is one column of the view, and a row from a table
/// without it holds NULL there.
pub(super) fn create_view_sql(view: &str, sources: &[Source]) -> String {
    let selects: Vec<String> = sources.iter().map(Source::select).collect();
    format!(
        "CREATE OR REPLACE VIEW {} AS\n{};",
        quote_ident(view),
        selects.join("\nUNION ALL BY NAME\n")
    )
}

/// Why the rows of `a` and `b` cannot be stacked in one view, if they cannot. `associations` is
/// the schema's `meta.associations`, and `spec` looks up what the schema declares of a table.
///
/// The view would hold a row of either table under one name for what it is about and one name per
/// column. So the two have to describe the same kind of image, and define every column they share
/// in the same way. That they count along the same axis is checked where the ingestion policy is
/// loaded ([`Ingestion::from_sources`]).
pub(super) fn disagreement<'s>(
    a: &Source,
    b: &Source,
    associations: &Value,
    spec: impl Fn(&str) -> Option<&'s TableSpec>,
) -> Option<String> {
    let images = |source: &Source| -> Option<BTreeSet<&str>> {
        let selectors = associations.get(&source.association)?.get("selectors")?;
        Some(
            selectors
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect(),
        )
    };
    let (of_a, of_b) = (images(a), images(b));
    if of_a.is_none() || of_a != of_b {
        return Some(format!(
            "they describe different images: `meta.associations.{}` selects {:?} and \
             `meta.associations.{}` selects {:?}",
            a.association,
            of_a.unwrap_or_default(),
            b.association,
            of_b.unwrap_or_default(),
        ));
    }
    for source in [a, b] {
        if spec(&source.table).is_none() {
            return Some(format!(
                "`{}` is not a table that a column rule declares, so its columns cannot be \
                 compared",
                source.table
            ));
        }
    }
    let (columns_a, columns_b) = (&spec(&a.table)?.columns, &spec(&b.table)?.columns);
    columns_a.iter().find_map(|column| {
        let other = columns_b.iter().find(|other| other.name == column.name)?;
        (other.key != column.key).then(|| {
            format!(
                "they define the column `{}` differently, as `objects.columns.{}` and \
                 `objects.columns.{}`",
                column.name, column.key, other.key
            )
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A view is named for what its rows are about, because any bundle's table may come to feed
    /// it. A table is what carries the name of a bundle (docs/adr/0003).
    #[test]
    fn no_view_is_named_for_a_bundle() {
        let bundles = bids_schema::BUNDLED_INGESTION_NAMES;

        let views: Vec<&String> = BUNDLED.keys().collect();
        let named_for_one: Vec<&&String> = views
            .iter()
            .filter(|view| bundles.iter().any(|bundle| view.starts_with(bundle)))
            .collect();

        assert!(!views.is_empty(), "the bundled adapters declare no view");
        assert!(named_for_one.is_empty(), "{named_for_one:?}");
    }
}
