use crate::{
    action_handlers::pane_editor_ids,
    app::{Stoat, UpdateEffect},
    buffer_lifecycle,
    buffer_registry::OpenOrigin,
    code_search::{CodeSearchFinder, MATCH_CAP, SearchMode},
    debounce,
    file_finder::FinderPathCache,
    input_history::InputHistory,
    picker::PreviewSource,
};
use std::sync::Arc;
use tokio::sync::mpsc::error::TryRecvError;

/// Open the live code-search modal over the workspace, unless one is already
/// open.
///
/// The focused pane drops to normal mode, because the menu that opened the
/// search must not stay on it once the search closes.
pub(crate) fn open_code_search(stoat: &mut Stoat) -> UpdateEffect {
    if stoat.code_search.is_some() {
        return UpdateEffect::None;
    }
    stoat.set_focused_mode("normal".into());

    let target_lang = focused_buffer_language(stoat);
    let executor = stoat.executor.clone();

    // The file finder walks the same tree for the same reason, and the walk is
    // the fixed cost on a repository of many small files. Reading its list
    // costs a refcount and skips the walk entirely.
    let walk_epoch = stoat.finder_path_epoch;
    let git_root = stoat.active_workspace().git_root.clone();
    let walked = stoat
        .finder_path_cache
        .as_ref()
        .filter(|cache| cache.root == git_root && cache.epoch == walk_epoch)
        .map(|cache| Arc::clone(&cache.paths));

    let ws = stoat.active_workspace_mut();
    let finder = CodeSearchFinder::new(ws, executor, target_lang, walked, walk_epoch);
    stoat.code_search = Some(finder);
    UpdateEffect::Redraw
}

/// The language of the focused editor's buffer, or `None` when focus is not on a
/// path-bound editor. Resolves the AST-mode target language at finder open.
fn focused_buffer_language(stoat: &Stoat) -> Option<Arc<stoat_language::Language>> {
    let ws = stoat.active_workspace();
    let (_, buffer_id) = pane_editor_ids(ws)?;
    ws.buffers.language_for(buffer_id)
}

/// Flip between regex and AST search, clearing the current results and re-arming
/// the scan.
///
/// Toggling to AST with no resolvable target language is a no-op, since AST mode
/// needs a language to parse patterns against.
pub(crate) fn code_search_mode_toggle(stoat: &mut Stoat) -> UpdateEffect {
    let Some(finder) = stoat.code_search.as_mut() else {
        return UpdateEffect::None;
    };
    let next = match finder.mode {
        SearchMode::Regex if finder.target_lang.is_some() => SearchMode::Ast,
        SearchMode::Regex => return UpdateEffect::Redraw,
        SearchMode::Ast => SearchMode::Regex,
    };
    finder.mode = next;
    finder.matches.clear();
    finder.selected = 0;
    finder.invalid_pattern = false;
    // Force the next sync to treat the query as changed so it re-arms under the
    // new mode.
    finder.last_query = None;
    UpdateEffect::Redraw
}

/// Page the code-search selection by half its rendered list height in `dir`
/// (-1 up, 1 down). Before the first render the viewport is unset and the step
/// falls back to a single row.
pub(crate) fn code_search_page(stoat: &mut Stoat, dir: i32) -> UpdateEffect {
    if let Some(finder) = stoat.code_search.as_mut() {
        finder.page(dir);
    }
    UpdateEffect::Redraw
}

/// Close the code-search modal, disposing its input and preview. Returns whether
/// a modal was open.
pub(crate) fn close_code_search(stoat: &mut Stoat) -> bool {
    let Some(finder) = stoat.code_search.take() else {
        return false;
    };
    stoat.pending_code_search = None;
    let ws = stoat.active_workspace_mut();
    finder.dispose(ws);
    true
}

/// Open the file under the selection and jump to the match site, then close the
/// modal. An empty selection just closes. Returns whether a modal was open.
pub(crate) fn code_search_select(stoat: &mut Stoat) -> bool {
    let Some(finder) = stoat.code_search.take() else {
        return false;
    };
    stoat.pending_code_search = None;
    let target = finder.selected_match().map(|m| (m.path.clone(), m.offset));
    {
        let ws = stoat.active_workspace_mut();
        let query = finder.input.text(ws);
        ws.code_search_history.push(query);
        finder.dispose(ws);
    }
    if let Some((path, offset)) = target {
        tracing::info!(
            target: "stoat::search",
            path = %path.display(),
            offset,
            "code search result opened"
        );
        super::jump::push_jump(stoat);
        if buffer_lifecycle::open_file_now(stoat, &path, OpenOrigin::Named).is_some() {
            stoat.collapse_focused_cursor_to(offset);
        }
    }
    true
}

/// Recall the previous submitted query into the code-search prompt,
/// fish-style.
///
/// Returns `None` when the modal is closed. The already-typed text is the
/// needle, and a query matches when it holds each of its words. The per-frame
/// sync re-arms the scan for the recalled text, so a recall searches exactly
/// as a typed query does.
pub(crate) fn code_search_history_prev(stoat: &mut Stoat) -> Option<UpdateEffect> {
    recall(stoat, |history, current| history.prev(current))
}

/// Recall the next query toward the newest, restoring the originally-typed text
/// past the newest match. Returns `None` when the modal is closed.
pub(crate) fn code_search_history_next(stoat: &mut Stoat) -> Option<UpdateEffect> {
    recall(stoat, |history, current| history.next(current))
}

/// Walk the code-search history with `step` and write the result into the
/// prompt.
fn recall(
    stoat: &mut Stoat,
    step: impl FnOnce(&mut InputHistory, &str) -> Option<String>,
) -> Option<UpdateEffect> {
    let active_idx = stoat.active_workspace;
    let current = {
        let ws = &stoat.workspaces[active_idx];
        stoat.code_search.as_ref()?.input.text(ws)
    };

    let ws = &mut stoat.workspaces[active_idx];
    let recalled = step(&mut ws.code_search_history, &current)?;
    let finder = stoat.code_search.as_mut()?;
    finder.input.replace_text(ws, &recalled);
    Some(UpdateEffect::Redraw)
}
/// Re-arm the debounced scan when the query changed and sync the preview onto
/// the selected match.
///
/// Called from `drive_background` so typing picks up without a dedicated sync
/// action. An empty or invalid pattern clears the list without scanning.
pub(crate) fn sync_code_search(stoat: &mut Stoat) {
    if stoat.code_search.is_none() {
        return;
    }
    let query = {
        let ws = stoat.active_workspace();
        stoat
            .code_search
            .as_ref()
            .expect("code_search present")
            .input
            .text(ws)
    };
    // Typing after a recall ends the walk, so the next Alt-Up captures the
    // edited text as a fresh needle.
    stoat
        .active_workspace_mut()
        .code_search_history
        .reset_if_edited(&query);
    let changed = stoat
        .code_search
        .as_ref()
        .expect("code_search present")
        .last_query
        .as_deref()
        != Some(query.as_str());
    if changed {
        {
            let finder = stoat.code_search.as_mut().expect("code_search present");
            finder.last_query = Some(query.clone());
            finder.matches.clear();
            finder.selected = 0;
        }
        debounce::set_code_search_query(stoat, query);
    }
    sync_code_search_preview(stoat);
}

fn sync_code_search_preview(stoat: &mut Stoat) {
    let selected = stoat
        .code_search
        .as_ref()
        .and_then(|finder| finder.selected_match())
        .map(|m| (m.path.clone(), m.line));

    let rows = stoat
        .code_search
        .as_ref()
        .and_then(|f| f.preview_rows)
        .unwrap_or(crate::picker::Preview::ROWS_FALLBACK);

    let active_idx = stoat.active_workspace;
    let ws = &mut stoat.workspaces[active_idx];
    let fs_host = &*stoat.fs_host;
    let language_registry = &stoat.language_registry;
    let Some(finder) = stoat.code_search.as_mut() else {
        return;
    };
    match selected {
        Some((path, line)) => {
            // An open buffer is what the match was found in when the file is
            // edited, so previewing the file would show text the match's line
            // number does not describe.
            let source = match ws.buffers.id_for_path(&path) {
                Some(id) => PreviewSource::Buffer(id),
                None => PreviewSource::File(path.to_path_buf()),
            };
            if !finder.preview_needs_sync(&source, line, rows) {
                return;
            }
            finder.preview.sync_at_line(
                ws,
                fs_host,
                language_registry,
                source,
                line.saturating_sub(1),
                rows,
            );
        },
        None => finder.clear_preview(ws),
    }
}

/// Drain streamed code-search batches into the open finder, capped at
/// [`MATCH_CAP`].
///
/// Reaching the cap drops the pending scan, which cancels the walk. Returns
/// whether a batch was drained.
pub(crate) fn pump_code_search(stoat: &mut Stoat) -> bool {
    publish_walk_to_finder_cache(stoat);

    let Some(mut pending) = stoat.pending_code_search.take() else {
        return false;
    };
    if stoat.code_search.is_none() {
        return false;
    }
    let mut drained = false;
    loop {
        match pending.rx.try_recv() {
            Ok(batch) => {
                if let Some(finder) = stoat.code_search.as_mut() {
                    finder.push_matches(batch);
                    if finder.matches.len() >= MATCH_CAP {
                        finder.matches.truncate(MATCH_CAP);
                        tracing::debug!(
                            target: "stoat::search",
                            matches = MATCH_CAP,
                            capped = true,
                            "code search finished"
                        );
                        return true;
                    }
                }
                drained = true;
            },
            Err(TryRecvError::Empty) => {
                stoat.pending_code_search = Some(pending);
                return drained;
            },
            Err(TryRecvError::Disconnected) => {
                tracing::debug!(
                    target: "stoat::search",
                    matches = stoat.code_search.as_ref().map_or(0, |finder| finder.matches.len()),
                    capped = false,
                    "code search finished"
                );
                return true;
            },
        }
    }
}

/// Hand a completed code-search walk to the file finder's path cache.
///
/// The modal walks the same tree the finder does, so a finder opening after one
/// answers from this list rather than walking again. It stamps the list with
/// the epoch the modal opened under, which retires it if the tree moved while
/// the walk ran.
///
/// Fills an empty cache only. A cache already holding this root's paths is at
/// least as current as the walk, because the watch events maintain it and the
/// walk is a snapshot. A finder open takes the cache, so an open finder holds
/// the paths and gets to be the one that hands them back on close.
///
/// A root that is not watched gets no list, because no event would retire it.
fn publish_walk_to_finder_cache(stoat: &mut Stoat) {
    if stoat.finder_path_cache.is_some() || stoat.file_finder.is_some() || !stoat.root_is_watched()
    {
        return;
    }
    let Some(finder) = stoat.code_search.as_ref() else {
        return;
    };
    let Some(paths) = finder.walked.get() else {
        return;
    };

    // The modal derives no finder rows, so the first finder open derives them.
    stoat.finder_path_cache = Some(FinderPathCache {
        root: stoat.active_workspace().git_root.clone(),
        paths: Arc::clone(paths),
        epoch: finder.walk_epoch,
        display: None,
    });
}
