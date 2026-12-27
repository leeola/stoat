//! Runtime theme built from `theme NAME { ... }` blocks in the DSL config.
//!
//! A [`Theme`] is a palette, a scope → [`Style`] map, and the frames and text
//! scales of the chrome's [`PanelRole`]s and [`TypeRole`]s. Style lookups
//! use progressive-broadening fallback so tree-sitter captures like
//! `syntax.keyword.control` inherit from `syntax.keyword` when unspecified.
//!
//! [`pool::ThemePool`] holds the themes the editor can switch between, and
//! converts a VS Code color theme into a theme block when something first
//! resolves it.

use ratatui::style::{Color, Modifier, Style};
use snafu::{OptionExt, Snafu};
use std::{collections::HashMap, ops::RangeInclusive};
use stoat_config::{Config, Expr, Setting, Spanned, Statement, ThemeBlock, Value};
use stoatty_protocol::command::PanelShadow;

pub mod pool;
mod vscode;

/// The text_run scale of full-size text, which fills one cell.
///
/// It is also the unit a scale counts in, so the cells a run of scaled text
/// spans are its scaled width over this.
pub const FULL_CELL_SCALE: u16 = 256;

#[derive(Debug, Clone)]
pub struct Theme {
    pub name: String,
    palette: HashMap<String, Color>,
    styles: HashMap<String, Style>,
    metrics: HashMap<String, HashMap<String, Metric>>,
}

impl Theme {
    /// Empty theme. [`Theme::get`] returns [`Style::default`] for every scope.
    pub fn empty() -> Self {
        Self {
            name: String::new(),
            palette: HashMap::new(),
            styles: HashMap::new(),
            metrics: HashMap::new(),
        }
    }

    /// Look up a scope with progressive-broadening fallback: exact match,
    /// then parent (`a.b.c` → `a.b` → `a`), then [`Style::default`].
    pub fn get(&self, scope: &str) -> Style {
        self.try_get(scope).unwrap_or_default()
    }

    pub fn try_get(&self, scope: &str) -> Option<Style> {
        std::iter::successors(Some(scope), |s| Some(s.rsplit_once('.')?.0))
            .find_map(|s| self.styles.get(s).copied())
    }

    /// The style the theme sets for `scope` itself, without the broader scopes
    /// [`Self::try_get`] falls back through.
    ///
    /// A caller that falls back to another scope than the parent tells an unset
    /// scope apart with it. `ui.text.disabled` broadens to `ui.text`, which every
    /// theme sets, so [`Self::try_get`] never answers that it is unset.
    pub fn try_get_own(&self, scope: &str) -> Option<Style> {
        self.styles.get(scope).copied()
    }

    pub fn palette_get(&self, name: &str) -> Option<Color> {
        self.palette.get(name).copied()
    }

    /// The style the text caret paints with.
    ///
    /// A caret drawn in the same colors as the text beneath it is invisible, so
    /// a theme expressing no cursor style falls back to reverse video rather
    /// than to no style at all. A theme that does style the scope, or any
    /// broader one [`Self::get`] falls back through, is returned untouched.
    pub fn cursor_style(&self) -> Style {
        let style = self.get(scope::UI_CURSOR);
        if style == Style::default() {
            return Style::default().add_modifier(Modifier::REVERSED);
        }

        style
    }

    /// The style a list paints its selected row with.
    ///
    /// Every list reads `ui.list.selected`, so a theme that sets it gives all
    /// lists one selected row. A theme that leaves it unset paints a list's row
    /// with `fallback`, the selection scope that list names for itself.
    pub fn list_selected(&self, fallback: &str) -> Style {
        self.try_get(scope::UI_LIST_SELECTED)
            .unwrap_or_else(|| self.get(fallback))
    }

    /// The style a list paints the characters its query matched with.
    ///
    /// A theme that leaves `ui.list.match` unset paints them with
    /// `ui.search.match`.
    pub fn list_match(&self) -> Style {
        // A theme inherits its parent's scopes field by field, and a list match
        // that a parent sets with a background keeps that background in every
        // child. The fallback lets a parent leave the list scopes unset.
        self.try_get(scope::UI_LIST_MATCH)
            .unwrap_or_else(|| self.get(scope::UI_SEARCH_MATCH))
    }

    /// The style of the tag a File Header gives a file that a merge in progress
    /// left unmerged, `vcs.conflict.tag`.
    ///
    /// A theme that leaves the scope unset gives the tag no box, and its text
    /// takes the foreground of `vcs.conflict.header`, as the conflict view's
    /// own tag falls back to the conflict header's color.
    pub fn conflict_tag_style(&self) -> Style {
        self.tag_style(scope::VCS_CONFLICT_TAG, scope::VCS_CONFLICT_HEADER)
    }

    /// The style of the tag a File Header gives a modified file that a merge in
    /// progress changed clean, `diff.kind.merged`.
    ///
    /// A theme that leaves the scope unset gives the tag no box, and its text
    /// takes the foreground of `vcs.conflict.theirs`, the side a merge brings
    /// in.
    pub fn merged_tag_style(&self) -> Style {
        self.tag_style(scope::DIFF_KIND_MERGED, scope::VCS_CONFLICT_THEIRS)
    }

    /// The style of `tag`, or with `tag` unset the foreground of `mark` alone,
    /// so the tag draws its text with no box.
    pub fn tag_style(&self, tag: &str, mark: &str) -> Style {
        self.try_get(tag).unwrap_or_else(|| Style {
            fg: self.get(mark).fg,
            ..Style::default()
        })
    }

    /// The frame a panel in `role` draws with.
    ///
    /// A theme sets the frame under `ui.panel.<role>` with the fields `radius`,
    /// `shadow`, `inset_x`, and `above_pools`. Each field the theme leaves unset
    /// answers Ermine's value, so a theme that sets none of them draws Ermine's
    /// chrome.
    pub fn panel(&self, role: PanelRole) -> PanelSpec {
        let ermine = role.ermine();
        let scope = role.scope();

        // `resolve_metric` admits only whole numbers the field holds, so the
        // casts are exact.
        PanelSpec {
            corner_radius: match self.metric(scope, "radius") {
                Some(Metric::Number(n)) => n as u8,
                _ => ermine.corner_radius,
            },
            shadow: match self.metric(scope, "shadow") {
                Some(Metric::Shadow(shadow)) => shadow,
                _ => ermine.shadow,
            },
            inset_x: match self.metric(scope, "inset_x") {
                Some(Metric::Number(n)) => n as u8,
                _ => ermine.inset_x,
            },
            above_pools: match self.metric(scope, "above_pools") {
                Some(Metric::Bool(above)) => above,
                _ => ermine.above_pools,
            },
        }
    }

    /// The text_run scale, in 256ths of a cell, that the theme gives chrome
    /// text in `role`.
    ///
    /// A theme sets it as the `scale` field of `ui.type.<role>`, and an unset
    /// field answers Ermine's scale.
    pub fn themed_type_scale(&self, role: TypeRole) -> u16 {
        match self.metric(role.scope(), "scale") {
            Some(Metric::Number(n)) => n as u16,
            _ => role.ermine_scale(),
        }
    }

    fn metric(&self, scope: &str, field: &str) -> Option<Metric> {
        self.metrics.get(scope)?.get(field).copied()
    }

    /// Build the theme named `name` from all `theme` blocks in `config`.
    ///
    /// A thin wrapper over [`Self::from_blocks`] passing `config.themes` as the
    /// pool. See it for the inheritance and layering contract.
    pub fn from_config(config: &Config, name: &str) -> Result<Theme, ThemeError> {
        let all: Vec<&Spanned<ThemeBlock>> = config.themes.iter().collect();
        Self::from_blocks(name, &all)
    }

    /// Build the theme named `name` from a pool of `theme` blocks gathered from
    /// one or more [`Config`]s.
    ///
    /// The named theme's blocks are taken from the pool in pool order, so
    /// same-name blocks layer. A built-in theme's blocks followed by a user's
    /// therefore give the user field-by-field overrides. If a block declares
    /// `inherits PARENT`, the parent theme is resolved the same way and its
    /// blocks are prepended, so the child overrides the parent.
    ///
    /// Resolution then runs in two phases over the assembled blocks. First the
    /// palette `let`s build the palette, later same-name lets winning and each
    /// resolving against the palette so far. Then the scope settings resolve
    /// against the finished palette, so a palette override anywhere recolors
    /// every scope referencing that name.
    ///
    /// Fails with [`ThemeError::ThemeNotFound`] when `name` or a named parent
    /// has no block in the pool, or [`ThemeError::InheritanceCycle`] when the
    /// `inherits` chain loops.
    pub fn from_blocks(
        name: &str,
        all_themes: &[&Spanned<ThemeBlock>],
    ) -> Result<Theme, ThemeError> {
        let blocks = collect_theme_blocks(name, all_themes, &mut Vec::new())?;

        let mut palette: HashMap<String, Color> = HashMap::new();
        let mut fields = ScopeFields::default();

        for block in &blocks {
            for stmt in &block.node.statements {
                if let Statement::Let(l) = &stmt.node {
                    let color = resolve_color_from_expr(&l.value.node, &palette)?;
                    palette.insert(l.name.node.clone(), color);
                }
            }
        }

        for block in &blocks {
            for stmt in &block.node.statements {
                if let Statement::Setting(s) = &stmt.node {
                    apply_setting(s, &palette, &mut fields)?;
                }
            }
        }

        let mut scope_set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        scope_set.extend(fields.fg.keys().cloned());
        scope_set.extend(fields.bg.keys().cloned());
        scope_set.extend(fields.mods.keys().cloned());

        let mut styles = HashMap::new();
        for scope in scope_set {
            let mut style = Style::default();
            if let Some(&c) = fields.fg.get(&scope) {
                style = style.fg(c);
            }
            if let Some(&c) = fields.bg.get(&scope) {
                style = style.bg(c);
            }
            if let Some(&m) = fields.mods.get(&scope)
                && !m.is_empty()
            {
                style = style.add_modifier(m);
            }
            styles.insert(scope, style);
        }

        Ok(Theme {
            name: name.to_string(),
            palette,
            styles,
            metrics: fields.metrics,
        })
    }
}

/// An elevation of floating chrome, which a theme gives its own frame.
///
/// An island is the panel each pane, dock, and terminal sits on. A popout hangs
/// off the chrome it extends, such as a tab popout or an inline expansion. An
/// overlay floats above everything else, such as a modal, a hover card, or the
/// completion list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PanelRole {
    Island,
    Popout,
    Overlay,
}

impl PanelRole {
    fn scope(self) -> &'static str {
        match self {
            PanelRole::Island => scope::UI_PANEL_ISLAND,
            PanelRole::Popout => scope::UI_PANEL_POPOUT,
            PanelRole::Overlay => scope::UI_PANEL_OVERLAY,
        }
    }

    /// Ermine's frame for the role, which each field a theme leaves unset
    /// falls back to.
    fn ermine(self) -> PanelSpec {
        // An island takes no inset, because its sides reach out past its cells
        // instead, into the window's chrome columns and the gaps between
        // panes, to stand 8 px from each. An inset hides the outer pixels of
        // each pane's first and last column.
        let (corner_radius, shadow, inset_x, above_pools) = match self {
            PanelRole::Island => (6, PanelShadow::None_, 0, false),
            PanelRole::Popout => (4, PanelShadow::Overhang, 0, false),
            PanelRole::Overlay => (6, PanelShadow::Drop, 0, true),
        };
        PanelSpec {
            corner_radius,
            shadow,
            inset_x,
            above_pools,
        }
    }
}

/// The frame a theme gives one [`PanelRole`].
///
/// Each field but `inset_x` means what the same-named field of a
/// [`PanelCommand`](stoatty_protocol::command::PanelCommand) means. `inset_x`
/// stands the box inside its cells on each side, as
/// [`Edge::symmetric`](stoatty_protocol::command::Edge::symmetric) states it
/// for a role's panel. The radius and the inset are logical pixels, so they
/// keep their size under font zoom.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PanelSpec {
    pub corner_radius: u8,
    pub shadow: PanelShadow,
    pub inset_x: u8,
    pub above_pools: bool,
}

/// A step of the chrome type scale, named by the text it sizes.
///
/// Every glyph shares one monospace face, so chrome hierarchy comes from the
/// scale of a text run. A theme sets each step under `ui.type.<role>`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TypeRole {
    /// Modal titles.
    Title,
    /// Code and other full-size text.
    Body,
    /// Tabs, the status bar, and chips.
    Ui,
    /// Section headers, banner rows, and other 11 px chrome text, one step
    /// under [`TypeRole::Ui`].
    Caption,
    /// Gutter numbers and counts.
    Small,
    /// The mode label, such as `NOR`.
    Mode,
}

impl TypeRole {
    fn scope(self) -> &'static str {
        match self {
            TypeRole::Title => scope::UI_TYPE_TITLE,
            TypeRole::Body => scope::UI_TYPE_BODY,
            TypeRole::Ui => scope::UI_TYPE_UI,
            TypeRole::Caption => scope::UI_TYPE_CAPTION,
            TypeRole::Small => scope::UI_TYPE_SMALL,
            TypeRole::Mode => scope::UI_TYPE_MODE,
        }
    }

    /// Ermine's scale for the role, which an unset `scale` field falls back to.
    fn ermine_scale(self) -> u16 {
        match self {
            TypeRole::Title => 320,
            TypeRole::Body => FULL_CELL_SCALE,
            TypeRole::Ui => 232,
            TypeRole::Caption => 216,
            TypeRole::Small | TypeRole::Mode => 208,
        }
    }
}

/// A theme field that sets a number, a shadow, or a flag instead of a color.
#[derive(Debug, Clone, Copy)]
enum Metric {
    Number(f64),
    Shadow(PanelShadow),
    Bool(bool),
}

/// The fields a theme's settings set per scope, gathered before they resolve
/// into a [`Theme`].
#[derive(Default)]
struct ScopeFields {
    fg: HashMap<String, Color>,
    bg: HashMap<String, Color>,
    mods: HashMap<String, Modifier>,
    metrics: HashMap<String, HashMap<String, Metric>>,
}

/// Flatten a theme's inheritance chain into the blocks to resolve, parent
/// first so a child's statements override.
///
/// Collects every block in `all_themes` named `name`, preserving pool order so
/// same-name blocks still layer, then prepends the parent chain when a block
/// declares `inherits PARENT`. `visiting` carries the names currently being
/// resolved so a loop is caught instead of recursing forever.
fn collect_theme_blocks<'a>(
    name: &str,
    all_themes: &[&'a Spanned<ThemeBlock>],
    visiting: &mut Vec<String>,
) -> Result<Vec<&'a Spanned<ThemeBlock>>, ThemeError> {
    if visiting.iter().any(|n| n == name) {
        return InheritanceCycleSnafu {
            name: name.to_string(),
        }
        .fail();
    }

    let own: Vec<&'a Spanned<ThemeBlock>> = all_themes
        .iter()
        .copied()
        .filter(|t| t.node.name.node == name)
        .collect();
    if own.is_empty() {
        return ThemeNotFoundSnafu {
            name: name.to_string(),
        }
        .fail();
    }

    let mut blocks = Vec::new();
    if let Some(parent) = own.iter().find_map(|b| b.node.parent.as_ref()) {
        visiting.push(name.to_string());
        blocks.extend(collect_theme_blocks(&parent.node, all_themes, visiting)?);
        visiting.pop();
    }
    blocks.extend(own);
    Ok(blocks)
}

fn apply_setting(
    setting: &Setting,
    palette: &HashMap<String, Color>,
    fields: &mut ScopeFields,
) -> Result<(), ThemeError> {
    let path: Vec<&str> = setting.path.iter().map(|p| p.node.as_str()).collect();
    if let Value::Map(entries) = &setting.value.node {
        let scope = path.join(".");
        for (key, value) in entries {
            apply_field(&scope, key.node.as_str(), &value.node, palette, fields)?;
        }
        return Ok(());
    }

    let Some((field, scope_parts)) = path.split_last() else {
        return InvalidScopePathSnafu {
            path: String::new(),
        }
        .fail();
    };
    if scope_parts.is_empty() {
        return InvalidScopePathSnafu {
            path: path.join("."),
        }
        .fail();
    }
    let scope = scope_parts.join(".");
    apply_field(&scope, field, &setting.value.node, palette, fields)
}

fn apply_field(
    scope: &str,
    field: &str,
    value: &Value,
    palette: &HashMap<String, Color>,
    fields: &mut ScopeFields,
) -> Result<(), ThemeError> {
    match field {
        "fg" => {
            fields
                .fg
                .insert(scope.to_string(), resolve_color_from_value(value, palette)?);
        },
        "bg" => {
            fields
                .bg
                .insert(scope.to_string(), resolve_color_from_value(value, palette)?);
        },
        "modifiers" => {
            fields
                .mods
                .insert(scope.to_string(), resolve_modifiers(value)?);
        },
        "radius" | "inset_x" | "scale" | "shadow" | "above_pools" => {
            let Some(metric) = resolve_metric(field, value) else {
                return InvalidMetricValueSnafu {
                    scope: scope.to_string(),
                    field: field.to_string(),
                    value: format!("{value:?}"),
                }
                .fail();
            };
            fields
                .metrics
                .entry(scope.to_string())
                .or_default()
                .insert(field.to_string(), metric);
        },
        other => {
            return UnknownFieldSnafu {
                scope: scope.to_string(),
                field: other.to_string(),
            }
            .fail();
        },
    }
    Ok(())
}

fn resolve_color_from_expr(
    expr: &Expr,
    palette: &HashMap<String, Color>,
) -> Result<Color, ThemeError> {
    match expr {
        Expr::Value(v) => resolve_color_from_value(v, palette),
        Expr::Variable(name) => lookup_named_or_palette(name, palette),
        Expr::If { .. } => UnsupportedExprSnafu.fail(),
    }
}

fn resolve_color_from_value(
    value: &Value,
    palette: &HashMap<String, Color>,
) -> Result<Color, ThemeError> {
    match value {
        Value::Ident(name) => lookup_named_or_palette(name, palette),
        Value::String(s) => parse_color_string(s),
        other => InvalidColorValueSnafu {
            value: format!("{other:?}"),
        }
        .fail(),
    }
}

fn lookup_named_or_palette(
    name: &str,
    palette: &HashMap<String, Color>,
) -> Result<Color, ThemeError> {
    palette
        .get(name)
        .copied()
        .or_else(|| named_color(name))
        .context(UnknownColorSnafu {
            name: name.to_string(),
        })
}

fn parse_color_string(s: &str) -> Result<Color, ThemeError> {
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() != 6 {
            return InvalidHexColorSnafu {
                value: s.to_string(),
            }
            .fail();
        }
        let r = u8::from_str_radix(&hex[0..2], 16)
            .ok()
            .context(InvalidHexColorSnafu {
                value: s.to_string(),
            })?;
        let g = u8::from_str_radix(&hex[2..4], 16)
            .ok()
            .context(InvalidHexColorSnafu {
                value: s.to_string(),
            })?;
        let b = u8::from_str_radix(&hex[4..6], 16)
            .ok()
            .context(InvalidHexColorSnafu {
                value: s.to_string(),
            })?;
        return Ok(Color::Rgb(r, g, b));
    }
    if let Some(inner) = s.strip_prefix("ansi(").and_then(|t| t.strip_suffix(')')) {
        let n: u8 = inner.trim().parse().ok().context(InvalidColorValueSnafu {
            value: s.to_string(),
        })?;
        return Ok(Color::Indexed(n));
    }
    named_color(s).context(UnknownColorSnafu {
        name: s.to_string(),
    })
}

fn named_color(s: &str) -> Option<Color> {
    let norm = s.replace(['_', '-'], "").to_lowercase();
    Some(match norm.as_str() {
        "black" => Color::Black,
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" => Color::Magenta,
        "cyan" => Color::Cyan,
        "gray" | "grey" => Color::Gray,
        "darkgray" | "darkgrey" => Color::DarkGray,
        "lightred" => Color::LightRed,
        "lightgreen" => Color::LightGreen,
        "lightyellow" => Color::LightYellow,
        "lightblue" => Color::LightBlue,
        "lightmagenta" => Color::LightMagenta,
        "lightcyan" => Color::LightCyan,
        "white" => Color::White,
        "reset" => Color::Reset,
        _ => return None,
    })
}

fn resolve_modifiers(value: &Value) -> Result<Modifier, ThemeError> {
    match value {
        Value::Array(items) => {
            let mut m = Modifier::empty();
            for item in items {
                match &item.node {
                    Value::Ident(name) => m |= named_modifier(name)?,
                    other => {
                        return InvalidModifierSnafu {
                            value: format!("{other:?}"),
                        }
                        .fail();
                    },
                }
            }
            Ok(m)
        },
        other => InvalidModifierSnafu {
            value: format!("{other:?}"),
        }
        .fail(),
    }
}

fn named_modifier(s: &str) -> Result<Modifier, ThemeError> {
    let norm = s.replace(['_', '-'], "").to_lowercase();
    Ok(match norm.as_str() {
        "bold" => Modifier::BOLD,
        "italic" => Modifier::ITALIC,
        "underlined" | "underline" => Modifier::UNDERLINED,
        "reversed" | "reverse" => Modifier::REVERSED,
        "dim" => Modifier::DIM,
        "crossedout" | "crossed" | "strikethrough" => Modifier::CROSSED_OUT,
        "slowblink" => Modifier::SLOW_BLINK,
        "rapidblink" => Modifier::RAPID_BLINK,
        "hidden" => Modifier::HIDDEN,
        _ => {
            return UnknownModifierSnafu {
                name: s.to_string(),
            }
            .fail();
        },
    })
}

/// The metric that `value` sets `field` to, or [`None`] when the value does
/// not fit the field.
fn resolve_metric(field: &str, value: &Value) -> Option<Metric> {
    match (field, value) {
        ("radius" | "inset_x", &Value::Number(n)) => {
            whole_number_in(n, 0.0..=f64::from(u8::MAX)).map(Metric::Number)
        },
        // A scale of zero draws no text, and the text width math divides by
        // the scale.
        ("scale", &Value::Number(n)) => {
            whole_number_in(n, 1.0..=f64::from(u16::MAX)).map(Metric::Number)
        },
        ("shadow", Value::Ident(name)) => named_shadow(name).map(Metric::Shadow),
        ("above_pools", &Value::Bool(b)) => Some(Metric::Bool(b)),
        _ => None,
    }
}

fn whole_number_in(n: f64, range: RangeInclusive<f64>) -> Option<f64> {
    (n.fract() == 0.0 && range.contains(&n)).then_some(n)
}

fn named_shadow(name: &str) -> Option<PanelShadow> {
    Some(match name {
        "none" => PanelShadow::None_,
        "drop" => PanelShadow::Drop,
        "tucked" => PanelShadow::Tucked,
        "overhang" => PanelShadow::Overhang,
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq, Snafu)]
#[snafu(visibility(pub))]
pub enum ThemeError {
    #[snafu(display("theme '{name}' not found in config"))]
    ThemeNotFound {
        name: String,
        #[snafu(implicit)]
        location: snafu::Location,
    },
    #[snafu(display("theme inheritance cycle through '{name}'"))]
    InheritanceCycle {
        name: String,
        #[snafu(implicit)]
        location: snafu::Location,
    },
    /// A VSCode theme file reached by the resolved theme's inheritance chain
    /// is not readable as a color theme. Raised when the theme is selected
    /// rather than when the file is read, since the file is only converted
    /// once something resolves it.
    #[snafu(display("theme {name} failed: {message}"))]
    ImportFailed {
        name: String,
        message: String,
        #[snafu(implicit)]
        location: snafu::Location,
    },
    #[snafu(display("unknown palette ref or named color: '{name}'"))]
    UnknownColor {
        name: String,
        #[snafu(implicit)]
        location: snafu::Location,
    },
    #[snafu(display("invalid hex color: '{value}'"))]
    InvalidHexColor {
        value: String,
        #[snafu(implicit)]
        location: snafu::Location,
    },
    #[snafu(display("invalid color value: {value}"))]
    InvalidColorValue {
        value: String,
        #[snafu(implicit)]
        location: snafu::Location,
    },
    /// A panel or type field holds a value of the wrong kind, an unknown shadow
    /// name, or a number that is not a whole number in the field's range.
    #[snafu(display("invalid value for theme field '{field}' at scope '{scope}': {value}"))]
    InvalidMetricValue {
        scope: String,
        field: String,
        value: String,
        #[snafu(implicit)]
        location: snafu::Location,
    },
    #[snafu(display("invalid scope path: '{path}'"))]
    InvalidScopePath {
        path: String,
        #[snafu(implicit)]
        location: snafu::Location,
    },
    #[snafu(display("unknown theme field '{field}' at scope '{scope}'"))]
    UnknownField {
        scope: String,
        field: String,
        #[snafu(implicit)]
        location: snafu::Location,
    },
    #[snafu(display("unknown modifier: '{name}'"))]
    UnknownModifier {
        name: String,
        #[snafu(implicit)]
        location: snafu::Location,
    },
    #[snafu(display("invalid modifier value: {value}"))]
    InvalidModifier {
        value: String,
        #[snafu(implicit)]
        location: snafu::Location,
    },
    #[snafu(display("if-expressions are not supported inside theme blocks"))]
    UnsupportedExpr {
        #[snafu(implicit)]
        location: snafu::Location,
    },
}

/// Typed constants for every UI scope. Call sites use these instead of
/// string literals so typos become compile errors. Syntax scopes
/// (`syntax.*`) stay free-form to accommodate open-ended tree-sitter
/// capture names with fallback.
pub mod scope {
    pub const UI_BACKGROUND: &str = "ui.background";
    pub const UI_SURFACE_CHROME: &str = "ui.surface.chrome";

    /// The window ground, the background in the window margins and the gaps
    /// between the islands.
    ///
    /// A theme that leaves it unset grounds the window on [`UI_SURFACE_CHROME`],
    /// which also inks the chips that sit on the ground.
    pub const UI_SURFACE_GROUND: &str = "ui.surface.ground";
    pub const UI_SURFACE_OVERLAY: &str = "ui.surface.overlay";
    pub const UI_SURFACE_RAISED: &str = "ui.surface.raised";

    /// The diagnostic popover's box, the background its fill and the foreground
    /// its border.
    pub const UI_POPOVER: &str = "ui.popover";
    pub const UI_TEXT: &str = "ui.text";
    pub const UI_TEXT_MUTED: &str = "ui.text.muted";
    pub const UI_TEXT_DIM: &str = "ui.text.dim";
    pub const UI_TEXT_DISABLED: &str = "ui.text.disabled";

    /// Style for inserted virtual text such as LSP inlay hints, keeping them
    /// visually distinct from the surrounding source.
    pub const UI_VIRTUAL_INLAY: &str = "ui.virtual.inlay";

    /// The Wrap Mark that opens each continuation row of a soft-wrapped line.
    /// A theme that gives it no foreground draws the mark in
    /// [`UI_TEXT_DISABLED`].
    pub const UI_VIRTUAL_WRAP: &str = "ui.virtual.wrap";

    /// The guide a line of Structured Text draws at each indent step its
    /// nesting reaches, in its foreground. A theme that gives it no
    /// foreground draws no guides.
    pub const UI_INDENT_GUIDE: &str = "ui.virtual.indent_guide";

    /// The chip a fold's placeholder draws as in a plain editor, as its
    /// foreground and its box.
    ///
    /// A theme that leaves it unset draws the placeholder as the text around
    /// it.
    pub const UI_FOLD_CHIP: &str = "ui.fold.chip";

    /// The arrows a gutter's fold lane draws on the first line of each fold
    /// range, as their foreground.
    ///
    /// A theme that leaves it unset draws them in the line numbers' color.
    pub const UI_GUTTER_FOLD: &str = "ui.gutter.fold";

    /// The cursor line's number in a gutter with a fold lane, as its
    /// foreground.
    ///
    /// A theme that leaves it unset draws the number as the others.
    pub const UI_GUTTER_FOLD_SELECTED: &str = "ui.gutter.fold.selected";

    /// The colon and column of a gutter's `line:column` label, as their
    /// foreground, after the line in the numbers' color.
    ///
    /// A theme that leaves it unset draws the whole label as the numbers.
    pub const UI_GUTTER_COLUMN: &str = "ui.gutter.column";

    /// The mark a gutter sets on each line that the last sort of a data file
    /// wrote, as its foreground.
    ///
    /// A theme that leaves it unset draws the mark as the numbers.
    pub const UI_GUTTER_MOVED: &str = "ui.gutter.moved";

    pub const UI_CURSOR: &str = "ui.cursor";
    pub const UI_CURSOR_INPUT: &str = "ui.cursor.input";

    /// The fill behind every row of the focused plain editor's cursor line,
    /// across its gutter. A theme that gives it no background fills no line.
    pub const UI_CURSORLINE: &str = "ui.cursorline";

    /// The fill behind the cursor line of an editor that shows a data file,
    /// as Structured Text or as Text under its header strip.
    ///
    /// A theme that leaves it unset fills the line in [`UI_CURSORLINE`].
    pub const UI_CURSORLINE_DATA: &str = "ui.cursorline.data";

    pub const UI_SELECTION: &str = "ui.selection";
    pub const UI_SELECTION_EDITOR: &str = "ui.selection.editor";
    pub const UI_SELECTION_REVERSED: &str = "ui.selection.reversed";

    pub const UI_SEARCH_MATCH: &str = "ui.search.match";

    /// The selected row of every list. A theme that leaves it unset paints each
    /// list's row with the selection scope that list names for itself.
    pub const UI_LIST_SELECTED: &str = "ui.list.selected";
    /// The characters a list's query matched. A theme that leaves it unset
    /// paints them with [`UI_SEARCH_MATCH`].
    pub const UI_LIST_MATCH: &str = "ui.list.match";
    /// The row of a list that another pane shows, such as the file a commit's
    /// diff preview stands on in the commits view's files table.
    ///
    /// It marks where the reader is without taking the selection's look, since
    /// the keys move the preview rather than this row.
    pub const UI_LIST_CURRENT: &str = "ui.list.current";
    /// The `M` at the right end of a list row that names a file with changes in
    /// the work tree, such as a row of the File Finder.
    ///
    /// A theme that leaves it unset paints the mark in [`DIFF_MODIFIED`].
    pub const UI_LIST_MODIFIED: &str = "ui.list.modified";
    /// The dot at the right end of a list row that names an open buffer with
    /// unsaved edits, such as a row of the Buffer Finder.
    ///
    /// A theme that leaves it unset draws no dot.
    pub const UI_LIST_DIRTY: &str = "ui.list.dirty";
    /// The chip at the right end of a filter modal's header row that names the
    /// active scope, such as the file finder's pill of the list on show.
    pub const UI_CHIP: &str = "ui.chip";

    pub const UI_HIGHLIGHT_READ: &str = "ui.highlight.read";
    pub const UI_HIGHLIGHT_WRITE: &str = "ui.highlight.write";

    pub const UI_BORDER_FOCUSED: &str = "ui.border.focused";
    pub const UI_BORDER_INACTIVE: &str = "ui.border.inactive";
    /// The label a read-only editor pane draws inside stoatty where it breaks
    /// the top edge of [`UI_READONLY_FRAME`]'s ring, such as `read only · gzip`.
    ///
    /// A theme that sets only `ui.readonly` colors the label and the ring
    /// both, since a lookup broadens a scope to its parent.
    pub const UI_READONLY_LABEL: &str = "ui.readonly.label";
    /// The dashed ring a read-only editor pane draws around its text area
    /// inside stoatty.
    ///
    /// A theme that leaves it unset draws no ring and no label, so the status
    /// row is the pane's only read-only mark.
    pub const UI_READONLY_FRAME: &str = "ui.readonly.frame";
    /// The `text` chip that opens the header strip of a data file shown as
    /// Text, as its foreground and its box.
    ///
    /// The strip's other words take [`UI_TEXT_MUTED`].
    pub const UI_DATA_STRIP_CHIP: &str = "ui.data.strip.chip";
    /// The box that holds a note over or under the text a query is hosted over,
    /// as its text's foreground and its background.
    pub const UI_DATA_BOX: &str = "ui.data.box";
    /// The rule along the foot of the header strip, as its foreground.
    pub const UI_DATA_STRIP_RULE: &str = "ui.data.strip.rule";
    /// The vertical rule that parts the header strip's gzip words from its
    /// chord, and the count on the chip row of a query hosted over a file's
    /// text from the words after it, as its foreground.
    pub const UI_DATA_STRIP_GAP: &str = "ui.data.strip.gap";
    /// The chord that flips the header strip's file back to Data View, as
    /// its foreground.
    pub const UI_DATA_STRIP_KEY: &str = "ui.data.strip.key";
    /// The format word, such as `json`, that opens the header strip of
    /// Structured Text, as its foreground and weight.
    pub const UI_DATA_STRIP_FORMAT: &str = "ui.data.strip.format";
    /// The words of the Structured Text strip's view switch for the views the
    /// pane does not show, as their foreground.
    pub const UI_DATA_STRIP_VIEW: &str = "ui.data.strip.view";
    /// The word of the view switch for the view the pane shows, as its
    /// foreground and its box.
    ///
    /// A theme that sets only `ui.data.strip.view` draws this word as the
    /// others, with no box.
    pub const UI_DATA_STRIP_VIEW_LIT: &str = "ui.data.strip.view.lit";
    /// The `view formatted` chip of a Structured Text strip whose pane draws
    /// its text in View Format, as its foreground and its box.
    ///
    /// The status row reads the chip's words after the format word in its
    /// foreground.
    pub const UI_DATA_STRIP_STATE: &str = "ui.data.strip.state";
    /// The chip before the status row's file name that says the file shows
    /// in Data View, as its foreground and its box.
    ///
    /// A theme that leaves the background unset draws the chip's words with
    /// no box.
    pub const UI_DATA_CHIP: &str = "ui.data.chip";
    /// The chip after a problem's line note in Structured Text, which shows
    /// a fix chord and the labels of the line's fixes, such as `Space T a
    /// remove`, as its foreground and its box.
    ///
    /// What a hosted query's head says of a refusal ends in the same chip where an
    /// edit repairs the query.
    ///
    /// Under a terminal that reads pixel rows the chip is a box and a run, so
    /// a theme that leaves either color unset or not RGB draws no chip there.
    pub const UI_DATA_FIX: &str = "ui.data.fix";
    /// The note an unsaved edit draws at the end of its row in View Format,
    /// such as `edited: was 2`, as its foreground.
    pub const UI_DATA_NOTE_EDIT: &str = "ui.data.note.edit";
    /// The ground the token of an unsaved edit stands on in View Format, as
    /// its background.
    ///
    /// The ground is cell backgrounds, so a theme that leaves the background
    /// unset grounds nothing.
    pub const UI_DATA_NOTE_EDIT_GROUND: &str = "ui.data.note.edit.ground";
    /// The ground a value stands on where a filter of the query hosted over
    /// its file tests it, in a kept record of the reshaped text, as its
    /// background.
    ///
    /// The ground is cell backgrounds, so a theme that leaves the background
    /// unset grounds nothing.
    pub const UI_DATA_GROUND_TESTED: &str = "ui.data.ground.tested";
    /// The ground a value stands on while the Value Menu acts on it, as its
    /// background.
    ///
    /// The ground is cell backgrounds, so a theme that leaves the background
    /// unset grounds nothing.
    pub const UI_DATA_GROUND_PICKED: &str = "ui.data.ground.picked";
    /// The ground a value stands on where a `set` of the query hosted over its
    /// file previews the value it will write there, as its background.
    ///
    /// The ground is cell backgrounds, so a theme that leaves the background
    /// unset grounds nothing.
    pub const UI_DATA_GROUND_WRITTEN: &str = "ui.data.ground.written";
    /// The surface of the Blame Column at the left of a blamed pane, as its
    /// background.
    ///
    /// A theme that leaves it unset fills the column with the
    /// [`UI_SURFACE_RAISED`] background, and with the [`UI_BACKGROUND`]
    /// background when that is unset too.
    pub const UI_BLAME_COLUMN: &str = "ui.blame.column";
    /// The four age colors of the Blame Column, oldest first, as foregrounds.
    ///
    /// A run's bar and short sha take the color of its commit's age bucket, a
    /// rank among the file's commit times. A theme that leaves one unset draws
    /// that bucket in the [`UI_TEXT_MUTED`] foreground.
    pub const UI_BLAME_AGE: [&str; 4] = [
        "ui.blame.age.1",
        "ui.blame.age.2",
        "ui.blame.age.3",
        "ui.blame.age.4",
    ];
    /// The runs of the commit under the focused pane's cursor in the Blame
    /// Column, with the foreground for their bars and short shas and the
    /// background for their surface.
    ///
    /// A theme that leaves it unset selects with the [`UI_TEXT`] foreground
    /// and the [`UI_SELECTION`] background.
    pub const UI_BLAME_SELECTED: &str = "ui.blame.selected";
    /// The date of a selected run in the Blame Column, as its foreground.
    ///
    /// A theme that leaves it unset draws the date in the
    /// [`UI_BLAME_SELECTED`] foreground, as a lookup broadens a scope to its
    /// parent.
    pub const UI_BLAME_SELECTED_DATE: &str = "ui.blame.selected.date";
    /// The header row of a table view's grid, with the background for the row
    /// and the foreground and modifiers for its column names.
    ///
    /// A theme that leaves it unset draws the names in the [`UI_TEXT`]
    /// foreground, bold, on the pane's surface.
    pub const UI_TABLE_HEADER: &str = "ui.table.header";
    /// The Type Tag after a column's name in a table view's header, the kind of
    /// value the column holds, as its foreground.
    ///
    /// A theme that leaves it unset draws the tag in the [`UI_TABLE_HEADER`]
    /// style, as a lookup broadens a scope to its parent, and in the
    /// [`UI_TEXT`] foreground when that is unset too.
    pub const UI_TABLE_HEADER_TYPE: &str = "ui.table.header.type";
    /// The number of each row in a table view's gutter, as its foreground.
    ///
    /// A theme that leaves it unset draws the numbers in the [`UI_TEXT`]
    /// foreground.
    pub const UI_TABLE_ROW_NUMBER: &str = "ui.table.row.number";
    /// The row of a focused table view's cursor, as the background of its
    /// cells.
    ///
    /// A theme that leaves it unset marks the row with no fill.
    pub const UI_TABLE_ROW_CURSOR: &str = "ui.table.row.cursor";
    /// The column of a focused table view's cursor, as the background of its
    /// header cell and of the cursor's own cell.
    ///
    /// A theme that leaves it unset marks the column with no fill.
    pub const UI_TABLE_COLUMN_CURSOR: &str = "ui.table.column.cursor";
    /// The dashed ring a raw table view draws inside stoatty, set in from its
    /// pane's island, which marks the grid as the source's records as read.
    ///
    /// A theme that leaves it unset draws no ring and no label.
    pub const UI_TABLE_FRAME_RAW: &str = "ui.table.frame.raw";
    /// The Frame Label a raw table view draws where it breaks the top edge of
    /// [`UI_TABLE_FRAME_RAW`]'s ring, which says what source backs the grid and
    /// how the view holds it.
    ///
    /// A theme that sets only `ui.table.frame.raw` colors the label and the
    /// ring both, since a lookup broadens a scope to its parent.
    pub const UI_TABLE_FRAME_RAW_LABEL: &str = "ui.table.frame.raw.label";
    /// The light ring a table view draws inside stoatty, set in from its pane's
    /// island, around rows a `distinct`, a `group`, an `aggregate`, or a `join`
    /// derived, which map to no one record of the source.
    ///
    /// A theme that leaves it unset draws no ring and no label around them.
    pub const UI_TABLE_FRAME_QUERY: &str = "ui.table.frame.query";
    /// The Frame Label a table view draws where it breaks the top edge of
    /// [`UI_TABLE_FRAME_QUERY`]'s ring, which counts the derived rows and marks
    /// them read only.
    ///
    /// A theme that sets only `ui.table.frame.query` colors the label and the
    /// ring both, since a lookup broadens a scope to its parent.
    pub const UI_TABLE_FRAME_QUERY_LABEL: &str = "ui.table.frame.query.label";
    /// The light ring a table view draws inside stoatty, set in from its pane's
    /// island, around rows that each map to one row of a DuckDB relation, as
    /// the database holds them.
    ///
    /// A theme that leaves it unset draws no ring and no label around them.
    pub const UI_TABLE_FRAME_DUCK: &str = "ui.table.frame.duck";
    /// The Frame Label a table view draws where it breaks the top edge of
    /// [`UI_TABLE_FRAME_DUCK`]'s ring, which names the database file and the
    /// relation.
    ///
    /// A theme that sets only `ui.table.frame.duck` colors the label and the
    /// ring both, since a lookup broadens a scope to its parent.
    pub const UI_TABLE_FRAME_DUCK_LABEL: &str = "ui.table.frame.duck.label";
    /// The rows of a table view's Query Editor, as their background.
    ///
    /// A theme that leaves it unset leaves the query on the editor surface.
    pub const UI_TABLE_QUERY: &str = "ui.table.query";
    /// The caret of a table view's focused Query Editor on a stoatty that draws
    /// the table in pixels, with the background for its block and the
    /// foreground for the char it covers.
    ///
    /// A theme that sets only `ui.table.query` draws the caret in the query's
    /// own colors, since a lookup broadens a scope to its parent.
    pub const UI_TABLE_QUERY_CURSOR: &str = "ui.table.query.cursor";
    /// A table view's cell that holds text, as its foreground.
    ///
    /// A theme that leaves it unset draws the cell in the [`UI_TEXT`]
    /// foreground.
    pub const UI_TABLE_CELL_STRING: &str = "ui.table.cell.string";
    /// A table view's cell that holds an integer, as its foreground.
    ///
    /// A theme that leaves it unset draws the cell in the [`UI_TEXT`]
    /// foreground.
    pub const UI_TABLE_CELL_INT: &str = "ui.table.cell.int";
    /// A table view's cell in a key column, as its foreground.
    ///
    /// A key column holds whole numbers that never repeat among its first
    /// rows, such as a row identifier, which reads quieter than a quantity.
    /// A theme that leaves it unset draws the cell in the
    /// [`UI_TABLE_CELL_INT`] foreground, as any other integer.
    pub const UI_TABLE_CELL_KEY: &str = "ui.table.cell.key";
    /// A table view's cell that holds a float or a decimal, as its foreground.
    ///
    /// A theme that leaves it unset draws the cell in the [`UI_TEXT`]
    /// foreground.
    pub const UI_TABLE_CELL_NUMBER: &str = "ui.table.cell.number";
    /// A table view's cell that holds a date, a time, or a timestamp, as its
    /// foreground.
    ///
    /// A theme that leaves it unset draws the cell in the [`UI_TEXT`]
    /// foreground.
    pub const UI_TABLE_CELL_DATE: &str = "ui.table.cell.date";
    /// A table view's cell that holds a null, which reads `null`, or no value
    /// at its column's path, which reads as a dash, as its foreground.
    ///
    /// A theme that leaves it unset draws the cell in the [`UI_TEXT`]
    /// foreground.
    pub const UI_TABLE_CELL_NULL: &str = "ui.table.cell.null";
    /// A table view's cell whose value is of another kind than most of its
    /// column's, such as a word in a column of numbers, as its foreground.
    ///
    /// A theme that leaves it unset draws the cell in the [`UI_TEXT`]
    /// foreground.
    pub const UI_TABLE_CELL_MIXED: &str = "ui.table.cell.mixed";
    /// A Filter Chip in a table view's chip strip, one condition of the query's
    /// filter, with the foreground for its label and the background for its
    /// box.
    ///
    /// A theme that leaves it unset draws the label in the [`UI_TEXT`]
    /// foreground with no box.
    pub const UI_TABLE_CHIP_FILTER: &str = "ui.table.chip.filter";
    /// A Sort Chip in a table view's chip strip, one key of the query's sort,
    /// drawn as [`UI_TABLE_CHIP_FILTER`] draws a filter's.
    ///
    /// The foreground also draws the step that holds back the rows of a scan, such
    /// as `sort holds rows`, in the box over the text that the query is hosted
    /// over.
    pub const UI_TABLE_CHIP_SORT: &str = "ui.table.chip.sort";
    /// A Scope Chip in a table view's chip strip, an `at` or a `flatten`, drawn
    /// as [`UI_TABLE_CHIP_FILTER`] draws a filter's.
    pub const UI_TABLE_CHIP_SCOPE: &str = "ui.table.chip.scope";
    /// The chip of any other step in a table view's chip strip, such as a
    /// `select`, a `group`, or a `take`, drawn as [`UI_TABLE_CHIP_FILTER`]
    /// draws a filter's.
    pub const UI_TABLE_CHIP_STEP: &str = "ui.table.chip.step";
    /// The chip of a step that writes the records in a table view's chip
    /// strip, such as a `set` or a `delete`, drawn as [`UI_TABLE_CHIP_FILTER`]
    /// draws a filter's.
    pub const UI_TABLE_CHIP_SET: &str = "ui.table.chip.set";
    /// The Sink Chip of a query's `into`, drawn as [`UI_TABLE_CHIP_FILTER`]
    /// draws a filter's.
    pub const UI_TABLE_CHIP_SINK: &str = "ui.table.chip.sink";
    /// The close mark that ends a chip in a table view's chip strip, as its
    /// foreground.
    ///
    /// A Scope Chip and a Sink Chip end in no mark. A theme that leaves the
    /// scope unset draws the mark in its chip's foreground.
    pub const UI_TABLE_CHIP_CLOSE: &str = "ui.table.chip.close";
    /// The scan bar that closes the chip row of a hosted query while its run
    /// reads a large file, with the foreground for the part it has read and the
    /// background for the whole file.
    ///
    /// A theme that leaves it unset draws the words of the row alone.
    pub const UI_TABLE_SCAN: &str = "ui.table.scan";
    /// The rules that part a table view's row count from the rest of its chip
    /// strip, and the ring of each Capability Strip entry that its source
    /// cannot do, as their foreground.
    ///
    /// A theme that leaves it unset draws them in the [`UI_DIVIDER`]
    /// foreground.
    pub const UI_TABLE_STRIP_RULE: &str = "ui.table.strip.rule";
    /// The count of the rows a table view's last run kept, such as `3 of 10
    /// rows`, in its chip strip, as its foreground.
    ///
    /// A theme that leaves it unset draws the count in the [`UI_TEXT_MUTED`]
    /// foreground.
    pub const UI_TABLE_COUNT: &str = "ui.table.count";
    /// An entry of a table view's Capability Strip that its source can do, with
    /// the foreground for its name and the background for its box.
    ///
    /// A theme that leaves it unset draws the name in the [`UI_TEXT`]
    /// foreground with no box.
    pub const UI_TABLE_CAPABILITY_ON: &str = "ui.table.capability.on";
    /// An entry of a table view's Capability Strip that its source cannot do,
    /// with the foreground and the modifiers for its name.
    ///
    /// Inside stoatty a hairline ring in the [`UI_TABLE_STRIP_RULE`] foreground
    /// stands around it.
    pub const UI_TABLE_CAPABILITY_OFF: &str = "ui.table.capability.off";
    /// A key in a table view's tree, the label of a field or of a list's
    /// element, as its foreground.
    ///
    /// A theme that leaves it unset draws keys in the [`UI_TEXT`] foreground.
    /// A record's own row reads its place in [`UI_TEXT`] either way.
    pub const UI_TABLE_TREE_KEY: &str = "ui.table.tree.key";
    /// A schema note in a table view's tree, which flags a key only some
    /// records hold or a value of another type than its key's usual one, as
    /// its foreground.
    ///
    /// A theme that leaves it unset draws notes in the [`UI_TEXT`] foreground.
    pub const UI_TABLE_TREE_NOTE: &str = "ui.table.tree.note";
    /// The `doc` chip after the label of a table view's tree row of a
    /// document of a YAML stream, with the foreground for its word and the
    /// background for its box.
    ///
    /// The four narrower tag scopes fall back to it. A theme that leaves it
    /// unset draws the word in the [`UI_TEXT`] foreground with no box.
    pub const UI_TABLE_TREE_TAG: &str = "ui.table.tree.tag";
    /// The `struct` chip after the label of a table view's tree row whose
    /// value is a RON struct, with the foreground for its word and the
    /// background for its box.
    pub const UI_TABLE_TREE_TAG_STRUCT: &str = "ui.table.tree.tag.struct";
    /// The `enum` chip after the label of a table view's tree row whose value
    /// is a RON enum variant, with the foreground for its word and the
    /// background for its box.
    pub const UI_TABLE_TREE_TAG_ENUM: &str = "ui.table.tree.tag.enum";
    /// The `tuple` chip after the label of a table view's tree row whose
    /// value is a RON tuple, with the foreground for its word and the
    /// background for its box.
    pub const UI_TABLE_TREE_TAG_TUPLE: &str = "ui.table.tree.tag.tuple";
    /// The `&anchor` and `*alias` chips after the label of a table view's
    /// tree row whose value stands under a YAML anchor or comes through an
    /// alias or a merge key, with the foreground for its word and the
    /// background for its box.
    pub const UI_TABLE_TREE_TAG_ALIAS: &str = "ui.table.tree.tag.alias";
    /// The name of a variant, such as `Drop` or `Some`, and the word `None`
    /// inside the value of a table view's tree row, as its foreground.
    ///
    /// The value's other parts read in the styles of their kinds, and its
    /// punctuation reads in [`UI_TABLE_CELL_NULL`]. A theme that leaves it
    /// unset draws names in the [`UI_TEXT`] foreground.
    pub const UI_TABLE_TREE_VARIANT: &str = "ui.table.tree.variant";
    /// The block of an open table row's detail rows, the fields, elements,
    /// and keys of its nested values, with the background that fills the block
    /// and the foreground of the accent along its left.
    ///
    /// A theme that leaves it unset draws the block on the pane's surface with
    /// no accent.
    pub const UI_TABLE_DETAIL: &str = "ui.table.detail";
    /// The chip of the layout a table view of a JSON, NDJSON, RON, or YAML
    /// file shows, `tree` or `table`, after the word `view` in its chip strip,
    /// with the foreground for its name and the background for its box.
    ///
    /// A theme that leaves it unset draws the name in the [`UI_TEXT`]
    /// foreground with no box.
    pub const UI_TABLE_VIEW_ON: &str = "ui.table.view.on";
    /// The chip of the layout a table view of a JSON, NDJSON, RON, or YAML
    /// file does not show, drawn as [`UI_TABLE_VIEW_ON`] draws the shown
    /// one's.
    pub const UI_TABLE_VIEW_OFF: &str = "ui.table.view.off";
    /// The rule under the header of the table that a hosted query's `flatten`
    /// draws in place of a file's text, as its foreground.
    ///
    /// A theme that leaves it unset draws no rule.
    pub const UI_TABLE_FLATTEN_RULE: &str = "ui.table.flatten.rule";
    /// The header of a column in a hosted `flatten`'s table whose values stand in
    /// no list of the record, such as a field that each of the record's rows
    /// repeats, as its foreground.
    ///
    /// A theme that leaves it unset draws the header in the [`UI_TEXT`]
    /// foreground.
    pub const UI_TABLE_FLATTEN_PARENT: &str = "ui.table.flatten.parent";
    /// The header of a column in a hosted `flatten`'s table whose values stand
    /// inside a list of the record, as its foreground.
    ///
    /// A theme that leaves it unset draws the header in the [`UI_TEXT`]
    /// foreground.
    pub const UI_TABLE_FLATTEN_ITEM: &str = "ui.table.flatten.item";
    /// A string in a hosted `flatten`'s table, which shows in its quotes, as its
    /// foreground.
    ///
    /// The table draws every other value in the color that a table view's cell
    /// gives it, and a number of any kind in the [`UI_TABLE_CELL_INT`] one. A
    /// theme that leaves the scope unset draws a string in the [`UI_TEXT`]
    /// foreground.
    pub const UI_TABLE_FLATTEN_STRING: &str = "ui.table.flatten.string";
    /// The foreground of the database's name atop a table view's catalog
    /// panel.
    ///
    /// A theme that leaves it unset draws the name in the [`UI_TEXT`]
    /// foreground.
    pub const UI_TABLE_CATALOG_DATABASE: &str = "ui.table.catalog.database";
    /// The foreground of a view's name in a table view's catalog panel, which
    /// falls back as [`UI_TABLE_CATALOG_DATABASE`] does.
    pub const UI_TABLE_CATALOG_VIEW: &str = "ui.table.catalog.view";
    /// The foreground of each key that the foot of a table view's catalog
    /// panel lists, which falls back as [`UI_TABLE_CATALOG_DATABASE`] does.
    pub const UI_TABLE_CATALOG_KEY: &str = "ui.table.catalog.key";
    /// The foreground of the name of a relation in a table view's catalog
    /// panel that a write from the view made, which falls back as
    /// [`UI_TABLE_CATALOG_DATABASE`] does.
    pub const UI_TABLE_CATALOG_CREATED: &str = "ui.table.catalog.created";
    /// The foreground of the `files` heading over the raw data files that a
    /// table view's catalog panel lists, which falls back as
    /// [`UI_TABLE_CATALOG_DATABASE`] does.
    pub const UI_TABLE_CATALOG_FILES: &str = "ui.table.catalog.files";
    /// The chip in the Commit Preview's header that marks the preview read-only,
    /// with the foreground for its text and the background for its box.
    ///
    /// A theme that leaves it unset draws the chip's text in the
    /// [`UI_TEXT_MUTED`] foreground with no box.
    pub const UI_PREVIEW_CHIP: &str = "ui.preview.chip";
    /// The badge the Pane Picker draws on each pane its digits reach. The
    /// background is the badge's fill, and the foreground is its digit and
    /// its border.
    ///
    /// A theme that leaves it unset fills the badge with
    /// [`UI_STATUSBAR_FOCUSED`]'s background and inks it with
    /// [`UI_BACKGROUND`]'s.
    pub const UI_PANE_PICKER_BADGE: &str = "ui.pane_picker.badge";
    /// The faint track a meter fills over, such as the stat bar of a file row
    /// in the commits view.
    pub const UI_DIVIDER: &str = "ui.divider";
    /// The hairline after a commit message's subject column, where a one-line
    /// log stops reading the subject whole.
    ///
    /// A theme that leaves it unset draws no ruler there.
    pub const UI_RULER: &str = "ui.ruler";
    /// The hairline after the column no line of a commit message should pass.
    ///
    /// A theme that leaves it unset broadens the lookup to [`UI_RULER`], so a
    /// theme that sets only that draws both rulers in one color.
    pub const UI_RULER_LIMIT: &str = "ui.ruler.limit";
    /// The surface of the Commit Context tray at the foot of a commit message,
    /// its `bg`.
    ///
    /// A theme that leaves it unset draws the tray on the editor surface.
    pub const UI_COMMIT_TRAY: &str = "ui.commit_tray";
    /// The branch name on the Commit Context tray's branch row.
    ///
    /// A theme that leaves it unset draws the name in [`UI_TEXT`].
    pub const UI_COMMIT_TRAY_BRANCH: &str = "ui.commit_tray.branch";
    /// The thumb of the Commit Context tray's commit list, its `fg`.
    ///
    /// A theme that leaves it unset draws the thumb in [`UI_TEXT_MUTED`].
    pub const UI_COMMIT_TRAY_THUMB: &str = "ui.commit_tray.thumb";
    /// The rule under each block of a Run pane's stack. A theme that leaves it
    /// unset draws no rule under a block.
    pub const UI_RUN_RULE: &str = "ui.run.rule";
    /// The rule over a Run pane's prompt. A theme that leaves it unset draws
    /// the rule in [`UI_DIVIDER`].
    pub const UI_RUN_PROMPT_RULE: &str = "ui.run.prompt.rule";
    /// The Kind Chip at the right of a Parsed Cmd's header, such as `cargo test`.
    /// Its background fills the chip's box and its foreground draws the label.
    /// A theme that leaves it unset draws the label in [`UI_KEY_LABEL`] with no
    /// box.
    pub const UI_RUN_KIND: &str = "ui.run.kind";

    pub const UI_PANEL_ISLAND: &str = "ui.panel.island";
    pub const UI_PANEL_POPOUT: &str = "ui.panel.popout";
    pub const UI_PANEL_OVERLAY: &str = "ui.panel.overlay";

    pub const UI_TYPE_TITLE: &str = "ui.type.title";
    pub const UI_TYPE_BODY: &str = "ui.type.body";
    pub const UI_TYPE_UI: &str = "ui.type.ui";
    pub const UI_TYPE_CAPTION: &str = "ui.type.caption";
    pub const UI_TYPE_SMALL: &str = "ui.type.small";
    pub const UI_TYPE_MODE: &str = "ui.type.mode";

    pub const UI_MODAL_HELP: &str = "ui.modal.help";
    pub const UI_MODAL_HINTS: &str = "ui.modal.hints";
    /// The which-key hints box, a child of [`UI_MODAL_HINTS`] that the box
    /// falls back to where a theme leaves it unset.
    ///
    /// Under stoatty the box draws as a borderless card docked on the status
    /// bar, so only the background shows, as the card's fill. In cells the
    /// foreground is the box's border hue.
    pub const UI_MODAL_HINTS_CARD: &str = "ui.modal.hints.card";
    pub const UI_MODAL_PALETTE: &str = "ui.modal.palette";
    pub const UI_MODAL_PICKER: &str = "ui.modal.picker";
    /// The key line a modal ends in, with its key hints.
    ///
    /// A plate's key line draws on the plate's ground and does not read it.
    pub const UI_MODAL_FOOTER: &str = "ui.modal.footer";
    /// The name a filter modal's header row starts with, such as `Files`.
    ///
    /// A theme that leaves it unset draws the name in the bold `ui.text.dim`.
    pub const UI_MODAL_LABEL: &str = "ui.modal.label";
    /// The overlay a boxed modal lays over the window behind it, as its
    /// background.
    ///
    /// A stoatty that draws a scrim lays it at the `ui.modal_scrim` alpha. A
    /// theme that leaves it unset fades each pane toward `ui.background` by
    /// `ui.modal_dim` instead.
    pub const UI_MODAL_SCRIM: &str = "ui.modal.scrim";

    /// The badge that leads a completion row, a glyph on a tinted cell.
    ///
    /// Functions, constants and types, modules, variables and fields, and
    /// keywords each have their own scope.
    pub const UI_COMPLETION_KIND_FUNCTION: &str = "ui.completion.kind.function";
    pub const UI_COMPLETION_KIND_CONSTANT: &str = "ui.completion.kind.constant";
    pub const UI_COMPLETION_KIND_MODULE: &str = "ui.completion.kind.module";
    pub const UI_COMPLETION_KIND_VARIABLE: &str = "ui.completion.kind.variable";
    pub const UI_COMPLETION_KIND_KEYWORD: &str = "ui.completion.kind.keyword";

    pub const UI_PROMPT: &str = "ui.prompt";
    pub const UI_KEY_LABEL: &str = "ui.key_label";
    /// The directory a Cmd Line's command runs in, which leads the row. A
    /// theme that leaves it unset paints the directory in [`UI_KEY_LABEL`].
    pub const UI_CMD_CWD: &str = "ui.cmd.cwd";
    /// The prompt glyph between a Cmd Line's directory and its input. A theme
    /// that leaves it unset paints the glyph in [`UI_TEXT_DIM`].
    pub const UI_CMD_PROMPT: &str = "ui.cmd.prompt";
    /// A command token that a Cmd Line's input resolves, such as the `o` of
    /// `o src`. A theme that leaves it unset paints the token as plain input
    /// text in [`UI_TEXT`].
    pub const UI_CMD_COMMAND: &str = "ui.cmd.command";
    /// The ghost after a resolved command token, the rest of the command's
    /// name that the user did not type. A theme that leaves it unset draws no
    /// ghost.
    pub const UI_CMD_GHOST: &str = "ui.cmd.ghost";
    /// The Source Tag that ends a palette row whose command ships with stoat,
    /// its label (foreground) on its box (background). A theme that leaves it
    /// unset draws no tag.
    pub const UI_CMD_SOURCE_BUILTIN: &str = "ui.cmd.source.builtin";
    /// The Source Tag that ends a palette row whose command a `command` item of
    /// the config declares. A theme that leaves it unset draws no tag.
    pub const UI_CMD_SOURCE_CONFIG: &str = "ui.cmd.source.config";
    /// The Source Tag that ends a palette row whose command wraps a tool, as a
    /// `command NAME = cli(...)` item of the config declares it. A theme that
    /// leaves it unset draws no tag.
    pub const UI_CMD_SOURCE_CLI: &str = "ui.cmd.source.cli";
    /// The Source Tag that ends a palette row whose command is a script, a
    /// block command whose `run` writes its steps as a list. A theme that
    /// leaves it unset draws no tag.
    pub const UI_CMD_SOURCE_SCRIPT: &str = "ui.cmd.source.script";
    /// The Source Tag that ends the palette's `action` row, the row that opens
    /// the internal actions. A theme that leaves it unset draws no tag.
    pub const UI_CMD_SOURCE_INTERNAL: &str = "ui.cmd.source.internal";
    /// The name of an internal action, one that is no command, and the typed
    /// `action` token in a Cmd Line. A theme that leaves it unset draws the
    /// name and the token as a command's.
    pub const UI_CMD_ACTION: &str = "ui.cmd.action";
    /// The value name of a flag row, such as `<GLOB>`, in the argument entry
    /// of a command that wraps a tool. A theme that leaves it unset paints the
    /// name in [`UI_TEXT_MUTED`].
    pub const UI_CMD_FLAG_VALUE: &str = "ui.cmd.flag.value";
    /// The mark the key hints box draws beside a key whose toggle is on.
    /// [`UI_TOGGLE_INACTIVE`] is its sibling for a toggle that is off.
    pub const UI_TOGGLE_ACTIVE: &str = "ui.toggle.active";
    pub const UI_TOGGLE_INACTIVE: &str = "ui.toggle.inactive";
    /// The label of a key hints row whose keys open a submenu, the row that
    /// reads `+name`. A theme that leaves it unset paints the label in
    /// [`UI_KEY_LABEL`].
    pub const UI_HINTS_SUBMENU: &str = "ui.hints.submenu";
    pub const UI_HEADING: &str = "ui.heading";
    pub const UI_ERROR: &str = "ui.error";
    pub const UI_MESSAGE_ERROR: &str = "ui.message.error";
    /// A status message of the info kind, such as the text of a `Notify` step.
    /// A theme that leaves it unset draws that kind in [`UI_MESSAGE_ERROR`].
    pub const UI_MESSAGE_INFO: &str = "ui.message.info";
    /// A status message of the success kind, such as the report of a command
    /// run that exits 0. A theme that leaves it unset draws that kind in
    /// [`UI_MESSAGE_ERROR`].
    pub const UI_MESSAGE_SUCCESS: &str = "ui.message.success";

    pub const UI_BADGE_ACTIVE: &str = "ui.badge.active";
    pub const UI_BADGE_COMPLETE: &str = "ui.badge.complete";
    pub const UI_BADGE_ERROR: &str = "ui.badge.error";

    /// The state color of a Job, a Cmd in the Job Tray, while it runs. A
    /// theme that leaves it unset draws the state in [`UI_STATUSLINE_RUN`].
    ///
    /// [`UI_JOB_OK`], [`UI_JOB_FAILED`], and [`UI_JOB_STOPPED`] are its
    /// siblings for the three states that end a run. Unset, they draw in
    /// [`UI_BADGE_COMPLETE`], [`UI_BADGE_ERROR`], and [`UI_TEXT_MUTED`].
    pub const UI_JOB_RUNNING: &str = "ui.job.running";
    pub const UI_JOB_OK: &str = "ui.job.ok";
    pub const UI_JOB_FAILED: &str = "ui.job.failed";
    pub const UI_JOB_STOPPED: &str = "ui.job.stopped";
    /// The box of a Tray Chip, the mark of a Job in the tab bar, in its
    /// background. A theme that leaves it unset fills the box with the
    /// background of [`UI_SURFACE_RAISED`], and then of [`UI_CHIP`].
    pub const UI_JOB_CHIP: &str = "ui.job.chip";

    /// The mark and connector that point at a walkthrough stop's subject.
    ///
    /// One stop has exactly one focus, so it gets a scope of its own rather
    /// than a slot in the cycling markers below.
    pub const UI_WALKTHROUGH_FOCUS: &str = "ui.walkthrough.focus";

    /// The narration card and the label boxes, stroke in the foreground and
    /// fill in the background.
    pub const UI_WALKTHROUGH_CARD: &str = "ui.walkthrough.card";

    /// Annotation colors, cycled.
    ///
    /// Each colors one annotation's label box, the connector to it, and the
    /// annotation's code while the reader is on it.
    ///
    /// A stop annotates an unknown number of things, so the colors repeat
    /// rather than being named by role: the layout cannot know in advance
    /// which role an annotation plays. Six runs out of distinguishable hues
    /// before it runs out of slots.
    pub const UI_WALKTHROUGH_MARKERS: [&str; 6] = [
        "ui.walkthrough.marker1",
        "ui.walkthrough.marker2",
        "ui.walkthrough.marker3",
        "ui.walkthrough.marker4",
        "ui.walkthrough.marker5",
        "ui.walkthrough.marker6",
    ];

    pub const UI_TABBAR_ACTIVE: &str = "ui.tabbar.active";
    pub const UI_TABBAR_INACTIVE: &str = "ui.tabbar.inactive";
    /// The workspace name that leads the tab bar. A theme that leaves it unset
    /// draws the name in the text color of [`UI_TABBAR_INACTIVE`].
    pub const UI_TABBAR_NAME: &str = "ui.tabbar.name";
    /// The Window Chip of the window that holds the focus.
    ///
    /// The chip follows the workspace name in the tab bar while more than one
    /// window is open. A theme that leaves it unset draws it in
    /// [`UI_TABBAR_ACTIVE`].
    pub const UI_TABBAR_WINDOW_FOCUSED: &str = "ui.tabbar.window.focused";
    /// The Window Chip of every window without the focus. A theme that leaves
    /// it unset draws it in [`UI_TABBAR_INACTIVE`].
    pub const UI_TABBAR_WINDOW_UNFOCUSED: &str = "ui.tabbar.window.unfocused";
    /// The rule that parts the tabs from what leads the bar, in its
    /// foreground. A theme that leaves it unset draws it in
    /// [`UI_BORDER_INACTIVE`].
    pub const UI_TABBAR_RULE: &str = "ui.tabbar.rule";
    /// The chips at the tab bar's right that name the two diff layouts while
    /// one has the focus, the focused layout's chip active.
    pub const UI_TABBAR_TOGGLE_ACTIVE: &str = "ui.tabbar.toggle.active";
    pub const UI_TABBAR_TOGGLE_INACTIVE: &str = "ui.tabbar.toggle.inactive";

    /// The color of a Rust file's extension in a tab, a status row, a file
    /// header of the changes view, and a finder row. [`UI_TAG_MARKDOWN`],
    /// [`UI_TAG_CONFIG`], [`UI_TAG_C`], and [`UI_TAG_DATA`] are its siblings
    /// for the other tagged file types.
    pub const UI_TAG_RUST: &str = "ui.tag.rust";
    pub const UI_TAG_MARKDOWN: &str = "ui.tag.markdown";
    pub const UI_TAG_CONFIG: &str = "ui.tag.config";
    /// The color of a C source or header file's extension, as
    /// [`UI_TAG_RUST`] colors a Rust file's.
    ///
    /// A theme that leaves it unset keeps the extension in the style of the
    /// file's name.
    pub const UI_TAG_C: &str = "ui.tag.c";
    /// The color of a CSV, TSV, JSON, or JSON5 file's extension, as
    /// [`UI_TAG_RUST`] colors a Rust file's.
    ///
    /// The color follows the file whether it shows in Data View or as text. A
    /// theme that sets only this scope colors the extensions of
    /// [`UI_TAG_DATA_CONFIG`], [`UI_TAG_DATA_JSONC`], and
    /// [`UI_TAG_DATA_NDJSON`] in it too, since each falls back to this one.
    pub const UI_TAG_DATA: &str = "ui.tag.data";
    /// The color of a RON or YAML file's extension, the data formats written
    /// by hand as configuration.
    pub const UI_TAG_DATA_CONFIG: &str = "ui.tag.data.config";
    /// The color of a JSON with comments file's extension.
    pub const UI_TAG_DATA_JSONC: &str = "ui.tag.data.jsonc";
    /// The color of an NDJSON or JSON Lines file's extension.
    pub const UI_TAG_DATA_NDJSON: &str = "ui.tag.data.ndjson";

    pub const UI_STATUSBAR_FOCUSED: &str = "ui.statusbar.focused";
    pub const UI_STATUSBAR_UNFOCUSED: &str = "ui.statusbar.unfocused";
    /// The hairline along the top of a status bar and the tab bar. A theme
    /// that leaves it unset draws the hairline in [`UI_BORDER_INACTIVE`].
    pub const UI_STATUSBAR_SEPARATOR: &str = "ui.statusbar.separator";
    /// The color of the focused file's unstaged change count in the status
    /// bar. [`UI_STATUSBAR_STAGED`] is its sibling for the staged count.
    pub const UI_STATUSBAR_UNSTAGED: &str = "ui.statusbar.unstaged";
    pub const UI_STATUSBAR_STAGED: &str = "ui.statusbar.staged";
    /// The repo segment's mark that the working tree, the index, and the
    /// untracked files hold no change.
    pub const UI_STATUSBAR_CLEAN: &str = "ui.statusbar.clean";
    /// The label a status row gives a buffer that a command waits on, such as
    /// `for git commit`.
    ///
    /// A theme that leaves it unset draws the label in [`UI_MESSAGE_INFO`]'s
    /// foreground, and with that unset too in the row's own color.
    pub const UI_STATUSBAR_HELD: &str = "ui.statusbar.held";
    /// The `global` tag that starts a Global Pane's status row, its text in
    /// the foreground on a chip in the background.
    ///
    /// A theme that sets the scope with no background draws the tag as text
    /// with no chip. One that leaves the scope unset draws it in the status
    /// row's own colors.
    pub const UI_STATUSBAR_GLOBAL: &str = "ui.statusbar.global";
    /// The ring around a Global Pane's island, in its foreground.
    ///
    /// The flush layout draws no island, so the rule left of a window's global
    /// column takes this color there. A theme that leaves it unset draws no
    /// ring, and the rule in [`UI_BORDER_INACTIVE`].
    pub const UI_PANE_GLOBAL_BORDER: &str = "ui.pane.global.border";
    pub const UI_MODE_LABEL: &str = "ui.mode_label";

    pub const UI_STATUSLINE_NORMAL: &str = "ui.statusline.normal";
    pub const UI_STATUSLINE_INSERT: &str = "ui.statusline.insert";
    pub const UI_STATUSLINE_SELECT: &str = "ui.statusline.select";
    pub const UI_STATUSLINE_PROMPT: &str = "ui.statusline.prompt";
    pub const UI_STATUSLINE_RUN: &str = "ui.statusline.run";
    pub const UI_STATUSLINE_COMMITS: &str = "ui.statusline.commits";
    pub const UI_STATUSLINE_REBASE: &str = "ui.statusline.rebase";
    pub const UI_STATUSLINE_REWORD: &str = "ui.statusline.reword";
    pub const UI_STATUSLINE_CONFLICT: &str = "ui.statusline.conflict";
    pub const UI_STATUSLINE_REVIEW: &str = "ui.statusline.review";
    pub const UI_STATUSLINE_SUBMODE: &str = "ui.statusline.submode";
    pub const UI_STATUSLINE_DEFAULT: &str = "ui.statusline.default";

    pub const DIFF_ADDED: &str = "diff.added";
    pub const DIFF_DELETED: &str = "diff.deleted";
    pub const DIFF_MODIFIED: &str = "diff.modified";
    pub const DIFF_MOVED: &str = "diff.moved";
    /// The File Kind Tag of a modified file in a File Header, its text
    /// (foreground) on its rounded box (background).
    pub const DIFF_KIND_MODIFIED: &str = "diff.kind.modified";
    /// The File Kind Tag of a file that moved, as [`DIFF_KIND_MODIFIED`] draws
    /// a tag.
    pub const DIFF_KIND_MOVED: &str = "diff.kind.moved";
    /// The File Kind Tag of an untracked file, as [`DIFF_KIND_MODIFIED`] draws
    /// a tag.
    pub const DIFF_KIND_UNTRACKED: &str = "diff.kind.untracked";
    /// The File Kind Tag of a file new in the index, as [`DIFF_KIND_MODIFIED`]
    /// draws a tag.
    pub const DIFF_KIND_NEW: &str = "diff.kind.new";
    /// The File Kind Tag of a deleted file, as [`DIFF_KIND_MODIFIED`] draws a
    /// tag.
    pub const DIFF_KIND_DELETED: &str = "diff.kind.deleted";
    /// The tag of a modified file that a merge in progress changed clean, in
    /// place of its File Kind Tag, as [`DIFF_KIND_MODIFIED`] draws a tag.
    pub const DIFF_KIND_MERGED: &str = "diff.kind.merged";
    pub const DIFF_CONTEXT: &str = "diff.context";
    pub const DIFF_CURRENT_HUNK: &str = "diff.current_hunk";
    pub const DIFF_STAGED: &str = "diff.staged";
    pub const DIFF_UNSTAGED: &str = "diff.unstaged";
    /// The Status Lane of a file git does not track. A theme that leaves it
    /// unset paints those rows in [`DIFF_UNSTAGED`].
    pub const DIFF_UNTRACKED: &str = "diff.untracked";
    pub const DIFF_APPROVED: &str = "diff.approved";
    pub const DIFF_UNAPPROVED: &str = "diff.unapproved";
    /// The fill of a changes view's fold row, the row that stands for the
    /// unchanged lines a fold hides.
    ///
    /// A foreground stripes the background with a 135 degree hatch in that
    /// color under stoatty, and fills the cells solid in a plain terminal.
    pub const DIFF_FOLD: &str = "diff.fold";
    /// A fold row's Fold Buttons, the arrow glyph (foreground) on its square
    /// box (background) at the row's left.
    pub const DIFF_FOLD_BUTTON: &str = "diff.fold.button";
    /// The foreground of a fold row's line range, the first and the last line
    /// the fold hides, after the row's count.
    pub const DIFF_FOLD_RANGE: &str = "diff.fold.range";
    /// The foreground of a Scope's keywords, such as `fn` and `impl`, on a fold
    /// row.
    pub const DIFF_SCOPE_KEYWORD: &str = "diff.scope.keyword";
    /// The foreground of a Scope's names on a fold row.
    pub const DIFF_SCOPE_NAME: &str = "diff.scope.name";
    /// The foreground of the marks between a Scope's segments on a fold row,
    /// and of its `end of file` and `content unchanged` labels.
    pub const DIFF_SCOPE_SEPARATOR: &str = "diff.scope.separator";
    /// The mark on the rows an expand just opened, a lane at each side's left
    /// edge (foreground) over a tint across the row (background). Both fade
    /// out together.
    pub const DIFF_REVEAL: &str = "diff.reveal";
    /// The fill of a split diff row's empty half, where the row holds a line
    /// on the other side alone, such as a removed line's live half.
    ///
    /// A foreground stripes the background with a 135 degree hatch in that
    /// color under stoatty, and fills the cells solid in a plain terminal.
    pub const DIFF_ABSENT: &str = "diff.absent";
    /// The half of a Table Diff row that holds a record only the working copy
    /// has, as its text (foreground) on its fill (background).
    pub const DIFF_DATA_ROW_ADDED: &str = "diff.data.row.added";
    /// The half of a Table Diff row that holds a record only the base has, as
    /// its text (foreground) on its fill (background).
    pub const DIFF_DATA_ROW_REMOVED: &str = "diff.data.row.removed";
    /// A changed cell of a Table Diff's working half.
    pub const DIFF_DATA_CELL_ADDED: &str = "diff.data.cell.added";
    /// A changed cell of a Table Diff's base half.
    pub const DIFF_DATA_CELL_REMOVED: &str = "diff.data.cell.removed";
    /// The chip that shows the column a Table Diff matches rows on, and the
    /// foreground of the `key` tag on that column's header.
    pub const DIFF_DATA_KEY: &str = "diff.data.key";
    /// The foreground of a Table Diff's changed-rows count and of the dot on a
    /// touched column's header.
    pub const DIFF_DATA_TOUCHED: &str = "diff.data.touched";
    /// The fill of the row an editor draws for a run of lines its shown ranges
    /// hide, across the whole pane.
    ///
    /// A foreground stripes the background with a 135 degree hatch in that
    /// color under stoatty, and fills the cells solid in a plain terminal.
    pub const UI_HIDDEN_RUN: &str = "ui.hidden_run";
    /// The foreground of a hidden-run row's label.
    pub const UI_HIDDEN_RUN_LABEL: &str = "ui.hidden_run.label";
    /// The foreground of the lead of a hidden-run row's label, the path of the
    /// value under the row.
    ///
    /// A theme that leaves it unset draws the lead in the label's color.
    pub const UI_HIDDEN_RUN_PATH: &str = "ui.hidden_run.path";
    /// The foreground of the lead of a hidden-run row's label while a query
    /// still finds records.
    ///
    /// A theme that leaves it unset draws the lead in the label's color.
    pub const UI_HIDDEN_RUN_LIVE: &str = "ui.hidden_run.live";
    /// The grey of a minimap row that draws the outline of its band of code,
    /// for a file whose strip rows each stand for many lines.
    pub const UI_MINIMAP_SHAPE: &str = "ui.minimap.shape";
    /// The grey of a band outline whose lines are mostly comments.
    pub const UI_MINIMAP_SHAPE_COMMENT: &str = "ui.minimap.shape.comment";
    /// The hairline a minimap draws above the row where a top-level item
    /// starts.
    pub const UI_MINIMAP_RULE: &str = "ui.minimap.rule";
    /// The gray of every text run on a diff view's strip, under the Change
    /// Marks that color its changed parts.
    pub const UI_MINIMAP_DIFF_TEXT: &str = "ui.minimap.diff.text";
    /// The rail beside a minimap strip whose file does not fit it, the part of
    /// the file the strip covers as foreground on the rail's ground as
    /// background.
    pub const UI_MINIMAP_RAIL: &str = "ui.minimap.rail";

    pub const UI_DIAGNOSTIC_ERROR: &str = "ui.diagnostic.error";
    /// The ground an error's text stands on in a structured file and in the
    /// query over it, as the background of the cells the error marks.
    pub const UI_DIAGNOSTIC_ERROR_GROUND: &str = "ui.diagnostic.error.ground";
    pub const UI_DIAGNOSTIC_WARNING: &str = "ui.diagnostic.warning";
    pub const UI_DIAGNOSTIC_INFO: &str = "ui.diagnostic.info";
    pub const UI_DIAGNOSTIC_HINT: &str = "ui.diagnostic.hint";

    pub const VCS_CONFLICT_HEADER: &str = "vcs.conflict.header";
    pub const VCS_CONFLICT_OURS: &str = "vcs.conflict.ours";
    pub const VCS_CONFLICT_THEIRS: &str = "vcs.conflict.theirs";
    /// An unresolved chunk's rows in the merge view's merged column: the
    /// background tints the rows, and the foreground colors their bar.
    pub const VCS_CONFLICT_BAND: &str = "vcs.conflict.band";
    /// The chip at the end of an unresolved chunk's first merged row, which
    /// names the chunk's state and its keys.
    pub const VCS_CONFLICT_CHIP: &str = "vcs.conflict.chip";
    /// The chip on the first merged row of a run the merge takes from ours, or
    /// of a chunk resolved to ours.
    pub const VCS_CONFLICT_CHIP_OURS: &str = "vcs.conflict.chip.ours";
    /// The chip on the first merged row of a run the merge takes from theirs,
    /// or of a chunk resolved to theirs.
    pub const VCS_CONFLICT_CHIP_THEIRS: &str = "vcs.conflict.chip.theirs";
    /// The both button among the pick buttons an open chunk's chip offers.
    pub const VCS_CONFLICT_CHIP_BOTH: &str = "vcs.conflict.chip.both";
    /// The tag in the conflict view's File Header that counts the shown file's
    /// open conflicts.
    pub const VCS_CONFLICT_TAG: &str = "vcs.conflict.tag";
    /// The File Header's tag once the shown file holds no open conflict.
    pub const VCS_CONFLICT_TAG_RESOLVED: &str = "vcs.conflict.tag.resolved";
    /// The ancestor's text, which the merged column shows for an unresolved
    /// chunk.
    pub const VCS_CONFLICT_GHOST: &str = "vcs.conflict.ghost";
    /// The mark on the tab of a file that still holds a conflict.
    pub const VCS_CONFLICT_MARK: &str = "vcs.conflict.mark";
    /// The merged column's header cell in the merge view.
    pub const VCS_CONFLICT_HEAD: &str = "vcs.conflict.head";
    /// The banner row that names a merge in progress.
    pub const VCS_MERGE_BANNER: &str = "vcs.merge.banner";
    /// The banner row that names a rebase paused on a conflict.
    pub const VCS_REBASE_BANNER: &str = "vcs.rebase.banner";
    /// The banner row under the tab bar that names a blame checkout until its
    /// return, in its foreground on its background.
    pub const VCS_CHECKOUT_BANNER: &str = "vcs.checkout.banner";
    /// The git status panel's conflicted section, its head and its rows' bars,
    /// with an operation banner's abort key and a conflicted row's note.
    pub const VCS_STATUS_CONFLICTED: &str = "vcs.status.conflicted";
    /// The commit or continue key of the git status panel's operation banner,
    /// and the note of a row whose conflict resolved.
    pub const VCS_STATUS_STAGED: &str = "vcs.status.staged";
    /// The band behind each section head of the git status panel, in the order
    /// conflicted, staged, unstaged, untracked.
    ///
    /// Only the background reads. A band left unset draws no band, so its head
    /// stands on the list's own surface.
    pub const VCS_STATUS_BAND: [&str; 4] = [
        "vcs.status.band.conflicted",
        "vcs.status.band.staged",
        "vcs.status.band.unstaged",
        "vcs.status.band.untracked",
    ];
    /// The chip of each section in the File Header of a file the git status
    /// stack shows, in the order conflicted, staged, unstaged, untracked.
    ///
    /// A chip left unset draws its text alone, in the section's color.
    pub const VCS_STATUS_CHIP: [&str; 4] = [
        "vcs.status.chip.conflicted",
        "vcs.status.chip.staged",
        "vcs.status.chip.unstaged",
        "vcs.status.chip.untracked",
    ];

    pub const VCS_COMMIT_SHA: &str = "vcs.commit.sha";
    pub const VCS_COMMIT_SUMMARY: &str = "vcs.commit.summary";
    pub const VCS_COMMIT_METADATA: &str = "vcs.commit.metadata";
    /// The conventional prefix of a commit subject, such as
    /// `feat(stoat_kit):`.
    ///
    /// A theme that leaves it unset draws the prefix in
    /// [`VCS_COMMIT_SUMMARY`].
    pub const VCS_COMMIT_PREFIX: &str = "vcs.commit.prefix";
    /// The chip that names a commit's first parent in the commits view's
    /// detail header.
    pub const VCS_COMMIT_PARENT: &str = "vcs.commit.parent";
    /// The chip of every parent after the first, the branches a merge brings
    /// in. A theme that leaves it unset paints them as [`VCS_COMMIT_PARENT`].
    pub const VCS_COMMIT_PARENT_MERGED: &str = "vcs.commit.parent.merged";
    /// The background of a line the commit added, in the commits view's
    /// preview. A theme that leaves it unset tints no row.
    pub const VCS_COMMIT_ROW_ADDED: &str = "vcs.commit.row.added";
    /// The background of a line the commit removed, in the commits view's
    /// preview. A theme that leaves it unset tints no row.
    pub const VCS_COMMIT_ROW_REMOVED: &str = "vcs.commit.row.removed";
    /// The colors the commit graph's lanes cycle through, by lane index.
    ///
    /// A lane index carries no meaning of its own, so the six only need to
    /// stay tellable apart where neighbouring lanes run side by side.
    pub const VCS_LANES: [&str; 6] = [
        "vcs.lane.1",
        "vcs.lane.2",
        "vcs.lane.3",
        "vcs.lane.4",
        "vcs.lane.5",
        "vcs.lane.6",
    ];

    /// The badge that marks the commits list's HEAD row and names the branch
    /// HEAD is on.
    pub const VCS_REF_HEAD: &str = "vcs.ref.head";
    /// The badge of a remote-tracking branch, such as `origin/main`, in the
    /// commits list.
    ///
    /// A local branch's badge takes its lane's color instead, which ties the
    /// name to the line the branch runs down.
    pub const VCS_REF_REMOTE: &str = "vcs.ref.remote";
    pub const VCS_REF_TAG: &str = "vcs.ref.tag";

    pub const VCS_REBASE_PICK: &str = "vcs.rebase.pick";
    pub const VCS_REBASE_SQUASH: &str = "vcs.rebase.squash";
    pub const VCS_REBASE_FIXUP: &str = "vcs.rebase.fixup";
    pub const VCS_REBASE_REWORD: &str = "vcs.rebase.reword";
    pub const VCS_REBASE_EDIT: &str = "vcs.rebase.edit";
    pub const VCS_REBASE_DROP: &str = "vcs.rebase.drop";

    pub const CHAT_USER: &str = "chat.user";
    pub const CHAT_TEXT: &str = "chat.text";
    pub const CHAT_META: &str = "chat.meta";
    pub const CHAT_TIME: &str = "chat.time";
    pub const CHAT_THINKING: &str = "chat.thinking";
    pub const CHAT_TOOL_HEADER: &str = "chat.tool.header";
    pub const CHAT_TOOL_BODY: &str = "chat.tool.body";
    pub const CHAT_TOOL_FOCUSED: &str = "chat.tool.focused";
    pub const CHAT_TOOL_STATUS_RUNNING: &str = "chat.tool.status.running";
    pub const CHAT_TOOL_STATUS_DONE: &str = "chat.tool.status.done";
    pub const CHAT_TOOL_STATUS_FAILED: &str = "chat.tool.status.failed";
    pub const CHAT_TOOL_STATUS_CANCELLED: &str = "chat.tool.status.cancelled";
    pub const CHAT_ERROR: &str = "chat.error";
    pub const CHAT_SEPARATOR: &str = "chat.separator";
    pub const CHAT_THROBBER: &str = "chat.throbber";
}

#[cfg(test)]
mod tests {
    use super::*;
    use stoat_config::parse;

    /// The shipped config, read by path because `stoat` embeds it above this crate.
    const DEFAULT_KEYMAP: &str = include_str!("../../config.stcfg");

    fn load(source: &str, name: &str) -> Theme {
        let (config, errors) = parse(source);
        assert!(errors.is_empty(), "parse errors: {errors:?}");
        let config = config.expect("expected successful parse");
        Theme::from_config(&config, name).expect("theme load failed")
    }

    fn load_err(source: &str, name: &str) -> ThemeError {
        let (config, errors) = parse(source);
        assert!(errors.is_empty(), "parse errors: {errors:?}");
        let config = config.expect("expected successful parse");
        Theme::from_config(&config, name).expect_err("expected theme load error")
    }

    fn spec(corner_radius: u8, shadow: PanelShadow, inset_x: u8, above_pools: bool) -> PanelSpec {
        PanelSpec {
            corner_radius,
            shadow,
            inset_x,
            above_pools,
        }
    }

    #[test]
    fn missing_theme_errors() {
        let src = "theme dark { ui.cursor.fg = red; }";
        assert!(matches!(
            load_err(src, "light"),
            ThemeError::ThemeNotFound { name, .. } if name == "light"
        ));
    }

    #[test]
    fn named_color_resolution() {
        let src = "theme t { ui.cursor.fg = red; }";
        let theme = load(src, "t");
        assert_eq!(
            theme.try_get("ui.cursor"),
            Some(Style::default().fg(Color::Red))
        );
    }

    #[test]
    fn hex_color_string() {
        let src = r##"theme t { ui.cursor.fg = "#89b4fa"; }"##;
        let theme = load(src, "t");
        assert_eq!(
            theme.try_get("ui.cursor"),
            Some(Style::default().fg(Color::Rgb(0x89, 0xb4, 0xfa)))
        );
    }

    #[test]
    fn palette_ref_from_let() {
        let src = r##"theme t {
            let accent = "#89b4fa";
            ui.cursor.fg = accent;
        }"##;
        let theme = load(src, "t");
        assert_eq!(
            theme.palette_get("accent"),
            Some(Color::Rgb(0x89, 0xb4, 0xfa))
        );
        assert_eq!(
            theme.try_get("ui.cursor"),
            Some(Style::default().fg(Color::Rgb(0x89, 0xb4, 0xfa)))
        );
    }

    #[test]
    fn map_value_sets_fg_bg_modifiers() {
        let src = r##"theme t {
            let bg = "#000000";
            let accent = "#89b4fa";
            ui.cursor = { fg: bg, bg: accent, modifiers: [bold, italic] };
        }"##;
        let theme = load(src, "t");
        let style = theme.try_get("ui.cursor").unwrap();
        assert_eq!(style.fg, Some(Color::Rgb(0, 0, 0)));
        assert_eq!(style.bg, Some(Color::Rgb(0x89, 0xb4, 0xfa)));
        assert!(style.add_modifier.contains(Modifier::BOLD));
        assert!(style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn dotted_path_form_equivalent_to_map() {
        let map_src = r##"theme t {
            ui.cursor = { fg: red, bg: blue };
        }"##;
        let dotted_src = r##"theme t {
            ui.cursor.fg = red;
            ui.cursor.bg = blue;
        }"##;
        assert_eq!(
            load(map_src, "t").try_get("ui.cursor"),
            load(dotted_src, "t").try_get("ui.cursor")
        );
    }

    #[test]
    fn panel_role_fields_parse_into_a_spec() {
        let src = r##"theme t {
            ui.panel.popout = { radius: 3, shadow: drop, inset_x: 5, above_pools: true };
        }"##;
        assert_eq!(
            load(src, "t").panel(PanelRole::Popout),
            spec(3, PanelShadow::Drop, 5, true)
        );
    }

    #[test]
    fn an_unset_panel_role_answers_ermine_defaults() {
        let theme = load("theme t { ui.panel.island.radius = 7; }", "t");
        assert_eq!(
            [PanelRole::Island, PanelRole::Popout, PanelRole::Overlay]
                .map(|role| theme.panel(role)),
            [
                spec(7, PanelShadow::None_, 0, false),
                spec(4, PanelShadow::Overhang, 0, false),
                spec(6, PanelShadow::Drop, 0, true),
            ],
            "the island takes its set radius, and every unset field answers Ermine's"
        );
    }

    #[test]
    fn a_bad_shadow_name_errors() {
        let src = "theme t { ui.panel.island = { shadow: fuzzy }; }";
        assert!(matches!(
            load_err(src, "t"),
            ThemeError::InvalidMetricValue { scope, field, .. }
                if scope == "ui.panel.island" && field == "shadow"
        ));
    }

    #[test]
    fn type_scale_reads_the_scale_field() {
        let src = "theme t { ui.type.title = { scale: 300 }; ui.type.small.scale = 190; }";
        let theme = load(src, "t");
        let roles = [
            TypeRole::Title,
            TypeRole::Body,
            TypeRole::Ui,
            TypeRole::Caption,
            TypeRole::Small,
            TypeRole::Mode,
        ];

        assert_eq!(
            roles.map(|role| theme.themed_type_scale(role)),
            [300, 256, 232, 216, 190, 208],
            "a set scale wins, and every unset role answers Ermine's"
        );

        let captioned = load("theme c { ui.type.caption.scale = 220; }", "c");
        assert_eq!(
            captioned.themed_type_scale(TypeRole::Caption),
            220,
            "the caption step reads its own scope"
        );
    }

    #[test]
    fn a_metric_value_outside_its_field_errors() {
        let accepted: Vec<&str> = [
            "radius: red",
            "radius: 2.5",
            "radius: 256",
            "inset_x: -1",
            "scale: 0",
            "scale: 65536",
            "shadow: 1",
            "above_pools: 1",
        ]
        .into_iter()
        .filter(|entry| {
            let src = format!("theme t {{ ui.panel.island = {{ {entry} }}; }}");
            !matches!(
                Theme::from_config(&parse(&src).0.expect("parses"), "t"),
                Err(ThemeError::InvalidMetricValue { .. })
            )
        })
        .collect();

        assert_eq!(
            accepted,
            Vec::<&str>::new(),
            "values that load without an error"
        );
    }

    #[test]
    fn cursor_style_falls_back_to_reverse_video() {
        assert_eq!(
            Theme::empty().cursor_style(),
            Style::default().add_modifier(Modifier::REVERSED),
            "a theme styling no cursor scope still paints a visible caret"
        );
    }

    #[test]
    fn cursor_style_keeps_a_styled_cursor_verbatim() {
        let theme = load("theme t { ui.cursor.fg = red; }", "t");
        assert_eq!(
            theme.cursor_style(),
            Style::default().fg(Color::Red),
            "a theme that styles the cursor gets no added modifier"
        );
    }

    #[test]
    fn scope_fallback_broadens_progressively() {
        let src = "theme t { syntax.keyword.fg = red; }";
        let theme = load(src, "t");
        let expected = Some(Style::default().fg(Color::Red));
        assert_eq!(theme.try_get("syntax.keyword"), expected);
        assert_eq!(theme.try_get("syntax.keyword.control"), expected);
        assert_eq!(
            theme.try_get("syntax.keyword.control.conditional"),
            expected
        );
        assert_eq!(theme.try_get("syntax.string"), None);
    }

    #[test]
    fn fallback_prefers_most_specific() {
        let src = r##"theme t {
            syntax.keyword.fg = blue;
            syntax.keyword.control.fg = red;
        }"##;
        let theme = load(src, "t");
        assert_eq!(
            theme.try_get("syntax.keyword"),
            Some(Style::default().fg(Color::Blue))
        );
        assert_eq!(
            theme.try_get("syntax.keyword.control"),
            Some(Style::default().fg(Color::Red))
        );
        assert_eq!(
            theme.try_get("syntax.keyword.control.conditional"),
            Some(Style::default().fg(Color::Red))
        );
    }

    #[test]
    fn unknown_color_ident_errors() {
        let src = "theme t { ui.cursor.fg = notacolor; }";
        assert!(matches!(
            load_err(src, "t"),
            ThemeError::UnknownColor { name, .. } if name == "notacolor"
        ));
    }

    #[test]
    fn invalid_hex_errors() {
        let src = r##"theme t { ui.cursor.fg = "#gggggg"; }"##;
        assert!(matches!(
            load_err(src, "t"),
            ThemeError::InvalidHexColor { value, .. } if value == "#gggggg"
        ));
    }

    #[test]
    fn unknown_field_errors() {
        let src = "theme t { ui.cursor = { color: red }; }";
        assert!(matches!(
            load_err(src, "t"),
            ThemeError::UnknownField { scope, field, .. }
                if scope == "ui.cursor" && field == "color"
        ));
    }

    #[test]
    fn unknown_modifier_errors() {
        let src = "theme t { ui.cursor = { fg: red, modifiers: [sparkles] }; }";
        assert!(matches!(
            load_err(src, "t"),
            ThemeError::UnknownModifier { name, .. } if name == "sparkles"
        ));
    }

    #[test]
    fn later_theme_block_overrides_earlier() {
        let src = r##"
            theme t {
                let accent = "#000000";
                ui.cursor = { fg: accent };
            }
            theme t {
                let accent = "#ffffff";
                ui.cursor.fg = accent;
            }
        "##;
        let theme = load(src, "t");
        assert_eq!(
            theme.palette_get("accent"),
            Some(Color::Rgb(0xff, 0xff, 0xff))
        );
        assert_eq!(
            theme.try_get("ui.cursor"),
            Some(Style::default().fg(Color::Rgb(0xff, 0xff, 0xff)))
        );
    }

    #[test]
    fn later_palette_let_recolors_earlier_scope() {
        let src = r##"
            theme t {
                let accent = "#000000";
                ui.cursor.fg = accent;
            }
            theme t {
                let accent = "#ffffff";
            }
        "##;
        let theme = load(src, "t");
        assert_eq!(
            theme.try_get("ui.cursor").and_then(|s| s.fg),
            Some(Color::Rgb(0xff, 0xff, 0xff)),
            "a later block redefining accent recolors the scope that referenced it",
        );
    }

    #[test]
    fn partial_override_preserves_untouched_fields() {
        let src = r##"
            theme t {
                ui.cursor = { fg: red, bg: blue };
            }
            theme t {
                ui.cursor.bg = green;
            }
        "##;
        let theme = load(src, "t");
        let style = theme.try_get("ui.cursor").unwrap();
        assert_eq!(style.fg, Some(Color::Red));
        assert_eq!(style.bg, Some(Color::Green));
    }

    #[test]
    fn inherited_theme_recolors_via_overridden_let() {
        let src = r##"
            theme base {
                let accent = "#000000";
                ui.cursor.fg = accent;
                ui.border.fg = accent;
            }
            theme variant inherits base {
                let accent = "#ffffff";
            }
        "##;
        let theme = load(src, "variant");
        let white = Some(Color::Rgb(0xff, 0xff, 0xff));
        assert_eq!(theme.try_get("ui.cursor").and_then(|s| s.fg), white);
        assert_eq!(
            theme.try_get("ui.border").and_then(|s| s.fg),
            white,
            "the parent's scopes are inherited and recolored by the override",
        );
    }

    #[test]
    fn two_level_inheritance_chain_resolves() {
        let src = r##"
            theme grand { ui.cursor.fg = red; }
            theme mid inherits grand { ui.border.fg = green; }
            theme child inherits mid { ui.text.fg = blue; }
        "##;
        let theme = load(src, "child");
        assert_eq!(
            theme.try_get("ui.cursor").and_then(|s| s.fg),
            Some(Color::Red)
        );
        assert_eq!(
            theme.try_get("ui.border").and_then(|s| s.fg),
            Some(Color::Green)
        );
        assert_eq!(
            theme.try_get("ui.text").and_then(|s| s.fg),
            Some(Color::Blue)
        );
    }

    #[test]
    fn inheritance_loop_errors_cycle() {
        let src = r##"
            theme a inherits b { }
            theme b inherits a { }
        "##;
        assert!(matches!(
            load_err(src, "a"),
            ThemeError::InheritanceCycle { .. }
        ));
    }

    #[test]
    fn missing_parent_errors_not_found() {
        let src = r##"theme child inherits nope { ui.cursor.fg = red; }"##;
        assert!(matches!(
            load_err(src, "child"),
            ThemeError::ThemeNotFound { name, .. } if name == "nope"
        ));
    }

    #[test]
    fn empty_theme_get_returns_default() {
        let theme = Theme::empty();
        assert_eq!(theme.get("ui.cursor"), Style::default());
        assert_eq!(theme.try_get("ui.cursor"), None);
    }

    #[test]
    fn named_color_case_insensitive_and_aliases() {
        let src = r##"theme t {
            a.fg = gray;
            b.fg = grey;
            c.fg = DarkGray;
            d.fg = light_red;
        }"##;
        let theme = load(src, "t");
        assert_eq!(theme.try_get("a").unwrap().fg, Some(Color::Gray));
        assert_eq!(theme.try_get("b").unwrap().fg, Some(Color::Gray));
        assert_eq!(theme.try_get("c").unwrap().fg, Some(Color::DarkGray));
        assert_eq!(theme.try_get("d").unwrap().fg, Some(Color::LightRed));
    }

    #[test]
    fn ansi_indexed_color() {
        let src = r##"theme t { ui.cursor.fg = "ansi(42)"; }"##;
        let theme = load(src, "t");
        assert_eq!(
            theme.try_get("ui.cursor").unwrap().fg,
            Some(Color::Indexed(42))
        );
    }

    /// The themes the shipped config defines, the default first.
    fn shipped_themes() -> [Theme; 2] {
        ["ermine_night", "default_dark"].map(|name| load(DEFAULT_KEYMAP, name))
    }

    fn rgb(hex: u32) -> Color {
        let [_, r, g, b] = hex.to_be_bytes();
        Color::Rgb(r, g, b)
    }

    #[test]
    fn the_ermine_theme_resolves_from_the_shipped_config() {
        let theme = load(DEFAULT_KEYMAP, "ermine_night");
        assert_eq!(
            (
                theme.get(scope::UI_BACKGROUND).bg,
                theme.get(scope::UI_SURFACE_CHROME).bg,
                theme.get(scope::UI_SURFACE_GROUND).bg,
                theme.get(scope::UI_STATUSLINE_NORMAL).fg,
                theme.get(scope::UI_TABBAR_INACTIVE).fg,
                theme.panel(PanelRole::Island),
                theme.panel(PanelRole::Popout),
                theme.panel(PanelRole::Overlay),
                theme.themed_type_scale(TypeRole::Small),
                theme.themed_type_scale(TypeRole::Ui),
            ),
            (
                Some(rgb(0x17191e)),
                Some(rgb(0x121418)),
                Some(rgb(0x0c0e11)),
                Some(rgb(0x7fb0ff)),
                Some(rgb(0x838a98)),
                spec(6, PanelShadow::None_, 0, false),
                spec(4, PanelShadow::Overhang, 0, false),
                spec(6, PanelShadow::Drop, 0, true),
                208,
                232,
            )
        );
    }

    /// The ermine merge tags take the MergeKindsChanges board's colors, the
    /// conflict tag #f59aa0 on #3a2026 and the merged tag #c59af0 on #2a2236.
    /// A theme that sets neither scope, as default_dark does, draws each tag's
    /// text alone, the conflict tag in the conflict header's color and the
    /// merged tag in the color of theirs.
    #[test]
    fn a_merge_tag_without_its_scope_takes_its_fallback_text_color() {
        let [ermine, dark] =
            ["ermine_night", "default_dark"].map(|name| load(DEFAULT_KEYMAP, name));
        let tag = |fg: u32, bg: u32| Style::new().fg(rgb(fg)).bg(rgb(bg));
        let text = |fg: u32| Style::new().fg(rgb(fg));

        assert_eq!(
            [
                ermine.conflict_tag_style(),
                ermine.merged_tag_style(),
                dark.conflict_tag_style(),
                dark.merged_tag_style(),
            ],
            [
                tag(0xf59aa0, 0x3a2026),
                tag(0xc59af0, 0x2a2236),
                text(0xe06c75),
                text(0xc678dd),
            ],
        );
    }

    /// A let takes its color where it stands, so a role the ermine block does
    /// not restate keeps default_dark's color in every scope inherited from it.
    #[test]
    fn the_ermine_semantic_colors_reach_the_inherited_scopes() {
        let theme = load(DEFAULT_KEYMAP, "ermine_night");
        assert_eq!(
            [
                scope::UI_TEXT,
                scope::UI_TEXT_DIM,
                scope::UI_TEXT_MUTED,
                scope::DIFF_ADDED,
                scope::DIFF_DELETED,
                scope::UI_DIAGNOSTIC_WARNING,
                scope::UI_STATUSLINE_RUN,
            ]
            .map(|name| theme.get(name).fg),
            [
                0xdfe2e8, 0xa3a9b5, 0x838a98, 0x8fd18a, 0xf2777f, 0xe8bd6a, 0xc59af0
            ]
            .map(|hex| Some(rgb(hex))),
            "text, dim, muted, success, danger, warning, and special"
        );
    }

    /// A map setting layers over the parent's fields, so an override that
    /// drops one of default_dark's modifiers states the empty set.
    #[test]
    fn the_ermine_overrides_drop_the_parent_modifiers() {
        let theme = load(DEFAULT_KEYMAP, "ermine_night");
        assert_eq!(
            [
                scope::UI_CURSOR,
                scope::UI_SELECTION_REVERSED,
                "syntax.keyword"
            ]
            .map(|name| theme.get(name)),
            [
                Style::default().fg(rgb(0x17191e)).bg(rgb(0x8a909c)),
                Style::default().fg(rgb(0xdfe2e8)).bg(rgb(0x23324a)),
                Style::default().fg(rgb(0xc59af0)),
            ]
        );
    }

    /// A theme that sets the list scopes gives every list one look, as
    /// ermine_night does. A theme that leaves them unset, as default_dark does,
    /// paints a list with the selection scope it names and with
    /// `ui.search.match`.
    #[test]
    fn the_list_scopes_fall_back_to_the_lists_own_scopes() {
        let [ermine, dark] = shipped_themes();
        let custom = load(
            "theme t { ui.selection.bg = red; ui.list.selected.bg = blue; }",
            "t",
        );
        let styles = |theme: &Theme| {
            (
                theme.list_selected(scope::UI_SELECTION_REVERSED),
                theme.list_match(),
            )
        };

        assert_eq!(
            [styles(&custom), styles(&ermine), styles(&dark)],
            [
                (Style::default().bg(Color::Blue), Style::default()),
                (
                    Style::default().fg(rgb(0xdfe2e8)).bg(rgb(0x243552)),
                    Style::default()
                        .fg(rgb(0xe8bd6a))
                        .add_modifier(Modifier::BOLD),
                ),
                (
                    Style::default()
                        .fg(rgb(0x282c34))
                        .bg(rgb(0xfafafa))
                        .add_modifier(Modifier::REVERSED),
                    Style::default().fg(rgb(0x282c34)).bg(rgb(0xe5c07b)),
                ),
            ],
        );
    }

    #[test]
    fn the_ermine_theme_answers_every_scope_default_dark_does() {
        let [ermine, dark] = shipped_themes();
        let missing: Vec<&String> = dark
            .styles
            .keys()
            .filter(|name| !ermine.styles.contains_key(*name))
            .collect();
        assert_eq!(missing, Vec::<&String>::new(), "scopes ermine_night lacks");
    }

    /// A walkthrough draws its marks in whatever color it is handed, so a scope
    /// a shipped theme leaves out draws in the fallback and reads as a bug in
    /// the drawing rather than a missing color.
    #[test]
    fn the_shipped_theme_answers_for_every_walkthrough_scope() {
        for theme in shipped_themes() {
            let unanswered: Vec<&str> = [scope::UI_WALKTHROUGH_FOCUS, scope::UI_WALKTHROUGH_CARD]
                .into_iter()
                .chain(scope::UI_WALKTHROUGH_MARKERS)
                .filter(|name| theme.try_get(name).and_then(|style| style.fg).is_none())
                .collect();

            assert_eq!(
                unanswered,
                Vec::<&str>::new(),
                "{}: every scope has a color",
                theme.name
            );
        }
    }

    /// A card is a stroke around a fill, so it needs both halves. The other
    /// seven are strokes alone.
    #[test]
    fn the_card_scope_carries_a_fill_as_well_as_a_stroke() {
        for theme in shipped_themes() {
            let card = theme.try_get(scope::UI_WALKTHROUGH_CARD).expect("declared");

            assert!(card.fg.is_some(), "{}: the stroke", theme.name);
            assert!(card.bg.is_some(), "{}: and the fill behind it", theme.name);
        }
    }

    /// Annotations cycle through the markers, so two adjacent ones drawing the
    /// same color would read as one annotation in two places.
    #[test]
    fn every_marker_slot_is_a_distinct_color() {
        for theme in shipped_themes() {
            let mut colors: Vec<Color> = scope::UI_WALKTHROUGH_MARKERS
                .iter()
                .map(|name| theme.try_get(name).and_then(|style| style.fg).expect(name))
                .collect();

            let declared = colors.len();
            colors.sort_by_key(|color| format!("{color:?}"));
            colors.dedup();
            assert_eq!(
                colors.len(),
                declared,
                "{}: no two slots share a color",
                theme.name
            );
        }
    }

    /// A tag tells file types apart by its color alone, so each type needs a
    /// color of its own. Every shipped theme colors the Rust, Markdown, and
    /// config tags, and the C tag where it sets one.
    #[test]
    fn every_type_tag_has_a_color_of_its_own() {
        for theme in shipped_themes() {
            let mut colors: Vec<Color> = [
                scope::UI_TAG_RUST,
                scope::UI_TAG_MARKDOWN,
                scope::UI_TAG_CONFIG,
            ]
            .iter()
            .map(|name| theme.try_get(name).and_then(|style| style.fg).expect(name))
            .chain(theme.try_get(scope::UI_TAG_C).and_then(|style| style.fg))
            .collect();
            let tags = colors.len();

            colors.sort_by_key(|color| format!("{color:?}"));
            colors.dedup();
            assert_eq!(
                colors.len(),
                tags,
                "{}: no two tags share a color",
                theme.name
            );
        }
    }

    /// A theme that colors only `ui.tag.data` colors the config, JSON with
    /// comments, and NDJSON data tags in it too.
    #[test]
    fn the_data_tag_scopes_fall_back_to_ui_tag_data() {
        let theme = load(r##"theme t { ui.tag.data.fg = "#8fd18a"; }"##, "t");
        let fg = |name| theme.try_get(name).and_then(|style| style.fg);

        assert_eq!(
            [
                scope::UI_TAG_DATA,
                scope::UI_TAG_DATA_CONFIG,
                scope::UI_TAG_DATA_JSONC,
                scope::UI_TAG_DATA_NDJSON,
            ]
            .map(fg),
            [Some(rgb(0x8fd18a)); 4],
        );
    }

    /// ermine_night colors a data file's extension as the Data View boards
    /// do, green for CSV and JSON, yellow for RON and YAML, and teal for JSON
    /// with comments and for NDJSON.
    #[test]
    fn the_ermine_theme_colors_the_data_tags_as_the_boards_do() {
        let [ermine, _] = shipped_themes();
        let fg = |name| ermine.try_get(name).and_then(|style| style.fg);

        assert_eq!(
            [
                scope::UI_TAG_DATA,
                scope::UI_TAG_DATA_CONFIG,
                scope::UI_TAG_DATA_JSONC,
                scope::UI_TAG_DATA_NDJSON,
            ]
            .map(fg),
            [0x8fd18a, 0xe8bd6a, 0x6cc7d6, 0x6cc7d6].map(|hex| Some(rgb(hex))),
        );
    }

    /// The ermine theme gives a read-only pane's label and ring their own two
    /// colors, and default_dark leaves the ring unset, so it draws none.
    #[test]
    fn the_ermine_theme_colors_the_read_only_label_and_frame() {
        let [ermine, dark] = shipped_themes();
        let fg = |name| ermine.try_get(name).and_then(|style| style.fg);
        assert_eq!(
            (
                fg(scope::UI_READONLY_LABEL),
                fg(scope::UI_READONLY_FRAME),
                dark.try_get(scope::UI_READONLY_FRAME),
            ),
            (Some(rgb(0xc9b383)), Some(rgb(0x8a7650)), None),
            "the label, the ring, and no ring under default_dark",
        );
    }

    /// Both shipped themes color the header strip of a data file shown as
    /// Text, as the chip's text and box, the rule, the gap, the chord, and the
    /// muted words, which take the board's gray under ermine.
    ///
    /// The two colors after those are the text and the ground of the box that
    /// holds a note under the file's text, the JsonQueryGroup board's under
    /// ermine. The last two are the part read and the whole of the scan bar,
    /// the JsonQueryLarge board's under ermine.
    #[test]
    fn the_shipped_themes_color_the_data_strip() {
        let strip = |theme: &Theme| {
            [
                theme.get(scope::UI_DATA_STRIP_CHIP).fg,
                theme.get(scope::UI_DATA_STRIP_CHIP).bg,
                theme.get(scope::UI_DATA_STRIP_RULE).fg,
                theme.get(scope::UI_DATA_STRIP_GAP).fg,
                theme.get(scope::UI_DATA_STRIP_KEY).fg,
                theme.get(scope::UI_TEXT_MUTED).fg,
                theme.get(scope::UI_DATA_BOX).fg,
                theme.get(scope::UI_DATA_BOX).bg,
                theme.get(scope::UI_TABLE_SCAN).fg,
                theme.get(scope::UI_TABLE_SCAN).bg,
            ]
        };

        assert_eq!(
            shipped_themes().each_ref().map(strip),
            [
                [
                    0xa3a9b5, 0x22252b, 0x22252b, 0x3e434e, 0x6cc7d6, 0x838a98, 0xa3a9b5, 0x141619,
                    0x7fb0ff, 0x262a32,
                ],
                [
                    0xfafafa, 0x333842, 0x333842, 0x636d83, 0x56b6c2, 0x636d83, 0xabb2bf, 0x333842,
                    0x56b6c2, 0x333842,
                ],
            ]
            .map(|colors| colors.map(|hex| Some(rgb(hex)))),
        );
    }

    /// Both shipped themes color the header strip of Structured Text, as the
    /// bold format word, the unlit view words, and the lit word's text and
    /// box, which take the StructText board's colors under ermine.
    #[test]
    fn the_shipped_themes_color_the_structured_strip() {
        let strip = |theme: &Theme| {
            let format = theme.get(scope::UI_DATA_STRIP_FORMAT);
            let lit = theme.get(scope::UI_DATA_STRIP_VIEW_LIT);
            (
                format.add_modifier.contains(Modifier::BOLD),
                [
                    format.fg,
                    theme.get(scope::UI_DATA_STRIP_VIEW).fg,
                    lit.fg,
                    lit.bg,
                ],
            )
        };

        assert_eq!(
            shipped_themes().each_ref().map(strip),
            [
                (true, [0x8fd18a, 0x838a98, 0xdfe2e8, 0x3e434e]),
                (true, [0x98c379, 0x636d83, 0xfafafa, 0x333842]),
            ]
            .map(|(bold, colors)| (bold, colors.map(|hex| Some(rgb(hex))))),
        );
    }

    /// Both shipped themes draw the View Format chip of the Structured strip
    /// in their info color over a box, the StructViewFormat board's `#6cc7d6`
    /// over `#1b2a2d` under ermine.
    #[test]
    fn the_shipped_themes_color_the_view_format_chip() {
        let chip = |theme: &Theme| {
            let state = theme.get(scope::UI_DATA_STRIP_STATE);
            [state.fg, state.bg]
        };

        assert_eq!(
            shipped_themes().each_ref().map(chip),
            [[0x6cc7d6, 0x1b2a2d], [0x56b6c2, 0x333842]]
                .map(|colors| colors.map(|hex| Some(rgb(hex)))),
        );
    }

    /// Both shipped themes draw the status row's Data View chip in their info
    /// color over a box, the board's teal over its dark teal under ermine.
    #[test]
    fn the_shipped_themes_color_the_data_chip() {
        let chip = |theme: &Theme| {
            let style = theme.get(scope::UI_DATA_CHIP);
            [style.fg, style.bg]
        };

        assert_eq!(
            shipped_themes().each_ref().map(chip),
            [[0x6cc7d6, 0x1b2a2d], [0x56b6c2, 0x333842]]
                .map(|colors| colors.map(|hex| Some(rgb(hex)))),
        );
    }

    /// Both shipped themes draw a problem note's fix chip in their info color
    /// over a box, the board's teal over its dark teal under ermine.
    #[test]
    fn the_shipped_themes_color_the_fix_chip() {
        let chip = |theme: &Theme| {
            let style = theme.get(scope::UI_DATA_FIX);
            [style.fg, style.bg]
        };

        assert_eq!(
            shipped_themes().each_ref().map(chip),
            [[0x6cc7d6, 0x1b2a2d], [0x56b6c2, 0x333842]]
                .map(|colors| colors.map(|hex| Some(rgb(hex)))),
        );
    }

    /// Both shipped themes draw an unsaved edit's note in their success color
    /// and ground its token in a dark color, the StructViewFormat board's
    /// `#8fd18a` note on `#2a3a26` under ermine.
    #[test]
    fn the_shipped_themes_color_the_edit_note_and_its_ground() {
        let edit = |theme: &Theme| {
            [
                theme.get(scope::UI_DATA_NOTE_EDIT).fg,
                theme.get(scope::UI_DATA_NOTE_EDIT_GROUND).bg,
            ]
        };

        assert_eq!(
            shipped_themes().each_ref().map(edit),
            [[0x8fd18a, 0x2a3a26], [0x98c379, 0x333842]]
                .map(|colors| colors.map(|hex| Some(rgb(hex)))),
        );
    }

    /// Both shipped themes ground a value a hosted filter tests in a dark
    /// color, the StructQueryFilter board's `#3a3220` under ermine.
    #[test]
    fn the_shipped_themes_ground_a_tested_value() {
        assert_eq!(
            shipped_themes()
                .each_ref()
                .map(|theme| theme.get(scope::UI_DATA_GROUND_TESTED).bg),
            [0x3a3220, 0x333842].map(|hex| Some(rgb(hex))),
        );
    }

    /// Both shipped themes ground the value the Value Menu acts on in a dark
    /// color, the StructQueryMenu board's `#2a3a52` under ermine.
    #[test]
    fn the_shipped_themes_ground_a_picked_value() {
        assert_eq!(
            shipped_themes()
                .each_ref()
                .map(|theme| theme.get(scope::UI_DATA_GROUND_PICKED).bg),
            [0x2a3a52, 0x333842].map(|hex| Some(rgb(hex))),
        );
    }

    /// Both shipped themes ground a value a hosted `set` previews in a dark
    /// color, the StructQueryMutate board's `#25402a` under ermine.
    #[test]
    fn the_shipped_themes_ground_a_written_value() {
        assert_eq!(
            shipped_themes()
                .each_ref()
                .map(|theme| theme.get(scope::UI_DATA_GROUND_WRITTEN).bg),
            [0x25402a, 0x333842].map(|hex| Some(rgb(hex))),
        );
    }

    /// The ermine theme draws a commit message's subject ruler in the divider
    /// color and its limit ruler in a color of its own, and default_dark
    /// leaves both unset, so it draws no ruler.
    #[test]
    fn the_ermine_theme_colors_the_two_rulers() {
        let [ermine, dark] = shipped_themes();
        let fg = |name| ermine.try_get(name).and_then(|style| style.fg);
        assert_eq!(
            (
                fg(scope::UI_RULER),
                fg(scope::UI_RULER_LIMIT),
                dark.try_get(scope::UI_RULER),
                dark.try_get(scope::UI_RULER_LIMIT),
            ),
            (Some(rgb(0x22252b)), Some(rgb(0x2b2230)), None, None),
        );
    }

    /// The ermine theme draws the Commit Context tray on the board's surface
    /// with its branch in the info color and its commit list's thumb in the
    /// board's thumb color, and default_dark leaves all three unset.
    #[test]
    fn the_ermine_theme_colors_the_commit_tray() {
        let [ermine, dark] = shipped_themes();
        assert_eq!(
            (
                ermine
                    .try_get(scope::UI_COMMIT_TRAY)
                    .and_then(|style| style.bg),
                ermine
                    .try_get(scope::UI_COMMIT_TRAY_BRANCH)
                    .and_then(|style| style.fg),
                ermine
                    .try_get(scope::UI_COMMIT_TRAY_THUMB)
                    .and_then(|style| style.fg),
                dark.try_get(scope::UI_COMMIT_TRAY),
                dark.try_get(scope::UI_COMMIT_TRAY_BRANCH),
                dark.try_get(scope::UI_COMMIT_TRAY_THUMB),
            ),
            (
                Some(rgb(0x141619)),
                Some(rgb(0x6cc7d6)),
                Some(rgb(0x4a505c)),
                None,
                None,
                None
            ),
        );
    }

    /// The ermine theme draws a commit subject's conventional prefix in its
    /// special color, and default_dark leaves the scope unset.
    #[test]
    fn the_ermine_theme_colors_a_commit_prefix() {
        let [ermine, dark] = shipped_themes();
        assert_eq!(
            (
                ermine
                    .try_get(scope::VCS_COMMIT_PREFIX)
                    .and_then(|style| style.fg),
                dark.try_get(scope::VCS_COMMIT_PREFIX),
            ),
            (Some(rgb(0xc59af0)), None),
        );
    }

    /// The ermine theme draws a held buffer's label in the info color, and
    /// default_dark leaves the scope unset, so its label takes the fallback.
    #[test]
    fn the_ermine_theme_colors_the_held_label() {
        let [ermine, dark] = shipped_themes();
        assert_eq!(
            (
                ermine
                    .try_get(scope::UI_STATUSBAR_HELD)
                    .and_then(|style| style.fg),
                dark.try_get(scope::UI_STATUSBAR_HELD),
            ),
            (Some(rgb(0x6cc7d6)), None),
        );
    }

    /// The ermine theme fills the active tab with the faint accent wash that
    /// the boards' tab pill takes.
    #[test]
    fn the_ermine_theme_fills_the_active_tab_with_the_accent_wash() {
        let theme = load(DEFAULT_KEYMAP, "ermine_night");
        assert_eq!(
            theme.get(scope::UI_TABBAR_ACTIVE).bg,
            Some(rgb(0x243552)),
            "the active tab's fill",
        );
    }

    /// The ermine theme draws the tab bar's workspace name in its special
    /// color, and default_dark leaves the name's scope unset, so the name keeps
    /// the inactive tab's color.
    #[test]
    fn the_ermine_theme_colors_the_tab_bar_name() {
        let [ermine, dark] = shipped_themes();
        assert_eq!(
            (
                ermine
                    .try_get(scope::UI_TABBAR_NAME)
                    .and_then(|style| style.fg),
                dark.try_get(scope::UI_TABBAR_NAME),
            ),
            (Some(rgb(0xc59af0)), None),
            "the special color, and no name color under default_dark",
        );
    }

    /// Both shipped themes color the two Window Chips, and only the ermine
    /// theme colors the tab bar's rule, so default_dark's rule keeps the
    /// inactive border's color.
    #[test]
    fn the_shipped_themes_color_the_window_chip_and_the_rule() {
        let colors = shipped_themes().map(|theme| {
            let focused = theme.get(scope::UI_TABBAR_WINDOW_FOCUSED);
            let unfocused = theme.get(scope::UI_TABBAR_WINDOW_UNFOCUSED);
            (
                focused.fg,
                focused.bg,
                unfocused.fg,
                unfocused.bg,
                theme
                    .try_get(scope::UI_TABBAR_RULE)
                    .and_then(|style| style.fg),
            )
        });
        assert_eq!(
            colors,
            [
                (
                    Some(rgb(0x6cc7d6)),
                    Some(rgb(0x1b2a2d)),
                    Some(rgb(0x838a98)),
                    Some(rgb(0x1e2127)),
                    Some(rgb(0x2e323b)),
                ),
                (
                    Some(rgb(0x56b6c2)),
                    Some(rgb(0x3e4452)),
                    Some(rgb(0x636d83)),
                    Some(rgb(0x282c34)),
                    None,
                ),
            ],
        );
    }

    /// Both shipped themes ring a Global Pane in the boards' purple and set
    /// its `global` tag on the boards' chip.
    #[test]
    fn both_shipped_themes_color_the_global_pane() {
        let colors = shipped_themes().map(|theme| {
            (
                theme
                    .try_get(scope::UI_PANE_GLOBAL_BORDER)
                    .and_then(|style| style.fg),
                theme
                    .try_get(scope::UI_STATUSBAR_GLOBAL)
                    .map(|style| (style.fg, style.bg)),
            )
        });
        let global = (
            Some(rgb(0x6b4f8f)),
            Some((Some(rgb(0xc59af0)), Some(rgb(0x2a2236)))),
        );
        assert_eq!(
            colors,
            [global, global],
            "both shipped themes should color the global pane",
        );
    }

    /// The ermine theme fills the Blame Column with its own surface, and
    /// default_dark leaves the column's scope unset.
    #[test]
    fn the_ermine_theme_colors_the_blame_column() {
        let [ermine, dark] = shipped_themes();
        assert_eq!(
            (
                ermine
                    .try_get(scope::UI_BLAME_COLUMN)
                    .and_then(|style| style.bg),
                dark.try_get(scope::UI_BLAME_COLUMN),
            ),
            (Some(rgb(0x14161a)), None),
            "the column surface, and no column scope under default_dark",
        );
    }

    /// The ermine theme gives the Blame Column's four ages their own colors,
    /// and default_dark leaves the four scopes unset.
    #[test]
    fn the_ermine_theme_colors_the_blame_ages() {
        let [ermine, dark] = shipped_themes();
        assert_eq!(
            (
                scope::UI_BLAME_AGE.map(|name| ermine.try_get(name).and_then(|style| style.fg)),
                scope::UI_BLAME_AGE.map(|name| dark.try_get(name)),
            ),
            (
                [
                    Some(rgb(0x4f5a6e)),
                    Some(rgb(0x5d79a8)),
                    Some(rgb(0x7fb0ff)),
                    Some(rgb(0xa9c8ff)),
                ],
                [None; 4],
            ),
            "the four ages, oldest first, and no age scope under default_dark",
        );
    }

    /// The ermine theme selects a Blame Column commit with the accent bar on
    /// its own surface and a green date, and default_dark leaves both scopes
    /// unset.
    #[test]
    fn the_ermine_theme_colors_the_blame_selection() {
        let [ermine, dark] = shipped_themes();
        let style =
            |theme: &Theme, name| theme.try_get(name).map(|style: Style| (style.fg, style.bg));
        assert_eq!(
            [
                style(&ermine, scope::UI_BLAME_SELECTED),
                style(&ermine, scope::UI_BLAME_SELECTED_DATE),
                style(&dark, scope::UI_BLAME_SELECTED),
                style(&dark, scope::UI_BLAME_SELECTED_DATE),
            ],
            [
                Some((Some(rgb(0x7fb0ff)), Some(rgb(0x1b2230)))),
                Some((Some(rgb(0x8fd18a)), None)),
                None,
                None,
            ],
            "the selection and its date, and neither under default_dark",
        );
    }

    /// The ermine theme colors the table grid as the Tables boards do. Its
    /// header is bold on the hatch surface, its tags and row numbers are dim,
    /// each cell kind takes its own color, and the cursor fills its row and its
    /// column. default_dark sets the header, the tags, the numbers, the
    /// strings, the keys, the nulls, and the cursor from its own roles and
    /// leaves the other four kinds unset.
    #[test]
    fn the_ermine_theme_colors_the_table_grid() {
        let [ermine, dark] = shipped_themes();
        let fgs = |theme: &Theme| {
            [
                scope::UI_TABLE_HEADER_TYPE,
                scope::UI_TABLE_ROW_NUMBER,
                scope::UI_TABLE_CELL_STRING,
                scope::UI_TABLE_CELL_INT,
                scope::UI_TABLE_CELL_KEY,
                scope::UI_TABLE_CELL_NUMBER,
                scope::UI_TABLE_CELL_DATE,
                scope::UI_TABLE_CELL_NULL,
                scope::UI_TABLE_CELL_MIXED,
            ]
            .map(|name| theme.try_get(name).and_then(|style| style.fg))
        };
        let cursors = |theme: &Theme| {
            [scope::UI_TABLE_ROW_CURSOR, scope::UI_TABLE_COLUMN_CURSOR]
                .map(|name| theme.try_get(name).and_then(|style| style.bg))
        };
        let header = |theme: &Theme| {
            theme
                .try_get(scope::UI_TABLE_HEADER)
                .map(|style: Style| (style.fg, style.bg, style.add_modifier))
        };

        assert_eq!(
            (
                (header(&ermine), fgs(&ermine), cursors(&ermine)),
                (header(&dark), fgs(&dark), cursors(&dark)),
            ),
            (
                (
                    Some((Some(rgb(0xdfe2e8)), Some(rgb(0x1b1d22)), Modifier::BOLD)),
                    [
                        Some(rgb(0x5b616d)),
                        Some(rgb(0x5b616d)),
                        Some(rgb(0xa3a9b5)),
                        Some(rgb(0xf2a869)),
                        Some(rgb(0x838a98)),
                        Some(rgb(0xdfe2e8)),
                        Some(rgb(0x8fd18a)),
                        Some(rgb(0x838a98)),
                        Some(rgb(0xe8bd6a)),
                    ],
                    [Some(rgb(0x1c1f25)), Some(rgb(0x23324a))],
                ),
                (
                    Some((Some(rgb(0xfafafa)), Some(rgb(0x333842)), Modifier::BOLD)),
                    [
                        Some(rgb(0xabb2bf)),
                        Some(rgb(0xabb2bf)),
                        Some(rgb(0x636d83)),
                        None,
                        Some(rgb(0x636d83)),
                        None,
                        None,
                        Some(rgb(0xabb2bf)),
                        None,
                    ],
                    [Some(rgb(0x333842)), Some(rgb(0x3e4452))],
                ),
            ),
        );
    }

    /// The ermine theme draws a raw table's ring and label in the read-only
    /// frame's two colors, and default_dark leaves both unset, so it draws
    /// neither.
    #[test]
    fn the_ermine_theme_colors_the_raw_table_frame() {
        let [ermine, dark] = shipped_themes();
        let fg = |name| ermine.try_get(name).and_then(|style| style.fg);
        assert_eq!(
            (
                fg(scope::UI_TABLE_FRAME_RAW),
                fg(scope::UI_TABLE_FRAME_RAW_LABEL),
                dark.try_get(scope::UI_TABLE_FRAME_RAW),
                dark.try_get(scope::UI_TABLE_FRAME_RAW_LABEL),
            ),
            (Some(rgb(0x8a7650)), Some(rgb(0xc9b383)), None, None),
        );
    }

    /// The ermine theme draws a query result's ring in a muted violet and its
    /// label in the theme's magenta, and default_dark leaves both unset, so it
    /// draws neither.
    #[test]
    fn the_ermine_theme_colors_the_query_table_frame() {
        let [ermine, dark] = shipped_themes();
        let fg = |name| ermine.try_get(name).and_then(|style| style.fg);
        assert_eq!(
            (
                fg(scope::UI_TABLE_FRAME_QUERY),
                fg(scope::UI_TABLE_FRAME_QUERY_LABEL),
                dark.try_get(scope::UI_TABLE_FRAME_QUERY),
                dark.try_get(scope::UI_TABLE_FRAME_QUERY_LABEL),
            ),
            (Some(rgb(0x5d4f73)), Some(rgb(0xc59af0)), None, None),
        );
    }

    /// The ermine theme draws a relation's ring in a dark teal and its label
    /// in the theme's cyan, and default_dark leaves both unset, so it draws
    /// neither.
    #[test]
    fn the_ermine_theme_colors_the_duck_table_frame() {
        let [ermine, dark] = shipped_themes();
        let fg = |name| ermine.try_get(name).and_then(|style| style.fg);
        assert_eq!(
            (
                fg(scope::UI_TABLE_FRAME_DUCK),
                fg(scope::UI_TABLE_FRAME_DUCK_LABEL),
                dark.try_get(scope::UI_TABLE_FRAME_DUCK),
                dark.try_get(scope::UI_TABLE_FRAME_DUCK_LABEL),
            ),
            (Some(rgb(0x2f5a61)), Some(rgb(0x6cc7d6)), None, None),
        );
    }

    /// The ermine theme fills an open row's detail block in its hatch and draws
    /// the block's accent in its cyan, and default_dark lays the block on its
    /// subtle surface with its accent.
    #[test]
    fn the_ermine_theme_colors_the_table_detail_block() {
        let colors = shipped_themes().map(|theme| {
            theme
                .try_get(scope::UI_TABLE_DETAIL)
                .map(|style| (style.fg, style.bg))
        });

        assert_eq!(
            colors,
            [
                Some((Some(rgb(0x6cc7d6)), Some(rgb(0x1b1d22)))),
                Some((Some(rgb(0x56b6c2)), Some(rgb(0x333842)))),
            ],
        );
    }

    /// The ermine theme draws a tree's keys blue and its notes yellow, and its
    /// view chips white on the strong surface and dim on the hover one.
    /// default_dark draws keys in its accent, leaves notes unset, and lays both
    /// chips on its subtle surface.
    #[test]
    fn the_shipped_themes_color_the_tree_and_its_view_chips() {
        let read = |theme: &Theme| {
            [
                scope::UI_TABLE_TREE_KEY,
                scope::UI_TABLE_TREE_NOTE,
                scope::UI_TABLE_VIEW_ON,
                scope::UI_TABLE_VIEW_OFF,
            ]
            .map(|name| theme.try_get(name).map(|style| (style.fg, style.bg)))
        };
        let colors = |fg: u32, bg: Option<u32>| Some((Some(rgb(fg)), bg.map(rgb)));

        assert_eq!(
            shipped_themes().map(|theme| read(&theme)),
            [
                [
                    colors(0x7fb0ff, None),
                    colors(0xe8bd6a, None),
                    colors(0xdfe2e8, Some(0x3e434e)),
                    colors(0x838a98, Some(0x2c3039)),
                ],
                [
                    colors(0x56b6c2, None),
                    None,
                    colors(0xfafafa, Some(0x333842)),
                    colors(0xabb2bf, Some(0x333842)),
                ],
            ],
        );
    }

    /// The ermine theme rules a flatten table off in a hairline of its own, with
    /// the parent's headers gray, the item's blue, and a string green.
    /// default_dark draws them in its subtle, muted, accent, and success colors.
    #[test]
    fn the_shipped_themes_color_the_flatten_table() {
        let read = |theme: &Theme| {
            [
                scope::UI_TABLE_FLATTEN_RULE,
                scope::UI_TABLE_FLATTEN_PARENT,
                scope::UI_TABLE_FLATTEN_ITEM,
                scope::UI_TABLE_FLATTEN_STRING,
            ]
            .map(|name| theme.try_get(name))
        };
        let colors = |hexes: [u32; 4]| hexes.map(|hex| Some(Style::default().fg(rgb(hex))));

        assert_eq!(
            shipped_themes().map(|theme| read(&theme)),
            [
                colors([0x2a2e36, 0x838a98, 0x7fb0ff, 0x8fd18a]),
                colors([0x333842, 0x636d83, 0x56b6c2, 0x98c379]),
            ],
        );
    }

    /// The ermine theme draws a tree's `doc` chip gray on its overlay, `struct`
    /// magenta, `enum` yellow, and `tuple` and the YAML marks cyan, each on
    /// its tint. default_dark draws every chip in its dim text on its subtle
    /// surface, the four narrower scopes falling back to the tag scope.
    #[test]
    fn the_shipped_themes_color_the_tree_tags() {
        let read = |theme: &Theme| {
            [
                scope::UI_TABLE_TREE_TAG,
                scope::UI_TABLE_TREE_TAG_STRUCT,
                scope::UI_TABLE_TREE_TAG_ENUM,
                scope::UI_TABLE_TREE_TAG_TUPLE,
                scope::UI_TABLE_TREE_TAG_ALIAS,
            ]
            .map(|name| theme.try_get(name).map(|style| (style.fg, style.bg)))
        };
        let colors = |fg: u32, bg: u32| Some((Some(rgb(fg)), Some(rgb(bg))));

        assert_eq!(
            shipped_themes().map(|theme| read(&theme)),
            [
                [
                    colors(0xa3a9b5, 0x252830),
                    colors(0xc59af0, 0x2a2236),
                    colors(0xe8bd6a, 0x29251b),
                    colors(0x6cc7d6, 0x1b2a2d),
                    colors(0x6cc7d6, 0x1b2a2d),
                ],
                [colors(0xabb2bf, 0x333842); 5],
            ],
        );
    }

    /// The ermine theme draws a variant's name inside a tree row's value in its
    /// yellow, and default_dark in its warning yellow.
    #[test]
    fn the_shipped_themes_color_a_variant_name() {
        assert_eq!(
            shipped_themes().map(|theme| theme.try_get(scope::UI_TABLE_TREE_VARIANT)),
            [0xe8bd6a, 0xe5c07b].map(|fg| Some(Style::default().fg(rgb(fg)))),
        );
    }

    /// The ermine theme draws a catalog's database name and its foot's keys
    /// cyan, its views magenta, a relation a write made green, and its files
    /// heading in its read-only tan. default_dark draws them in its accent,
    /// special, success, and warning colors.
    #[test]
    fn the_shipped_themes_color_the_catalog_panel() {
        let read = |theme: &Theme| {
            [
                scope::UI_TABLE_CATALOG_DATABASE,
                scope::UI_TABLE_CATALOG_VIEW,
                scope::UI_TABLE_CATALOG_KEY,
                scope::UI_TABLE_CATALOG_CREATED,
                scope::UI_TABLE_CATALOG_FILES,
            ]
            .map(|name| theme.try_get(name).and_then(|style| style.fg))
        };

        assert_eq!(
            shipped_themes().map(|theme| read(&theme)),
            [
                [0x6cc7d6, 0xc59af0, 0x6cc7d6, 0x8fd18a, 0xc9b383].map(|hex| Some(rgb(hex))),
                [0x56b6c2, 0xc678dd, 0x56b6c2, 0x98c379, 0xe5c07b].map(|hex| Some(rgb(hex))),
            ],
        );
    }

    /// The ermine theme lays a table's Query Editor on a surface darker than the
    /// editor's, and default_dark leaves the query on the editor surface.
    #[test]
    fn the_ermine_theme_colors_the_query_surface() {
        let [ermine, dark] = shipped_themes();
        let bg = |theme: &Theme| {
            theme
                .try_get(scope::UI_TABLE_QUERY)
                .and_then(|style| style.bg)
        };
        assert_eq!([bg(&ermine), bg(&dark)], [Some(rgb(0x141619)), None]);
    }

    /// Both shipped themes draw a pixel table's query caret as a block of their
    /// text color over a char in their darkest ground, the board's `#dfe2e8`
    /// block in ermine.
    #[test]
    fn the_shipped_themes_color_the_query_caret() {
        let [ermine, dark] = shipped_themes();
        let caret = |theme: &Theme| {
            let style = theme.get(scope::UI_TABLE_QUERY_CURSOR);
            (style.fg, style.bg)
        };
        assert_eq!(
            [caret(&ermine), caret(&dark)],
            [
                (Some(rgb(0x17191e)), Some(rgb(0xdfe2e8))),
                (Some(rgb(0x282c34)), Some(rgb(0xfafafa))),
            ],
        );
    }

    /// The ermine theme draws a table's chips and Capability Strip in the
    /// boards' colors: amber filters, blue sorts, cyan scopes and lit entries,
    /// purple steps, a green Sink Chip, and struck entries in the disabled gray.
    /// Its row count reads in its gray between rules in its hairline color.
    /// default_dark draws every chip and lit entry in its dim text on its
    /// subtle surface, and its count in its muted text between rules in its
    /// subtle color.
    #[test]
    fn the_ermine_theme_colors_the_chip_strip() {
        let [ermine, dark] = shipped_themes();
        let styles = |theme: &Theme| {
            [
                scope::UI_TABLE_CHIP_FILTER,
                scope::UI_TABLE_CHIP_SORT,
                scope::UI_TABLE_CHIP_SCOPE,
                scope::UI_TABLE_CHIP_STEP,
                scope::UI_TABLE_CHIP_SET,
                scope::UI_TABLE_CHIP_SINK,
                scope::UI_TABLE_CHIP_CLOSE,
                scope::UI_TABLE_CAPABILITY_ON,
                scope::UI_TABLE_CAPABILITY_OFF,
                scope::UI_TABLE_STRIP_RULE,
                scope::UI_TABLE_COUNT,
            ]
            .map(|name| {
                theme
                    .try_get(name)
                    .map(|style: Style| (style.fg, style.bg, style.add_modifier))
            })
        };
        let none = Modifier::empty();
        let (dim, subtle) = (Some(rgb(0xabb2bf)), Some(rgb(0x333842)));

        assert_eq!(
            [styles(&ermine), styles(&dark)],
            [
                [
                    Some((Some(rgb(0xe8bd6a)), Some(rgb(0x29251b)), none)),
                    Some((Some(rgb(0x7fb0ff)), Some(rgb(0x1d2433)), none)),
                    Some((Some(rgb(0x6cc7d6)), Some(rgb(0x1b2a2d)), none)),
                    Some((Some(rgb(0xc59af0)), Some(rgb(0x22202b)), none)),
                    Some((Some(rgb(0x8fd18a)), Some(rgb(0x18241b)), none)),
                    Some((Some(rgb(0x8fd18a)), Some(rgb(0x18241b)), none)),
                    Some((Some(rgb(0x5b616d)), None, none)),
                    Some((Some(rgb(0x6cc7d6)), Some(rgb(0x1b2a2d)), none)),
                    Some((Some(rgb(0x5b616d)), None, Modifier::CROSSED_OUT)),
                    Some((Some(rgb(0x2e323b)), None, none)),
                    Some((Some(rgb(0xa3a9b5)), None, none)),
                ],
                [
                    Some((dim, subtle, none)),
                    Some((dim, subtle, none)),
                    Some((dim, subtle, none)),
                    Some((dim, subtle, none)),
                    Some((dim, subtle, none)),
                    Some((dim, subtle, none)),
                    Some((dim, None, none)),
                    Some((dim, subtle, none)),
                    Some((dim, None, Modifier::CROSSED_OUT)),
                    Some((subtle, None, none)),
                    Some((Some(rgb(0x636d83)), None, none)),
                ],
            ],
        );
    }

    /// The ermine theme draws the Commit Preview's read-only chip in the special
    /// color on its tint, and default_dark leaves the chip's scope unset.
    #[test]
    fn the_ermine_theme_colors_the_preview_chip() {
        let [ermine, dark] = shipped_themes();
        let style = |theme: &Theme| {
            theme
                .try_get(scope::UI_PREVIEW_CHIP)
                .map(|style: Style| (style.fg, style.bg))
        };
        assert_eq!(
            [style(&ermine), style(&dark)],
            [Some((Some(rgb(0xc59af0)), Some(rgb(0x2a2236)))), None],
        );
    }

    /// The ermine theme draws the checkout banner in the warning color on its
    /// tint, and default_dark leaves the banner's scope unset.
    #[test]
    fn the_ermine_theme_colors_the_checkout_banner() {
        let [ermine, dark] = shipped_themes();
        let style = |theme: &Theme| {
            theme
                .try_get(scope::VCS_CHECKOUT_BANNER)
                .map(|style: Style| (style.fg, style.bg))
        };
        assert_eq!(
            [style(&ermine), style(&dark)],
            [Some((Some(rgb(0xe8bd6a)), Some(rgb(0x2e2a1e)))), None],
        );
    }

    /// The ermine theme tints the band behind each git status section head,
    /// and the default theme leaves every band unset.
    #[test]
    fn the_ermine_theme_tints_each_status_band() {
        let bands = |theme: &Theme| {
            scope::VCS_STATUS_BAND.map(|band| theme.try_get(band).and_then(|style| style.bg))
        };
        let [ermine, default] = shipped_themes();

        assert_eq!(
            (bands(&ermine), bands(&default)),
            (
                [0x2a1b1d, 0x18241b, 0x2a1b1d, 0x2a1b1d].map(|hex| Some(rgb(hex))),
                [None; 4],
            ),
        );
    }

    /// The ermine theme colors the chip of each git status section, and the
    /// default theme leaves every chip unset.
    #[test]
    fn the_ermine_theme_colors_the_status_chips() {
        let chips = |theme: &Theme| {
            scope::VCS_STATUS_CHIP
                .map(|chip| theme.try_get(chip).map(|style: Style| (style.fg, style.bg)))
        };
        let [ermine, default] = shipped_themes();
        let chip = |fg, bg| Some((Some(rgb(fg)), Some(rgb(bg))));

        assert_eq!(
            (chips(&ermine), chips(&default)),
            (
                [
                    chip(0xf2777f, 0x2a1b1d),
                    chip(0x8fd18a, 0x18241b),
                    chip(0xf2777f, 0x2a1b1d),
                    chip(0xf2777f, 0x2a1b1d),
                ],
                [None; 4],
            ),
        );
    }

    /// The ermine theme colors the merge view's conflict band and the merge
    /// banner.
    #[test]
    fn the_ermine_theme_colors_the_merge_scopes() {
        let [ermine, _] = shipped_themes();
        let colors = |name| {
            let style = ermine.try_get(name);
            (
                style.and_then(|style| style.fg),
                style.and_then(|style| style.bg),
            )
        };

        assert_eq!(
            (
                colors(scope::VCS_CONFLICT_BAND),
                colors(scope::VCS_MERGE_BANNER),
            ),
            (
                (Some(rgb(0xf2777f)), Some(rgb(0x2a1b1d))),
                (Some(rgb(0xf59aa0)), Some(rgb(0x2a1d21))),
            ),
            "the band and the banner",
        );
    }

    /// The focused status row draws its text in this style over the style's
    /// own fill, so the text reads only while that style sets two different
    /// colors.
    #[test]
    fn the_focused_status_bar_style_sets_two_distinct_colors() {
        for theme in shipped_themes() {
            let style = theme.get(scope::UI_STATUSBAR_FOCUSED);
            let (fg, bg) = (
                style.fg.expect("a foreground"),
                style.bg.expect("a background"),
            );
            assert_ne!(
                fg, bg,
                "{}: the focused row's text should read against its fill",
                theme.name
            );
        }
    }

    /// The editor's selection wash sits under every token it covers, so a
    /// foreground in the wash's own color vanishes into it.
    #[test]
    fn no_shipped_style_paints_text_in_the_selection_wash_color() {
        for theme in shipped_themes() {
            let wash = theme
                .get(scope::UI_SELECTION_EDITOR)
                .bg
                .expect("a selection wash");
            let hidden: Vec<&str> = theme
                .styles
                .iter()
                .filter(|(_, style)| style.fg == Some(wash))
                .map(|(name, _)| name.as_str())
                .collect();
            assert_eq!(
                hidden,
                Vec::<&str>::new(),
                "{}: styles painting in the wash color",
                theme.name
            );
        }
    }

    /// The Status Lane reads git's own status colors, staged green and
    /// unstaged red, which the added and deleted kinds take too. An added,
    /// staged row draws two green bars.
    #[test]
    fn the_state_colors_are_git_s_status_colors() {
        for theme in shipped_themes() {
            let fg = |name: &str| theme.get(name).fg.expect(name);
            assert_eq!(
                [fg(scope::DIFF_STAGED), fg(scope::DIFF_UNSTAGED)],
                [fg(scope::DIFF_ADDED), fg(scope::DIFF_DELETED)],
                "{}: the staged and unstaged colors",
                theme.name
            );
        }
    }
}
