//! The loop half of [`Stoat`]: reading input and window messages, routing each to the
//! handlers, and driving background work between frames.
//!
//! The loop calls into the handlers, which the rest of `Stoat` does not, so it sits with
//! them rather than in `Stoat`'s own impl. [`EventLoop`] carries the entry points that other
//! files call, and private free functions carry the rest.

use crate::{
    action_handlers::{
        self,
        global_pane::{self, Route},
    },
    agent_ipc::AgentControl,
    alloc_trim,
    apc_emit::{self},
    app::{
        KeymapLookup, MODAL_ZOOM_MAX, MODAL_ZOOM_MIN, PTY_TURN_BUDGET_BYTES,
        PendingWorkspaceRestore, PressSource, SCROLL_FRAME, Stoat, UpdateEffect, ViewWatcher,
        WindowIpc, focused_editor_entry, focused_editor_mut, is_printable_key, spinner_phase,
    },
    buffer_registry::OpenOrigin,
    button_repeat,
    commit_preview::{self},
    debounce, double_click,
    editor_state::{EditorId, ScrollGlide},
    editor_view,
    fold_reveal::{self, FoldWatch},
    git_jobs::{self},
    host::ClipboardKind,
    input_parse::InputStep,
    keymap::{self, ResolvedAction, SideButton},
    keymap_state::{
        self, ActiveModal, PRIMARY_MODES, StoatKeymapState, active_modal,
        debug_assert_modal_exclusivity, modal_predicate, normalize_shift_event,
    },
    minimap::emit::{self},
    mouse::{self, mouse_event_kind},
    pane::{FocusTarget, View},
    pane_cache::Hold,
    pending_chord::SurroundReplaceStage,
    render::{BlankedBuffer, modal_surfaces::boxed_modal_surfaces},
    run::PtyNotification,
    ssh_session, table, term_keys,
    term_session::TermId,
    ui::{FrameBatches, RenderFrame, StoattyPeer, WindowFrame},
    undercurl, view_lifecycle,
    window::{MAIN_WINDOW, WindowId},
    workspace::{BridgeWaiter, Workspace, WorkspaceId},
};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
};
use serde_json::{Value, json};
use std::{io, iter, path::Path, sync::Arc};
use stoat_action::{Conflict, DiffFiles, OpenFile};
use stoatty_protocol::{
    BATCHED_DECORATIONS_PROTOCOL, GRID_INSET_PROTOCOL, INK_PROTOCOL, NUDGE_PROTOCOL,
    window_ipc::{MouseButton as IpcMouseButton, MouseKind, WindowIpcEvent},
};
use tokio::sync::{
    mpsc::UnboundedReceiver,
    oneshot::{self, error::TryRecvError},
    watch,
};

/// The number of blank jobs that [`Stoat::run`] keeps in flight on the blocking
/// pool.
///
/// Each job holds a returned screen buffer and blanks it for a later paint. A
/// key that arrives as soon as the frame before it lands gives one job only
/// that key's update to land in, and a paint that finds no landed job fills a
/// buffer on the loop. A second job gives each job two frame intervals, so
/// presses at that pace still paint into blanked buffers. Each job costs one
/// more screen buffer.
const BLANK_JOBS_IN_FLIGHT: usize = 2;

/// Upper bound on one scroll-animation step's `dt`. A render that runs long, or
/// a glide resumed after an idle gap, advances by at most this much rather than
/// a single large jump.
const MAX_FRAME_DT: f32 = 0.1;

/// The entry points of the loop half of [`Stoat`]: running the loop, and feeding it an
/// event, a key, a window message, or a turn of background work.
///
/// A caller needs the trait in scope to call them.
pub trait EventLoop {
    /// Apply one window-event socket message.
    ///
    /// `Connected` and `Disconnected` track the socket, which gates detach.
    /// A connect after the stoatty's report reopens the remembered windows,
    /// and a disconnect before the reopen ran turns the window memory off,
    /// since a socket that failed to connect never will.
    ///
    /// A report for a window of the registry acts on that window. A
    /// focus report focuses it through [`Stoat::focus_window`], a size report
    /// sizes it and lays its layout out, and a close merges its panes into the
    /// main window through [`Stoat::close_window`]. A pointer or pool report
    /// is read in its coordinates, under its seat.
    ///
    /// A focus report, or a press in a window without the focus, closes the
    /// Value Menu open in the window the focus leaves. The menu would otherwise
    /// hold the keys of a pane the focus moved off.
    ///
    /// The main window's size, cell and scale, and its buttons other than the
    /// side buttons, arrive in the terminal's own stream, so those reports
    /// from the main window are not read. The main window never closes. A
    /// zero cell or scale in a size report reads as none stated.
    ///
    /// A report for a window the registry does not hold changes nothing,
    /// which absorbs a report that races the window's close.
    fn handle_window_ipc(&mut self, message: WindowIpc) -> UpdateEffect;

    /// Route a pointer event that arrived over the window socket from window
    /// `window`.
    ///
    /// A window of the registry runs the grid hit-test in its own coordinates,
    /// under its own seat. From the main window only the side buttons are
    /// read, since its other buttons arrive in the terminal's own stream. An
    /// event from a window the registry does not hold changes nothing.
    fn handle_aux_mouse(
        &mut self,
        window: u32,
        kind: MouseKind,
        col: u16,
        row: u16,
        mods: u8,
    ) -> UpdateEffect;

    /// Convenience wrapper that dispatches the [`OpenFile`] action with `path`.
    ///
    /// The action handler reads the file, creates a buffer, and shows it in
    /// the focused pane. A missing file becomes an empty buffer with the path
    /// attached (vim-style); other IO errors are logged and ignored.
    fn open_file(&mut self, path: &Path);

    /// Toggle the side-by-side diff view on the focused editor, as the
    /// `:diff-files` command does.
    fn toggle_diff_view(&mut self);

    /// Open the working-tree diff for the `stoat review` entry point.
    ///
    /// The first changed file opens in the focused pane, whatever the pane
    /// shows, with the diff view on, the cursor on its first hunk, and the view
    /// scrolled to it. The scan that finds the file lands a frame or more later.
    /// With no changed files it sets the "no more changes" status and the pane
    /// stays as it is.
    fn open_working_tree_diff(&mut self);

    /// Open the three-way conflict resolve view for the `stoat conflict` entry
    /// point.
    ///
    /// `Conflict` opens the repository's conflicted files in the ours / result /
    /// theirs view. With no index conflicts, the "no merge conflicts" status
    /// shows when the worker's read lands, and the startup files view stays.
    ///
    /// The view opens over a text, which its close returns to. A focused pane
    /// that shows anything else, such as a shell, gets a new scratch for it.
    fn open_conflict_view(&mut self);

    /// Open the workspace finder for a bare launch.
    ///
    /// A launch with nothing to show asks which project to enter rather than
    /// landing on the scratch, so the finder comes up with the saved sessions
    /// already listed. Escape dismisses it onto the scratch the launch shows
    /// otherwise.
    ///
    /// When the list holds only the workspace the launch already sits in, the
    /// finder stays closed and the launch lands on the scratch. A lone row
    /// offers nothing to pick. An explicit `SwitchWorkspace` still opens the
    /// finder at one row, because an ask deserves an answer.
    fn open_workspace_picker(&mut self);

    fn run(
        &mut self,
        events: UnboundedReceiver<Event>,
        render: watch::Sender<Option<RenderFrame>>,
    ) -> impl Future<Output = io::Result<()>>;

    /// Resolve one frame-timer tick into an [`UpdateEffect`].
    ///
    /// While a glide eases, stoatty pushes the eased scroll target to its pool and
    /// skips the live-grid repaint, since a settled glide repaints once. A plain
    /// terminal has no pool, so it repaints the eased position each tick instead
    /// of freezing until the glide settles. Otherwise advance a pending minimap
    /// build chunk. A visible run or terminal that fed output since the last tick
    /// then merges in a repaint, so streamed output paces to one repaint per
    /// frame rather than one per PTY chunk.
    ///
    /// A reload flash or a reveal flash merges in a repaint on every tick until
    /// it fades out, so its wash or mark steps at frame rate. A stoatty glide
    /// takes that repaint too, because the wash paints on the live grid alone,
    /// and the flash resumes there once the glide settles.
    fn frame_tick(&mut self, dt: f32) -> UpdateEffect;

    /// Apply every message already queued on the input and notification
    /// channels without blocking, returning their combined [`UpdateEffect`]
    /// and the count of messages drained (the frame's coalesce count).
    ///
    /// Called after [`Self::run`] wakes on its first message so a burst
    /// collapses into a single render instead of one render per message. A
    /// paste's worth of keystrokes or a flood of PTY notifications all apply
    /// before that one render.
    ///
    /// Each channel is drained only to its currently-queued extent. Messages
    /// that arrive mid-drain are handled on the next loop iteration.
    ///
    /// That bound decides how much work one turn does, and nothing more. The
    /// frame between two turns comes from the caller's select, where the pty
    /// arm sits behind every other one, and from the yield that turn ends on.
    fn drain_pending(&mut self, events: &mut UnboundedReceiver<Event>) -> (UpdateEffect, usize);

    fn update(&mut self, event: Event) -> UpdateEffect;

    fn handle_key(&mut self, key: KeyEvent) -> UpdateEffect;

    /// Run a binding's resolved actions, applying the mode switches, variable
    /// sets, and dispatches it names, and report what the frame owes.
    ///
    /// `captured_digit` binds a `$num` argument when the winning key was the
    /// digit placeholder. Pass `None` from a path with no placeholder to bind.
    ///
    /// Every input path that resolves a binding runs it through here, so a
    /// wheel gesture and a key press share one set of chord semantics.
    /// `dismisses_pinned` says the input that produced these actions was a
    /// deliberate dismissal, which is Esc and nothing else here.
    ///
    /// A mode binds Esc to an action, so it never reaches the plain-key branch
    /// while that mode is active, and a pinned card would survive the one key
    /// meant to take it down. The caller knows which key it was; this does not.
    fn run_bound_actions(
        &mut self,
        actions: &Arc<[ResolvedAction]>,
        captured_digit: Option<f64>,
        dismisses_pinned: bool,
    ) -> UpdateEffect;

    /// Open the files an owned shell or agent asked for, in the workspace whose
    /// session matches the request's `uid`, and register waiters so closing
    /// those buffers or their panes unblocks the caller.
    ///
    /// Switches the active workspace to the owning session so the files land
    /// beside the caller. A switch closes the modals of the workspace it leaves
    /// and saves that workspace first. A request that waits parks a clone of
    /// its sender on each opened buffer through [`Workspace::hold_buffer`]. A
    /// buffer that is already held gains a second waiter. A file that reads on
    /// the blocking pool parks the sender on that read, which hands it to the
    /// buffer the read installs as. The request's `done` then answers whether
    /// anything is held, so a caller never waits on files that did not open.
    /// Returns [`UpdateEffect::None`] when no live workspace owns the session
    /// or the request names no file. A query hosted behind the first file keeps
    /// the keys, as [`table::keep_query`] has it.
    ///
    /// An [`AgentControl::ClientGone`] drops the waiters and the view watcher
    /// of a connection that went away, and leaves the active workspace as it
    /// is.
    ///
    /// An [`AgentControl::Goto`] switches to the owning session the same way,
    /// then shows its file with the range selected, as
    /// [`crate::agent_goto::goto`] describes.
    ///
    /// An [`AgentControl::Act`] runs its action as a key bound to the text
    /// runs it, through [`Self::run_bound_actions`]. It returns that run's
    /// effect, raised to a redraw at least, because a request for another
    /// session switches the active workspace. An action that
    /// [`keymap_state::parse_bound_action`] refuses replies its reason and
    /// changes nothing, not even the active workspace.
    ///
    /// An [`AgentControl::Keys`] sends each key through [`Self::update`], the
    /// path of a key from the terminal, and replies with the count of keys
    /// sent. It returns the merged effect of those keys, raised to a redraw at
    /// least for the same reason as an act.
    ///
    /// An [`AgentControl::Watch`] registers a view watcher and sends it the
    /// session's `focus` and `selection` reports at once. After each turn that
    /// redraws, the run loop sends the reports again to each watcher whose
    /// view changed. A watch for a session that no workspace holds replies an
    /// error and registers nothing.
    fn handle_agent_control(&mut self, ctl: AgentControl) -> UpdateEffect;

    /// Handle each notification that a PTY reader queued, as the run loop
    /// does, and answer whether there was one.
    ///
    /// A test drives the readers through its scheduler rather than through
    /// the run loop, so it collects their notifications here.
    #[cfg(any(test, feature = "test-support"))]
    fn handle_queued_pty(&mut self) -> bool;

    /// Apply a PTY reader's notification to the workspace that holds its
    /// session.
    ///
    /// A terminal's report goes through [`Stoat::term_route`] first, since a
    /// terminal that moved between workspaces keeps the reader it was spawned
    /// with. The exit of a Global terminal takes its Global Pane.
    fn handle_pty_notification(&mut self, notif: PtyNotification) -> UpdateEffect;

    /// Drive the background work whose results feed the next paint: parse-job
    /// scheduling and the commit, review, LSP, and completion result pumps.
    ///
    /// Run from the event loop after input is handled and before the redraw,
    /// keeping [`Stoat::render`] a pure paint. Tests that previously relied on
    /// `render` to drive this call it directly.
    ///
    /// This drives the diff jobs before the pumps, so a pump reads the maps
    /// that landed. It drives them again after the pumps, so a map that a pump
    /// staled starts its job in the same frame. A landed stage stales its
    /// buffer's map, and a write under `.git` stales every map. A diff open's
    /// hunks land in the pumps too, and the second drive then starts the job
    /// that brings their colors in the same frame.
    ///
    /// [`table::follow_jumps`] comes after the pumps, so a jump that a pump
    /// lands shows in the same frame.
    ///
    /// It ends by telling the language servers of each text that the pass
    /// changed or opened, so they hear of it with no event after the pass. When
    /// the pass put another text under the cursor, the popups over the text it
    /// covers close there too.
    fn drive_background(&mut self);

    /// Advance every asynchronous request the editor has out, and report
    /// whether any of them moved.
    ///
    /// The run loop reaches this through [`Self::drive_background`], once per
    /// painted frame. Tests reach it directly and repeat it until it reports
    /// `false`, which is how a chain that takes several passes to resolve
    /// settles without the test counting the passes.
    ///
    /// This binds each result first and combines them after. A short-circuited
    /// OR leaves later pumps unpolled, and the fixpoint depends on every pump
    /// running on every pass.
    ///
    /// [`Self::drive_background`] keeps the rest to itself. Loading the project
    /// environment, warming diffs, and driving parse jobs answer to a frame
    /// rather than to a request. A fixpoint has no reason to repeat them.
    fn drive_pumps(&mut self) -> bool;

    /// Record that a stoatty is listening, repainting the frames that went out
    /// before the handshake could say so.
    ///
    /// The handshake waits up to a quarter second for a reply, and the app
    /// renders throughout, so the opening frames are drawn for a foreign
    /// terminal. Without the repaint a real stoatty session would keep that
    /// fallback rendering until something else happened to dirty the screen.
    ///
    /// This is also where the session-scoped claims go out. The bin layer cannot
    /// make them itself, because it wires the app up before the run loop starts
    /// and the flag is necessarily still false there, which would gate them away.
    ///
    /// Only a report that names a peer does anything more than keep its display
    /// scale. A `None` report is the state the app already starts in. A repeat
    /// for a stoatty already confirmed follows a change of the cell size, as a
    /// move to a display of another scale gives, and it repaints against that
    /// size and scale while the protocol of the first report stays.
    ///
    /// The display scale is the main window's, whichever window is seated,
    /// because the reply describes the terminal the process runs in.
    ///
    /// The first report also settles the start's reopen of the remembered
    /// windows when the window socket is already connected, or when the
    /// terminal cannot show Extended Windows. The theme's colors go out after
    /// the reopen, so a reopened window takes them too.
    ///
    /// See also:
    /// - [`Stoat::reopen_remembered_windows`] for what the reopen does.
    fn handle_stoatty_present(&mut self, peer: Option<StoattyPeer>) -> UpdateEffect;

    /// Paint the current state into a fresh [`Buffer`] and return it.
    ///
    /// A convenience wrapper over [`Self::paint_into`] for the test harness,
    /// which snapshots the returned buffer. The event loop instead recycles a
    /// buffer across frames via [`Self::paint_into`], so this is otherwise
    /// unused.
    #[cfg(any(test, feature = "test-support"))]
    fn render(&mut self) -> Buffer;

    /// Paint the current state into `buf`, reusing its allocation, and answer
    /// the pane captures the painted buffer holds.
    ///
    /// The captures come back as the holds that a blank job puts back, and
    /// again as the rects and ticks that [`RenderFrame::captures`] carries to
    /// the UI thread.
    ///
    /// `blanked` names the cell that every cell of `buf` holds, when a task
    /// blanked it ahead of this paint, with the held captures the task put back
    /// in their rects. A buffer blanked to the current theme at the current
    /// size skips the fill, and its held panes replay with no copy. Any other
    /// buffer is resized and blanked here first and drops its holds, so both
    /// paint byte-identically to a fresh buffer.
    ///
    /// A window that shows a global column paints it first, inside
    /// [`Stoat::in_global`], and its session after it, so every modal covers
    /// the column. Its buffer is blanked here and drops its holds whatever
    /// `blanked` holds, and the captures it answers are the session's.
    ///
    /// Blanking to the theme rather than to Reset is what keeps the ambient
    /// screen following `:theme`. The terminal resolves a cell that reaches it
    /// at Reset against its own theme instead.
    fn paint_into(
        &mut self,
        buf: &mut Buffer,
        blanked: Option<(&Cell, Vec<Hold>)>,
    ) -> (Vec<Hold>, Vec<(Rect, u64)>);
}

impl EventLoop for Stoat {
    fn handle_window_ipc(&mut self, message: WindowIpc) -> UpdateEffect {
        table::follow_jumps(self.active_workspace_mut());
        let event = match message {
            WindowIpc::Connected => {
                self.window_ipc_connected = true;
                if self.reopen_remembered_windows() {
                    apc_emit::emit_theme_default_colors(self);
                    return UpdateEffect::Redraw;
                }
                return UpdateEffect::None;
            },
            WindowIpc::Disconnected => {
                self.window_ipc_connected = false;
                // No release arrives after a disconnect, so the repeat ends here.
                self.button_repeat = None;
                return match self.abandon_window_memory() {
                    true => UpdateEffect::Redraw,
                    false => UpdateEffect::None,
                };
            },
            WindowIpc::Event(event) => event,
        };

        match event {
            WindowIpcEvent::PoolMouse {
                window,
                pool,
                kind,
                col,
                row,
                cell_col,
                cell_row,
                mods,
            } => {
                // A pool id is the index of the pane it draws, and indexes
                // restart in every layout, so only the window that holds the
                // pool can read it.
                if self.windows.get(WindowId(window)).is_none() {
                    return UpdateEffect::None;
                }
                handle_pool_mouse(
                    self,
                    WindowId(window),
                    pool,
                    kind,
                    (col, row),
                    (cell_col, cell_row),
                    mods,
                )
            },
            WindowIpcEvent::Mouse {
                window,
                kind,
                col,
                row,
                mods,
            } => {
                let source = PressSource::Window {
                    window,
                    kind,
                    col,
                    row,
                    mods,
                };
                // A press moves the focus before it is noted, so its double-click
                // pair and its repeat start in the window it focused.
                let id = WindowId(window);
                let menu_closed = match kind {
                    MouseKind::Press(_) if self.windows.get(id).is_some() => {
                        move_window_focus(self, id)
                    },
                    _ => false,
                };
                button_repeat::note_press(self, source);
                double_click::note_press(self, source);
                let effect = self.handle_aux_mouse(window, kind, col, row, mods);
                self.double_press = None;
                match menu_closed {
                    true => effect.merge(UpdateEffect::Redraw),
                    false => effect,
                }
            },
            // A terminal predating the delivery mode reads the claim as the
            // socket-mode one it has always understood and forwards the press
            // here, so this is how the same claim is honored by an older host.
            WindowIpcEvent::Zoom { delta, .. } => handle_zoom_step(self, delta),
            WindowIpcEvent::Wheel {
                window,
                col,
                row,
                mods,
                lines,
            } => handle_window_wheel(self, window, col, row, mods, lines),
            WindowIpcEvent::Chord { ch, .. } => handle_chord(self, ch),
            WindowIpcEvent::PoolSized {
                window,
                pool,
                cols,
                rows,
            } => {
                // A pool id is the index of the pane it draws, and indexes restart
                // in every layout, so the report sizes the terminal of the window
                // that holds the pool. The handler moves no focus, so `in_window`
                // serves the focused window too.
                let id = WindowId(window);
                match self.windows.get(id).is_some() {
                    true => self.in_window(id, |stoat| stoat.handle_pool_sized(pool, cols, rows)),
                    false => UpdateEffect::None,
                }
            },
            WindowIpcEvent::Closed { window } => match self.close_window(WindowId(window)) {
                true => UpdateEffect::Redraw,
                false => UpdateEffect::None,
            },
            WindowIpcEvent::Focused { window } => {
                let id = WindowId(window);
                if self.windows.get(id).is_none() {
                    return UpdateEffect::None;
                }
                move_window_focus(self, id);
                UpdateEffect::Redraw
            },
            // A window's resize drag moves the pools it shows the way the
            // terminal's does, so it holds their fills back the same way. The
            // main window's size, cell and scale arrive in the terminal's own
            // stream, and two sources for one value would race.
            WindowIpcEvent::Resized {
                window,
                cols,
                rows,
                cell,
                scale,
            } => {
                let id = WindowId(window);
                if id == MAIN_WINDOW || self.windows.get(id).is_none() {
                    return UpdateEffect::None;
                }
                debounce::arm_pool_settle(self);
                self.in_window(id, |stoat| {
                    stoat.surface.size = Rect::new(0, 0, cols, rows);
                    stoat.surface.cell_pixels =
                        Some(cell).filter(|&(width, height)| width > 0 && height > 0);
                    stoat.surface.display_scale = Some(scale)
                        .filter(|&scale| scale > 0)
                        .map(|scale| scale as f32 / 1000.0);
                    let size = stoat.layout_size();
                    stoat.active_workspace_mut().layout(size);
                });
                self.settle_global_focus();
                debounce::arm_windows_save(self);
                UpdateEffect::Redraw
            },
        }
    }

    fn handle_aux_mouse(
        &mut self,
        window: u32,
        kind: MouseKind,
        col: u16,
        row: u16,
        mods: u8,
    ) -> UpdateEffect {
        let id = WindowId(window);
        if self.windows.get(id).is_none() {
            return UpdateEffect::None;
        }

        in_pointer_window(self, id, |stoat| {
            if let Some(effect) = handle_side_buttons(stoat, kind, mods) {
                return effect;
            }
            if id == MAIN_WINDOW {
                return UpdateEffect::None;
            }
            let Some(kind) = mouse_event_kind(kind) else {
                return UpdateEffect::None;
            };
            route_seated_mouse(
                stoat,
                MouseEvent {
                    kind,
                    column: col,
                    row,
                    modifiers: ipc_modifiers(mods),
                },
            )
        })
    }

    fn open_file(&mut self, path: &Path) {
        let action = OpenFile {
            path: path.to_path_buf(),
        };
        action_handlers::dispatch(self, &action);
    }

    fn toggle_diff_view(&mut self) {
        action_handlers::dispatch(self, &DiffFiles { rev: None });
    }

    fn open_working_tree_diff(&mut self) {
        action_handlers::movement::open_first_changed_file(self);
    }

    fn open_conflict_view(&mut self) {
        let panes = &self.active_workspace().panes;
        if !matches!(panes.pane(panes.focus()).view, View::Editor(_)) {
            crate::buffer_lifecycle::show_new_scratch(self);
        }
        action_handlers::dispatch(self, &Conflict);
    }

    fn open_workspace_picker(&mut self) {
        action_handlers::workspace::open_workspace_picker(self);

        if let Some(picker) = self
            .workspace_picker
            .take_if(|picker| !picker.has_switch_target())
        {
            picker.dispose(self.active_workspace_mut());
        }
    }

    async fn run(
        &mut self,
        mut events: UnboundedReceiver<Event>,
        render: watch::Sender<Option<RenderFrame>>,
    ) -> io::Result<()> {
        self.start_index_build();

        // Frame clock for scroll-animation ticks. A single persistent interval,
        // polled directly in the select! below, keeps the glide at frame rate.
        // Re-creating an Executor::timer each iteration instead ran far below
        // frame rate on the production current-thread runtime.
        let mut frame_timer = tokio::time::interval(SCROLL_FRAME);
        frame_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_tick: Option<std::time::Instant> = None;
        // Each publish returns the buffer of the frame it replaces. A buffer that
        // the UI thread no longer holds goes to a blocking-pool job, which blanks
        // it while newer frames are on screen. The paint that takes it back then
        // skips the themed fill. A buffer the UI thread still holds, or one that
        // comes back while `BLANK_JOBS_IN_FLIGHT` jobs run, waits in `recycled`.
        // A paint that finds no landed job fills that one on the loop.
        let mut recycled: Option<Arc<Buffer>> = None;
        let mut blanking = std::collections::VecDeque::new();
        let mut timer_won = false;

        loop {
            // The trim runs at the top of a turn, so it comes after the frame of
            // the turn that released the memory, whatever path that turn took.
            alloc_trim::run_pending();

            let animating = self.is_animating();
            let building = self.minimap_build_pending;
            let dirty = self.pty_dirty;
            let spinning = self.lsp_progress.current().is_some() || self.diff_warm_busy();
            let timer_sits_out = std::mem::take(&mut timer_won);
            let timer_armed = (animating || building || dirty || spinning) && !timer_sits_out;
            if !animating && !spinning {
                last_tick = None;
            }
            // Wall-clock instant the frame's first event arrived, so
            // input-to-publish latency spans from it to `send_replace`. Set
            // only by the input arm, so notify- and timer-woken frames record
            // no input latency.
            #[cfg(feature = "perf")]
            let mut t_event: Option<std::time::Instant> = None;
            let first = tokio::select! {
                biased;
                event = events.recv() => {
                    let Some(event) = event else { break };
                    #[cfg(feature = "perf")]
                    {
                        t_event = Some(self.executor.now());
                    }
                    #[cfg(feature = "perf")]
                    let started = self.executor.now();
                    let effect = self.update(event);
                    #[cfg(feature = "perf")]
                    self.perf
                        .record_update(self.executor.now().duration_since(started));
                    effect
                }
                // Second, ahead of every channel arm. A biased select returns at
                // its first ready arm, and a producer that keeps one of those
                // channels non-empty would otherwise starve the timer for as
                // long as it runs. Terminal output only marks the screen dirty,
                // so this arm is what turns a flood into frames.
                //
                // A turn that runs past the frame period leaves the timer due at
                // the next select. In this place it then wins every turn and
                // starves every arm below it. So after a win it sits out one
                // select, and the no-op arm at the bottom ends that select when
                // no other arm is ready.
                _ = frame_timer.tick(), if timer_armed => {
                    timer_won = true;
                    let now = self.executor.now();
                    let dt = last_tick
                        .map(|prev| (now - prev).as_secs_f32().min(MAX_FRAME_DT))
                        .unwrap_or_else(|| SCROLL_FRAME.as_secs_f32());
                    #[cfg(feature = "perf")]
                    self.perf
                        .record_anim_tick(std::time::Duration::from_secs_f32(dt));
                    let effect = self.frame_tick(dt);
                    // Measure the next dt from here, after any synchronous page
                    // refill inside emit_smooth_scroll. Otherwise a refill's
                    // render time inflates the following step into a visible
                    // multi-row jump instead of smooth motion.
                    last_tick = Some(self.executor.now());
                    effect
                }
                // The spawn waits for the input thread to confirm it stopped
                // parsing fd 0, so a fast remote's ident never reaches
                // crossterm and arrives as garbage keys.
                Some(()) = ssh_session::ack_recv(&mut self.passthrough_link) => {
                    ssh_session::spawn_armed(self)
                }
                ev = self.agent_event_rx.recv() => {
                    let Some(ev) = ev else { continue };
                    self.handle_agent_event(ev)
                }
                ctl = self.agent_control_rx.recv() => {
                    let Some(ctl) = ctl else { continue };
                    self.handle_agent_control(ctl)
                }
                msg = self.window_ipc_rx.recv() => {
                    let Some(msg) = msg else { continue };
                    self.handle_window_ipc(msg)
                }
                // Matching `Some` rather than testing for closure parks this arm
                // once the UI thread drops its sender, where the `continue` its
                // neighbours use would wake the loop on every poll.
                Some(present) = self.stoatty_rx.recv() => {
                    self.handle_stoatty_present(present)
                        .merge(ssh_session::reconnect_when_ready(self))
                }
                // Parks the same way once the server drops its sender, and for
                // the same reason as the arm above.
                Some(()) = self.attached_rx.recv() => ssh_session::terminal_replaced(self),
                // A poll tick is a reason to re-stat the followed files, not a
                // reason to paint. Only the pump finding one of them advanced
                // asks for a frame.
                Some(()) = self.auto_reload_rx.recv() => {
                    if crate::auto_reload::pump_auto_reload(self) {
                        UpdateEffect::Redraw
                    } else {
                        UpdateEffect::None
                    }
                }
                _ = self.redraw_notify.notified() => UpdateEffect::Redraw,
                // A parse landing has tokens to install and nothing to show for
                // them unless they restyle what is on screen, so the frame is
                // earned, as on the drain arm below.
                _ = self.parse_notify.notified() => {
                    if self.drive_parse_jobs() {
                        UpdateEffect::Redraw
                    } else {
                        UpdateEffect::None
                    }
                }
                // A drain wake has work to land and nothing to show for it
                // unless the drain says otherwise, so the frame is earned
                // rather than assumed.
                _ = self.drain_notify.notified() => {
                    // Ahead of drain_external, so the debounces a burst arms
                    // are visible to the drains in the same turn rather than
                    // waiting on another wake.
                    debounce::drain_fs_watch_events(self);
                    if self.drain_external() {
                        UpdateEffect::Redraw
                    } else {
                        UpdateEffect::None
                    }
                }
                _ = self.shutdown_notify.notified() => UpdateEffect::Quit,
                // Last but the no-op arm, because the pty is the one arm whose
                // producer can saturate. A biased select returns at its first
                // ready arm, so an arm ahead of the others that is never empty
                // starves every one of them for as long as the flood lasts, and
                // the fs-watch drain below only runs from its own arm. Every arm
                // above this costs one poll of an empty receiver per turn, which
                // is nanoseconds against that.
                //
                // Terminal output keeps its throughput either way: a biased
                // select reaches the last arm whenever none above it is ready,
                // which is the ordinary case.
                notif = self.pty_rx.recv() => {
                    let Some(notif) = notif else { continue };
                    self.handle_pty_notification(notif)
                }
                // Ends a select the timer sits out when no other arm is ready, so
                // the timer competes again on the next turn at its own pace.
                _ = std::future::ready(()), if timer_sits_out => UpdateEffect::None,
            };

            let (drained, coalesced) = self.drain_pending(&mut events);

            // A select arm that is ready returns without awaiting, so a turn
            // whose channel refilled never hands the runtime back. The timer
            // driver runs only when it does, so without this the frame timer
            // above never comes due under a flood, whatever order its arm sits
            // in.
            tokio::task::yield_now().await;

            let effect = first.merge(drained);
            #[cfg(feature = "perf")]
            self.perf.record_coalesced(coalesced);
            #[cfg(not(feature = "perf"))]
            let _ = coalesced;

            match effect {
                UpdateEffect::Redraw => {
                    let focus_before = self.focus_before_change();
                    self.drive_background();
                    self.log_focus_change(focus_before);
                    self.notify_view_watchers();
                    // A remote session owns the screen, so nothing this process
                    // draws may reach it. Background work still advanced above,
                    // which is what keeps saves and language servers alive
                    // under a long ssh run.
                    if self.passthrough.is_some() {
                        continue;
                    }
                    // A `:wq` deferred behind a write sets `quit_requested` from
                    // the pump inside `drive_background` once the write lands on
                    // the last pane, so quit on the frame it completes.
                    if std::mem::take(&mut self.quit_requested) {
                        self.log_session_snapshot("exit");
                        self.save_all_workspaces();
                        self.save_windows_state_now();
                        break;
                    }
                    // Between frames the window that holds the focus stays
                    // seated, since input acts on it. The frame paints and
                    // emits the main window from its own seat and every
                    // Extended Window through `in_window`, then seats the
                    // focused window again.
                    let focused = self.windows.focused;
                    self.seat_window(MAIN_WINDOW);
                    let (buffer, undercurl, (holds, captures)) = {
                        let (mut b, blanked) = match take_blanked(&mut blanking) {
                            Some(BlankedBuffer {
                                buffer,
                                blank,
                                holds,
                            }) => (buffer, Some((blank, holds))),
                            None => {
                                let spare = recycled
                                    .take()
                                    .and_then(|arc| Arc::try_unwrap(arc).ok())
                                    .unwrap_or_else(|| Buffer::empty(self.size()));
                                (spare, None)
                            },
                        };
                        let (blank, held) = blanked.unzip();
                        #[cfg(feature = "perf")]
                        let painted = self.executor.now();
                        let captured = self.paint_into(&mut b, blank.as_ref().zip(held));
                        #[cfg(feature = "perf")]
                        self.perf
                            .record_paint(self.executor.now().duration_since(painted));
                        let undercurl =
                            undercurl::build(&b, self.surface.pending_undercurls.spans());
                        (Arc::new(b), undercurl, captured)
                    };
                    let cursor = self.focus_cursor_screen_pos();
                    let extended = paint_extended_windows(self);
                    let (hold, batches) = FrameBatches::start();
                    self.frame_batches = Some(hold);
                    let prior = render.send_replace(Some(RenderFrame {
                        buffer,
                        cursor,
                        undercurl,
                        resident: window_resident_rects(self),
                        holds,
                        captures,
                        extended,
                        batches,
                        #[cfg(feature = "perf")]
                        input_time: t_event,
                    }));
                    // A recycled buffer takes the whole fill on the loop, so
                    // only a buffer bound for a blank job keeps its holds.
                    if let Some(frame) = prior {
                        if blanking.len() == BLANK_JOBS_IN_FLIGHT {
                            recycled = Some(frame.buffer);
                        } else {
                            match Arc::try_unwrap(frame.buffer) {
                                Ok(buffer) => {
                                    let (tx, rx) = oneshot::channel();
                                    let blank = crate::render::themed_blank(&self.theme);
                                    let holds = frame.holds;
                                    self.executor
                                        .spawn_blocking(move || {
                                            let blanked =
                                                crate::render::blank_buffer(buffer, blank, holds);
                                            let _ = tx.send(blanked);
                                        })
                                        .detach();
                                    blanking.push_back(rx);
                                },
                                Err(held) => recycled = Some(held),
                            }
                        }
                    }
                    #[cfg(feature = "perf")]
                    if let Some(started) = t_event {
                        self.perf
                            .record_input_to_publish(self.executor.now().duration_since(started));
                    }
                    apc_emit::emit_apc_scene(self);
                    crate::image_emit::emit_images(self);
                    apc_emit::emit_smooth_scroll(self);
                    emit::emit_minimap(self);
                    self.in_global(|stoat| {
                        crate::image_emit::emit_images(stoat);
                        apc_emit::emit_smooth_scroll(stoat);
                    });
                    // `emit_minimap` clears the pending flag before it syncs,
                    // so the flag gathers every window's pending build and
                    // keeps the frame timer firing for each.
                    let mut minimap_pending = self.minimap_build_pending;
                    for id in self.windows.extended_ids() {
                        self.in_window(id, |stoat| {
                            apc_emit::emit_apc_scene(stoat);
                            crate::image_emit::emit_images(stoat);
                            apc_emit::emit_smooth_scroll(stoat);
                            emit::emit_minimap(stoat);
                            stoat.in_global(|stoat| {
                                crate::image_emit::emit_images(stoat);
                                apc_emit::emit_smooth_scroll(stoat);
                            });
                        });
                        minimap_pending |= self.minimap_build_pending;
                    }
                    self.minimap_build_pending = minimap_pending;
                    self.seat_window(focused);
                    // The UI thread holds the frame's synchronized update open
                    // until every hold is gone, so the loop's own goes after
                    // the frame's last emit.
                    self.frame_batches = None;
                    if render.is_closed() {
                        break;
                    }
                },
                UpdateEffect::Quit => {
                    self.log_session_snapshot("exit");
                    self.save_all_workspaces();
                    self.save_windows_state_now();
                    break;
                },
                UpdateEffect::None => {},
            }
        }

        // A background walk stops at its next batch when its receiver closes,
        // and the runtime's shutdown waits for each walk that still runs. The
        // binary exits without dropping this struct, so the receivers close here.
        for ws in self.workspaces.values_mut() {
            ws.index_update_rx.close();
        }
        self.file_finder = None;
        self.command_palette = None;
        self.pending_code_search = None;

        // A dropped task is cancelled on the executor's next turn, and the yield
        // gives it that turn. So the socket files are gone before the caller
        // starts its shutdown, which a kill cuts short when a server is slow.
        self.agent_servers.clear();
        tokio::task::yield_now().await;

        crate::image_emit::emit_drop_all_images(self);
        apc_emit::emit_reset_default_colors(self);

        tracing::info!(target: "stoat::app", "stoat exiting");

        #[cfg(feature = "perf")]
        self.log_perf_table();

        Ok(())
    }

    fn frame_tick(&mut self, dt: f32) -> UpdateEffect {
        let gliding = self.is_gliding();
        let building = self.minimap_build_pending;
        let effect = if self.tick_scroll_anim(dt) {
            if self.stoatty {
                apc_emit::emit_smooth_scroll(self);
                UpdateEffect::None
            } else {
                UpdateEffect::Redraw
            }
        } else if gliding {
            // The glide just landed. Viewport-keyed LSP work is held back while
            // one is in flight, and a frame tick never reaches the trigger
            // epilogue at the end of `update`, so the landed viewport asks here.
            action_handlers::lsp::inlay_hints_trigger(self);
            UpdateEffect::Redraw
        } else if building {
            // A build-only wakeup advances one minimap build chunk in every
            // window with no repaint. A Redraw frame resumes the build in its
            // emits. The seated window is the focused one, which need not be
            // main, so main goes through `in_window` too.
            let mut pending = false;
            for window in iter::once(MAIN_WINDOW).chain(self.windows.extended_ids()) {
                self.in_window(window, emit::emit_minimap);
                pending |= self.minimap_build_pending;
            }
            self.minimap_build_pending = pending;
            UpdateEffect::None
        } else {
            UpdateEffect::None
        };

        let effect = match self.tick_flashes(dt) {
            true => effect.merge(UpdateEffect::Redraw),
            false => effect,
        };

        let effect = if self.lsp_progress.current().is_some() || self.diff_warm_busy() {
            let before = spinner_phase(self.spinner_clock);
            self.spinner_clock += dt;
            if spinner_phase(self.spinner_clock) == before {
                effect
            } else {
                effect.merge(UpdateEffect::Redraw)
            }
        } else {
            self.spinner_clock = 0.0;
            effect
        };

        if std::mem::take(&mut self.pty_dirty) {
            effect.merge(UpdateEffect::Redraw)
        } else {
            effect
        }
    }

    fn drain_pending(&mut self, events: &mut UnboundedReceiver<Event>) -> (UpdateEffect, usize) {
        let mut effect = UpdateEffect::None;
        let mut coalesced = 0;

        while let Ok(event) = events.try_recv() {
            effect = effect.merge(self.update(event));
            coalesced += 1;
        }
        let mut pty_bytes = 0;
        while pty_bytes < PTY_TURN_BUDGET_BYTES {
            let Ok(notif) = self.pty_rx.try_recv() else {
                break;
            };
            pty_bytes += notif.payload_len();
            effect = effect.merge(self.handle_pty_notification(notif));
            coalesced += 1;
        }
        while let Ok(ev) = self.agent_event_rx.try_recv() {
            effect = effect.merge(self.handle_agent_event(ev));
            coalesced += 1;
        }
        while let Ok(ctl) = self.agent_control_rx.try_recv() {
            effect = effect.merge(self.handle_agent_control(ctl));
            coalesced += 1;
        }
        while let Ok(msg) = self.window_ipc_rx.try_recv() {
            effect = effect.merge(self.handle_window_ipc(msg));
            coalesced += 1;
        }
        while let Ok(present) = self.stoatty_rx.try_recv() {
            effect = effect.merge(self.handle_stoatty_present(present));
            coalesced += 1;
        }
        // A report drained here rather than through the select arm still has to
        // release a workspace waiting on it.
        effect = effect.merge(ssh_session::reconnect_when_ready(self));
        // The last report wins: an intermediate size from a drag that is already
        // over describes a window that no longer exists.
        let before = self.main_surface_mut().cell_pixels;
        while let Ok(cell_pixels) = self.cell_pixels_rx.try_recv() {
            self.main_surface_mut().cell_pixels = cell_pixels;
            coalesced += 1;
        }
        // A window that moves to a display of another scale changes the cell
        // size, and only a fresh ident states the scale of the new display.
        let after = self.main_surface_mut().cell_pixels;
        if let (Some(before), Some(after)) = (before, after)
            && before != after
            && self.stoatty
        {
            ssh_session::reidentify_terminal(self);
        }
        self.drain_index_updates();

        (effect, coalesced)
    }

    fn update(&mut self, event: Event) -> UpdateEffect {
        // A column that hid since the last event holds no focus, so the event
        // reads the session's.
        self.settle_global_focus();

        // A remote session owns the keyboard. These were already parsed out of
        // the byte stream before the switch, so they are the tail of what the
        // user typed at this editor and belong to nobody now. A resize still
        // lands, or this side lays out against a stale grid on return.
        if self.passthrough.is_some()
            && matches!(event, Event::Key(_) | Event::Mouse(_) | Event::Paste(_))
        {
            return UpdateEffect::None;
        }

        self.sync_repo_root();
        debounce::drain_fs_watch_events(self);
        self.drain_external();
        table::follow_jumps(self.active_workspace_mut());
        let focus_before = self.focus_before_change();
        let chord_before = crate::render::pending_chord_hints(self);

        // Only what the user did. A resize arms nothing because their next
        // input does, and fs-watch or LSP traffic moves disk-backed state the
        // session file does not own.
        let user_input = matches!(
            &event,
            Event::Key(key) if key.kind == KeyEventKind::Press,
        ) || matches!(&event, Event::Mouse(_) | Event::Paste(_));
        // Before the event's own handling, so a reload key keeps the seat it
        // takes.
        if user_input {
            self.drop_view_holds();
        }

        let effect = match event {
            Event::Resize(w, h) => {
                // The terminal the process runs in is the main window, whichever
                // window holds the focus.
                self.in_window(MAIN_WINDOW, |stoat| {
                    stoat.surface.size = Rect::new(0, 0, w, h);
                    let size = stoat.layout_size();
                    stoat.active_workspace_mut().layout(size);
                });
                self.settle_global_focus();
                tracing::debug!(target: "stoat::app", cols = w, rows = h, "terminal resized");
                // A drag reports a resize per column or row it crosses, and each
                // one moves every pool's rectangle, so the pools hold their
                // fills until this window closes.
                debounce::arm_pool_settle(self);
                UpdateEffect::Redraw
            },
            Event::Key(key) if key.kind == KeyEventKind::Press => match global_takes_input(self) {
                true => {
                    let effect = self
                        .in_global(|stoat| update_key(stoat, key))
                        .unwrap_or(UpdateEffect::None);
                    run_global_deferred(self, effect)
                },
                false => update_key(self, key),
            },
            Event::Mouse(mouse) => route_mouse(self, MAIN_WINDOW, mouse),
            Event::Paste(text) => match global_takes_input(self) {
                true => self
                    .in_global(|stoat| handle_paste(stoat, &text))
                    .unwrap_or(UpdateEffect::None),
                false => handle_paste(self, &text),
            },
            Event::FocusGained => {
                self.window_focused = true;
                UpdateEffect::Redraw
            },
            Event::FocusLost => {
                self.window_focused = false;
                UpdateEffect::Redraw
            },
            _ => UpdateEffect::None,
        };
        action_handlers::lsp::follow_texts(self);
        follow_cursor(self);
        self.log_focus_change(focus_before);

        if user_input {
            self.settle_fit_holds();
            debounce::arm_workspace_autosave(self);
        }

        // A chord whose char finds nothing returns no effect, and the skipped
        // frame is the one that takes its hints box down.
        if crate::render::pending_chord_hints(self) != chord_before {
            effect.merge(UpdateEffect::Redraw)
        } else {
            effect
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> UpdateEffect {
        debug_assert_modal_exclusivity(self);

        // A version notice is a one-shot message. Any key press retires it.
        self.badges
            .remove_by_source(crate::badge::BadgeSource::Version);
        self.lsp_message = None;

        // The keymap state and binding lookup are derived at most once per press
        // and only for a press that reads them. `from_stoat` is expensive (two
        // buffer read locks, a snapshot clone, mode and language allocations)
        // and the lookup scans every compiled binding, while the busiest keys
        // want neither. A printable insert character types without consulting
        // the keymap. Terminal passthrough reads a scoped lookup of its own,
        // and none for a printable key.
        //
        // Deriving late is sound for the same reason deriving once was. None of
        // the fall-through mutations between the readers below feed a keymap
        // predicate, so the state is the same wherever it is read.
        //
        // Normalization runs first so the Ctrl-C block matches on the same key
        // the lookup used.
        let key = normalize_shift_event(key);
        let mut lookup = KeymapLookup::default();

        // This line diagnoses a key that appears dead in a running build. It
        // names which layer dropped the press. An absent line means the event
        // never arrived, an unexpected modal or mode means the keymap context
        // was wrong, and a `None` action field means no binding matched. It is
        // silent under the default `stoat=debug` filter, and a trace level for
        // `stoat::keys` shows it.
        tracing::trace!(
            target: "stoat::keys",
            code = ?key.code,
            mods = ?key.modifiers,
            modal = ?modal_predicate(self),
            mode = %self.focused_mode(),
            // Evaluated only when the filter enables this line, so a release
            // run never derives the lookup for it and a debug run keeps
            // today's diagnostics.
            actions = ?self
                .keymap_lookup(&key, &mut lookup)
                .as_ref()
                .map(|(actions, _)| {
                    actions
                        .iter()
                        .map(|a| {
                            if keymap::is_unknown_action(&a.name) {
                                format!("{} (unknown)", a.name)
                            } else {
                                a.name.clone()
                            }
                        })
                        .collect::<Vec<String>>()
                }),
            "key dispatch"
        );

        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            // The recording holds the press that closes a modal, so a replay
            // closes it too. A completion popup or a hover arrives
            // asynchronously, so a replay finds none to dismiss, and the press
            // that dismissed one stays out.
            if active_modal(self).is_some() {
                action_handlers::macro_recording::capture(self, &key);
            }
            // A Run Block takes Ctrl-C as its running Cmd's interrupt and stays
            // open, so no key kills the Cmd it shows.
            if active_modal(self) == Some(ActiveModal::RunBlock)
                && let Some(cmd) = self
                    .run_block_cmd()
                    .and_then(|id| self.active_workspace_mut().cmds.get_mut(id))
                    .filter(|cmd| !cmd.finished)
                && let Some(process) = &cmd.process
            {
                process.send_interrupt();
                cmd.stopped = true;
                return UpdateEffect::Redraw;
            }
            // The Glance of a Job and the Job List take Ctrl-C through their own
            // binding, which interrupts the running Cmd they act on, so the
            // press closes no modal here.
            if !matches!(
                active_modal(self),
                Some(ActiveModal::JobGlance | ActiveModal::JobList)
            ) && action_handlers::close_topmost_modal(self)
            {
                return UpdateEffect::Redraw;
            }
            if self.pending_completion.is_some() {
                crate::completion::request::abort(self);
                return UpdateEffect::Redraw;
            }
            if self.pending_hover.is_some() {
                self.pending_hover = None;
                self.pending_hover_request.clear();
                return UpdateEffect::Redraw;
            }
            if let Some(agent_id) = self.term_input_target() {
                mouse::clear_term_selection(self, agent_id);
                let effect = self.show_term_live_screen(agent_id);
                self.write_to_term(agent_id, &[0x03]);
                return effect;
            }
            // Ctrl-C with a keymap binding (`pane == run` -> RunInterrupt) routes
            // through the keymap below. An unbound Ctrl-C quits.
            if self.keymap_lookup(&key, &mut lookup).is_none() {
                return UpdateEffect::Quit;
            }
        }

        // The zoom combo and the diff digit chords, arriving as bytes because
        // the host was asked to deliver them that way. Over the window socket
        // the same press never reaches here at all, being routed straight to
        // the same step, so this sits ahead of every reader that would
        // otherwise take it: terminal passthrough would hand it to a run pane's
        // child, macro capture would record a press the socket transport does
        // not, and the keymap would resolve `=` or `-` to whatever the mode
        // binds, which in insert mode is typing the character.
        //
        // Only the three digits the shipped config binds as diff chords. Any
        // other super-digit falls to the keymap below, the same lookup the
        // socket delivery reaches through the chord handler, so both deliveries
        // treat it alike.
        //
        // Exactly super, not super among others. That is what the host writes,
        // and a press carrying more is a different chord the keymap should get.
        if key.modifiers == KeyModifiers::SUPER {
            match key.code {
                KeyCode::Char('=') => return handle_zoom_step(self, 1),
                KeyCode::Char('-') => return handle_zoom_step(self, -1),
                KeyCode::Char(ch @ ('6' | '9' | '0')) => return handle_chord(self, ch),
                _ => {},
            }
        }

        if let Some(count) = self.pending_macro_replay.take() {
            // A recording needs the key that answers the chord to replay it
            // later, whether the key names a register or cancels the chord.
            // Both arms return here, before the capture every other key goes
            // through below.
            action_handlers::macro_recording::capture(self, &key);
            if let KeyCode::Char(ch) = key.code {
                return action_handlers::macro_recording::execute_replay(self, ch, count);
            }
            return UpdateEffect::Redraw;
        }

        // Only a session that is recording can be toggled out of it, and the
        // false branch calls `capture`, which is itself a no-op with nothing
        // recording. So a session that never records never looks this up.
        let is_record_macro_toggle = self.macro_recording.is_some()
            && self
                .keymap_lookup(&key, &mut lookup)
                .as_ref()
                .is_some_and(|(actions, _)| actions.iter().any(|a| a.name == "RecordMacro"));
        if !is_record_macro_toggle {
            action_handlers::macro_recording::capture(self, &key);
        }

        if let Some(term_id) = self.term_input_target() {
            if let Some((actions, captured_digit)) = self.passthrough_binding(&key) {
                return self.run_bound_actions(
                    &actions,
                    captured_digit,
                    matches!(key.code, KeyCode::Esc),
                );
            }
            return route_key_to_term(self, term_id, key);
        }

        // The guards below all turn on the mode, and resolving it walks the
        // modal stack and clones a pane-tree view, so it is resolved once here
        // and read as the three questions they ask of it. The answer is taken
        // rather than borrowed because the chain mutates as it goes, and taken
        // apart rather than copied because a String per keystroke is the sort
        // of cost this avoids.
        //
        // One answer serves the whole chain because nothing in it changes the
        // mode. The insert block returns on every path that mutates, and each
        // guard below clears only its own pending flag. The assertion at the
        // end of the chain is what keeps that true.
        let (insert_mode, normal_mode, takes_pending) = {
            let mode = self.focused_mode();
            (
                mode == "insert",
                mode == "normal",
                mode == "normal" || mode == "select",
            )
        };

        if insert_mode {
            // A non-printable key the keymap binds falls through to the lookup
            // below, so bindings like `pane == run { Enter -> RunSubmit }`
            // override the built-in insert arms. Printable characters always
            // type, and an unbound key keeps today's insert defaults.
            let printable = is_printable_key(&key);
            // handle_insert_key keeps priority for printable typing and for its
            // transient sub-modes (a completion popup, a pending insert
            // register), whose keys it owns. Otherwise a keymap binding for a
            // non-printable key wins over the built-in defaults. Esc with a
            // completion popup open is the exception. handle_insert_key returns
            // None for it, so it falls through to the keymap and leaves insert.
            let insert_first =
                printable || self.pending_completion.is_some() || self.pending_insert_register;
            // Short-circuits for a printable character, which is what keeps
            // ordinary typing off the lookup entirely.
            let keymap_binds = !insert_first && self.keymap_lookup(&key, &mut lookup).is_some();
            if !keymap_binds && let Some(effect) = handle_insert_key(self, key) {
                // If help is open, keep its filtered list in sync after every
                // text mutation in the prompt input.
                if self.help.is_some() {
                    let active_idx = self.active_workspace;
                    let workspaces = &mut self.workspaces;
                    if let Some(help) = self.help.as_mut() {
                        help.sync_filter(&workspaces[active_idx]);
                    }
                }
                return effect;
            }
        }

        if takes_pending && self.pending_code_action_picker.is_some() {
            if let KeyCode::Char(ch) = key.code {
                match ch {
                    'j' => {
                        if let Some(picker) = self.pending_code_action_picker.as_mut() {
                            let max = picker.entries.len().saturating_sub(1);
                            picker.selected_idx = (picker.selected_idx + 1).min(max);
                        }
                        return UpdateEffect::Redraw;
                    },
                    'k' => {
                        if let Some(picker) = self.pending_code_action_picker.as_mut() {
                            picker.selected_idx = picker.selected_idx.saturating_sub(1);
                        }
                        return UpdateEffect::Redraw;
                    },
                    _ => {},
                }
                if let Some(digit) = ch.to_digit(10)
                    && (1..=9).contains(&digit)
                {
                    let viewport_top = self
                        .pending_code_action_picker
                        .as_ref()
                        .map(|p| {
                            crate::render::symbol_picker::viewport_top_for_picker(
                                p.selected_idx,
                                p.entries.len(),
                            )
                        })
                        .unwrap_or(0);
                    let index = viewport_top + (digit as usize - 1);
                    action_handlers::lsp::pick_code_action(self, index);
                    return UpdateEffect::Redraw;
                }
            }
            if matches!(key.code, KeyCode::Down) {
                if let Some(picker) = self.pending_code_action_picker.as_mut() {
                    let max = picker.entries.len().saturating_sub(1);
                    picker.selected_idx = (picker.selected_idx + 1).min(max);
                }
                return UpdateEffect::Redraw;
            }
            if matches!(key.code, KeyCode::Up) {
                if let Some(picker) = self.pending_code_action_picker.as_mut() {
                    picker.selected_idx = picker.selected_idx.saturating_sub(1);
                }
                return UpdateEffect::Redraw;
            }
            if matches!(key.code, KeyCode::Enter) {
                let index = self
                    .pending_code_action_picker
                    .as_ref()
                    .map(|p| p.selected_idx);
                if let Some(index) = index {
                    action_handlers::lsp::pick_code_action(self, index);
                    return UpdateEffect::Redraw;
                }
            }
            if matches!(key.code, KeyCode::Esc) {
                self.pending_code_action_picker = None;
                self.pending_code_action_request.clear();
                return UpdateEffect::Redraw;
            }
            self.pending_code_action_picker = None;
            self.pending_code_action_request.clear();
        }

        if takes_pending && self.pending_symbol_picker.is_some() {
            if let KeyCode::Char(ch) = key.code {
                match ch {
                    'j' => {
                        if let Some(picker) = self.pending_symbol_picker.as_mut() {
                            let max = picker.entries.len().saturating_sub(1);
                            picker.selected_idx = (picker.selected_idx + 1).min(max);
                        }
                        return UpdateEffect::Redraw;
                    },
                    'k' => {
                        if let Some(picker) = self.pending_symbol_picker.as_mut() {
                            picker.selected_idx = picker.selected_idx.saturating_sub(1);
                        }
                        return UpdateEffect::Redraw;
                    },
                    _ => {},
                }
                if let Some(digit) = ch.to_digit(10)
                    && (1..=9).contains(&digit)
                {
                    let viewport_top = self
                        .pending_symbol_picker
                        .as_ref()
                        .map(|p| {
                            crate::render::symbol_picker::viewport_top_for_picker(
                                p.selected_idx,
                                p.entries.len(),
                            )
                        })
                        .unwrap_or(0);
                    let index = viewport_top + (digit as usize - 1);
                    action_handlers::lsp::pick_symbol(self, index);
                    return UpdateEffect::Redraw;
                }
            }
            if matches!(key.code, KeyCode::Down) {
                if let Some(picker) = self.pending_symbol_picker.as_mut() {
                    let max = picker.entries.len().saturating_sub(1);
                    picker.selected_idx = (picker.selected_idx + 1).min(max);
                }
                return UpdateEffect::Redraw;
            }
            if matches!(key.code, KeyCode::Up) {
                if let Some(picker) = self.pending_symbol_picker.as_mut() {
                    picker.selected_idx = picker.selected_idx.saturating_sub(1);
                }
                return UpdateEffect::Redraw;
            }
            if matches!(key.code, KeyCode::Enter) {
                let index = self.pending_symbol_picker.as_ref().map(|p| p.selected_idx);
                if let Some(index) = index {
                    action_handlers::lsp::pick_symbol(self, index);
                    return UpdateEffect::Redraw;
                }
            }
            if matches!(key.code, KeyCode::Esc) {
                self.pending_symbol_picker = None;
                self.pending_symbol_picker_request.clear();
                return UpdateEffect::Redraw;
            }
            self.pending_symbol_picker = None;
            self.pending_symbol_picker_request.clear();
        }

        // A hover popup consumes half-page scroll keys and auto-closes on any
        // other key (Helix's popup behavior). Ctrl-d/PageDown and Ctrl-u/PageUp
        // scroll it while open, shadowing normal-mode half-page motion. Escape
        // closes and is consumed. Every other key closes it and then dispatches,
        // which also covers the SetMode-only keys that `continue` before the
        // post-dispatch clear below. Ctrl-c is consumed by the close in the
        // Ctrl-c block above, so it never reaches here.
        if takes_pending && self.pending_hover.is_some() {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let scroll_down =
                matches!(key.code, KeyCode::PageDown) || (ctrl && key.code == KeyCode::Char('d'));
            let scroll_up =
                matches!(key.code, KeyCode::PageUp) || (ctrl && key.code == KeyCode::Char('u'));
            if scroll_down || scroll_up {
                if let Some(popup) = self.pending_hover.as_mut() {
                    if scroll_down {
                        popup.scroll_half_pages += 1;
                    } else {
                        popup.scroll_half_pages = popup.scroll_half_pages.saturating_sub(1);
                    }
                }
                return UpdateEffect::Redraw;
            }
            // `y` yanks a live hover selection into the register and keeps the
            // popup and selection open. With no selection it falls through to
            // the auto-close, so a bare `y` still dispatches as normal.
            if key.code == KeyCode::Char('y') && !ctrl {
                let text = self
                    .pending_hover
                    .as_ref()
                    .map(crate::lsp::hover::hover_selected_text)
                    .unwrap_or_default();
                if !text.is_empty() {
                    let fragments = text.split('\n').map(String::from).collect();
                    // This yank is intercepted ahead of the dispatch that
                    // spends the selection for every other command, so it
                    // spends its own.
                    self.take_selected_register();
                    let target = self.active_register();
                    action_handlers::yank::write_fragments_to_register(self, target, fragments);
                    self.set_status("yanked hover selection");
                    return UpdateEffect::Redraw;
                }
            }
            // A pinned card stays up through an incidental key. Esc below is
            // deliberate, so it takes the card down like anything else.
            let pinned = self
                .pending_hover
                .as_ref()
                .is_some_and(|popup| popup.pinned);
            if !pinned || matches!(key.code, KeyCode::Esc) {
                self.pending_hover = None;
                self.pending_hover_request.clear();
            }
            if matches!(key.code, KeyCode::Esc) {
                return UpdateEffect::Redraw;
            }
        }

        if takes_pending && self.pending_find.is_some() {
            // Enter names a line ending rather than a character to search for.
            // One line ends in LF where the next ends in CRLF, so the target is
            // computed from the row. Tab is an ordinary target that the terminal
            // reports as its own key rather than as the character it stands for.
            if matches!(key.code, KeyCode::Enter) {
                let (kind, extend, count) = self.pending_find.take().expect("checked above");
                return action_handlers::movement::execute_find_line_ending(
                    self, kind, extend, count,
                );
            }
            let target = match key.code {
                KeyCode::Tab => Some('\t'),
                KeyCode::Char(ch) => Some(ch),
                _ => None,
            };
            if let Some(ch) = target {
                let (kind, extend, count) = self.pending_find.take().expect("checked above");
                return action_handlers::movement::execute_find(self, kind, ch, extend, count);
            }
            // Cancelling costs the one press and nothing else, as it does for
            // every chord below. The hover popup and the symbol picker above
            // let the key through on purpose, being popups rather than chords.
            self.pending_find = None;
            return UpdateEffect::Redraw;
        }

        if normal_mode && self.pending_mark.is_some() {
            if let KeyCode::Char(ch) = key.code {
                let request = self.pending_mark.take().expect("checked above");
                return action_handlers::marks::execute_mark(self, request, ch);
            }
            self.pending_mark = None;
            return UpdateEffect::Redraw;
        }

        if takes_pending && self.pending_replace {
            self.pending_replace = false;
            let mut encoded = [0u8; 4];
            let text = match key.code {
                KeyCode::Char(ch) => Some(&*ch.encode_utf8(&mut encoded)),
                // Enter names a line ending and Tab a tab, so both replace a
                // run with whitespace no printable key reaches. Always LF: a
                // buffer holds LF whatever its file uses, and the CRLF a file
                // arrived with is restored on save.
                KeyCode::Enter => Some("\n"),
                KeyCode::Tab => Some("\t"),
                _ => None,
            };
            let Some(text) = text else {
                return UpdateEffect::Redraw;
            };
            return action_handlers::with_action_group(self, |stoat| {
                action_handlers::movement::execute_replace(stoat, text)
            });
        }

        if takes_pending && self.pending_surround_add {
            self.pending_surround_add = false;
            match key.code {
                KeyCode::Char(ch) => {
                    return action_handlers::with_action_group(self, |stoat| {
                        action_handlers::surround::execute_surround_add(stoat, ch)
                    });
                },
                // Enter names a line ending, which is how a selection gets put
                // on a line of its own. Always LF: a buffer holds LF whatever
                // its file uses, and the CRLF a file arrived with is restored
                // on save. Inserting one here leaves a stray carriage return in
                // the text instead.
                KeyCode::Enter => {
                    return action_handlers::with_action_group(self, |stoat| {
                        action_handlers::surround::execute_surround_add_pair(stoat, "\n", "\n")
                    });
                },
                // Cancelling costs the one press and nothing else, as it does
                // for every chord below.
                _ => return UpdateEffect::Redraw,
            }
        }

        if takes_pending && self.pending_register_select {
            if let KeyCode::Char(ch) = key.code {
                self.pending_register_select = false;
                action_handlers::yank::execute_select_register(self, ch);
                return UpdateEffect::Redraw;
            }
            self.pending_register_select = false;
            return UpdateEffect::Redraw;
        }

        if takes_pending && self.pending_surround_replace != SurroundReplaceStage::Idle {
            if let KeyCode::Char(ch) = key.code {
                let stage = self.pending_surround_replace;
                self.pending_surround_replace = SurroundReplaceStage::Idle;
                match stage {
                    SurroundReplaceStage::AwaitFrom => {
                        self.pending_surround_replace = SurroundReplaceStage::AwaitTo(ch);
                        return UpdateEffect::Redraw;
                    },
                    SurroundReplaceStage::AwaitTo(from) => {
                        return action_handlers::with_action_group(self, |stoat| {
                            action_handlers::surround::execute_surround_replace(stoat, from, ch)
                        });
                    },
                    SurroundReplaceStage::Idle => unreachable!(),
                }
            }
            self.pending_surround_replace = SurroundReplaceStage::Idle;
            return UpdateEffect::Redraw;
        }

        if takes_pending && self.pending_surround_delete {
            if let KeyCode::Char(ch) = key.code {
                self.pending_surround_delete = false;
                return action_handlers::with_action_group(self, |stoat| {
                    action_handlers::surround::execute_surround_delete(stoat, ch)
                });
            }
            self.pending_surround_delete = false;
            return UpdateEffect::Redraw;
        }

        if takes_pending && self.pending_textobject_select.is_some() {
            if let KeyCode::Char(ch) = key.code {
                let (mode, count) = self.pending_textobject_select.expect("checked above");
                self.pending_textobject_select = None;
                return action_handlers::textobject::execute_select_textobject(
                    self, mode, ch, count,
                );
            }
            // Cancelling costs the one press and nothing else. A fall-through
            // runs the key's own binding as well, which drops the chord and
            // leaves select mode on the same Escape.
            self.pending_textobject_select = None;
            return UpdateEffect::Redraw;
        }

        if takes_pending && self.pending_goto_word.is_some() {
            if let KeyCode::Char(ch) = key.code {
                let labels = self.pending_goto_word.as_ref().expect("checked above");
                match crate::goto_word::step_jump(labels, &self.pending_goto_word_input, ch) {
                    crate::goto_word::JumpStep::Jump(range) => {
                        self.pending_goto_word = None;
                        self.pending_goto_word_input.clear();
                        return match self.pending_goto_word_extend.take() {
                            Some(primary) => action_handlers::movement::extend_to_word_range(
                                self, primary, range,
                            ),
                            None => action_handlers::movement::jump_to_word_range(self, range),
                        };
                    },
                    crate::goto_word::JumpStep::Continue => {
                        self.pending_goto_word_input.push(ch);
                        return UpdateEffect::Redraw;
                    },
                    crate::goto_word::JumpStep::Cancel => {
                        self.pending_goto_word = None;
                        self.pending_goto_word_extend = None;
                        self.pending_goto_word_input.clear();
                        return UpdateEffect::Redraw;
                    },
                }
            }
            // Consumed for the reason the textobject arm above gives.
            self.pending_goto_word = None;
            self.pending_goto_word_extend = None;
            self.pending_goto_word_input.clear();
            return UpdateEffect::Redraw;
        }

        // The guards above are read at the mode this press started in, which
        // holds only while none of them changes it. They clear pending flags
        // and nothing else today, and this is what says so if that stops being
        // true.
        debug_assert_eq!(
            takes_pending,
            matches!(self.focused_mode(), "normal" | "select"),
            "a key guard changed the mode the guards after it were read at"
        );

        // The held review and walkthrough modes step by a count as normal mode
        // does, but none of the chords above arm in them.
        let count_active_mode =
            takes_pending || matches!(self.focused_mode(), "review" | "walkthrough");
        if count_active_mode
            && self.pending_count.is_some()
            && key.modifiers.is_empty()
            && let KeyCode::Char(ch) = key.code
            && ch.is_ascii_digit()
        {
            let digit = ch.to_digit(10).expect("ascii digit");
            let new_count = self
                .pending_count
                .unwrap_or(0)
                .saturating_mul(10)
                .saturating_add(digit);
            self.pending_count = Some(new_count);
            return UpdateEffect::Redraw;
        }

        let Some((actions, captured_digit)) = self.keymap_lookup(&key, &mut lookup).clone() else {
            if count_active_mode
                && let KeyCode::Char(ch) = key.code
                && ch.is_ascii_digit()
                && key.modifiers.is_empty()
            {
                let digit = ch.to_digit(10).expect("ascii digit");
                self.pending_count = Some(digit);
                return UpdateEffect::Redraw;
            }
            return UpdateEffect::None;
        };

        self.run_bound_actions(&actions, captured_digit, matches!(key.code, KeyCode::Esc))
    }

    fn run_bound_actions(
        &mut self,
        actions: &Arc<[ResolvedAction]>,
        captured_digit: Option<f64>,
        dismisses_pinned: bool,
    ) -> UpdateEffect {
        let mut effect = UpdateEffect::None;
        let mut dispatched_action = false;
        let mut dispatched_hover = false;
        let mut dispatched_code_action = false;
        let mut dispatched_rename_symbol = false;
        let mut dispatched_symbol_picker = false;
        // A dispatch that raises its own popup keeps it. An unchanged generation
        // means every popup on screen predates the chord, which is what the
        // post-dispatch clear below is for.
        let hover_before = self.pending_hover.as_ref().map(|popup| popup.generation);
        // The editing half of an insert-entry chord runs before the mode
        // switch, so it has to know the switch follows and leave its undo
        // group open for the session to adopt.
        self.group_held_for_insert = actions.iter().any(|ra| {
            ra.name == "SetMode"
                && ra
                    .args
                    .first()
                    .and_then(keymap_state::arg_as_str)
                    .is_some_and(|mode| mode.as_str() == "insert")
        });
        // A pinned mode outlives every binding that rides a mode switch on top
        // of real work, so that switch is dropped and the chord's keys repeat.
        // A binding that switches and nothing else -- Escape -- is the release,
        // so its switch runs.
        let holds_mode = self.focused_editor_pinned()
            && !actions
                .iter()
                .all(|ra| ra.name == "SetMode" || ra.name == "SetVar");
        let mut entered_primary = false;
        for ra in actions.iter() {
            if ra.name == "SetMode" {
                if holds_mode {
                    continue;
                }
                if let Some(mode_name) = ra.args.first().and_then(keymap_state::arg_as_str) {
                    entered_primary |= PRIMARY_MODES.contains(&mode_name.as_str());
                    self.transition_mode(mode_name);
                    effect = UpdateEffect::Redraw;
                }
                continue;
            }
            if ra.name == "SetVar" {
                self.set_user_var(ra);
                effect = UpdateEffect::Redraw;
                continue;
            }
            if ra.name == "Hover" {
                dispatched_hover = true;
            }
            if ra.name == "CodeAction" {
                dispatched_code_action = true;
            }
            if ra.name == "RenameSymbol" {
                dispatched_rename_symbol = true;
            }
            if ra.name == "OpenSymbolPicker" {
                dispatched_symbol_picker = true;
            }
            if let Some(action) = keymap::resolve_action(&ra.name, &ra.args, captured_digit) {
                dispatched_action = true;
                // A session action must not run with the holder as the active
                // workspace, so it waits for the scope's caller to run it once
                // the scope ends.
                if self.global_scope.is_some()
                    && !matches!(global_pane::route(action.kind()), Route::Holder)
                {
                    self.global_deferred.push(action);
                    effect = UpdateEffect::Redraw;
                    continue;
                }
                let e = action_handlers::dispatch(self, &*action);
                match e {
                    UpdateEffect::Quit => return UpdateEffect::Quit,
                    UpdateEffect::Redraw => effect = UpdateEffect::Redraw,
                    UpdateEffect::None => {},
                }
            }
        }
        // The chord is over, so a later dispatch from anywhere else seals its
        // own group again.
        self.group_held_for_insert = false;
        // A deliberate dismissal takes the popup down whatever the binding did.
        // It cannot ride the action-dependent clear below, because a mode binds
        // Esc to a mode switch, which returns before anything counts as
        // dispatched.
        if dismisses_pinned {
            self.pending_hover = None;
            self.pending_hover_request.clear();
        }
        // A switch into a primary mode ends the command a count prefixed, as
        // an action does. A chord mode keeps the count, because the key after
        // it still completes the command.
        if entered_primary {
            self.pending_count = None;
        }
        if dispatched_action {
            self.pending_count = None;
            if !dispatched_hover {
                let popup = self.pending_hover.as_ref();
                let stale = popup.map(|popup| popup.generation) == hover_before;
                // A pinned card outlives an action the same way it outlives a
                // key press. The tour, not the last thing dispatched, decides
                // when it goes.
                if stale && !popup.is_some_and(|popup| popup.pinned) {
                    self.pending_hover = None;
                }
                self.pending_hover_request.clear();
            }
            if !dispatched_code_action {
                self.pending_code_action_picker = None;
                self.pending_code_action_request.clear();
            }
            if !dispatched_rename_symbol {
                self.pending_prepare_rename.clear();
            }
            if !dispatched_symbol_picker {
                self.pending_symbol_picker = None;
                self.pending_symbol_picker_request.clear();
            }
        }
        effect
    }

    fn handle_agent_control(&mut self, ctl: AgentControl) -> UpdateEffect {
        table::follow_jumps(self.active_workspace_mut());
        match ctl {
            AgentControl::Open {
                uid,
                client,
                term,
                paths,
                split,
                hold,
                done,
            } => {
                let Some(ws_id) = self
                    .workspaces
                    .iter()
                    .find(|(_, ws)| ws.uid == uid)
                    .map(|(id, _)| id)
                else {
                    let _ = done.send(false);
                    return UpdateEffect::None;
                };
                enter_agent_workspace(self, ws_id);
                crate::lsp::session::close_cursor_answers(self);

                let executor = self.executor.clone();
                let (target, shell) = {
                    let ws = self.active_workspace_mut();
                    match term.and_then(|token| Self::terminal_pane_for_token(ws, token)) {
                        Some((pane, term_id)) => {
                            ws.panes.set_focus(pane);
                            ws.focus = FocusTarget::SplitPane;
                            (pane, Some(term_id))
                        },
                        None if split => {
                            let pane = ws.panes.split(crate::pane::Axis::Vertical);
                            // The split copies the focused view, and an open
                            // that fails or reads on the pool keeps that copy in
                            // a second pane.
                            let scratch = view_lifecycle::scratch_editor_view(ws, executor.clone());
                            ws.panes.pane_mut(pane).view = scratch;
                            ws.focus = FocusTarget::SplitPane;
                            (pane, None)
                        },
                        None => (crate::agent_goto::target_pane(ws, executor.clone()), None),
                    }
                };

                let Some((first, rest)) = paths.split_first() else {
                    let _ = done.send(false);
                    return UpdateEffect::None;
                };
                // Each further file takes a split and the focus, which ends the
                // width that covers the first one.
                if rest.is_empty() {
                    crate::agent_goto::note_covered(self, target, first);
                }
                let opened = match shell {
                    Some(shell) => crate::buffer_lifecycle::open_file_over_shell(
                        self,
                        target,
                        shell,
                        first,
                        OpenOrigin::Named,
                    ),
                    None => table::keep_query(self, target, |stoat| {
                        crate::buffer_lifecycle::open_file_in_pane(
                            stoat,
                            target,
                            first,
                            OpenOrigin::Named,
                        )
                    }),
                };
                let mut opens = vec![(first, opened)];
                for path in rest {
                    let next = {
                        let ws = self.active_workspace_mut();
                        let next = ws.panes.split(crate::pane::Axis::Vertical);
                        // The split copies the focused view, and an open that
                        // fails or reads on the pool keeps that copy in a second
                        // pane.
                        let scratch = view_lifecycle::scratch_editor_view(ws, executor.clone());
                        ws.panes.pane_mut(next).view = scratch;
                        next
                    };
                    opens.push((
                        path,
                        crate::buffer_lifecycle::open_file_in_pane(
                            self,
                            next,
                            path,
                            OpenOrigin::Named,
                        ),
                    ));
                }

                // The original sender drops with the match, so the clones on
                // the buffers and on the reads still on the pool are the only
                // ones. The command returns when the last buffer leaves the
                // editor.
                let held = match hold {
                    Some(hold) => {
                        let label = match term {
                            Some(token) => self
                                .active_workspace()
                                .terms
                                .values()
                                .find(|session| session.token == token)
                                .and_then(|session| session.session.foreground_process_name())
                                .unwrap_or_else(|| "shell".to_string()),
                            None => "agent".to_string(),
                        };
                        let mut held = false;
                        for (path, opened) in opens {
                            let waiter = BridgeWaiter {
                                client,
                                label: label.clone(),
                                done: hold.clone(),
                            };
                            held |= match opened {
                                Some(id) => {
                                    self.active_workspace_mut().hold_buffer(id, waiter);
                                    true
                                },
                                None => {
                                    crate::buffer_lifecycle::hold_pending_open(self, path, waiter)
                                },
                            };
                        }
                        held
                    },
                    None => false,
                };
                let _ = done.send(held);
                follow_cursor(self);
                UpdateEffect::Redraw
            },
            AgentControl::Goto {
                uid,
                path,
                spec,
                reply,
            } => {
                let Some(ws_id) = self
                    .workspaces
                    .iter()
                    .find(|(_, ws)| ws.uid == uid)
                    .map(|(id, _)| id)
                else {
                    let _ = reply.send(json!({ "error": "unknown session" }));
                    return UpdateEffect::None;
                };
                enter_agent_workspace(self, ws_id);
                crate::lsp::session::close_cursor_answers(self);
                let _ = reply.send(crate::agent_goto::goto(self, &path, spec));
                follow_cursor(self);
                UpdateEffect::Redraw
            },
            AgentControl::Act { uid, expr, reply } => {
                let Some(ws_id) = self
                    .workspaces
                    .iter()
                    .find(|(_, ws)| ws.uid == uid)
                    .map(|(id, _)| id)
                else {
                    let _ = reply.send(json!({ "error": "unknown session" }));
                    return UpdateEffect::None;
                };
                let action = match keymap_state::parse_bound_action(&expr) {
                    Ok(action) => action,
                    Err(reason) => {
                        let _ = reply.send(json!({ "error": reason }));
                        return UpdateEffect::None;
                    },
                };

                enter_agent_workspace(self, ws_id);
                let name = action.name.clone();
                let effect = self.run_bound_actions(&Arc::from([action]), None, false);
                follow_cursor(self);
                let _ = reply.send(json!({ "reply": "act", "action": name }));
                effect.merge(UpdateEffect::Redraw)
            },
            AgentControl::Keys { uid, steps, reply } => {
                let Some(ws_id) = self
                    .workspaces
                    .iter()
                    .find(|(_, ws)| ws.uid == uid)
                    .map(|(id, _)| id)
                else {
                    let _ = reply.send(json!({ "error": "unknown session" }));
                    return UpdateEffect::None;
                };

                enter_agent_workspace(self, ws_id);
                let mut effect = UpdateEffect::None;
                let mut count = 0;
                for step in steps {
                    if let InputStep::Key(key) = step {
                        effect = effect.merge(self.update(Event::Key(key)));
                        count += 1;
                    }
                }
                let _ = reply.send(json!({ "reply": "keys", "count": count }));
                effect.merge(UpdateEffect::Redraw)
            },
            AgentControl::Watch { uid, client, tx } => {
                if !self.workspaces.iter().any(|(_, ws)| ws.uid == uid) {
                    let _ = tx.send(json!({ "error": "unknown session" }));
                    return UpdateEffect::None;
                }
                self.view_watchers.push(ViewWatcher {
                    uid,
                    client,
                    tx,
                    last: Value::Null,
                });
                self.notify_view_watchers();
                UpdateEffect::None
            },
            AgentControl::ClientGone { uid, client } => {
                self.view_watchers
                    .retain(|watcher| (watcher.uid, watcher.client) != (uid, client));
                let Some((id, ws)) = self.workspaces.iter_mut().find(|(_, ws)| ws.uid == uid)
                else {
                    return UpdateEffect::None;
                };
                ws.drop_client_waiters(client);
                crate::buffer_lifecycle::drop_pending_waiters(self, id, client);
                UpdateEffect::Redraw
            },
            AgentControl::Query {
                uid,
                request,
                reply,
            } => {
                crate::agent_ipc::answer_agent_query(self, uid, request, reply);
                UpdateEffect::None
            },
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn handle_queued_pty(&mut self) -> bool {
        let mut handled = false;
        while let Ok(notif) = self.pty_rx.try_recv() {
            self.handle_pty_notification(notif);
            handled = true;
        }
        handled
    }

    fn handle_pty_notification(&mut self, notif: PtyNotification) -> UpdateEffect {
        let notif = match notif {
            PtyNotification::TermOutput {
                workspace,
                agent_id,
                data,
            } => {
                let (workspace, agent_id) = self.term_route(workspace, agent_id);
                PtyNotification::TermOutput {
                    workspace,
                    agent_id,
                    data,
                }
            },
            PtyNotification::TermExited { workspace, term_id } => {
                let (workspace, term_id) = self.term_route(workspace, term_id);
                self.term_routes.retain(|_, at| *at != (workspace, term_id));
                PtyNotification::TermExited { workspace, term_id }
            },
            other => other,
        };

        match notif {
            PtyNotification::SshOutput { data } => ssh_session::forward_output(self, data),
            PtyNotification::SshExited { exit_status } => ssh_session::finish(self, exit_status),
            // The session arm closes or restores a pane of a session layout,
            // and a Global Pane lives in no session.
            PtyNotification::TermExited { workspace, term_id }
                if Some(workspace) == self.global_holder =>
            {
                match self.retire_global_terminal(term_id) {
                    true => UpdateEffect::Redraw,
                    false => UpdateEffect::None,
                }
            },
            PtyNotification::CmdOutput { workspace, .. }
            | PtyNotification::CmdExited { workspace, .. }
            | PtyNotification::TermOutput { workspace, .. }
            | PtyNotification::TermExited { workspace, .. } => {
                // The holder's panes show in whichever session is shown.
                let on_screen =
                    workspace == self.active_workspace || Some(workspace) == self.global_holder;
                self.in_workspace(workspace, |stoat| {
                    handle_session_notification(stoat, notif, on_screen)
                })
                .unwrap_or(UpdateEffect::None)
            },
        }
    }

    fn drive_background(&mut self) {
        let focused = self.focused_editor_ids();
        // A diff that lands here can move every row, so the place that the last
        // input left the view in is noted first.
        if let Some(editor) = focused_editor_mut(self)
            && editor.diff_view
        {
            editor_view::note_seat(editor);
        }

        crate::project_env::ensure_loaded(self);
        crate::project_env::install_pending(self);
        install_pending_workspace_restores(self);
        start_background_restore(self);
        respawn_global_terminals(self);
        action_handlers::review_walk::check_restored_walk(self);
        crate::session_log::sync(self);
        crate::diff_warm::ensure_diff_warm(self);
        crate::diff_warm::install_finished(self);
        crate::buffer_lifecycle::install_pending_opens(self);
        action_handlers::sync_palette_picker(self);
        action_handlers::run::sync_run_prompts(self);
        action_handlers::sync_file_finder_preview(self);
        action_handlers::search::sync_search_preview(self);
        action_handlers::split_selection::sync_regex_preview(self);
        self.drive_parse_jobs();
        self.drive_diff_jobs();

        action_handlers::run::pump_handoffs(self);
        self.tick_cmds();
        self.drive_pumps();
        // Not gated on the pumps' progress. The `.git` refresh drain stales
        // every map and still reports none.
        self.drive_diff_jobs();
        button_repeat::drain(self);
        table::follow_jumps(self.active_workspace_mut());
        action_handlers::lsp::follow_texts(self);

        // The user goes on working while a file is read or a server looks for a
        // jump, so a popup can come up after the action that asked.
        if self.focused_editor_ids() != focused {
            crate::lsp::session::close_cursor_answers(self);
            follow_cursor(self);
        }
        crate::lsp::document_highlight::follow_moved_cursor(self);
    }

    fn drive_pumps(&mut self) -> bool {
        let external = self.drain_external();

        let commits = action_handlers::pump_commits(self);
        let commit_picker = action_handlers::review_walk::pump_commit_picker(self);
        action_handlers::review_walk::sync_commit_picker(self);

        let code_search = action_handlers::code_search::pump_code_search(self);
        action_handlers::code_search::sync_code_search(self);

        let git_jobs = git_jobs::pump(self);
        let status_preview = crate::git_status::pump_preview(self);
        let commit_wait = action_handlers::git_commit::pump_commit_wait(self);
        let commit_context = crate::commit_context::pump(self);
        let blame = {
            let Self {
                workspaces,
                active_workspace,
                executor,
                fs_host,
                git_host,
                redraw_notify,
                ..
            } = self;
            workspaces[*active_workspace].pump_blame(executor, fs_host, git_host, redraw_notify)
        };
        let blame_card = action_handlers::blame::pump_card(self);
        let blame_rest = action_handlers::blame::pump_rest(self);
        let blame_parent = action_handlers::blame::pump_blame_parent(self);
        let commit_preview = commit_preview::pump(self);

        let changed_file_jump = action_handlers::movement::pump_changed_file_jump(self);
        let diff_wants = action_handlers::review::pump_diff_wants(self);
        let conflict_file = action_handlers::conflict_view::pump_conflict_file(self);
        let diff_changes_stack = crate::diff_changes::pump_diff_changes_stack(self);
        let structured = crate::structured::pump(self);
        let tables = table::pump_tables(self);
        let held_apply = action_handlers::table::land_held_apply(self);
        let data_diffs = crate::data_diff::pump_data_diffs(self);
        let widened_screen = action_handlers::pane::widen_focused_screen(self);
        let diff_nav_jump = crate::code_index::nav::pump_diff_nav_jump(self);
        let lsp = action_handlers::lsp::pump_all(self);
        action_handlers::workspace::sync_workspace_picker(self);
        crate::jobs::sync_glance(self);
        action_handlers::jobs::sync_job_list(self);
        action_handlers::picker::sync_location_picker(self);
        action_handlers::picker::sync_diagnostics_picker(self);
        action_handlers::picker::sync_jumplist_picker(self);
        action_handlers::picker::sync_walkthrough_picker(self);
        action_handlers::query_finder::sync(self);
        action_handlers::picker::sync_pane_finder(self);

        let followed_change = action_handlers::file::drain_followed_change(self);
        let live_reload = crate::auto_reload::drain_live_reload(self);
        let auto_reload = crate::auto_reload::pump_auto_reload_install(self);

        let format_on_save = action_handlers::file::pump_format_on_save(self);
        let pending_save = action_handlers::file::pump_pending_save(self);
        // The saves and reloads above land after the structured pump. One can
        // leave a buffer clean, or move it past its last sort or format, so
        // the notes of its unsaved edits and those marks follow here in the
        // same frame.
        crate::structured::sync_edits(self.active_workspace_mut());
        let completion = crate::completion::request::pump(self);
        let completion_resolve = crate::completion::resolve::pump_completion_resolve(self);
        let completion_accept = crate::completion::accept::pump_completion_accept(self);
        let user_commands = action_handlers::user_command::pump(self);
        action_handlers::sync_pick_preview(self);

        external
            || commits
            || commit_picker
            || git_jobs
            || status_preview
            || commit_wait
            || commit_context
            || blame
            || blame_card
            || blame_rest
            || blame_parent
            || commit_preview
            || code_search
            || changed_file_jump
            || diff_wants
            || conflict_file
            || diff_changes_stack
            || structured
            || tables
            || held_apply
            || data_diffs
            || widened_screen
            || diff_nav_jump
            || lsp
            || followed_change
            || live_reload
            || auto_reload
            || format_on_save
            || pending_save
            || completion
            || completion_resolve
            || completion_accept
            || user_commands
    }

    fn handle_stoatty_present(&mut self, peer: Option<StoattyPeer>) -> UpdateEffect {
        // Set before the check below, because a plain terminal reports `None`
        // and that answer still ends the wait a reconnect is gated on.
        self.terminal_reported = true;
        let display_scale = peer
            .map(|peer| peer.scale)
            .filter(|&scale| scale > 0)
            .map(|scale| scale as f32 / 1000.0);
        self.main_surface_mut().display_scale = display_scale;

        let Some(peer) = peer else {
            return match self.reopen_remembered_windows() {
                true => UpdateEffect::Redraw,
                false => UpdateEffect::None,
            };
        };
        if self.stoatty {
            return UpdateEffect::Redraw;
        }

        self.stoatty = true;
        self.stoatty_protocol = peer.protocol;
        self.reopen_remembered_windows();
        apc_emit::emit_theme_default_colors(self);
        apc_emit::sync_zoom_claim(self);

        UpdateEffect::Redraw
    }

    #[cfg(any(test, feature = "test-support"))]
    fn render(&mut self) -> Buffer {
        let mut buf = Buffer::empty(self.size());
        self.paint_into(&mut buf, None);
        buf
    }

    fn paint_into(
        &mut self,
        buf: &mut Buffer,
        blanked: Option<(&Cell, Vec<Hold>)>,
    ) -> (Vec<Hold>, Vec<(Rect, u64)>) {
        self.render_tick += 1;
        let blank = crate::render::themed_blank(&self.theme);
        let (blanked, holds) = blanked.unzip();
        // Checked before the resize, which pads a grown buffer with
        // `Cell::EMPTY` rather than the blank. The session pass blanks stale
        // holds after the global column has painted, so a window with a column
        // starts from a blank buffer.
        let prefilled = buf.area == self.size()
            && blanked == Some(&blank)
            && self.global_column_rect().is_none();
        buf.resize(self.size());
        let holds = match prefilled {
            true => holds.unwrap_or_default(),
            false => {
                buf.content.fill(blank);
                Vec::new()
            },
        };

        // Keep every editor's syntax coloring in step with the session toggle
        // before painting, so a newly opened editor inherits the current
        // state. set_syntax_highlighting is a no-op when already in sync.
        //
        // The diff toggle only ever subtracts. A pane the session toggle left
        // plain stays plain, and a diff view under a diff toggle that is off
        // goes plain whatever the session says.
        let syntax = self.syntax_highlight;
        let diff_syntax = self.diff_syntax;
        for editor in self.active_workspace_mut().editors.values_mut() {
            let on = syntax && (diff_syntax || !editor.diff_view);
            editor.display_map.set_syntax_highlighting(on);
        }

        // Take the scene and undercurl buffers out so `frame` can hold `&mut`
        // to them alongside its `&mut self` borrow. Widgets append into the
        // scene and the editor renderer records diagnostic spans during paint.
        let mut scene = std::mem::take(&mut self.surface.apc_scene);
        scene.clear();
        // Re-declared per frame rather than at construction. The session paints
        // before the ident handshake answers, so a scene built with `Stoat` would
        // be stuck at whatever was true then.
        scene.set_live(self.stoatty);
        scene.set_batch_protocol(self.stoatty_protocol >= BATCHED_DECORATIONS_PROTOCOL);
        scene.set_nudge_protocol(self.stoatty_protocol >= NUDGE_PROTOCOL);
        scene.set_ink_protocol(self.stoatty_protocol >= INK_PROTOCOL);
        scene.set_grid_inset_protocol(self.stoatty_protocol >= GRID_INSET_PROTOCOL);
        scene.set_scaled_cell(self.scaled_cell());
        scene.set_pixel_rows(self.pixel_rows().map(|rows| (rows.cell, rows.scale)));
        let mut undercurls = std::mem::take(&mut self.surface.pending_undercurls);
        undercurls.begin();
        // The column paints first, so the session pass's modals and popups
        // cover it.
        self.in_global(|stoat| {
            crate::render::frame(stoat, buf, &mut scene, &mut undercurls, Vec::new());
        });
        let painted = crate::render::frame(self, buf, &mut scene, &mut undercurls, holds);
        self.surface.apc_scene = scene;
        self.surface.pending_undercurls = undercurls;
        painted
    }
}

/// Handle one key press in the active workspace, then follow the cursor the
/// key moved.
///
/// [`Stoat::update`] runs this inside [`Stoat::in_global`] while a Global Pane
/// takes input, so the press reads that pane's keymap state.
fn update_key(stoat: &mut Stoat, key: KeyEvent) -> UpdateEffect {
    stoat.button_repeat = None;
    stoat.click = None;
    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);

    // A key pressed mid wheel-glide first clamps the anchored cursor
    // into the landing scrolloff band, so the deferred follow cannot
    // strand it off-screen and `ensure_cursor_in_view` cannot snap
    // the view backward to where the cursor used to be.
    if let Some(editor) = focused_editor_mut(stoat)
        && editor.scroll_glide == ScrollGlide::Wheel
    {
        editor_view::rehome_cursor(editor, scrolloff);
    }

    stoat.view_returned = false;
    let before = stoat.focused_cursor_pos();
    let rows_before = focused_rows(stoat);
    let folds_before = FoldWatch::start(stoat);
    let workspace_before = stoat.active_workspace;
    let window_before = stoat.windows.focused;
    let focus_before = stoat.active_workspace().focus;
    let pane_before = stoat.active_workspace().panes.focus();
    let popup_before = stoat.pending_completion.is_some();
    let effect = stoat.handle_key(key);
    stoat.rest_left_pane(workspace_before, window_before, focus_before, pane_before);
    let cursor_moved = stoat.focused_cursor_pos() != before && !stoat.view_returned;

    // A key the completion popup does not own accepts the selected
    // row and then does its own work. An unbound key has no work of
    // its own and reports no change, but the accept wrote the row
    // and closed the popup, so the frame repaints.
    let popup_closed = popup_before && stoat.pending_completion.is_none();

    // Re-follow the cursor when a key moved it, pulling the view
    // along so a count jump past the margin lands the view on the
    // cursor rather than stranding it on the edge. A keyboard scroll
    // (z j / z k) never moves the cursor, so its view stays put. So
    // does a view that a prompt gave back along with its cursor. A
    // changes view scrolls its stack, since each excerpt paints at
    // the stack rows the layout gives it. Both first open the folds
    // that hide a cursor, which moves the rows the follow reads. An
    // editor also opens a fold at a cursor whose text the key changed.
    let scrolled = if stoat.active_workspace().focused_diff_changes_id().is_some() {
        let revealed = crate::diff_changes::reveal_cursor(stoat);
        let scrolled = cursor_moved && crate::diff_changes::follow_cursor(stoat, scrolloff);
        revealed || scrolled
    } else {
        let edited = folds_before.is_some_and(|folds| folds.reveal(stoat));
        let opened = fold_reveal::reveal_focused_cursors(stoat) || edited;

        let shorter = rows_before
            .zip(focused_rows(stoat))
            .is_some_and(|((id, before), (focused, after))| focused == id && after < before);
        let followed = match focused_editor_mut(stoat) {
            Some(editor) if cursor_moved || opened => match shorter {
                true => editor_view::follow_shorter_text(editor, scrolloff),
                false => editor_view::follow_jump(editor, scrolloff),
            },
            _ => false,
        };
        opened || followed
    };

    if scrolled || popup_closed {
        effect.merge(UpdateEffect::Redraw)
    } else {
        effect
    }
}

/// The focused editor and the display rows that its text takes.
///
/// Sampled before and after a key, so the follow can tell that the key took rows
/// from the text. The workspace goes with the id, which repeats across workspaces.
fn focused_rows(stoat: &mut Stoat) -> Option<((WorkspaceId, EditorId), u32)> {
    let workspace = stoat.active_workspace;
    let (id, editor) = focused_editor_entry(stoat)?;
    Some(((workspace, id), editor.display_map.line_count()))
}

/// Run the actions an input bound inside the holder scope, now in the shown
/// session, and fold their effects into `effect`.
///
/// They run in the order they were bound.
fn run_global_deferred(stoat: &mut Stoat, mut effect: UpdateEffect) -> UpdateEffect {
    for action in std::mem::take(&mut stoat.global_deferred) {
        effect = effect.merge(action_handlers::dispatch(stoat, &*action));
    }
    effect
}

/// Whether a key or a paste goes to the Global Pane that holds the focus.
///
/// A modal belongs to the session, so with one open the input goes to it and
/// the Global Pane keeps the focus underneath. Input fed back from inside the
/// holder scope, as a macro replay feeds its keys, stays in that scope.
fn global_takes_input(stoat: &Stoat) -> bool {
    stoat.global_focus && stoat.global_scope.is_none() && active_modal(stoat).is_none()
}

/// Deliver one window-IPC event, for a test driving an Extended Window.
///
/// Takes the event rather than the private [`WindowIpc`] wrapper, so neither the
/// enum nor [`Stoat::handle_window_ipc`] widens for a test elsewhere.
#[cfg(any(test, feature = "test-support"))]
pub fn deliver_window_event(stoat: &mut Stoat, event: WindowIpcEvent) -> UpdateEffect {
    stoat.handle_window_ipc(WindowIpc::Event(event))
}

/// Paint one frame into `buf`, for a test reading the cells a frame produced.
///
/// It settles the repo root first, which [`EventLoop::paint_into`] leaves to its
/// caller.
#[cfg(any(test, feature = "test-support"))]
pub fn paint_frame(stoat: &mut Stoat, buf: &mut Buffer) {
    stoat.sync_repo_root();
    stoat.paint_into(buf, None);
}

/// Paint every Extended Window in Window order, each from its own seat.
///
/// A window whose terminal has not reported a size paints no frame. Only the
/// window that holds the focus answers a terminal cursor, and no frame lists
/// a capture. The window seated on entry is seated again on return.
///
/// See also:
/// - [`RenderFrame::extended`], which carries the frames to the UI thread.
pub fn paint_extended_windows(stoat: &mut Stoat) -> Vec<WindowFrame> {
    let mut frames = Vec::new();

    // FIXME: Every window paints on every frame, so a change in one window
    // costs a paint of all of them.
    for window in stoat.windows.extended_ids() {
        let frame = stoat.in_window(window, |stoat| {
            if stoat.size().is_empty() {
                return None;
            }
            let mut buffer = Buffer::empty(stoat.size());
            stoat.paint_into(&mut buffer, None);
            let undercurl = undercurl::build(&buffer, stoat.surface.pending_undercurls.spans());

            Some(WindowFrame {
                window,
                buffer: Arc::new(buffer),
                cursor: stoat.focus_cursor_screen_pos(),
                undercurl,
                resident: window_resident_rects(stoat),
                captures: Vec::new(),
            })
        });
        frames.extend(frame);
    }
    frames
}

/// The rects where resident pools composite over the seated window's live
/// grid, its session layout's and then its global column's.
fn window_resident_rects(stoat: &mut Stoat) -> Vec<Rect> {
    let mut rects = apc_emit::resident_pool_rects(stoat);
    rects.extend(
        stoat
            .in_global(|stoat| apc_emit::resident_pool_rects(stoat))
            .unwrap_or_default(),
    );
    rects
}

/// Route a gesture that stoatty reported in pool `pool` of `window`, a
/// terminal pool or a pixel list's, at grid cell `grid` and at the pool's
/// own `cell`, with `mods` as the modifier bitmask.
///
/// The gesture is read in the window that holds the pool, as a terminal
/// report is read in the main window. The grid cell runs the modal gates,
/// the divider arming, and the focus there. The surface that takes the
/// gesture reads `cell` through [`Stoat::pool_pointer`], since only the
/// terminal knows which cell of a terminal pool, or which pixel of a pixel
/// list, is under the pointer. A side button does nothing.
fn handle_pool_mouse(
    stoat: &mut Stoat,
    window: WindowId,
    pool: u32,
    kind: MouseKind,
    grid: (u16, u16),
    cell: (u16, u16),
    mods: u8,
) -> UpdateEffect {
    let Some(kind) = mouse_event_kind(kind) else {
        return UpdateEffect::None;
    };

    stoat.pool_pointer = Some((pool, cell.0, cell.1));
    let effect = route_mouse(
        stoat,
        window,
        MouseEvent {
            kind,
            column: grid.0,
            row: grid.1,
            modifiers: ipc_modifiers(mods),
        },
    );
    stoat.pool_pointer = None;
    effect
}

/// Route a pointer event in the grid cells of `window` through the pane mouse
/// handlers under that window's seat.
///
/// A press moves the focus to `window` before anything reads it, so its
/// double-click pair and its repeat start in that window.
fn route_mouse(stoat: &mut Stoat, window: WindowId, mouse: MouseEvent) -> UpdateEffect {
    let menu_closed = match mouse.kind {
        MouseEventKind::Down(_) => move_window_focus(stoat, window),
        _ => false,
    };
    button_repeat::note_press(stoat, PressSource::Terminal(mouse));
    double_click::note_press(stoat, PressSource::Terminal(mouse));
    let effect = in_pointer_window(stoat, window, |stoat| route_seated_mouse(stoat, mouse));
    // A press that no handler took leaves the pair unread, and a repeat's
    // replay of it must find none.
    stoat.double_press = None;
    match menu_closed {
        true => effect.merge(UpdateEffect::Redraw),
        false => effect,
    }
}

/// Route a pointer event through the pane mouse handlers of the seated
/// window, and reset the chord mode of a pane that the event took the focus
/// from.
///
/// An event the window's global column takes goes to its Global Panes, as
/// [`route_global_mouse`] decides. The pane ids the reset compares are read
/// under the one seat the event runs in.
fn route_seated_mouse(stoat: &mut Stoat, mouse: MouseEvent) -> UpdateEffect {
    if let Some(effect) = route_global_mouse(stoat, mouse) {
        return effect;
    }

    let workspace_before = stoat.active_workspace;
    let window_before = stoat.windows.focused;
    let focus_before = stoat.active_workspace().focus;
    let pane_before = stoat.active_workspace().panes.focus();
    let effect = mouse::handle_mouse(stoat, mouse);
    stoat.rest_left_pane(workspace_before, window_before, focus_before, pane_before);
    effect
}

/// Route `mouse` to the seated window's global column when the column takes
/// it, moving the process's focus on a press, or answer `None` for an event
/// the session takes.
///
/// A press goes by position, so one on the column gives the column the focus
/// and one anywhere else takes it back. A drag and a release go to whichever
/// of the two holds the focus, so a selection drag that leaves the column
/// stays with its pane. A wheel and a move go by position.
fn route_global_mouse(stoat: &mut Stoat, mouse: MouseEvent) -> Option<UpdateEffect> {
    // An open boxed modal owns the pointer over the whole window, the column
    // included, so a press while one is open leaves the focus where it is.
    if boxed_modal_surfaces(stoat).is_some() {
        return None;
    }

    let to_column = match mouse.kind {
        MouseEventKind::Down(_) => match over_global_column(stoat, &mouse) {
            true => stoat.enter_global_focus(),
            false => {
                stoat.leave_global_focus();
                false
            },
        },
        MouseEventKind::Drag(_) | MouseEventKind::Up(_) => stoat.global_focus,
        _ => over_global_column(stoat, &mouse),
    };
    if !to_column {
        return None;
    }

    // A Global Pane is hit-tested as the holder's seated layout, so the press,
    // the drag and the wheel reach it through the handlers a session pane has.
    let effect = stoat
        .in_global(|stoat| mouse::handle_mouse(stoat, mouse))
        .unwrap_or(UpdateEffect::Redraw);
    Some(run_global_deferred(stoat, effect))
}

/// Whether `mouse` lands on the seated window's global column, or on the
/// column's status rows under it.
fn over_global_column(stoat: &Stoat, mouse: &MouseEvent) -> bool {
    stoat.global_column_rect().is_some_and(|rect| {
        mouse.column >= rect.x && mouse.column < rect.right() && mouse.row >= rect.y
    })
}

/// Run `route` for a pointer event from `window` under that window's seat.
///
/// A press moves the focus to its window before this runs, outside any
/// [`Stoat::in_window`]. The pressed window is then the seated one, and its
/// event runs under that seat with nothing to restore.
fn in_pointer_window(
    stoat: &mut Stoat,
    window: WindowId,
    route: impl FnOnce(&mut Stoat) -> UpdateEffect,
) -> UpdateEffect {
    // The focused window is the seated one, and its event runs directly. A
    // press can run an action that moves the focus to another window, and
    // `in_window` would seat the window it recorded again afterwards, apart
    // from the focus.
    if stoat.windows.focused == window {
        return route(stoat);
    }
    stoat.in_window(window, route)
}

/// Move the process's focus to `window`, close the Value Menu open in the
/// window the focus leaves, and rest the pane the focus left.
///
/// Answers whether a menu closed, since the window it closed in owes a
/// repaint even where the event that moved the focus takes no action. A click
/// into another window reports that window's focus ahead of the press, and the
/// press then finds the focus moved, so the menu closes here and not in the
/// press's own path.
///
/// It is never called inside [`Stoat::in_window`], so the seated window is
/// the focused one when it returns.
fn move_window_focus(stoat: &mut Stoat, window: WindowId) -> bool {
    if stoat.windows.focused == window {
        return false;
    }
    let workspace = stoat.active_workspace;
    let from = stoat.windows.focused;
    let focus = stoat.active_workspace().focus;
    let pane = stoat.active_workspace().panes.focus();
    let menu_closed = action_handlers::table::dismiss_value_menu(stoat);

    stoat.focus_window(window);
    stoat.rest_left_pane(workspace, from, focus, pane);
    menu_closed
}

/// Route `lines` of precision wheel travel from `window` at cell `col`,
/// `row`, with `mods` as the modifier bitmask.
///
/// A window of the registry runs the same routing a notch takes, under its
/// own seat, so a binding, a modal, a popup, and a pane each answer the way
/// they do for a notch. Travel from a window the registry does not hold
/// changes nothing.
fn handle_window_wheel(
    stoat: &mut Stoat,
    window: u32,
    col: u16,
    row: u16,
    mods: u8,
    lines: f32,
) -> UpdateEffect {
    let id = WindowId(window);
    if stoat.windows.get(id).is_none() {
        return UpdateEffect::None;
    }

    let mouse = MouseEvent {
        kind: match lines >= 0.0 {
            true => MouseEventKind::ScrollDown,
            false => MouseEventKind::ScrollUp,
        },
        column: col,
        row,
        modifiers: ipc_modifiers(mods),
    };
    in_pointer_window(stoat, id, |stoat| {
        // An open boxed modal owns the wheel over the whole window, the column
        // included.
        if boxed_modal_surfaces(stoat).is_none() && over_global_column(stoat, &mouse) {
            let effect = stoat
                .in_global(|stoat| mouse::handle_mouse_scroll(stoat, mouse, lines))
                .unwrap_or(UpdateEffect::Redraw);
            return run_global_deferred(stoat, effect);
        }
        mouse::handle_mouse_scroll(stoat, mouse, lines)
    })
}

/// Run what the keymap binds to a platform-modifier digit chord.
///
/// The keymap decides what a chord does, so the help and the key hints
/// list a chord as they list any other key. The chord resolves as super
/// plus the digit, which a `Cmd` binding names. The terminal forwards a
/// chord whatever is on screen, so the binding's guard is what scopes it,
/// and a digit no binding claims changes nothing.
///
/// Shared by both deliveries. The window socket carries a chord as its own
/// event, while an in-band claim spells it as super plus the digit down the
/// pty. Both reach the lookup here, so the two do not drift apart.
fn handle_chord(stoat: &mut Stoat, ch: char) -> UpdateEffect {
    let key = KeyEvent::new(KeyCode::Char(ch), KeyModifiers::SUPER);
    let Some((actions, captured_digit)) = stoat
        .keymap_lookup(&key, &mut KeymapLookup::default())
        .clone()
    else {
        return UpdateEffect::None;
    };
    stoat.run_bound_actions(&actions, captured_digit, false)
}

/// Apply `delta` zoom steps to whatever the user is looking at.
///
/// An open modal owns the combo. One with a zoom of its own grows or
/// shrinks, and one sized entirely by its content swallows the step, since
/// resizing a pane hidden behind it would be a change the user cannot see.
///
/// With no modal open, a diff surface takes the step as contrast rather
/// than size. There is no pane in front of the reader to resize, and how
/// far unchanged code recedes is the one dial those screens have. The
/// commits screen paints its overlay over the pane grid, so a resize there
/// moves a pane the reader never sees. Every other screen and a plain pane
/// resize the focused pane against its split.
///
/// The diff branch subtracts the step where the others add it, because what
/// the reader is zooming there is the changed code. Deepening the recede
/// shows less of the unchanged context around it, so the shrink key raises
/// the level and the grow key lowers it.
///
/// Modal levels are per modal kind and outlive the modal, so reopening one
/// brings back the size the user last chose for it. A level is clamped to
/// [`Stoat::modal_zoom_range`] rather than the wider ledger range, so a press
/// the box cannot act on is never remembered and the next press the other
/// way moves the modal immediately. Clamping the stored level before the
/// delta also brings an entry left over from a larger terminal back into
/// range on its first press.
fn handle_zoom_step(stoat: &mut Stoat, delta: i32) -> UpdateEffect {
    if let Some(kind) = keymap_state::zoom_target_kind(stoat) {
        let (lo, hi) =
            mouse::modal_zoom_range(stoat, kind).unwrap_or((MODAL_ZOOM_MIN, MODAL_ZOOM_MAX));
        let level = stoat.modal_zoom.entry(kind).or_insert(0);
        let stepped = i32::from((*level).clamp(lo, hi)).saturating_add(delta);
        *level = stepped.clamp(lo.into(), hi.into()) as i8;
        return UpdateEffect::Redraw;
    }
    if keymap_state::zoom_context_modal(stoat) {
        return UpdateEffect::None;
    }

    if stoat.on_a_diff_surface() {
        let stepped = i32::from(stoat.diff_soften).saturating_sub(delta);
        stoat.diff_soften = stepped.clamp(
            crate::app::DIFF_SOFTEN_MIN.into(),
            crate::app::DIFF_SOFTEN_MAX.into(),
        ) as i8;
        return UpdateEffect::Redraw;
    }

    stoat
        .active_workspace_mut()
        .panes
        .resize_focused_pane(delta);
    UpdateEffect::Redraw
}

/// Run whatever the keymap binds to a press of the back or forward side
/// button, returning [`None`] when `kind` names any other button.
///
/// The keymap resolves first and the jumplist is what an unbound button
/// falls back to, so a mode that binds the button speaks for it. That is
/// what lets a pinned `space_goto` walk hunks on these buttons, back as
/// its n arm and forward as its p arm. Bound actions run with
/// `dismisses_pinned` false, as a wheel binding does, so the press repeats
/// under a pin instead of releasing it.
///
/// An unbound button rests while a modal is open, because the jumplist
/// belongs to the pane behind it.
///
/// These buttons reach stoat only over the window socket, since no in-band
/// terminal encoding carries them. A press acts on whatever pane holds the
/// focus under the seat of the window it came from.
///
/// Handling every gesture of both buttons here is what keeps them away from
/// [`mouse_event_kind`], which has no crossterm button to map them onto.
fn handle_side_buttons(stoat: &mut Stoat, kind: MouseKind, mods: u8) -> Option<UpdateEffect> {
    let button = match kind {
        MouseKind::Press(IpcMouseButton::Back) => SideButton::Back,
        MouseKind::Press(IpcMouseButton::Forward) => SideButton::Forward,
        MouseKind::Release(IpcMouseButton::Back | IpcMouseButton::Forward)
        | MouseKind::Drag(IpcMouseButton::Back | IpcMouseButton::Forward) => {
            return Some(UpdateEffect::None);
        },
        _ => return None,
    };

    let bound = {
        let state = StoatKeymapState::from_stoat(stoat);
        stoat
            .keymap
            .lookup_side_button(&state, button, ipc_modifiers(mods))
    };
    if let Some(actions) = bound {
        return Some(stoat.run_bound_actions(&actions, None, false));
    }
    if modal_predicate(stoat).is_some() {
        return Some(UpdateEffect::None);
    }

    Some(match button {
        SideButton::Back => action_handlers::jump::jump_backward(stoat),
        SideButton::Forward => action_handlers::jump::jump_forward(stoat),
    })
}

/// Install every finished workspace restore, in the order they ended, and open
/// what the command line asked for on top of the start's.
///
/// Drains [`Stoat::pending_workspace_restores`], a no-op when nothing finished.
/// [`Stoat::start_open`] opens whatever became of its restore, so a session that
/// cannot be read costs no file of the command line.
fn install_pending_workspace_restores(stoat: &mut Stoat) {
    let landed = std::mem::take(
        &mut *stoat
            .pending_workspace_restores
            .lock()
            .expect("pending workspace restores mutex"),
    );
    for pending in landed {
        let workspace = pending.workspace;
        install_workspace_restore(stoat, pending);
        if let Some((_, open)) = stoat
            .start_open
            .take_if(|(restored, _)| *restored == workspace)
        {
            stoat.in_workspace(workspace, open);
        }
    }
}

/// Install the workspace restore `pending`, or drop it.
///
/// The "restoring session" badge clears and [`Workspace::restoring`] ends
/// regardless of outcome. A read or parse error logs and leaves the fresh
/// workspace in place. A target the user edited while the restore ran, no
/// longer [`Workspace::is_fresh`], is left untouched so live state is never
/// clobbered. Otherwise the buffers and panes install, and a restored layout
/// for a window that is not open merges into the main layout. While the
/// start's reopen of the remembered windows waits, that layout stays parked
/// for the reopen to merge or show. When the target
/// is still active, the restored files open with their language servers, and
/// terminals and commits lists respawn. A target the reader switched away
/// from waits for [`start_background_restore`] instead.
///
/// A session brings its root along. A `:cd` that the reader typed while the
/// restore ran gives way to it, and the code index starts over.
///
/// A restored dock focus returns to the split layout when its dock is gone or
/// stands in a window other than the one that holds the focus. A background
/// target is seated on its main layout whichever window holds the focus, so
/// its dock focus waits for the switch to it, which makes the same check.
///
/// A restore that does not install leaves the session file alone, because the
/// workspace goes on under a uid of its own.
///
/// A session that another process has open installs as a copy, under the uid
/// that the workspace waited with. With one uid in both processes, each would
/// overwrite the other's session file and take the socket that the other's
/// shells and agents call back over.
fn install_workspace_restore(stoat: &mut Stoat, pending: PendingWorkspaceRestore) {
    let PendingWorkspaceRestore {
        workspace,
        path,
        outcome,
    } = pending;

    if let Some(ws) = stoat.workspaces.get_mut(workspace) {
        ws.restoring = None;
        ws.badges
            .remove_by_source(crate::badge::BadgeSource::SessionRestore);
    }

    let (buffers, mut state) = match outcome {
        Ok(parts) => parts,
        Err(err) => {
            tracing::warn!(
                ?path,
                ?err,
                "failed to restore workspace state; starting fresh"
            );
            return;
        },
    };

    let Some(waited_as) = stoat
        .workspaces
        .get(workspace)
        .filter(|ws| ws.is_fresh())
        .map(|ws| ws.uid)
    else {
        tracing::warn!(
            ?path,
            "workspace changed before session restore landed; dropping restore"
        );
        return;
    };

    let copied = stoat.session_is_open_elsewhere(state.uid);
    if copied {
        state.make_copy(waited_as, state.parent.unwrap_or(state.uid));
    }

    let registry = stoat.language_registry.clone();
    let executor = stoat.executor.clone();
    let redraw_notify = stoat.redraw_notify.clone();
    let mut root_moved = false;
    if let Some(ws) = stoat.workspaces.get_mut(workspace) {
        root_moved = ws.git_root != state.git_root;
        ws.install_restored(buffers, state, &executor);
        ws.assign_languages_from_paths(&registry);
        if root_moved {
            ws.reset_index(&executor, &redraw_notify);
        }

        tracing::info!(
            target: "stoat::session",
            session = ?path,
            buffers = ws.buffers.len(),
            open = ?ws.buffers.open_paths(),
            "session restored"
        );

        let uid = ws.uid;
        let told = copied.then(|| {
            let name = ws.display_name();
            format!("copied session {name}, open in another stoat")
        });
        if let Err(err) = stoat.move_term_session(waited_as, uid) {
            tracing::warn!(target: "stoat::session", %uid, %err, "session socket bind failed");
        }
        if let Some(told) = told {
            // The direnv report of a start replaces every message but an alert.
            stoat.set_status(told);
        }
    }
    // A window remembered from the last run may be about to open, and the
    // start's reopen merges whatever stays unopened once it has run.
    if stoat.window_layouts_settled() {
        stoat.merge_unopened_window_layouts(workspace);
    }
    stoat.log_session_snapshot("restore");
    if stoat.active_workspace != workspace {
        if let Some(ws) = stoat.workspaces.get_mut(workspace) {
            ws.restored_in_background = true;
        }
        return;
    }
    if root_moved {
        stoat.start_index_build();
    }
    stoat.active_workspace_mut().fit_dock_focus_to_seat();
    crate::lsp::drain::reopen_buffers(stoat, None);
    action_handlers::respawn_terminal_panes(stoat);
    action_handlers::respawn_commits_panes(stoat);
    action_handlers::diff_changes::respawn_diff_changes_panes(stoat);
    if stoat.active_workspace().remote.is_some() {
        stoat.remote_pending = true;
        ssh_session::reconnect_when_ready(stoat);
    }
}

/// Start the restored terminal panes and commits panes of the active
/// workspace when its restore installed while another workspace was active.
///
/// A terminal shell and a commits list read the active workspace's root,
/// and the shell its environment, so this waits for the switch. Running
/// from [`Stoat::drive_background`] serves every path that makes the
/// workspace active. The restored buffers need nothing here, because the
/// switch itself opens them on the language servers.
///
/// The remote reconnect needs no deferral, because every workspace switch
/// reconnects a remote workspace.
fn start_background_restore(stoat: &mut Stoat) {
    if !std::mem::take(&mut stoat.active_workspace_mut().restored_in_background) {
        return;
    }
    action_handlers::respawn_terminal_panes(stoat);
    action_handlers::respawn_commits_panes(stoat);
    action_handlers::diff_changes::respawn_diff_changes_panes(stoat);
}

/// Start a shell for every restored Global Pane that shows a terminal, as
/// [`start_background_restore`] does for a session's panes.
fn respawn_global_terminals(stoat: &mut Stoat) {
    if !std::mem::take(&mut stoat.global_respawn_pending) {
        return;
    }
    let Some(holder) = stoat.global_holder else {
        return;
    };
    stoat.in_workspace(holder, action_handlers::respawn_terminal_panes);
}

/// Encode `key` the way xterm does and send it to the PTY of `agent_id`.
///
/// Every key that reaches here is sent, Escape included. A key with no
/// encoding is swallowed. A key that a pane-scoped binding takes never
/// reaches here. See [`Stoat::passthrough_binding`].
///
/// The cursor keys follow the child's own application cursor mode, and every
/// key the kitty keyboard flags the child pushed, both read from its screen,
/// the way a paste follows its bracketed-paste mode.
///
/// The view returns to the live screen first, so the key lands in sight.
fn route_key_to_term(stoat: &mut Stoat, agent_id: TermId, key: KeyEvent) -> UpdateEffect {
    mouse::clear_term_selection(stoat, agent_id);
    let effect = stoat.show_term_live_screen(agent_id);
    let Some((app_cursor, keyboard)) = stoat
        .active_workspace()
        .terms
        .get(agent_id)
        .map(|session| (session.term.app_cursor(), session.term.keyboard_modes()))
    else {
        return effect;
    };

    if let Some(bytes) = term_keys::encode(&key, app_cursor, keyboard) {
        stoat.write_to_term(agent_id, &bytes);
    }
    effect
}

/// Encode a paste of `text` and send it to the terminal's PTY.
///
/// Returns [`UpdateEffect::Redraw`] only when the view comes back from
/// history. Nothing else on screen changes until the child echoes the text
/// back, and that read is what asks for the repaint.
fn route_paste_to_term(stoat: &mut Stoat, term_id: TermId, text: &str) -> UpdateEffect {
    mouse::clear_term_selection(stoat, term_id);
    let effect = stoat.show_term_live_screen(term_id);
    let bracketed = stoat
        .active_workspace()
        .terms
        .get(term_id)
        .is_some_and(|session| session.term.bracketed_paste());

    stoat.write_to_term(term_id, &encode_paste_to_pty(text, bracketed));
    effect
}

/// Insert a bracketed paste's text wherever typing would land, as one edit.
///
/// The characters arrive as text and never as keys, so a paste in normal
/// mode inserts rather than running what it spells. It also leaves the mode
/// alone, which is what bracketed paste means: the reader asked for these
/// characters in the buffer, not for a mode change.
///
/// One [`Stoat::editor_insert`] covers the pane's buffer and every modal's
/// input alike, since [`Stoat::focused_editor_ids`] already resolves to
/// whichever of them typing would reach.
///
/// Line endings are normalized because a terminal forwards whatever the
/// clipboard held, and a buffer holds LF.
///
/// Into a modal's input they then collapse to spaces, since those are drawn
/// as a single row and a break would leave the cursor on a row that is
/// never painted. Every character still arrives, which is what a reader
/// pasting a wrapped path or a wrapped query wants.
fn handle_paste(stoat: &mut Stoat, text: &str) -> UpdateEffect {
    if text.is_empty() {
        return UpdateEffect::None;
    }

    // Asked before the editor resolve, which answers `None` for a focused
    // terminal and would drop the paste. Keystrokes in the same focus state
    // route through this, and paste has no reason to differ. Its overlay
    // precedence is also what keeps a modal's paste in the modal.
    if let Some(term_id) = stoat.term_input_target() {
        return route_paste_to_term(stoat, term_id, text);
    }

    let Some((editor_id, buffer_id)) = stoat.focused_editor_ids() else {
        return UpdateEffect::None;
    };

    let mut normalized = match text.contains('\r') {
        true => text.replace("\r\n", "\n").replace('\r', "\n"),
        false => text.to_owned(),
    };
    if stoat.active_modal_input().is_some() {
        normalized = normalized.replace('\n', " ");
    }

    let opened = stoat.begin_paste_undo_group();
    stoat.editor_insert(editor_id, buffer_id, &normalized);
    if opened {
        stoat.seal_focused_undo_group();
    }
    UpdateEffect::Redraw
}

fn handle_insert_key(stoat: &mut Stoat, key: KeyEvent) -> Option<UpdateEffect> {
    let (editor_id, buffer_id) = stoat.focused_editor_ids()?;

    if stoat.pending_insert_register {
        stoat.pending_insert_register = false;
        if let KeyCode::Char(ch) = key.code
            && let Some(fragments) = action_handlers::yank::read_register_fragments(
                stoat,
                action_handlers::yank::register_for_char(ch),
            )
        {
            stoat.editor_insert_register(editor_id, buffer_id, &fragments);
        }
        return Some(UpdateEffect::Redraw);
    }

    if stoat.pending_completion.is_some()
        && let Some(effect) = handle_completion_key(stoat, &key)
    {
        return Some(effect);
    }

    match key.code {
        KeyCode::Char('w') if key.modifiers == KeyModifiers::CONTROL => {
            stoat.editor_delete_word_backward(editor_id, buffer_id);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
            stoat.editor_kill_to_line_start(editor_id, buffer_id);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Char('k') if key.modifiers == KeyModifiers::CONTROL => {
            stoat.editor_kill_to_line_end(editor_id, buffer_id);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Char('d') if key.modifiers == KeyModifiers::ALT => {
            stoat.editor_delete_word_forward(editor_id, buffer_id);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Char('h') if key.modifiers == KeyModifiers::CONTROL => {
            stoat.editor_backspace(editor_id, buffer_id);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Char('d') if key.modifiers == KeyModifiers::CONTROL => {
            stoat.editor_delete(editor_id, buffer_id);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Char('j') if key.modifiers == KeyModifiers::CONTROL => {
            stoat.editor_insert_newline(editor_id, buffer_id);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Char(ch) if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT => {
            stoat.editor_insert_char(editor_id, buffer_id, ch);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Backspace if key.modifiers == KeyModifiers::ALT => {
            stoat.editor_delete_word_backward(editor_id, buffer_id);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Backspace => {
            stoat.editor_backspace(editor_id, buffer_id);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Delete if key.modifiers == KeyModifiers::ALT => {
            stoat.editor_delete_word_forward(editor_id, buffer_id);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Delete => {
            stoat.editor_delete(editor_id, buffer_id);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Enter
            if key.modifiers.contains(KeyModifiers::SHIFT)
                || key.modifiers.contains(KeyModifiers::ALT) =>
        {
            stoat.editor_insert(editor_id, buffer_id, "\n");
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Enter if key.modifiers.is_empty() => {
            stoat.editor_insert_newline(editor_id, buffer_id);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Left => {
            action_handlers::dispatch(stoat, &stoat_action::MoveLeft);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Right => {
            action_handlers::dispatch(stoat, &stoat_action::MoveRight);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Up => {
            action_handlers::dispatch(stoat, &stoat_action::MoveUp);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Down => {
            action_handlers::dispatch(stoat, &stoat_action::MoveDown);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::Home => {
            action_handlers::dispatch(stoat, &stoat_action::GotoLineStart);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::End => {
            // Not the GotoLineEnd action, which lands on the last character
            // for a block cursor to sit on. A caret about to type belongs
            // past it.
            action_handlers::movement::goto_line_end_newline(stoat, false);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::PageUp => {
            action_handlers::dispatch(stoat, &stoat_action::PageUp);
            Some(UpdateEffect::Redraw)
        },
        KeyCode::PageDown => {
            action_handlers::dispatch(stoat, &stoat_action::PageDown);
            Some(UpdateEffect::Redraw)
        },
        _ => None,
    }
}

/// Handles a key while the completion popup is open.
///
/// The keys follow the Helix completion menu. Tab, Down, and Ctrl-n select
/// the next row, and Shift-Tab, Up, and Ctrl-p select the row before.
/// PageDown and Ctrl-d move the selection half a page forward, and PageUp
/// and Ctrl-u move it half a page back. All of them wrap at the ends of
/// the list, as the menu does. Enter accepts the selected row, because the
/// menu accepts on Enter. With no row selected the menu ignores Enter, so
/// Enter types its newline.
///
/// Each selection key also writes the selected row into the buffer as a
/// preview, as the menu does, through [`crate::completion::preview::show`].
///
/// Every other key accepts the selected row first and returns `None`, so
/// the key then goes on to the insert arms and the keymap over the
/// accepted text. Helix replays Enter into the menu for each key the menu
/// ignores, Escape among them, so typing on after a Tab keeps the chosen
/// row. With no row selected the key only does its own work. A bare
/// modifier press accepts nothing, because it is not input.
///
/// A selection key or Enter first lands a narrow that is still on the
/// pool. The landing narrow then does not clear the row that a selection
/// key selects, and Enter reads the selection that the typed keys before
/// it left. If the narrow leaves no rows, the popup closes and the key
/// does its normal work.
fn handle_completion_key(stoat: &mut Stoat, key: &KeyEvent) -> Option<UpdateEffect> {
    let step: fn(&mut crate::completion::CompletionPopup) = match (key.code, key.modifiers) {
        (KeyCode::Tab | KeyCode::Down, KeyModifiers::NONE)
        | (KeyCode::Char('n'), KeyModifiers::CONTROL) => |popup| popup.select_next(1),
        (KeyCode::BackTab, _)
        | (KeyCode::Up, KeyModifiers::NONE)
        | (KeyCode::Char('p'), KeyModifiers::CONTROL) => |popup| popup.select_prev(1),
        (KeyCode::PageDown, KeyModifiers::NONE) | (KeyCode::Char('d'), KeyModifiers::CONTROL) => {
            |popup| popup.select_next(crate::render::completion::half_page(popup))
        },
        (KeyCode::PageUp, KeyModifiers::NONE) | (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
            |popup| popup.select_prev(crate::render::completion::half_page(popup))
        },
        (KeyCode::Enter, KeyModifiers::NONE) => {
            crate::completion::request::settle_pending_narrow(stoat);
            let selected = stoat
                .pending_completion
                .as_ref()
                .and_then(|popup| popup.selected())
                .is_some();
            return selected.then(|| crate::completion::accept::execute(stoat));
        },
        (KeyCode::Modifier(_), _) => return None,
        _ => {
            if stoat
                .pending_completion
                .as_ref()
                .is_some_and(|popup| popup.selected_idx.is_some())
            {
                crate::completion::accept::execute(stoat);
            }
            return None;
        },
    };

    crate::completion::request::settle_pending_narrow(stoat);
    step(stoat.pending_completion.as_mut()?);
    crate::completion::resolve::arm_completion_resolve(stoat);
    crate::completion::preview::show(stoat);
    Some(UpdateEffect::Redraw)
}

/// Close the active workspace's modals, save it, and switch to `ws_id`, for
/// an agent request that opens files there.
///
/// A modal input owns an editor and a buffer under keys of the workspace it
/// opened in, and those keys repeat across workspaces. Left open over
/// another workspace, the modal types into the editor there under the same
/// key, and its close disposes that editor. Hover state and a drag in
/// progress belong to the workspace left, so they go too.
///
/// A request for the active workspace changes nothing.
fn enter_agent_workspace(stoat: &mut Stoat, ws_id: WorkspaceId) {
    if ws_id == stoat.active_workspace {
        return;
    }

    while active_modal(stoat).is_some() {
        action_handlers::close_topmost_modal(stoat);
    }
    stoat.pending_hover = None;
    stoat.pending_hover_request.clear();
    stoat.editor_drag = None;
    stoat.terminal_drag = None;

    stoat.save_workspace(stoat.active_workspace);
    action_handlers::workspace::switch_active_workspace(stoat, ws_id);
}

/// Bring the popups over the text in line with the cursor, and ask the language
/// servers about the place it stands on.
///
/// The end of an event calls this. A request from outside and a pass of the
/// background work can put another text under the cursor between two events, so
/// they call it too.
fn follow_cursor(stoat: &mut Stoat) {
    crate::completion::request::trigger(stoat);
    crate::lsp::signature_help::signature_help_trigger(stoat);
    crate::lsp::document_highlight::document_highlight_trigger(stoat);
    action_handlers::blame::sync_card(stoat);
}

/// Apply a run or terminal notification to the active workspace.
///
/// [`Stoat::handle_pty_notification`] calls this inside [`Stoat::in_workspace`],
/// so the active workspace is the one that owns the session.
///
/// Only an owner on screen marks the frame dirty, asks for a redraw, or
/// leaves insert mode after its terminal pane closes. An owner in the
/// background keeps its state current, and a switch to it repaints.
///
/// A step of a config command's Cmd that exits 0 with a step after it
/// starts the steps after it, as [`action_handlers::run::run_steps`] runs
/// them. Any other exit ends the Cmd.
fn handle_session_notification(
    stoat: &mut Stoat,
    notif: PtyNotification,
    on_screen: bool,
) -> UpdateEffect {
    let clipboard_host = stoat.clipboard_host.clone();
    let env_host = stoat.env_host.clone();
    let executor = stoat.executor.clone();
    let palette_cmd = stoat.run_block_cmd();
    let ws = stoat.active_workspace_mut();
    match notif {
        PtyNotification::CmdOutput {
            cmd: id, run, data, ..
        } => {
            let Workspace { runs, cmds, .. } = ws;
            // Output of an earlier run of the Cmd never lands in a later
            // run's grid.
            let Some(cmd) = cmds.get_mut(id).filter(|cmd| cmd.run_count == run) else {
                return UpdateEffect::None;
            };
            cmd.feed(&data);
            for text in cmd.grid.clipboard_writes.drain(..) {
                crate::host::clipboard_copy(
                    clipboard_host.as_ref(),
                    env_host.as_ref(),
                    ClipboardKind::System,
                    &text,
                );
            }
            if cmd.grid.alt_screen_detected {
                cmd.grid.alt_screen_detected = false;
                action_handlers::run::hand_off(stoat, id);
                return if on_screen {
                    UpdateEffect::Redraw
                } else {
                    UpdateEffect::None
                };
            }
            let in_jobs = cmd.in_jobs;
            if palette_cmd == Some(id) {
                if on_screen {
                    stoat.pty_dirty = true;
                }
                return UpdateEffect::None;
            }
            let Some((run_id, run_state)) =
                runs.iter_mut().find(|(_, run)| run.blocks.contains(&id))
            else {
                if on_screen && in_jobs {
                    stoat.pty_dirty = true;
                }
                return UpdateEffect::None;
            };
            run_state.trim_blocks(cmds);
            // The Cmd still feeds while hidden, but a hidden one drives no
            // repaint. Revealing it repaints on the toggle's own dispatch.
            // A Job repaints even when no visible pane shows its stack,
            // because the Job Tray carries it.
            if on_screen && (in_jobs || Stoat::run_visible(ws, run_id)) {
                stoat.pty_dirty = true;
            }
            UpdateEffect::None
        },
        PtyNotification::CmdExited {
            cmd: id,
            run,
            exit_status,
            ..
        } => {
            let now = executor.now();
            let Some(cmd) = ws.cmds.get_mut(id).filter(|cmd| cmd.run_count == run) else {
                return UpdateEffect::None;
            };
            if !cmd.finished && exit_status == Some(0) && cmd.step + 1 < cmd.steps.len() {
                cmd.exit_status = exit_status;
                cmd.process = None;
                cmd.step += 1;
                let effect = action_handlers::run::run_steps(stoat, id, on_screen);
                return match on_screen {
                    true => effect.merge(UpdateEffect::Redraw),
                    false => effect,
                };
            }
            if !cmd.finished {
                cmd.finished = true;
                cmd.exit_status = exit_status;
                cmd.ended = Some(now);
                cmd.process = None;
                let runtime_ms = cmd
                    .started
                    .map(|started| now.saturating_duration_since(started).as_millis());
                tracing::info!(
                    target: "stoat::run",
                    command = %cmd.command,
                    exit = ?exit_status,
                    ?runtime_ms,
                    "run finished"
                );
            }
            if on_screen {
                UpdateEffect::Redraw
            } else {
                UpdateEffect::None
            }
        },
        PtyNotification::TermOutput { agent_id, data, .. } => {
            // Computed before the feed so the later stoat.write_to_term does
            // not collide with a borrow of ws. A hidden term still feeds but
            // drives no repaint until a surface reveals it.
            let visible = Stoat::term_visible(ws, agent_id);
            let Some(agent) = ws.terms.get_mut(agent_id) else {
                return UpdateEffect::None;
            };
            let replies = agent.term.feed(&data);
            let clipboard_writes = agent.term.take_clipboard_writes();
            let retitled = agent.term.take_retitled();
            if !replies.is_empty() {
                stoat.write_to_term(agent_id, &replies);
            }
            for text in clipboard_writes {
                crate::host::clipboard_copy(
                    clipboard_host.as_ref(),
                    env_host.as_ref(),
                    ClipboardKind::System,
                    &text,
                );
            }
            if on_screen && (visible || retitled) {
                stoat.pty_dirty = true;
            }
            UpdateEffect::None
        },
        PtyNotification::TermExited { term_id, .. } => {
            tracing::info!(target: "stoat::terminal", ?term_id, "terminal exited");
            if action_handlers::run::retire_handoff(stoat, term_id) {
                return if on_screen {
                    UpdateEffect::Redraw
                } else {
                    UpdateEffect::None
                };
            }
            let ws = stoat.active_workspace_mut();
            let pane_ids = ws
                .panes
                .shown_pane_ids()
                .into_iter()
                .filter(|&id| matches!(ws.panes.pane(id).view, View::Terminal(t) if t == term_id))
                .collect::<Vec<_>>();
            let dock_ids = ws
                .docks
                .iter()
                .filter_map(|(id, dock)| {
                    matches!(dock.view, View::Terminal(t) if t == term_id).then_some(id)
                })
                .collect::<Vec<_>>();
            // A pane in a parked tab or a parked window layout shows the
            // session too, and it paints blank and swallows every key once
            // its tab or window comes back unless it retires with the rest.
            let mut parked = Vec::new();
            for (tab, slot) in ws.tabs.iter().enumerate() {
                let Some(tree) = &slot.parked else {
                    continue;
                };
                for id in tree.shown_pane_ids() {
                    if matches!(tree.pane(id).view, View::Terminal(t) if t == term_id) {
                        parked.push((tab, id));
                    }
                }
            }
            let mut windowed = Vec::new();
            for (window, tree) in &ws.window_layouts {
                for id in tree.shown_pane_ids() {
                    if matches!(tree.pane(id).view, View::Terminal(t) if t == term_id) {
                        windowed.push((window.clone(), id));
                    }
                }
            }

            // With nothing showing the session as a terminal, what happens
            // next turns on whether an agent view holds it, in any tab. An
            // agent shares the reader and keeps its last frame after the
            // shell dies, so its session has to outlive the exit, and its
            // badge shows the exit. A session no view holds at all is a
            // terminal hidden behind a buffer, which retires like any other.
            // Its records go with it, since the Terminal action has nothing
            // to return to once the shell is gone.
            if pane_ids.is_empty()
                && dock_ids.is_empty()
                && parked.is_empty()
                && windowed.is_empty()
            {
                let agent_displayed = ws.pane_trees().any(|tree| {
                    tree.shown_panes()
                        .any(|(_, pane)| matches!(pane.view, View::Agent(t) if t == term_id))
                }) || ws
                    .docks
                    .iter()
                    .any(|(_, dock)| matches!(dock.view, View::Agent(t) if t == term_id));
                if agent_displayed {
                    if let Some(session) = ws.terms.get_mut(term_id) {
                        session.exited = true;
                    }
                    if let Some(agent) = &mut ws.agent {
                        agent.mark_exited();
                    }
                    return if on_screen {
                        UpdateEffect::Redraw
                    } else {
                        UpdateEffect::None
                    };
                }

                ws.terms.remove(term_id);
                for tree in ws.pane_trees_mut() {
                    for id in tree.shown_pane_ids() {
                        let names_exited = matches!(
                            tree.pane(id).prev_view,
                            Some(View::Terminal(t) | View::Agent(t)) if t == term_id,
                        );
                        if names_exited {
                            tree.pane_mut(id).prev_view = None;
                        }
                    }
                }
                // Nothing on screen showed it, so nothing on screen changed.
                return UpdateEffect::None;
            }

            // Keys reach a terminal only when a split pane holds focus and no
            // prompt is open over it (see `term_input_target`), so neither a
            // focused dock nor a prompt's input takes the reset. Recorded
            // before the loop closes or restores the pane, which reassigns
            // focus.
            let editor_takes_keys = stoat.focused_editor_ids().is_some();
            let ws = stoat.active_workspace_mut();
            let exited_held_focus = !editor_takes_keys
                && matches!(ws.focus, FocusTarget::SplitPane)
                && pane_ids.contains(&ws.panes.focus());

            ws.terms.remove(term_id);
            for dock_id in dock_ids {
                if let Some(dock) = ws.docks.get_mut(dock_id) {
                    dock.view = View::Label("terminal exited".into());
                }
            }
            for (tab, pane) in parked {
                action_handlers::retire_parked_pane(ws, &executor, tab, pane);
            }
            for (window, pane) in windowed {
                action_handlers::retire_window_layout_pane(ws, &executor, &window, pane);
            }

            for pane_id in pane_ids {
                action_handlers::retire_pane(stoat, pane_id);
            }

            if !on_screen {
                return UpdateEffect::None;
            }
            if exited_held_focus && stoat.focused_mode() == "insert" {
                stoat.transition_mode("normal".to_string());
            }
            UpdateEffect::Redraw
        },
        // The ssh session belongs to no workspace, so the caller handles it.
        PtyNotification::SshOutput { .. } | PtyNotification::SshExited { .. } => UpdateEffect::None,
    }
}

/// Takes the buffer of the first blank job that has landed.
///
/// A job that ended without a buffer leaves the queue too. The jobs run on
/// separate pool threads, and a later job sometimes lands before an earlier
/// one.
fn take_blanked(
    jobs: &mut std::collections::VecDeque<oneshot::Receiver<BlankedBuffer>>,
) -> Option<BlankedBuffer> {
    let mut landed = None;
    jobs.retain_mut(|job| {
        if landed.is_some() {
            return true;
        }
        match job.try_recv() {
            Ok(blanked) => {
                landed = Some(blanked);
                false
            },
            Err(TryRecvError::Closed) => false,
            Err(TryRecvError::Empty) => true,
        }
    });
    landed
}

/// The byte sequence a VT terminal sends for a paste of `text`.
///
/// `bracketed` is the child's own DECSET 2004 state, read from
/// [`TermScreen::bracketed_paste`]. Under it the payload is wrapped in the
/// guard markers, with every embedded end guard stripped so pasted bytes never
/// close the bracket early and have the rest run as typed input. The strip
/// repeats until no end guard remains, because the bytes on the two sides of a
/// removed guard sometimes join into another.
///
/// Without bracketed paste, newlines become carriage returns, which is what
/// the Enter key sends, so a pasted multi-line command submits each line as
/// typing it does.
fn encode_paste_to_pty(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        // Each pass makes the text shorter, so the loop ends.
        let mut guarded = text.replace("\x1b[201~", "");
        while guarded.contains("\x1b[201~") {
            guarded = guarded.replace("\x1b[201~", "");
        }
        format!("\x1b[200~{guarded}\x1b[201~").into_bytes()
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

/// Crossterm modifiers from a window-IPC modifier bitmask.
///
/// The socket packs shift at `0x1`, control at `0x2`, alt at `0x4`, and super
/// at `0x8`, which is this project's own layout rather than the terminal's, so
/// the mapping back belongs on this side of the wire.
fn ipc_modifiers(mods: u8) -> KeyModifiers {
    let mut out = KeyModifiers::empty();
    for (bit, modifier) in [
        (0x1, KeyModifiers::SHIFT),
        (0x2, KeyModifiers::CONTROL),
        (0x4, KeyModifiers::ALT),
        (0x8, KeyModifiers::SUPER),
    ] {
        if mods & bit != 0 {
            out |= modifier;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "perf")]
    use super::EventLoop;
    use super::{encode_paste_to_pty, take_blanked};
    use crate::render::BlankedBuffer;
    #[cfg(feature = "perf")]
    use crate::test_harness::TestHarness;
    #[cfg(feature = "perf")]
    use crossterm::event::Event;
    use ratatui::{
        buffer::{Buffer, Cell},
        layout::Rect,
    };
    use tokio::sync::oneshot;
    #[cfg(feature = "perf")]
    use tokio::sync::watch;

    #[test]
    fn a_landed_blank_job_behind_a_running_one_is_taken() {
        let (_running, pending) = oneshot::channel();
        let (ended, closed) = oneshot::channel();
        drop(ended);
        let (done, landed) = oneshot::channel();
        let _ = done.send(BlankedBuffer {
            buffer: Buffer::empty(Rect::new(0, 0, 3, 1)),
            blank: Cell::EMPTY,
            holds: Vec::new(),
        });
        let mut jobs = std::collections::VecDeque::from([pending, closed, landed]);

        let taken = take_blanked(&mut jobs).map(|blanked| blanked.buffer.area.width);

        assert_eq!(
            (taken, jobs.len()),
            (Some(3), 1),
            "the landed buffer, with only the running job left",
        );
    }

    #[test]
    fn encode_paste_to_pty_normalizes_newlines_when_unbracketed() {
        assert_eq!(encode_paste_to_pty("a\r\nb\nc", false), b"a\rb\rc".to_vec());
    }

    #[test]
    fn encode_paste_to_pty_strips_a_nested_end_guard() {
        assert_eq!(
            encode_paste_to_pty("a\x1b[20\x1b[201~1~b", true),
            b"\x1b[200~ab\x1b[201~".to_vec(),
            "the guard that the first strip joins together goes too"
        );
    }

    #[cfg(feature = "perf")]
    #[test]
    fn input_driven_frame_carries_an_input_timestamp() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let mut h = TestHarness::default();
            h.stoat.persistence_disabled = true;

            let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
            let (render_tx, render_rx) = watch::channel(None);
            // Queue one input event and drop the sender. The loop drains the
            // event (publishing its frame), then breaks on the closed channel
            // before any background redraw can supersede it in the watch.
            event_tx.send(Event::Resize(80, 24)).expect("send");
            drop(event_tx);

            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                h.stoat.run(event_rx, render_tx),
            )
            .await
            .expect("run should quit")
            .expect("run ok");

            let frame = render_rx.borrow();
            let frame = frame.as_ref().expect("a frame was published");
            assert!(
                frame.input_time.is_some(),
                "an events.recv()-driven frame carries the input timestamp"
            );
        });
    }

    #[cfg(feature = "perf")]
    #[test]
    fn notify_driven_frame_has_no_input_timestamp() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let mut h = TestHarness::default();
            h.stoat.persistence_disabled = true;
            // Give the frame a real size without routing through the event
            // channel, so no input timestamp is captured.
            h.stoat.update(Event::Resize(80, 24));
            let shutdown = h.stoat.shutdown_handle();

            let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
            let (render_tx, render_rx) = watch::channel(None);
            // A redraw-notify wakes a frame with no input behind it. The biased
            // loop takes the redraw arm, publishing a frame, then quits.
            h.stoat.redraw_notify.notify_one();
            shutdown.notify_one();
            let _keep = event_tx;

            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                h.stoat.run(event_rx, render_tx),
            )
            .await
            .expect("run should quit")
            .expect("run ok");

            let frame = render_rx.borrow();
            let frame = frame.as_ref().expect("a frame was published");
            assert!(
                frame.input_time.is_none(),
                "a redraw-notify frame carries no input timestamp"
            );
        });
    }
}
