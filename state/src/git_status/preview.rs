//! The patch of the status panel's selected row, built off the run loop.
//!
//! A diff costs too much to build on a key press, so the panel builds it on the
//! blocking pool, as the commit picker builds its patches. A build belongs to
//! the read whose rows it was built from and to the row it was built for, and a
//! patch shows only while both still hold.

use super::{
    stack::{SideText, StackEntry, StackWindow, StatusStack, STACK_CONTEXT, STACK_SIDE_MAX_BYTES},
    FileRow, GitStatusPanel, Note, RowKind, SectionKind,
};
use crate::{
    app::Stoat,
    commit_list::Preview,
    commit_preview::{build_document_from_changes, PreviewHighlights},
    file_content,
    host::{ConflictedFile, FsHost, GitRepo},
    lsp::pending::Pending,
    rebase::RebasePause,
    review_session::DiffDocument,
};
use std::{
    fmt, io,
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

/// The stack of every listed row and the build that makes it.
///
/// The stack follows the selection, its window starting at the selected row's
/// File Header, until a free scroll detaches it.
#[derive(Default)]
pub struct StackState {
    /// The read count the stack was built for, or `None` before a build and
    /// with no row listed.
    key: Option<u64>,
    /// The built stack, `None` while it builds.
    stack: Option<Arc<StatusStack>>,
    /// The first row a detached stack shows.
    pub scroll: usize,
    /// Whether a free scroll took the stack off the selection.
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
    /// The read count and the selected row, which the patch on show must have
    /// been built for, or `None` with no row selected.
    pub fn preview_key(&self) -> Option<(u64, usize)> {
        self.selected_row().map(|_| (self.reads, self.selected))
    }

    /// The base side and the new side of the selected row's patch, as
    /// [`row_sides`] gives them, or `None` with no row selected.
    pub fn preview_sides(&self) -> Option<(PatchSide, PatchSide)> {
        let (kind, row) = self.selected_row()?;
        Some(row_sides(kind, row))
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

    /// The read count that the stack on show must have been built for, or
    /// `None` with no row listed.
    pub fn stack_key(&self) -> Option<u64> {
        self.rows().next().map(|_| self.reads)
    }

    /// The stack of every listed row, once a build for the current read lands.
    pub fn stack(&self) -> Option<&Arc<StatusStack>> {
        self.stack
            .stack
            .as_ref()
            .filter(|_| self.stack.key == self.stack_key())
    }

    /// The stack on show and the window of it that a body `height` rows tall
    /// shows.
    ///
    /// The window starts at the selected row's File Header while the stack
    /// follows the selection, and at the free scroll's row once a free scroll
    /// takes it off the selection.
    pub fn stack_window(&self, height: u16) -> Option<(&Arc<StatusStack>, StackWindow)> {
        let stack = self.stack()?;
        let want = match self.stack.detached {
            true => self.stack.scroll,
            false => self.selected_header(stack),
        };
        Some((stack, stack.window(want, height)))
    }

    /// Scroll the stack by `rows`, down for a positive count, which takes it
    /// off the selection.
    ///
    /// A stack that follows the selection scrolls on from the selected row's
    /// File Header, where its window stands. The scroll stops at the stack's
    /// top here, and the window holds it to the stack's last page.
    pub fn scroll_stack(&mut self, rows: isize) {
        if !self.stack.detached {
            let header = self.stack().map_or(0, |stack| self.selected_header(stack));
            self.stack.scroll = header;
            self.stack.detached = true;
        }
        self.stack.scroll = self.stack.scroll.saturating_add_signed(rows);
    }

    /// Put the stack back on the selection, so its window starts at the
    /// selected row's File Header.
    pub fn follow_selection(&mut self) {
        self.stack.detached = false;
    }

    /// Drop the stack on show and the read it was built for, so the next pump
    /// builds it again.
    ///
    /// The free scroll and whether the stack follows the selection stay.
    pub fn invalidate_stack(&mut self) {
        self.stack.key = None;
        self.stack.stack = None;
    }

    /// File `stack` as the stack of the current read, as a build that landed
    /// would.
    #[cfg(any(test, feature = "test-support"))]
    pub fn show_stack(&mut self, stack: StatusStack) {
        self.stack.key = self.stack_key();
        self.stack.stack = Some(Arc::new(stack));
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

/// Start the builds of the stack and of the selected row's patch once the read
/// or the row they belong to moves, and file each when its build lands.
///
/// Answers whether it started a build or filed one, which a settle reads as
/// progress, and `false` on every other pass.
pub fn pump_preview(stoat: &mut Stoat) -> bool {
    pump_stack(stoat) | pump_patch(stoat)
}

/// Start the build of the stack once the read it belongs to moves, and file
/// the stack when its build lands.
///
/// Answers whether it started a build or filed a stack. The stack holds every
/// row, so a selection move starts no build. With no row listed it clears a
/// build in flight, which would otherwise land as the stack of the empty read.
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
        panel.stack.stack = None;
        match task {
            Some(task) => panel.stack.load.arm(task),
            None => panel.stack.load.clear(),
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

/// Spawn the build of a stack over the panel's rows that `pick` holds, with
/// `context` unchanged lines around each change, or `None` when it holds no
/// row.
///
/// Each row reads the sides [`row_sides`] gives it. A row of a rebase's
/// conflict pause reads its texts off the pause before the build starts, as
/// its patch does, and two empty texts once the pause holds no such file, so
/// the stack keeps one file per row. Every other row reads off the repository
/// and the working tree, a renamed row's base at its rename source.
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

/// Start the build of the selected row's patch once the row or the read it
/// belongs to moves, and file the patch when its build lands.
///
/// Answers whether it started a build or filed a patch. A build whose row the
/// selection left still runs to its end, and nothing reads what it built.
fn pump_patch(stoat: &mut Stoat) -> bool {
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
        let change = (
            file.path.clone(),
            held_text(file, base_side),
            held_text(file, new_side),
        );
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
    use super::PatchSide;
    use crate::{
        commit_list::Preview,
        git_status::{
            stack::{SideText, StackEntry, StatusStack, STACK_CONTEXT},
            Divergence, FileRow, GitStatusModel, GitStatusPanel, LineCount, Note, RowKind, Section,
            SectionKind,
        },
        review_session::DiffDocument,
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

    /// The stack follows the selection, its window at the selected row's File
    /// Header, until a free scroll takes it off. The free scroll moves on from
    /// that header, and following the selection again puts the window back on
    /// the header.
    #[test]
    fn a_free_scroll_detaches_and_follow_selection_reattaches() {
        let mut panel = two_row_panel();
        panel.show_stack(stack_of(&["a.rs", "b.rs"]));
        let second = panel.stack().expect("the stack shows").headers[1];
        let window = |panel: &GitStatusPanel| {
            let scroll = panel.stack_window(1).map(|(_, window)| window.scroll);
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

    /// A stack shows while the read it was built for holds, through a
    /// selection move, and not once another read lands.
    #[test]
    fn a_stack_shows_only_for_the_read_it_was_built_from() {
        let mut panel = two_row_panel();
        panel.show_stack(stack_of(&["a.rs", "b.rs"]));
        let built = panel.stack().is_some();
        panel.step(1);
        let stepped = panel.stack().is_some();
        let model = panel.model.clone().expect("a model landed");
        panel.land(model);

        assert_eq!(
            [built, stepped, panel.stack().is_some()],
            [true, true, false]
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
