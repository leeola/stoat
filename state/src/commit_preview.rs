//! The Commit Preview, a read-only overlay that shows one commit's header over
//! its patch against one of its parents.
//!
//! `Enter` on a committed line of a blamed pane opens it on the patch against
//! the first parent, and `P` steps a merge through its other parents. The patch
//! builds on the blocking pool from git objects alone, so the working tree,
//! HEAD, and the buffers stay as they were while it shows.

use crate::{
    app::{Stoat, UpdateEffect},
    commit_list::PreviewLoad,
    diff_changes::ExcerptStats,
    display_map::{syntax_theme::SyntaxStyles, FoldEnd, FoldScope, ScopeMark},
    host::{BlameCommit, CommitInfo, GitRepo},
    keymap::Keymap,
    keymap_state::{Flags, StoatKeymapState},
    lsp::pending::Pending,
    review::{ReviewFileInput, ReviewRow},
    review_session::{DiffDocument, ReviewChunkId},
    workspace::diff::{compute_base_highlights, BaseHighlightCache},
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat_language::LanguageRegistry;
use stoat_scheduler::Task;
use stoat_text::Rope;

/// The `modal` predicate value of the preview, which its key block matches.
const MODAL: &str = "commit_preview";

/// Where the reader opened the preview from, which the patch finds and rings.
pub struct PreviewOrigin {
    /// The repo-relative path the blamed file has in the commit.
    pub path: PathBuf,
    /// The 0-based line the blamed line has in the commit's version of the
    /// file.
    pub line: u32,
    /// The pane's file name and the cursor's 1-based line, which the ring's
    /// label reads.
    pub label: String,
}

/// A commit's header over its patch, open over the panes as a modal.
///
/// The preview holds its commit rather than reading the cursor's line, so the
/// blame keys it binds act on the commit it shows.
pub struct CommitPreview {
    pub commit: BlameCommit,
    /// The index in the commit's parents of the parent the patch reads
    /// against, which the meta line names.
    pub parent: usize,
    /// The patch, `None` while it builds and `Some(None)` for a commit with no
    /// diff to show.
    pub document: Option<Option<Arc<DiffDocument>>>,
    /// The rows of the patch, built when the document lands.
    pub rows: Vec<PatchRow>,
    pub origin: PreviewOrigin,
    /// The row of the patch that holds the origin's line, or `None` before the
    /// patch lands and when no hunk shows that line.
    ///
    /// Only the patch against the first parent, which the preview opens on,
    /// rings the origin. A step to another parent reads that patch from its
    /// top.
    pub origin_row: Option<usize>,
    /// Whether the first paint that holds the patch still owes the scroll that
    /// shows the origin.
    pub(crate) seek: bool,
    /// The patch's file count and its added and removed lines, once the build
    /// lands.
    pub summary: Option<(usize, u32, u32)>,
    /// The rows the patch scrolls down by.
    ///
    /// A step moves it freely and the paint clamps it, since only the built
    /// patch knows how many rows it has.
    pub scroll: usize,
    /// The labeled keys of the preview's key block, as its footer lists them.
    pub(crate) hints: Vec<(String, String)>,
    load: Pending<PreviewLoad>,
}

/// What a preview build needs to bake syntax colors into its session.
///
/// The three pieces travel together because they are only ever used together,
/// and they cross into a blocking closure, so they are owned rather than
/// borrowed. An `attach` with highlighting off is a no-op, which is what makes
/// a preview match a syntax-off editor.
#[derive(Clone)]
pub struct PreviewHighlights {
    pub(crate) styles: SyntaxStyles,
    pub(crate) cache: BaseHighlightCache,
    pub(crate) enabled: bool,
}

impl PreviewHighlights {
    /// Read what a preview build needs off `stoat`.
    pub fn from_stoat(stoat: &Stoat) -> Self {
        Self {
            styles: stoat.syntax_styles.clone(),
            cache: stoat.base_highlights_cache.clone(),
            enabled: stoat.syntax_highlight,
        }
    }

    /// Bake both sides' spans into `session`, or nothing when highlighting is
    /// off.
    pub fn attach(&self, doc: &mut DiffDocument) {
        if !self.enabled {
            return;
        }
        attach_preview_highlights(doc, &self.styles, &self.cache);
    }
}

/// One row of a commit's patch, as the Commit Preview shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatchRow {
    /// The File Header of file `file` of the document.
    Header { file: usize },
    /// The fold row over the `hidden` unchanged lines above a hunk, which
    /// names the hunk's Scope.
    Fold {
        hidden: u32,
        scope: Option<Arc<FoldScope>>,
    },
    /// One line of a hunk.
    Line(PatchLine),
}

/// One line of a hunk in a commit's patch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchLine {
    /// The index of the line's file in the document.
    pub(crate) file: usize,
    /// The line's 1-based number in the parent's text, or `None` for an added
    /// line.
    pub(crate) old: Option<u32>,
    /// The line's 1-based number in the commit's text, or `None` for a
    /// removed line.
    pub(crate) new: Option<u32>,
    pub(crate) kind: LineKind,
    /// The chunk the line comes from.
    pub(crate) chunk: ReviewChunkId,
    /// The index in the chunk's hunk of the [`ReviewRow`] the line comes from.
    /// A removed line shows the row's left side, and any other line its right
    /// side.
    pub(crate) row: usize,
}

/// What one row of a commit's unified preview shows, which decides its lane
/// mark, its background, and how its text paints.
///
/// The commits view's preview and the Commit Preview's patch both read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineKind {
    /// A line both sides hold, shown as its live line.
    Context,
    /// A base line the commit removed.
    Removed,
    /// A live line the commit added.
    Added,
}

/// Open the preview on `commit` and start the build of its patch.
///
/// The preview puts the pane in normal mode, where the preview's keys bind.
/// Its first paint with the patch scrolls to `origin`'s line. Outside a
/// repository with a working tree it opens nothing.
pub fn open(stoat: &mut Stoat, commit: BlameCommit, origin: PreviewOrigin) {
    let Some(task) = start_load(stoat, &commit.info, 0) else {
        return;
    };
    let mut load = Pending::default();
    load.arm(task);

    stoat.set_focused_mode("normal".to_string());
    stoat.commit_preview = Some(CommitPreview {
        commit,
        parent: 0,
        document: None,
        rows: Vec::new(),
        origin,
        origin_row: None,
        seek: true,
        summary: None,
        scroll: 0,
        hints: footer_hints(&stoat.keymap),
        load,
    });
}

/// Build the open preview's patch again, against the parent it reads.
///
/// A theme switch needs this, because the build bakes the theme's syntax
/// colors into the patch. The preview keeps its old patch when no repository
/// answers.
pub fn reload(stoat: &mut Stoat) {
    let Some(preview) = stoat.commit_preview.as_ref() else {
        return;
    };
    let Some(task) = start_load(stoat, &preview.commit.info, preview.parent) else {
        return;
    };

    if let Some(preview) = stoat.commit_preview.as_mut() {
        preview.document = None;
        preview.load.arm(task);
    }
}

/// File the open preview's patch and summary once their build lands, and
/// answer whether they landed.
pub fn pump(stoat: &mut Stoat) -> bool {
    let Some(preview) = stoat.commit_preview.as_mut() else {
        return false;
    };
    let Some(loaded) = preview.load.poll(&stoat.redraw_notify) else {
        return false;
    };

    preview.summary = Some(match loaded.summary {
        Some(files) => {
            let added = files.iter().map(|file| file.additions).sum();
            let removed = files.iter().map(|file| file.deletions).sum();
            (files.len(), added, removed)
        },
        None => loaded.document.as_ref().map_or((0, 0, 0), patch_summary),
    });
    preview.rows = loaded.document.as_ref().map(patch_rows).unwrap_or_default();
    preview.origin_row = loaded
        .document
        .as_ref()
        .filter(|_| preview.parent == 0)
        .and_then(|doc| {
            origin_row(
                doc,
                &preview.rows,
                &preview.origin.path,
                preview.origin.line,
            )
        });
    preview.document = Some(loaded.document.map(Arc::new));
    true
}

/// Scroll the open preview's patch down by `rows`, or up for a negative count.
///
/// The scroll stops at the first row, and the paint pulls a scroll past the
/// last page back to it.
pub fn scroll_by(stoat: &mut Stoat, rows: i32) -> UpdateEffect {
    let Some(preview) = stoat.commit_preview.as_mut() else {
        return UpdateEffect::None;
    };
    preview.scroll = preview.scroll.saturating_add_signed(rows as isize);
    UpdateEffect::Redraw
}

/// Scroll the open preview's patch to the header of the next or the previous
/// file.
///
/// A forward hop takes the first header below the top row, and a backward hop
/// the nearest header above it. If the top row is inside a file, that file's
/// own header is the nearest one above it.
///
/// The header goes to the top of the body, unless the patch ends less than a
/// page below it. Past the last or the first file the scroll stays, and the
/// status says so.
pub fn hop_file(stoat: &mut Stoat, forward: bool) -> UpdateEffect {
    let Some(preview) = stoat.commit_preview.as_mut() else {
        return UpdateEffect::None;
    };

    let scroll = preview.scroll;
    let mut headers = preview
        .rows
        .iter()
        .enumerate()
        .filter(|(_, row)| matches!(row, PatchRow::Header { .. }))
        .map(|(at, _)| at);
    let target = if forward {
        headers.find(|&at| at > scroll)
    } else {
        headers.rfind(|&at| at < scroll)
    };

    match target {
        Some(at) => preview.scroll = at,
        None => stoat.set_status(if forward {
            "no file below"
        } else {
            "no file above"
        }),
    }
    UpdateEffect::Redraw
}

/// Show the open preview's patch against the commit's next parent, and the
/// first parent again after the last.
///
/// The patch builds again and opens at its top. A commit with one parent or
/// none keeps its patch, and the status says so.
pub fn next_parent(stoat: &mut Stoat) -> UpdateEffect {
    let Some(preview) = stoat.commit_preview.as_ref() else {
        return UpdateEffect::None;
    };
    let parents = preview.commit.info.parents.len();
    if parents < 2 {
        stoat.set_status(match parents {
            0 => "commit has no parent",
            _ => "commit has one parent",
        });
        return UpdateEffect::Redraw;
    }

    let parent = (preview.parent + 1) % parents;
    let Some(task) = start_load(stoat, &preview.commit.info, parent) else {
        return UpdateEffect::None;
    };
    if let Some(preview) = stoat.commit_preview.as_mut() {
        preview.parent = parent;
        preview.document = None;
        preview.rows.clear();
        preview.summary = None;
        preview.origin_row = None;
        preview.scroll = 0;
        preview.load.arm(task);
    }
    UpdateEffect::Redraw
}

/// Close the preview, which leaves the blamed pane it opened over.
pub fn close(stoat: &mut Stoat) -> UpdateEffect {
    stoat.commit_preview = None;
    UpdateEffect::Redraw
}

/// Start the build of `commit`'s patch against the parent at index `parent`
/// on the blocking pool, or `None` outside a repository with a working tree.
///
/// The build against the first parent also reads the commit's change summary,
/// and it pairs a renamed file with the file it moved from. The build against
/// another parent reads the two trees alone, so a renamed file reads as a
/// removal and an addition, and it carries no summary.
///
/// The pump polls the build through [`Pending`], whose waker asks for the pass
/// that collects it. So the build against another parent sends no wake of its
/// own.
fn start_load(stoat: &Stoat, commit: &CommitInfo, parent: usize) -> Option<Task<PreviewLoad>> {
    let repo = stoat
        .git_host
        .discover(&stoat.active_workspace().git_root)?;
    let workdir = repo.workdir()?;
    let sha = commit.sha.clone();
    let registry = stoat.language_registry.clone();
    let highlights = PreviewHighlights::from_stoat(stoat);
    if parent == 0 {
        return Some(spawn_commit_preview_load(
            &stoat.executor,
            repo,
            workdir,
            sha,
            registry,
            stoat.redraw_notify.clone(),
            highlights,
        ));
    }

    let base = commit.parents.get(parent)?.clone();
    Some(stoat.executor.spawn_blocking(move || {
        let document = changed_or_whole(&*repo, Some(&base), &sha)
            .and_then(|changes| build_document_from_changes(&registry, &workdir, changes))
            .map(|mut doc| {
                highlights.attach(&mut doc);
                doc
            });
        PreviewLoad {
            summary: None,
            message: None,
            document,
        }
    }))
}

/// The key and the label of each labeled binding in the preview's key block,
/// in keymap order, with the keys of one label joined by `/`.
fn footer_hints(keymap: &Keymap) -> Vec<(String, String)> {
    let state = StoatKeymapState::with_flags("normal", Flags::default()).with_modal(MODAL);
    let mut hints: Vec<(String, String)> = Vec::new();
    for (key, _, label) in keymap.scoped_bindings(&state, "modal", MODAL) {
        let Some(label) = label else {
            continue;
        };
        match hints.iter_mut().find(|(_, shown)| shown == label) {
            Some((keys, _)) => {
                keys.push('/');
                keys.push_str(&key);
            },
            None => hints.push((key, label.to_owned())),
        }
    }
    hints
}

/// Spawn the blocking summary read and diff build for `sha`, waking the run
/// loop through `redraw` when they land.
///
/// The wake is what makes the preview appear on its own, for the reason
/// `spawn_commit_log_load` describes. It fires on a failed tree read too,
/// since the pump has a pending handle to clear either way.
pub fn spawn_commit_preview_load(
    executor: &stoat_scheduler::Executor,
    repo: Arc<dyn GitRepo>,
    workdir: PathBuf,
    sha: String,
    language_registry: Arc<LanguageRegistry>,
    redraw: Arc<tokio::sync::Notify>,
    highlights: PreviewHighlights,
) -> Task<PreviewLoad> {
    executor.spawn_blocking(move || {
        // Read here rather than on the run loop. The tree walk behind it costs
        // tens of milliseconds on a wide commit, which held a frame per row
        // while the selection moved. One walk answers both halves.
        let (summary, changes) = match repo.commit_changes(&sha) {
            Some(both) => both,
            // A commit the walk cannot read leaves the whole tree as the
            // change, which is what a shallow clone's first commit is.
            None => (
                repo.commit_file_changes(&sha),
                repo.changed_contents(None, &sha).unwrap_or_default(),
            ),
        };
        let message = repo.commit_message(&sha);
        let document =
            build_document_from_changes(&language_registry, &workdir, changes).map(|mut doc| {
                highlights.attach(&mut doc);
                doc
            });
        redraw.notify_one();
        PreviewLoad {
            summary: Some(summary),
            message,
            document,
        }
    })
}

/// The files `new` changed against `base`, falling back to what `new` holds
/// outright when `base` cannot be read.
///
/// A base the repository cannot produce is treated as no base at all, so the
/// commit still shows as whole-file additions rather than as nothing. The scans
/// have always been this forgiving, having read the base tree with a default on
/// failure.
pub fn changed_or_whole(
    repo: &dyn GitRepo,
    base: Option<&str>,
    new: &str,
) -> Option<Vec<(PathBuf, String, String)>> {
    repo.changed_contents(base, new)
        .or_else(|| repo.changed_contents(None, new))
}

/// Common builder used by the commit scans, over the changed files a repo
/// reported as `(repo-relative path, base, buffer)`.
///
/// A pair whose two sides are equal is skipped, so a caller that reports a
/// path without a content change contributes nothing.
///
/// Each chunk carries the Scope of its first changed line, which costs one
/// parse of each buffer whose language has an outline query.
///
/// Takes the language registry directly rather than `&Stoat` so it runs
/// inside the off-loop scan closures, including the commit-preview builds.
pub fn build_document_from_changes(
    langs: &LanguageRegistry,
    workdir: &Path,
    changes: Vec<(PathBuf, String, String)>,
) -> Option<DiffDocument> {
    if changes.is_empty() {
        return None;
    }
    let mut doc = DiffDocument::default();
    let mut inputs: Vec<ReviewFileInput> = Vec::new();
    for (rel, base, buffer) in changes {
        if base == buffer {
            continue;
        }
        let abs = workdir.join(&rel);
        let lang = langs.for_path(&abs);
        inputs.push(ReviewFileInput {
            path: abs,
            rel_path: rel.display().to_string(),
            language: lang,
            base_text: Arc::new(base),
            buffer_text: Arc::new(buffer),
        });
    }
    doc.add_files(inputs);
    if doc.order.is_empty() {
        return None;
    }
    attach_chunk_scopes(&mut doc);
    Some(doc)
}

/// Set the Scope of each chunk of `doc`, the chain of items that hold the
/// chunk's first changed line.
///
/// A change reads the buffer's tree, and a pure removal reads the base's. The
/// buffer parses with no memo, since the document's memo holds bases and a
/// buffer tree filed there evicts a base that a later diff reads. The base tree
/// is the one the diff filed in that memo.
fn attach_chunk_scopes(doc: &mut DiffDocument) {
    let memo = doc.tree_cache.clone();
    let DiffDocument { files, chunks, .. } = doc;
    for file in files.iter() {
        let Some(language) = file.language.as_ref() else {
            continue;
        };
        let Some(query) = language.outline_query() else {
            continue;
        };
        let buffer =
            stoat_language::structural_diff::parse_memoized(language, &file.buffer_text, None)
                .map(|tree| (tree, Rope::from(file.buffer_text.as_str())));
        let mut base = None;

        for id in &file.chunks {
            let Some(chunk) = chunks.get_mut(id) else {
                continue;
            };
            let (row, parsed) = match chunk.buffer_line_range.is_empty() {
                false => (chunk.buffer_line_range.start, buffer.as_ref()),
                true => {
                    let base = base.get_or_insert_with(|| {
                        stoat_language::structural_diff::parse_memoized(
                            language,
                            &file.base_text,
                            Some(&memo),
                        )
                        .map(|tree| (tree, Rope::from(file.base_text.as_str())))
                    });
                    (chunk.base_line_range.start, base.as_ref())
                },
            };
            let Some((tree, rope)) = parsed else {
                continue;
            };

            let byte = crate::diff_changes::first_text_byte(rope, row);
            let segments = stoat_language::scope_chain(query, tree.root_node(), rope, byte);
            if !segments.is_empty() {
                chunk.scope = Some(Arc::new(FoldScope {
                    segments,
                    split: None,
                    end: FoldEnd::None,
                    mark: ScopeMark::None,
                }));
            }
        }
    }
}

/// Bake tree-sitter spans for both sides of every file the session holds.
///
/// A preview paints the same token colors the editor does, so the spans have
/// to exist before paint. They are resolved here, on the blocking pool that
/// builds the session, rather than at paint time on the UI thread.
///
/// The memoized pipeline means an unchanged text parses once and resolves once
/// per theme, so a session over files the last preview already read costs hash
/// lookups. A file with no language is skipped and keeps `None`, which paints
/// untokenized, matching a syntax-off editor.
///
/// The styles bake against the theme in force here, so whoever switches themes
/// drops the documents holding them.
///
/// The base side reads the tree the changeset diff filed in the document's
/// memo, so a base parses once per preview. The buffer side parses here. The
/// diff files left sides only, so the memo answers nothing for a buffer, and a
/// buffer tree stored there evicts a base that the files behind it read.
pub(crate) fn attach_preview_highlights(
    doc: &mut DiffDocument,
    styles: &SyntaxStyles,
    cache: &BaseHighlightCache,
) {
    let memo = doc.tree_cache.clone();
    for file in &mut doc.files {
        let Some(language) = file.language.clone() else {
            continue;
        };
        file.base_highlights = Some(compute_base_highlights(
            &file.base_text,
            &language,
            styles,
            cache,
            Some(&memo),
        ));
        file.buffer_highlights = Some(compute_base_highlights(
            &file.buffer_text,
            &language,
            styles,
            cache,
            None,
        ));
    }
}

/// The rows of `doc`'s patch, file by file.
///
/// Each file opens with its [`PatchRow::Header`]. A [`PatchRow::Fold`] goes
/// before each hunk that unchanged lines part from the file's top or from the
/// hunk before it, and none follows the last hunk. A run of changed rows lists
/// its removed lines and then its added lines, as a unified diff does.
pub(crate) fn patch_rows(doc: &DiffDocument) -> Vec<PatchRow> {
    let mut rows = Vec::new();
    for (file, entry) in doc.files.iter().enumerate() {
        rows.push(PatchRow::Header { file });

        // The last line of the commit's text that a hunk before this one shows.
        let mut shown = 0;
        for &id in &entry.chunks {
            let Some(chunk) = doc.chunks.get(&id) else {
                continue;
            };
            let new_lines = || chunk.hunk.rows.iter().filter_map(new_line);
            let hidden = new_lines()
                .min()
                .map_or(0, |first| first.saturating_sub(shown + 1));
            if hidden > 0 {
                rows.push(PatchRow::Fold {
                    hidden,
                    scope: chunk.scope.clone(),
                });
            }
            shown = new_lines().max().unwrap_or(shown);
            push_lines(&mut rows, file, id, &chunk.hunk.rows);
        }
    }
    rows
}

/// The index in `rows` of the row that holds line `line`, 0-based, of the
/// commit's version of the file at `path`, or `None` when no hunk shows that
/// line.
pub(crate) fn origin_row(
    doc: &DiffDocument,
    rows: &[PatchRow],
    path: &Path,
    line: u32,
) -> Option<usize> {
    let file = doc
        .files
        .iter()
        .position(|file| Path::new(&file.rel_path) == path)?;
    rows.iter().position(|row| {
        matches!(row, PatchRow::Line(shown) if shown.file == file && shown.new == Some(line + 1))
    })
}

/// The first scroll of a patch whose origin is row `origin`, for a body of
/// `body_rows` rows.
///
/// The scroll puts the File Header of the origin's file at the top when the
/// origin then shows, and otherwise puts the origin one third down the body.
pub(crate) fn origin_scroll(rows: &[PatchRow], origin: usize, body_rows: usize) -> usize {
    let header = rows.get(..=origin).and_then(|above| {
        above
            .iter()
            .rposition(|row| matches!(row, PatchRow::Header { .. }))
    });
    match header {
        Some(header) if origin - header < body_rows => header,
        _ => origin.saturating_sub(body_rows / 3),
    }
}

/// The file count and the added and removed lines of `doc`, as its File
/// Headers count them.
///
/// The Commit Preview's meta line reads this for a patch whose build carries
/// no change summary, which is the patch of a merge against a parent other
/// than the first.
pub(crate) fn patch_summary(doc: &DiffDocument) -> (usize, u32, u32) {
    (0..doc.files.len())
        .map(|file| file_stats(doc, file))
        .fold((doc.files.len(), 0, 0), |(files, added, removed), stats| {
            (files, added + stats.added, removed + stats.removed)
        })
}

/// The commit's number of `row`, or `None` for a removed line.
fn new_line(row: &ReviewRow) -> Option<u32> {
    match row {
        ReviewRow::Context { right, .. } => Some(right.line_num),
        ReviewRow::Changed { right, .. } => right.as_ref().map(|side| side.line_num),
    }
}

/// Push a [`PatchRow::Line`] for each line of `hunk`, a run of changed rows as
/// its removed lines and then its added lines.
fn push_lines(rows: &mut Vec<PatchRow>, file: usize, chunk: ReviewChunkId, hunk: &[ReviewRow]) {
    let changed = |row: &ReviewRow| matches!(row, ReviewRow::Changed { .. });
    let mut start = 0;
    for run in hunk.chunk_by(|a, b| changed(a) && changed(b)) {
        let line = |offset: usize, old, new, kind| {
            PatchRow::Line(PatchLine {
                file,
                old,
                new,
                kind,
                chunk,
                row: start + offset,
            })
        };
        for (offset, review_row) in run.iter().enumerate() {
            if let ReviewRow::Changed {
                left: Some(side), ..
            } = review_row
            {
                rows.push(line(offset, Some(side.line_num), None, LineKind::Removed));
            }
        }
        for (offset, review_row) in run.iter().enumerate() {
            match review_row {
                ReviewRow::Context { left, right } => rows.push(line(
                    offset,
                    Some(left.line_num),
                    Some(right.line_num),
                    LineKind::Context,
                )),
                ReviewRow::Changed {
                    right: Some(side), ..
                } => {
                    rows.push(line(offset, None, Some(side.line_num), LineKind::Added));
                },
                ReviewRow::Changed { right: None, .. } => {},
            }
        }
        start += run.len();
    }
}

/// The lines file `file` of `doc` adds and removes, which its header counts.
pub(crate) fn file_stats(doc: &DiffDocument, file: usize) -> ExcerptStats {
    doc.files[file]
        .chunks
        .iter()
        .filter_map(|id| doc.chunks.get(id))
        .flat_map(|chunk| &chunk.hunk.rows)
        .fold(ExcerptStats::default(), |mut stats, row| {
            if let ReviewRow::Changed { left, right } = row {
                stats.added += u32::from(right.is_some());
                stats.removed += u32::from(left.is_some());
            }
            stats
        })
}

#[cfg(test)]
mod tests {
    use super::{
        attach_preview_highlights, build_document_from_changes, origin_row, origin_scroll,
        patch_rows, LineKind, PatchLine, PatchRow,
    };
    use crate::{
        display_map::syntax_theme::SyntaxStyles,
        review_session::{DiffDocument, ReviewChunkId},
        test_fixture::commit_preview::{alpha_scope, two_files},
        theme::Theme,
        workspace::diff::{BaseHighlightCache, BaseHighlightMemo},
    };
    use std::{
        iter,
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };
    use stoat_language::{structural_diff::TreeCache, LanguageRegistry};

    /// A preview parses each file's base twice, once for the changeset diff
    /// and once for the left column's colors, which is 4 ms twice on a large
    /// file. One memo serves both.
    ///
    /// Two things have to hold. The base call must reach the memo, which an
    /// empty one filling by that call alone shows. The buffer call must not,
    /// since the diff files left sides only and a buffer tree there evicts a
    /// base the files behind it read.
    #[test]
    fn a_preview_parses_each_base_once() {
        let langs = LanguageRegistry::standard();
        let styles = SyntaxStyles::from_theme(&Theme::empty());
        let cache: BaseHighlightCache = Arc::new(Mutex::new(BaseHighlightMemo::default()));
        let memo_len =
            |doc: &DiffDocument| doc.tree_cache.lock().expect("tree memo poisoned").len();

        let changes = vec![
            (
                PathBuf::from("a.rs"),
                "fn a() {}\n".into(),
                "fn a() { 1 }\n".into(),
            ),
            (
                PathBuf::from("b.rs"),
                "fn b() {}\n".into(),
                "fn b() { 2 }\n".into(),
            ),
        ];
        let mut doc = build_document_from_changes(&langs, Path::new("/work"), changes)
            .expect("two changed files build a document");
        assert_eq!(memo_len(&doc), 2, "the diff files one base per file");

        // A fresh memo, so what the highlight pass files is what this counts.
        doc.tree_cache = TreeCache::default();
        attach_preview_highlights(&mut doc, &styles, &cache);
        assert_eq!(
            memo_len(&doc),
            2,
            "the base side goes through the memo and the buffer side does not",
        );
    }

    /// Each chunk carries the Scope of its first changed line. A change inside
    /// a function names the function, a removal names it from the parent's
    /// text, and a change at the top level names nothing. A changed line that
    /// opens a function inside an impl names both, since the chain reads the
    /// line's first non-blank byte.
    #[test]
    fn each_chunk_carries_the_scope_of_its_first_change() {
        let changes = vec![
            (
                PathBuf::from("a.rs"),
                "fn alpha() {\n    1;\n}\n".into(),
                "fn alpha() {\n    2;\n}\n".into(),
            ),
            (
                PathBuf::from("b.rs"),
                "// head\nfn beta() {\n    1;\n    2;\n}\n".into(),
                "// head\nfn beta() {\n    1;\n}\n".into(),
            ),
            (PathBuf::from("c.rs"), "// one\n".into(), "// two\n".into()),
            (
                PathBuf::from("d.rs"),
                "impl A {\n    fn gamma() {}\n}\n".into(),
                "impl A {\n    fn gamma() { 1 }\n}\n".into(),
            ),
        ];
        let doc =
            build_document_from_changes(&LanguageRegistry::standard(), Path::new("/work"), changes)
                .expect("four changed files build a document");

        let scopes: Vec<Option<Vec<String>>> = doc
            .files
            .iter()
            .map(|file| {
                doc.chunks[&file.chunks[0]].scope.as_ref().map(|scope| {
                    scope
                        .segments
                        .iter()
                        .map(|segment| format!("{:?} {}", segment.keyword, segment.name))
                        .collect()
                })
            })
            .collect();
        let chain = |segments: &[&str]| Some(segments.iter().map(|s| s.to_string()).collect());
        assert_eq!(
            scopes,
            [
                chain(&["Some(\"fn\") alpha"]),
                chain(&["Some(\"fn\") beta"]),
                None,
                chain(&["Some(\"impl\") A", "Some(\"fn\") gamma"]),
            ],
        );
    }

    /// The rows of a document of two files, the first with two hunks 20 lines
    /// apart and the second a new file. Each file opens with its header, a fold
    /// counts the lines above each hunk of the first file and carries the
    /// hunk's Scope, and a changed line lists its removed side above its added
    /// sides.
    #[test]
    fn patch_rows_lay_out_each_file_as_a_unified_diff() {
        let doc = two_files();
        let [first, second] = [doc.files[0].chunks[0], doc.files[0].chunks[1]];
        let new_file = doc.files[1].chunks[0];
        let lines = |chunk, rows: &[(Option<u32>, Option<u32>, LineKind, usize)]| {
            rows.iter()
                .map(|&(old, new, kind, row)| line(0, chunk, row, old, new, kind))
                .collect::<Vec<_>>()
        };
        use LineKind::{Added, Context, Removed};

        let want = [
            vec![
                PatchRow::Header { file: 0 },
                PatchRow::Fold {
                    hidden: 1,
                    scope: Some(Arc::new(alpha_scope())),
                },
            ],
            lines(
                first,
                &[
                    (Some(2), Some(2), Context, 0),
                    (Some(3), Some(3), Context, 1),
                    (Some(4), Some(4), Context, 2),
                    (Some(5), None, Removed, 3),
                    (None, Some(5), Added, 3),
                    (None, Some(6), Added, 4),
                    (Some(6), Some(7), Context, 5),
                    (Some(7), Some(8), Context, 6),
                    (Some(8), Some(9), Context, 7),
                ],
            ),
            vec![PatchRow::Fold {
                hidden: 20,
                scope: None,
            }],
            lines(
                second,
                &[
                    (Some(29), Some(30), Context, 0),
                    (Some(30), Some(31), Context, 1),
                    (Some(31), Some(32), Context, 2),
                    (Some(32), None, Removed, 3),
                    (None, Some(33), Added, 3),
                    (Some(33), Some(34), Context, 4),
                    (Some(34), Some(35), Context, 5),
                    (Some(35), Some(36), Context, 6),
                ],
            ),
            vec![
                PatchRow::Header { file: 1 },
                line(1, new_file, 0, None, Some(1), Added),
            ],
        ]
        .concat();
        assert_eq!(patch_rows(&doc), want);
    }

    /// The origin row is the line row of the origin's file whose commit number
    /// is the origin's line plus one. A line that no hunk shows has none.
    #[test]
    fn origin_row_finds_the_line_by_its_commit_number() {
        let doc = two_files();
        let rows = patch_rows(&doc);
        let find = |path: &str, line| origin_row(&doc, &rows, Path::new(path), line);
        assert_eq!(
            [
                find("a.txt", 5),
                find("b.txt", 0),
                find("a.txt", 20),
                find("b.txt", 4)
            ],
            [Some(7), Some(21), None, None],
        );
    }

    /// The first scroll tops the body with the nearest header above the origin
    /// when the origin then shows, and otherwise puts the origin a third of the
    /// way down the body.
    #[test]
    fn origin_scroll_tops_the_header_or_thirds_the_origin() {
        let fold = || PatchRow::Fold {
            hidden: 1,
            scope: None,
        };
        let rows: Vec<PatchRow> = [
            PatchRow::Header { file: 0 },
            fold(),
            PatchRow::Header { file: 1 },
        ]
        .into_iter()
        .chain(iter::repeat_with(fold).take(70))
        .collect();
        assert_eq!(
            [
                origin_scroll(&rows, 11, 40),
                origin_scroll(&rows, 41, 40),
                origin_scroll(&rows, 42, 40),
                origin_scroll(&rows, 62, 40),
            ],
            [2, 2, 29, 49],
        );
    }

    fn line(
        file: usize,
        chunk: ReviewChunkId,
        row: usize,
        old: Option<u32>,
        new: Option<u32>,
        kind: LineKind,
    ) -> PatchRow {
        PatchRow::Line(PatchLine {
            file,
            old,
            new,
            kind,
            chunk,
            row,
        })
    }
}
