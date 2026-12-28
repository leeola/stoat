use crate::{app::Stoat, editor_state::EditorState};

pub mod document_highlight;
pub mod drain;
pub mod edit_apply;
pub(crate) mod emoji;
pub mod folding;
pub mod hosts;
pub mod hover;
pub mod kit;
pub(crate) mod line_index;
pub mod pending;
pub mod progress;
pub mod pull_diagnostics;
pub mod registry;
pub mod requests;
pub mod retry;
pub mod semantic_tokens;
pub(crate) mod servers;
pub mod session;
pub mod signature_help;
pub mod stamp;
pub mod status_servers;
pub mod stcfg;
pub mod sync;
pub mod util;
pub mod watched_files;

/// The kind of symbol an LSP semantic token names, retained past highlight
/// decoding so cursor-aware features can tell a trait from a function.
///
/// Decoding collapses server token types to tree-sitter highlight scopes
/// (trait, struct, and enum all become `type`), which loses the distinction
/// callers such as the `space l` which-key filter need. This preserves it in a
/// coarser bucketing than the raw legend but finer than the highlight scope.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum LspSymbolKind {
    Trait,
    Type,
    Function,
    Value,
    Symbol,
}

impl LspSymbolKind {
    /// The lowercase name a `token == <kind>` keymap predicate matches on.
    pub(crate) fn config_name(self) -> &'static str {
        match self {
            Self::Trait => "trait",
            Self::Type => "type",
            Self::Function => "function",
            Self::Value => "value",
            Self::Symbol => "symbol",
        }
    }
}

/// The current buffer-snapshot version of `editor`.
///
/// Lets a trigger check its `(buffer_id, version)` dedupe key without the rope
/// clone its request builder does.
pub(crate) fn buffer_version(editor: &mut EditorState) -> u64 {
    editor.display_map.buffer_snapshot().version()
}

/// The label for the highest-priority explicit LSP request in flight, or
/// `None` when none is pending, driving the status bar's ` lsp: ...  `
/// segment so a slow server does not make the keypress look dead.
///
/// Background-debounced requests (inlay hints, signature help, document
/// highlight, diagnostics, semantic tokens, folding) are deliberately
/// excluded because they fire on every edit and scroll and would flash the
/// segment constantly.
pub fn lsp_pending_label(stoat: &Stoat) -> Option<&'static str> {
    if let Some(label) = stoat.pending_lsp_jump.label() {
        return Some(label);
    }

    [
        ("hover", stoat.pending_hover_request.is_pending()),
        (
            "code actions",
            stoat.pending_code_action_request.is_pending(),
        ),
        (
            "code action",
            stoat.pending_code_action_resolve.is_pending(),
        ),
        (
            "rename",
            stoat.pending_prepare_rename.is_pending() || stoat.pending_rename.is_pending(),
        ),
        ("symbols", stoat.pending_symbol_picker_request.is_pending()),
        (
            "workspace symbols",
            stoat.pending_workspace_symbol_request.is_pending(),
        ),
        (
            "format",
            stoat.pending_format_request.is_pending() || !stoat.pending_format_on_save.is_empty(),
        ),
    ]
    .into_iter()
    .find_map(|(label, pending)| pending.then_some(label))
}
