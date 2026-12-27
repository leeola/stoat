//! The colors of Kit text, which has no tree-sitter grammar.
//!
//! Kit classes its own tokens, and this module turns those classes into the
//! token channel a parse fills for a language with a grammar. A table's Query
//! Editor and a `.kit` file both take their colors from here, so the two color
//! a query one way.

use crate::{
    buffer::TextBufferSnapshot,
    display_map::{
        highlights::BufferSemanticTokens,
        syntax_theme::{self, SyntaxStyles},
    },
    lsp::semantic_tokens,
    table::message::Run,
    theme::scope,
};
use std::{borrow::Cow, path::Path, sync::Arc};
use stoat_kit::syntax::{
    highlight::{self, TokenClass},
    lexer,
};
use stoat_text::{Point, Rope};

/// The longest text, in bytes, that a `.kit` file is colored at, past which it
/// stays plain.
///
/// The lex runs on the run loop. A query is a few lines, so the bound only
/// keeps a large file named `.kit` from stalling a frame.
pub(crate) const LEX_LIMIT: usize = 512 * 1024;

/// The token channel that colors `snapshot`'s text as Kit, each token in its
/// class's syntax theme key.
pub(crate) fn channel(
    snapshot: &TextBufferSnapshot,
    styles: &SyntaxStyles,
) -> BufferSemanticTokens {
    let text = snapshot.visible_text.to_string();
    let items: Vec<_> = highlight::classify(&text)
        .into_iter()
        .map(|(span, class)| (span.range(), Some(scope_of(class)), None))
        .collect();
    let (tokens, ends, _) = semantic_tokens::anchor_tokens(&items, snapshot, styles);
    BufferSemanticTokens::with_resolved_ends(tokens, Arc::clone(&styles.interner), &ends)
}

/// The text of a whole query as runs edge to edge, each token in the theme scope of its
/// class, for a line of words that shows a query outside its editor.
///
/// The text between two tokens draws muted.
pub(crate) fn runs(text: &str) -> Vec<Run> {
    let muted = |text: &str| -> Run { (text.to_string().into(), scope::UI_TEXT_MUTED.into()) };
    let mut runs = Vec::new();
    let mut end = 0;
    for (span, class) in highlight::classify(text) {
        let token = span.range();
        let class_scope = syntax_theme::highlight_id_for_key(scope_of(class))
            .and_then(syntax_theme::theme_scope_for_id)
            .map_or(Cow::Borrowed(scope::UI_TEXT_MUTED), Cow::Owned);

        runs.push(muted(&text[end..token.start]));
        runs.push((text[token.clone()].to_string().into(), class_scope));
        end = token.end;
    }
    runs.push(muted(&text[end..]));

    runs.retain(|(text, _)| !text.is_empty());
    runs
}

/// The runs of `expr`, an expression that stands alone, as [`runs`] gives them for a query
/// that holds it.
///
/// A query opens with the word of a step, and in a text that opens with none every name
/// classes as a field. A filter stands in for the step, so `as` in `as float total` keeps
/// the color of a function.
pub(crate) fn expr_runs(expr: &str) -> Vec<Run> {
    let step = ["filter", " "];
    runs(&format!("{}{expr}", step.concat())).split_off(step.len())
}

/// The characters that are syntax in the string that `offset` of a Kit text
/// stands in, or `None` where it stands outside of one.
///
/// See also:
/// - [`lexer::string_syntax`], which tells them from the offset's line.
pub(crate) fn string_syntax(rope: &Rope, offset: usize) -> Option<&'static str> {
    let row = rope.offset_to_point(offset).row;
    let line = rope.slice(rope.point_to_offset(Point::new(row, 0))..offset);
    lexer::string_syntax(&line.to_string())
}

/// Whether `path` is a Kit file, by its `kit` extension in any case.
pub(crate) fn is_kit_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("kit"))
}

/// The syntax theme key a Kit token of `class` draws in.
///
/// A meta field, a string, a number, and a comment draw through the keys a
/// tree-sitter capture resolves through, so they color as they do in a file of
/// another language.
///
/// Every other class takes one of Kit's own `.kit` keys. The boards draw a
/// query's words, fields, and operators in colors a theme gives no other
/// language's tokens, and a theme that sets no `.kit` scope draws each in its
/// family's colors.
fn scope_of(class: TokenClass) -> &'static str {
    match class {
        TokenClass::Keyword => "keyword.kit",
        TokenClass::Function => "function.kit",
        TokenClass::Option => "attribute.kit",
        TokenClass::Meta => "variable.special",
        TokenClass::Field => "property.kit",
        TokenClass::String => "string",
        TokenClass::Number => "number",
        TokenClass::Constant => "constant.builtin.kit",
        TokenClass::Comment => "comment",
        TokenClass::Operator => "operator.kit",
        TokenClass::Bracket | TokenClass::Delimiter => "punctuation.kit",
    }
}

#[cfg(test)]
mod tests {
    use super::{expr_runs, is_kit_path, runs, scope_of, string_syntax};
    use crate::{app, display_map::syntax_theme, table::message::Run, theme::Theme};
    use ratatui::style::{Color, Modifier};
    use std::path::Path;
    use stoat_kit::syntax::highlight::TokenClass;
    use stoat_text::Rope;

    /// Every class draws through a key the syntax theme knows, so no Kit token
    /// goes uncolored for a misspelled key.
    #[test]
    fn every_class_has_a_theme_key() {
        let unknown: Vec<TokenClass> = [
            TokenClass::Keyword,
            TokenClass::Function,
            TokenClass::Option,
            TokenClass::Meta,
            TokenClass::Field,
            TokenClass::String,
            TokenClass::Number,
            TokenClass::Constant,
            TokenClass::Comment,
            TokenClass::Operator,
            TokenClass::Bracket,
            TokenClass::Delimiter,
        ]
        .into_iter()
        .filter(|class| syntax_theme::highlight_id_for_key(scope_of(*class)).is_none())
        .collect();

        assert_eq!(unknown, Vec::<TokenClass>::new());
    }

    /// ermine_night draws a number in its `number` color, the one its table's
    /// int cells take, rather than in the cyan of its other constants. The
    /// scope is the one a number reads in every buffer.
    #[test]
    fn ermine_night_draws_a_number_in_its_number_color() {
        let theme = Theme::from_config(app::embedded_config(), "ermine_night")
            .expect("the shipped theme builds");
        let number = syntax_theme::highlight_id_for_key(scope_of(TokenClass::Number))
            .and_then(syntax_theme::theme_scope_for_id)
            .expect("the number key has a scope");

        assert_eq!(theme.get(&number).fg, Some(Color::Rgb(0xf2, 0xa8, 0x69)));
    }

    /// ermine_night draws a step word bold in magenta, a field in blue, and an
    /// operator, a bracket, and a delimiter in one gray, as board TableRaw draws
    /// a query. A string and a number keep their family colors, which match the
    /// boards.
    ///
    /// A function's name draws as a step word does, a constant in the same
    /// magenta at regular weight, and an option's name in the field blue, as
    /// boards JsonQueryGroup and JsonQueryAt draw them.
    #[test]
    fn ermine_night_draws_kit_tokens_in_the_board_colors() {
        let theme = Theme::from_config(app::embedded_config(), "ermine_night")
            .expect("the shipped theme builds");
        let gray = (Some(Color::Rgb(0x7c, 0x83, 0x90)), false);

        assert_eq!(
            [
                TokenClass::Keyword,
                TokenClass::Field,
                TokenClass::Operator,
                TokenClass::Bracket,
                TokenClass::Delimiter,
                TokenClass::String,
                TokenClass::Number,
                TokenClass::Function,
                TokenClass::Constant,
                TokenClass::Option,
            ]
            .map(|class| drawn(&theme, class)),
            [
                (Some(Color::Rgb(0xc5, 0x9a, 0xf0)), true),
                (Some(Color::Rgb(0x7f, 0xb0, 0xff)), false),
                gray,
                gray,
                gray,
                (Some(Color::Rgb(0x8f, 0xd1, 0x8a)), false),
                (Some(Color::Rgb(0xf2, 0xa8, 0x69)), false),
                (Some(Color::Rgb(0xc5, 0x9a, 0xf0)), true),
                (Some(Color::Rgb(0xc5, 0x9a, 0xf0)), false),
                (Some(Color::Rgb(0x7f, 0xb0, 0xff)), false),
            ],
        );
    }

    /// The foreground and the weight `theme` draws a Kit token of `class` in.
    fn drawn(theme: &Theme, class: TokenClass) -> (Option<Color>, bool) {
        let scope = syntax_theme::highlight_id_for_key(scope_of(class))
            .and_then(syntax_theme::theme_scope_for_id)
            .expect("the class's key has a scope");
        let style = theme.get(&scope);
        (style.fg, style.add_modifier.contains(Modifier::BOLD))
    }

    /// A theme that sets no `.kit` scope draws Kit text in each stem's family
    /// colors, so only a theme that sets them moves a query's colors.
    #[test]
    fn default_dark_keeps_the_family_colors_for_kit() {
        let theme = Theme::from_config(app::embedded_config(), "default_dark")
            .expect("the shipped theme builds");
        let families = [
            "keyword",
            "property",
            "operator",
            "punctuation",
            "function",
            "constant.builtin",
            "attribute",
        ];

        assert_eq!(
            families.map(|family| theme.get(&format!("syntax.{family}.kit"))),
            families.map(|family| theme.get(&format!("syntax.{family}"))),
        );
    }

    /// The runs join to the text, so blanks and a text that forms no token keep their place.
    ///
    /// A lone expression takes the classes that it has inside a filter.
    #[test]
    fn a_text_splits_into_runs_in_the_scopes_of_its_classes() {
        let read = |runs: Vec<Run>| -> Vec<String> {
            runs.into_iter()
                .map(|(text, scope)| format!("{text}<{scope}>"))
                .collect()
        };
        let lone = [
            "as<syntax.function.kit>",
            " <ui.text.muted>",
            "float<syntax.property.kit>",
            " <ui.text.muted>",
            "total<syntax.property.kit>",
        ];
        let step = ["filter<syntax.keyword.kit>", " <ui.text.muted>"];

        assert_eq!(
            [
                read(runs("filter as float total")),
                read(expr_runs("as float total")),
                read(expr_runs("")),
                read(runs("  ")),
            ],
            [
                [&step[..], &lone].concat(),
                lone.to_vec(),
                Vec::new(),
                vec!["  <ui.text.muted>"],
            ],
        );
    }

    #[test]
    fn a_kit_path_is_known_by_its_extension_in_any_case() {
        assert_eq!(
            ["q.kit", "Q.KIT", "dir/q.Kit", "q.kitty", "kit", "q.txt"]
                .map(|path| is_kit_path(Path::new(path))),
            [true, true, true, false, false, false],
        );
    }

    #[test]
    fn a_string_open_on_one_line_leaves_the_next_line_code() {
        let text = Rope::from("\"a\nf\"{b}c");

        assert_eq!(
            [2, 3, 5, 7, 9].map(|offset| string_syntax(&text, offset)),
            [Some("\""), None, Some("\"{}"), None, Some("\"{}")],
        );
    }
}
