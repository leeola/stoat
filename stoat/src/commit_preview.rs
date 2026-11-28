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
    display_map::{syntax_theme::SyntaxStyles, FoldEnd, FoldScope, ScopeMark},
    host::{BlameCommit, CommitInfo, GitRepo},
    keymap::Keymap,
    keymap_state::{Flags, StoatKeymapState},
    lsp::pending::Pending,
    render::commit_patch::{self, PatchRow},
    review::ReviewFileInput,
    review_session::DiffDocument,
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
pub(crate) struct PreviewOrigin {
    /// The repo-relative path the blamed file has in the commit.
    pub(crate) path: PathBuf,
    /// The 0-based line the blamed line has in the commit's version of the
    /// file.
    pub(crate) line: u32,
    /// The pane's file name and the cursor's 1-based line, which the ring's
    /// label reads.
    pub(crate) label: String,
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
    pub(crate) origin: PreviewOrigin,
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
pub(crate) struct PreviewHighlights {
    pub(crate) styles: SyntaxStyles,
    pub(crate) cache: BaseHighlightCache,
    pub(crate) enabled: bool,
}

impl PreviewHighlights {
    /// Read what a preview build needs off `stoat`.
    pub(crate) fn from_stoat(stoat: &Stoat) -> Self {
        Self {
            styles: stoat.syntax_styles.clone(),
            cache: stoat.base_highlights_cache.clone(),
            enabled: stoat.syntax_highlight,
        }
    }

    /// Bake both sides' spans into `session`, or nothing when highlighting is
    /// off.
    pub(crate) fn attach(&self, doc: &mut DiffDocument) {
        if !self.enabled {
            return;
        }
        attach_preview_highlights(doc, &self.styles, &self.cache);
    }
}

/// Open the preview on `commit` and start the build of its patch.
///
/// The preview puts the pane in normal mode, where the preview's keys bind.
/// Its first paint with the patch scrolls to `origin`'s line. Outside a
/// repository with a working tree it opens nothing.
pub(crate) fn open(stoat: &mut Stoat, commit: BlameCommit, origin: PreviewOrigin) {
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
pub(crate) fn reload(stoat: &mut Stoat) {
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
pub(crate) fn pump(stoat: &mut Stoat) -> bool {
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
        None => loaded
            .document
            .as_ref()
            .map_or((0, 0, 0), commit_patch::patch_summary),
    });
    preview.rows = loaded
        .document
        .as_ref()
        .map(commit_patch::patch_rows)
        .unwrap_or_default();
    preview.origin_row = loaded
        .document
        .as_ref()
        .filter(|_| preview.parent == 0)
        .and_then(|doc| {
            commit_patch::origin_row(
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
pub(crate) fn scroll_by(stoat: &mut Stoat, rows: i32) -> UpdateEffect {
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
pub(crate) fn hop_file(stoat: &mut Stoat, forward: bool) -> UpdateEffect {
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
pub(crate) fn next_parent(stoat: &mut Stoat) -> UpdateEffect {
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
pub(crate) fn close(stoat: &mut Stoat) -> UpdateEffect {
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
/// [`spawn_commit_log_load`] describes. It fires on a failed tree read too,
/// since the pump has a pending handle to clear either way.
///
/// [`spawn_commit_log_load`]: crate::action_handlers::commits::spawn_commit_log_load
pub(crate) fn spawn_commit_preview_load(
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
pub(crate) fn changed_or_whole(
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
pub(crate) fn build_document_from_changes(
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

#[cfg(test)]
mod tests {
    use super::{attach_preview_highlights, build_document_from_changes};
    use crate::{
        display_map::syntax_theme::SyntaxStyles,
        review_session::DiffDocument,
        theme::Theme,
        workspace::diff::{BaseHighlightCache, BaseHighlightMemo},
    };
    use std::{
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
}
