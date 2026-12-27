use crate::{edit::TextEdit, span::Span};

/// Whether a diagnostic refuses the query or only flags it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    /// The query, or the step the diagnostic names, cannot run as written.
    Error,
    /// The query runs, but something about it deserves attention, such as its
    /// cost.
    Warning,
}

/// The stable name of a diagnostic, such as `E-multi`.
///
/// Codes let tests and settings refer to a problem without matching its
/// message. A code spelled with `E-` is an error and one spelled with `W-` a
/// warning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Code {
    /// `E-syntax`: text that does not parse.
    Syntax,
    /// `E-name`: an unknown function, alias, or binding.
    Name,
    /// `E-arg`: a wrong argument count or kind.
    ///
    /// An `into` with no `mode:` whose target file exists is `E-arg` too.
    Arg,
    /// `E-order`: a step or a function in a place that does not allow it.
    Order,
    /// `E-source`: a source that cannot be read or parsed.
    Source,
    /// `E-unsupported`: a step that the source or the engine cannot run.
    Unsupported,
    /// `E-multi`: the first mutation step matches more than one record without
    /// `many:true`, which covers the steps after it.
    Multi,
    /// `E-expect`: the selection of a mutation step with `expect:N` does not
    /// hold N records.
    Expect,
    /// `E-stale`: the selection or its old values changed between the preview
    /// and the apply.
    Stale,
    /// `E-conflict`: two different writes hit one path, or a write lands inside
    /// another write or under a deleted record.
    Conflict,
    /// `E-provenance`: a mutation follows `distinct`, `group`, `aggregate`, or
    /// a `join` without `one:true`, or a step that ends the left side's name
    /// of a `join one:true`.
    Provenance,
    /// `E-join-many`: a record that `join one:true` matched more than once.
    JoinMany,
    /// `E-unordered-take`: a `take` before a mutation, over rows in no defined
    /// order.
    UnorderedTake,
    /// `E-derived`: a write targets a field that `derive` or `select` made, one
    /// that `@parent` reads, or the right side of a `join one:true`.
    Derived,
    /// `E-shape`: a table would lose its uniform columns, through a filtered
    /// `unset` or `rename`, or an `insert` with an unknown column.
    ///
    /// An `into` a file of no format it writes, a CSV row that is not a flat record,
    /// or an append to a file with no place for the records, is `E-shape` too.
    Shape,
    /// `E-type`: a value does not fit a typed column or a YAML merge key, or a
    /// path reads a field of a value that is no record.
    Type,
    /// `E-insert-filter`: an `insert` directly follows a `filter` at the same
    /// level.
    InsertFilter,
    /// `E-alias`: a write goes through a YAML alias, or takes away an anchor
    /// that one reads.
    Alias,
    /// `E-readonly-source`: the target cannot be written, such as a compressed
    /// file, a view, a query result, or an adapter that is not writable.
    ReadonlySource,
    /// `E-json-null`: an explicit null cannot be stored through a JSON merge on
    /// DuckDB.
    JsonNull,
    /// `E-key-not-unique`: an `upsert` key matches several target records.
    KeyNotUnique,
    /// `E-key-collision`: keys that differ only by case meet on import to a
    /// table.
    KeyCollision,
    /// `E-ambiguous-source`: a bare source name has several matches.
    AmbiguousSource,
    /// `E-unknown-source`: a bare source name has no match.
    UnknownSource,
    /// `E-option`: an adapter rejects an option's name or value.
    Option,
    /// `E-number-mix`: a decimal and a float meet in arithmetic.
    NumberMix,
    /// `E-spread-compare`: a path that reads a list is compared with one value.
    SpreadCompare,
    /// `E-name-collision`: two output fields of a step have the same name, or a
    /// group's key has the name of another field of a record the group keeps.
    NameCollision,
    /// `W-descent-scan`: an unbounded `**` runs over a large source or JSON
    /// column.
    DescentScan,
    /// `W-descent-fanout`: a descent produced far more records than its input.
    DescentFanout,
    /// `W-buffer`: a buffering step holds a large input in memory.
    Buffer,
    /// `W-json-rewrite`: a mutation rewrites many large JSON values.
    JsonRewrite,
    /// `W-large-write`: a `many:true` mutation touches a large number of
    /// records.
    LargeWrite,
    /// `W-slow-step`: one step took most of a slow query's time.
    SlowStep,
    /// `W-source-slow`: the source itself is slow, because it is compressed,
    /// remote, or cold.
    SourceSlow,
    /// `W-chain-slow`: lookup steps multiply into a projected time past the
    /// threshold.
    ChainSlow,
    /// `W-missing-null`: a query depends on the difference between null and
    /// missing, which a SQL table cannot keep.
    MissingNull,
}

impl Code {
    /// The code's spelling, such as `E-multi`.
    pub fn as_str(self) -> &'static str {
        match self {
            Code::Syntax => "E-syntax",
            Code::Name => "E-name",
            Code::Arg => "E-arg",
            Code::Order => "E-order",
            Code::Source => "E-source",
            Code::Unsupported => "E-unsupported",
            Code::Multi => "E-multi",
            Code::Expect => "E-expect",
            Code::Stale => "E-stale",
            Code::Conflict => "E-conflict",
            Code::Provenance => "E-provenance",
            Code::JoinMany => "E-join-many",
            Code::UnorderedTake => "E-unordered-take",
            Code::Derived => "E-derived",
            Code::Shape => "E-shape",
            Code::Type => "E-type",
            Code::InsertFilter => "E-insert-filter",
            Code::Alias => "E-alias",
            Code::ReadonlySource => "E-readonly-source",
            Code::JsonNull => "E-json-null",
            Code::KeyNotUnique => "E-key-not-unique",
            Code::KeyCollision => "E-key-collision",
            Code::AmbiguousSource => "E-ambiguous-source",
            Code::UnknownSource => "E-unknown-source",
            Code::Option => "E-option",
            Code::NumberMix => "E-number-mix",
            Code::SpreadCompare => "E-spread-compare",
            Code::NameCollision => "E-name-collision",
            Code::DescentScan => "W-descent-scan",
            Code::DescentFanout => "W-descent-fanout",
            Code::Buffer => "W-buffer",
            Code::JsonRewrite => "W-json-rewrite",
            Code::LargeWrite => "W-large-write",
            Code::SlowStep => "W-slow-step",
            Code::SourceSlow => "W-source-slow",
            Code::ChainSlow => "W-chain-slow",
            Code::MissingNull => "W-missing-null",
        }
    }

    /// Whether the code refuses the query or only flags it.
    pub fn severity(self) -> Severity {
        if self.as_str().starts_with("W-") {
            Severity::Warning
        } else {
            Severity::Error
        }
    }
}

/// A problem found in a query, pinned to the text it concerns.
///
/// The editor marks `span` and shows `message`. `fix` is the repair, present
/// when one is obvious.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub code: Code,
    pub span: Span,
    pub message: String,
    pub fix: Option<Fix>,
}

impl Diagnostic {
    /// A diagnostic with no suggested fix.
    pub fn new(code: Code, span: Span, message: impl Into<String>) -> Diagnostic {
        Diagnostic {
            code,
            span,
            message: message.into(),
            fix: None,
        }
    }

    /// The diagnostic with a fix, worded as `label` and made by `edit`.
    pub fn with_fix(mut self, label: impl Into<String>, edit: Option<TextEdit>) -> Diagnostic {
        self.fix = Some(Fix {
            label: label.into(),
            edit,
        });
        self
    }
}

/// The one obvious repair of a [`Diagnostic`], or of the query that a run's
/// [`Note`](crate::run::Note) is about.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Fix {
    /// The words a reader sees after the message, such as `add many:true`.
    pub label: String,
    /// The replacement in the query's text that makes the repair.
    ///
    /// It is absent when the repair needs a choice the text cannot make, such
    /// as a name for an alias.
    pub edit: Option<TextEdit>,
}
