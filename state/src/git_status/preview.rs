//! The stacks of the status panel, built off the run loop.
//!
//! A diff costs too much to build on a key press, so the panel builds its
//! stacks on the blocking pool, as the commit picker builds its patches. The
//! stack of every listed row belongs to the read whose rows it was built from,
//! and the files view's stack of the selected row to that read and that row.

use super::{
    stack::{
        SideText, StackEntry, StackRows, StackWindow, StatusStack, FILE_CONTEXT, STACK_CONTEXT,
        STACK_SIDE_MAX_BYTES,
    },
    FileRow, GitStatusPanel, Note, RowKind, SectionKind, StatusView,
};
use crate::{
    app::Stoat,
    commit_preview::PreviewHighlights,
    file_content,
    host::{ConflictedFile, FsHost, GitRepo},
    lsp::pending::Pending,
    rebase::RebasePause,
};
use std::{
    fmt, io,
    path::{Path, PathBuf},
    sync::Arc,
};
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

/// The stack of every listed row and the build that makes it.
///
/// The stack follows the selection, its window starting at the selected row's
/// File Header, until a free scroll detaches it. A free scroll of a current
/// stack selects the file at the stack's first row, while the window stays on
/// the scroll. A new read's build leaves the last read's stack on show until
/// it lands.
#[derive(Default)]
pub struct StackState {
    /// The read count of the last build armed, which the stack on show was
    /// built for once no build runs, or `None` before a build and with no row
    /// listed.
    key: Option<u64>,
    /// The last stack built, which stays on show while a newer read's builds.
    stack: Option<Arc<StatusStack>>,
    /// The first row a detached stack shows.
    pub scroll: usize,
    /// Whether a free scroll holds the window at [`Self::scroll`] rather than
    /// at the selected row's File Header.
    pub detached: bool,
    load: Pending<StatusStack>,
}

impl fmt::Debug for StackState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StackState")
            .field("key", &self.key)
            .field("scroll", &self.scroll)
            .field("detached", &self.detached)
            .finish_non_exhaustive()
    }
}

/// The files view's stack of the selected row and the build that makes it.
///
/// It reads one file with [`FILE_CONTEXT`] lines around each change, so it
/// stands apart from the stack of every listed row, which Tab shows again at
/// once. A build belongs to the read and the row it was built for, and a new
/// one drops the last file's stack, so the pane never shows another row's
/// file under the selected row's caption.
#[derive(Default)]
pub struct FileStack {
    /// The read count and the selected row of the last build armed, or `None`
    /// before a build and with no row selected.
    key: Option<(u64, usize)>,
    stack: Option<Arc<StatusStack>>,
    /// The first row the files view shows.
    pub scroll: usize,
    load: Pending<StatusStack>,
}

impl fmt::Debug for FileStack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileStack")
            .field("key", &self.key)
            .field("scroll", &self.scroll)
            .finish_non_exhaustive()
    }
}

/// The stack on show and whether it belongs to the current read.
///
/// A new read leaves the last read's stack on show while its own builds, and
/// that stack's files follow the last read's rows, not the current ones. A
/// caller that maps the selection onto the stack reads `current` first.
#[derive(Clone, Copy)]
pub struct ShownStack<'a> {
    pub stack: &'a Arc<StatusStack>,
    /// Whether the stack was built for the current read, with no build of a
    /// newer one running.
    pub current: bool,
}

/// What the rows on show were built from, which a cache of their paint keys
/// on.
///
/// The changes view's rows come from the stack of a read, current or stale,
/// and the files view's from the selected row's file of the current read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RowSource {
    pub view: StatusView,
    /// The read the rows were built for.
    pub read: u64,
    /// The row whose file the files view shows, and 0 in the changes view.
    pub row: usize,
    /// Whether the rows belong to the current read.
    pub current: bool,
}

/// The rows the view on show holds and the window of them a pane shows.
pub struct ShownRows<'a> {
    pub stack: &'a Arc<StatusStack>,
    pub window: StackWindow,
    /// The file whose File Header carries the focus edge, the selected row's on
    /// a current stack of the changes view, and none in the files view.
    pub focus: Option<usize>,
    pub source: RowSource,
}

/// Which of the panel's rows a stack build reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowPick {
    /// Every row the sections list, in list order.
    All,
    /// The row at this index into the rows the sections list, alone.
    Only(usize),
}

/// One row a stack build reads, with where its two sides' texts come from.
struct RowRead {
    section: SectionKind,
    kind: RowKind,
    sides: (PatchSide, PatchSide),
    path: PathBuf,
    source: SideSource,
}

/// Where a stack build reads a row's two sides.
enum SideSource {
    /// The base and the new text a rebase's conflict pause holds in memory,
    /// where no repository read finds them.
    Held(String, String),
    /// The repository and the working tree, with a `renamed` row's base at
    /// its rename source.
    Repo { renamed: bool },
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
    /// The base side and the new side of the selected row's patch, as
    /// [`row_sides`] gives them, or `None` with no row selected.
    pub fn preview_sides(&self) -> Option<(PatchSide, PatchSide)> {
        let (kind, row) = self.selected_row()?;
        Some(row_sides(kind, row))
    }

    /// The read count that the stack on show must have been built for, or
    /// `None` with no row listed.
    pub fn stack_key(&self) -> Option<u64> {
        self.rows().next().map(|_| self.reads)
    }

    /// The stack on show, the last read's while the current read's builds.
    pub fn stack(&self) -> Option<ShownStack<'_>> {
        let stack = self.stack.stack.as_ref()?;
        let current = self.stack.key == self.stack_key() && !self.stack.load.is_pending();
        Some(ShownStack { stack, current })
    }

    /// The stack on show and the window of it that a pane showing `rows`
    /// shows.
    ///
    /// The window starts at the selected row's File Header while a current
    /// stack follows the selection, and at the held scroll once a free scroll
    /// takes it off the selection. A stale stack holds the scroll too, since
    /// its files follow the last read's rows.
    pub fn stack_window(&self, rows: StackRows) -> Option<(ShownStack<'_>, StackWindow)> {
        let shown = self.stack()?;
        let want = match self.stack.detached || !shown.current {
            true => self.stack.scroll,
            false => self.selected_header(shown.stack),
        };
        Some((shown, shown.stack.window_over(want, rows)))
    }

    /// The read count and the selected row that the files view's stack must
    /// have been built for, or `None` with no row selected.
    pub fn file_key(&self) -> Option<(u64, usize)> {
        self.selected_row().map(|_| (self.reads, self.selected))
    }

    /// The files view's stack of the selected row, while it was built for the
    /// current read and that row.
    pub fn file_stack(&self) -> Option<&Arc<StatusStack>> {
        self.file
            .stack
            .as_ref()
            .filter(|_| self.file.key == self.file_key())
    }

    /// The stack the view on show holds and what it was built from, or `None`
    /// until the view's stack lands.
    pub fn shown_stack(&self) -> Option<(&Arc<StatusStack>, RowSource)> {
        match self.view {
            StatusView::Changes => self.stack().map(|shown| {
                let source = RowSource {
                    view: StatusView::Changes,
                    read: self.stack.key.unwrap_or(0),
                    row: 0,
                    current: shown.current,
                };
                (shown.stack, source)
            }),
            StatusView::Files => self.file_stack().map(|stack| {
                let source = RowSource {
                    view: StatusView::Files,
                    read: self.reads,
                    row: self.selected,
                    current: true,
                };
                (stack, source)
            }),
        }
    }

    /// The rows the view on show holds and the window of them that a pane
    /// showing `rows` shows.
    ///
    /// The changes view's window is [`Self::stack_window`]'s, and its focus
    /// edge stands on the selected row's File Header of a current stack. The
    /// files view's window is the page of the selected file from its held
    /// scroll over the whole pane's rows, with no focus edge and no row over
    /// the stack.
    pub fn shown_rows(&self, rows: StackRows) -> Option<ShownRows<'_>> {
        let (stack, source) = self.shown_stack()?;
        let (window, focus) = match self.view {
            StatusView::Changes => {
                let (_, window) = self.stack_window(rows)?;
                (window, source.current.then_some(self.selected))
            },
            StatusView::Files => (stack.page_window(self.file.scroll, rows.whole), None),
        };
        Some(ShownRows {
            stack,
            window,
            focus,
            source,
        })
    }

    /// Scroll the stack by `rows`, down for a positive count, which takes it
    /// off the selection.
    ///
    /// A current stack that follows the selection scrolls on from the selected
    /// row's File Header, where its window stands, and a stale one from the
    /// held scroll, where its window stands. The scroll stops at the stack's
    /// top here, and the window holds it to the stack's last page.
    ///
    /// A free scroll of a current stack selects the file at the stack's first
    /// row, while the window stays on the scroll. A stale stack moves no
    /// selection, since its files follow the last read's rows.
    pub fn scroll_stack(&mut self, rows: isize) {
        if !self.stack.detached {
            self.stack.scroll = match self.stack() {
                Some(shown) if shown.current => self.selected_header(shown.stack),
                Some(_) => self.stack.scroll,
                None => 0,
            };
            self.stack.detached = true;
        }
        self.stack.scroll = self.stack.scroll.saturating_add_signed(rows);

        // A scroll past the window's stop reads the last file, which the
        // clamped window shows too, since the stop is never above the last
        // file's header.
        let file = self
            .stack()
            .filter(|shown| shown.current)
            .map(|shown| shown.stack.file_at(self.stack.scroll));
        if let Some(file) = file {
            self.selected = file;
        }
    }

    /// Scroll the view on show by `rows`, down for a positive count.
    ///
    /// The changes view scrolls as [`Self::scroll_stack`] does, off the
    /// selection. The files view scrolls its file, and a paint holds the
    /// scroll to the file's last page.
    pub fn scroll_shown(&mut self, rows: isize) {
        match self.view {
            StatusView::Changes => self.scroll_stack(rows),
            StatusView::Files => self.file.scroll = self.file.scroll.saturating_add_signed(rows),
        }
    }

    /// Hold `scroll` as the first row of the view on show, as a paint of its
    /// window found it.
    pub fn hold_scroll(&mut self, scroll: usize) {
        match self.view {
            StatusView::Changes => self.stack.scroll = scroll,
            StatusView::Files => self.file.scroll = scroll,
        }
    }

    /// Put the stack back on the selection, so its window starts at the
    /// selected row's File Header.
    pub fn follow_selection(&mut self) {
        self.stack.detached = false;
    }

    /// Drop the stack on show and the read it was built for, so the next pump
    /// builds it again, and the files view's stack with it.
    ///
    /// The free scroll and whether the stack follows the selection stay.
    pub fn invalidate_stack(&mut self) {
        self.stack.key = None;
        self.stack.stack = None;
        self.file = FileStack::default();
    }

    /// File `stack` as the stack of the current read, as a build that landed
    /// would.
    #[cfg(any(test, feature = "test-support"))]
    pub fn show_stack(&mut self, stack: StatusStack) {
        self.stack.key = self.stack_key();
        self.stack.stack = Some(Arc::new(stack));
    }

    /// File `stack` as the files view's stack of the current read and the
    /// selected row, from its top, as a build that landed would.
    #[cfg(any(test, feature = "test-support"))]
    pub fn show_file(&mut self, stack: StatusStack) {
        self.file = FileStack {
            key: self.file_key(),
            stack: Some(Arc::new(stack)),
            ..FileStack::default()
        };
    }

    /// The row of `stack` that holds the selected row's File Header.
    fn selected_header(&self, stack: &StatusStack) -> usize {
        stack.headers.get(self.selected).copied().unwrap_or(0)
    }
}

/// The base side and the new side that `row`, listed in a section of `kind`,
/// diffs.
///
/// A row of a rebase's conflict pause diffs our side against theirs, which is
/// what its resolution weighs, whatever section lists it. Once it took ours,
/// it reads our side against itself and holds no change.
pub fn row_sides(kind: SectionKind, row: &FileRow) -> (PatchSide, PatchSide) {
    match (row.from_pause, row.note) {
        (false, _) => kind.patch_sides(),
        (true, Note::TookOurs) => (PatchSide::Ours, PatchSide::Ours),
        (true, _) => (PatchSide::Ours, PatchSide::Theirs),
    }
}

/// Pump the panel's stacks, the stack of every listed row and the files
/// view's stack of the selected row.
///
/// Answers whether either started a build or filed a stack, which a settle
/// reads as progress, and `false` on every other pass.
pub fn pump_preview(stoat: &mut Stoat) -> bool {
    pump_stack(stoat) | pump_file(stoat)
}

/// Start the build of the stack once the read it belongs to moves, and file
/// the stack when its build lands.
///
/// Answers whether it started a build or filed a stack. The stack holds every
/// row, so a selection move starts no build, and the last read's stack stays
/// on show while a build runs. With no row listed it drops the stack and clears
/// a build in flight, which would otherwise land as the stack of the empty
/// read.
fn pump_stack(stoat: &mut Stoat) -> bool {
    let Some(panel) = stoat.git_status.as_ref() else {
        return false;
    };
    let target = panel.stack_key();
    let mut progress = false;
    if panel.stack.key != target {
        let task = spawn_stack(stoat, RowPick::All, STACK_CONTEXT);
        let Some(panel) = stoat.git_status.as_mut() else {
            return false;
        };
        panel.stack.key = target;
        match task {
            Some(task) => panel.stack.load.arm(task),
            None => {
                panel.stack.load.clear();
                panel.stack.stack = None;
            },
        }
        progress = true;
    }

    let Some(panel) = stoat.git_status.as_mut() else {
        return progress;
    };
    if let Some(stack) = panel.stack.load.poll(&stoat.redraw_notify) {
        panel.stack.stack = Some(Arc::new(stack));
        progress = true;
    }
    progress
}

/// Start the build of the files view's stack once the read or the selected
/// row moves while the files view is on, and file the stack when its build
/// lands.
///
/// Answers whether it started a build or filed a stack. A new build starts
/// its file at the top and drops the last file's stack, so the pane reads
/// `loading diff...` until it lands. The changes view builds no file stack.
fn pump_file(stoat: &mut Stoat) -> bool {
    let Some(panel) = stoat.git_status.as_ref() else {
        return false;
    };
    if panel.view != StatusView::Files {
        return false;
    }
    let target = panel.file_key();
    let mut progress = false;
    if panel.file.key != target {
        let task = target.and_then(|(_, row)| spawn_stack(stoat, RowPick::Only(row), FILE_CONTEXT));
        let Some(panel) = stoat.git_status.as_mut() else {
            return false;
        };
        panel.file = FileStack {
            key: target,
            ..FileStack::default()
        };
        if let Some(task) = task {
            panel.file.load.arm(task);
        }
        progress = true;
    }

    let Some(panel) = stoat.git_status.as_mut() else {
        return progress;
    };
    if let Some(stack) = panel.file.load.poll(&stoat.redraw_notify) {
        panel.file.stack = Some(Arc::new(stack));
        progress = true;
    }
    progress
}

/// Spawn the build of a stack over the panel's rows that `pick` holds, with
/// `context` unchanged lines around each change, or `None` when it holds no
/// row.
///
/// Each row reads the sides [`row_sides`] gives it. A row of a rebase's
/// conflict pause reads its texts off the pause before the build starts, since
/// the pause holds them in memory where no repository read finds them. It
/// reads two empty texts once the pause holds no such file, so the stack keeps
/// one file per row. Every other row reads off the repository and the working
/// tree, a renamed row's base at its rename source.
///
/// A side no read reaches is empty, as is every repository side when no
/// repository is found. A working-tree file that is not UTF-8 is binary, and a
/// side past [`STACK_SIDE_MAX_BYTES`] is too large, which the stack shows as
/// notes.
pub fn spawn_stack(stoat: &Stoat, pick: RowPick, context: u32) -> Option<Task<StatusStack>> {
    let panel = stoat.git_status.as_ref()?;
    let model = panel.model.as_ref()?;
    let rows: Vec<RowRead> = model
        .sections
        .iter()
        .flat_map(|section| section.rows.iter().map(move |row| (section.kind, row)))
        .enumerate()
        .filter(|&(index, _)| match pick {
            RowPick::All => true,
            RowPick::Only(only) => index == only,
        })
        .map(|(_, (section, row))| {
            let sides = row_sides(section, row);
            let source = match row.from_pause {
                true => {
                    let held = pause_file(stoat, &model.root, &row.path);
                    let text = |side| held.map(|file| held_text(file, side)).unwrap_or_default();
                    SideSource::Held(text(sides.0), text(sides.1))
                },
                false => SideSource::Repo {
                    renamed: row.kind == RowKind::Renamed,
                },
            };
            RowRead {
                section,
                kind: row.kind,
                sides,
                path: row.path.clone(),
                source,
            }
        })
        .collect();
    if rows.is_empty() {
        return None;
    }

    let root = model.root.clone();
    let git = stoat.git_host.clone();
    let git_root = stoat.active_workspace().git_root.clone();
    let fs = stoat.fs_host.clone();
    let registry = stoat.language_registry.clone();
    let highlights = PreviewHighlights::from_stoat(stoat);
    Some(stoat.executor.spawn_blocking(move || {
        let repo = git.discover(&git_root);
        let entries = rows
            .into_iter()
            .map(|row| {
                let (base, new) = match row.source {
                    SideSource::Held(base, new) => (side_text(base), side_text(new)),
                    SideSource::Repo { renamed } => {
                        let base_path = match (renamed, &repo) {
                            (true, Some(repo)) => repo
                                .rename_source(&row.path)
                                .unwrap_or_else(|| row.path.clone()),
                            _ => row.path.clone(),
                        };
                        (
                            read_side(repo.as_deref(), &*fs, row.sides.0, &base_path),
                            read_side(repo.as_deref(), &*fs, row.sides.1, &row.path),
                        )
                    },
                };
                StackEntry {
                    rel: row
                        .path
                        .strip_prefix(&root)
                        .unwrap_or(&row.path)
                        .to_path_buf(),
                    section: row.section,
                    kind: row.kind,
                    sides: row.sides,
                    base,
                    new,
                }
            })
            .collect();
        StatusStack::build(&registry, &root, entries, context, Some(&highlights))
    }))
}

/// Read `side` of the file at `path` off `repo` and the working tree, as a
/// side of the stack.
///
/// A repository read that finds nothing is empty, as is a side no read
/// reaches. A working-tree file that is not UTF-8 is binary, and one that
/// cannot be read is empty.
fn read_side(
    repo: Option<&dyn GitRepo>,
    fs: &dyn FsHost,
    side: PatchSide,
    path: &Path,
) -> SideText {
    let text = match side {
        PatchSide::Head => repo.and_then(|repo| repo.head_content(path)),
        PatchSide::Index => repo.and_then(|repo| repo.index_content(path)),
        PatchSide::WorkingTree => match file_content::read_string_via_host(fs, path) {
            Ok(text) => Some(LineEnding::normalize(&text).into_owned()),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => return SideText::Binary,
            Err(_) => None,
        },
        PatchSide::Empty | PatchSide::Ours | PatchSide::Theirs => None,
    };
    side_text(text.unwrap_or_default())
}

/// `text` as a side of the stack, too large past [`STACK_SIDE_MAX_BYTES`].
fn side_text(text: String) -> SideText {
    match text.len() > STACK_SIDE_MAX_BYTES {
        true => SideText::TooLarge,
        false => SideText::Text(text),
    }
}

/// The text a rebase's conflict pause holds for `side` of `file`, with its line
/// endings normalized, or empty for a side the pause does not hold.
fn held_text(file: &ConflictedFile, side: PatchSide) -> String {
    let held = match side {
        PatchSide::Ours => file.ours.as_deref(),
        PatchSide::Theirs => file.theirs.as_deref(),
        PatchSide::Head | PatchSide::Index | PatchSide::WorkingTree | PatchSide::Empty => None,
    };
    held.map(|text| LineEnding::normalize(text).into_owned())
        .unwrap_or_default()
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
    use super::{PatchSide, RowSource};
    use crate::git_status::{
        stack::{SideText, StackEntry, StackRows, StackWindow, StatusStack, STACK_CONTEXT},
        Divergence, FileRow, GitStatusModel, GitStatusPanel, LineCount, Note, RowKind, Section,
        SectionKind, StatusView,
    };
    use std::path::{Path, PathBuf};
    use stoat_language::LanguageRegistry;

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

    /// The stack follows the selection, its window at the selected row's File
    /// Header, until a free scroll takes it off. The free scroll moves on from
    /// that header, and following the selection again puts the window back on
    /// the header.
    #[test]
    fn a_free_scroll_detaches_and_follow_selection_reattaches() {
        let mut panel = two_row_panel();
        panel.show_stack(stack_of(&["a.rs", "b.rs"]));
        let second = panel.stack().expect("the stack shows").stack.headers[1];
        let window = |panel: &GitStatusPanel| {
            let scroll = panel
                .stack_window(StackRows::grid(1))
                .map(|(_, window)| window.scroll);
            (panel.stack.detached, scroll)
        };
        let shown = window(&panel);
        panel.step(1);
        let stepped = window(&panel);
        panel.scroll_stack(3);
        let scrolled = window(&panel);
        panel.follow_selection();

        assert_eq!(
            [shown, stepped, scrolled, window(&panel)],
            [
                (false, Some(0)),
                (false, Some(second)),
                (true, Some(second + 3)),
                (false, Some(second)),
            ],
        );
    }

    /// A free scroll selects the file whose rows stand on the stack's first
    /// row, back and forth across a File Header, and a scroll past the last
    /// page selects the last file. The stack stays off the selection.
    #[test]
    fn a_free_scroll_selects_the_file_on_the_stack_s_first_row() {
        let mut panel = two_row_panel();
        panel.show_stack(stack_of(&["a.rs", "b.rs"]));
        let second = panel.stack().expect("the stack shows").stack.headers[1];
        let scrolled = [second as isize, -1, isize::MAX].map(|rows| {
            panel.scroll_stack(rows);
            (panel.selected, panel.stack.detached)
        });

        assert_eq!(scrolled, [(1, true), (0, true), (1, true)]);
    }

    /// A free scroll of a stack that another read left stale moves no
    /// selection, since its files follow the last read's rows.
    #[test]
    fn a_free_scroll_of_a_stale_stack_moves_no_selection() {
        let mut panel = two_row_panel();
        panel.show_stack(stack_of(&["a.rs", "b.rs"]));
        let second = panel.stack().expect("the stack shows").stack.headers[1];
        let model = panel.model.clone().expect("a model landed");
        panel.land(model);
        panel.scroll_stack(second as isize);

        assert_eq!(panel.selected, 0);
    }

    /// A stack is current while the read it was built for holds, through a
    /// selection move, and stays on show stale once another read lands.
    #[test]
    fn a_stack_is_current_only_for_the_read_it_was_built_from() {
        let mut panel = two_row_panel();
        panel.show_stack(stack_of(&["a.rs", "b.rs"]));
        let current = |panel: &GitStatusPanel| panel.stack().map(|shown| shown.current);
        let built = current(&panel);
        panel.step(1);
        let stepped = current(&panel);
        let model = panel.model.clone().expect("a model landed");
        panel.land(model);

        assert_eq!(
            [built, stepped, current(&panel)],
            [Some(true), Some(true), Some(false)],
        );
    }

    /// The files view's stack shows while the read and the selected row it
    /// was built for hold. A selection move hides it until the selection comes
    /// back, and another read hides it.
    #[test]
    fn a_file_stack_shows_only_for_the_read_and_the_row_it_was_built_for() {
        let mut panel = two_row_panel();
        panel.show_file(stack_of(&["a.rs"]));
        let shown = |panel: &GitStatusPanel| panel.file_stack().is_some();
        let built = shown(&panel);
        panel.step(1);
        let stepped = shown(&panel);
        panel.step(-1);
        let back = shown(&panel);
        let model = panel.model.clone().expect("a model landed");
        panel.land(model);

        assert_eq!(
            [built, stepped, back, shown(&panel)],
            [true, false, true, false],
        );
    }

    /// The rows on show follow the view. The changes view shows the stack of
    /// every row from the selected row's File Header with its focus edge, and
    /// the files view the selected file's stack from its top with none, until
    /// the selection leaves the row that stack was built for.
    #[test]
    fn the_rows_on_show_follow_the_view() {
        let mut panel = two_row_panel();
        panel.show_stack(stack_of(&["a.rs", "b.rs"]));
        panel.show_file(stack_of(&["a.rs"]));
        let shown = |panel: &GitStatusPanel| {
            panel
                .shown_rows(StackRows::grid(10))
                .map(|rows| (rows.source, rows.focus, rows.window))
        };
        let changes = shown(&panel);
        panel.view = StatusView::Files;
        let files = shown(&panel);
        panel.step(1);
        let source = |view| RowSource {
            view,
            read: 1,
            row: 0,
            current: true,
        };
        let top = StackWindow {
            scroll: 0,
            above: 0,
            body_rows: 10,
        };

        assert_eq!(
            [changes, files, shown(&panel)],
            [
                Some((source(StatusView::Changes), Some(0), top)),
                Some((source(StatusView::Files), None, top)),
                None,
            ],
        );
    }

    /// A scroll moves the view on show and leaves the other's scroll. In the
    /// changes view it takes the stack off the selection, and in the files
    /// view it moves the file alone.
    #[test]
    fn a_scroll_moves_the_view_on_show_and_leaves_the_other() {
        let scrolled = |view| {
            let mut panel = two_row_panel();
            panel.show_stack(stack_of(&["a.rs", "b.rs"]));
            panel.view = view;
            panel.scroll_shown(3);
            (panel.stack.scroll, panel.stack.detached, panel.file.scroll)
        };

        assert_eq!(
            [scrolled(StatusView::Changes), scrolled(StatusView::Files)],
            [(3, true, 0), (0, false, 3)],
        );
    }

    /// A panel over an unstaged section of `a.rs` and `b.rs`.
    fn two_row_panel() -> GitStatusPanel {
        let mut panel = GitStatusPanel::default();
        panel.land(model(
            SectionKind::Unstaged,
            vec![
                row("a.rs", Note::None, false),
                row("b.rs", Note::None, false),
            ],
        ));
        panel
    }

    /// A stack of an unstaged file per name, each with its fifth line changed.
    fn stack_of(names: &[&str]) -> StatusStack {
        let entries = names
            .iter()
            .map(|name| StackEntry {
                rel: PathBuf::from(name),
                section: SectionKind::Unstaged,
                kind: RowKind::Modified,
                sides: SectionKind::Unstaged.patch_sides(),
                base: SideText::Text("a\nb\nc\nd\ne\n".to_string()),
                new: SideText::Text("a\nb\nc\nd\nE\n".to_string()),
            })
            .collect();
        StatusStack::build(
            &LanguageRegistry::standard(),
            Path::new("/repo"),
            entries,
            STACK_CONTEXT,
            None,
        )
    }
}
