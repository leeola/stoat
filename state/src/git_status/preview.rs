//! The patch of the status panel's selected row, built off the run loop.
//!
//! A diff costs too much to build on a key press, so the panel builds it on the
//! blocking pool, as the commit picker builds its patches. A build belongs to
//! the read whose rows it was built from and to the row it was built for, and a
//! patch shows only while both still hold.

use super::{GitStatusPanel, Note, RowKind, SectionKind};
use crate::{
    app::Stoat,
    commit_list::Preview,
    commit_preview::{build_document_from_changes, PreviewHighlights},
    file_content,
    host::ConflictedFile,
    lsp::pending::Pending,
    rebase::RebasePause,
    review_session::DiffDocument,
};
use std::{
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat_language::LanguageRegistry;
use stoat_scheduler::Task;
use stoat_text::LineEnding;

/// One side of a row's patch, a text the row compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchSide {
    /// The file as HEAD holds it.
    Head,
    /// The file as the index holds it.
    Index,
    /// The file as it sits in the working tree.
    WorkingTree,
    /// No text, the base of a file git does not track.
    Empty,
    /// Our side of a file that a rebase's conflict pause holds.
    Ours,
    /// Their side of a file that a rebase's conflict pause holds.
    Theirs,
}

impl PatchSide {
    /// The side's word in the caption over the patch, such as `HEAD` or
    /// `tree`.
    ///
    /// The working tree reads `tree`, so an unstaged row's sides, `index` and
    /// `tree`, take no more cells than a staged row's `HEAD` and `index`. The
    /// narrowest patch then keeps room in its caption for the file's name.
    pub fn label(self) -> &'static str {
        match self {
            Self::Head => "HEAD",
            Self::Index => "index",
            Self::WorkingTree => "tree",
            Self::Empty => "empty",
            Self::Ours => "ours",
            Self::Theirs => "theirs",
        }
    }
}

/// The selected row's patch and the build that makes it.
#[derive(Default)]
pub struct StatusPreview {
    /// The read count and the row the patch was built for, or `None` with no
    /// row selected.
    key: Option<(u64, usize)>,
    /// The built patch, `None` while it builds and `Some(None)` for a row whose
    /// two sides hold the same text.
    document: Option<Option<Arc<DiffDocument>>>,
    /// The rows the patch scrolls down by.
    pub scroll: usize,
    load: Pending<Option<DiffDocument>>,
}

impl fmt::Debug for StatusPreview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StatusPreview")
            .field("key", &self.key)
            .field("scroll", &self.scroll)
            .finish_non_exhaustive()
    }
}

impl SectionKind {
    /// The base side and the new side that a row of this section diffs.
    ///
    /// A conflicted file compares HEAD with the working tree's markers, a staged
    /// file HEAD with the index, and an unstaged file the index with the working
    /// tree. An untracked file has no base, so all of it reads as added.
    pub fn patch_sides(self) -> (PatchSide, PatchSide) {
        match self {
            Self::Conflicted => (PatchSide::Head, PatchSide::WorkingTree),
            Self::Staged => (PatchSide::Head, PatchSide::Index),
            Self::Unstaged => (PatchSide::Index, PatchSide::WorkingTree),
            Self::Untracked => (PatchSide::Empty, PatchSide::WorkingTree),
        }
    }
}

impl GitStatusPanel {
    /// The read count and the selected row, which the patch on show must have
    /// been built for, or `None` with no row selected.
    pub fn preview_key(&self) -> Option<(u64, usize)> {
        self.selected_row().map(|_| (self.reads, self.selected))
    }

    /// The base side and the new side of the selected row's patch, or `None`
    /// with no row selected.
    ///
    /// A row of a rebase's conflict pause diffs our side against theirs, which
    /// is what its resolution weighs, whatever section lists it. Once it took
    /// ours, the patch reads our side against itself and holds no change.
    pub fn preview_sides(&self) -> Option<(PatchSide, PatchSide)> {
        let (kind, row) = self.selected_row()?;
        Some(match (row.from_pause, row.note) {
            (false, _) => kind.patch_sides(),
            (true, Note::TookOurs) => (PatchSide::Ours, PatchSide::Ours),
            (true, _) => (PatchSide::Ours, PatchSide::Theirs),
        })
    }

    /// The selected row's patch, [`Preview::Unbuilt`] until a build for the
    /// current read and row lands.
    pub fn preview(&self) -> Preview<'_> {
        if self.preview.key != self.preview_key() {
            return Preview::Unbuilt;
        }
        match &self.preview.document {
            None => Preview::Unbuilt,
            Some(None) => Preview::Empty,
            Some(Some(document)) => Preview::Built(document),
        }
    }

    /// The selected row's patch, as [`Self::preview`] answers it, and the rows
    /// it scrolls down by.
    ///
    /// The two borrow apart, so a paint that clamps the scroll to the patch's
    /// rows reads the patch while it writes the scroll.
    pub fn preview_parts(&mut self) -> (Preview<'_>, &mut usize) {
        let current = self.preview.key == self.preview_key();
        let StatusPreview {
            document, scroll, ..
        } = &mut self.preview;
        let preview = match document {
            Some(Some(document)) if current => Preview::Built(document),
            Some(None) if current => Preview::Empty,
            _ => Preview::Unbuilt,
        };
        (preview, scroll)
    }

    /// Move the patch's scroll by `rows`, down for a positive count.
    ///
    /// The scroll stops at the patch's top here, and the paint clamps it to
    /// the patch's last page.
    pub fn scroll_preview(&mut self, rows: isize) {
        self.preview.scroll = self.preview.scroll.saturating_add_signed(rows);
    }

    /// File `document` as the patch of the current read and row, as a build
    /// that landed would.
    #[cfg(any(test, feature = "test-support"))]
    pub fn show_patch(&mut self, document: Option<DiffDocument>) {
        self.preview = StatusPreview {
            key: self.preview_key(),
            document: Some(document.map(Arc::new)),
            ..StatusPreview::default()
        };
    }
}

/// Start the build of the selected row's patch once the row or the read it
/// belongs to moves, and file the patch when its build lands.
///
/// Answers whether it started a build or filed a patch, which a settle reads as
/// progress, and `false` on every other pass. A build whose row the selection
/// left still runs to its end, and nothing reads what it built.
pub fn pump_preview(stoat: &mut Stoat) -> bool {
    let Some(panel) = stoat.git_status.as_ref() else {
        return false;
    };
    let target = panel.preview_key();
    let mut progress = false;
    if panel.preview.key != target {
        let task = start_load(stoat);
        let Some(panel) = stoat.git_status.as_mut() else {
            return false;
        };
        panel.preview = StatusPreview {
            key: target,
            ..StatusPreview::default()
        };
        match task {
            Some(task) => panel.preview.load.arm(task),
            None => panel.preview.document = target.map(|_| None),
        }
        progress = true;
    }

    let Some(panel) = stoat.git_status.as_mut() else {
        return progress;
    };
    if let Some(document) = panel.preview.load.poll(&stoat.redraw_notify) {
        panel.preview.document = Some(document.map(Arc::new));
        progress = true;
    }
    progress
}

/// Spawn the build of the selected row's patch on the blocking pool, or `None`
/// with no row selected.
///
/// The build reads the row's two sides off the repository and the working tree.
/// A renamed row reads its base at its rename source, since its own path holds
/// no blob there. A side that cannot be read is empty, and a repository that
/// cannot be found builds no patch.
///
/// A row of a rebase's conflict pause reads its two sides off the pause before
/// the build starts, since the pause holds them in memory where no repository
/// read finds them. A pause that holds no such file starts no build.
fn start_load(stoat: &Stoat) -> Option<Task<Option<DiffDocument>>> {
    let panel = stoat.git_status.as_ref()?;
    let (_, row) = panel.selected_row()?;
    let (base_side, new_side) = panel.preview_sides()?;
    let registry = stoat.language_registry.clone();
    let highlights = PreviewHighlights::from_stoat(stoat);

    if row.from_pause {
        let root = &panel.model.as_ref()?.root;
        let file = pause_file(stoat, root, &row.path)?;
        let text = |side: PatchSide| {
            let held = match side {
                PatchSide::Ours => file.ours.as_deref(),
                PatchSide::Theirs => file.theirs.as_deref(),
                PatchSide::Head | PatchSide::Index | PatchSide::WorkingTree | PatchSide::Empty => {
                    None
                },
            };
            held.map(|text| LineEnding::normalize(text).into_owned())
                .unwrap_or_default()
        };
        let change = (file.path.clone(), text(base_side), text(new_side));
        let workdir = root.clone();
        return Some(
            stoat
                .executor
                .spawn_blocking(move || build_patch(&registry, &workdir, change, &highlights)),
        );
    }

    let path = row.path.clone();
    let renamed = row.kind == RowKind::Renamed;
    let git = stoat.git_host.clone();
    let root = stoat.active_workspace().git_root.clone();
    let fs = stoat.fs_host.clone();
    Some(stoat.executor.spawn_blocking(move || {
        let repo = git.discover(&root)?;
        let workdir = repo.workdir()?;
        let base_path = match renamed {
            true => repo.rename_source(&path).unwrap_or_else(|| path.clone()),
            false => path.clone(),
        };
        let read = |side: PatchSide, at: &Path| {
            match side {
                PatchSide::Head => repo.head_content(at),
                PatchSide::Index => repo.index_content(at),
                PatchSide::WorkingTree => file_content::read_string_via_host(&*fs, at)
                    .ok()
                    .map(|text| LineEnding::normalize(&text).into_owned()),
                PatchSide::Empty | PatchSide::Ours | PatchSide::Theirs => None,
            }
            .unwrap_or_default()
        };
        let base = read(base_side, &base_path);
        let new = read(new_side, &path);

        let rel = path.strip_prefix(&workdir).unwrap_or(&path).to_path_buf();
        build_patch(&registry, &workdir, (rel, base, new), &highlights)
    }))
}

/// The patch of `change`, its repository-relative path, its base text, and its
/// new text, with the theme's syntax colors attached, or `None` when the two
/// texts are equal.
fn build_patch(
    registry: &LanguageRegistry,
    workdir: &Path,
    change: (PathBuf, String, String),
    highlights: &PreviewHighlights,
) -> Option<DiffDocument> {
    let mut document = build_document_from_changes(registry, workdir, vec![change])?;
    highlights.attach(&mut document);
    Some(document)
}

/// The file of the rebase's conflict pause that a row at `path` lists, or
/// `None` once the pause holds no such file.
///
/// The pause names its files relative to the repository, and the panel's read
/// joined each pause row's path to the model's `root`.
fn pause_file<'a>(stoat: &'a Stoat, root: &Path, path: &Path) -> Option<&'a ConflictedFile> {
    let pause = stoat
        .active_workspace()
        .rebase_active
        .as_ref()?
        .pause
        .as_ref()?;
    let RebasePause::Conflict { files, .. } = pause else {
        return None;
    };
    files.iter().find(|file| root.join(&file.path) == path)
}

#[cfg(test)]
mod tests {
    use super::PatchSide;
    use crate::{
        commit_list::Preview,
        git_status::{
            Divergence, FileRow, GitStatusModel, GitStatusPanel, LineCount, Note, RowKind, Section,
            SectionKind,
        },
        review_session::DiffDocument,
    };
    use std::path::PathBuf;

    /// A model of one `kind` section holding `rows`.
    fn model(kind: SectionKind, rows: Vec<FileRow>) -> GitStatusModel {
        GitStatusModel {
            root: PathBuf::from("/repo"),
            branch: None,
            divergence: Divergence::Unknown,
            upstream: String::new(),
            op: None,
            sections: vec![Section { kind, rows }],
        }
    }

    /// A modified row of `name` with `note`, which `from_pause` lists off a
    /// rebase's conflict pause.
    fn row(name: &str, note: Note, from_pause: bool) -> FileRow {
        FileRow {
            path: PathBuf::from("/repo").join(name),
            kind: RowKind::Modified,
            note,
            lines: LineCount::default(),
            also_in: None,
            from_pause,
        }
    }

    /// A row diffs its section's two sides. A row of a rebase's conflict pause
    /// diffs our side against theirs in either section, and our side against
    /// itself once it took ours.
    #[test]
    fn each_section_names_the_two_sides_its_patch_compares() {
        let pause = |kind, note| {
            let mut panel = GitStatusPanel::default();
            panel.land(model(kind, vec![row("a.rs", note, true)]));
            panel.preview_sides()
        };
        assert_eq!(
            (
                [
                    SectionKind::Conflicted,
                    SectionKind::Staged,
                    SectionKind::Unstaged,
                    SectionKind::Untracked,
                ]
                .map(SectionKind::patch_sides),
                [
                    pause(SectionKind::Conflicted, Note::Open { open: 1, total: 1 }),
                    pause(SectionKind::Staged, Note::TookOurs),
                    pause(SectionKind::Staged, Note::TookTheirs),
                ],
            ),
            (
                [
                    (PatchSide::Head, PatchSide::WorkingTree),
                    (PatchSide::Head, PatchSide::Index),
                    (PatchSide::Index, PatchSide::WorkingTree),
                    (PatchSide::Empty, PatchSide::WorkingTree),
                ],
                [
                    Some((PatchSide::Ours, PatchSide::Theirs)),
                    Some((PatchSide::Ours, PatchSide::Ours)),
                    Some((PatchSide::Ours, PatchSide::Theirs)),
                ],
            ),
        );
    }

    /// A patch shows while its read holds the row it was built for, and not
    /// once the selection leaves the row or another read lands.
    #[test]
    fn a_patch_shows_only_for_the_read_and_the_row_it_was_built_for() {
        let model = model(
            SectionKind::Unstaged,
            vec![
                row("a.rs", Note::None, false),
                row("b.rs", Note::None, false),
            ],
        );
        let shown = |panel: &GitStatusPanel| match panel.preview() {
            Preview::Unbuilt => "unbuilt",
            Preview::Empty => "empty",
            Preview::Built(_) => "built",
        };
        let mut panel = GitStatusPanel::default();
        panel.land(model.clone());
        panel.show_patch(Some(DiffDocument::default()));

        let at_once = shown(&panel);
        panel.step(1);
        let moved = shown(&panel);
        panel.step(-1);
        let back = shown(&panel);
        panel.land(model);
        assert_eq!(
            [at_once, moved, back, shown(&panel)],
            ["built", "unbuilt", "built", "unbuilt"],
        );
    }
}
