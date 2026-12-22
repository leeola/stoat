//! The words of Kit that complete a query at a caret.
//!
//! A reader typing a query needs the words the language has at the caret.
//! Those are the steps where a step starts, a step's options after its
//! keyword, an option's words after its colon, and the functions and
//! constants in an expression. Field names are never offered. They belong to
//! the data, which a query's text does not hold.

use crate::{
    reference::{self, CAST_TYPES, FUNCTIONS, META_FIELDS, STEPS, WORDS},
    span::Span,
    syntax::cursor::{self, Expect},
};

/// What a completion item offers, which a language server shows as its kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemKind {
    /// A step's keyword.
    Step,
    /// An option of a step, inserted with its colon.
    Option,
    /// A word that stands as a value, a constant such as `true` or an
    /// option's word such as `left`.
    Word,
    /// A built-in function.
    Function,
    /// A type an `as` casts to.
    Type,
    /// A meta field, whose `@` stands in the text before the item.
    Meta,
}

/// One word a completion offers.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    /// The text a list shows, which a meta field writes with its `@`.
    pub label: String,
    pub kind: ItemKind,
    /// The word's usage or line from [`reference`], empty for a word the
    /// reference keeps no line on.
    pub detail: &'static str,
    /// The text that replaces the typed part of the name. A word that takes
    /// an argument ends in a space, and an option's name in its colon.
    pub insert: String,
}

/// The words a completion offers at a caret, and the text they replace.
#[derive(Clone, Debug, PartialEq)]
pub struct Completions {
    /// The typed part of the name at the caret, which each item's insert
    /// replaces.
    pub replace: Span,
    pub items: Vec<Item>,
}

/// The words of Kit that complete the query `text` at byte `offset`.
///
/// Each item's insert continues what is typed of the name at the caret. The
/// items keep the order of [`reference`]'s tables, and a step's options come
/// before the values its first argument takes.
///
/// A dotted function's name is one name, so past a dot after a plain dotted
/// name the typed part runs from that name's start, as in `text.lo`, and each
/// item is a whole function name.
pub fn complete(text: &str, offset: usize) -> Completions {
    let found = cursor::cursor(text, offset);
    let replace = match &found.expect {
        Expect::Member {
            parent: Some(parent),
        } => Span::new(
            found.word.start as usize - 1 - parent.len(),
            found.word.end as usize,
        ),
        _ => found.word,
    };
    let typed = &text[replace.range()];
    let mut items = items(&found.expect);
    items.retain(|item| item.insert.starts_with(typed));
    Completions { replace, items }
}

/// Every word that can stand where `expect` says, before the typed part of
/// a name narrows them.
fn items(expect: &Expect) -> Vec<Item> {
    match expect {
        Expect::Step { source } => STEPS
            .iter()
            .filter(|doc| *source || !matches!(doc.keyword, "let" | "from"))
            .map(|doc| Item {
                label: doc.keyword.to_string(),
                kind: ItemKind::Step,
                detail: doc.usage,
                insert: match doc.usage == doc.keyword {
                    true => doc.keyword.to_string(),
                    false => format!("{} ", doc.keyword),
                },
            })
            .collect(),
        Expect::Source { step } => options(step).collect(),
        Expect::Argument { step } => options(step).chain(values()).collect(),
        Expect::Value => values().collect(),
        Expect::OptionValue { option } => reference::option(option)
            .map_or(&[][..], |doc| doc.values)
            .iter()
            .map(|value| word(value))
            .collect(),
        Expect::CastType => CAST_TYPES
            .iter()
            .map(|name| Item {
                label: name.to_string(),
                kind: ItemKind::Type,
                detail: "",
                insert: name.to_string(),
            })
            .collect(),
        Expect::Meta => META_FIELDS
            .iter()
            .map(|doc| Item {
                label: format!("@{}", doc.name),
                kind: ItemKind::Meta,
                detail: doc.summary,
                insert: doc.name.to_string(),
            })
            .collect(),
        Expect::Member { parent: Some(_) } => functions().collect(),
        Expect::Member { parent: None } | Expect::Nothing => Vec::new(),
    }
}

/// The options of the step `keyword`, which come right after the keyword.
fn options(keyword: &str) -> impl Iterator<Item = Item> {
    reference::step(keyword)
        .map_or(&[][..], |doc| doc.options)
        .iter()
        .map(|doc| Item {
            label: format!("{}:", doc.name),
            kind: ItemKind::Option,
            detail: doc.usage,
            insert: format!("{}:", doc.name),
        })
}

/// The functions, then the constants, which an expression takes.
fn values() -> impl Iterator<Item = Item> {
    functions().chain(WORDS.iter().map(|constant| word(constant)))
}

/// Every built-in function, each inserted with a space for its first argument.
fn functions() -> impl Iterator<Item = Item> {
    FUNCTIONS.iter().map(|doc| Item {
        label: doc.name.to_string(),
        kind: ItemKind::Function,
        detail: doc.usage,
        insert: format!("{} ", doc.name),
    })
}

/// The item of a word that stands as a value, which the reference keeps no
/// line on.
fn word(word: &str) -> Item {
    Item {
        label: word.to_string(),
        kind: ItemKind::Word,
        detail: "",
        insert: word.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{Completions, Item, ItemKind, complete};
    use crate::{
        reference::{CAST_TYPES, FUNCTIONS, META_FIELDS, STEPS, WORDS},
        span::Span,
    };

    /// The labels `complete` offers at the one `^` of `marked`, which the text
    /// does not keep.
    fn labels(marked: &str) -> Vec<String> {
        let offset = marked.find('^').expect("a caret");
        let text = marked.replace('^', "");
        complete(&text, offset)
            .items
            .into_iter()
            .map(|item| item.label)
            .collect()
    }

    /// The labels of an expression's values, the functions and then the
    /// constants.
    fn values() -> Vec<&'static str> {
        FUNCTIONS
            .iter()
            .map(|doc| doc.name)
            .chain(WORDS.iter().copied())
            .collect()
    }

    /// The names of the eleven `text.` functions, in table order.
    fn text_functions() -> Vec<&'static str> {
        let names: Vec<&str> = FUNCTIONS
            .iter()
            .map(|doc| doc.name)
            .filter(|name| name.starts_with("text."))
            .collect();
        assert_eq!(names.len(), 11, "the text functions");
        names
    }

    /// The one item `complete` offers at the end of `text`.
    fn only(text: &str) -> Item {
        let mut items = complete(text, text.len()).items;
        assert_eq!(items.len(), 1, "items at the end of {text:?}: {items:?}");
        items.remove(0)
    }

    #[test]
    fn a_step_start_lists_the_steps() {
        let keywords: Vec<&str> = STEPS.iter().map(|doc| doc.keyword).collect();

        assert_eq!(labels("^"), keywords);
        assert_eq!(labels("from sales\n^"), keywords[2..]);
        assert_eq!(labels("from sales\nf^"), ["filter", "flatten"]);
    }

    #[test]
    fn an_expression_lists_functions_then_words() {
        assert_eq!(labels("filter a && ^"), values());
        assert_eq!(labels("filter a && te^"), text_functions());
        assert_eq!(labels("filter co^"), ["count"]);
    }

    #[test]
    fn a_first_argument_lists_its_step_s_options_first() {
        let at: Vec<&str> = ["depth:", "nested:"].into_iter().chain(values()).collect();

        assert_eq!(labels("at ^"), at);
        assert_eq!(labels("join ^"), ["side:", "one:"]);
    }

    #[test]
    fn an_option_value_lists_its_words() {
        assert_eq!(labels("join side:^"), ["left", "right", "full"]);
        assert_eq!(labels("set many:t^"), ["true"]);
        assert_eq!(labels("upsert key:id merge:^"), ["shallow", "deep"]);
        assert_eq!(labels("at depth:^"), Vec::<String>::new());
    }

    #[test]
    fn cast_types_and_meta_fields() {
        let meta: Vec<String> = META_FIELDS
            .iter()
            .map(|doc| format!("@{}", doc.name))
            .collect();

        assert_eq!(labels("derive {x = as ^}"), CAST_TYPES);
        assert_eq!(labels("filter @^"), meta);
        assert_eq!(labels("filter @ta^"), ["@tag"]);
    }

    /// A field's members belong to the data, so nothing completes after a
    /// field's dot, as nothing does inside a string or a comment.
    #[test]
    fn nothing_completes_in_a_string_a_comment_or_after_a_field() {
        assert_eq!(
            [
                labels("filter name == \"we^\""),
                labels("# no^"),
                labels("filter customer.^"),
                labels("filter items[0].^"),
            ],
            [Vec::<String>::new(), Vec::new(), Vec::new(), Vec::new()],
        );
    }

    /// Past the dot of a dotted function's first name, each function under it
    /// completes as its whole name, replacing the name typed so far.
    #[test]
    fn a_dotted_function_completes_after_its_dot() {
        assert_eq!(labels("filter text.^"), text_functions());
        assert_eq!(labels("sort {-text.le^}"), ["text.length"]);
        assert_eq!(
            complete("filter text.lo", 14),
            Completions {
                replace: Span::new(7, 14),
                items: vec![Item {
                    label: "text.lower".to_string(),
                    kind: ItemKind::Function,
                    detail: "text.lower s",
                    insert: "text.lower ".to_string(),
                }],
            },
        );
    }

    #[test]
    fn an_item_inserts_over_the_typed_prefix() {
        assert_eq!(
            complete("fil", 3),
            Completions {
                replace: Span::new(0, 3),
                items: vec![Item {
                    label: "filter".to_string(),
                    kind: ItemKind::Step,
                    detail: "filter expr",
                    insert: "filter ".to_string(),
                }],
            },
        );
    }

    /// A word that takes no argument inserts no space, an option inserts its
    /// colon, and a meta field inserts its name without the `@` that stands
    /// before it.
    #[test]
    fn each_kind_has_its_detail_and_insert() {
        let item = |label: &str, kind, detail, insert: &str| Item {
            label: label.to_string(),
            kind,
            detail,
            insert: insert.to_string(),
        };

        assert_eq!(
            [
                "del",
                "join si",
                "join side:le",
                "filter has",
                "derive {x = as in",
                "filter @ta",
            ]
            .map(only),
            [
                item("delete", ItemKind::Step, "delete", "delete"),
                item("side:", ItemKind::Option, "side:left", "side:"),
                item("left", ItemKind::Word, "", "left"),
                item("has", ItemKind::Function, "has xs v", "has "),
                item("int", ItemKind::Type, "", "int"),
                item(
                    "@tag",
                    ItemKind::Meta,
                    "variant or struct name of a tagged value",
                    "tag"
                ),
            ],
        );
    }
}
