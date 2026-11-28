//! The payloads of the language-server requests `Stoat` holds in flight, and
//! the code action picker and rename prompt they open.
//!
//! Each is plain data that a spawned request hands back to its pump, or that a
//! pump installs for render to paint.

use crate::{
    buffer::BufferId, display_map::InlayKind, host::OffsetEncoding, input_view::InputView,
    lsp::stamp::DocumentStamp,
};
use lsp_types::{Position, SymbolKind, TextEdit, Uri, WorkspaceEdit};
use std::path::PathBuf;

/// One resolved inlay hint ready to splice into the display map. It bundles a
/// byte offset in the request-time buffer with the rendered text and the kind.
pub(crate) type InlayHintItem = (usize, String, InlayKind);

/// A completed inlay-hint request's payload. It carries the buffer the request
/// targeted and the hints resolved for its viewport.
pub(crate) type InlayHintResponse = (BufferId, Vec<InlayHintItem>);

/// One actionable entry in [`CodeActionPicker`]. Variants reflect
/// how the entry's effect is obtained: applied from a directly
/// supplied [`WorkspaceEdit`] (with an optional chained command),
/// resolved via a follow-up `codeAction/resolve` call, or dispatched
/// as a `workspace/executeCommand`.
#[derive(Debug, Clone)]
pub enum CodeActionEntry {
    Direct {
        title: String,
        edit: Box<WorkspaceEdit>,
        command: Option<lsp_types::Command>,
        server: String,
    },
    NeedsResolve {
        title: String,
        action: Box<lsp_types::CodeAction>,
        server: String,
    },
    Command {
        title: String,
        command: lsp_types::Command,
        server: String,
    },
}

impl CodeActionEntry {
    pub fn title(&self) -> &str {
        match self {
            Self::Direct { title, .. }
            | Self::NeedsResolve { title, .. }
            | Self::Command { title, .. } => title,
        }
    }
}

/// Cursor-anchored code action picker. Painted as a numbered popup
/// over a 9-row viewport that follows [`Self::selected_idx`]; the
/// user navigates with `j`/`k`, picks the selected entry with Enter,
/// picks visible entries 1..=9 with the corresponding digit keys,
/// and dismisses with Escape or any other action.
#[derive(Debug, Clone)]
pub struct CodeActionPicker {
    pub entries: Vec<CodeActionEntry>,
    pub(crate) anchor_offset: usize,
    pub selected_idx: usize,
    /// The routed server that produced these actions, so resolve and execute
    /// route back to it rather than the sole host.
    pub(crate) server: String,
    /// The buffer version the server measured these actions against. A
    /// `Direct` entry carries its edit already, so it applies only while the
    /// buffer still holds this version.
    pub(crate) requested_at: Option<DocumentStamp>,
}

/// Resolved prepare-rename payload carried from the spawned task to
/// [`pump_lsp_prepare_rename`]. Captures both the symbol byte range
/// (so submit can build a `RenameParams` with the right position) and
/// the placeholder text seeded into the input modal.
///
/// [`pump_lsp_prepare_rename`]: crate::action_handlers::lsp::pump_lsp_prepare_rename
#[derive(Debug, Clone)]
pub struct RenamePrep {
    pub(crate) source_uri: Uri,
    pub(crate) symbol_position: Position,
    pub(crate) placeholder: String,
    /// The routed server that answered prepare, carried so submit targets the
    /// same one. `buffer_id` is its fallback route when the name no longer
    /// resolves at submit time.
    pub(crate) server: Option<String>,
    pub(crate) buffer_id: BufferId,
}

/// Open input-modal state for the rename flow. Carries the
/// [`InputView`] so render can paint the
/// embedded editor and submit can read the typed name; carries
/// the symbol's URI and request position so submit can build the
/// `RenameParams` without touching the editor again.
#[derive(Debug)]
pub struct RenameInputState {
    pub input: InputView,
    pub source_uri: Uri,
    pub symbol_position: Position,
    pub anchor_offset: usize,
    /// The server that answered prepare, resolved again at submit so both halves
    /// of the rename hit the same one. `buffer_id` is the fallback route.
    pub server: Option<String>,
    pub buffer_id: BufferId,
}

/// One workspace-symbol result from a `workspace/symbol` fan-out.
///
/// `title` is the symbol name, `path` the absolute filesystem path to open, and
/// `position` the LSP position in the target file. `encoding` is the offset
/// encoding of the server that produced this entry, so a fan-out across servers
/// that negotiated different encodings still resolves each position on accept.
/// The pump converts these into [`SymbolFinderEntry`] with a
/// [`SymbolTarget::Workspace`] target.
///
/// [`SymbolFinderEntry`]: crate::symbol_finder::SymbolFinderEntry
/// [`SymbolTarget::Workspace`]: crate::symbol_finder::SymbolTarget::Workspace
#[derive(Debug, Clone)]
pub struct WorkspaceSymbolEntry {
    pub(crate) title: String,
    pub(crate) kind: Option<SymbolKind>,
    pub(crate) path: PathBuf,
    pub(crate) position: Position,
    pub(crate) encoding: OffsetEncoding,
}

/// Format response carried from the spawned task to
/// [`pump_lsp_format`]. Pairs the target document URI with the
/// returned text edits so the pump can build a single-document
/// [`WorkspaceEdit`].
///
/// [`pump_lsp_format`]: crate::action_handlers::lsp::pump_lsp_format
#[derive(Debug, Clone)]
pub(crate) struct FormatResponse {
    pub(crate) uri: Uri,
    pub(crate) edits: Vec<TextEdit>,
}
