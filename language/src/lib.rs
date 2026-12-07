pub mod brackets;
pub mod grammar;
pub mod highlight;
pub mod highlight_map;
pub mod indent;
pub mod language;
pub mod structural_diff;
pub mod symbols;
pub mod syntax_map;
#[cfg(test)]
pub(crate) mod test_util;
pub mod textobject;

pub use brackets::{matching_bracket, matching_bracket_from_tree};
pub use highlight::{
    HighlightSpan, SyntaxState, drop_syntax_in_background, edit_tree, extract_highlights, parse,
    parse_rope, parse_rope_cancellable, parse_rope_range,
};
pub use highlight_map::{HighlightId, HighlightMap};
pub use indent::{IndentQueries, line_leading_whitespace, newline_indent, suggested_indent};
pub use language::{Language, LanguageRegistry, language_for_fence_token};
pub use symbols::{
    RefKind, RefSite, ScopeSegment, SymbolDef, SymbolKind, enclosing_symbol_item,
    extract_references, extract_symbols, grammar_yields_symbols, scope_chain,
};
pub use syntax_map::{
    LayerKey, LayerSummary, SyntaxLayer, SyntaxMap, SyntaxMapCapture, SyntaxSnapshot,
};
pub use textobject::{
    ObjectWindow, collect_capture_ranges, collect_capture_starts, find_smallest_capture_at,
};
pub use tree_sitter::{Node, Query, Tree};
