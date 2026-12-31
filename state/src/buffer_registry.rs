use crate::{
    buffer::{BufferHistory, BufferId, SharedBuffer, TextBuffer},
    data_view::{DataFormat, Presentation},
    display_map::{BufferSemanticTokens, HighlightStyleInterner, SemanticTokenSpans},
    lsp::LspSymbolKind,
    workspace::WorkspaceId,
};
use lsp_types::{SemanticToken, TextEdit, Uri};
use serde::{Deserialize, Serialize};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, RwLock, mpsc},
    time::{Instant, SystemTime},
};
use stoat_language::{Language, SyntaxMap, SyntaxState, drop_syntax_in_background};
use stoat_text::{Anchor, LineEnding, Rope};

/// The file name that the result of a query over a data file shows under, whose
/// extension is the format of its text.
pub const RESULT_NAME: &str = "result.json";

/// The id of the first transient buffer, past every id that a session saves.
const FIRST_TRANSIENT_ID: u64 = 1 << 63;

/// Anchored, start-sorted LSP symbol kinds for one buffer, keyed by span. Built
/// from a semantic-tokens response and queried by offset via
/// [`BufferRegistry::lsp_symbol_kind_at`].
pub(crate) type LspSymbolKindIndex = Arc<[(Range<Anchor>, LspSymbolKind)]>;

/// What an LSP semantic-tokens response leaves behind for a buffer.
///
/// The highlight channel those tokens built, and the buffer version the server
/// measured them against. A fresh editor is seeded from the channel, and the
/// trigger reinstalls it in place of re-requesting, both only while `version`
/// still matches the buffer. The trigger requests a set that is `out_of_date`
/// again.
///
/// The channel is retained rather than rebuilt because building one resolves
/// every token end, which is milliseconds on a large file. It carries the
/// anchored spans and the style table they name.
#[derive(Clone)]
pub struct RetainedLspTokens {
    pub version: u64,
    pub channel: BufferSemanticTokens,
    /// Whether the server can have better tokens for the same text, as after
    /// it has loaded the rest of the project.
    ///
    /// Such a set still paints until its successor arrives, because the text it
    /// colors is the text on screen.
    pub out_of_date: bool,
}

/// One entry surfaced by [`BufferRegistry::dirty_buffers`]. `path` is
/// `Some` for file-backed buffers and `None` for scratch buffers.
#[derive(Clone, Debug)]
pub struct DirtyBuffer {
    pub id: BufferId,
    pub path: Option<PathBuf>,
}

/// One entry surfaced by [`BufferRegistry::summaries`], with the state a
/// client listing the open buffers reports.
#[derive(Clone, Debug)]
pub struct BufferSummary {
    pub id: BufferId,
    pub path: Option<PathBuf>,
    pub dirty: bool,
    pub origin: OpenOrigin,
    pub preview: bool,
    pub read_only: bool,
}

/// How aggressively a buffer re-reads its file when the on-disk copy changes.
///
/// [`BufferRegistry::auto_reload_paths`] reports any non-[`Off`](Self::Off)
/// buffer to the auto-reload pump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoReloadMode {
    /// The buffer is not auto-reloaded.
    Off,
    /// Reload on change, carrying a cursor that sits on the last line to the new
    /// end so a tailed log keeps showing its newest content.
    Tail,
    /// Reload on change and jump every editor's cursor to the first point where
    /// the new content diverges from the old, so in-place edits are followed.
    Follow,
}

/// How a buffer came into the registry, which decides whether the buffer
/// picker lists it.
///
/// A navigation that lands on a file registers it as well, so the registry
/// holds every file a jump, a walk, or a follow passed through. The picker
/// lists only the files the reader asked for, plus the ones still on screen or
/// carrying edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenOrigin {
    /// A command named the file, such as an open by path, a launch argument,
    /// `:logs`, the agent-edit review, or a session restore.
    ///
    /// Once set, a later visit does not undo it.
    Named,
    /// A navigation landed on the file, such as a definition jump, a walk, a
    /// mark, or a follow.
    Visited,
}

/// Why a buffer is read-only, which is the reason its text must not write back
/// to its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReadOnly {
    /// The process lacks write access to the file. Each save probes the file
    /// again, so a `chmod` that grants access lifts the tag.
    Permission,
    /// The text is a gzip file's decompressed content, held only in memory, so
    /// it has no file of its own to write back to, and no save writes it.
    Compressed,
    /// The text is a file as it stood at a commit, which the buffer's
    /// [`RevisionSource`] names. The buffer has no path, so no save, reload,
    /// diff, or language server reaches it.
    Revision,
    /// The text is the result of a query over a data file, which the hosted
    /// table writes. The buffer has no path, so no save writes it.
    Derived,
    /// The text is what a query's `into` would write to a file of this format.
    /// The hosted table writes the buffer, which has no path, so no save writes
    /// it.
    Output(DataFormat),
}

impl ReadOnly {
    /// Whether the text is one that a hosted query gives in place of its file's,
    /// its result or what its `into` would write.
    ///
    /// The text stands in the pane of that file. So a command on the pane's file
    /// means the file the query reads, and not this buffer.
    pub fn is_query_text(self) -> bool {
        matches!(self, ReadOnly::Derived | ReadOnly::Output(_))
    }
}

/// The file and the commit whose text a revision buffer holds.
///
/// A revision buffer has no path of its own, since its text is not the file on
/// disk. This names the working file it stands for and the commit it shows. The
/// status row and the tab name them, and a blame reads at the commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionSource {
    /// The working file's path.
    pub path: PathBuf,
    /// The full sha of the commit the text stands at.
    pub sha: String,
}

struct BufferEntry {
    buffer: SharedBuffer,
    path: Option<PathBuf>,
    language: Option<Arc<Language>>,
    syntax: Option<SyntaxState>,
    /// Multi-layer syntax storage. Populated alongside [`Self::syntax`]
    /// so the legacy single-tree highlight path keeps working while
    /// callers migrate to capture merging. The `parse_buffer_step`
    /// pipeline writes to both fields on every reparse.
    syntax_map: Option<SyntaxMap>,
    /// The last parse's tokens as raw byte spans, before they were anchored.
    /// The next parse shifts these through the buffer's edits and compares, to
    /// report which rows its tokens actually changed.
    ///
    /// Kept apart from [`Self::tokens`] because these must stay in the parsed
    /// snapshot's byte coordinates. Anchors would silently follow later edits,
    /// which is exactly the movement the comparison needs to see.
    ///
    /// Eviction and a syntax clear drop these with the tree. A parse that
    /// finds spans walks every capture in the file to compare them, before it
    /// styles the visible rows. Without the tree and the tokens, that compare
    /// reports nothing of use.
    token_spans: Option<SemanticTokenSpans>,
    /// Tree-sitter highlight tokens retained across editor lifetimes. The parse
    /// pipeline stores the same `(tokens, interner)` it installs onto editors,
    /// so a fresh editor built for an already-parsed buffer can be seeded and
    /// paint styled on its first frame instead of waiting for a reparse.
    tokens: Option<BufferSemanticTokens>,
    /// LSP semantic tokens retained across editor lifetimes, keyed by the buffer
    /// version they were computed against. A fresh editor is seeded from them,
    /// and the trigger reinstalls them instead of re-requesting, but only while
    /// the version still matches the buffer.
    lsp_tokens: Option<RetainedLspTokens>,
    /// Anchored symbol kinds from the same LSP semantic-tokens response, kept
    /// separate from [`Self::lsp_tokens`] so cursor-aware features can query the
    /// kind under an offset without the highlight styling. Start-anchor sorted.
    lsp_symbol_kinds: Option<LspSymbolKindIndex>,
    /// The server's own token stream as it last sent it, with the result id it
    /// named it by.
    ///
    /// Kept undecoded beside [`Self::lsp_tokens`] because that is the form a
    /// delta reply patches. A delta says which slice of this stream to replace,
    /// so without the stream there is nothing to apply it to and the next pull
    /// has to ask for the whole file again.
    lsp_token_source: Option<(Option<String>, Arc<[SemanticToken]>)>,
    /// Marks this buffer as a transient preview surface (e.g. the
    /// file finder's preview pane). The parse pipeline pulls these
    /// into its visibility set even when the buffer is not in a
    /// split pane, so syntax highlighting reaches the preview;
    /// callers evict the buffer via [`BufferRegistry::remove`] on
    /// close so registry growth stays bounded.
    preview: bool,
    origin: OpenOrigin,
    /// On-disk modification time recorded when the file was last read
    /// into or written from this buffer. The save path compares it to
    /// the file's current mtime to detect an external edit and refuse
    /// to clobber it. `None` for scratch buffers and for files whose
    /// metadata could not be read.
    disk_mtime: Option<SystemTime>,
    /// The file's byte length on disk as the open or the last reload read it,
    /// which a compressed buffer's status row names beside its text's length.
    /// A save does not refresh it, because only a compressed buffer shows it,
    /// and a compressed buffer never saves.
    disk_len: Option<u64>,
    /// Why the buffer must not write back to its file, or `None` for a buffer
    /// that writes back.
    read_only: Option<ReadOnly>,
    /// The file and the commit a revision buffer holds, or `None` for every
    /// other buffer.
    revision: Option<RevisionSource>,
    /// The buffer's auto-reload mode. Any non-[`AutoReloadMode::Off`] value is
    /// reported by [`BufferRegistry::auto_reload_paths`] so the auto-reload pump
    /// re-reads the file as the on-disk mtime advances. Set for the session log
    /// buffer and any buffer that opts in via `:auto-reload`.
    auto_reload: AutoReloadMode,
    /// Monotonic tick of when this buffer was last shown in a pane, from
    /// [`BufferRegistry::mark_shown`]. It orders eviction of hidden buffers'
    /// highlight state, dropping the lowest values first.
    last_shown: u64,
    /// The line terminator the file on disk was found to use. The buffer itself
    /// always holds LF, so this is remembered only to write the file back in the
    /// form it arrived in. Scratch buffers keep the LF default.
    line_ending: LineEnding,
    /// How the reader chose to show a data file's buffer, Data View or Text, or
    /// `None` while no choice was made.
    presentation: Option<Presentation>,
    /// Whether the reader chose to show a JSON or RON file's buffer in View
    /// Format, or `None` while the shape of its text decides.
    ///
    /// The choice describes the text rather than a pane, so every pane over
    /// the buffer shows it the same way, except for a diff view, which shows
    /// the text as written. It lasts the session and is not persisted.
    view_format: Option<bool>,
}

pub struct BufferRegistry {
    buffers: HashMap<BufferId, BufferEntry>,
    path_to_id: HashMap<PathBuf, BufferId>,
    next_id: u64,
    /// The id of the next transient buffer, which [`is_transient`] tells from
    /// the others.
    next_transient_id: u64,
    /// Monotonic counter stamped onto [`BufferEntry::last_shown`] by
    /// [`Self::mark_shown`] to order highlight eviction by recency.
    shown_counter: u64,
    /// See [`Self::paths_epoch`].
    paths_epoch: u64,
}

impl BufferRegistry {
    pub(crate) fn new() -> Self {
        Self {
            buffers: HashMap::new(),
            path_to_id: HashMap::new(),
            next_id: 1,
            next_transient_id: FIRST_TRANSIENT_ID,
            shown_counter: 0,
            paths_epoch: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.buffers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buffers.is_empty()
    }

    /// True when buffer `id` is an empty scratch and the registry holds no file
    /// buffer.
    ///
    /// Any file buffer makes this false, also one that no pane shows. A file
    /// buffer shows that the user opened a file, and a later pane close does
    /// not undo that. [`crate::workspace::Workspace::is_fresh`] reads this to
    /// decide whether a workspace needs a saved session.
    ///
    /// A lone newline counts too. [`Self::new_scratch`] seeded one for a time,
    /// so workspaces persisted during that period still read as fresh rather
    /// than being kept forever over a character nobody typed.
    pub fn is_untouched_scratch(&self, id: BufferId) -> bool {
        if !self.path_to_id.is_empty() {
            return false;
        }
        let Some(entry) = self.buffers.get(&id) else {
            return false;
        };
        if entry.path.is_some() {
            return false;
        }
        let guard = entry.buffer.read().expect("buffer poisoned");
        guard.snapshot.is_empty() || guard.snapshot.visible_text.to_string() == "\n"
    }

    /// Whether buffer `id` is a scratch buffer nobody used.
    ///
    /// Such a buffer has no path, is no picker's preview, is not dirty and
    /// holds no text. A lone newline counts as no text, for the reason
    /// [`Self::is_untouched_scratch`] gives.
    ///
    /// The answer is about this one buffer, whatever else the registry holds,
    /// which is where it differs from [`Self::is_untouched_scratch`].
    pub fn is_empty_scratch(&self, id: BufferId) -> bool {
        let Some(entry) = self.buffers.get(&id) else {
            return false;
        };
        if entry.path.is_some() || entry.preview {
            return false;
        }

        let guard = entry.buffer.read().expect("buffer poisoned");
        !guard.dirty
            && (guard.snapshot.is_empty() || guard.snapshot.visible_text.to_string() == "\n")
    }

    fn allocate_id(&mut self) -> BufferId {
        let id = BufferId::new(self.next_id);
        self.next_id += 1;
        id
    }

    /// Allocate a scratch buffer, holding an empty rope and no backing path.
    ///
    /// A surface that fills the buffer with its own content gets what it
    /// inserts and nothing else, the rope carrying no seeded terminator to
    /// prepend to it.
    pub fn new_scratch(&mut self) -> (BufferId, SharedBuffer) {
        let id = self.allocate_id();
        self.insert_scratch(id, false)
    }

    /// Allocate a scratch buffer flagged as a preview surface. The
    /// parse pipeline includes preview buffers in its visibility set
    /// so syntax highlighting reaches a column of the conflict view
    /// (and any future preview surface in a pane). Callers evict the
    /// entry via [`Self::remove`] when the surface closes.
    ///
    /// See also:
    /// - [`Self::new_transient_preview`] for the preview of a picker.
    pub fn new_scratch_preview(&mut self) -> (BufferId, SharedBuffer) {
        let id = self.allocate_id();
        self.insert_scratch(id, true)
    }

    /// Allocate a scratch buffer for an input, which stands outside the pane
    /// tree and drops its text when it closes.
    ///
    /// A session can restore while an input is open, and its buffers come back
    /// under the ids they were saved with. No snapshot takes a transient buffer
    /// in, so none of those ids is the one of the input.
    pub(crate) fn new_transient(&mut self) -> (BufferId, SharedBuffer) {
        let id = self.allocate_transient_id();
        self.insert_scratch(id, false)
    }

    /// [`Self::new_transient`] for the preview of a picker, flagged as a preview
    /// surface as [`Self::new_scratch_preview`] flags its own.
    pub(crate) fn new_transient_preview(&mut self) -> (BufferId, SharedBuffer) {
        let id = self.allocate_transient_id();
        self.insert_scratch(id, true)
    }

    fn allocate_transient_id(&mut self) -> BufferId {
        let id = BufferId::new(self.next_transient_id);
        self.next_transient_id += 1;
        id
    }

    fn insert_scratch(&mut self, id: BufferId, preview: bool) -> (BufferId, SharedBuffer) {
        let buffer = Arc::new(RwLock::new(TextBuffer::new(id)));
        self.buffers.insert(
            id,
            BufferEntry {
                buffer: buffer.clone(),
                path: None,
                language: None,
                syntax: None,
                syntax_map: None,
                token_spans: None,
                tokens: None,
                lsp_tokens: None,
                lsp_token_source: None,
                lsp_symbol_kinds: None,
                preview,
                origin: OpenOrigin::Visited,
                disk_mtime: None,
                disk_len: None,
                read_only: None,
                revision: None,
                auto_reload: AutoReloadMode::Off,
                last_shown: 0,
                line_ending: LineEnding::default(),
                presentation: None,
                view_format: None,
            },
        );
        (id, buffer)
    }

    /// Returns the existing buffer for `path`, or creates one with `text`.
    /// If the buffer already exists, `text` is ignored.
    pub fn open(&mut self, path: &Path, text: &str) -> (BufferId, SharedBuffer) {
        self.register(path, |id| TextBuffer::with_text(id, text))
    }

    /// [`Self::open`] over a rope the caller already built.
    ///
    /// For a load that read and normalized a large file off the run loop. An
    /// existing buffer discards `rope` the way it discards `text`.
    pub(crate) fn open_rope(&mut self, path: &Path, rope: Rope) -> (BufferId, SharedBuffer) {
        self.register(path, |id| TextBuffer::with_rope(id, rope))
    }

    /// Returns the buffer that holds `source`, or creates one with `text`.
    ///
    /// One buffer serves one file at one commit, so a later open of the same
    /// `source` ignores `text`. A new buffer has no path and is read-only as a
    /// [`ReadOnly::Revision`].
    pub(crate) fn open_revision(
        &mut self,
        source: RevisionSource,
        text: &str,
    ) -> (BufferId, SharedBuffer) {
        if let Some((&id, entry)) = self
            .buffers
            .iter()
            .find(|(_, entry)| entry.revision.as_ref() == Some(&source))
        {
            return (id, entry.buffer.clone());
        }

        let id = self.allocate_id();
        let buffer = Arc::new(RwLock::new(TextBuffer::with_text(id, text)));
        self.buffers.insert(
            id,
            BufferEntry {
                buffer: buffer.clone(),
                path: None,
                language: None,
                syntax: None,
                syntax_map: None,
                token_spans: None,
                tokens: None,
                lsp_tokens: None,
                lsp_token_source: None,
                lsp_symbol_kinds: None,
                preview: false,
                origin: OpenOrigin::Visited,
                disk_mtime: None,
                disk_len: None,
                read_only: Some(ReadOnly::Revision),
                revision: Some(source),
                auto_reload: AutoReloadMode::Off,
                last_shown: 0,
                line_ending: LineEnding::default(),
                presentation: None,
                view_format: None,
            },
        );
        (id, buffer)
    }

    /// The existing buffer for `path`, or one `build` makes and this records.
    fn register(
        &mut self,
        path: &Path,
        build: impl FnOnce(BufferId) -> TextBuffer,
    ) -> (BufferId, SharedBuffer) {
        if let Some(&id) = self.path_to_id.get(path) {
            let entry = &self.buffers[&id];
            return (id, entry.buffer.clone());
        }

        let id = self.allocate_id();
        let buffer = Arc::new(RwLock::new(build(id)));
        let path_buf = path.to_path_buf();
        self.path_to_id.insert(path_buf.clone(), id);
        self.paths_epoch += 1;
        self.buffers.insert(
            id,
            BufferEntry {
                buffer: buffer.clone(),
                path: Some(path_buf),
                language: None,
                syntax: None,
                syntax_map: None,
                token_spans: None,
                tokens: None,
                lsp_tokens: None,
                lsp_token_source: None,
                lsp_symbol_kinds: None,
                preview: false,
                origin: OpenOrigin::Visited,
                disk_mtime: None,
                disk_len: None,
                read_only: None,
                revision: None,
                auto_reload: AutoReloadMode::Off,
                last_shown: 0,
                line_ending: LineEnding::default(),
                presentation: None,
                view_format: None,
            },
        );
        (id, buffer)
    }

    pub fn get(&self, id: BufferId) -> Option<SharedBuffer> {
        self.buffers.get(&id).map(|e| e.buffer.clone())
    }

    pub fn id_for_path(&self, path: &Path) -> Option<BufferId> {
        self.path_to_id.get(path).copied()
    }

    /// Drop `id` from the registry. Removes the path-to-id mapping
    /// when the entry was path-bound and returns that path so the
    /// caller can build an LSP URI for `did_close`. Returns `None`
    /// when the buffer was scratch (or unknown).
    pub fn remove(&mut self, id: BufferId) -> Option<PathBuf> {
        let mut entry = self.buffers.remove(&id)?;
        drop_syntax_in_background(entry.syntax.take(), entry.syntax_map.take());
        let path = entry.path?;
        self.path_to_id.remove(&path);
        self.paths_epoch += 1;
        Some(path)
    }

    /// Updates the path of an open buffer in place. No-op when `old` has no
    /// open buffer. Returns `true` if a remapping happened. Used by
    /// `WorkspaceEdit::Rename` so an open buffer for the renamed file
    /// stays addressable by its new path.
    pub(crate) fn rename_path(&mut self, old: &Path, new: &Path) -> bool {
        let Some(id) = self.path_to_id.remove(old) else {
            return false;
        };
        self.path_to_id.insert(new.to_path_buf(), id);
        if let Some(entry) = self.buffers.get_mut(&id) {
            entry.path = Some(new.to_path_buf());
        }
        self.paths_epoch += 1;
        true
    }

    pub fn path_for(&self, id: BufferId) -> Option<&Path> {
        self.buffers.get(&id).and_then(|e| e.path.as_deref())
    }

    /// Record the on-disk mtime baseline the save path checks against to
    /// detect an external edit. No-op for an unknown buffer id.
    pub fn set_disk_mtime(&mut self, id: BufferId, mtime: SystemTime) {
        if let Some(entry) = self.buffers.get_mut(&id) {
            entry.disk_mtime = Some(mtime);
        }
    }

    /// The on-disk mtime recorded at the last open or save, or `None` for a
    /// scratch buffer, an unknown id, or a file whose metadata never read.
    pub fn disk_mtime(&self, id: BufferId) -> Option<SystemTime> {
        self.buffers.get(&id).and_then(|e| e.disk_mtime)
    }

    /// Record the file's byte length on disk as an open or a reload read it.
    /// No-op for an unknown buffer id.
    pub(crate) fn set_disk_len(&mut self, id: BufferId, len: u64) {
        if let Some(entry) = self.buffers.get_mut(&id) {
            entry.disk_len = Some(len);
        }
    }

    /// The file's byte length on disk as the open or the last reload read it,
    /// or `None` for a scratch buffer, an unknown id, a file whose metadata
    /// never read, or a buffer a state file restored without it.
    pub fn disk_len(&self, id: BufferId) -> Option<u64> {
        self.buffers.get(&id).and_then(|e| e.disk_len)
    }

    /// Record why `id` must not write back to its file, or `None` to let it.
    /// No-op for an unknown id.
    pub fn set_read_only(&mut self, id: BufferId, read_only: Option<ReadOnly>) {
        if let Some(entry) = self.buffers.get_mut(&id) {
            entry.read_only = read_only;
        }
    }

    /// Why `id` must not write back to its file, or `None` for a buffer that
    /// writes back and for an unknown id.
    pub fn read_only(&self, id: BufferId) -> Option<ReadOnly> {
        self.buffers.get(&id).and_then(|e| e.read_only)
    }

    /// The path whose extension says the data format of `id`'s text, and whose
    /// file name the text shows under.
    ///
    /// It is the buffer's own path, or [`RESULT_NAME`] for the result of a
    /// query, which has no file. The JSON or NDJSON text that a query's `into`
    /// would write answers `output.json` or `output.ndjson`. Any other buffer
    /// with no path answers `None`, and so does an unknown id.
    ///
    /// The CSV text of an `into` answers `None` too. A pane shows a CSV file as a
    /// table, which reads its rows from a file, so that text shows as plain text.
    ///
    /// A reader of the format or of the shown name calls this. A reader of the
    /// disk calls [`Self::path_for`], since no file stands behind a result.
    pub fn data_name(&self, id: BufferId) -> Option<&Path> {
        let entry = self.buffers.get(&id)?;
        if let Some(path) = &entry.path {
            return Some(path);
        }

        let name = match entry.read_only? {
            ReadOnly::Derived => RESULT_NAME,
            ReadOnly::Output(DataFormat::Json) => "output.json",
            ReadOnly::Output(DataFormat::Ndjson) => "output.ndjson",
            _ => return None,
        };
        Some(Path::new(name))
    }

    /// Record how the reader chose to show `id`, or `None` to forget the
    /// choice. No-op for an unknown id.
    pub fn set_presentation(&mut self, id: BufferId, to: Option<Presentation>) {
        if let Some(entry) = self.buffers.get_mut(&id) {
            entry.presentation = to;
        }
    }

    /// How the reader chose to show `id`, or `None` while no choice was made
    /// and for an unknown id.
    pub fn presentation(&self, id: BufferId) -> Option<Presentation> {
        self.buffers.get(&id).and_then(|e| e.presentation)
    }

    /// Record whether the reader chose to show `id` in View Format, or `None`
    /// to let the shape of its text decide. No-op for an unknown id.
    pub fn set_view_format(&mut self, id: BufferId, choice: Option<bool>) {
        if let Some(entry) = self.buffers.get_mut(&id) {
            entry.view_format = choice;
        }
    }

    /// Whether the reader chose to show `id` in View Format, or `None` while
    /// no choice was made and for an unknown id.
    pub fn view_format(&self, id: BufferId) -> Option<bool> {
        self.buffers.get(&id).and_then(|e| e.view_format)
    }

    /// The file and the commit that `id` holds a revision of, or `None` for a
    /// buffer that is no revision and for an unknown id.
    pub fn revision(&self, id: BufferId) -> Option<&RevisionSource> {
        self.buffers.get(&id)?.revision.as_ref()
    }

    /// Record the line terminator `id`'s file was read with, so a save can write
    /// it back in the same form. No-op for an unknown id.
    pub fn set_line_ending(&mut self, id: BufferId, ending: LineEnding) {
        if let Some(entry) = self.buffers.get_mut(&id) {
            entry.line_ending = ending;
        }
    }

    /// The line terminator `id`'s file uses. A scratch buffer or unknown id
    /// answers [`LineEnding::Lf`], which is what an unread file writes as.
    pub fn line_ending(&self, id: BufferId) -> LineEnding {
        self.buffers
            .get(&id)
            .map(|e| e.line_ending)
            .unwrap_or_default()
    }

    /// Flag `id` to be re-read from disk as its file grows, or clear the flag.
    /// No-op for an unknown id. The auto-reload pump only acts on flagged,
    /// path-bound buffers.
    ///
    /// Called when a buffer opts into file-following, such as the session log
    /// buffer and the `:auto-reload` command.
    pub fn set_auto_reload(&mut self, id: BufferId, mode: AutoReloadMode) {
        if let Some(entry) = self.buffers.get_mut(&id) {
            entry.auto_reload = mode;
        }
    }

    /// The auto-reload mode of `id`, or [`AutoReloadMode::Off`] for an unknown
    /// buffer. Backs the `:auto-reload follow` toggle, which turns follow off
    /// when it is already on.
    pub fn auto_reload_mode(&self, id: BufferId) -> AutoReloadMode {
        self.buffers
            .get(&id)
            .map_or(AutoReloadMode::Off, |e| e.auto_reload)
    }

    /// The `(id, path, mode)` of every non-[`AutoReloadMode::Off`], path-bound
    /// buffer, for the auto-reload pump to poll. Scratch buffers are skipped
    /// since they have no file to re-read.
    pub fn auto_reload_paths(&self) -> Vec<(BufferId, PathBuf, AutoReloadMode)> {
        self.buffers
            .iter()
            .filter(|(_, e)| e.auto_reload != AutoReloadMode::Off)
            .filter_map(|(&id, e)| e.path.as_ref().map(|p| (id, p.clone(), e.auto_reload)))
            .collect()
    }

    /// Whether [`Self::auto_reload_paths`] lists any buffer, answered without
    /// building the list.
    pub(crate) fn has_auto_reload(&self) -> bool {
        self.buffers
            .values()
            .any(|e| e.auto_reload != AutoReloadMode::Off && e.path.is_some())
    }

    /// Returns paths of currently-open path-bound buffers in lexicographic
    /// order. Scratch buffers (with no path) are skipped. The deterministic
    /// ordering matches what the file finder shows for the All scope.
    pub fn open_paths(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self.path_to_id.keys().cloned().collect();
        paths.sort();
        paths
    }

    /// A counter that moves whenever a path-bound buffer opens, closes, or
    /// changes its path.
    ///
    /// A reader keeps the value it saw beside what it derived from
    /// [`Self::open_paths`], and compares, so it lists the paths again only
    /// when the set or a path's buffer changed.
    pub(crate) fn paths_epoch(&self) -> u64 {
        self.paths_epoch
    }

    /// The paths the buffer picker lists, in lexicographic order.
    ///
    /// A path-bound buffer is listed when a command opened it by name, when
    /// `held` names it, or when it carries unsaved edits. A buffer that a
    /// navigation only passed through drops out once no editor holds it.
    pub fn listed_paths(&self, held: &HashSet<BufferId>) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self
            .buffers
            .iter()
            .filter(|(id, entry)| {
                entry.origin == OpenOrigin::Named
                    || held.contains(id)
                    || entry.buffer.read().expect("buffer poisoned").dirty
            })
            .filter_map(|(_, entry)| entry.path.clone())
            .collect();
        paths.sort();
        paths
    }

    /// Every buffer whose `dirty` flag is set: path-bound first sorted by
    /// path, scratch buffers after sorted by id. Used by `QuitAll` to drive
    /// the unsaved-buffers confirmation modal.
    pub fn dirty_buffers(&self) -> Vec<DirtyBuffer> {
        let mut out: Vec<DirtyBuffer> = self
            .buffers
            .iter()
            .filter(|(_, entry)| entry.buffer.read().expect("buffer poisoned").dirty)
            .map(|(id, entry)| DirtyBuffer {
                id: *id,
                path: entry.path.clone(),
            })
            .collect();
        out.sort_by(|a, b| by_path_then_id((&a.path, a.id), (&b.path, b.id)));
        out
    }

    /// Every buffer over a file at or below `path` that holds at most one byte.
    ///
    /// A buffer over a missing file is one of these, since its text is a lone
    /// newline.
    pub(crate) fn blank_below(&self, path: &Path) -> impl Iterator<Item = BufferId> {
        self.buffers
            .iter()
            .filter(move |(_, entry)| {
                entry.buffer.read().expect("buffer poisoned").rope().len() < 2
                    && entry
                        .path
                        .as_ref()
                        .is_some_and(|held| held.starts_with(path))
            })
            .map(|(&id, _)| id)
    }

    /// Every buffer in the registry, path-bound ones first by path and scratch
    /// buffers after by id.
    ///
    /// [`Self::dirty_buffers`] uses the same order. Unlike the buffer picker's
    /// list, this keeps the buffers a navigation only passed through, since
    /// they still hold state.
    pub fn summaries(&self) -> Vec<BufferSummary> {
        let mut out: Vec<BufferSummary> = self
            .buffers
            .iter()
            .map(|(id, entry)| BufferSummary {
                id: *id,
                path: entry.path.clone(),
                dirty: entry.buffer.read().expect("buffer poisoned").dirty,
                origin: entry.origin,
                preview: entry.preview,
                read_only: entry.read_only.is_some(),
            })
            .collect();
        out.sort_by(|a, b| by_path_then_id((&a.path, a.id), (&b.path, b.id)));
        out
    }

    pub fn language_for(&self, id: BufferId) -> Option<Arc<Language>> {
        self.buffers.get(&id)?.language.clone()
    }

    pub fn set_language(&mut self, id: BufferId, lang: Arc<Language>) {
        if let Some(entry) = self.buffers.get_mut(&id) {
            entry.language = Some(lang);
            drop_syntax_in_background(entry.syntax.take(), entry.syntax_map.take());
            entry.token_spans = None;
            entry.tokens = None;
            entry.lsp_tokens = None;
            entry.lsp_token_source = None;
            entry.lsp_symbol_kinds = None;
        }
    }

    /// Drop the language of `id` with its syntax, so the text paints plain.
    ///
    /// A buffer that swaps in text of no known language takes this, or the next
    /// parse reads the new text in the language of the old.
    pub(crate) fn clear_language(&mut self, id: BufferId) {
        if let Some(entry) = self.buffers.get_mut(&id) {
            entry.language = None;
        }
        self.clear_syntax(id);
    }

    /// Whether `id` is flagged as a preview surface.
    ///
    /// A preview buffer has no editor of its own, so a sweep that drops what no
    /// editor holds has to ask before taking one.
    pub(crate) fn is_preview(&self, id: BufferId) -> bool {
        self.buffers.get(&id).is_some_and(|entry| entry.preview)
    }

    /// All buffer ids flagged as preview surfaces. The parse pipeline
    /// pulls these into its visibility set so syntax highlighting
    /// reaches transient preview panes (currently only the file
    /// finder).
    pub fn preview_buffer_ids(&self) -> Vec<BufferId> {
        self.buffers
            .iter()
            .filter_map(|(id, entry)| entry.preview.then_some(*id))
            .collect()
    }

    /// Path-bearing buffers with no language assigned yet.
    ///
    /// Session restore rebuilds every buffer with `language: None`
    /// because the language is regenerable and deliberately not
    /// persisted. Restored file buffers therefore need their language
    /// re-detected from the path before the parse pipeline will
    /// highlight them, since it skips any buffer whose language is
    /// `None`. A revision buffer answers its source's path, whose language its
    /// text takes. Scratch buffers, lacking both, are excluded.
    pub(crate) fn buffers_needing_language(&self) -> Vec<(BufferId, PathBuf)> {
        self.buffers
            .iter()
            .filter(|(_, entry)| entry.language.is_none())
            .filter_map(|(id, entry)| {
                let path = entry
                    .path
                    .as_ref()
                    .or(entry.revision.as_ref().map(|source| &source.path))?;
                Some((*id, path.clone()))
            })
            .collect()
    }

    /// Drop any cached syntax / syntax_map for `id`. Used by callers
    /// that swap a preview buffer's content -- the new content's
    /// syntax must be parsed from scratch, not merged into stale
    /// state.
    pub fn clear_syntax(&mut self, id: BufferId) {
        if let Some(entry) = self.buffers.get_mut(&id) {
            drop_syntax_in_background(entry.syntax.take(), entry.syntax_map.take());
            entry.token_spans = None;
            entry.tokens = None;
            entry.lsp_tokens = None;
            entry.lsp_token_source = None;
            entry.lsp_symbol_kinds = None;
        }
    }

    pub fn syntax_version(&self, id: BufferId) -> Option<u64> {
        self.buffers.get(&id)?.syntax.as_ref().map(|s| s.version)
    }

    /// The buffer version the retained LSP semantic tokens were computed against,
    /// or `None` while no response has been applied to `id`.
    ///
    /// This is a buffer version, not a response counter, so it does not advance
    /// when a re-request returns tokens for unchanged content. Callers watching
    /// for tokens arriving must treat `None` and `Some(0)` as different states --
    /// a freshly opened buffer sits at version 0, so the first response for it
    /// stores 0.
    pub fn lsp_token_version(&self, id: BufferId) -> Option<u64> {
        self.buffers
            .get(&id)?
            .lsp_tokens
            .as_ref()
            .map(|retained| retained.version)
    }

    /// Borrow the stored [`SyntaxState`] (tree plus the rope it parsed) for `id`,
    /// if the parse pipeline has produced one. Used by auto-indent to read the
    /// syntax tree.
    pub(crate) fn syntax(&self, id: BufferId) -> Option<&SyntaxState> {
        self.buffers.get(&id)?.syntax.as_ref()
    }

    /// Replace the tree and the multi-layer [`SyntaxMap`] that one parse built
    /// for `id`.
    ///
    /// Called by `parse_buffer_step` after each successful reparse so the
    /// capture-merging consumers always see the latest layer set.
    pub(crate) fn store_parse(&mut self, id: BufferId, state: SyntaxState, map: SyntaxMap) {
        if let Some(entry) = self.buffers.get_mut(&id) {
            // Send the displaced parse to a background drainer so its
            // potentially-large tree-sitter trees drop off the main thread.
            drop_syntax_in_background(entry.syntax.replace(state), entry.syntax_map.replace(map));
        }
    }

    /// Retain the tree-sitter highlight tokens the parse pipeline installed onto
    /// this buffer's editors, so a later fresh editor can be seeded from them.
    pub(crate) fn store_tokens(&mut self, id: BufferId, channel: BufferSemanticTokens) {
        if let Some(entry) = self.buffers.get_mut(&id) {
            entry.tokens = Some(channel);
        }
    }

    /// The retained highlight channel for `id`, if the parse pipeline has
    /// produced tree-sitter tokens for it.
    pub(crate) fn tokens_for(&self, id: BufferId) -> Option<&BufferSemanticTokens> {
        self.buffers.get(&id)?.tokens.as_ref()
    }

    /// Retain the LSP semantic tokens computed for `id` at buffer `version`, so
    /// a fresh editor can be seeded and the trigger can skip a re-request while
    /// the version still matches.
    pub fn store_lsp_tokens(&mut self, id: BufferId, retained: RetainedLspTokens) {
        if let Some(entry) = self.buffers.get_mut(&id) {
            entry.lsp_tokens = Some(retained);
        }
    }

    /// Mark the LSP semantic tokens retained for `id` as out of date, so the
    /// trigger asks for others although the buffer has not changed.
    pub(crate) fn expire_lsp_tokens(&mut self, id: BufferId) {
        if let Some(entry) = self.buffers.get_mut(&id)
            && let Some(retained) = entry.lsp_tokens.as_mut()
        {
            retained.out_of_date = true;
        }
    }

    /// Retain the server's own token stream and the result id naming it, so the
    /// next pull can ask for a delta against it.
    pub(crate) fn store_lsp_token_source(
        &mut self,
        id: BufferId,
        result_id: Option<String>,
        data: Arc<[SemanticToken]>,
    ) {
        if let Some(entry) = self.buffers.get_mut(&id) {
            entry.lsp_token_source = Some((result_id, data));
        }
    }

    /// The retained `(result_id, data)` pair for `id`, if a semantic-tokens
    /// response has landed and nothing has invalidated it since.
    pub(crate) fn lsp_token_source_for(
        &self,
        id: BufferId,
    ) -> Option<(Option<String>, Arc<[SemanticToken]>)> {
        self.buffers.get(&id)?.lsp_token_source.clone()
    }

    /// What an LSP semantic-tokens response left for `id`, if one has been
    /// applied to it.
    pub(crate) fn lsp_tokens_for(&self, id: BufferId) -> Option<RetainedLspTokens> {
        self.buffers.get(&id)?.lsp_tokens.clone()
    }

    /// Re-point every retained token cache at `interner`.
    ///
    /// Called on a theme switch so a fresh editor seeded from these caches, and
    /// the version-keyed LSP reinstall that skips re-requesting, both paint the
    /// current theme. Without it the LSP cache would serve the theme that was
    /// active when the response landed for as long as the buffer went unedited.
    pub fn swap_token_interners(&mut self, interner: &Arc<HighlightStyleInterner>) {
        for entry in self.buffers.values_mut() {
            if let Some(channel) = entry.tokens.as_mut() {
                *channel = channel.with_interner(interner.clone());
            }
            if let Some(retained) = entry.lsp_tokens.as_mut() {
                retained.channel = retained.channel.with_interner(interner.clone());
            }
        }
    }

    /// Retain the anchored symbol-kind index from the LSP semantic-tokens
    /// response for `id`, replacing any prior index.
    ///
    /// Stored even when empty, so a buffer whose response carried no symbol
    /// tokens reads as an existing index with no match rather than as having no
    /// index at all.
    pub fn store_lsp_symbol_kinds(&mut self, id: BufferId, kinds: LspSymbolKindIndex) {
        if let Some(entry) = self.buffers.get_mut(&id) {
            entry.lsp_symbol_kinds = Some(kinds);
        }
    }

    /// The [`LspSymbolKind`] naming the symbol at buffer `offset`, resolved
    /// against the buffer's current text so it tracks edits.
    ///
    /// Returns `None` when no index exists (no server, or the response has not
    /// arrived), `Some(None)` when the index exists but no token covers `offset`,
    /// and `Some(Some(kind))` when one does. A caller shows every option for
    /// `None` and hides the symbol-targeted ones for `Some(None)`.
    pub fn lsp_symbol_kind_at(&self, id: BufferId, offset: usize) -> Option<Option<LspSymbolKind>> {
        let entry = self.buffers.get(&id)?;
        let index = entry.lsp_symbol_kinds.as_ref()?;
        let snapshot = entry.buffer.read().ok()?.snapshot.clone();

        // Tokens are start-anchor sorted, so the last one starting at or before
        // offset is the only candidate whose span can contain it.
        let after =
            index.partition_point(|(range, _)| snapshot.resolve_anchor(&range.start) <= offset);
        let Some((range, kind)) = after.checked_sub(1).map(|i| &index[i]) else {
            return Some(None);
        };
        if snapshot.resolve_anchor(&range.end) > offset {
            Some(Some(*kind))
        } else {
            Some(None)
        }
    }

    /// Stamp `id` as the most-recently-shown buffer for highlight-eviction
    /// recency, called whenever a buffer is shown in a pane.
    pub(crate) fn mark_shown(&mut self, id: BufferId) {
        self.shown_counter += 1;
        if let Some(entry) = self.buffers.get_mut(&id) {
            entry.last_shown = self.shown_counter;
        }
    }

    /// Record that an open from `origin` reached `id`.
    ///
    /// A [`OpenOrigin::Named`] open promotes a buffer a navigation registered.
    /// A visit leaves a named buffer named.
    pub(crate) fn note_origin(&mut self, id: BufferId, origin: OpenOrigin) {
        if origin == OpenOrigin::Named
            && let Some(entry) = self.buffers.get_mut(&id)
        {
            entry.origin = OpenOrigin::Named;
        }
    }

    /// Evict retained highlight state from the least-recently-shown hidden
    /// buffers, keeping at most `cap` of them beyond the `visible` set. Returns
    /// the evicted ids.
    ///
    /// A buffer is a candidate when it holds any highlight state (syntax tree,
    /// syntax map, tree-sitter or LSP tokens, raw token spans, or the server's
    /// token stream) and is not in `visible`. The
    /// oldest candidates past `cap` have that state dropped, with the syntax
    /// tree and its layer map draining on a background thread as in
    /// [`Self::clear_syntax`].
    pub(crate) fn evict_hidden_highlights(
        &mut self,
        visible: &[BufferId],
        cap: usize,
    ) -> Vec<BufferId> {
        let mut candidates: Vec<(BufferId, u64)> = self
            .buffers
            .iter()
            .filter(|(id, entry)| {
                !visible.contains(id)
                    && (entry.syntax.is_some()
                        || entry.syntax_map.is_some()
                        || entry.tokens.is_some()
                        || entry.lsp_tokens.is_some()
                        || entry.lsp_symbol_kinds.is_some()
                        || entry.token_spans.is_some()
                        || entry.lsp_token_source.is_some())
            })
            .map(|(id, entry)| (*id, entry.last_shown))
            .collect();
        if candidates.len() <= cap {
            return Vec::new();
        }

        candidates.sort_by_key(|(_, last_shown)| *last_shown);
        let evict_count = candidates.len() - cap;
        let evicted: Vec<BufferId> = candidates
            .iter()
            .take(evict_count)
            .map(|(id, _)| *id)
            .collect();

        for id in &evicted {
            if let Some(entry) = self.buffers.get_mut(id) {
                drop_syntax_in_background(entry.syntax.take(), entry.syntax_map.take());
                entry.tokens = None;
                entry.lsp_tokens = None;
                entry.lsp_symbol_kinds = None;
                entry.token_spans = None;
                entry.lsp_token_source = None;
            }
        }
        evicted
    }

    /// Borrow the multi-layer [`SyntaxMap`] for `id`, if one has been
    /// installed by the parse pipeline. Read by the capture-merging highlight
    /// path, textobject selection, and sibling navigation.
    pub fn syntax_map(&self, id: BufferId) -> Option<&SyntaxMap> {
        self.buffers.get(&id)?.syntax_map.as_ref()
    }

    /// Retain a parse's raw token spans for `id`, so the next parse can report
    /// which rows its tokens moved rather than restaining the file.
    pub(crate) fn store_token_spans(&mut self, id: BufferId, spans: SemanticTokenSpans) {
        if let Some(entry) = self.buffers.get_mut(&id) {
            entry.token_spans = Some(spans);
        }
    }

    /// Move the retained token spans for `id` out of the registry, to be
    /// diffed against the parse now running and replaced by its own.
    pub(crate) fn take_token_spans(&mut self, id: BufferId) -> Option<SemanticTokenSpans> {
        self.buffers.get_mut(&id)?.token_spans.take()
    }

    /// A snapshot of the buffers `keep` accepts.
    ///
    /// Each entry carries a [`BufferHistory`] whose replay reconstructs the
    /// buffer's text and, for a log short enough to persist whole, its fragment
    /// tree and anchors too. `keep` sees scratch buffers (no path) as well, so a
    /// kept scratch's edit history also round-trips. It never sees a transient
    /// buffer, which no snapshot holds.
    ///
    /// The ids of the dropped buffers stay reserved through `next_id`, so a
    /// restored pane history or jumplist that names one resolves to no buffer
    /// rather than to another.
    ///
    /// An entry whose history came back compacted has no anchors to restore.
    /// See [`TextBuffer::history`] for what compaction gives up and who is
    /// responsible for the anchors it invalidates.
    ///
    /// An unedited buffer's history names its file in place of the text. That
    /// is a clean buffer whose log is its seed alone and whose file has a known
    /// mtime, and a restore loads the file where the seed was. See
    /// [`BufferHistory::seed_on_disk`] for how a save writes it.
    pub(crate) fn snapshot_retaining(
        &self,
        keep: impl Fn(BufferId, &TextBuffer) -> bool,
    ) -> BufferRegistrySnapshot {
        let mut entries: Vec<BufferEntrySnap> = self
            .buffers
            .iter()
            .filter(|(id, entry)| {
                !is_transient(**id) && keep(**id, &entry.buffer.read().expect("buffer poisoned"))
            })
            .map(|(id, entry)| BufferEntrySnap {
                id: *id,
                path: entry.path.clone(),
                history: {
                    let guard = entry.buffer.read().expect("buffer poisoned");
                    let mut history = guard.history();
                    history.seed_on_disk = history.is_seed_alone()
                        && !guard.dirty
                        && entry.path.is_some()
                        && entry.disk_mtime.is_some();
                    history
                },
                line_ending: entry.line_ending,
                disk_mtime: entry.disk_mtime,
                disk_len: entry.disk_len,
                read_only: entry.read_only,
                revision: entry.revision.clone(),
                presentation: entry.presentation,
            })
            .collect();
        entries.sort_by_key(|e| e.id);
        BufferRegistrySnapshot {
            entries,
            next_id: self.next_id,
        }
    }

    /// Rehydrate a registry from a [`BufferRegistrySnapshot`].
    ///
    /// Each entry's saved [`BufferHistory`] is replayed on a fresh buffer,
    /// rebuilding the fragment tree, the text, and the dirty state as they stood
    /// at save time.
    ///
    /// Undo history returns with its groups and the selections each group
    /// captured, so a restored buffer undoes in the steps the saved one took.
    /// Only a file written before the groups persisted returns it edit by edit.
    ///
    /// An entry saved by reference to its file arrives with that reference
    /// already resolved to the file's text, so this reads no file. For every
    /// other entry the saved edits win over the file on disk, because
    /// persistence stands for the user's explicit last-known state.
    pub(crate) fn restore_from(&mut self, snap: BufferRegistrySnapshot) {
        self.buffers.clear();
        self.path_to_id.clear();
        self.next_id = snap.next_id.max(1);
        self.paths_epoch += 1;

        for entry in snap.entries {
            let buffer = Arc::new(RwLock::new(TextBuffer::from_history(
                entry.id,
                &entry.history,
            )));
            if let Some(path) = entry.path.as_ref() {
                self.path_to_id.insert(path.clone(), entry.id);
            }
            self.buffers.insert(
                entry.id,
                BufferEntry {
                    buffer,
                    path: entry.path,
                    language: None,
                    syntax: None,
                    syntax_map: None,
                    token_spans: None,
                    tokens: None,
                    lsp_tokens: None,
                    lsp_token_source: None,
                    lsp_symbol_kinds: None,
                    preview: false,
                    origin: OpenOrigin::Named,
                    disk_mtime: entry.disk_mtime,
                    disk_len: entry.disk_len,
                    read_only: entry.read_only,
                    revision: entry.revision,
                    auto_reload: AutoReloadMode::Off,
                    last_shown: 0,
                    line_ending: entry.line_ending,
                    presentation: entry.presentation,
                    view_format: None,
                },
            );
        }
    }

    /// Take in the transient buffers of `live`, the registry that this one
    /// replaces while an input can be open.
    ///
    /// They keep their ids, and none that `live` gave out is given out again.
    pub(crate) fn adopt_transient(&mut self, live: Self) {
        self.next_transient_id = live.next_transient_id;

        let buffers = live.buffers.into_iter();
        self.buffers
            .extend(buffers.filter(|(id, _)| is_transient(*id)));
    }
}

/// Whether `id` is one of a transient buffer, which an open input or the preview
/// of a picker holds and which goes when that closes.
///
/// Such a buffer stands outside the pane tree, and no session saves it.
pub(crate) fn is_transient(id: BufferId) -> bool {
    id >= BufferId::new(FIRST_TRANSIENT_ID)
}

/// Serializable view of [`BufferRegistry`]. Each entry carries its
/// [`BufferHistory`] (the replayable op log) so restoration reconstructs the
/// fragment tree, anchors, undo stack, and dirty state exactly, except where the
/// log was compacted and only text and dirty state survive. Syntax and diff
/// caches are regenerable and deliberately not persisted.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct BufferRegistrySnapshot {
    pub entries: Vec<BufferEntrySnap>,
    pub next_id: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BufferEntrySnap {
    pub id: BufferId,
    pub path: Option<PathBuf>,
    pub history: BufferHistory,
    /// The terminator the file was read with. Persisted because the rope was
    /// normalised to LF on open, so the text no longer says, and a restored
    /// buffer would otherwise rewrite a CRLF file whole on its first save.
    ///
    /// Defaulted so a state file written before this field loads. Such a
    /// session restores as LF, which is what it did before either way.
    #[serde(default)]
    pub line_ending: LineEnding,
    /// The mtime recorded at the last open or save, which the save guard
    /// compares against to refuse overwriting a file something else changed.
    /// Without it a restored buffer has no baseline and the guard never fires.
    #[serde(default)]
    pub disk_mtime: Option<SystemTime>,
    /// The file's byte length on disk as the open or the last reload read it,
    /// so a restored compressed buffer still names its file's size.
    ///
    /// Defaulted so a state file written before this field loads, with no
    /// length.
    #[serde(default)]
    pub disk_len: Option<u64>,
    /// Why the buffer must not write back to its file. A restored compressed
    /// buffer still holds text that is not the file's, so it keeps its kind
    /// and stays out of LSP.
    ///
    /// Defaulted so a state file written before this field loads, as a
    /// writable buffer.
    #[serde(default)]
    pub read_only: Option<ReadOnly>,
    /// The file and the commit a revision buffer holds, so a restored revision
    /// buffer still names them and blames at the commit.
    ///
    /// Defaulted so a state file written before this field loads, with no
    /// revision.
    #[serde(default)]
    pub revision: Option<RevisionSource>,
    /// How the reader chose to show a data file's buffer, so a restored session
    /// shows it as it was left.
    ///
    /// Defaulted so a state file written before this field loads, with no
    /// choice.
    #[serde(default)]
    pub presentation: Option<Presentation>,
}

/// What a completed format-on-save request hands back to the pump.
///
/// Carries the buffer and path to write, plus the edits to apply first. The
/// edits are `None` when the server errored or the save-time budget elapsed, in
/// which case the buffer is written unchanged.
pub struct FormatOnSaveOutcome {
    /// The workspace the save started in, where the outcome lands. A buffer id
    /// names a buffer only within its own workspace.
    pub workspace: WorkspaceId,
    pub buffer_id: BufferId,
    pub path: PathBuf,
    pub uri: Uri,
    pub edits: Option<Vec<TextEdit>>,
    /// The buffer version the edits were computed against. The editor stays
    /// interactive for the whole request, so an edit inside the budget shifts
    /// every offset the edits name and `pump_format_on_save` discards them.
    pub version: u64,
    /// The units the formatting server reads positions in.
    pub encoding: crate::host::OffsetEncoding,
    /// Whether the save that armed this was a forced one, which the write needs
    /// to know because the disk-change guard runs there rather than at the
    /// command.
    pub force: bool,
}

/// A buffer's format-on-save request on its way back from the server.
///
/// The outcome names its buffer too, but only once it resolves. A save of the
/// same buffer reads the names here to know that this request already stands
/// for it.
pub struct PendingFormatOnSave {
    pub workspace: WorkspaceId,
    pub buffer_id: BufferId,
    pub task: stoat_scheduler::Task<FormatOnSaveOutcome>,
}

/// A buffer's bytes on their way to disk.
pub struct PendingSave {
    pub rx: mpsc::Receiver<std::io::Result<()>>,
    pub _task: stoat_scheduler::Task<()>,
    /// The workspace the write started in, where its outcome lands. A buffer id
    /// names a buffer only within its own workspace.
    pub workspace: WorkspaceId,
    pub buffer_id: BufferId,
    pub path: PathBuf,
    /// The buffer version the written bytes came from.
    ///
    /// A buffer that has moved past it stays dirty when the write lands, since
    /// the disk then holds older text than the buffer does.
    pub version: u64,
    /// The written text's length before its line endings are restored. A CRLF
    /// file gets one more byte per line on disk than this count.
    pub bytes: usize,
    pub started: Instant,
}

/// The listing order of two buffers given as `(path, id)`, path-bound ones
/// first by path and scratch buffers after by id.
fn by_path_then_id(a: (&Option<PathBuf>, BufferId), b: (&Option<PathBuf>, BufferId)) -> Ordering {
    match (a.0, b.0) {
        (Some(a_path), Some(b_path)) => a_path.cmp(b_path),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.1.cmp(&b.1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stoat_language::LanguageRegistry;

    /// The rust language, from the registry the editor loads.
    fn rust() -> Arc<Language> {
        LanguageRegistry::standard()
            .for_path(Path::new("/a.rs"))
            .expect("rust language")
    }

    /// The tree and the layer map that a parse of `rope` at `version` builds.
    fn parse_at(lang: &Arc<Language>, rope: &Rope, version: u64) -> (SyntaxState, SyntaxMap) {
        let tree = stoat_language::parse_rope(lang, rope, None).expect("a rust parse");
        let mut map = SyntaxMap::new();
        map.reparse(rope, lang.clone(), version, Some(&tree));
        let state = SyntaxState {
            tree,
            version,
            rope_snapshot: rope.clone(),
        };
        (state, map)
    }

    #[test]
    fn scratch_generates_unique_ids() {
        let mut reg = BufferRegistry::new();
        let (id1, _) = reg.new_scratch();
        let (id2, _) = reg.new_scratch();
        assert_ne!(id1, id2);
    }

    /// The paths epoch moves when a path-bound buffer opens, changes its path,
    /// or closes, and when a restore replaces every buffer. It holds for a
    /// second open of an open path and for a scratch buffer, which no path
    /// lists.
    #[test]
    fn the_paths_epoch_moves_with_the_open_paths_alone() {
        let mut reg = BufferRegistry::new();
        let mut epochs = vec![reg.paths_epoch()];
        let (id, _) = reg.open(Path::new("/a.txt"), "a");
        epochs.push(reg.paths_epoch());
        reg.open(Path::new("/a.txt"), "ignored");
        let (scratch, _) = reg.new_scratch();
        reg.remove(scratch);
        epochs.push(reg.paths_epoch());
        reg.rename_path(Path::new("/a.txt"), Path::new("/b.txt"));
        epochs.push(reg.paths_epoch());
        reg.remove(id);
        epochs.push(reg.paths_epoch());
        reg.restore_from(BufferRegistrySnapshot {
            entries: Vec::new(),
            next_id: 1,
        });
        epochs.push(reg.paths_epoch());
        assert_eq!(epochs, [0, 1, 1, 2, 3, 4]);
    }

    #[test]
    fn a_named_open_promotes_a_visited_buffer() {
        let mut reg = BufferRegistry::new();
        let (id, _) = reg.open(Path::new("/a.txt"), "hello");
        let visited = reg.listed_paths(&HashSet::new());
        reg.note_origin(id, OpenOrigin::Visited);
        let still_visited = reg.listed_paths(&HashSet::new());
        reg.note_origin(id, OpenOrigin::Named);
        let named = reg.listed_paths(&HashSet::new());
        reg.note_origin(id, OpenOrigin::Visited);

        assert_eq!(
            (
                visited,
                still_visited,
                named,
                reg.listed_paths(&HashSet::new())
            ),
            (
                Vec::<PathBuf>::new(),
                Vec::new(),
                vec![PathBuf::from("/a.txt")],
                vec![PathBuf::from("/a.txt")]
            ),
            "a clean visit is unlisted until a named open, and a later visit keeps it listed",
        );
    }

    #[test]
    fn open_deduplicates_by_path() {
        let mut reg = BufferRegistry::new();
        let (id1, buf1) = reg.open(Path::new("/a.txt"), "hello");
        let (id2, buf2) = reg.open(Path::new("/a.txt"), "ignored");
        assert_eq!(id1, id2);
        assert!(Arc::ptr_eq(&buf1, &buf2));
        let guard = buf1.read().unwrap();
        assert_eq!(guard.rope().to_string(), "hello");
    }

    #[test]
    fn summaries_sort_paths_first_then_scratch_by_id() {
        let mut reg = BufferRegistry::new();
        let (first_scratch, _) = reg.new_scratch();
        let (b, _) = reg.open(Path::new("/b.txt"), "");
        let (second_scratch, _) = reg.new_scratch();
        let (a, _) = reg.open(Path::new("/a.txt"), "");

        let order: Vec<(BufferId, Option<PathBuf>)> = reg
            .summaries()
            .into_iter()
            .map(|summary| (summary.id, summary.path))
            .collect();
        assert_eq!(
            order,
            [
                (a, Some(PathBuf::from("/a.txt"))),
                (b, Some(PathBuf::from("/b.txt"))),
                (first_scratch, None),
                (second_scratch, None),
            ],
        );
    }

    /// A restored compressed buffer still holds text that is not its file's,
    /// so the session keeps its kind and its file's length.
    #[test]
    fn a_snapshot_round_trip_keeps_the_read_only_kind_and_disk_length() {
        let mut reg = BufferRegistry::new();
        let (id, _) = reg.open(Path::new("/a.txt.gz"), "text");
        reg.set_read_only(id, Some(ReadOnly::Compressed));
        reg.set_disk_len(id, 41_600);

        let mut restored = BufferRegistry::new();
        restored.restore_from(reg.snapshot_retaining(|_, _| true));

        assert_eq!(
            (restored.read_only(id), restored.disk_len(id)),
            (Some(ReadOnly::Compressed), Some(41_600))
        );
    }

    /// A data file comes back from a saved session shown as the reader left it.
    #[test]
    fn a_snapshot_keeps_the_presentation_override() {
        let mut reg = BufferRegistry::new();
        let (id, _) = reg.open(Path::new("/a.csv"), "a,b\n");
        reg.set_presentation(id, Some(Presentation::Text));
        let body = ron::ser::to_string(&reg.snapshot_retaining(|_, _| true))
            .expect("a snapshot serializes");

        let mut restored = BufferRegistry::new();
        restored.restore_from(ron::from_str(&body).expect("the snapshot parses"));

        assert_eq!(restored.presentation(id), Some(Presentation::Text));
    }

    /// One buffer serves one file at one commit, so a second open of the pair
    /// answers the first buffer and keeps its text, and another commit answers
    /// another buffer. A revision buffer has no path and is read-only.
    #[test]
    fn open_revision_serves_one_buffer_per_file_and_commit() {
        let mut reg = BufferRegistry::new();
        let (first, _) = reg.open_revision(revision("c1"), "one\n");
        let (again, buffer) = reg.open_revision(revision("c1"), "other\n");
        let (second, _) = reg.open_revision(revision("c2"), "two\n");

        let text = buffer
            .read()
            .expect("buffer")
            .snapshot
            .visible_text
            .to_string();
        assert_eq!(
            (
                again == first,
                second == first,
                text,
                reg.path_for(first),
                reg.read_only(first),
                reg.revision(second),
            ),
            (
                true,
                false,
                "one\n".to_owned(),
                None,
                Some(ReadOnly::Revision),
                Some(&revision("c2")),
            ),
        );
    }

    /// A restored revision buffer keeps its tag and its source, and its
    /// language comes back from the source's path.
    #[test]
    fn a_snapshot_round_trip_keeps_the_revision_and_its_language_path() {
        let mut reg = BufferRegistry::new();
        let (id, _) = reg.open_revision(revision("c1"), "fn a() {}\n");

        let mut restored = BufferRegistry::new();
        restored.restore_from(reg.snapshot_retaining(|_, _| true));
        assert_eq!(
            (
                restored.read_only(id),
                restored.revision(id),
                restored.buffers_needing_language(),
            ),
            (
                Some(ReadOnly::Revision),
                Some(&revision("c1")),
                vec![(id, PathBuf::from("/repo/a.rs"))],
            ),
        );
    }

    /// `/repo/a.rs` at commit `sha`.
    fn revision(sha: &str) -> RevisionSource {
        RevisionSource {
            path: PathBuf::from("/repo/a.rs"),
            sha: sha.to_owned(),
        }
    }

    /// A state file written before the disk length was saved loads, and its
    /// buffers have no length.
    #[test]
    fn a_snapshot_without_a_disk_length_restores_none() {
        let mut reg = BufferRegistry::new();
        let (id, _) = reg.open(Path::new("/a.txt.gz"), "text");
        reg.set_disk_len(id, 41_600);
        let body = ron::ser::to_string(&reg.snapshot_retaining(|_, _| true))
            .expect("a snapshot serializes");

        let field = "disk_len:Some(41600),";
        let older = body.replacen(field, "", 1);
        assert_eq!(
            older.len() + field.len(),
            body.len(),
            "the snapshot names its disk length once: {body}"
        );
        let mut restored = BufferRegistry::new();
        restored.restore_from(ron::from_str(&older).expect("an older snapshot parses"));

        assert_eq!(restored.disk_len(id), None);
    }

    /// A state file written before the presentation was saved loads, and its
    /// buffers carry no choice.
    #[test]
    fn a_snapshot_without_the_field_restores_no_override() {
        let mut reg = BufferRegistry::new();
        let (id, _) = reg.open(Path::new("/a.csv"), "a,b\n");
        reg.set_presentation(id, Some(Presentation::Text));
        let body = ron::ser::to_string(&reg.snapshot_retaining(|_, _| true))
            .expect("a snapshot serializes");

        let field = ",presentation:Some(Text)";
        let older = body.replacen(field, "", 1);
        assert_eq!(
            older.len() + field.len(),
            body.len(),
            "the snapshot holds its presentation once: {body}"
        );
        let mut restored = BufferRegistry::new();
        restored.restore_from(ron::from_str(&older).expect("an older snapshot parses"));

        assert_eq!(restored.presentation(id), None);
    }

    #[test]
    fn new_scratch_preview_marks_entry_and_lists_via_preview_buffer_ids() {
        let mut reg = BufferRegistry::new();
        let (plain_id, _) = reg.new_scratch();
        let (preview_id, _) = reg.new_scratch_preview();
        let preview_ids = reg.preview_buffer_ids();
        assert_eq!(preview_ids, vec![preview_id]);
        assert!(!preview_ids.contains(&plain_id));
    }

    /// A clean scratch holding a lone newline counts as empty too, for the
    /// reason [`BufferRegistry::is_untouched_scratch`] gives.
    #[test]
    fn an_empty_scratch_stays_empty_beside_a_file_buffer() {
        let mut reg = BufferRegistry::new();
        let (id, _) = reg.new_scratch();
        let (newline, newline_buffer) = reg.new_scratch();
        {
            let mut buffer = newline_buffer.write().expect("buffer poisoned");
            buffer.edit(0..0, "\n");
            buffer.mark_clean();
        }
        reg.open(Path::new("/a.txt"), "a\n");

        assert_eq!(
            (
                reg.is_empty_scratch(id),
                reg.is_empty_scratch(newline),
                reg.is_untouched_scratch(id),
            ),
            (true, true, false)
        );
    }

    /// None of a preview surface, a dirty scratch with no text, a clean
    /// scratch with text, an empty file buffer and an id the registry never
    /// handed out is an empty scratch.
    #[test]
    fn a_preview_an_edited_and_a_filled_scratch_are_not_empty() {
        let mut reg = BufferRegistry::new();
        let (preview, _) = reg.new_scratch_preview();
        let (edited, edited_buffer) = reg.new_scratch();
        edited_buffer.write().expect("buffer poisoned").dirty = true;
        let (filled, filled_buffer) = reg.new_scratch();
        {
            let mut buffer = filled_buffer.write().expect("buffer poisoned");
            buffer.edit(0..0, "x");
            buffer.mark_clean();
        }
        let (file, _) = reg.open(Path::new("/empty.txt"), "");

        assert_eq!(
            [preview, edited, filled, file, BufferId::new(99)].map(|id| reg.is_empty_scratch(id)),
            [false; 5]
        );
    }

    /// A file's buffer goes by its path, and a text that a query gives by the name
    /// it reads as. A scratch buffer has no name, and neither has a CSV text of a
    /// query, which would show as a table under one.
    #[test]
    fn data_name_reads_a_path_or_the_name_of_a_query_text() {
        let mut reg = BufferRegistry::new();
        let (file, _) = reg.open(Path::new("/orders.json"), "[]");
        let named = [
            None,
            Some(ReadOnly::Derived),
            Some(ReadOnly::Output(DataFormat::Json)),
            Some(ReadOnly::Output(DataFormat::Ndjson)),
            Some(ReadOnly::Output(DataFormat::Csv)),
        ]
        .map(|kind| {
            let (id, _) = reg.new_scratch();
            reg.set_read_only(id, kind);
            reg.data_name(id).map(Path::to_path_buf)
        });

        assert_eq!(reg.data_name(file), Some(Path::new("/orders.json")));
        assert_eq!(
            named,
            [
                None,
                Some("result.json"),
                Some("output.json"),
                Some("output.ndjson"),
                None
            ]
            .map(|name| name.map(PathBuf::from)),
        );
    }

    #[test]
    fn clear_syntax_is_noop_when_no_state_stored() {
        let mut reg = BufferRegistry::new();
        let (id, _) = reg.new_scratch_preview();
        assert_eq!(reg.syntax_version(id), None);
        reg.clear_syntax(id);
        assert_eq!(reg.syntax_version(id), None);
    }

    /// A stored parse replaces both halves of the last one, so the tree and the
    /// layer map describe the same version.
    #[test]
    fn storing_a_parse_replaces_its_state_and_its_layer_map() {
        let mut reg = BufferRegistry::new();
        let (id, buffer) = reg.open(Path::new("/a.rs"), "fn a() { b!(c); }\n");
        let rope = buffer.read().unwrap().rope().clone();
        let lang = rust();

        let (state, map) = parse_at(&lang, &rope, 1);
        reg.store_parse(id, state, map);
        let (state, map) = parse_at(&lang, &rope, 2);
        let layers = map.snapshot().layer_count();
        reg.store_parse(id, state, map);

        assert_eq!(
            (
                reg.syntax_version(id),
                reg.syntax_map(id).map(|map| map.snapshot().layer_count()),
            ),
            (Some(2), Some(layers)),
        );
    }

    #[test]
    fn clear_syntax_and_set_language_drop_retained_tokens() {
        let mut reg = BufferRegistry::new();
        let (id, buffer) = reg.open(Path::new("/a.rs"), "fn a() {}\n");
        let rope = buffer.read().unwrap().rope().clone();
        let lang = rust();
        let channel = BufferSemanticTokens::new(
            Arc::from(Vec::new()),
            Arc::new(HighlightStyleInterner::default()),
            |_| 0,
        );

        let (state, map) = parse_at(&lang, &rope, 1);
        reg.store_parse(id, state, map);
        reg.store_tokens(id, channel.clone());
        reg.store_token_spans(id, Arc::from(Vec::new()));
        assert!(reg.tokens_for(id).is_some(), "stored tokens are retained");

        reg.clear_syntax(id);
        assert!(
            reg.tokens_for(id).is_none(),
            "clear_syntax drops retained tokens"
        );
        assert_eq!(
            (
                reg.syntax_version(id),
                reg.syntax_map(id).is_none(),
                reg.take_token_spans(id).is_none(),
            ),
            (None, true, true),
            "clear_syntax drops the parse and its spans",
        );

        let (state, map) = parse_at(&lang, &rope, 2);
        reg.store_parse(id, state, map);
        reg.store_tokens(id, channel.clone());
        reg.store_token_spans(id, Arc::from(Vec::new()));
        reg.set_language(id, lang);
        assert!(
            reg.tokens_for(id).is_none(),
            "set_language drops retained tokens"
        );
        assert_eq!(
            (
                reg.syntax_version(id),
                reg.syntax_map(id).is_none(),
                reg.take_token_spans(id).is_none(),
            ),
            (None, true, true),
            "set_language drops the parse and its spans",
        );
    }

    #[test]
    fn evict_hidden_highlights_spares_visible_and_the_newest_cap() {
        let mut reg = BufferRegistry::new();
        let channel = BufferSemanticTokens::new(
            Arc::from(Vec::new()),
            Arc::new(HighlightStyleInterner::default()),
            |_| 0,
        );
        let ids: Vec<BufferId> = (0..5)
            .map(|n| {
                let (id, _) = reg.new_scratch();
                if n != 1 {
                    reg.store_tokens(id, channel.clone());
                }
                reg.store_token_spans(id, Arc::from(Vec::new()));
                reg.store_lsp_token_source(id, None, Arc::from(Vec::new()));
                reg.mark_shown(id);
                id
            })
            .collect();

        // ids[0] is the oldest but marked visible, so it survives. Over the four
        // remaining hidden buffers with cap 2, the two oldest evict. ids[1] holds
        // no tokens, so only its spans and token stream make it a candidate.
        let evicted = reg.evict_hidden_highlights(&[ids[0]], 2);
        assert_eq!(evicted, vec![ids[1], ids[2]]);

        let kept: Vec<(bool, bool, bool)> = ids
            .iter()
            .map(|&id| {
                (
                    reg.tokens_for(id).is_some(),
                    reg.take_token_spans(id).is_some(),
                    reg.lsp_token_source_for(id).is_some(),
                )
            })
            .collect();
        assert_eq!(
            kept,
            [
                (true, true, true),
                (false, false, false),
                (false, false, false),
                (true, true, true),
                (true, true, true),
            ],
            "the visible buffer and the newest two keep tokens, spans, and stream",
        );
    }

    #[test]
    fn lsp_symbol_kind_at_reports_hit_gap_and_no_index() {
        let mut reg = BufferRegistry::new();
        let (id, buffer) = reg.open(Path::new("/a.rs"), "hello world");
        let snapshot = buffer.read().unwrap().snapshot.clone();
        let start = snapshot.anchors_at_batch(&[0usize], stoat_text::Bias::Right)[0];
        let end = snapshot.anchors_at_batch(&[5usize], stoat_text::Bias::Left)[0];
        let kinds: LspSymbolKindIndex = Arc::from(vec![(start..end, LspSymbolKind::Function)]);
        reg.store_lsp_symbol_kinds(id, kinds);

        assert_eq!(
            reg.lsp_symbol_kind_at(id, 2),
            Some(Some(LspSymbolKind::Function)),
            "an offset inside the token span resolves its kind"
        );
        assert_eq!(
            reg.lsp_symbol_kind_at(id, 8),
            Some(None),
            "an offset outside every span reports the index has no match"
        );

        let (empty, _) = reg.new_scratch();
        assert_eq!(
            reg.lsp_symbol_kind_at(empty, 0),
            None,
            "a buffer with no index reports none"
        );
    }

    #[test]
    fn open_different_paths() {
        let mut reg = BufferRegistry::new();
        let (id1, _) = reg.open(Path::new("/a.txt"), "a");
        let (id2, _) = reg.open(Path::new("/b.txt"), "b");
        assert_ne!(id1, id2);
    }

    #[test]
    fn get_existing() {
        let mut reg = BufferRegistry::new();
        let (id, original) = reg.new_scratch();
        let fetched = reg.get(id).unwrap();
        assert!(Arc::ptr_eq(&original, &fetched));
    }

    #[test]
    fn get_nonexistent() {
        let reg = BufferRegistry::new();
        assert!(reg.get(BufferId::new(999)).is_none());
    }

    #[test]
    fn path_for_scratch_is_none() {
        let mut reg = BufferRegistry::new();
        let (id, _) = reg.new_scratch();
        assert!(reg.path_for(id).is_none());
    }

    #[test]
    fn path_for_file_buffer() {
        let mut reg = BufferRegistry::new();
        let (id, _) = reg.open(Path::new("/foo/bar.rs"), "");
        assert_eq!(reg.path_for(id), Some(Path::new("/foo/bar.rs")));
    }
}
