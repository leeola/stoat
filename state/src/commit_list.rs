use crate::{
    commit_graph::{self, GraphRow},
    host::{CommitFileChange, CommitInfo, GitRepo},
    pane::View,
    review_session::DiffDocument,
};
use serde::{Deserialize, Serialize};
use slotmap::new_key_type;
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use stoat_scheduler::Task;
use tokio::sync::Notify;

/// Commits whose built preview a surface keeps around.
///
/// Small because only the selected commit is ever rendered. The rest are held
/// so stepping back over ground already walked is instant, which a handful
/// covers.
const PREVIEW_CACHE_CAP: usize = 8;

new_key_type! {
    /// Workspace-scoped key for a [`CommitListState`] in the workspace's list
    /// collection, which a [`View::Commits`] pane names.
    pub struct CommitListId;
}

/// One commits list, which a pane shows through [`View::Commits`] and a
/// [`crate::workspace::Workspace`] holds in its list collection.
///
/// Held by the workspace rather than by the pane, as a terminal session is, so
/// a parked tab's list keeps its pages and its selection while the tab is out
/// of sight.
///
/// The log is virtualized: `commits` holds only the pages fetched so
/// far, and a [`CommitListState::pending_load`] task is spawned when
/// the cursor approaches the tail. Previews are likewise lazy: each
/// selected sha triggers a background build of a [`DiffDocument`] that
/// the right pane paints.
///
/// A saved session keeps a list as a [`CommitListSnap`], the reader's place
/// without the pages, which reload.
pub struct CommitListState {
    pub workdir: PathBuf,
    /// The repository the list walks, held rather than rediscovered.
    ///
    /// Every paging and preview handler needs it, and discovery walks the
    /// filesystem upward for a `.git`. The screen cannot outlive the workdir it
    /// opened over, so one handle answers for the life of the list.
    pub repo: Arc<dyn GitRepo>,
    pub commits: Vec<CommitInfo>,
    /// The lane layout of [`Self::commits`], and the lanes its widest row
    /// needs, laid out again whenever a page lands.
    pub graph: (Vec<GraphRow>, u16),
    /// The refs pointing into the history, as the last landed page read them.
    pub refs: CommitRefs,
    /// The moment the list measures each commit's age against, in unix epoch
    /// seconds.
    ///
    /// Read when the list opens or reloads, so the ages hold still while the
    /// reader scrolls rather than drifting under them.
    pub now_epoch: i64,
    /// True once a load returned fewer commits than it asked for, which is the
    /// walk reaching the history's roots, so no later page exists.
    pub reached_end: bool,
    pub selected: usize,
    pub scroll_top: usize,
    /// Rows visible in the left list pane on the most recent render.
    /// Updated by `render_commits`; read by navigation handlers that
    /// need to keep the selection in view. Zero until first paint.
    pub viewport_rows: usize,
    pub pending_load: Option<Task<PageLoad>>,
    pub summaries: HashMap<String, Vec<CommitFileChange>>,
    /// The message body of each commit whose preview landed, the text after
    /// its summary line, kept beside [`Self::summaries`] because one job reads
    /// both. A commit with no body has no entry.
    pub bodies: HashMap<String, String>,
    pub preview_sessions: PreviewCache,
    pub pending_preview: Option<PendingPreview>,
    /// Last sha the user requested a preview for. Tracked so a stale
    /// pending task (if the user scrolled past) can be discarded on
    /// completion.
    pub requested_preview: Option<String>,
    /// First preview line shown in the detail pane, counted over every changed
    /// file's lines end to end as a unified diff shows them. A file without a
    /// changed line of text, such as a moved file or an image, counts as one.
    ///
    /// The file that holds the line is the file the preview shows, and `Enter`
    /// opens the first file from there on that has a changed line of text.
    ///
    /// Clamped by the render, where the diff's line count and the pane's height
    /// are both known. Reset to zero whenever the selection moves, because the
    /// offset belongs to the diff under it rather than to the pane.
    pub preview_scroll: usize,
    /// Lines that the half-page keys step [`Self::preview_scroll`] by, up and
    /// down, as the most recent render measured them.
    ///
    /// The render knows which lines and files the detail pane shows, and a step
    /// passes none of them unseen. Zero until the first paint.
    pub half_page: [u16; 2],
    /// The input mode while the list's pane is focused, which the keymap's
    /// `mode == normal` guard on the commits bindings reads.
    ///
    /// The list's own, as a terminal session holds its own, so a chord left
    /// pending on another pane never carries into the list.
    pub mode: String,
    /// The view the list replaced in its pane, which closing the list puts
    /// back.
    pub covered: Option<View>,
    /// The saved selection a restored list moves onto once its first load
    /// lands.
    ///
    /// That load searches the history for the commit in one pool task, so the
    /// selection lands in one step, or drops when the commit is gone from the
    /// history.
    pub pending_selection: Option<SavedSelection>,
}

pub struct PendingPreview {
    pub sha: String,
    pub task: Task<PreviewLoad>,
}

/// Where a list's selection stood when its session was saved.
///
/// The commit is a sha rather than an index, because new commits on top shift
/// the indices, and a restored list loads its pages in the background.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSelection {
    pub sha: String,
    /// The selection's row below the top of the list, so the commit comes
    /// back where it stood on screen.
    pub row: usize,
}

/// What a saved session keeps of one commits list, keyed in the session file
/// by the id its pane names.
///
/// The pages and the previews reload from the repository, so only the reader's
/// place survives.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CommitListSnap {
    pub selection: Option<SavedSelection>,
    /// The view the list covered. Only an editor, an image, or a label is
    /// kept, because any other view names a live session the restore does not
    /// bring back, and a fresh session gives its id to an unrelated one.
    pub covered: Option<View>,
}

/// What one background preview build produces.
///
/// Both halves come from the same task because both read the same commit, and
/// a caller that reads one on the run loop pays for the tree walk there.
pub struct PreviewLoad {
    /// The commit's file-change summary, or `None` from a surface that paints
    /// none. Distinct from an empty list, which is a commit that changed
    /// nothing.
    pub summary: Option<Vec<CommitFileChange>>,
    /// The commit's full message, or `None` from a surface that paints no
    /// message, and for a message that is not UTF-8.
    pub message: Option<String>,
    /// `None` when the commit yields no diff to show, which is a final answer
    /// rather than a failure to retry.
    pub document: Option<DiffDocument>,
}

/// What one background load of a list's history produces.
pub struct PageLoad {
    /// The commits to append to the list, newest first.
    pub commits: Vec<CommitInfo>,
    /// Whether the walk ended inside this load, so no later page exists.
    pub reached_end: bool,
    /// What the load learned of the pending selection's commit.
    pub selection: SelectionSearch,
    /// The refs, read with the page so the graph and the badges mark the refs
    /// the repository holds when the page lands.
    pub refs: CommitRefs,
}

/// The refs that point at commits in a list's history, which mark the rows
/// they point at.
///
/// Each map takes a full sha to the names pointing at it, sorted. A local
/// branch is also a tip in the lane graph.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitRefs {
    /// The commit HEAD resolves to.
    pub head: Option<String>,
    /// The branch HEAD is attached to, `None` when HEAD is detached.
    pub head_branch: Option<String>,
    pub local: HashMap<String, Vec<String>>,
    /// Remote-tracking branches, such as `origin/main`.
    pub remote: HashMap<String, Vec<String>>,
    pub tags: HashMap<String, Vec<String>>,
}

/// What a load learned of a restored selection's commit.
pub enum SelectionSearch {
    /// The load read one page and did not look for the commit.
    NotAsked,
    /// The commit sits at this index of the load's own commits.
    Found(usize),
    /// The walk ended without the commit, which is gone from the history.
    Gone,
}

/// Built diff previews for the commits a surface's selection has rested on,
/// capped so a long history cannot grow one without bound.
///
/// A [`DiffDocument`] carries both sides' text and span vectors for every file
/// its commit touched, so these are not cheap to keep and walking a few hundred
/// commits would keep all of them. Past [`PREVIEW_CACHE_CAP`] the least
/// recently used is dropped, and rebuilt from scratch if the selection returns
/// to it.
///
/// A [`DiffDocument`] rather than anything richer, because a preview reads a
/// diff and stages nothing in it.
///
/// Shared by the commits view and the commit picker, which both build previews
/// the same way. [`PendingPreview`] is the in-flight half of it.
#[derive(Default)]
pub struct PreviewCache {
    sessions: HashMap<String, Option<Arc<DiffDocument>>>,
    /// Cached shas, least recently used first, so eviction takes the front.
    recent: VecDeque<String>,
}

/// What [`PreviewCache`] knows about one commit's preview.
pub enum Preview<'a> {
    /// No build has finished for this commit, so a caller paints "loading".
    Unbuilt,
    /// A build finished and the commit changed nothing.
    ///
    /// Distinct from [`Self::Unbuilt`] because it is a final answer. A caller
    /// that treats it as "still loading" waits forever, and a pump that does
    /// so asks for the same build on every pass.
    Empty,
    /// The built diff.
    Built(&'a Arc<DiffDocument>),
}

impl PreviewCache {
    /// Whether `sha` is cached, marking it most recently used when it is.
    ///
    /// This is the call a preview sync makes to decide whether to build, so
    /// asking and recording are the same act and no caller can do one without
    /// the other.
    pub fn mark_used(&mut self, sha: &str) -> bool {
        if !self.sessions.contains_key(sha) {
            return false;
        }
        if let Some(at) = self.recent.iter().position(|held| held == sha) {
            self.recent.remove(at);
        }
        self.recent.push_back(sha.to_owned());
        true
    }

    /// What is known about `sha`'s preview, without counting as a use.
    ///
    /// Render reads this per frame for the selected commit alone, which would
    /// say nothing [`Self::mark_used`] has not already said for that same sha.
    pub fn get(&self, sha: &str) -> Preview<'_> {
        match self.sessions.get(sha) {
            None => Preview::Unbuilt,
            Some(None) => Preview::Empty,
            Some(Some(document)) => Preview::Built(document),
        }
    }

    /// Cache a built `document` for `sha` as the most recently used, dropping
    /// the least recently used when that puts the cache over the cap.
    pub fn insert(&mut self, sha: String, document: Arc<DiffDocument>) {
        self.record(sha, Some(document));
    }

    /// Record that `sha` was built and produced no diff.
    ///
    /// Held like any other answer, and evicted like one, so a commit that
    /// changed nothing is asked about once rather than on every pump pass.
    pub fn insert_empty(&mut self, sha: String) {
        self.record(sha, None);
    }

    fn record(&mut self, sha: String, document: Option<Arc<DiffDocument>>) {
        if let Some(at) = self.recent.iter().position(|held| *held == sha) {
            self.recent.remove(at);
        }
        self.recent.push_back(sha.clone());
        self.sessions.insert(sha, document);

        while self.recent.len() > PREVIEW_CACHE_CAP {
            if let Some(oldest) = self.recent.pop_front() {
                self.sessions.remove(&oldest);
            }
        }
    }

    /// Drop every cached session, for a walk starting over on different
    /// commits.
    ///
    /// The use order goes with them. Leaving it would corrupt nothing, since a
    /// stale name only ever evicts a session already gone, but it would leave
    /// the two halves describing different sets for any later change to trip
    /// over.
    pub fn clear(&mut self) {
        self.sessions.clear();
        self.recent.clear();
    }
}

impl CommitListState {
    pub fn new(workdir: PathBuf, repo: Arc<dyn GitRepo>, now_epoch: i64) -> Self {
        Self {
            workdir,
            repo,
            commits: Vec::new(),
            graph: (Vec::new(), 0),
            refs: CommitRefs::default(),
            now_epoch,
            reached_end: false,
            selected: 0,
            scroll_top: 0,
            viewport_rows: 0,
            pending_load: None,
            summaries: HashMap::new(),
            bodies: HashMap::new(),
            preview_sessions: PreviewCache::default(),
            pending_preview: None,
            requested_preview: None,
            preview_scroll: 0,
            half_page: [0; 2],
            mode: "normal".to_string(),
            covered: None,
            pending_selection: None,
        }
    }

    /// The list's place as a saved session keeps it.
    ///
    /// A selection still waiting on its page is the place, since the reader
    /// has not left it.
    pub fn snapshot(&self) -> CommitListSnap {
        CommitListSnap {
            selection: self.pending_selection.clone().or_else(|| {
                self.selected_sha().map(|sha| SavedSelection {
                    sha: sha.to_string(),
                    row: self.selected.saturating_sub(self.scroll_top),
                })
            }),
            covered: self.covered.clone().filter(|view| {
                matches!(view, View::Editor(_) | View::Image { .. } | View::Label(_))
            }),
        }
    }

    pub fn selected_sha(&self) -> Option<&str> {
        self.commits.get(self.selected).map(|c| c.sha.as_str())
    }

    /// Keep `selected` within `[scroll_top, scroll_top + height)`.
    pub fn ensure_selected_visible(&mut self, height: usize) {
        if height == 0 {
            return;
        }
        if self.selected < self.scroll_top {
            self.scroll_top = self.selected;
        } else if self.selected >= self.scroll_top + height {
            self.scroll_top = self.selected + 1 - height;
        }
    }

    /// Move selection down by `step`, clamping at the last loaded
    /// commit. Returns true if the position changed.
    pub fn move_down(&mut self, step: usize) -> bool {
        if self.commits.is_empty() {
            return false;
        }
        let max = self.commits.len() - 1;
        let prev = self.selected;
        self.selected = (self.selected + step).min(max);
        self.selected != prev
    }

    pub fn move_up(&mut self, step: usize) -> bool {
        let prev = self.selected;
        self.selected = self.selected.saturating_sub(step);
        self.selected != prev
    }

    pub fn move_to_first(&mut self) -> bool {
        let prev = self.selected;
        self.selected = 0;
        self.selected != prev
    }

    /// Move selection to `index`, clamping at the last loaded commit.
    /// Returns true if the position changed.
    pub fn move_to(&mut self, index: usize) -> bool {
        if self.commits.is_empty() {
            return false;
        }
        let prev = self.selected;
        self.selected = index.min(self.commits.len() - 1);
        self.selected != prev
    }

    pub fn move_to_last(&mut self) -> bool {
        if self.commits.is_empty() {
            return false;
        }
        let prev = self.selected;
        self.selected = self.commits.len() - 1;
        self.selected != prev
    }

    /// Poll the in-flight log-load task. On completion, appends results
    /// to `commits` and updates `reached_end`. Returns true when a
    /// result landed, which tells the caller to redraw.
    ///
    /// The lanes are laid out again over every loaded commit, because a page
    /// continues lanes the pages above it opened.
    ///
    /// A load that found the pending selection's commit selects it on the row
    /// it stood on. One that found the commit gone ends the wait and leaves the
    /// selection where it is.
    ///
    /// A load still running wakes `redraw_notify` when it lands, so the next
    /// pass collects it.
    pub fn poll_pending_load(&mut self, redraw_notify: &Arc<Notify>) -> bool {
        let Some(mut task) = self.pending_load.take() else {
            return false;
        };
        let waker = stoat_scheduler::notify_waker(redraw_notify);
        let mut cx = Context::from_waker(&waker);
        match Pin::new(&mut task).poll(&mut cx) {
            Poll::Ready(load) => {
                let loaded_before = self.commits.len();
                self.commits.extend(load.commits);
                self.graph = commit_graph::assign_lanes(&self.commits);
                self.refs = load.refs;
                self.reached_end = load.reached_end;
                match load.selection {
                    SelectionSearch::NotAsked => {},
                    SelectionSearch::Found(index) => {
                        if let Some(pending) = self.pending_selection.take() {
                            self.selected = loaded_before + index;
                            self.scroll_top = self.selected.saturating_sub(pending.row);
                        }
                    },
                    SelectionSearch::Gone => self.pending_selection = None,
                }
                true
            },
            Poll::Pending => {
                self.pending_load = Some(task);
                false
            },
        }
    }

    /// Poll the in-flight preview task. On completion, caches the
    /// session under its sha. Returns true when a result landed.
    ///
    /// A preview still running wakes `redraw_notify` when it lands.
    pub fn poll_pending_preview(&mut self, redraw_notify: &Arc<Notify>) -> bool {
        let Some(mut pending) = self.pending_preview.take() else {
            return false;
        };
        let waker = stoat_scheduler::notify_waker(redraw_notify);
        let mut cx = Context::from_waker(&waker);
        match Pin::new(&mut pending.task).poll(&mut cx) {
            Poll::Ready(load) => {
                if let Some(summary) = load.summary {
                    self.summaries.insert(pending.sha.clone(), summary);
                }
                let body = load.message.as_deref().map_or("", message_body);
                if !body.is_empty() {
                    self.bodies.insert(pending.sha.clone(), body.to_string());
                }
                match load.document {
                    Some(document) => self
                        .preview_sessions
                        .insert(pending.sha, Arc::new(document)),
                    None => self.preview_sessions.insert_empty(pending.sha),
                }
                true
            },
            Poll::Pending => {
                self.pending_preview = Some(pending);
                false
            },
        }
    }
}

/// The text of a commit `message` after its summary line.
///
/// The blank lines around it are trimmed, so a message of one line has an
/// empty body.
fn message_body(message: &str) -> &str {
    message.split_once('\n').map_or("", |(_, rest)| rest.trim())
}

#[cfg(test)]
mod tests {
    use super::{PREVIEW_CACHE_CAP, Preview, PreviewCache, message_body};
    use crate::review_session::DiffDocument;
    use std::sync::Arc;

    impl PreviewCache {
        fn cache_session(&mut self, sha: &str) {
            self.insert(sha.to_owned(), Arc::new(DiffDocument::default()));
        }
    }

    /// A cache holding `count` sessions, `sha0` the least recently used.
    fn filled_cache(count: usize) -> PreviewCache {
        let mut cache = PreviewCache::default();
        for n in 0..count {
            cache.cache_session(&format!("sha{n}"));
        }
        cache
    }

    fn held(cache: &PreviewCache, shas: &[&str]) -> Vec<bool> {
        shas.iter()
            .map(|sha| matches!(cache.get(sha), Preview::Built(_)))
            .collect()
    }

    #[test]
    fn caching_past_the_cap_drops_the_least_recently_used() {
        let mut cache = filled_cache(PREVIEW_CACHE_CAP);
        cache.cache_session("overflow");

        assert_eq!(
            held(&cache, &["sha0", "sha1", "overflow"]),
            [false, true, true],
            "the oldest goes, the rest and the newcomer stay"
        );
    }

    #[test]
    fn marking_an_older_sha_used_spares_it_from_the_next_eviction() {
        let mut cache = filled_cache(PREVIEW_CACHE_CAP);

        assert!(cache.mark_used("sha0"), "the oldest is still cached");
        cache.cache_session("overflow");

        assert_eq!(
            held(&cache, &["sha0", "sha1", "overflow"]),
            [true, false, true],
            "the sha just used is spared and the one behind it goes instead"
        );
    }

    #[test]
    fn marking_a_sha_that_was_never_cached_reports_it_missing() {
        let mut cache = filled_cache(1);
        assert_eq!(
            [cache.mark_used("sha0"), cache.mark_used("absent")],
            [true, false],
            "only a cached sha counts as a use"
        );
    }

    #[test]
    fn a_body_is_the_message_past_its_summary_line() {
        assert_eq!(
            [
                message_body("feat: x\n\nWhy it matters.\n\nMore.\n"),
                message_body("feat: x\n"),
                message_body("feat: x"),
            ],
            ["Why it matters.\n\nMore.", "", ""],
        );
    }

    #[test]
    fn clearing_drops_every_session() {
        let mut cache = filled_cache(3);
        cache.clear();
        assert_eq!(
            held(&cache, &["sha0", "sha1", "sha2"]),
            [false, false, false],
            "a restarted walk previews nothing it cached for the old one"
        );
    }
}
