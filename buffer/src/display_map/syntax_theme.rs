use crate::{
    diff_map::DiffStatus,
    display_map::highlights::{HighlightStyle, HighlightStyleId, HighlightStyleInterner},
};
use ratatui::style::{Color, Modifier, Style};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use stoat_language::{HighlightId, HighlightMap, LanguageRegistry};
use stoat_theme::Theme;

/// Canonical list of syntax scope stems this build recognizes. Each entry
/// is the tree-sitter capture-name suffix; the full theme scope is
/// `syntax.<entry>`. Tree-sitter capture names match longest-prefix
/// against this list to produce a [`HighlightId`] indexing into
/// [`SyntaxStyles::theme_table`]. Adding a new capture requires adding
/// the stem here and its style to the active theme.
const THEME_KEYS: &[&str] = &[
    "keyword",
    "keyword.control",
    "string",
    "string.escape",
    "comment",
    "comment.doc",
    "function",
    "function.method",
    "function.special",
    "type",
    "type.builtin",
    "type.interface",
    "constant",
    "constant.builtin",
    "boolean",
    "number",
    "operator",
    "punctuation.bracket",
    "punctuation.delimiter",
    "punctuation.special",
    "property",
    "attribute",
    "variable",
    "variable.parameter",
    "variable.special",
    "lifetime",
    "title.markup",
    "link_text.markup",
    "link_uri.markup",
    "emphasis.markup",
    "emphasis.strong.markup",
    "text.literal.markup",
    "strikethrough.markup",
    // Kit's own stems. No capture name has a `kit` part, so no tree-sitter
    // language reaches them, and a theme that sets none colors Kit text by the
    // family each stem falls back to.
    "keyword.kit",
    "property.kit",
    "operator.kit",
    "punctuation.kit",
    "function.kit",
    "constant.builtin.kit",
    "attribute.kit",
    // A structured data file's own stems, which the document of its text
    // colors through. No capture name has a `data` part either, and a theme
    // that sets none colors each by the family it falls back to.
    "property.data",
    "property.quote.data",
    "string.quote.data",
    "string.escape.data",
    "constant.data",
    "punctuation.data",
    "comment.data",
    "type.data",
    "error.data",
];

/// Translate a flat [`THEME_KEYS`] stem into the hierarchical scope used
/// by the [`Theme`]. Tree-sitter captures like `string.escape` become
/// `syntax.string.escape`; legacy suffix form `title.markup` becomes
/// `syntax.markup.title`. Markup-family captures use an inverted order
/// in tree-sitter queries to preserve longest-prefix matching on
/// `.markup`; the theme reorders them so the hierarchy rooted at
/// `syntax.markup` can fall back naturally.
pub fn theme_scope_for_key(key: &str) -> String {
    if let Some(rest) = key.strip_suffix(".markup") {
        // e.g. "emphasis.strong.markup" → "syntax.markup.emphasis.strong"
        return format!("syntax.markup.{rest}");
    }
    match key {
        "boolean" => "syntax.constant.boolean".to_string(),
        "number" => "syntax.constant.numeric".to_string(),
        "lifetime" => "syntax.special.lifetime".to_string(),
        _ => format!("syntax.{key}"),
    }
}

/// Translate a theme-driven [`HighlightId`] into its hierarchical theme scope,
/// returning `None` for [`HighlightId::DEFAULT`]. The id indexes [`THEME_KEYS`],
/// whose stem feeds [`theme_scope_for_key`].
pub fn theme_scope_for_id(id: HighlightId) -> Option<String> {
    if id.is_default() {
        return None;
    }
    THEME_KEYS
        .get(id.0 as usize)
        .map(|key| theme_scope_for_key(key))
}

/// Resolve a [`THEME_KEYS`] stem to the [`HighlightId`] that indexes it, or
/// `None` when the stem is not one this build recognizes.
///
/// The inverse of [`theme_scope_for_id`], for a producer that names a scope
/// directly rather than deriving one from a tree-sitter capture. It is what
/// lets such a producer reach [`SyntaxStyles`] rather than resolving colors
/// against the theme itself, which would bake the current theme into whatever
/// it stores.
pub fn highlight_id_for_key(key: &str) -> Option<HighlightId> {
    THEME_KEYS
        .iter()
        .position(|stem| *stem == key)
        .map(|idx| HighlightId(idx as u32))
}

/// The active theme's syntax colors, as one interned style per [`THEME_KEYS`]
/// stem.
///
/// Style ids mean the same stem under every theme. The interner holds exactly
/// `THEME_KEYS.len()` styles, and [`Self::id_for_highlight`] on `HighlightId(i)`
/// is always `HighlightStyleId(i)`. Token highlights anchored in a buffer
/// outlive the theme they were produced under, so an id has to keep naming the
/// same stem after a switch. That is what lets a theme change swap the retained
/// interner instead of re-deriving every token.
#[derive(Clone)]
pub struct SyntaxStyles {
    pub interner: Arc<HighlightStyleInterner>,
    /// Identifies this table for a consumer memoizing work derived from its
    /// styles. Every [`Self::from_theme`] takes a fresh stamp, and a theme
    /// change is the only thing that rebuilds the table, so an unchanged stamp
    /// is exactly the signal that derived work can be reused. A clone keeps the
    /// stamp, since it resolves every id identically.
    pub generation: u64,
    /// Indexed by [`HighlightId`] (which is itself an index into
    /// [`THEME_KEYS`]). The host populates each language's
    /// [`stoat_language::Language::highlight_map`] using
    /// [`SyntaxStyles::theme_keys`] so per-buffer extraction can
    /// resolve captures directly to entries in this table.
    theme_table: Vec<HighlightStyleId>,
}

impl SyntaxStyles {
    /// Build syntax styles from the active [`Theme`]. Each [`THEME_KEYS`]
    /// stem is translated to a theme scope via [`theme_scope_for_key`]
    /// and the resulting [`Style`] is decomposed into a [`HighlightStyle`]
    /// for the merge-friendly display pipeline.
    pub fn from_theme(theme: &Theme) -> Self {
        static GENERATION: AtomicU64 = AtomicU64::new(0);

        let mut interner = HighlightStyleInterner::default();
        let theme_table: Vec<HighlightStyleId> = THEME_KEYS
            .iter()
            .map(|key| {
                let scope = theme_scope_for_key(key);
                let style = theme.get(&scope);
                interner.push(style_to_highlight_style(&style))
            })
            .collect();
        Self {
            interner: Arc::new(interner),
            generation: GENERATION.fetch_add(1, Ordering::Relaxed),
            theme_table,
        }
    }

    /// Theme keys this style table was built against. Pass to
    /// [`stoat_language::HighlightMap::new`] to build a per-language
    /// capture-index lookup table.
    pub fn theme_keys(&self) -> &'static [&'static str] {
        THEME_KEYS
    }

    /// Resolve a theme-driven [`HighlightId`] to the corresponding
    /// interned [`HighlightStyleId`]. Returns `None` for
    /// [`HighlightId::DEFAULT`] (capture had no theme entry); the
    /// renderer leaves such spans unstyled.
    pub fn id_for_highlight(&self, id: HighlightId) -> Option<HighlightStyleId> {
        if id.is_default() {
            None
        } else {
            self.theme_table.get(id.0 as usize).copied()
        }
    }
}

/// Point every registered language's highlight map at `styles`' theme keys.
///
/// Must run again after a theme swap, since the keys a capture name maps onto
/// are derived from the active theme.
pub fn install_highlight_maps(registry: &LanguageRegistry, styles: &SyntaxStyles) {
    let theme_keys = styles.theme_keys();
    for lang in registry.languages() {
        let map = HighlightMap::new(lang.highlight_capture_names(), theme_keys);
        lang.set_highlight_map(map);
    }
}

pub fn style_to_highlight_style(s: &Style) -> HighlightStyle {
    let mods = s.add_modifier;
    HighlightStyle {
        foreground: s.fg,
        background: s.bg,
        bold: mods.contains(Modifier::BOLD).then_some(true),
        italic: mods.contains(Modifier::ITALIC).then_some(true),
        underline: mods.contains(Modifier::UNDERLINED).then_some(true),
        strikethrough: mods.contains(Modifier::CROSSED_OUT).then_some(true),
    }
}

/// Central theme map for diff gutter / highlight colors. One entry
/// per [`DiffStatus`] plus a default for unchanged lines. Built from
/// `diff.*` scopes on the active [`Theme`]; any missing scope falls
/// back to the built-in defaults so the UI always renders something
/// reasonable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiffTheme {
    pub added: Color,
    pub deleted: Color,
    pub modified: Color,
    /// Color for byte-for-byte relocated content. Deliberately distinct
    /// from added/deleted/modified: moves are not gains or losses, they
    /// are relocations. Muted cyan reads as "neither green nor red"
    /// and matches the convention used by difftastic and IDE move
    /// detectors.
    pub moved: Color,
}

impl Default for DiffTheme {
    fn default() -> Self {
        Self {
            added: Color::Green,
            deleted: Color::Red,
            modified: Color::Yellow,
            moved: Color::Cyan,
        }
    }
}

impl DiffTheme {
    /// Build a [`DiffTheme`] from `diff.*` scopes on the active theme.
    /// Missing `fg` values fall back to the built-in default colors so
    /// themes can omit any entry without the UI breaking.
    pub fn from_theme(theme: &Theme) -> Self {
        let default = Self::default();
        Self {
            added: theme.get("diff.added").fg.unwrap_or(default.added),
            deleted: theme.get("diff.deleted").fg.unwrap_or(default.deleted),
            modified: theme.get("diff.modified").fg.unwrap_or(default.modified),
            moved: theme.get("diff.moved").fg.unwrap_or(default.moved),
        }
    }

    /// Resolve a [`DiffStatus`] to its themed color. Returns `None`
    /// for unchanged lines so callers can leave them unstyled.
    pub fn color_for(&self, status: DiffStatus) -> Option<Color> {
        match status {
            DiffStatus::Unchanged => None,
            DiffStatus::Added => Some(self.added),
            DiffStatus::Modified => Some(self.modified),
            DiffStatus::Moved => Some(self.moved),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DiffTheme, SyntaxStyles, THEME_KEYS, theme_scope_for_key};
    use std::collections::HashSet;
    use stoat_config::parse;
    use stoat_language::{HighlightId, HighlightMap};
    use stoat_theme::Theme;

    fn theme_from(src: &str) -> Theme {
        let (config, errors) = parse(src);
        assert!(errors.is_empty(), "parse errors: {errors:?}");
        Theme::from_config(&config.unwrap(), "t").unwrap()
    }

    #[test]
    fn id_for_highlight_returns_none_for_default() {
        let styles = SyntaxStyles::from_theme(&Theme::empty());
        assert!(styles.id_for_highlight(HighlightId::DEFAULT).is_none());
    }

    #[test]
    fn highlight_id_for_key_inverts_the_theme_key_index() {
        for (idx, key) in THEME_KEYS.iter().enumerate() {
            assert_eq!(
                super::highlight_id_for_key(key),
                Some(HighlightId(idx as u32)),
                "{key} must resolve to its own index"
            );
        }
        assert_eq!(super::highlight_id_for_key("not.a.stem"), None);
    }

    /// A `@punctuation.special` capture, such as YAML's `&` and Rust's
    /// attribute `#`, resolves to its own key rather than to the unstyled
    /// default.
    #[test]
    fn special_punctuation_captures_resolve_to_their_own_key() {
        assert_eq!(
            HighlightMap::new(&["punctuation.special"], THEME_KEYS).get(0),
            super::highlight_id_for_key("punctuation.special").unwrap(),
        );
    }

    #[test]
    fn style_ids_match_across_themes() {
        let two_colors = SyntaxStyles::from_theme(&theme_from(
            r##"theme t {
                syntax.keyword.fg = blue;
                syntax.string.fg = green;
            }"##,
        ));
        let one_color = SyntaxStyles::from_theme(&theme_from(
            r##"theme t {
                syntax.keyword.fg = red;
                syntax.string.fg = red;
            }"##,
        ));

        let keyword = HighlightId(THEME_KEYS.iter().position(|k| *k == "keyword").unwrap() as u32);
        assert_ne!(
            two_colors.interner[two_colors.id_for_highlight(keyword).unwrap()],
            one_color.interner[one_color.id_for_highlight(keyword).unwrap()],
            "themes must resolve keyword differently for this comparison to mean anything"
        );

        for (idx, key) in THEME_KEYS.iter().enumerate() {
            let id = HighlightId(idx as u32);
            assert_eq!(
                two_colors.id_for_highlight(id),
                one_color.id_for_highlight(id),
                "{key} must carry the same id under both themes"
            );
        }
    }

    #[test]
    fn theme_keys_sharing_a_style_keep_distinct_ids() {
        let styles = SyntaxStyles::from_theme(&Theme::empty());
        let ids = (0..THEME_KEYS.len())
            .map(|idx| {
                styles
                    .id_for_highlight(HighlightId(idx as u32))
                    .expect("every theme key must resolve")
            })
            .collect::<HashSet<_>>();

        assert_eq!(
            ids.len(),
            THEME_KEYS.len(),
            "an unstyled theme gives every key the same style, but each still needs its own id"
        );
    }

    #[test]
    fn empty_theme_builds_empty_styles() {
        let styles = SyntaxStyles::from_theme(&Theme::empty());
        for idx in 0..THEME_KEYS.len() {
            let id = HighlightId(idx as u32);
            let style_id = styles
                .id_for_highlight(id)
                .expect("every theme key must resolve");
            let style = &styles.interner[style_id];
            assert_eq!(style.foreground, None);
            assert_eq!(style.background, None);
        }
    }

    #[test]
    fn distinct_theme_keys_get_distinct_styles() {
        let theme = theme_from(
            r##"theme t {
                syntax.keyword = { fg: blue, modifiers: [bold] };
                syntax.string.fg = green;
            }"##,
        );
        let styles = SyntaxStyles::from_theme(&theme);
        let keyword_idx = THEME_KEYS.iter().position(|k| *k == "keyword").unwrap() as u32;
        let string_idx = THEME_KEYS.iter().position(|k| *k == "string").unwrap() as u32;
        let kw = styles.id_for_highlight(HighlightId(keyword_idx)).unwrap();
        let st = styles.id_for_highlight(HighlightId(string_idx)).unwrap();
        assert_ne!(styles.interner[kw], styles.interner[st]);
    }

    #[test]
    fn markup_keys_route_to_syntax_markup_scope() {
        assert_eq!(theme_scope_for_key("title.markup"), "syntax.markup.title");
        assert_eq!(
            theme_scope_for_key("emphasis.markup"),
            "syntax.markup.emphasis"
        );
        assert_eq!(
            theme_scope_for_key("emphasis.strong.markup"),
            "syntax.markup.emphasis.strong"
        );
        assert_eq!(
            theme_scope_for_key("strikethrough.markup"),
            "syntax.markup.strikethrough"
        );
        assert_eq!(
            theme_scope_for_key("link_uri.markup"),
            "syntax.markup.link_uri"
        );
    }

    #[test]
    fn constant_suffix_keys_reroute() {
        assert_eq!(theme_scope_for_key("boolean"), "syntax.constant.boolean");
        assert_eq!(theme_scope_for_key("number"), "syntax.constant.numeric");
        assert_eq!(theme_scope_for_key("lifetime"), "syntax.special.lifetime");
    }

    #[test]
    fn plain_keys_get_syntax_prefix() {
        assert_eq!(theme_scope_for_key("keyword"), "syntax.keyword");
        assert_eq!(theme_scope_for_key("string.escape"), "syntax.string.escape");
    }

    #[test]
    fn diff_theme_covers_every_status() {
        use crate::diff_map::DiffStatus;
        let theme = DiffTheme::default();
        assert!(theme.color_for(DiffStatus::Unchanged).is_none());
        let colors = [
            theme.color_for(DiffStatus::Added).unwrap(),
            theme.color_for(DiffStatus::Modified).unwrap(),
            theme.color_for(DiffStatus::Moved).unwrap(),
        ];
        assert_eq!(
            colors.iter().collect::<HashSet<_>>().len(),
            3,
            "Added/Modified/Moved must be visually distinct"
        );
    }

    #[test]
    fn diff_theme_from_theme_reads_scopes() {
        let theme = theme_from(
            r##"theme t {
                diff.added.fg = green;
                diff.deleted.fg = red;
                diff.modified.fg = yellow;
                diff.moved.fg = cyan;
            }"##,
        );
        let dt = DiffTheme::from_theme(&theme);
        assert_eq!(dt.added, ratatui::style::Color::Green);
        assert_eq!(dt.deleted, ratatui::style::Color::Red);
        assert_eq!(dt.modified, ratatui::style::Color::Yellow);
        assert_eq!(dt.moved, ratatui::style::Color::Cyan);
    }

    #[test]
    fn diff_theme_from_empty_theme_uses_defaults() {
        let dt = DiffTheme::from_theme(&Theme::empty());
        assert_eq!(dt, DiffTheme::default());
    }
}
