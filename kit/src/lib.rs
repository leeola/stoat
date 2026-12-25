//! Kit, the query language of stoat's grids.
//!
//! A grid can show a CSV file, a JSON tree, or a database table, and each
//! source would otherwise need its own controls to filter, sort, and edit
//! it. Kit gives every grid one query text instead. A query names a source
//! and then lists its steps, one per line, and each step is one chip of the
//! grid's chip strip.
//!
//! ```text
//! from "sales.csv"
//! filter region == "west"
//! sort {-revenue}
//! take 10
//! ```
//!
//! A query passes through three stages. Parse turns the text into a syntax
//! tree that keeps the span of every node, so the Query Editor can color
//! and mark text that is still half typed. Plan resolves the names and
//! checks the order of the steps before anything runs. Run pulls records
//! from the source through the steps. A source that a SQL engine holds runs
//! the leading steps the engine can run with Kit's meaning itself, as one
//! statement. A result can also be described as the typed columns of a
//! database table, which an `into` writes it to.
//!
//! The crate depends on nothing in the editor, and it never reads the
//! environment or the file system. Its callers hand it text.

pub mod check;
pub mod chip;
pub mod complete;
pub mod diag;
pub mod diff;
pub mod doc;
pub mod drill;
pub mod edit;
pub mod eval;
pub mod explain;
pub mod export;
pub mod hover;
pub mod mutate;
pub mod plan;
pub mod reference;
pub mod run;
pub mod shape;
pub mod sink;
pub mod source;
pub mod span;
pub mod sql;
pub mod style;
pub mod syntax;
pub mod temporal;
pub mod value;

/// Texts the readers and the evaluator read in their tests, and a catalog
/// that serves one document.
#[cfg(test)]
pub(crate) mod fixtures {
    use crate::{
        doc::Doc,
        source::{Catalog, DocRelation, Relation, SourceError, SourceName, SourceOption},
    };
    use std::sync::Arc;

    /// Ten sales rows, a CSV header and its data as the TableDiff board
    /// draws them.
    pub(crate) const SALES: &str = "order_id,date,region,product,qty,revenue,rep\n\
                                    10241,2026-10-13,west,stoat tee,6,144.00,ada\n\
                                    10242,2026-10-12,west,ermine mug,9,126.00,rue\n\
                                    10243,2026-10-03,south,ermine mug,4,56.00,mo\n\
                                    10244,2026-10-03,south,stoat tee,2,48.00,ada\n\
                                    10245,2026-10-31,east,ermine mug,10,140.00,sol\n\
                                    10246,2026-10-31,west,den lamp,11,649.00,rue\n\
                                    10247,2026-10-02,east,whisker pen,10,62.50,ada\n\
                                    10248,2026-10-10,south,stoat tee,9,216.00,lin\n\
                                    10249,2026-10-19,north,ermine mug,9,126.00,rue\n\
                                    10250,2026-10-04,east,stoat tee,11,264.00,kai\n";

    /// The six reps [`SALES`] credits its sales to, by `id`, each with a name
    /// and a team.
    pub(crate) const REPS: &str = "id,name,team\n\
                                   ada,Ada,north\n\
                                   rue,Rue,west\n\
                                   mo,Mo,south\n\
                                   sol,Sol,west\n\
                                   lin,Lin,north\n\
                                   kai,Kai,south\n";

    /// Three orders as the StructRaw board draws them, an array of JSON
    /// records with nested records, lists, a missing key, and a null.
    pub(crate) const ORDERS: &str = r#"[
  {"order_id": 10241, "status": "paid", "customer": {"name": "Ada", "tier": "gold"},
   "items": [{"sku": "mug", "qty": 2}, {"sku": "tee", "qty": 1}], "coupon": "ERM10", "total": 52.00},
  {"order_id": 10242, "status": "refunded", "customer": {"name": "Lin", "tier": "silver"},
   "items": [{"sku": "lamp", "qty": 2}], "total": "59.00"},
  {"order_id": 10243, "status": "paid", "customer": {"name": "Kai", "tier": "gold"},
   "items": [{"sku": "mat", "qty": 1}, {"sku": "pen", "qty": 4}, {"sku": "mug", "qty": 1}],
   "coupon": null, "total": 77.50}
]"#;

    /// The StructFormats board's `theme.ron`, a struct whose map holds two
    /// structs, with a unit variant, a tuple variant, an option, a tuple, and
    /// a float among its values.
    pub(crate) const FORMATS_RON: &str = r##"Theme(
    name: "ermine_night",
    panels: {
        Island: Panel(radius: 2, shadow: Tucked),
        Overlay: Panel(radius: 2, shadow: Drop(14, 32))
    },
    accent: Some("#7fb0ff"),
    gutter: (3, 3),
    dim: 0.36
)
"##;

    /// A CI configuration as one JSON object, its `timeout` keys at three
    /// depths, the deepest inside a list.
    pub(crate) const CI: &str = r#"{
  "defaults": {"timeout": 30},
  "jobs": {"test": {"timeout": 45, "steps": [{"meta": {"timeout": 5}}]}, "lint": {}}
}"#;

    /// The settings file of the error board, which breaks JSON nine times and
    /// holds one comment.
    pub(crate) const STOAT_JSON: &str = r#"{
  "name": "stoat",
  "version": "0.4.0",
  "features": ["diff", "tables", "ron",],
  "editor": {
    "tab_width": 4
    "line_numbers": "relative",
    'theme': "ermine_night",
    wrap: true,
  },
  // local overrides
  "limits": { "max_files": 2_000, "timeout": .5 },
  "motd": "welcome to
  "owner": "lee"
"#;

    /// The settings file of the StructStyleEdits board, a JSONC object with a
    /// comment above one entry and one after another on its line.
    pub(crate) const SETTINGS_JSONC: &str = r#"{
  // editor
  "editor": {
    "wrap"        : true,   // soft wrap
    "tab_width"   : 4,
    "font_size"   : 13,
    "line_numbers": "relative"
  },

  "theme": "ermine_night"
}
"#;

    /// The theme of the StructTextRon board, which holds a struct, a map, a
    /// variant of each kind, an option, a tuple, a comment, a raw string, and
    /// three trailing commas.
    pub(crate) const THEME_RON: &str = r##"Theme(
  name: "ermine_night",
  panels: {
    Island: Panel(radius: 2, shadow: Tucked),
    Overlay: Panel(
      radius: 2,
      shadow: Drop(14, 32),
    ),
  },
  accent: Some("#7fb0ff"),
  gutter: (3, 3),
  dim: 0.36,
  // comments are valid RON
  banner: r#"stoat "ermine" edition"#,
)
"##;

    /// A catalog that answers every source, named, quoted, or implied, with
    /// one document.
    pub(crate) struct OneDoc(pub(crate) Arc<Doc>);

    impl Catalog for OneDoc {
        fn implied(&self) -> Option<Arc<dyn Relation>> {
            Some(Arc::new(DocRelation(Arc::clone(&self.0))))
        }

        fn resolve(
            &self,
            _: SourceName<'_>,
            _: &[SourceOption],
        ) -> Result<Arc<dyn Relation>, SourceError> {
            self.implied().ok_or(SourceError::Unknown)
        }
    }
}
