use crate::{
    host::{FsHost, GitHost},
    input_view::{InputView, SubmitTarget},
    paths,
    picker::{BaseId, DisplayCache, PathPicker, PendingScan, PreviewPolicy, Scan, ScanTarget},
    render::{picker::PlateFit, pixel_rows::RowMetrics},
    workspace::Workspace,
};
use globset::{Glob, GlobSet, GlobSetBuilder};
use std::{
    collections::{hash_map::DefaultHasher, BTreeMap},
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat_scheduler::{Executor, Task};
use tokio::sync::mpsc::UnboundedReceiver;

/// Upper bound on the paths a directory-browse walk or a fallback of ignored
/// files collects.
///
/// A bare `/` walk otherwise traverses the whole filesystem, and an ignored
/// build tree such as `target/` holds a very large number of files. Draining
/// stops here and the walk is dropped, which keeps the list and its refilter
/// bounded.
pub(crate) const BROWSE_PATH_CAP: usize = 100_000;

/// Rows the finder's chrome occupies above and below its list: the two border
/// rows, the input row, and the separator under it. Content rows plus this is
/// the box height that shows the whole list.
const FINDER_CHROME_ROWS: u16 = 4;

/// Which subset of files the finder currently lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinderScope {
    /// Every file under `git_root` that is not gitignored. Snapshotted at
    /// open time.
    All,
    /// Files with uncommitted git changes. Refreshed on every scope toggle
    /// so the list stays current.
    Modified,
    /// The files the diff under the finder shows, untracked files with content
    /// among them, captured at open time. Only an open over the changes view or
    /// the per-file diff lands here, and for that open the scope takes
    /// [`FinderScope::Modified`]'s place in the Shift-Tab cycle.
    Diff,
    /// Currently-open path-bound buffers from the workspace's
    /// [`BufferRegistry`]. Captured at open time. Reachable only through the
    /// dedicated `OpenBufferPicker` action. Shift-Tab flips to
    /// [`FinderScope::ModifiedBuffers`] and back, so the buffer picker never
    /// enters a file scope.
    Buffers,
    /// The open path-bound buffers whose `dirty` flag is set, which are the
    /// buffers with unsaved edits. Captured at open time like
    /// [`FinderScope::Buffers`]. Reachable only through the scope toggle from
    /// [`FinderScope::Buffers`].
    ModifiedBuffers,
    /// A config-defined named glob scope (`finder.scope.<name>`). Shift-Tab
    /// cycles through these alphabetically after Modified, and the list shows
    /// only files matching the scope's globs.
    Named(String),
    /// Every file under every known workspace root -- the open workspaces plus
    /// the on-disk registry -- merged into one list. Reached at the end of the
    /// Shift-Tab cycle or via the dedicated `OpenWorkspaceFileFinder` action.
    /// Rows carry the owning workspace's basename so same-named files stay
    /// distinguishable, and selecting one opens it in the current workspace.
    AllWorkspaces,
}

impl FinderScope {
    /// The stable name under which this scope is remembered across sessions,
    /// or `None` for a scope that is never persisted.
    ///
    /// [`FinderScope::Buffers`] and [`FinderScope::ModifiedBuffers`] return
    /// `None`. They make up a dedicated picker, not a sticky mode, so closing
    /// in either leaves the prior remembered scope intact.
    ///
    /// [`FinderScope::Diff`] returns `None` as well. Its rows come from the
    /// diff under the finder, so an open over a plain editor has none to list.
    pub(crate) fn persist_name(&self) -> Option<String> {
        match self {
            FinderScope::All => Some("all".to_string()),
            FinderScope::Modified => Some("modified".to_string()),
            FinderScope::Named(name) => Some(name.clone()),
            FinderScope::AllWorkspaces => Some("allworkspaces".to_string()),
            FinderScope::Buffers | FinderScope::ModifiedBuffers | FinderScope::Diff => None,
        }
    }

    /// Resolve a remembered or configured scope name against the current named
    /// scopes, or `None` when the name matches nothing valid.
    ///
    /// A persisted name whose scope has since been removed from config must
    /// not resurrect, so validation returns `None` and the caller falls
    /// through to its next default. `"buffers"`, `"modified_buffers"`, and
    /// `"diff"` are intentionally not accepted, as none is ever a sticky or
    /// default scope.
    pub(crate) fn from_persist_name(
        name: &str,
        named: &BTreeMap<String, Vec<String>>,
    ) -> Option<FinderScope> {
        match name {
            "all" => Some(FinderScope::All),
            "modified" => Some(FinderScope::Modified),
            "allworkspaces" => Some(FinderScope::AllWorkspaces),
            other if named.contains_key(other) => Some(FinderScope::Named(other.to_string())),
            _ => None,
        }
    }

    /// The `scope` keymap predicate value for this scope.
    ///
    /// The two buffer scopes and [`FinderScope::Diff`] have names here although
    /// they never persist, since a binding scoped to one of them has to name
    /// it. A named scope reads as its config name.
    pub(crate) fn context_name(&self) -> &str {
        match self {
            FinderScope::All => "all",
            FinderScope::Modified => "modified",
            FinderScope::Diff => "diff",
            FinderScope::Buffers => "buffers",
            FinderScope::ModifiedBuffers => "modified_buffers",
            FinderScope::Named(name) => name,
            FinderScope::AllWorkspaces => "allworkspaces",
        }
    }
}

/// What the finder should do with the selected file when the user submits.
/// Set at open time; consumed by the submit handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenIntent {
    /// Open the file in the focused pane, replacing its current view.
    Replace,
    /// Split the focused pane horizontally first, then open the file in
    /// the new pane below.
    HSplit,
    /// Split the focused pane vertically first, then open the file in
    /// the new pane to the right.
    VSplit,
}

/// The finder's directory-browse mode, live while the query starts with `/`
/// or `~/`.
///
/// A separate [`PathPicker`] walks `root`, leaving the workspace `core` and its
/// scope bases untouched underneath so backspacing out of the prefix restores
/// the workspace list. Rows display under `typed_dir` (the query up to and
/// including the last `/`), filtered by `partial` (the text after it).
pub struct Browse {
    pub(crate) typed_dir: String,
    pub root: PathBuf,
    pub(crate) partial: String,
    pub picker: PathPicker,
    /// The fallback of ignored files under [`Self::root`], walked by
    /// [`FsHost::walk_all_files_streaming`].
    ///
    /// The finder installs it once [`Self::picker`] lists nothing, and keeps it
    /// until the browse re-roots or ends. The palette's directory browse lists
    /// directories and never takes one.
    pub ignored: Option<PathPicker>,
}

impl Browse {
    /// Return the preview slots of the browse picker and its fallback to the
    /// workspace.
    fn dispose(&self, ws: &mut Workspace) {
        self.picker.dispose(ws);
        if let Some(ignored) = &self.ignored {
            ignored.dispose(ws);
        }
    }
}

/// The workspace file list a walk collected, held for whatever asks next.
///
/// Lives on `Stoat` rather than in the finder, since its whole point is to
/// outlive one. See [`crate::app::Stoat::finder_path_cache`].
///
/// The list is behind an `Arc` because the code-search modal walks the same
/// tree and reads the same answer, so the two hand it over for a refcount
/// rather than a copy. A finder open still takes it by value, unwrapping the
/// `Arc` where it holds the only reference.
pub struct FinderPathCache {
    /// The single root the paths were walked under. A finder opening on a
    /// different workspace walks its own tree rather than reading these.
    pub(crate) root: PathBuf,
    pub(crate) paths: Arc<Vec<PathBuf>>,
    /// The [`crate::app::Stoat::finder_path_epoch`] the walk that produced
    /// `paths` began under, which is what the next open compares against.
    pub(crate) epoch: u64,
    /// The display rows and order derived for a prefix of `paths`, so the
    /// next open lists them rather than deriving a row per path on the loop.
    ///
    /// A path that leaves the list shifts every row past it, so a departure
    /// drops these. An arrival appends past them and leaves them standing.
    pub display: Option<DisplayCache>,
}

pub struct FileFinder {
    pub input: InputView,
    /// What submit should do with the selected file.
    pub open_intent: OpenIntent,
    /// The scope on show, the lists that its scopes read, and the named scopes.
    pub scopes: FileScopes,
    /// The [`crate::app::Stoat::finder_path_epoch`] this finder's walk started
    /// under, carried into [`FinderPathCache`] on close.
    ///
    /// Stamped at walk start rather than at close because a removal arriving
    /// mid-session bumps that counter after the walk had already collected the
    /// path it removed. Comparing the start stamp is what keeps that list out of
    /// the cache. A re-root keeps the older stamp, which can only under-report
    /// freshness and so is safe to leave alone.
    pub(crate) walk_epoch: u64,
    /// The shared walk / fuzzy-list / preview core. Its `all_paths` is the
    /// [`FinderScope::All`] base; Modified, Diff, and the two buffer scopes feed
    /// their own vecs through [`PathPicker::refilter_with_base`]. A scope toggle
    /// [`PathPicker::invalidate`]s it to force a re-run under an unchanged
    /// query.
    pub core: PathPicker,
    /// The fallback of ignored files under the workspace root, walked by
    /// [`FsHost::walk_all_files_streaming`] for [`FinderScope::All`].
    ///
    /// Installed once [`Self::core`] lists nothing in that scope, and kept until
    /// the finder closes. A flip to another scope leaves it in place, so a
    /// return to All reuses it.
    pub ignored: Option<PathPicker>,
    /// Active directory-browse mode, or `None` for the normal workspace list.
    pub browse: Option<Browse>,
    /// Rows the modal needs to show the whole unfiltered list, which the
    /// renderer sizes the box's height against.
    ///
    /// Derived from the candidate base rather than the filtered rows, so
    /// narrowing a query never moves the box out from under the user typing it.
    /// The base grows while the background walk streams in, so a large workspace
    /// settles at its full size over the first frames after opening.
    pub content_rows: u16,
    /// The list columns of the plate, measured when the rows of the list last
    /// changed, or `None` before the first measure.
    ///
    /// A filter change refits the plate wider or narrower, and a selection
    /// move keeps it. Each open starts with no fit.
    ///
    /// See also:
    /// - [`refit_finder_plate`](crate::render::file_finder::refit_finder_plate), which the
    ///   background pump calls to measure it.
    pub(crate) plate_fit: Option<PlateFit>,
    /// The cell and scale that the last frame laid the list out by, or `None`
    /// for a list on whole cell rows.
    ///
    /// The pool that pages a pixel list and the hit test read the layout after
    /// the paint, so the paint keeps its measure here, as it keeps
    /// `viewport_rows`.
    pub(crate) row_metrics: Option<RowMetrics>,
}

/// Source tags for [`base_id`], so two scopes carrying the same generation
/// never name each other's list.
const MODIFIED_BASE: u8 = 0;
const BUFFERS_BASE: u8 = 1;
const NAMED_BASE: u8 = 2;
const DIRTY_BUFFERS_BASE: u8 = 3;
const DIFF_BASE: u8 = 4;

/// Name a capped scope's candidate list for [`PathPicker::refilter_with_base`].
///
/// `source` says which list, and `generation` which build of it. Together they
/// hold still for as long as the list does, which is what lets the picker keep
/// the rows it derived from it across a keystroke.
fn base_id(source: u8, generation: u64, len: usize) -> BaseId {
    let mut hasher = DefaultHasher::new();
    source.hash(&mut hasher);
    generation.hash(&mut hasher);
    BaseId {
        identity: hasher.finish(),
        len,
    }
}

/// The walked paths a named scope's globset accepted, and how much of the walk
/// has been tested.
///
/// The walk streams in batches. Re-globbing everything collected so far on each
/// one would cost the whole list per batch, so matches accumulate and only the
/// paths past [`Self::consumed`] are tested.
pub(crate) struct NamedCache {
    /// Scope name these matches belong to. A different name means a different
    /// globset, so the cache starts over.
    name: String,
    /// Paths accepted so far, in walk order.
    filtered: Vec<PathBuf>,
    /// Which build of this cache [`Self::filtered`] belongs to.
    ///
    /// The list only ever grows within one build, so the pick list can hold the
    /// rows it derived for it. A rebuild starts a different list under the same
    /// scope name, and this is what says so.
    epoch: u64,
    /// How many entries of the walk have been tested.
    ///
    /// Only meaningful while the walk grows by appending. A re-root clears the
    /// walked paths, which is why a count past the end forces a rebuild rather
    /// than slicing past the list.
    consumed: usize,
}

impl FileFinder {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        ws: &mut Workspace,
        executor: Executor,
        open_intent: OpenIntent,
        initial_scope: FinderScope,
        git_root: PathBuf,
        walk: Option<(UnboundedReceiver<Vec<PathBuf>>, Task<()>)>,
        seed_paths: Vec<PathBuf>,
        seed_display: Option<DisplayCache>,
        walk_epoch: u64,
        modified: (UnboundedReceiver<Vec<PathBuf>>, Task<()>),
        diff_paths: Option<Vec<PathBuf>>,
        buffer_paths: Vec<PathBuf>,
        dirty_buffer_paths: Vec<PathBuf>,
        finder_scopes: &BTreeMap<String, Vec<String>>,
    ) -> Self {
        let input = InputView::create(ws, executor.clone(), SubmitTarget::FileFinder, "", "insert");
        let mut core = PathPicker::new(ws, executor, git_root, walk);
        core.all_paths = seed_paths;
        core.walk_display = seed_display;

        let mut finder = Self {
            input,
            open_intent,
            scopes: FileScopes::new(
                initial_scope,
                modified,
                diff_paths,
                buffer_paths,
                dirty_buffer_paths,
                finder_scopes,
            ),
            walk_epoch,
            core,
            ignored: None,
            browse: None,
            content_rows: 0,
            plate_fit: None,
            row_metrics: None,
        };
        // Uniformly seed the initial (empty-query) list for whatever scope
        // opened, including a named scope's glob filter.
        finder.refilter_from_input(ws);
        finder
    }

    pub fn scope(&self) -> &FinderScope {
        &self.scopes.scope
    }

    /// The picker currently driving the list. Browse mode (a `/` or `~/`
    /// query) swaps in its own directory-walk picker; every other query drives
    /// the workspace `core`. Either gives way to its fallback of ignored files
    /// while [`Self::fallback_active`] holds.
    pub fn active_core(&mut self) -> &mut PathPicker {
        let fallback_active = self.fallback_active();
        match self.list_and_fallback_mut() {
            (_, Some(fallback)) if fallback_active => fallback,
            (list, _) => list,
        }
    }

    pub fn active_core_ref(&self) -> &PathPicker {
        match self.list_and_fallback() {
            (_, Some(fallback)) if self.fallback_active() => fallback,
            (list, _) => list,
        }
    }

    /// Whether the list on display holds no row for the query, with every path
    /// delivered.
    ///
    /// The finder then names the query in its list and shows no preview. A
    /// walk that still streams does not count, so a fresh open does not show
    /// that message before the first paths arrive. A scan for a longer query
    /// keeps the answer, so the message stays while the user types on past
    /// the last match.
    pub fn shows_no_match(&self) -> bool {
        self.active_core_ref().rows_empty()
    }

    /// Whether the fallback of ignored files stands in for the list.
    ///
    /// Only browse and [`FinderScope::All`] fall back. A Modified or buffer list
    /// that holds nothing keeps its empty rows, and a fallback built under All
    /// stays through a flip away, so a return to All reuses it.
    pub fn fallback_active(&self) -> bool {
        if self.browse.is_none() && self.scopes.scope != FinderScope::All {
            return false;
        }
        let (list, fallback) = self.list_and_fallback();
        fallback.is_some() && list.lists_nothing()
    }

    /// The root to walk for a fallback of ignored files, when the list on
    /// display needs one and has none.
    ///
    /// `None` outside browse and [`FinderScope::All`], once a fallback exists,
    /// and until [`PathPicker::lists_nothing`] holds for the list.
    pub(crate) fn wants_ignored_fallback(&self) -> Option<PathBuf> {
        let (list, fallback) = self.list_and_fallback();
        if fallback.is_some() || !list.lists_nothing() {
            return None;
        }
        match &self.browse {
            Some(browse) => Some(browse.root.clone()),
            None if self.scopes.scope == FinderScope::All => Some(self.core.git_root.clone()),
            None => None,
        }
    }

    /// Set `picker` as the fallback of the list on display.
    pub(crate) fn install_fallback(&mut self, picker: PathPicker) {
        match &mut self.browse {
            Some(browse) => browse.ignored = Some(picker),
            None => self.ignored = Some(picker),
        }
    }

    /// The picker a scan for `target` reports back to.
    ///
    /// # Panics
    ///
    /// Panics for [`ScanTarget::Fallback`] when the list on display has no
    /// fallback. [`Self::refilter_from_input`] hands out no such scan.
    pub(crate) fn scan_target_mut(&mut self, target: ScanTarget) -> &mut PathPicker {
        match (target, self.list_and_fallback_mut()) {
            (ScanTarget::List, (list, _)) => list,
            (ScanTarget::Fallback, (_, fallback)) => {
                fallback.expect("a fallback scan has a fallback to land in")
            },
        }
    }

    /// The list on display, browse or workspace, and the fallback that stands
    /// in for it.
    fn list_and_fallback(&self) -> (&PathPicker, Option<&PathPicker>) {
        match &self.browse {
            Some(browse) => (&browse.picker, browse.ignored.as_ref()),
            None => (&self.core, self.ignored.as_ref()),
        }
    }

    fn list_and_fallback_mut(&mut self) -> (&mut PathPicker, Option<&mut PathPicker>) {
        match &mut self.browse {
            Some(browse) => (&mut browse.picker, browse.ignored.as_mut()),
            None => (&mut self.core, self.ignored.as_mut()),
        }
    }

    /// Absolute path of the currently selected filtered row, if any.
    pub(crate) fn selected_path(&self) -> Option<&Path> {
        self.active_core_ref().selected_path()
    }

    /// Adjust the selection cursor by `delta`, saturating at list bounds.
    pub fn move_selection(&mut self, delta: i32) {
        self.active_core().move_selection(delta);
    }

    /// Flip the scope of [`Self::core`], as [`FileScopes::toggle`] flips it.
    pub fn toggle_scope(&mut self) {
        self.scopes.toggle(&mut self.core);
    }

    /// Point the Modified list at a freshly spawned git-status query, as
    /// [`FileScopes::set_modified_source`] does.
    pub fn set_modified_source(&mut self, rx: UnboundedReceiver<Vec<PathBuf>>, task: Task<()>) {
        self.scopes.set_modified_source(rx, task);
    }

    /// The scopes that the header names as pills, as
    /// [`FileScopes::scope_cycle`] orders them.
    pub fn scope_cycle(&self) -> Vec<FinderScope> {
        self.scopes.scope_cycle()
    }

    /// Re-run the matcher if the input text or scope has changed since last
    /// filter. Called from the renderer so typing picks up without a dedicated
    /// sync hook. Drains any pending walk result first so freshly arrived
    /// paths participate in the same render tick.
    ///
    /// The fallback of ignored files refilters only while the list it stands in
    /// for shows no row, or while its own walk still streams. Each scan handed
    /// back names the picker it reports to.
    pub fn refilter_from_input(&mut self, ws: &Workspace) -> Vec<PendingScan> {
        // Ahead of the browse branch so a git-status answer landing while a
        // directory query is typed is taken rather than left in the channel.
        self.scopes.pump_modified(&mut self.core);
        let mut pending = Vec::new();

        let fallback_query = if let Some(browse) = &mut self.browse {
            pump_capped_walk(&mut browse.picker);
            browse.picker.pump_scan();
            // A directory walk runs to the same cap as the repo walk, so
            // ranking it belongs on a worker for the same reason.
            pending.extend(ScanTarget::List.tag(browse.picker.begin_scan(&browse.partial)));
            Some(browse.partial.clone())
        } else {
            self.core.pump_walk();
            self.core.pump_scan();
            let text = self.input.text(ws);
            pending.extend(ScanTarget::List.tag(self.scopes.refilter(&mut self.core, &text)));
            (self.scopes.scope == FinderScope::All).then_some(text)
        };

        if let Some(query) = fallback_query {
            self.refilter_fallback(&query, &mut pending);
        }
        self.remeasure_content();
        pending
    }

    /// Bring the fallback of the list on display up to date with `query`, and
    /// hand back its scan.
    ///
    /// The fallback scans only while the list shows no row, or while its own
    /// walk still streams. Scans during the walk derive display rows only for
    /// the paths that arrived, never for the whole walk in one turn.
    ///
    /// Otherwise the fallback forgets its results and costs nothing per
    /// keystroke. When it stands in again, it shows no row for one turn rather
    /// than the rows of an older query.
    fn refilter_fallback(&mut self, query: &str, out: &mut Vec<PendingScan>) {
        let (list, Some(fallback)) = self.list_and_fallback_mut() else {
            return;
        };
        pump_capped_walk(fallback);
        fallback.pump_scan();
        if !list.rows_empty() && !fallback.walking() {
            fallback.forget_results();
            return;
        }
        out.extend(ScanTarget::Fallback.tag(fallback.begin_scan(query)));
    }

    /// Bring the rows up to date with `query` on this thread.
    ///
    /// Each scope falls behind the query in its own way. A scope that scans
    /// elsewhere answers the query that started its scan. A list held in
    /// memory refilters only when a frame runs, and keys typed in one burst
    /// reach an action with no frame between them.
    ///
    /// A named scope catches up against the cache it filters rather than the
    /// walk, which holds a different set and would answer a different question.
    ///
    /// A fallback of ignored files settles only when its list settles to no
    /// row, so an action reads the row on display whichever of the two shows.
    pub fn settle_scan(&mut self, query: &str) {
        // Browse filters the directory walk against its own partial rather than
        // the typed query, the leading directory having already been consumed
        // by the walk's root.
        if let Some(browse) = &mut self.browse {
            let partial = browse.partial.clone();
            browse.picker.settle_scan(&partial);
            if browse.picker.lists_nothing()
                && let Some(ignored) = &mut browse.ignored
            {
                ignored.settle_scan(&partial);
            }
            return;
        }
        self.scopes.settle(&mut self.core, query);
        if self.scopes.scope == FinderScope::All
            && self.core.lists_nothing()
            && let Some(ignored) = &mut self.ignored
        {
            ignored.settle_scan(query);
        }
    }

    /// Re-derive [`Self::content_rows`] from the active picker's candidate base.
    ///
    /// The base is the scope's whole list, not the filtered rows, so this lands
    /// the same answer for every query and only moves when the walk delivers or
    /// the scope flips. A list longer than [`u16::MAX`] just asks for the
    /// tallest box there is.
    fn remeasure_content(&mut self) {
        let rows = u16::try_from(self.active_core_ref().picklist.base.len()).unwrap_or(u16::MAX);
        self.content_rows = rows.saturating_add(FINDER_CHROME_ROWS);
    }

    /// Sync the preview pane to the current selection. Clears the pane when
    /// nothing is selected.
    ///
    /// In [`FinderScope::Buffers`] and [`FinderScope::ModifiedBuffers`] the
    /// selection previews the live, possibly modified in-memory buffer. Every
    /// other scope reads the file from disk. A buffer selection whose path has
    /// no open buffer falls back to the disk file.
    pub(crate) fn sync_preview(
        &mut self,
        ws: &mut Workspace,
        fs_host: &dyn FsHost,
        language_registry: &stoat_language::LanguageRegistry,
    ) {
        let policy = if self.browse.is_some() {
            PreviewPolicy::File
        } else if matches!(
            self.scopes.scope,
            FinderScope::Buffers | FinderScope::ModifiedBuffers
        ) {
            PreviewPolicy::LiveBufferThenFile
        } else {
            PreviewPolicy::File
        };
        self.active_core()
            .sync_preview(ws, fs_host, language_registry, policy);
    }

    /// Tear down owned editor slots. Called on every finder-close path.
    /// Removes the preview buffer from [`crate::buffer_registry::BufferRegistry`]
    /// so each file finder lifetime returns the registry to its
    /// pre-open size; without this the preview entry would accumulate
    /// across opens.
    pub(crate) fn dispose(&self, ws: &mut Workspace) {
        self.input.dispose(ws);
        self.core.dispose(ws);
        if let Some(ignored) = &self.ignored {
            ignored.dispose(ws);
        }
        if let Some(browse) = &self.browse {
            browse.dispose(ws);
        }
    }

    /// Leave directory-browse mode, disposing the previews of the browse picker
    /// and its fallback so the registry returns to its pre-browse size. No-op
    /// when not browsing.
    pub(crate) fn leave_browse(&mut self, ws: &mut Workspace) {
        if let Some(browse) = self.browse.take() {
            browse.dispose(ws);
        }
    }
}

/// The scope state of a file list.
///
/// It holds the scope on show, the lists that the listed scopes read, and the
/// config's named scopes with their cache. [`FileFinder`] owns one over its
/// workspace list. Each method that filters takes the [`PathPicker`] that it
/// filters, so another owner of a file list passes its own picker.
pub struct FileScopes {
    pub scope: FinderScope,
    /// Absolute paths of currently-modified files. Re-queried on scope toggle.
    ///
    /// Empty until the first background query lands, and thereafter the
    /// previous answer while a re-query is in flight, so a refresh never blinks
    /// the rows empty.
    pub modified_paths: Vec<PathBuf>,
    /// The in-flight git-status query feeding [`Self::modified_paths`], and the
    /// task running it.
    ///
    /// The query is a full status pass with untracked recursion, far too slow
    /// to run where a keystroke waits on it, so it runs on the blocking pool and
    /// reports back here. `None` once its answer has been taken. The task is
    /// held so dropping the finder drops the query with it.
    modified: Option<(UnboundedReceiver<Vec<PathBuf>>, Task<()>)>,
    /// Absolute paths of the [`FinderScope::Diff`] base, or `None` when the
    /// finder opened over no diff. Captured once at open time.
    pub diff_paths: Option<Vec<PathBuf>>,
    /// Which generation of [`Self::modified_paths`], [`Self::diff_paths`],
    /// [`Self::buffer_paths`], and [`Self::dirty_buffer_paths`] the pick list
    /// shows.
    ///
    /// The lists are fixed between the moments they are replaced, so the
    /// picker only has to be told when one is, and otherwise keeps the rows it
    /// derived from them. Restamped wherever one is rebuilt.
    ///
    /// A row's mark reads these lists too, so the pool that pages the list
    /// feeds this into its content version, and a list that lands after a
    /// page filled refills that page.
    pub base_generation: u64,
    /// Absolute paths of currently-open buffers. Captured once at open time;
    /// not re-queried on scope toggle.
    pub(crate) buffer_paths: Vec<PathBuf>,
    /// Absolute paths of the open buffers with unsaved edits, the
    /// [`FinderScope::ModifiedBuffers`] base. Captured once at open time like
    /// [`Self::buffer_paths`].
    ///
    /// Sorted, because the row paint finds a row's dot here by binary search.
    pub(crate) dirty_buffer_paths: Vec<PathBuf>,
    /// Config-defined named scopes, compiled at open time in alphabetical
    /// (BTreeMap) order. Shift-Tab cycles through them after Modified.
    pub named_scopes: Vec<(String, GlobSet)>,
    /// Glob-filtered base for the active [`FinderScope::Named`] scope, or
    /// `None` before one is built.
    pub(crate) named_cache: Option<NamedCache>,
}

impl FileScopes {
    /// Build the scope state of a list that opens on `scope`.
    ///
    /// `modified` is the git-status query that feeds the Modified list, and
    /// `finder_scopes` holds the glob lists of the config's named scopes.
    pub fn new(
        scope: FinderScope,
        modified: (UnboundedReceiver<Vec<PathBuf>>, Task<()>),
        diff_paths: Option<Vec<PathBuf>>,
        buffer_paths: Vec<PathBuf>,
        dirty_buffer_paths: Vec<PathBuf>,
        finder_scopes: &BTreeMap<String, Vec<String>>,
    ) -> Self {
        Self {
            scope,
            modified_paths: Vec::new(),
            modified: Some(modified),
            diff_paths,
            base_generation: crate::picker::next_generation(),
            buffer_paths,
            dirty_buffer_paths,
            named_scopes: compile_named_scopes(finder_scopes),
            named_cache: None,
        }
    }

    /// Flip the scope and make `core` rerun its filter against the new base.
    ///
    /// Landing on [`FinderScope::Modified`] wants a fresh git status, but that
    /// query is the caller's to spawn via [`Self::set_modified_source`], since
    /// it belongs off this thread.
    ///
    /// The file scopes and the buffer scopes are separate cycles. The file
    /// scopes go All -> Modified -> each named scope -> AllWorkspaces -> All.
    /// A finder over a diff has [`FinderScope::Diff`] in Modified's place.
    /// [`FinderScope::Buffers`] and [`FinderScope::ModifiedBuffers`] flip with
    /// each other, so the buffer picker never enters a file scope. A finder
    /// reaches the buffer pair only through the dedicated `OpenBufferPicker`
    /// action.
    pub fn toggle(&mut self, core: &mut PathPicker) {
        self.scope = self.next_scope();
        core.picklist.selected = 0;
        // Force refilter + preview resync on next render against the new base.
        core.invalidate();
    }

    /// Point the Modified list at a freshly spawned git-status query, replacing
    /// any query still in flight.
    ///
    /// The paths already shown stay until the new answer lands, so a refresh
    /// never blinks the rows empty.
    pub(crate) fn set_modified_source(
        &mut self,
        rx: UnboundedReceiver<Vec<PathBuf>>,
        task: Task<()>,
    ) {
        self.modified = Some((rx, task));
    }

    /// Take the background git-status answer if it has arrived, replacing the
    /// modified list.
    ///
    /// Restamping the generation alone does not show the new list. The
    /// Modified base id keys on that generation, but
    /// [`PathPicker::refilter_with_base`] returns early while the query is
    /// unchanged and the filter still valid, which is exactly the state of
    /// `core` after an open. Invalidating `core` is what that method exists
    /// for. Only the scope actually reading the list needs it, since every
    /// other scope re-runs from [`Self::toggle`]'s own invalidate on the way
    /// in.
    pub fn pump_modified(&mut self, core: &mut PathPicker) {
        let Some((rx, _)) = self.modified.as_mut() else {
            return;
        };
        let Ok(paths) = rx.try_recv() else {
            return;
        };
        self.modified = None;
        self.modified_paths = paths;
        self.base_generation = crate::picker::next_generation();
        if self.scope == FinderScope::Modified {
            core.invalidate();
        }
    }

    /// The scope Shift-Tab lands on next.
    ///
    /// The file scopes cycle All -> Modified -> each named scope (alphabetical)
    /// -> AllWorkspaces -> All. A finder over a diff has Diff in Modified's
    /// place. Buffers and ModifiedBuffers flip with each other.
    pub(crate) fn next_scope(&self) -> FinderScope {
        self.next_scope_from(&self.scope)
    }

    /// The scopes that the header names as pills, in the order Shift-Tab walks
    /// them.
    ///
    /// The walk starts at [`FinderScope::Buffers`] for the buffer picker and at
    /// [`FinderScope::All`] for every file scope, and it steps until it comes
    /// back to its start. The header always names the scope on show, so a
    /// scope that the walk does not reach, such as a [`FinderScope::Modified`]
    /// that an open forced over a diff, takes the place after the first pill.
    pub(crate) fn scope_cycle(&self) -> Vec<FinderScope> {
        let start = match self.scope {
            FinderScope::Buffers | FinderScope::ModifiedBuffers => FinderScope::Buffers,
            _ => FinderScope::All,
        };
        let mut cycle = vec![start.clone()];
        let mut scope = self.next_scope_from(&start);
        // The walk returns to its start. The bound ends a walk that does not,
        // so the header still paints.
        while scope != start && cycle.len() <= self.named_scopes.len() + 4 {
            let next = self.next_scope_from(&scope);
            cycle.push(scope);
            scope = next;
        }
        if !cycle.contains(&self.scope) {
            cycle.insert(1, self.scope.clone());
        }
        cycle
    }

    /// Refilter `core` against the scope's base, handing back the scan of a
    /// scope that ranks on a worker.
    pub fn refilter(&mut self, core: &mut PathPicker, text: &str) -> Option<(u64, Scan)> {
        match self.scope.clone() {
            // The uncapped scopes are the whole repo walk, so their scan goes to
            // a worker and the caller spawns what this hands back.
            FinderScope::All | FinderScope::AllWorkspaces => core.begin_scan(text),
            FinderScope::Modified
            | FinderScope::Diff
            | FinderScope::Buffers
            | FinderScope::ModifiedBuffers => {
                self.refilter_listed(core, text);
                None
            },
            // A glob over the whole walk keeps up to all of it, so this scans
            // elsewhere like the uncapped scopes. A base small enough not to
            // need it costs one hop through the worker instead.
            FinderScope::Named(name) => {
                self.sync_named_cache(core, &name);
                // `core` is no part of the scopes, so the matcher reads the
                // cached base in place rather than cloning it.
                match &self.named_cache {
                    Some(cache) => {
                        let id = base_id(NAMED_BASE, cache.epoch, cache.filtered.len());
                        core.begin_scan_with_base(text, &cache.filtered, id)
                    },
                    None => None,
                }
            },
        }
    }

    /// Bring the rows of `core` up to date with `query` on this thread, by the
    /// scope on show.
    ///
    /// A named scope catches up against the cache it filters rather than the
    /// walk, which holds a different set of paths. A listed scope first takes
    /// a git-status answer that has landed.
    pub fn settle(&mut self, core: &mut PathPicker, query: &str) {
        match self.scope.clone() {
            FinderScope::All | FinderScope::AllWorkspaces => core.settle_scan(query),
            FinderScope::Named(name) => {
                self.sync_named_cache(core, &name);
                if let Some(cache) = &self.named_cache {
                    let id = base_id(NAMED_BASE, cache.epoch, cache.filtered.len());
                    core.settle_scan_with_base(query, &cache.filtered, id);
                }
            },
            FinderScope::Modified
            | FinderScope::Diff
            | FinderScope::Buffers
            | FinderScope::ModifiedBuffers => {
                self.pump_modified(core);
                self.refilter_listed(core, query);
            },
        }
    }

    /// The scope Shift-Tab lands on from `from`, by the cycle that
    /// [`Self::next_scope`] describes.
    fn next_scope_from(&self, from: &FinderScope) -> FinderScope {
        match from {
            FinderScope::All if self.diff_paths.is_some() => FinderScope::Diff,
            FinderScope::All => FinderScope::Modified,
            FinderScope::Modified | FinderScope::Diff => self
                .named_scopes
                .first()
                .map(|(name, _)| FinderScope::Named(name.clone()))
                .unwrap_or(FinderScope::AllWorkspaces),
            FinderScope::Named(current) => self
                .named_scopes
                .iter()
                .position(|(name, _)| name == current)
                .and_then(|idx| self.named_scopes.get(idx + 1))
                .map(|(name, _)| FinderScope::Named(name.clone()))
                .unwrap_or(FinderScope::AllWorkspaces),
            FinderScope::AllWorkspaces => FinderScope::All,
            FinderScope::Buffers => FinderScope::ModifiedBuffers,
            FinderScope::ModifiedBuffers => FinderScope::Buffers,
        }
    }

    /// Refilter `core` on this thread against the modified files, the diff's
    /// files, the open buffers, or the modified buffers, whichever list the
    /// scope shows.
    fn refilter_listed(&self, core: &mut PathPicker, query: &str) {
        // The tag stops two lists that share the finder's generation from
        // reading as each other. A scope flip invalidates too, but the tag does
        // not depend on that.
        let (base, id): (&[PathBuf], BaseId) = match &self.scope {
            FinderScope::Modified => (
                &self.modified_paths,
                base_id(
                    MODIFIED_BASE,
                    self.base_generation,
                    self.modified_paths.len(),
                ),
            ),
            FinderScope::Diff => {
                let paths = self.diff_paths.as_deref().unwrap_or_default();
                (paths, base_id(DIFF_BASE, self.base_generation, paths.len()))
            },
            FinderScope::Buffers => (
                &self.buffer_paths,
                base_id(BUFFERS_BASE, self.base_generation, self.buffer_paths.len()),
            ),
            FinderScope::ModifiedBuffers => (
                &self.dirty_buffer_paths,
                base_id(
                    DIRTY_BUFFERS_BASE,
                    self.base_generation,
                    self.dirty_buffer_paths.len(),
                ),
            ),
            FinderScope::All | FinderScope::AllWorkspaces | FinderScope::Named(_) => return,
        };
        core.refilter_with_base(query, base, id);
    }

    /// Bring [`Self::named_cache`] up to date with the walk of `core` under
    /// `name`.
    ///
    /// Tests only the paths the cache has not seen, so a streaming walk costs
    /// each path once across every batch rather than the whole list per batch.
    /// A scope name with no compiled globset matches nothing, and still marks
    /// its paths seen so they are not retested.
    fn sync_named_cache(&mut self, core: &PathPicker, name: &str) {
        let walked = core.all_paths.len();
        let reusable = self
            .named_cache
            .as_ref()
            .is_some_and(|cache| cache.name == name && cache.consumed <= walked);
        if !reusable {
            self.named_cache = Some(NamedCache {
                name: name.to_string(),
                filtered: Vec::new(),
                consumed: 0,
                epoch: crate::picker::next_generation(),
            });
        }

        let cache = self.named_cache.as_mut().expect("built above when absent");
        if cache.consumed == walked {
            return;
        }

        let Some((_, globset)) = self.named_scopes.iter().find(|(n, _)| n == name) else {
            cache.consumed = walked;
            return;
        };

        // Resolved once for the batch. `display_relative` reads the environment
        // and allocates for the home directory on every call.
        let home = paths::home_dir();
        let git_root = &core.git_root;
        for path in &core.all_paths[cache.consumed..] {
            let display = paths::display_relative_with_home(path, git_root, home.as_deref());
            if globset.is_match(display) {
                cache.filtered.push(path.clone());
            }
        }
        cache.consumed = walked;
    }
}

/// Drain `picker`'s walk, stopping it once it holds [`BROWSE_PATH_CAP`] paths.
///
/// Returns whether a batch arrived, as [`PathPicker::pump_walk`] does. A
/// directory browse and a fallback of ignored files walk outside the workspace
/// ignore rules, so they go through this rather than the plain pump.
pub(crate) fn pump_capped_walk(picker: &mut PathPicker) -> bool {
    let pumped = picker.pump_walk();
    if picker.all_paths.len() >= BROWSE_PATH_CAP {
        picker.all_paths.truncate(BROWSE_PATH_CAP);
        picker.stop_walk();
    }
    pumped
}

/// Split a `/` or `~/` path query into its directory and fuzzy partial.
///
/// The query splits at its last `/`. The part up to and including the slash is
/// the `typed_dir` shown before each row and, once `~` is resolved via `home`,
/// the absolute directory to walk. The part after is the fuzzy `partial`.
/// Returns `None` for a non-path query or a `~/` query with no `home`.
pub(crate) fn split_path_query(
    query: &str,
    home: Option<&str>,
) -> Option<(String, PathBuf, String)> {
    let last_slash = query.rfind('/')?;
    let typed_dir = &query[..=last_slash];
    let partial = query[last_slash + 1..].to_string();
    let root = if let Some(after) = typed_dir.strip_prefix("~/") {
        PathBuf::from(home?).join(after)
    } else if typed_dir.starts_with('/') {
        PathBuf::from(typed_dir)
    } else {
        return None;
    };
    Some((typed_dir.to_string(), root, partial))
}

/// Compile the config's named finder scopes into globsets, in BTreeMap
/// (alphabetical) order so Shift-Tab cycles them predictably.
///
/// Invalid globs and unbuildable sets are warn-logged and skipped, so one bad
/// pattern never breaks the finder.
pub fn compile_named_scopes(
    finder_scopes: &BTreeMap<String, Vec<String>>,
) -> Vec<(String, GlobSet)> {
    finder_scopes
        .iter()
        .filter_map(|(name, globs)| {
            let mut builder = GlobSetBuilder::new();
            for pattern in globs {
                match Glob::new(pattern) {
                    Ok(glob) => {
                        builder.add(glob);
                    },
                    Err(err) => tracing::warn!(
                        target: "stoat::finder",
                        scope = %name,
                        glob = %pattern,
                        %err,
                        "invalid finder scope glob, skipping"
                    ),
                }
            }
            match builder.build() {
                Ok(globset) => Some((name.clone(), globset)),
                Err(err) => {
                    tracing::warn!(
                        target: "stoat::finder",
                        scope = %name,
                        %err,
                        "invalid finder scope globset, skipping"
                    );
                    None
                },
            }
        })
        .collect()
}

/// Query git for currently-modified files (staged + unstaged), returning
/// absolute paths. Empty when no repo or no changes.
pub(crate) fn query_modified(git_host: &dyn GitHost, git_root: &Path) -> Vec<PathBuf> {
    let Some(repo) = git_host.discover(git_root) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = repo.changed_files().into_iter().map(|c| c.path).collect();
    paths.sort();
    paths.dedup();
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    /// Path used as the workspace root in walker unit tests. Every entry
    /// inserted into the FakeFs lives under this prefix; the helper below
    /// strips it so assertions compare repo-relative paths.
    const WALK_ROOT: &str = "/repo";

    fn seeded_fake_fs(files: &[(&str, &str)]) -> crate::host::FakeFs {
        let fs = crate::host::FakeFs::new();
        let root = Path::new(WALK_ROOT);
        fs.insert_files(
            files
                .iter()
                .map(|(rel, content)| (root.join(rel), content.as_bytes())),
        );
        fs
    }

    fn walked_rels(fs: &dyn FsHost) -> Vec<String> {
        let root = Path::new(WALK_ROOT);
        let mut rels: Vec<String> = fs
            .walk_workspace_files(root)
            .iter()
            .map(|p| p.strip_prefix(root).unwrap().to_string_lossy().into_owned())
            .collect();
        rels.sort();
        rels
    }

    #[test]
    fn walk_workspace_files_returns_files_not_dirs() {
        let fs = seeded_fake_fs(&[("a.rs", "a"), ("sub/b.rs", "b")]);
        assert_eq!(walked_rels(&fs), vec!["a.rs", "sub/b.rs"]);
    }

    #[test]
    fn walk_workspace_files_ignores_dot_git() {
        let fs = seeded_fake_fs(&[
            (".git/HEAD", "ref: refs/heads/main"),
            (".git/config", "[core]"),
            (".git/refs/heads/main", "deadbeef"),
            ("src/main.rs", "fn main() {}"),
        ]);
        assert_eq!(walked_rels(&fs), vec!["src/main.rs"]);
    }

    #[test]
    fn walk_workspace_files_ignores_baked_in_dirs() {
        let fs = seeded_fake_fs(&[
            ("target/debug/foo", "bin"),
            ("node_modules/pkg/index.js", "module.exports = {}"),
            ("src/main.rs", "fn main() {}"),
        ]);
        assert_eq!(walked_rels(&fs), vec!["src/main.rs"]);
    }

    #[test]
    fn walk_workspace_files_honors_stoatignore() {
        let fs = seeded_fake_fs(&[
            (".stoatignore", "vendor/\n"),
            ("vendor/blob.rs", "// generated"),
            ("src/main.rs", "fn main() {}"),
        ]);
        assert_eq!(
            walked_rels(&fs),
            vec![".stoatignore".to_string(), "src/main.rs".to_string()],
        );
    }

    #[test]
    fn walk_workspace_files_honors_nested_gitignore() {
        let fs = seeded_fake_fs(&[
            ("src/main.rs", "fn main() {}"),
            ("src/generated/.gitignore", "*.rs\n"),
            ("src/generated/auto.rs", "// auto"),
            ("src/generated/keep.txt", "keep"),
        ]);
        assert_eq!(
            walked_rels(&fs),
            vec![
                "src/generated/.gitignore".to_string(),
                "src/generated/keep.txt".to_string(),
                "src/main.rs".to_string(),
            ],
        );
    }

    #[test]
    fn walk_workspace_files_inner_negation_overrides_outer_ignore() {
        let fs = seeded_fake_fs(&[
            (".gitignore", "*.log\n"),
            ("trace.log", "outer"),
            ("logs/.gitignore", "!*.log\n"),
            ("logs/trace.log", "inner"),
        ]);
        assert_eq!(
            walked_rels(&fs),
            vec![
                ".gitignore".to_string(),
                "logs/.gitignore".to_string(),
                "logs/trace.log".to_string(),
            ],
        );
    }

    #[test]
    fn walk_workspace_files_still_walks_non_git_dotfiles() {
        let fs = seeded_fake_fs(&[
            (".claude/settings.json", "{}"),
            (".vscode/launch.json", "{}"),
            ("src/main.rs", "fn main() {}"),
        ]);
        assert_eq!(
            walked_rels(&fs),
            vec![
                ".claude/settings.json".to_string(),
                ".vscode/launch.json".to_string(),
                "src/main.rs".to_string(),
            ],
        );
    }

    // ----- TestHarness integration tests -----

    #[test]
    fn scope_persist_name_and_validation() {
        let named = BTreeMap::from([("code".to_string(), vec!["src/**".to_string()])]);

        assert_eq!(FinderScope::All.persist_name().as_deref(), Some("all"));
        assert_eq!(
            FinderScope::Modified.persist_name().as_deref(),
            Some("modified")
        );
        assert_eq!(
            FinderScope::Named("code".to_string())
                .persist_name()
                .as_deref(),
            Some("code")
        );
        assert_eq!(FinderScope::Buffers.persist_name(), None);
        assert_eq!(FinderScope::ModifiedBuffers.persist_name(), None);
        assert_eq!(FinderScope::Diff.persist_name(), None);

        assert_eq!(
            FinderScope::from_persist_name("all", &named),
            Some(FinderScope::All)
        );
        assert_eq!(
            FinderScope::from_persist_name("modified", &named),
            Some(FinderScope::Modified)
        );
        assert_eq!(
            FinderScope::from_persist_name("code", &named),
            Some(FinderScope::Named("code".to_string()))
        );
        assert_eq!(FinderScope::from_persist_name("ghost", &named), None);
        assert_eq!(
            FinderScope::from_persist_name("buffers", &named),
            None,
            "buffers is never a sticky or default scope"
        );
        assert_eq!(
            FinderScope::from_persist_name("modified_buffers", &named),
            None,
            "modified_buffers is never a sticky or default scope"
        );
        assert_eq!(
            FinderScope::from_persist_name("diff", &named),
            None,
            "diff is never a sticky or default scope"
        );
    }

    #[test]
    fn split_path_query_parses_path_shaped_queries() {
        let home = Some("/home/u");
        assert_eq!(
            split_path_query("/etc/ho", home),
            Some(("/etc/".to_string(), p("/etc/"), "ho".to_string()))
        );
        assert_eq!(
            split_path_query("~/proj/sto", home),
            Some(("~/proj/".to_string(), p("/home/u/proj"), "sto".to_string()))
        );
        assert_eq!(
            split_path_query("~/", home),
            Some(("~/".to_string(), p("/home/u"), String::new()))
        );
        assert_eq!(
            split_path_query("/", home),
            Some(("/".to_string(), p("/"), String::new()))
        );
        assert_eq!(split_path_query("foo", home), None, "not path-shaped");
        assert_eq!(
            split_path_query("foo/bar", home),
            None,
            "not / or ~/ prefixed"
        );
        assert_eq!(split_path_query("~/x", None), None, "no HOME");
    }
}
