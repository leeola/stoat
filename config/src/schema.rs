//! Declarative schema for the settings [`crate::Settings::apply`] recognizes.
//!
//! [`settings_schema`] lists one [`SettingDef`] per setting path the parser
//! understands, with its value shape, a one-line doc, and its default. It is
//! the single source of truth a settings language server reads to offer path
//! and value completion, flag unknown settings, and show hover text, so those
//! features cannot drift ahead of the code that actually applies the settings.

/// A segment of a setting's dotted path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathSeg {
    /// A fixed segment, e.g. `editor` or `scrolloff`.
    Lit(&'static str),
    /// A user-chosen segment, e.g. the `<language>` in `lsp.server.<language>`.
    /// The string is a placeholder label for display, not a fixed match.
    Wildcard(&'static str),
}

/// The value a setting accepts, driving value completion and validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueShape {
    /// `true` or `false`.
    Bool,
    /// A numeric literal.
    Number,
    /// A quoted string or bareword.
    String,
    /// One of a fixed set of barewords.
    Enum(&'static [&'static str]),
    /// An array of strings, e.g. `["-l"]`.
    StringArray,
}

/// One recognized setting, carrying its path, value shape, a one-line doc, and
/// default.
///
/// Each entry mirrors an arm of [`crate::Settings::apply`].
#[derive(Debug, Clone, Copy)]
pub struct SettingDef {
    pub path: &'static [PathSeg],
    pub shape: ValueShape,
    pub doc: &'static str,
    pub default: &'static str,
}

/// The full settings schema, one entry per setting path
/// [`crate::Settings::apply`] recognizes, in the order it matches them.
pub fn settings_schema() -> &'static [SettingDef] {
    use PathSeg::{Lit, Wildcard};

    &[
        SettingDef {
            path: &[Lit("text_proto_log")],
            shape: ValueShape::Bool,
            doc: "Enable the LSP text-protocol transcript log.",
            default: "false",
        },
        SettingDef {
            path: &[Lit("log"), Lit("level")],
            shape: ValueShape::String,
            doc: "Session log level for the stoat crates: error, warn, info, \
                  debug, or trace, or a full tracing directive string. \
                  STOAT_LOG or RUST_LOG in the environment overrides it.",
            default: "debug",
        },
        SettingDef {
            path: &[Lit("format_on_save")],
            shape: ValueShape::Bool,
            doc: "Run LSP formatting on the focused buffer before each save when \
                  the server supports it.",
            default: "true",
        },
        SettingDef {
            path: &[Lit("search"), Lit("smart_case")],
            shape: ValueShape::Bool,
            doc: "Search case-insensitively for a pattern typed without any \
                  uppercase character, and case-sensitively for one with.",
            default: "true",
        },
        SettingDef {
            path: &[Lit("config"), Lit("auto_reload")],
            shape: ValueShape::Bool,
            doc: "Re-apply a config file as soon as it is saved, rather than \
                  waiting for a restart.",
            default: "true",
        },
        SettingDef {
            path: &[Lit("review"), Lit("precompute")],
            shape: ValueShape::Bool,
            doc: "Whether the diff cache warms in the background so opening review \
                  is near-instant.",
            default: "true",
        },
        SettingDef {
            path: &[Lit("theme")],
            shape: ValueShape::String,
            doc: "Name of the active theme block, resolved against `theme NAME \
                  { ... }` blocks in the config. A theme may extend another with \
                  `theme NAME inherits PARENT { ... }`.",
            default: "built-in",
        },
        SettingDef {
            path: &[Lit("ui"), Lit("mode_badge"), Wildcard("name")],
            shape: ValueShape::String,
            doc: "Per-mode status-line badge label override, keyed by mode name.",
            default: "mode default",
        },
        SettingDef {
            path: &[Lit("ui"), Lit("pin_hides_hints")],
            shape: ValueShape::Bool,
            doc: "Whether a pinned chord hides the key-hints overlay it would \
                  otherwise auto-show. A pinned chord repeats until Escape, so \
                  the box would sit over the text for the whole run. The \
                  key-hints toggle still forces it on.",
            default: "true",
        },
        SettingDef {
            path: &[Lit("mouse"), Lit("capture")],
            shape: ValueShape::Enum(&["auto", "always", "never"]),
            doc: "Mouse-capture policy at terminal startup.",
            default: "auto",
        },
        SettingDef {
            path: &[Lit("mouse"), Lit("repeat_buttons")],
            shape: ValueShape::StringArray,
            doc: "Pointer buttons whose hold repeats the press, from left, middle, \
                  right, back, and forward.",
            default: "[back, forward]",
        },
        SettingDef {
            path: &[Lit("mouse"), Lit("repeat_delay")],
            shape: ValueShape::Number,
            doc: "Milliseconds a listed button is held before its press first \
                  repeats.",
            default: "500",
        },
        SettingDef {
            path: &[Lit("mouse"), Lit("repeat_interval")],
            shape: ValueShape::Number,
            doc: "Milliseconds between the repeats of a held listed button.",
            default: "40",
        },
        SettingDef {
            path: &[Lit("mouse"), Lit("double_click_interval")],
            shape: ValueShape::Number,
            doc: "Milliseconds two presses of the left button may lie apart and \
                  still be a double click.",
            default: "500",
        },
        SettingDef {
            path: &[Lit("editor"), Lit("scrolloff")],
            shape: ValueShape::Number,
            doc: "Rows kept between the primary cursor and the top or bottom edge \
                  when following it.",
            default: "3",
        },
        SettingDef {
            path: &[Lit("editor"), Lit("jump_scrolloff")],
            shape: ValueShape::Number,
            doc: "Rows kept between a diff-hunk jump landing and the viewport \
                  center, biased toward the side the jump came from.",
            default: "0",
        },
        SettingDef {
            path: &[Lit("editor"), Lit("highlight_retention")],
            shape: ValueShape::Number,
            doc: "How many hidden buffers keep their full highlight state before \
                  the least-recently-shown are evicted.",
            default: "64",
        },
        SettingDef {
            path: &[Lit("session"), Lit("retention_days")],
            shape: ValueShape::Number,
            doc: "Days a session file or hook socket survives unused before a \
                  start removes it. 0 turns the sweep off.",
            default: "14",
        },
        SettingDef {
            path: &[Lit("editor"), Lit("line_numbers")],
            shape: ValueShape::Enum(&["off", "absolute", "relative"]),
            doc: "How the editor gutter numbers lines (`false` means off, `true` \
                  means relative).",
            default: "relative",
        },
        SettingDef {
            path: &[Lit("editor"), Lit("minimap")],
            shape: ValueShape::Enum(&["off", "per_pane", "single"]),
            doc: "Minimap strip mode for editor panes under stoatty (off, \
                  per_pane, or single window-right strip). `false` means off, \
                  `true` means single.",
            default: "single",
        },
        SettingDef {
            path: &[Lit("editor"), Lit("minimap"), Lit("thumb_min_rows")],
            shape: ValueShape::Number,
            doc: "Smallest viewport thumb on the minimap strip, in strip rows. \
                  The strip summarizes up to viewport lines / thumb_min_rows \
                  lines per row, so a lower value fits more of the file at a \
                  smaller thumb.",
            default: "2",
        },
        SettingDef {
            path: &[Lit("editor"), Lit("wrap")],
            shape: ValueShape::Enum(&["none", "editor_width", "bounded"]),
            doc: "How editor panes soft-wrap long lines (none, editor_width, or \
                  bounded at editor.wrap_column). `false` means none, `true` \
                  means editor_width.",
            default: "editor_width",
        },
        SettingDef {
            path: &[Lit("editor"), Lit("auto_pairs")],
            shape: ValueShape::Bool,
            doc: "Write the closing half when a bracket or quote is typed in \
                  insert mode, and step over a closer already there.",
            default: "true",
        },
        SettingDef {
            path: &[Lit("editor"), Lit("emoji_expansion")],
            shape: ValueShape::Bool,
            doc: "Swap a typed :name: shortcode for the emoji it names as the \
                  closing colon lands.",
            default: "true",
        },
        SettingDef {
            path: &[Lit("editor"), Lit("wrap_column")],
            shape: ValueShape::Number,
            doc: "Column that bounded wrap mode wraps at, clamped to the pane \
                  text width.",
            default: "80",
        },
        SettingDef {
            path: &[Lit("ui"), Lit("tab_bar")],
            shape: ValueShape::Enum(&["auto", "always", "never"]),
            doc: "When the tab bar occupies the top row. `auto` shows it only \
                  while a workspace holds a second tab or a Job, or while more \
                  than one window is open.",
            default: "auto",
        },
        SettingDef {
            path: &[Lit("ui"), Lit("inactive_dim")],
            shape: ValueShape::Number,
            doc: "Fraction an unfocused pane's colors blend toward the background \
                  (0 disables). The text under a hosted query that does not \
                  parse fades as far.",
            default: "0.25",
        },
        SettingDef {
            path: &[Lit("ui"), Lit("modal_dim")],
            shape: ValueShape::Number,
            doc: "Fraction every pane's colors blend toward the background while \
                  a modal paints its own box over them (0 disables).",
            default: "0",
        },
        SettingDef {
            path: &[Lit("ui"), Lit("modal_scrim")],
            shape: ValueShape::Number,
            doc: "Alpha of the overlay a boxed modal lays over the window behind \
                  it in the theme's ui.modal.scrim color, in place of \
                  ui.modal_dim under a stoatty that draws it (0 keeps the fade).",
            default: "0",
        },
        SettingDef {
            path: &[Lit("ui"), Lit("inactive_dim_follows_focus")],
            shape: ValueShape::Bool,
            doc: "Whether the unfocused-pane fade paints only while the terminal \
                  window has OS focus. With the window in the background every \
                  pane paints unfaded, so the fade marks the focused pane only \
                  while a keystroke can reach it.",
            default: "true",
        },
        SettingDef {
            path: &[Lit("ui"), Lit("relative_numbers_follow_focus")],
            shape: ValueShape::Bool,
            doc: "Whether relative line numbers paint as absolute while the \
                  terminal window has no OS focus. Relative numbers count from a \
                  cursor that no keystroke reaches while the window is in the \
                  background, so they come back with the focus.",
            default: "true",
        },
        SettingDef {
            path: &[Lit("terminal"), Lit("shell")],
            shape: ValueShape::String,
            doc: "Program a terminal pane spawns as its subshell.",
            default: "$SHELL",
        },
        SettingDef {
            path: &[Lit("terminal"), Lit("args")],
            shape: ValueShape::StringArray,
            doc: "Arguments passed to the terminal pane's subshell.",
            default: "none",
        },
        SettingDef {
            path: &[Lit("run"), Lit("full_terminal")],
            shape: ValueShape::StringArray,
            doc: "Programs that need a full terminal. A line that starts with one of them \
                  runs in a terminal tab of its own.",
            default: "[vi, vim, nvim, nano, emacs, top, htop, btop, less, more, man, watch, \
                      tig, lazygit, tmux, screen, ssh]",
        },
        SettingDef {
            path: &[Lit("ssh"), Lit("program")],
            shape: ValueShape::String,
            doc: "Path to the stoat binary that :ssh and :mosh run on the remote host.",
            default: "stoat",
        },
        SettingDef {
            path: &[Lit("mosh"), Lit("server")],
            shape: ValueShape::String,
            doc: "mosh-server binary on the remote host, passed to mosh as --server.",
            default: "mosh-server",
        },
        SettingDef {
            path: &[Lit("lsp"), Lit("server"), Wildcard("language")],
            shape: ValueShape::StringArray,
            doc: "Per-language language-server command override, an argv keyed by \
                  language name.",
            default: "built-in",
        },
        SettingDef {
            path: &[Lit("lsp"), Lit("servers"), Wildcard("language")],
            shape: ValueShape::StringArray,
            doc: "Ordered list of language-server names for a language, in routing \
                  priority order.",
            default: "built-in",
        },
        SettingDef {
            path: &[Lit("lsp"), Lit("globals")],
            shape: ValueShape::StringArray,
            doc: "Language servers that serve every buffer whatever its language, \
                  in routing priority order. An empty list disables them.",
            default: "built-in",
        },
        SettingDef {
            path: &[Lit("lsp"), Lit("command"), Wildcard("name")],
            shape: ValueShape::StringArray,
            doc: "Argv for a named language server referenced by an lsp.servers list.",
            default: "resolved from built-ins by name",
        },
        SettingDef {
            path: &[Lit("lsp"), Lit("only"), Wildcard("name")],
            shape: ValueShape::StringArray,
            doc: "Feature allowlist for a named server, kebab-case feature names.",
            default: "all features",
        },
        SettingDef {
            path: &[Lit("lsp"), Lit("except"), Wildcard("name")],
            shape: ValueShape::StringArray,
            doc: "Feature denylist for a named server, kebab-case feature names.",
            default: "none",
        },
        SettingDef {
            path: &[Lit("finder"), Lit("scope"), Wildcard("name")],
            shape: ValueShape::StringArray,
            doc: "Named finder scope, a list of workspace-relative globs.",
            default: "none",
        },
        SettingDef {
            path: &[Lit("finder"), Lit("default_scope")],
            shape: ValueShape::String,
            doc: "Name of the finder scope a fresh workspace opens in.",
            default: "all",
        },
        SettingDef {
            path: &[Lit("data_view"), Lit("open"), Wildcard("ext")],
            shape: ValueShape::Enum(&["data", "text"]),
            doc: "How files of one data extension open, `data` for Data View or \
                  `text` for their text. The key is the extension inside one \
                  `.gz`, so `csv` covers `sales.csv.gz`.",
            default: "data",
        },
        SettingDef {
            path: &[Lit("direnv"), Lit("load")],
            shape: ValueShape::Bool,
            doc: "Whether workspaces load their direnv environment automatically.",
            default: "true",
        },
        SettingDef {
            path: &[Lit("direnv"), Lit("reload_on_cd")],
            shape: ValueShape::Bool,
            doc: "Whether changing the working directory reloads the workspace's \
                  direnv environment.",
            default: "true",
        },
        SettingDef {
            path: &[Lit("direnv"), Lit("unset_on_exit")],
            shape: ValueShape::Bool,
            doc: "Whether a direnv diff that only reverts the inherited environment \
                  is applied.",
            default: "false",
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Settings, parse};

    /// A concrete dotted path for a def, filling wildcards with a placeholder.
    fn fill_path(path: &[PathSeg]) -> String {
        path.iter()
            .map(|seg| match seg {
                PathSeg::Lit(segment) => *segment,
                PathSeg::Wildcard(_) => "sample",
            })
            .collect::<Vec<_>>()
            .join(".")
    }

    /// A stcfg value literal that `apply` accepts for `shape`.
    fn sample_value(shape: ValueShape) -> String {
        match shape {
            ValueShape::Bool => "true".to_string(),
            ValueShape::Number => "1".to_string(),
            ValueShape::String => "\"x\"".to_string(),
            ValueShape::Enum(values) => values[0].to_string(),
            ValueShape::StringArray => "[\"x\"]".to_string(),
        }
    }

    #[test]
    fn every_schema_def_is_recognized_by_apply() {
        for def in settings_schema() {
            let key = fill_path(def.path);
            let value = sample_value(def.shape);
            let source = format!("on init {{ {key} = {value}; }}");

            let (config, errors) = parse(&source);
            assert!(errors.is_empty(), "`{source}` failed to parse: {errors:?}");
            let config = config.expect("parsed config");

            assert_ne!(
                Settings::from_config(&config),
                Settings::default(),
                "schema path `{key}` = `{value}` is not recognized by Settings::apply",
            );
        }
    }
}
