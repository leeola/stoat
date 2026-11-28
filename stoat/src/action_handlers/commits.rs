use crate::{
    app::{Stoat, UpdateEffect},
    commit_list::{
        CommitListId, CommitListSnap, CommitListState, CommitRefs, PageLoad, SavedSelection,
        SelectionSearch,
    },
    commit_picker,
    display_map::syntax_theme::SyntaxStyles,
    pane::{PaneId, View},
    review_session::DiffDocument,
    view_lifecycle::EditorDisposal,
    workspace::{diff::BaseHighlightCache, Workspace},
};
use std::{collections::HashMap, sync::Arc};

const COMMITS_INITIAL_PAGE: usize = 64;
const COMMITS_PREFETCH_GAP: usize = 8;
const COMMITS_PAGE_STEP: usize = 16;

#[derive(Copy, Clone, Debug)]
pub(crate) enum CommitStep {
    Up(usize),
    Down(usize),
    PageUp,
    PageDown,
    First,
    Last,
    /// The row at a 0-based index, clamped to the last loaded commit.
    Nth(usize),
}

/// Show a commits list in the focused pane, over the view the pane showed.
///
/// The bare command toggles the list, as `:diff-files` does, and
/// `CommitsRefresh` stays the reload. A diff opened from the list stands over
/// it, so there the command leaves the diff, and the covered list returns with
/// its selection and loaded pages intact.
///
/// Each pane opens a list of its own, so a list in another pane or another tab
/// keeps its place. Outside a git repository nothing changes.
///
/// The list widens its pane into a full-window screen. A layout action pressed
/// on it closes the list rather than leaving it narrow beside a split.
pub fn open_commits(stoat: &mut Stoat) -> UpdateEffect {
    if stoat.active_workspace().focused_commits_id().is_some() {
        return close_commits(stoat);
    }
    let focus = stoat.active_workspace().panes.focus();
    if covered_commits(stoat.active_workspace(), focus).is_some() {
        super::review::exit_diff_view(stoat);
        restore_covered_commits(stoat, focus);
        return UpdateEffect::Redraw;
    }

    let covered = stoat.active_workspace().panes.pane(focus).view.clone();
    let Some(id) = spawn_commit_list(stoat, Some(covered), None) else {
        return UpdateEffect::None;
    };

    // The diff ends before the list covers its editor, as the user ends one by
    // hand, so the editor comes back plain when the list closes. The helper
    // gates itself, so a plain pane, widened or not, is untouched. It reads the
    // focused editor, which is why it runs before the list takes the pane.
    super::review::exit_diff_view(stoat);

    let panes = &mut stoat.active_workspace_mut().panes;
    panes.pane_mut(focus).view = View::Commits(id);
    panes.widen(focus);

    drain_commits_tasks(stoat, id);
    ensure_selected_preview(stoat, id);
    drain_commits_tasks(stoat, id);
    UpdateEffect::Redraw
}

/// Start a fresh list for every commits pane of the active workspace whose list
/// did not survive, then point the pane at it.
///
/// The panes of every tab count, a parked one included, so a tab shows a live
/// list when the reader next switches to it.
///
/// A commits pane rides `PaneTree` serde as [`View::Commits`], but the list is
/// live state the session file does not hold, so the id is dead after a restore
/// or a workspace copy. Each dead pane gets a list of its own at the place the
/// session saved for that id. One pool task searches the history for the saved
/// commit, and the selection returns to its commit and row when that search
/// lands. The view the list covered stays for a close to return to.
pub fn respawn_commits_panes(stoat: &mut Stoat) {
    let dead_panes = {
        let ws = stoat.active_workspace();
        ws.pane_trees()
            .enumerate()
            .flat_map(|(tree, panes)| {
                panes
                    .split_pane_ids()
                    .into_iter()
                    .filter_map(move |id| match panes.pane(id).view {
                        View::Commits(list) if !ws.commit_lists.contains_key(list) => {
                            Some((tree, id, list))
                        },
                        _ => None,
                    })
            })
            .collect::<Vec<(usize, PaneId, CommitListId)>>()
    };

    // `pane_trees_mut` walks the trees in the order `pane_trees` does, so the
    // index collected above names the same tree here.
    for (tree, pane_id, dead) in dead_panes {
        let place = stoat
            .active_workspace_mut()
            .restored_commit_lists
            .remove(&dead)
            .unwrap_or_default();
        let view = respawned_list_view(stoat, place);
        if let Some(panes) = stoat.active_workspace_mut().pane_trees_mut().nth(tree) {
            panes.pane_mut(pane_id).view = view;
        }
    }

    // A place no pane claims belongs to a list that stood behind a diff when
    // the session saved. A pane's `prev_view` is not saved, so nothing reaches
    // that list again.
    stoat.active_workspace_mut().restored_commit_lists.clear();
}

/// The view a respawned commits pane shows, which is a fresh list at the saved
/// `place`.
///
/// Outside a git repository the pane shows the view the list covered, as
/// closing the list does, or a `Commits (closed)` label when the place holds
/// none. A restore keeps a covered view only when it resolves, so the view is
/// live here.
fn respawned_list_view(stoat: &mut Stoat, place: CommitListSnap) -> View {
    let covered = place.covered.clone();
    let Some(id) = spawn_commit_list(stoat, place.covered, place.selection) else {
        return covered.unwrap_or_else(|| View::Label("Commits (closed)".into()));
    };
    View::Commits(id)
}

/// Start a commits list over the active workspace's repository, with its first
/// load in flight, and add it to the workspace's lists.
///
/// `covered` is the view the list replaces in its pane, which closing the list
/// puts back. `selection` is a restored list's saved place, which the first
/// load searches the history for in place of reading one page. Returns `None`
/// and adds nothing outside a git repository.
fn spawn_commit_list(
    stoat: &mut Stoat,
    covered: Option<View>,
    selection: Option<SavedSelection>,
) -> Option<CommitListId> {
    let git_root = stoat.active_workspace().git_root.clone();
    let Some(repo) = stoat.git_host.discover(&git_root) else {
        tracing::warn!(target: "stoat::review", "spawn_commit_list: not inside a git repository");
        return None;
    };
    let Some(workdir) = repo.workdir() else {
        tracing::warn!(target: "stoat::review", "spawn_commit_list: git repo has no workdir");
        return None;
    };

    let now_epoch = commit_picker::now_epoch(&stoat.executor);
    let mut state = CommitListState::new(workdir, repo.clone(), now_epoch);
    state.covered = covered;
    state.pending_load = Some(spawn_first_load(stoat, repo, selection.as_ref()));
    state.pending_selection = selection;
    Some(stoat.active_workspace_mut().commit_lists.insert(state))
}

/// Close the list the focused pane shows and put back the view it covered.
///
/// A covered view that is gone closes the pane instead. The pane tree keeps
/// its last pane, so a last pane gets a fresh scratch editor.
pub(super) fn close_commits(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let Some(id) = ws.focused_commits_id() else {
        return UpdateEffect::None;
    };
    let covered = ws.commit_lists.remove(id).and_then(|list| list.covered);
    let focus = ws.panes.focus();
    if ws.panes.widened() == Some(focus) {
        ws.panes.unwiden();
    }

    if crate::view_lifecycle::view_is_live(ws, covered.as_ref()) {
        super::pane::show_view_or_scratch(stoat, focus, covered);
    } else if !super::pane::close_pane_by_id(stoat, focus) {
        super::pane::show_view_or_scratch(stoat, focus, None);
    }
    stoat.set_focused_mode("normal".to_string());
    UpdateEffect::Redraw
}

/// The live list pane `pane` covers, where a diff opened from the list stands
/// in front of it.
pub fn covered_commits(ws: &Workspace, pane: PaneId) -> Option<CommitListId> {
    match ws.panes.pane(pane).prev_view {
        Some(View::Commits(id)) if ws.commit_lists.contains_key(id) => Some(id),
        _ => None,
    }
}

/// Put the list pane `pane` covers back on screen, in place of the editor a
/// diff opened from the list put in front of it.
///
/// Returns `false` and changes nothing when the pane covers no live list. The
/// editor in front goes unless another pane shows it, and the pane widens
/// again, since the widen belongs to the list.
pub(crate) fn restore_covered_commits(stoat: &mut Stoat, pane: PaneId) -> bool {
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let Some(id) = covered_commits(ws, pane) else {
        return false;
    };

    let shown = ws.panes.pane_mut(pane);
    shown.prev_view = None;
    let front = std::mem::replace(&mut shown.view, View::Commits(id));
    crate::view_lifecycle::dispose_view(ws, &executor, front, EditorDisposal::GcIfUnreferenced);
    ws.panes.widen(pane);
    true
}

pub(crate) fn commits_step(stoat: &mut Stoat, step: CommitStep) -> UpdateEffect {
    let Some(id) = stoat.active_workspace().focused_commits_id() else {
        return UpdateEffect::None;
    };
    let moved = {
        let Some(state) = stoat.active_workspace_mut().commit_lists.get_mut(id) else {
            return UpdateEffect::None;
        };
        // A step leaves the saved place, so a restore still waiting on its page
        // no longer moves the selection out from under the reader.
        state.pending_selection = None;
        let moved = match step {
            CommitStep::Up(n) => state.move_up(n),
            CommitStep::Down(n) => state.move_down(n),
            CommitStep::PageUp => state.move_up(COMMITS_PAGE_STEP),
            CommitStep::PageDown => state.move_down(COMMITS_PAGE_STEP),
            CommitStep::First => state.move_to_first(),
            CommitStep::Last => state.move_to_last(),
            CommitStep::Nth(index) => state.move_to(index),
        };
        let height = state.viewport_rows;
        state.ensure_selected_visible(height);
        // The offset belongs to the diff the selection rests on, so a new
        // commit starts its preview at the top rather than partway down
        // whatever the last one was scrolled to.
        if moved {
            state.preview_scroll = 0;
        }
        moved
    };
    if !moved {
        return UpdateEffect::None;
    }
    maybe_spawn_next_page(stoat, id);
    ensure_selected_preview(stoat, id);
    drain_commits_tasks(stoat, id);
    UpdateEffect::Redraw
}

/// Scroll the detail pane's diff by `rows`, negative toward the top.
///
/// The render clamps the offset against the diff's length and the pane's
/// height, so this only has to keep it off the top. Nothing here knows how
/// long the diff is, and a second answer to that question drifts from the
/// render's.
pub(crate) fn commits_detail_scroll(stoat: &mut Stoat, rows: i32) -> UpdateEffect {
    let Some(state) = stoat.active_workspace_mut().focused_commits_mut() else {
        return UpdateEffect::None;
    };
    let by = rows.unsigned_abs() as usize;
    state.preview_scroll = match rows > 0 {
        true => state.preview_scroll.saturating_add(by),
        false => state.preview_scroll.saturating_sub(by),
    };
    UpdateEffect::Redraw
}

/// Step the detail pane by half its height, the way every list modal's
/// preview steps under the same keys.
///
/// The pane's height comes from the same rect the pointer hit-tests, so a key
/// step and a wheel notch read one geometry.
pub(super) fn commits_detail_half_page(stoat: &mut Stoat, dir: i32) -> UpdateEffect {
    let ws = stoat.active_workspace();
    let pane = ws.panes.pane(ws.panes.focus()).area;
    let Some(rect) = crate::render::commits::commits_detail_rect(pane, stoat.commits_split) else {
        return UpdateEffect::None;
    };
    commits_detail_scroll(stoat, (rect.height as i32 / 2).max(1) * dir)
}

pub(super) fn commits_refresh(stoat: &mut Stoat) -> UpdateEffect {
    let Some(id) = stoat.active_workspace().focused_commits_id() else {
        return UpdateEffect::None;
    };
    if !reload_list(stoat, id) {
        return UpdateEffect::None;
    }
    UpdateEffect::Redraw
}

/// Reload every commits list of the active workspace.
///
/// A rebase rewrites the history each list shows, and no list needs focus at
/// the finish. An edit stop opens its file in front of the list it came from.
pub(super) fn reload_every_list(stoat: &mut Stoat) {
    let ids: Vec<CommitListId> = stoat.active_workspace().commit_lists.keys().collect();
    for id in ids {
        reload_list(stoat, id);
    }
}

/// Load list `id` again from the top of its repo's history, dropping the
/// commits, the selection, and the previews it held.
///
/// Returns `false` when the active workspace holds no list `id`.
fn reload_list(stoat: &mut Stoat, id: CommitListId) -> bool {
    let Some((repo, selection)) = stoat
        .active_workspace()
        .commit_lists
        .get(id)
        .map(|s| (s.repo.clone(), s.pending_selection.clone()))
    else {
        return false;
    };
    let task = spawn_first_load(stoat, repo, selection.as_ref());
    let now_epoch = commit_picker::now_epoch(&stoat.executor);
    let ws = stoat.active_workspace_mut();
    if let Some(state) = ws.commit_lists.get_mut(id) {
        state.now_epoch = now_epoch;
        state.commits.clear();
        state.graph = (Vec::new(), 0);
        state.reached_end = false;
        state.selected = 0;
        state.scroll_top = 0;
        state.preview_scroll = 0;
        state.summaries.clear();
        state.bodies.clear();
        state.preview_sessions.clear();
        state.pending_preview = None;
        state.requested_preview = None;
        state.pending_load = Some(task);
    }
    drain_commits_tasks(stoat, id);
    ensure_selected_preview(stoat, id);
    drain_commits_tasks(stoat, id);
    true
}

/// Start the next page load for list `id` when its selection comes near the
/// tail of the loaded window.
///
/// Does nothing while a load is in flight or after the walk reached a root
/// commit.
fn maybe_spawn_next_page(stoat: &mut Stoat, id: CommitListId) {
    let Some(state) = stoat.active_workspace().commit_lists.get(id) else {
        return;
    };
    if state.pending_load.is_some() || state.reached_end {
        return;
    }
    let loaded = state.commits.len();
    if loaded == 0 || state.selected + COMMITS_PREFETCH_GAP < loaded {
        return;
    }
    let first_sha = state.commits[0].sha.clone();
    let repo = state.repo.clone();
    let task = spawn_commit_log_load(
        &stoat.executor,
        repo,
        Some(first_sha),
        loaded,
        stoat.redraw_notify.clone(),
    );
    if let Some(state) = stoat.active_workspace_mut().commit_lists.get_mut(id) {
        state.pending_load = Some(task);
    }
}

/// Spawn a background preview build for the selection of list `id` if one is
/// not already cached, and no build is in flight for any commit of that list.
/// The summary lands with it, out of the same task.
///
/// Only one build runs at a time in a list. Dropping a [`stoat_scheduler::Task`]
/// leaves the blocking pool running the closure regardless, so a build per row
/// stacks one for every row scrolled past ahead of the row that matters.
/// [`pump_commits`] returns here once the running build lands, which is what
/// carries the selection's latest position through.
pub fn ensure_selected_preview(stoat: &mut Stoat, id: CommitListId) {
    let Some(state) = stoat.active_workspace_mut().commit_lists.get_mut(id) else {
        return;
    };
    let Some(sha) = state.selected_sha().map(str::to_string) else {
        return;
    };
    let workdir = state.workdir.clone();
    let repo = state.repo.clone();
    if state.preview_sessions.mark_used(&sha) || state.pending_preview.is_some() {
        return;
    }

    let task = spawn_commit_preview_load(
        &stoat.executor,
        repo,
        workdir,
        sha.clone(),
        stoat.language_registry.clone(),
        stoat.redraw_notify.clone(),
        PreviewHighlights::from_stoat(stoat),
    );

    if let Some(state) = stoat.active_workspace_mut().commit_lists.get_mut(id) {
        state.requested_preview = Some(sha.clone());
        state.pending_preview = Some(crate::commit_list::PendingPreview { sha, task });
    }
}

/// Poll both pending tasks of list `id` once, landing whichever finished.
///
/// Every action handler that touches a list calls this, so tests which settle
/// the scheduler see consistent state on the next render.
fn drain_commits_tasks(stoat: &mut Stoat, id: CommitListId) {
    let ws = stoat.active_workspace_mut();
    let Some(state) = ws.commit_lists.get_mut(id) else {
        return;
    };
    state.poll_pending_load(&ws.redraw_notify);
    state.poll_pending_preview(&ws.redraw_notify);
}

/// Pull the finished tasks of every open list into its state, and spawn the
/// work those landings unlock, such as the preview a first page makes
/// possible. Returns true when any task landed or a new task was spawned.
///
/// Every list in the active workspace loads, not only the focused one, so a
/// list in a parked tab or an unfocused pane has its pages and its preview
/// when the reader comes back.
///
/// Called at the top of every `Stoat::render` tick so the UI reflects
/// settled state without requiring navigation input. Also called in the
/// test harness's `settle` loop so `assert_snapshot` sees terminal state
/// regardless of how many scheduler ticks the work needs.
pub fn pump_commits(stoat: &mut Stoat) -> bool {
    let ids: Vec<CommitListId> = stoat.active_workspace().commit_lists.keys().collect();
    let mut changed = false;
    for id in ids {
        changed |= pump_commit_list(stoat, id);
    }
    changed
}

/// Land the finished tasks of list `id` and spawn what they unlock, reporting
/// whether anything landed or started.
fn pump_commit_list(stoat: &mut Stoat, id: CommitListId) -> bool {
    let landed = {
        let ws = stoat.active_workspace_mut();
        let Some(state) = ws.commit_lists.get_mut(id) else {
            return false;
        };
        let a = state.poll_pending_load(&ws.redraw_notify);
        let b = state.poll_pending_preview(&ws.redraw_notify);
        a || b
    };
    let spawned_before = {
        let Some(state) = stoat.active_workspace().commit_lists.get(id) else {
            return landed;
        };
        state.pending_load.is_some() || state.pending_preview.is_some()
    };
    ensure_selected_preview(stoat, id);
    maybe_spawn_next_page(stoat, id);
    let spawned_after = {
        let Some(state) = stoat.active_workspace().commit_lists.get(id) else {
            return landed;
        };
        state.pending_load.is_some() || state.pending_preview.is_some()
    };
    landed || (spawned_after && !spawned_before)
}

/// Spawn the blocking graph walk for one page, waking the run loop through
/// `redraw` when the page lands.
///
/// The walk follows every parent, so a merged branch's commits are rows of
/// their own. A page does not resume from the list's last row, whose ancestors
/// leave out a merged branch's commits that the full walk lists after it. So
/// each page walks again from `from`, the list's first row, through the
/// `loaded` rows the list holds and one page past them, and keeps that page.
/// The walk is topological from a fixed commit, so every call lists the same
/// order. `None` starts at HEAD, for a list's first page.
///
/// The pump reading this task polls with a noop waker, so the wake is what makes
/// a page appear on its own rather than waiting for the next input event to
/// happen to drive the pumps.
fn spawn_commit_log_load(
    executor: &stoat_scheduler::Executor,
    repo: Arc<dyn crate::host::GitRepo>,
    from: Option<String>,
    loaded: usize,
    redraw: Arc<tokio::sync::Notify>,
) -> stoat_scheduler::Task<PageLoad> {
    executor.spawn_blocking(move || {
        let want = loaded + COMMITS_INITIAL_PAGE;
        let walk = from
            .or_else(|| repo.resolve_rev("HEAD"))
            .map(|start| repo.log_graph(&start, want))
            .unwrap_or_default();
        let load = PageLoad {
            reached_end: walk.len() < want,
            commits: walk.into_iter().skip(loaded).collect(),
            selection: SelectionSearch::NotAsked,
            refs: commit_refs(&*repo),
        };
        redraw.notify_one();
        load
    })
}

/// The load that starts a list over `repo` from the top of its history.
///
/// A list that waits on a restored `selection` searches the history for its
/// commit. Any other list reads its first page.
fn spawn_first_load(
    stoat: &Stoat,
    repo: Arc<dyn crate::host::GitRepo>,
    selection: Option<&SavedSelection>,
) -> stoat_scheduler::Task<PageLoad> {
    let redraw = stoat.redraw_notify.clone();
    match selection {
        Some(selection) => {
            let sha = selection.sha.clone();
            stoat.executor.spawn_blocking(move || {
                let load = search_history(&*repo, &sha);
                redraw.notify_one();
                load
            })
        },
        None => spawn_commit_log_load(&stoat.executor, repo, None, 0, redraw),
    }
}

/// The rows from the top of `repo`'s history through the one that holds `sha`,
/// or the first page alone when no row does.
///
/// One pool task in place of a page per pump, so a commit deep in the history
/// costs the run loop one landing. The walk doubles its length until it holds
/// the commit or ends, so the walks a deep commit costs sum to a few times its
/// depth. A miss keeps one page, as a fresh list does, although the walk reads
/// the whole history to learn the commit is gone.
fn search_history(repo: &dyn crate::host::GitRepo, sha: &str) -> PageLoad {
    let refs = commit_refs(repo);
    let Some(head) = repo.resolve_rev("HEAD") else {
        return PageLoad {
            commits: Vec::new(),
            reached_end: true,
            selection: SelectionSearch::Gone,
            refs,
        };
    };

    let mut want = COMMITS_INITIAL_PAGE;
    loop {
        let mut commits = repo.log_graph(&head, want);
        let reached_end = commits.len() < want;
        if let Some(index) = commits.iter().position(|commit| commit.sha == sha) {
            return PageLoad {
                commits,
                reached_end,
                selection: SelectionSearch::Found(index),
                refs,
            };
        }
        if reached_end {
            let one_page = commits.len() <= COMMITS_INITIAL_PAGE;
            commits.truncate(COMMITS_INITIAL_PAGE);
            return PageLoad {
                commits,
                reached_end: one_page,
                selection: SelectionSearch::Gone,
                refs,
            };
        }
        want *= 2;
    }
}

/// The refs of `repo` that the list's graph and badges mark.
fn commit_refs(repo: &dyn crate::host::GitRepo) -> CommitRefs {
    CommitRefs {
        head: repo.resolve_rev("HEAD"),
        head_branch: repo.head_branch(),
        local: names_by_sha(repo.local_branches()),
        remote: names_by_sha(repo.remote_branches()),
        tags: names_by_sha(repo.tags()),
    }
}

/// Group `(name, sha)` pairs by sha, each sha's names sorted.
///
/// The sort keeps a row's badges in one order, whatever order the backend
/// lists its refs in.
fn names_by_sha(refs: Vec<(String, String)>) -> HashMap<String, Vec<String>> {
    let mut by_sha: HashMap<String, Vec<String>> = HashMap::new();
    for (name, sha) in refs {
        by_sha.entry(sha).or_default().push(name);
    }
    for names in by_sha.values_mut() {
        names.sort_unstable();
    }
    by_sha
}

/// What a preview build needs to bake syntax colors into its session.
///
/// The three pieces travel together because they are only ever used together,
/// and they cross into a blocking closure, so they are owned rather than
/// borrowed. An `attach` with highlighting off is a no-op, which is what makes
/// a preview match a syntax-off editor.
#[derive(Clone)]
pub(crate) struct PreviewHighlights {
    pub(super) styles: SyntaxStyles,
    pub(super) cache: BaseHighlightCache,
    pub(super) enabled: bool,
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
        super::review::attach_preview_highlights(doc, &self.styles, &self.cache);
    }
}
/// Spawn the blocking summary read and diff build for `sha`, waking the run
/// loop through `redraw` when they land.
///
/// The wake is what makes the preview appear on its own, for the reason
/// [`spawn_commit_log_load`] describes. It fires on a failed tree read too,
/// since the pump has a pending handle to clear either way.
pub(crate) fn spawn_commit_preview_load(
    executor: &stoat_scheduler::Executor,
    repo: Arc<dyn crate::host::GitRepo>,
    workdir: std::path::PathBuf,
    sha: String,
    language_registry: Arc<stoat_language::LanguageRegistry>,
    redraw: Arc<tokio::sync::Notify>,
    highlights: PreviewHighlights,
) -> stoat_scheduler::Task<crate::commit_list::PreviewLoad> {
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
            super::review::build_document_from_changes(&language_registry, &workdir, changes).map(
                |mut doc| {
                    highlights.attach(&mut doc);
                    doc
                },
            );
        redraw.notify_one();
        crate::commit_list::PreviewLoad {
            summary: Some(summary),
            message,
            document,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::names_by_sha;
    use std::collections::HashMap;

    #[test]
    fn refs_group_by_sha_with_each_shas_names_sorted() {
        let pairs = [("v2", "a"), ("x", "b"), ("v1", "a")]
            .map(|(name, sha)| (name.to_string(), sha.to_string()))
            .to_vec();
        assert_eq!(
            names_by_sha(pairs),
            HashMap::from([
                ("a".to_string(), vec!["v1".to_string(), "v2".to_string()]),
                ("b".to_string(), vec!["x".to_string()]),
            ]),
        );
    }
}
