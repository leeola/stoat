pub mod action_handlers;
pub mod button_repeat;
pub mod double_click;
pub mod event_loop;
// Materializes real sample repositories on disk for the CLI by design.
#[cfg(feature = "fixture")]
#[allow(clippy::disallowed_methods)]
pub mod fixture;
pub mod mouse;
pub mod ssh_session;

pub use event_loop::EventLoop;
pub use stoat_render::{apc_emit, render, smooth_scroll};
#[cfg(feature = "perf")]
pub use stoat_state::perf;
pub use stoat_state::{
    Anchor, Axis, BadgeId, BadgeSource, BadgeState, BlockMap, BlockPoint, BlockRow, BlockRowKind,
    BlockSnapshot, BufferId, ChangeKind, ChangeSpan, Chunk, ChunkRenderer, ChunkRendererId,
    ChunkReplacement, Crease, CreaseId, CreaseMap, CreaseSnapshot, DiffHunk, DiffHunkStatus,
    DiffMap, DiffStatus, Direction, DisplayMap, DisplayPoint, DisplayRow, DisplaySnapshot, DockId,
    DockPanel, DockSide, DockVisibility, FocusTarget, FoldMap, FoldPlaceholder, FoldPoint,
    FoldSnapshot, HighlightKey, HighlightLayer, HighlightStyle, HighlightStyleId,
    HighlightStyleInterner, HighlightedChunk, Highlights, InlayHighlight, InlayHighlights, InlayId,
    InlayKind, InlayMap, InlayOffset, InlayPoint, InlaySnapshot, LineNumbers, MouseCapturePolicy,
    MultiBuffer, MultiBufferSnapshot, Pane, PaneId, PaneTree, Placement, RunId,
    SemanticTokenHighlight, SemanticTokensHighlights, Settings, SharedBuffer, Stoat, TabMap,
    TabPoint, TabRow, TabSnapshot, TextBuffer, TextBufferSnapshot, TextHighlights, TokenDetail,
    UpdateEffect, View, WrapMap, WrapPoint, WrapSnapshot, agent_ipc, agent_status, alloc_trim, app,
    attach, auto_reload, badge, blame, buffer, buffer_lifecycle, buffer_registry, claude_plugin,
    cli_spec, code_index, code_search, command_palette, commit_context, commit_graph, commit_list,
    commit_message, commit_picker, commit_preview, completion, conflict_session, cursor_motion,
    data_diff, data_view, debounce, default_mouse_capture_policy, diagnostic_spans, diagnostics,
    diagnostics_picker, diff, diff_cache, diff_changes, diff_map, diff_render_cli, diff_warm,
    display_map, dump, editor_state, editor_view, file_content, file_finder, fuzzy, git_jobs,
    git_status, help, host, image_emit, input_history, input_parse, input_view, job_list, jobs,
    jumplist, jumplist_picker, key_hints, keymap, keymap_state, line_marks, location_picker, log,
    lsp, merge_view, minimap, multi_buffer, pane, pane_cache, pane_finder, paths, pending_chord,
    picker, pool_state, project_env, quit_all_confirm, rebase, register, resolve_mouse_captured,
    review_session, review_walk, run, search_state, selection, session_log, session_report, ssh,
    structured, surface, symbol_finder, table, term_screen, term_session, theme, theme_colors,
    toggle, tty, ui, undercurl, user_command, user_config_path, user_themes_dir, view_lifecycle,
    walkthrough, window, window_state, workspace, workspace_picker,
};
pub(crate) use stoat_state::{
    agent_goto, cell_text, data_yaml, fold_reveal, global_pane, goto_word, kit, markdown,
    query_finder, saved_query, walkthrough_picker,
};
use stoat_state::{checkout_confirm, edit_landing, review_apply, term_keys};

#[cfg(any(test, feature = "test-support"))]
pub mod test_harness;

#[cfg(any(test, feature = "test-support"))]
pub mod test_fixture;

#[cfg(any(test, feature = "test-support"))]
pub use stoat_state::test_notify;
