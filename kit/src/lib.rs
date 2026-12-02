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
//! from the source through the steps.
//!
//! The crate depends on nothing in the editor, and it never reads the
//! environment or the file system. Its callers hand it text.

pub mod diag;
pub mod doc;
pub mod plan;
pub mod source;
pub mod span;
pub mod syntax;
pub mod temporal;
pub mod value;
