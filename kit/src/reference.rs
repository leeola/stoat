//! The words of Kit and a line on each, for hover and completion.
//!
//! The spec's tables are the only other place these words live. One table in
//! the crate keeps the language server and any later caller from each
//! carrying a copy, and this module's tests hold the table to the parser and
//! the planner, so a usage here always reads as Kit that runs.

/// A step of the language, the keyword that starts it, and the options it
/// takes. `let` and `from` count as steps here, since a query opens with them.
#[derive(Debug, PartialEq, Eq)]
pub struct StepDoc {
    pub keyword: &'static str,
    /// The step written as Kit that parses, which a reader can paste.
    pub usage: &'static str,
    pub summary: &'static str,
    pub options: &'static [OptionDoc],
}

/// A `name:value` option of a step or a source.
#[derive(Debug, PartialEq, Eq)]
pub struct OptionDoc {
    pub name: &'static str,
    /// The option written as Kit, such as `depth:1..5`.
    pub usage: &'static str,
    /// The words the option takes when it takes words, such as `left`, and
    /// none when it takes a number, a range, or a name.
    pub values: &'static [&'static str],
    pub summary: &'static str,
}

/// A built-in function, which a call invokes by juxtaposition.
#[derive(Debug, PartialEq, Eq)]
pub struct FunctionDoc {
    pub name: &'static str,
    /// A call that binds, which a reader can paste.
    pub usage: &'static str,
    pub summary: &'static str,
    /// Whether the function folds the records, which only `aggregate` allows.
    pub aggregate: bool,
}

/// A meta field, which a path reads after `@`.
#[derive(Debug, PartialEq, Eq)]
pub struct MetaDoc {
    /// The name after `@`, such as `key`.
    pub name: &'static str,
    pub summary: &'static str,
}

/// The option of the steps that change records, which states that touching more
/// than one record is meant.
const MANY: OptionDoc = OptionDoc {
    name: "many",
    usage: "many:true",
    values: &["true", "false"],
    summary: "states that a change to more than one record is intended",
};

/// The option of the steps that change the records they match, which states how
/// many records that is.
const EXPECT: OptionDoc = OptionDoc {
    name: "expect",
    usage: "expect:412",
    values: &[],
    summary: "requires the selection to hold exactly that many records",
};

/// The option of `insert` that places its records among the ones already there.
const AT: OptionDoc = OptionDoc {
    name: "at",
    usage: "at:0",
    values: &[],
    summary: "the position the records go in at",
};

/// Every step of the language, in the order a query reads them: the opening
/// `let` and `from`, the steps that read, then the steps that write.
pub const STEPS: &[StepDoc] = &[
    StepDoc {
        keyword: "let",
        usage: "let name = (from source)",
        summary: "binds a query to a name that a later source reads",
        options: &[],
    },
    StepDoc {
        keyword: "from",
        usage: "from source",
        summary: "names the source",
        options: &[],
    },
    StepDoc {
        keyword: "at",
        usage: "at path",
        summary: "re-roots: the children of the path in each record become the records",
        options: &[
            OptionDoc {
                name: "depth",
                usage: "depth:1..5",
                values: &[],
                summary: "matches only this many levels down, and the walk stops at the bound",
            },
            OptionDoc {
                name: "nested",
                usage: "nested:false",
                values: &["true", "false"],
                summary: "`false` stops the walk inside a node once it matches",
            },
        ],
    },
    StepDoc {
        keyword: "filter",
        usage: "filter expr",
        summary: "keeps the records where the expression is true",
        options: &[],
    },
    StepDoc {
        keyword: "sort",
        usage: "sort {a, -b}",
        summary: "orders the records; `-` is descending, and missing and null sort last",
        options: &[],
    },
    StepDoc {
        keyword: "take",
        usage: "take 5..10",
        summary: "keeps the first n records, or a slice counted from 1",
        options: &[],
    },
    StepDoc {
        keyword: "select",
        usage: "select {a, b.c}",
        summary: "narrows the visible fields, and `select !{a}` drops the listed ones; a nested \
                  path becomes a Path Column",
        options: &[],
    },
    StepDoc {
        keyword: "derive",
        usage: "derive {x = expr}",
        summary: "adds computed, read-only fields",
        options: &[],
    },
    StepDoc {
        keyword: "flatten",
        usage: "flatten path",
        summary: "one record per element of the list at the path",
        options: &[],
    },
    StepDoc {
        keyword: "distinct",
        usage: "distinct {customer.tier}",
        summary: "one record per distinct value of the fields, or of the whole record",
        options: &[],
    },
    StepDoc {
        keyword: "group",
        usage: "group {k} (aggregate {n = count this})",
        summary: "one record per group, each made by the pipeline in parentheses",
        options: &[],
    },
    StepDoc {
        keyword: "aggregate",
        usage: "aggregate {n = count this}",
        summary: "one record in all",
        options: &[],
    },
    StepDoc {
        keyword: "join",
        usage: "join r = reps (rep == r.id)",
        summary: "one record per matching pair, each side under its alias",
        options: &[
            OptionDoc {
                name: "side",
                usage: "side:left",
                values: &["left", "right", "full"],
                summary: "keeps the unmatched records of that side",
            },
            OptionDoc {
                name: "one",
                usage: "one:true",
                values: &["true", "false"],
                summary: "allows one match per left record, which keeps the left record writable",
            },
        ],
    },
    StepDoc {
        keyword: "set",
        usage: "set {p = expr}",
        summary: "writes the value, creating missing parent records",
        options: &[MANY, EXPECT],
    },
    StepDoc {
        keyword: "unset",
        usage: "unset {p}",
        summary: "removes the key",
        options: &[MANY, EXPECT],
    },
    StepDoc {
        keyword: "rename",
        usage: "rename {new = old}",
        summary: "moves the value to a new name",
        options: &[MANY, EXPECT],
    },
    StepDoc {
        keyword: "delete",
        usage: "delete",
        summary: "removes each selected record from its parent",
        options: &[MANY, EXPECT],
    },
    StepDoc {
        keyword: "insert",
        usage: "insert {a = 1}",
        summary: "appends records to the collection the records live in",
        options: &[AT, MANY],
    },
    StepDoc {
        keyword: "upsert",
        usage: "upsert key:id (from \"fix.csv\")",
        summary: "merges each incoming record into the match on the key, else appends it",
        options: &[
            OptionDoc {
                name: "key",
                usage: "key:id",
                values: &[],
                summary: "the field that matches an incoming record to a stored one",
            },
            OptionDoc {
                name: "merge",
                usage: "merge:deep",
                values: &["shallow", "deep"],
                summary: "merges nested records field by field with `deep`, or replaces each \
                          top-level field with `shallow`",
            },
        ],
    },
    StepDoc {
        keyword: "into",
        usage: "into target",
        summary: "writes the pipeline's output to a new table or file",
        options: &[OptionDoc {
            name: "mode",
            usage: "mode:replace",
            values: &["replace", "append"],
            summary: "what to do with a target that exists",
        }],
    },
];

/// The options a `from` hands to its source's adapter.
pub const SOURCE_OPTIONS: &[OptionDoc] = &[
    OptionDoc {
        name: "timeout",
        usage: "timeout:10seconds",
        values: &[],
        summary: "how long the source may take to answer",
    },
    OptionDoc {
        name: "page_size",
        usage: "page_size:200",
        values: &[],
        summary: "records per request",
    },
    OptionDoc {
        name: "header",
        usage: "header:false",
        values: &["true", "false"],
        summary: "whether a CSV file's first row names its columns",
    },
    OptionDoc {
        name: "delimiter",
        usage: "delimiter:\";\"",
        values: &[],
        summary: "the one-byte separator of a CSV file",
    },
];

/// Every built-in function, in the order the planner lists them, the five
/// that fold the records last.
pub const FUNCTIONS: &[FunctionDoc] = &[
    FunctionDoc {
        name: "exists",
        usage: "exists p",
        summary: "whether the path or expression has a value",
        aggregate: false,
    },
    FunctionDoc {
        name: "missing",
        usage: "missing p",
        summary: "whether the path or expression has no value",
        aggregate: false,
    },
    FunctionDoc {
        name: "has",
        usage: "has xs v",
        summary: "whether the list holds the value",
        aggregate: false,
    },
    FunctionDoc {
        name: "any",
        usage: "any xs (x -> cond)",
        summary: "whether the condition holds for some element",
        aggregate: false,
    },
    FunctionDoc {
        name: "all",
        usage: "all xs (x -> cond)",
        summary: "whether the condition holds for every element",
        aggregate: false,
    },
    FunctionDoc {
        name: "map",
        usage: "map xs (x -> x.sku)",
        summary: "a list of each element through the lambda",
        aggregate: false,
    },
    FunctionDoc {
        name: "keep",
        usage: "keep xs (x -> cond)",
        summary: "a list of the elements the condition holds for",
        aggregate: false,
    },
    FunctionDoc {
        name: "remove",
        usage: "remove xs v",
        summary: "a list without every element equal to the value",
        aggregate: false,
    },
    FunctionDoc {
        name: "len",
        usage: "len x",
        summary: "the length of a list, a record, or a string",
        aggregate: false,
    },
    FunctionDoc {
        name: "as",
        usage: "as decimal x",
        summary: "casts to `int`, `float`, `decimal`, `string`, `bool`, or `date`; a failure is null",
        aggregate: false,
    },
    FunctionDoc {
        name: "tag",
        usage: "tag \"Name\" payload",
        summary: "builds a tagged value",
        aggregate: false,
    },
    FunctionDoc {
        name: "case",
        usage: "case [qty > 1 => \"many\", true => \"one\"]",
        summary: "the value of the first condition that is true, and null when none is",
        aggregate: false,
    },
    FunctionDoc {
        name: "text.contains",
        usage: "text.contains sub s",
        summary: "whether `s` holds `sub`",
        aggregate: false,
    },
    FunctionDoc {
        name: "text.starts_with",
        usage: "text.starts_with prefix s",
        summary: "whether `s` starts with `prefix`",
        aggregate: false,
    },
    FunctionDoc {
        name: "text.ends_with",
        usage: "text.ends_with suffix s",
        summary: "whether `s` ends with `suffix`",
        aggregate: false,
    },
    FunctionDoc {
        name: "text.lower",
        usage: "text.lower s",
        summary: "`s` in lower case",
        aggregate: false,
    },
    FunctionDoc {
        name: "text.upper",
        usage: "text.upper s",
        summary: "`s` in upper case",
        aggregate: false,
    },
    FunctionDoc {
        name: "text.trim",
        usage: "text.trim s",
        summary: "`s` without the blank space at its ends",
        aggregate: false,
    },
    FunctionDoc {
        name: "text.ltrim",
        usage: "text.ltrim s",
        summary: "`s` without the blank space at its start",
        aggregate: false,
    },
    FunctionDoc {
        name: "text.rtrim",
        usage: "text.rtrim s",
        summary: "`s` without the blank space at its end",
        aggregate: false,
    },
    FunctionDoc {
        name: "text.length",
        usage: "text.length s",
        summary: "the number of characters in `s`",
        aggregate: false,
    },
    FunctionDoc {
        name: "text.replace",
        usage: "text.replace from to s",
        summary: "`s` with each `from` replaced by `to`",
        aggregate: false,
    },
    FunctionDoc {
        name: "text.extract",
        usage: "text.extract start length s",
        summary: "`length` characters of `s` from position `start`",
        aggregate: false,
    },
    FunctionDoc {
        name: "sum",
        usage: "sum x",
        summary: "the total of `x` over the records, inside `aggregate` only",
        aggregate: true,
    },
    FunctionDoc {
        name: "count",
        usage: "count x",
        summary: "the number of records where `x` is present and not null, inside `aggregate` only",
        aggregate: true,
    },
    FunctionDoc {
        name: "min",
        usage: "min x",
        summary: "the least `x`, inside `aggregate` only",
        aggregate: true,
    },
    FunctionDoc {
        name: "max",
        usage: "max x",
        summary: "the greatest `x`, inside `aggregate` only",
        aggregate: true,
    },
    FunctionDoc {
        name: "average",
        usage: "average x",
        summary: "the mean of `x`, inside `aggregate` only",
        aggregate: true,
    },
];

/// Every meta field, which tells where a value sits rather than what it holds.
pub const META_FIELDS: &[MetaDoc] = &[
    MetaDoc {
        name: "key",
        summary: "map key or struct field name of this record",
    },
    MetaDoc {
        name: "index",
        summary: "position in an ordered collection, from 0",
    },
    MetaDoc {
        name: "path",
        summary: "absolute origin path, e.g. `$.panels.Overlay`; valid as a Kit path",
    },
    MetaDoc {
        name: "depth",
        summary: "levels below the start of a `**` descent, from 1",
    },
    MetaDoc {
        name: "parent",
        summary: "the record that the last `at` or `flatten` read; read only",
    },
    MetaDoc {
        name: "type",
        summary: "kind of the value, one of `null` `bool` `int` `float` `decimal` `string` \
                  `date` `list` `record` `tagged`",
    },
    MetaDoc {
        name: "tag",
        summary: "variant or struct name of a tagged value",
    },
    MetaDoc {
        name: "doc",
        summary: "YAML document number, from 1",
    },
    MetaDoc {
        name: "line",
        summary: "source line of the record (raw files)",
    },
    MetaDoc {
        name: "file",
        summary: "source file, when a source globs several",
    },
];

/// The types an `as` cast converts to.
pub const CAST_TYPES: &[&str] = &["int", "float", "decimal", "string", "bool", "date"];

/// The words that read as values rather than as paths.
pub const WORDS: &[&str] = &["this", "true", "false", "null"];

/// The step `keyword` starts.
pub fn step(keyword: &str) -> Option<&'static StepDoc> {
    STEPS.iter().find(|doc| doc.keyword == keyword)
}

/// The built-in function `name`, a dotted name such as `text.lower` whole.
pub fn function(name: &str) -> Option<&'static FunctionDoc> {
    FUNCTIONS.iter().find(|doc| doc.name == name)
}

/// The meta field `name`, written without its `@`.
pub fn meta(name: &str) -> Option<&'static MetaDoc> {
    META_FIELDS.iter().find(|doc| doc.name == name)
}

/// The option `name`, of a step or of a source.
///
/// A name several steps share means the same on each, so the first row of
/// that name answers.
pub fn option(name: &str) -> Option<&'static OptionDoc> {
    STEPS
        .iter()
        .flat_map(|doc| doc.options)
        .chain(SOURCE_OPTIONS)
        .find(|doc| doc.name == name)
}

#[cfg(test)]
mod tests {
    use super::{FUNCTIONS, META_FIELDS, SOURCE_OPTIONS, STEPS, function, meta, option, step};
    use crate::{
        plan,
        source::EmptyCatalog,
        syntax::{
            ast::MetaField,
            parser::{self, step::STEP_WORDS},
        },
    };
    use std::collections::{BTreeMap, BTreeSet};

    /// Each usage parses clean as its step, the `let` and the `from` as a
    /// query's opening and any other as one step that prints with its keyword
    /// first.
    #[test]
    fn every_step_usage_parses_as_its_step() {
        let failing: Vec<&str> = STEPS
            .iter()
            .filter(|doc| {
                let parsed = parser::parse(doc.usage);
                let query = &parsed.node;
                let shaped = match doc.keyword {
                    "let" => query.lets.len() == 1,
                    "from" => query.from.is_some(),
                    keyword => {
                        query.steps.len() == 1 && query.steps[0].to_string().starts_with(keyword)
                    },
                };
                !parsed.diagnostics.is_empty() || !shaped
            })
            .map(|doc| doc.keyword)
            .collect();

        assert_eq!(failing, Vec::<&str>::new());
    }

    /// Each word the parser starts a step on has a row, as do `let` and
    /// `from`, and no row stands for a word the grammar lacks.
    #[test]
    fn every_keyword_of_the_grammar_is_documented() {
        let undocumented: Vec<&str> = ["let", "from"]
            .into_iter()
            .chain(STEP_WORDS)
            .filter(|keyword| step(keyword).is_none())
            .collect();

        assert_eq!((undocumented, STEPS.len()), (Vec::<&str>::new(), 20));
    }

    /// Each option's usage parses clean on its step, between the keyword and
    /// the rest of the step's usage, and on a source after `from source`, and
    /// the step or the source holds the option by its name.
    #[test]
    fn every_option_usage_parses_on_its_step() {
        let on_steps = STEPS.iter().flat_map(|doc| {
            let rest = &doc.usage[doc.keyword.len()..];
            doc.options.iter().map(move |option| {
                let text = format!("{} {}{rest}", doc.keyword, option.usage);
                let parsed = parser::parse(&text);
                let held = parsed.node.steps.first().is_some_and(|step| {
                    step.options
                        .iter()
                        .any(|held| held.name.name == option.name)
                });
                (text, parsed.diagnostics.is_empty() && held)
            })
        });
        let on_sources = SOURCE_OPTIONS.iter().map(|option| {
            let text = format!("from source {}", option.usage);
            let parsed = parser::parse(&text);
            let held = parsed.node.from.as_ref().is_some_and(|source| {
                source
                    .options
                    .iter()
                    .any(|held| held.name.name == option.name)
            });
            (text, parsed.diagnostics.is_empty() && held)
        });
        let failing: Vec<String> = on_steps
            .chain(on_sources)
            .filter(|(_, clean)| !clean)
            .map(|(text, _)| text)
            .collect();

        assert_eq!(failing, Vec::<String>::new());
    }

    /// Of every option in the table, the planner takes on each step the ones of
    /// the step's row and no other.
    #[test]
    fn a_step_takes_the_options_of_its_row_alone() {
        let steps = STEPS
            .iter()
            .filter(|doc| !matches!(doc.keyword, "let" | "from"));
        let options: BTreeMap<&str, &str> = steps
            .clone()
            .flat_map(|doc| doc.options)
            .map(|option| (option.name, option.usage))
            .collect();

        for doc in steps {
            let rest = &doc.usage[doc.keyword.len()..];
            let taken: BTreeSet<&str> = options
                .iter()
                .filter(|(name, usage)| {
                    let parsed = parser::parse(&format!("{} {usage}{rest}", doc.keyword));
                    let refusal = format!("`{}` takes no option `{name}`", doc.keyword);
                    plan::plan(&parsed.node, &EmptyCatalog)
                        .err()
                        .is_none_or(|refused| refused.iter().all(|found| found.message != refusal))
                })
                .map(|(name, _)| *name)
                .collect();

            assert_eq!(
                taken,
                doc.options.iter().map(|option| option.name).collect(),
                "{}",
                doc.keyword
            );
        }
    }

    /// Each usage plans inside `derive`, or inside `aggregate` for a function
    /// that folds the records, which also holds each function to its place.
    #[test]
    fn every_function_binds_with_its_usage() {
        let failing: Vec<&str> = FUNCTIONS
            .iter()
            .filter(|doc| {
                let step = match doc.aggregate {
                    true => "aggregate",
                    false => "derive",
                };
                let parsed = parser::parse(&format!("{step} {{v = {}}}", doc.usage));
                !parsed.diagnostics.is_empty() || plan::plan(&parsed.node, &EmptyCatalog).is_err()
            })
            .map(|doc| doc.name)
            .collect();

        assert_eq!((failing, FUNCTIONS.len()), (Vec::<&str>::new(), 28));
    }

    /// The editor writes a column with the name of a function in backticks, so
    /// the bare name has to be the function's alone.
    #[test]
    fn no_function_leaves_its_bare_name_to_a_field() {
        let read: Vec<&str> = FUNCTIONS
            .iter()
            .map(|doc| doc.name)
            .filter(|name| {
                let parsed = parser::parse(&format!("derive {{v = {name}}}"));
                plan::plan(&parsed.node, &EmptyCatalog).is_ok()
            })
            .collect();

        assert_eq!(read, Vec::<&str>::new());
    }

    #[test]
    fn meta_fields_match_the_parser() {
        let unparsed: Vec<&str> = META_FIELDS
            .iter()
            .map(|doc| doc.name)
            .filter(|name| MetaField::parse(name).is_none())
            .collect();

        assert_eq!((unparsed, META_FIELDS.len()), (Vec::<&str>::new(), 10));
    }

    /// Each lookup answers its row by name, an option of a step and one of a
    /// source alike, and an unknown name nothing.
    #[test]
    fn lookups_answer_by_name() {
        assert_eq!(
            (
                step("upsert").map(|doc| doc.usage),
                function("text.extract").map(|doc| doc.usage),
                meta("depth").map(|doc| doc.name),
                option("many").map(|doc| doc.usage),
                option("delimiter").map(|doc| doc.usage),
                (step("x"), function("x"), meta("x"), option("x")),
            ),
            (
                Some("upsert key:id (from \"fix.csv\")"),
                Some("text.extract start length s"),
                Some("depth"),
                Some("many:true"),
                Some("delimiter:\";\""),
                (None, None, None, None),
            ),
        );
    }
}
