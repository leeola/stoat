use crate::{
    app::{ModalKind, Stoat},
    buffer::{BufferId, TextBufferSnapshot},
    buffer_registry::ReadOnly,
    cursor_motion,
    data_view::DataFormat,
    diagnostics::DiagnosticSet,
    editor_state::EditorState,
    keymap::{self, KeymapState, ResolvedAction, ResolvedArg, StateValue},
    lsp::{LspSymbolKind, registry::LspRegistry},
    pane::{FocusTarget, View},
    rebase::RebasePause,
    table::{self, GridSpot, TableFocus, TableLayout, TableState, history},
    workspace::{self, Workspace},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::HashMap;

/// The predicate field names [`StoatKeymapState`] derives itself, which a
/// `SetVar` user variable may not shadow.
pub const BUILTIN_FIELDS: &[&str] = &[
    "mode",
    "pane",
    "view",
    "modal",
    "scope",
    "rebase_exec",
    "pair",
    "git",
    "walkthrough",
    "checkout",
    "trail",
    "panes",
    "floating",
    "floats",
    "global",
    "commit_draft",
    "window_ipc",
    "tabs",
    "prev_tab",
    "workspaces",
    "window",
    "windows",
    "jump_back",
    "jump_forward",
    "prev_buffer",
    "last_picker",
    "any_diags",
    "token",
    "token_known",
    "lsp",
    "lang",
    "diags",
    "has_selection",
    "modified",
    "changes",
    "pair_diff",
    "comment",
    "blame",
    "blame_card",
    "tabular",
    "table_focus",
    "table_layout",
    "table_spot",
    "table_pending",
    "table_history",
    "table_scan",
    "table_notice",
    "table_catalog",
    "table_join",
    "table_flatten",
    "table_result",
];

/// The `modal` value of the open commit message's Commit Context tray while
/// it has the keys, which no [`ActiveModal`] names.
const COMMIT_TRAY_MODAL: &str = "commit_tray";

/// The keymap predicate values that the active [`Workspace`] and the app
/// decide.
///
/// [`Self::from_workspace`] and [`Self::with_app`] are their one derivation, so
/// the hint box and the key dispatch agree on every value. The hint-overlay
/// renderer holds a mutable workspace borrow while
/// [`StoatKeymapState::from_stoat`] reads the whole [`Stoat`], so the renderer
/// passes these to [`StoatKeymapState::with_flags`].
#[derive(Default, Hash)]
pub struct Flags {
    pub(crate) rebase_exec: bool,
    /// Whether the split panes hold a file pair. See [`Workspace::pair_panes`].
    pub(crate) pair: bool,
    /// Whether the workspace root is inside a git repository. See
    /// [`Workspace::repo_root`].
    pub(crate) git: bool,
    /// Whether a walkthrough tour is open. See [`Workspace::walkthrough`].
    pub(crate) walkthrough: bool,
    /// Whether a review walk holds HEAD at a commit. See
    /// [`Workspace::review_walk`].
    pub(crate) checkout: bool,
    /// The call-graph trail's phase, `armed` or `path`, or `None` with no
    /// trail. See [`Workspace::trail`].
    pub(crate) trail: Option<&'static str>,
    /// Which part of the focused table view takes the keys, `grid`, `query`,
    /// `menu`, `cell`, or `catalog`, or `None` with no table focused. See
    /// [`TableState::focus`].
    ///
    /// A Structured Text pane that hosts a query reads the focus of the table
    /// behind its text, `grid` while the text takes the keys, or the table
    /// that shows in its place. [`Self::table_flatten`] tells the two apart.
    /// See [`table::query_table_id`].
    pub(crate) table_focus: Option<&'static str>,
    /// The focused table view's layout, `grid` or `tree`, or `None` with no
    /// table focused. See [`TableState::layout`].
    pub(crate) table_layout: Option<&'static str>,
    /// Where the focused table view's grid cursor stands, `cell`, `lead` for
    /// its row's number, or `detail` for a detail row of the open row, or
    /// `None` with no table focused. See [`TableState::spot`].
    pub(crate) table_spot: Option<&'static str>,
    /// Whether the focused table view has a pending write and no write of it
    /// is going, which `Enter` in the grid applies. See
    /// [`TableState::sink_pending`] and [`TableState::writing`].
    pub(crate) table_pending: bool,
    /// Whether the focused hosted query has the keys and its arrows walk the
    /// history of its file. See [`history::walks`].
    pub(crate) table_history: bool,
    /// Whether the query hosted over the focused text shows its scan bar, whose
    /// run Escape stops. See [`table::scanning_query`].
    pub(crate) table_scan: bool,
    /// Whether the focused table view shows its Import Notice, which Escape in
    /// the grid takes down. See [`TableState::notice`].
    pub(crate) table_notice: bool,
    /// Whether the focused table view draws its catalog panel, which `Tab` in
    /// the query reaches. See [`TableState::catalog`].
    pub(crate) table_catalog: bool,
    /// Whether the focused table view's catalog holds a join pick, which
    /// Escape in the grid drops. See [`TableState::join`].
    pub(crate) table_join: bool,
    /// Whether the focused Structured Text pane shows the rows of its query's
    /// `flatten` in place of the text, which take the grid's keys. See
    /// [`Workspace::focused_flatten`].
    pub(crate) table_flatten: bool,
    /// What the focused Structured Text pane shows of the query it hosts,
    /// `derived` for the query's result and `drill` for the source records
    /// behind a record of another query's result, or `None` for any other pane.
    /// See [`TableState::derived`] and [`TableState::drilled`].
    ///
    /// A drill whose own query regroups the records shows a result, so it reads
    /// `derived`. The text that a query's `into` would write is no result, so a
    /// pane that shows it reads as one that shows the file's text.
    pub(crate) table_result: Option<&'static str>,
    /// The number of split panes in the active tab of [`Workspace::panes`].
    pub(crate) panes: u32,
    /// Whether the focused pane floats over the split layout, where the
    /// layout keys have no place to act on.
    pub(crate) floating: bool,
    /// The number of floating panes in the active tab, which give the focus
    /// walk somewhere to go over a single split pane.
    pub(crate) floats: u32,
    /// Whether a Global Pane holds the focus, which the global toggle hands
    /// back. An app value that [`Self::with_app`] copies in.
    pub(crate) global: bool,
    /// Whether the focused pane shows the open commit message, whose Tab gives
    /// its tray the keys. See [`commit_focus`].
    pub(crate) commit_draft: bool,
    /// Whether the open commit message's tray has the keys, which reads as the
    /// `commit_tray` modal. See [`commit_focus`].
    pub(crate) commit_tray: bool,
    /// Whether stoatty gives each window a screen of its own, which a pane
    /// detach needs. An app value that [`Self::with_app`] copies in.
    pub(crate) window_ipc: bool,
    /// The number of tabs in the workspace. See [`Workspace::tabs`].
    pub(crate) tabs: u32,
    /// Whether a tab was active before the current one, which a tab toggle
    /// returns to. See [`Workspace::last_tab`].
    pub(crate) prev_tab: bool,
    /// The number of open workspaces. An app value that [`Self::with_app`] copies
    /// in.
    pub(crate) workspaces: u32,
    /// The Window order of the window that holds the focus. An app value that
    /// [`Self::with_app`] copies in.
    pub(crate) window: u32,
    /// The number of open windows. An app value that [`Self::with_app`] copies
    /// in.
    pub(crate) windows: u32,
    /// Whether the focused split pane's jumplist has an older entry to step back
    /// to. A backward step records the live position first, so it also needs
    /// an editor in that pane.
    pub(crate) jump_back: bool,
    /// Whether the focused split pane's jumplist has a newer entry to step
    /// forward to.
    pub(crate) jump_forward: bool,
    /// Whether the focused split pane showed another buffer that is still open,
    /// which a switch to the last accessed buffer returns to. See
    /// [`Pane::buffer_history`](crate::pane::Pane::buffer_history).
    pub(crate) prev_buffer: bool,
    /// Whether a picker opened earlier in the session, which the recall key
    /// reopens. An app value that [`Self::with_app`] copies in.
    pub(crate) last_picker: bool,
    /// Whether any path holds a published diagnostic, which the workspace
    /// diagnostics picker lists. An app value that [`Self::with_app`] copies
    /// in.
    pub(crate) any_diags: bool,
    /// Whether the Blame Card shows, which `Escape` closes. An app value that
    /// [`Self::with_app`] copies in.
    pub(crate) blame_card: bool,
}

pub const PRIMARY_MODES: &[&str] = &["normal", "insert", "select"];

/// The chord mode the Pane Picker stays in until a digit or Escape.
pub const PANE_PICKER_MODE: &str = "space_pane_display";

impl Flags {
    pub fn from_workspace(ws: &Workspace) -> Self {
        let focused = ws.panes.pane(ws.panes.focus());
        // Both walks return at once on a dock, so a dock focus reads neither.
        let jumps = matches!(ws.focus, FocusTarget::SplitPane).then_some(&focused.jumplist);
        let (commit_draft, commit_tray) = commit_focus(ws);
        Self {
            rebase_exec: ws.rebase_active.is_some(),
            pair: ws.pair_panes().is_some(),
            git: ws.repo_root.is_some(),
            walkthrough: ws.walkthrough.is_some(),
            checkout: ws.review_walk.is_some(),
            trail: ws.trail.as_ref().and_then(|trail| trail.phase()),
            table_focus: table::query_table_id(ws)
                .and_then(|id| ws.tables.get(id))
                .map(|table| match table.focus {
                    TableFocus::Grid => "grid",
                    TableFocus::Query => "query",
                    TableFocus::Menu => "menu",
                    TableFocus::Cell => "cell",
                    TableFocus::Catalog => "catalog",
                }),
            table_layout: ws.focused_table().map(|table| match table.layout {
                TableLayout::Grid => "grid",
                TableLayout::Tree => "tree",
            }),
            table_spot: ws.focused_table().map(|table| match table.spot {
                GridSpot::Cell => "cell",
                GridSpot::Lead => "lead",
                GridSpot::Detail(_) => "detail",
            }),
            table_pending: ws
                .focused_table()
                .is_some_and(|table| table.sink_pending() && !table.writing()),
            table_history: table::query_table_id(ws).is_some_and(|id| history::walks(ws, id)),
            table_scan: table::scanning_query(ws).is_some(),
            table_notice: ws.focused_table().is_some_and(|table| table.notice),
            table_catalog: ws
                .focused_table()
                .is_some_and(|table| table.catalog.as_ref().is_some_and(|catalog| catalog.shown)),
            table_join: ws
                .focused_table()
                .is_some_and(|table| table.join().is_some()),
            table_flatten: ws.focused_flatten().is_some(),
            table_result: table_result(ws),
            panes: u32::try_from(ws.panes.split_pane_count()).unwrap_or(u32::MAX),
            floating: ws.panes.is_floating(ws.panes.focus()),
            floats: u32::try_from(ws.panes.float_ids().len()).unwrap_or(u32::MAX),
            global: false,
            commit_draft,
            commit_tray,
            window_ipc: false,
            tabs: u32::try_from(ws.tabs.len()).unwrap_or(u32::MAX),
            prev_tab: ws.last_tab.is_some(),
            workspaces: 0,
            window: 0,
            windows: 0,
            jump_back: resolve_focus(ws).is_some() && jumps.is_some_and(|list| list.cursor() > 0),
            jump_forward: jumps.is_some_and(|list| list.cursor() + 1 < list.entries().len()),
            prev_buffer: prev_buffer(ws),
            last_picker: false,
            any_diags: false,
            blame_card: false,
        }
    }

    /// Copies in the values the app holds outside any workspace.
    pub fn with_app(mut self, app: AppFlags) -> Self {
        self.window_ipc = app.window_ipc;
        self.workspaces = app.workspaces;
        self.window = app.window;
        self.windows = app.windows;
        self.last_picker = app.last_picker;
        self.any_diags = app.any_diags;
        self.blame_card = app.blame_card;
        self.global = app.global;
        self
    }
}

/// The keymap predicate values the app holds outside any workspace.
///
/// The hint-overlay renderer reads these before it takes its workspace
/// borrow, which rules out a read of the whole [`Stoat`] after it.
/// [`Flags::with_app`] copies them into the workspace's flags.
#[derive(Clone, Copy, Default, Hash)]
pub struct AppFlags {
    pub(crate) window_ipc: bool,
    pub(crate) workspaces: u32,
    pub(crate) window: u32,
    pub(crate) windows: u32,
    pub(crate) last_picker: bool,
    pub(crate) any_diags: bool,
    pub(crate) blame_card: bool,
    pub(crate) global: bool,
}

impl AppFlags {
    pub fn from_stoat(stoat: &Stoat) -> Self {
        Self {
            window_ipc: stoat.extended_windows_on(),
            workspaces: u32::try_from(stoat.session_count()).unwrap_or(u32::MAX),
            window: stoat
                .windows
                .order_of(stoat.windows.focused)
                .and_then(|order| u32::try_from(order).ok())
                .unwrap_or(1),
            windows: u32::try_from(stoat.windows.len()).unwrap_or(u32::MAX),
            last_picker: stoat.last_picker_action.is_some(),
            any_diags: stoat.diagnostics.iter().next().is_some(),
            blame_card: stoat.blame_card.is_some(),
            global: stoat.global_focus,
        }
    }
}

pub struct StoatKeymapState<'a> {
    mode_value: StateValue,
    rebase_exec: StateValue,
    /// Whether the split panes hold two different files, which is what a pair
    /// diff compares.
    pair: StateValue,
    /// Whether the workspace root is inside a git repository.
    git: StateValue,
    /// Whether a walkthrough tour is open.
    walkthrough: StateValue,
    /// Whether a review walk holds HEAD at a commit.
    checkout: StateValue,
    /// The call-graph trail's phase, `armed` or `path`. Absent with no trail,
    /// so a bare `trail` reads false.
    trail: Option<StateValue>,
    /// Which part of the focused table view takes the keys, `grid`, `query`,
    /// `menu`, `cell`, or `catalog`, or of the table that a Structured Text
    /// pane hosts, behind its text or in place of it. Absent with neither
    /// focused, so a bare `table_focus` reads false.
    table_focus: Option<StateValue>,
    /// The focused table view's layout, `grid` or `tree`. Absent with no table
    /// focused, so a bare `table_layout` reads false.
    table_layout: Option<StateValue>,
    /// Where the focused table view's grid cursor stands, `cell`, `lead`, or
    /// `detail`. Absent with no table focused, so a bare `table_spot` reads
    /// false.
    table_spot: Option<StateValue>,
    /// Whether the focused table view has a pending write and no write of it
    /// is going.
    table_pending: StateValue,
    /// Whether the arrows in the focused hosted query walk the history of its
    /// file.
    table_history: StateValue,
    /// Whether the query hosted over the focused text shows its scan bar.
    table_scan: StateValue,
    /// Whether the focused table view shows its Import Notice.
    table_notice: StateValue,
    /// Whether the focused table view draws its catalog panel.
    table_catalog: StateValue,
    /// Whether the focused table view's catalog holds a join pick.
    table_join: StateValue,
    /// Whether the focused Structured Text pane shows a table in place of its
    /// text.
    table_flatten: StateValue,
    /// What the focused Structured Text pane shows of the query it hosts,
    /// `derived` or `drill`. Absent for any other pane, so a bare
    /// `table_result` reads false.
    table_result: Option<StateValue>,
    /// The number of split panes in the active tab.
    panes: StateValue,
    /// Whether the focused pane floats over the split layout.
    floating: StateValue,
    /// The number of floating panes in the active tab.
    floats: StateValue,
    /// Whether a Global Pane holds the focus.
    global: StateValue,
    /// Whether the focused pane shows the open commit message.
    commit_draft: StateValue,
    /// Whether stoatty gives each window a screen of its own.
    window_ipc: StateValue,
    /// The number of tabs in the workspace.
    tabs: StateValue,
    /// Whether a tab was active before the current one.
    prev_tab: StateValue,
    /// The number of open workspaces.
    workspaces: StateValue,
    /// The Window order of the window that holds the focus.
    window: StateValue,
    /// The number of open windows.
    windows: StateValue,
    /// Whether the focused pane's jumplist has an older entry.
    jump_back: StateValue,
    /// Whether the focused pane's jumplist has a newer entry.
    jump_forward: StateValue,
    /// Whether the focused pane showed another buffer that is still open.
    prev_buffer: StateValue,
    /// Whether a picker opened earlier in the session.
    last_picker: StateValue,
    /// Whether any path holds a published diagnostic.
    any_diags: StateValue,
    /// Whether the Blame Card shows.
    blame_card: StateValue,
    /// The focused pane's kind, absent only when there is no focus. `None` reads
    /// as an unset field, so a `pane == x` predicate is false without one.
    pane: Option<StateValue>,
    /// The focused editor's view (`file` or `diff`), present only when the
    /// focused pane is an editor.
    view: Option<StateValue>,
    /// The topmost open modal, absent when none is open. Absence lets bare
    /// `modal` read false and `modal != x` read true.
    modal: Option<StateValue>,
    /// The open file finder's scope, absent unless the finder is the topmost
    /// modal. Absence keeps a `scope == x` binding from holding anywhere but
    /// inside the finder.
    scope: Option<StateValue>,
    /// The semantic-token kind under the cursor, absent when no index exists or
    /// the cursor sits on no token. Absence lets bare `token` read "on a known
    /// token" (false) and pairs with [`Self::token_known`] for the fail-open
    /// `!token_known || token == kind` idiom.
    token: Option<StateValue>,
    /// Whether the focused buffer has a semantic-token index at all (a server
    /// answered). `Bool(false)` when none, so `!token_known` fails token
    /// conditions open when the index is missing or still pending.
    token_known: StateValue,
    /// Whether a language server is registered for the focused buffer's language.
    lsp: StateValue,
    /// The focused buffer's tree-sitter grammar name, absent for a grammarless
    /// buffer so `lang ~ "..."` can glob-match a family and bare `lang` reads
    /// false without a grammar.
    lang: Option<StateValue>,
    /// Whether the focused buffer's path has any published diagnostics.
    diags: StateValue,
    /// Whether the newest selection is non-empty (its head and tail differ).
    has_selection: StateValue,
    /// Whether the focused buffer has unsaved edits.
    modified: StateValue,
    /// Whether the focused buffer's diff holds at least one hunk, staged or
    /// not. A hunk already in the index counts, so the stage toggle stays bound
    /// to take it back out.
    changes: StateValue,
    /// Whether the focused file is measured against another file, the pair
    /// `DiffPair` installs. No index or HEAD stands behind such a diff, so the
    /// git base arms stay unbound over it.
    pair_diff: StateValue,
    /// Whether the focused editor's cursor row opens with a line comment token
    /// of the buffer's language.
    comment: StateValue,
    /// Whether the focused split pane shows the Blame Column, which it does only
    /// over a plain editor, as [`Pane::blames`](crate::pane::Pane::blames)
    /// reads it.
    blame: StateValue,
    /// Whether the focused file is a data file by its extension, as
    /// [`DataFormat::of`] reads it.
    tabular: StateValue,
    /// Config-defined session variables, read only after the built-in fields so
    /// a variable can never shadow one. Borrowed from the owning [`Stoat`];
    /// `None` for the flag-built states that carry no user vars.
    user_vars: Option<&'a HashMap<String, StateValue>>,
}

impl<'a> StoatKeymapState<'a> {
    #[cfg(any(test, feature = "test-support"))]
    pub fn new(mode: &str) -> Self {
        Self::with_flags(mode, Flags::default())
    }

    pub fn with_flags(mode: &str, flags: Flags) -> Self {
        Self {
            mode_value: StateValue::String(mode.into()),
            rebase_exec: StateValue::Bool(flags.rebase_exec),
            pair: StateValue::Bool(flags.pair),
            git: StateValue::Bool(flags.git),
            walkthrough: StateValue::Bool(flags.walkthrough),
            checkout: StateValue::Bool(flags.checkout),
            trail: flags.trail.map(|phase| StateValue::String(phase.into())),
            table_focus: flags
                .table_focus
                .map(|focus| StateValue::String(focus.into())),
            table_layout: flags
                .table_layout
                .map(|layout| StateValue::String(layout.into())),
            table_spot: flags.table_spot.map(|spot| StateValue::String(spot.into())),
            table_pending: StateValue::Bool(flags.table_pending),
            table_history: StateValue::Bool(flags.table_history),
            table_scan: StateValue::Bool(flags.table_scan),
            table_notice: StateValue::Bool(flags.table_notice),
            table_catalog: StateValue::Bool(flags.table_catalog),
            table_join: StateValue::Bool(flags.table_join),
            table_flatten: StateValue::Bool(flags.table_flatten),
            table_result: flags
                .table_result
                .map(|shows| StateValue::String(shows.into())),
            panes: StateValue::Number(f64::from(flags.panes)),
            floating: StateValue::Bool(flags.floating),
            floats: StateValue::Number(f64::from(flags.floats)),
            global: StateValue::Bool(flags.global),
            commit_draft: StateValue::Bool(flags.commit_draft),
            window_ipc: StateValue::Bool(flags.window_ipc),
            tabs: StateValue::Number(f64::from(flags.tabs)),
            prev_tab: StateValue::Bool(flags.prev_tab),
            workspaces: StateValue::Number(f64::from(flags.workspaces)),
            window: StateValue::Number(f64::from(flags.window)),
            windows: StateValue::Number(f64::from(flags.windows)),
            jump_back: StateValue::Bool(flags.jump_back),
            jump_forward: StateValue::Bool(flags.jump_forward),
            prev_buffer: StateValue::Bool(flags.prev_buffer),
            last_picker: StateValue::Bool(flags.last_picker),
            any_diags: StateValue::Bool(flags.any_diags),
            blame_card: StateValue::Bool(flags.blame_card),
            pane: None,
            view: None,
            modal: flags
                .commit_tray
                .then(|| StateValue::String(COMMIT_TRAY_MODAL.into())),
            scope: None,
            token: None,
            token_known: StateValue::Bool(false),
            lsp: StateValue::Bool(false),
            lang: None,
            diags: StateValue::Bool(false),
            has_selection: StateValue::Bool(false),
            modified: StateValue::Bool(false),
            changes: StateValue::Bool(false),
            pair_diff: StateValue::Bool(false),
            comment: StateValue::Bool(false),
            blame: StateValue::Bool(false),
            tabular: StateValue::Bool(false),
            user_vars: None,
        }
    }

    /// Set the `mode` predicate value on a state derived from the live app.
    ///
    /// The test harness's key-path search visits one chord sub-mode per level
    /// and swaps only the mode. Every other predicate keeps its live value, so
    /// a gated binding is reachable exactly when the test's fixture satisfies
    /// the gate.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_mode(mut self, mode: &str) -> Self {
        self.mode_value = StateValue::String(mode.into());
        self
    }

    /// Set the `modal` predicate value on an otherwise flag-built state.
    ///
    /// Lets the hint-overlay renderer construct a state that targets a specific
    /// open modal (`modal == help`) without a full [`Self::from_stoat`], which
    /// it cannot call while holding a workspace borrow.
    pub fn with_modal(mut self, modal: &str) -> Self {
        self.modal = Some(StateValue::String(modal.into()));
        self
    }

    /// Set the `scope` predicate value on an otherwise flag-built state.
    ///
    /// Lets the hint-overlay renderer show the bindings of the finder's scope,
    /// such as Tab in the buffer picker, without a full [`Self::from_stoat`].
    pub fn with_scope(mut self, scope: Option<&str>) -> Self {
        self.scope = scope.map(|s| StateValue::String(s.into()));
        self
    }

    /// Set the `view` predicate value on an otherwise flag-built state.
    ///
    /// Lets the hint-overlay renderer scope bindings to the foreground screen
    /// (`view == review`) without a full [`Self::from_stoat`], which it cannot
    /// call while holding a workspace borrow.
    pub fn with_view(mut self, view: Option<&str>) -> Self {
        self.view = view.map(|v| StateValue::String(v.into()));
        self
    }

    /// Set the `pane` predicate value on an otherwise flag-built state.
    ///
    /// The hint-overlay renderer uses it to scope bindings to the focused
    /// pane's kind (`pane == run`). The renderer holds a mutable workspace
    /// borrow, so it builds its state without [`Self::from_stoat`], which
    /// reads the whole [`Stoat`].
    pub fn with_pane(mut self, pane: Option<&str>) -> Self {
        self.pane = pane.map(|p| StateValue::String(p.into()));
        self
    }

    /// Set the `token` and `token_known` predicate values from a semantic-token
    /// lookup at the cursor (see [`cursor_token`]).
    ///
    /// `None` (no index) leaves `token` absent and `token_known` false.
    /// `Some(None)` (index present, cursor on no token) leaves `token` absent but
    /// marks the index known. `Some(Some(kind))` sets `token` to the kind's
    /// config name.
    pub fn with_token(mut self, token: Option<Option<LspSymbolKind>>) -> Self {
        let (value, known) = match token {
            None => (None, false),
            Some(None) => (None, true),
            Some(Some(kind)) => (Some(StateValue::String(kind.config_name().into())), true),
        };
        self.token = value;
        self.token_known = StateValue::Bool(known);
        self
    }

    /// Set the `lsp`/`lang`/`diags`/`has_selection`/`modified`/`changes`/
    /// `pair_diff`/`comment`/`blame` predicate values from a focused-buffer
    /// derivation (see [`focus_flags`]).
    pub fn with_focus_flags(mut self, flags: FocusFlags) -> Self {
        self.lsp = StateValue::Bool(flags.lsp);
        self.lang = flags.lang.map(|l| StateValue::String(l.into()));
        self.diags = StateValue::Bool(flags.diags);
        self.has_selection = StateValue::Bool(flags.has_selection);
        self.modified = StateValue::Bool(flags.modified);
        self.changes = StateValue::Bool(flags.changes);
        self.pair_diff = StateValue::Bool(flags.pair_diff);
        self.comment = StateValue::Bool(flags.comment);
        self.blame = StateValue::Bool(flags.blame);
        self.tabular = StateValue::Bool(flags.tabular);
        self
    }

    pub fn from_stoat(stoat: &'a Stoat) -> Self {
        let ws = stoat.active_workspace();
        let flags = Flags::from_workspace(ws).with_app(AppFlags::from_stoat(stoat));
        Self {
            pane: pane_predicate(ws).map(|s| StateValue::String(s.into())),
            view: view_predicate(ws).map(|s| StateValue::String(s.into())),
            modal: modal_predicate(stoat).map(|s| StateValue::String(s.into())),
            scope: scope_predicate(stoat).map(|s| StateValue::String(s.into())),
            user_vars: Some(&stoat.user_vars),
            ..Self::with_flags(stoat.focused_mode(), flags)
        }
        .with_token(cursor_token(ws))
        .with_focus_flags(focus_flags(ws, &stoat.diagnostics, &stoat.lsp_registry))
    }
}

impl KeymapState for StoatKeymapState<'_> {
    fn get(&self, field: &str) -> Option<&StateValue> {
        match field {
            "mode" => Some(&self.mode_value),
            "rebase_exec" => Some(&self.rebase_exec),
            "pair" => Some(&self.pair),
            "git" => Some(&self.git),
            "walkthrough" => Some(&self.walkthrough),
            "checkout" => Some(&self.checkout),
            "trail" => self.trail.as_ref(),
            "table_focus" => self.table_focus.as_ref(),
            "table_layout" => self.table_layout.as_ref(),
            "table_spot" => self.table_spot.as_ref(),
            "table_pending" => Some(&self.table_pending),
            "table_history" => Some(&self.table_history),
            "table_scan" => Some(&self.table_scan),
            "table_notice" => Some(&self.table_notice),
            "table_catalog" => Some(&self.table_catalog),
            "table_join" => Some(&self.table_join),
            "table_flatten" => Some(&self.table_flatten),
            "table_result" => self.table_result.as_ref(),
            "panes" => Some(&self.panes),
            "floating" => Some(&self.floating),
            "floats" => Some(&self.floats),
            "global" => Some(&self.global),
            "commit_draft" => Some(&self.commit_draft),
            "window_ipc" => Some(&self.window_ipc),
            "tabs" => Some(&self.tabs),
            "prev_tab" => Some(&self.prev_tab),
            "workspaces" => Some(&self.workspaces),
            "window" => Some(&self.window),
            "windows" => Some(&self.windows),
            "jump_back" => Some(&self.jump_back),
            "jump_forward" => Some(&self.jump_forward),
            "prev_buffer" => Some(&self.prev_buffer),
            "last_picker" => Some(&self.last_picker),
            "any_diags" => Some(&self.any_diags),
            "blame_card" => Some(&self.blame_card),
            "pane" => self.pane.as_ref(),
            "view" => self.view.as_ref(),
            "modal" => self.modal.as_ref(),
            "scope" => self.scope.as_ref(),
            "token" => self.token.as_ref(),
            "token_known" => Some(&self.token_known),
            "lsp" => Some(&self.lsp),
            "lang" => self.lang.as_ref(),
            "diags" => Some(&self.diags),
            "has_selection" => Some(&self.has_selection),
            "modified" => Some(&self.modified),
            "changes" => Some(&self.changes),
            "pair_diff" => Some(&self.pair_diff),
            "comment" => Some(&self.comment),
            "blame" => Some(&self.blame),
            "tabular" => Some(&self.tabular),
            other => self.user_vars.and_then(|m| m.get(other)),
        }
    }
}

/// The [`LspSymbolKind`] under the focused editor's cursor, the non-mutating
/// counterpart of `render`'s `lsp_cursor_kind` so [`StoatKeymapState::from_stoat`]
/// can derive `token`/`token_known` from a `&Stoat`.
///
/// `None` when the focused pane is not an editor or its buffer is gone,
/// `Some(None)` when an index exists but no token covers the cursor, and
/// `Some(Some(kind))` when one does. The cursor offset resolves against the
/// buffer's own snapshot (a read lock) rather than the editor's display map,
/// which would need `&mut`.
pub fn cursor_token(ws: &Workspace) -> Option<Option<LspSymbolKind>> {
    let (editor, buffer_id) = resolve_focus(ws)?;
    let offset = {
        let buffer = ws.buffers.get(buffer_id)?;
        let guard = buffer.read().ok()?;
        let snapshot = &guard.snapshot;
        let sel = editor.selections.newest_anchor();
        stoat_text::cursor_offset(
            &snapshot.visible_text,
            snapshot.resolve_anchor(&sel.tail()),
            snapshot.resolve_anchor(&sel.head()),
        )
    };
    ws.buffers.lsp_symbol_kind_at(buffer_id, offset)
}

/// Whether the focused pane's editor holds its mode pinned.
///
/// `false` when the focused pane is not an editor, which a terminal pane or an
/// empty split is. Neither carries a pin, because only an editor's bindings
/// chain the mode switch a pin drops.
pub fn focused_pane_pinned(ws: &Workspace) -> bool {
    resolve_focus(ws).is_some_and(|(editor, _)| editor.pinned)
}

/// Resolve the focused split pane to its editor and buffer, the shared lookup
/// [`cursor_token`] and [`focus_flags`] both derive their fields from.
///
/// A changes view resolves to its focused excerpt, so the editor's chords,
/// staging keys included, bind there, and a table view to its query's editor
/// or its cell editor while either holds the focus. An editor resolves to the
/// query hosted behind its text while the query holds the focus, and as a table
/// view does while a table shows in place of its text. `None` when the focused
/// pane shows no editor or its editor is gone.
pub fn resolve_focus(ws: &Workspace) -> Option<(&EditorState, BufferId)> {
    let editor_id = match ws.panes.pane(ws.panes.focus()).view {
        View::Editor(editor_id) => ws.pane_editor(editor_id)?,
        View::DiffChanges(id) => ws.diff_changes_views.get(id)?.focused_excerpt()?.editor_id,
        View::Table(id) => ws.tables.get(id)?.focused_editor()?,
        _ => return None,
    };
    let editor = ws.editors.get(editor_id)?;
    let buffer_id = editor.buffer_id;
    Some((editor, buffer_id))
}

/// Whether the focused pane shows the open commit message, and whether its
/// tray has the keys.
///
/// The tray's keys follow the pane that shows the message, so a focus on any
/// other pane reads both false while the tray keeps its own focus.
pub fn commit_focus(ws: &Workspace) -> (bool, bool) {
    let draft =
        matches!(ws.focus, FocusTarget::SplitPane) && ws.shows_commit_draft(ws.panes.focus());
    let tray = draft
        && ws
            .commit_wait
            .as_ref()
            .is_some_and(|wait| wait.tray.focused);
    (draft, tray)
}

/// Whether the focused split pane showed another buffer that is still open.
///
/// The same read as the last-accessed switch makes, without the pops that
/// switch uses to forget closed buffers. A dock focus reads false, since the
/// switch does nothing there.
fn prev_buffer(ws: &Workspace) -> bool {
    if !matches!(ws.focus, FocusTarget::SplitPane) {
        return false;
    }
    let current = resolve_focus(ws).map(|(_, buffer)| buffer);
    ws.panes
        .pane(ws.panes.focus())
        .buffer_history
        .iter()
        .any(|&id| Some(id) != current && ws.buffers.get(id).is_some())
}

/// The value of [`Flags::table_result`].
fn table_result(ws: &Workspace) -> Option<&'static str> {
    let View::Editor(editor) = *focused_view(ws)? else {
        return None;
    };
    let table = ws.tables.get(table::hosted(ws, editor)?)?;
    let shown = table.derived.as_ref();
    if shown.is_some_and(|result| result.editor == editor && result.regrouped.is_some()) {
        return Some("derived");
    }

    table.drilled.as_ref().map(|_| "drill")
}

/// The focused-buffer predicate values, all false or absent when no editor is
/// focused.
#[derive(Default, Hash)]
pub struct FocusFlags {
    lsp: bool,
    lang: Option<String>,
    diags: bool,
    has_selection: bool,
    modified: bool,
    changes: bool,
    pair_diff: bool,
    comment: bool,
    blame: bool,
    tabular: bool,
}

/// Derive [`FocusFlags`] for the focused buffer, sharing [`resolve_focus`] with
/// [`cursor_token`] so the focus lookup is written once.
pub fn focus_flags(
    ws: &Workspace,
    diagnostics: &DiagnosticSet,
    registry: &LspRegistry,
) -> FocusFlags {
    let Some((editor, buffer_id)) = resolve_focus(ws) else {
        return FocusFlags::default();
    };
    let language = ws.buffers.language_for(buffer_id);
    let lang = language.as_ref().map(|l| l.name.to_string());
    let comment_tokens = language.as_ref().map_or(&[][..], |l| l.line_comments);
    let lsp = crate::lsp::session::lsp_language_name(&ws.buffers, buffer_id)
        .is_some_and(|name| registry.has_host_for_language(&name));
    let diags = ws
        .buffers
        .path_for(buffer_id)
        .is_some_and(|path| !diagnostics.get(path).is_empty());
    let has_selection = !editor.selections.newest_anchor().is_empty();
    let (modified, changes, comment) = ws
        .buffers
        .get(buffer_id)
        .and_then(|b| {
            let g = b.read().ok()?;
            let changes = g
                .diff_map
                .as_ref()
                .is_some_and(|map| map.staged_counts() != (0, 0));
            let comment = cursor_row_opens_comment(&g.snapshot, editor, comment_tokens);
            Some((g.dirty, changes, comment))
        })
        .unwrap_or_default();
    let pair_diff = ws
        .buffers
        .path_for(buffer_id)
        .is_some_and(|path| ws.pair_for(path).is_some());
    // A dock's editor resolves as the focus too, and the split pane's flag
    // says nothing about it.
    let blame = matches!(ws.focus, FocusTarget::SplitPane)
        && ws.panes.pane(ws.panes.focus()).blames(editor);
    // The CSV text that a query's `into` would write has no name to read a format
    // from, though the file it stands for is a data file.
    let tabular = ws
        .buffers
        .data_name(buffer_id)
        .is_some_and(|name| DataFormat::of(name).is_some())
        || matches!(ws.buffers.read_only(buffer_id), Some(ReadOnly::Output(_)))
        || hosted_query_has_keys(ws);
    FocusFlags {
        lsp,
        lang,
        diags,
        has_selection,
        modified,
        changes,
        pair_diff,
        comment,
        blame,
        tabular,
    }
}

/// Whether the focused split pane shows a Structured Text whose hosted query, or
/// the editor over a cell of the query's rows, has the keys.
///
/// The scratch buffer of either has no path, so the data file's flag reads
/// through the pane's own editor and the data chord still opens from both.
fn hosted_query_has_keys(ws: &Workspace) -> bool {
    let View::Editor(editor) = ws.panes.pane(ws.panes.focus()).view else {
        return false;
    };
    table::hosted(ws, editor)
        .and_then(|id| ws.tables.get(id))
        .is_some_and(|table| table.focus != TableFocus::Grid)
}

/// Whether the row of `editor`'s cursor opens with one of `tokens`, read
/// against the buffer's own `snapshot`.
fn cursor_row_opens_comment(
    snapshot: &TextBufferSnapshot,
    editor: &EditorState,
    tokens: &[&'static str],
) -> bool {
    let rope = &snapshot.visible_text;
    let sel = editor.selections.newest_anchor();
    let cursor = stoat_text::cursor_offset(
        rope,
        snapshot.resolve_anchor(&sel.tail()),
        snapshot.resolve_anchor(&sel.head()),
    );
    let row = rope.row_byte_range(rope.offset_to_point(cursor).row);
    cursor_motion::line_comment_continues(rope, row.start, row.end, tokens).is_some()
}

/// The `View` of the active workspace's focused pane or dock.
///
/// The split-pane focus lives solely in [`crate::pane::PaneTree::focus`];
/// [`FocusTarget::SplitPane`] is a unit variant, so this resolves the focused
/// pane through the tree, staying in step with [`Stoat::focused_editor_ids`].
pub(crate) fn focused_view(ws: &Workspace) -> Option<&View> {
    match ws.focus {
        FocusTarget::SplitPane => Some(&ws.panes.pane(ws.panes.focus()).view),
        FocusTarget::Dock(dock_id) => Some(&ws.docks.get(dock_id)?.view),
    }
}

/// The focused pane's kind as a `pane` predicate value.
///
/// A changes view with an excerpt answers `editor`, since its focused
/// excerpt's editor takes the keys, so the editor's chords bind there. A table
/// view whose query or cell editor holds the focus answers `editor` too. The
/// `view` predicate still reads the changes view or the table, so its own
/// block applies.
///
/// An editor answers `table` while the rows that show in place of its text have
/// the keys, so no chord of an editor binds over them.
pub fn pane_predicate(ws: &Workspace) -> Option<&'static str> {
    let view = focused_view(ws)?;
    if let View::DiffChanges(id) = view
        && ws
            .diff_changes_views
            .get(*id)
            .is_some_and(|state| !state.excerpts.is_empty())
    {
        return Some("editor");
    }
    if let View::Table(id) = view
        && ws
            .tables
            .get(*id)
            .and_then(TableState::focused_editor)
            .is_some()
    {
        return Some("editor");
    }
    if let View::Editor(id) = view
        && ws.pane_editor(*id).is_none()
    {
        return Some("table");
    }
    Some(workspace::view_kind(view))
}

/// The active `view` predicate value, naming the app screen in the foreground.
///
/// App screens are not editor modes. They are derived from the session state
/// that already tracks them, resolved in the precedence order conflict > diff >
/// reword > rebase_conflict > rebase > commits > data_diff > table > file so
/// that a screen stacked over another (a diff opened from the commit list, a
/// reword paused mid-rebase) reports the topmost one. `data_diff` is a focused
/// data diff, `table` is a focused table view, and `file` is any focused
/// editor with no screen over it. The value is absent when nothing is focused.
pub fn view_predicate(ws: &Workspace) -> Option<&'static str> {
    // The conflict resolve view is a swapped-in scratch editor with
    // `conflict_view` set rather than a pane variant of its own.
    if let Some(View::Editor(id)) = focused_view(ws)
        && ws
            .editors
            .get(*id)
            .is_some_and(|e| e.conflict_view.is_some())
    {
        return Some("conflict");
    }
    // The live per-file diff view is a normal editor with `diff_view` set. It
    // ranks below conflict, which swaps a whole editor in over it.
    if let Some(View::Editor(id)) = focused_view(ws)
        && ws.editors.get(*id).is_some_and(|e| e.diff_view)
    {
        return Some("diff");
    }
    match ws.rebase_active.as_ref().and_then(|a| a.pause.as_ref()) {
        Some(RebasePause::Reword { .. }) => return Some("reword"),
        Some(RebasePause::Conflict { .. }) => return Some("rebase_conflict"),
        // An Edit pause lands on the diff view, which the check above already
        // reports whenever a file was opened. This covers the commit that
        // changed nothing and so opened none, where the pause still has to keep
        // RebaseContinue bound.
        Some(RebasePause::Edit { .. }) => return Some("diff"),
        None => {},
    }
    if ws.rebase.is_some() {
        return Some("rebase");
    }
    if matches!(focused_view(ws), Some(View::DiffChanges(_))) {
        return Some("diff_changes");
    }
    if matches!(focused_view(ws), Some(View::Commits(_))) {
        return Some("commits");
    }
    if matches!(focused_view(ws), Some(View::DataDiff(_))) {
        return Some("data_diff");
    }
    if matches!(focused_view(ws), Some(View::Table(_))) {
        return Some("table");
    }
    if matches!(focused_view(ws), Some(View::Editor(_))) {
        return Some("file");
    }
    None
}

/// One of the modal surfaces that can own input, identified independently of the
/// `Option` field it happens to be stored in.
///
/// Stoat keeps each modal in its own field on [`Stoat`], so "which modal is
/// active" was answered separately, and differently, everywhere it was asked.
/// This enum plus [`active_modal`] is the single answer. A consumer that needs to
/// rank, name, or classify the active modal matches here instead of walking the
/// fields again in an order of its own.
///
/// Covers both the pickers/overlays and the transient text inputs (search,
/// shell, rename, ...). The latter are plain insert-mode editors, so the `modal`
/// predicate is the only thing distinguishing them from an ordinary buffer when
/// resolving keybindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveModal {
    QuitConfirm,
    CheckoutConfirm,
    TableDrop,
    CommitPreview,
    WorkspacePicker,
    GitStatus,
    JobGlance,
    JobList,
    Jumplist,
    WalkthroughPicker,
    QueryFinder,
    PaneFinder,
    Diagnostics,
    CommitPicker,
    Location,
    FileFinder,
    SymbolFinder,
    CodeSearch,
    Palette,
    RunBlock,
    Help,
    Rename,
    TableName,
    Search,
    SplitSelection,
    FilterSelections,
    ShellInput,
}

impl ActiveModal {
    /// The `modal` predicate value keybindings match on.
    ///
    /// The incremental `/` input is `isearch` rather than `search`, because a
    /// binding under it is scoped to the incremental walk, not to searching.
    pub fn context_str(self) -> &'static str {
        match self {
            Self::QuitConfirm => "quit_confirm",
            Self::CheckoutConfirm => "checkout_confirm",
            Self::TableDrop => "table_drop",
            Self::CommitPreview => "commit_preview",
            Self::WorkspacePicker => "workspace_picker",
            Self::GitStatus => "git_status",
            Self::JobGlance => "job_glance",
            Self::JobList => "job_list",
            Self::Jumplist => "jumplist",
            Self::WalkthroughPicker => "walkthrough_picker",
            Self::QueryFinder => "query_finder",
            Self::PaneFinder => "pane_finder",
            Self::Diagnostics => "diagnostics",
            Self::CommitPicker => "commit_picker",
            Self::Location => "location",
            Self::FileFinder => "finder",
            Self::SymbolFinder => "symbols",
            Self::CodeSearch => "code_search",
            Self::Palette => "palette",
            Self::RunBlock => "run_block",
            Self::Help => "help",
            Self::Rename => "rename",
            Self::TableName => "table_name",
            Self::Search => "isearch",
            Self::SplitSelection => "split_selection",
            Self::FilterSelections => "filter_selections",
            Self::ShellInput => "shell",
        }
    }

    /// The name the focused status row gives this modal while it is open.
    ///
    /// Only the pickers have a name. A text input paints its query in the
    /// status row or in a popup of its own. The quit box takes no query.
    /// Under these modals the row keeps its mode chip and its screen label.
    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::FileFinder => Some("find file"),
            Self::Help => Some("help"),
            Self::WorkspacePicker => Some("session finder"),
            Self::JobList => Some("jobs"),
            Self::Palette => Some("palette"),
            Self::RunBlock => Some("palette"),
            Self::SymbolFinder => Some("symbols"),
            Self::CodeSearch => Some("search"),
            Self::PaneFinder => Some("panes"),
            Self::Diagnostics => Some("diagnostics"),
            Self::CommitPicker => Some("commits"),
            Self::Location => Some("locations"),
            Self::Jumplist => Some("jumps"),
            Self::WalkthroughPicker => Some("walkthroughs"),
            Self::QueryFinder => Some("queries"),
            Self::QuitConfirm
            | Self::CheckoutConfirm
            | Self::TableDrop
            | Self::CommitPreview
            | Self::GitStatus
            | Self::JobGlance
            | Self::Rename
            | Self::TableName
            | Self::Search
            | Self::SplitSelection
            | Self::FilterSelections
            | Self::ShellInput => None,
        }
    }

    /// Whether this modal's box covers the minimap band, so the strip is not
    /// worth drawing beneath it.
    ///
    /// False only for the transient text inputs, which never claim the editor
    /// area as a box. Search and SplitSelection draw in the focused pane's
    /// status bar, Rename draws a popup beside the cursor, TableName draws one
    /// over the catalog panel, and only FilterSelections and ShellInput do not
    /// paint.
    pub fn hides_minimap(self) -> bool {
        !matches!(
            self,
            Self::Rename
                | Self::TableName
                | Self::Search
                | Self::SplitSelection
                | Self::FilterSelections
                | Self::ShellInput
        )
    }

    /// Whether a zoom step belongs to this modal rather than to the panes behind
    /// it.
    ///
    /// A modal with no [`ModalKind`] still holds here. Those size entirely to
    /// their content and have nothing to zoom, so a step over them does nothing.
    /// The alternative, a resize of a pane hidden behind the modal, is a change
    /// the user does not see and does not connect to what they pressed.
    pub(crate) fn owns_zoom(self) -> bool {
        self.hides_minimap()
    }

    /// Whether the frame paints this modal as its own centered box.
    ///
    /// False for the transient text inputs. Search and SplitSelection render in
    /// the focused pane's status bar, Rename in the popup section beside the
    /// cursor, and TableName in the same section over the catalog panel, while
    /// only FilterSelections and ShellInput do not paint. All of them leave the
    /// frame free to paint the key-hints box over the editor behind them.
    pub fn paints_own_box(self) -> bool {
        !matches!(
            self,
            Self::Rename
                | Self::TableName
                | Self::Search
                | Self::SplitSelection
                | Self::FilterSelections
                | Self::ShellInput
        )
    }

    /// Whether this modal dims the window behind its box.
    ///
    /// Each modal that paints its own box does, but the Glance of the Jobs
    /// parent and the Query Finder. The boards draw the bar and the panes at full
    /// strength around both. The Glance and a Query Finder on its cells cast the
    /// Popout role's shadow, so a terminal's scrim would dim the box with the
    /// window.
    pub fn dims_window(self) -> bool {
        self.paints_own_box() && !matches!(self, Self::JobGlance | Self::QueryFinder)
    }

    /// Whether this modal's docked key hints box waits for the hints toggle,
    /// rather than showing whenever the modal opens.
    ///
    /// Every filter modal, the Commit Preview, and the git status modal end in
    /// a key line of their own keys, and the box repeats those keys over the
    /// modal's lower right. The checkout confirm and the drop confirm list
    /// their keys in their last rows.
    pub fn hints_on_request(self) -> bool {
        matches!(
            self,
            Self::FileFinder
                | Self::CodeSearch
                | Self::CommitPicker
                | Self::SymbolFinder
                | Self::Jumplist
                | Self::Location
                | Self::Diagnostics
                | Self::PaneFinder
                | Self::WalkthroughPicker
                | Self::QueryFinder
                | Self::Palette
                | Self::RunBlock
                | Self::Help
                | Self::WorkspacePicker
                | Self::GitStatus
                | Self::JobGlance
                | Self::JobList
                | Self::CheckoutConfirm
                | Self::TableDrop
                | Self::CommitPreview
        )
    }

    /// The resizable-box kind a zoom step applies to, or `None` for a modal that
    /// sizes entirely to its content.
    pub(crate) fn zoom_kind(self) -> Option<ModalKind> {
        match self {
            Self::Help => Some(ModalKind::Help),
            Self::FileFinder => Some(ModalKind::FileFinder),
            Self::SymbolFinder => Some(ModalKind::SymbolFinder),
            Self::CodeSearch => Some(ModalKind::CodeSearch),
            Self::Palette => Some(ModalKind::Palette),
            Self::CommitPicker => Some(ModalKind::CommitPicker),
            _ => None,
        }
    }
}

/// The modal that owns input right now, or `None` when none is open.
///
/// The order below is canonical for the whole app because it is what keys already
/// route by. Anything that ranks modals differently would act on a modal the user
/// is not typing into. Every non-render consumer derives from this rather than
/// walking the fields itself.
///
/// Modals are mutually exclusive in practice, since the keymap's `!modal` guards
/// keep a modal's own context from reaching the bindings that open another. That
/// makes the order unobservable in normal operation and load-bearing only if some
/// path opens a second modal anyway, which
/// [`debug_assert_modal_exclusivity`] catches.
///
/// This resolver stays pure so a caller can ask what the canonical pick would be
/// over any state, including one with two modals open.
pub fn active_modal(stoat: &Stoat) -> Option<ActiveModal> {
    if stoat.quit_all_confirm.is_some() {
        Some(ActiveModal::QuitConfirm)
    } else if stoat.checkout_confirm.is_some() {
        Some(ActiveModal::CheckoutConfirm)
    } else if stoat.table_drop.is_some() {
        Some(ActiveModal::TableDrop)
    } else if stoat.commit_preview.is_some() {
        Some(ActiveModal::CommitPreview)
    } else if stoat.workspace_picker.is_some() {
        Some(ActiveModal::WorkspacePicker)
    } else if stoat.git_status.is_some() {
        Some(ActiveModal::GitStatus)
    } else if stoat.job_glance.is_some() {
        Some(ActiveModal::JobGlance)
    } else if stoat.job_list.is_some() {
        Some(ActiveModal::JobList)
    } else if stoat.jumplist_picker.is_some() {
        Some(ActiveModal::Jumplist)
    } else if stoat.walkthrough_picker.is_some() {
        Some(ActiveModal::WalkthroughPicker)
    } else if stoat.query_finder.is_some() {
        Some(ActiveModal::QueryFinder)
    } else if stoat.pane_finder.is_some() {
        Some(ActiveModal::PaneFinder)
    } else if stoat.diagnostics_picker.is_some() {
        Some(ActiveModal::Diagnostics)
    } else if stoat.commit_picker.is_some() {
        Some(ActiveModal::CommitPicker)
    } else if stoat.location_picker.is_some() {
        Some(ActiveModal::Location)
    } else if stoat.file_finder.is_some() {
        Some(ActiveModal::FileFinder)
    } else if stoat.symbol_finder.is_some() {
        Some(ActiveModal::SymbolFinder)
    } else if stoat.code_search.is_some() {
        Some(ActiveModal::CodeSearch)
    } else if let Some(palette) = stoat.command_palette.as_ref() {
        match palette.block {
            Some(_) => Some(ActiveModal::RunBlock),
            None => Some(ActiveModal::Palette),
        }
    } else if stoat.help.is_some() {
        Some(ActiveModal::Help)
    } else if stoat.rename_input.is_some() {
        Some(ActiveModal::Rename)
    } else if stoat.table_name_input.is_some() {
        Some(ActiveModal::TableName)
    } else if stoat.search_input.is_some() {
        Some(ActiveModal::Search)
    } else if stoat.split_selection_input.is_some() {
        Some(ActiveModal::SplitSelection)
    } else if stoat.filter_selections_input.is_some() {
        Some(ActiveModal::FilterSelections)
    } else if stoat.shell_input.is_some() {
        Some(ActiveModal::ShellInput)
    } else {
        None
    }
}

/// Panic in a debug build when two modals are open at once.
///
/// The keymap's `!modal` guards are what hold this invariant, since a modal's own
/// context never reaches the bindings that would open another. Breaking it is a
/// routing bug rather than a rendering one, because keys and paint then disagree
/// about which modal the user is in, so the check sits on the key path and runs
/// once per press rather than once per render.
///
/// Debug-only because the release behavior wanted here is
/// [`active_modal`]'s canonical pick, not a panic in the user's editor.
pub fn debug_assert_modal_exclusivity(stoat: &Stoat) {
    debug_assert!(
        open_modal_count(stoat) <= 1,
        "modals must be mutually exclusive, found {} open",
        open_modal_count(stoat)
    );
}

fn open_modal_count(stoat: &Stoat) -> usize {
    [
        stoat.quit_all_confirm.is_some(),
        stoat.checkout_confirm.is_some(),
        stoat.table_drop.is_some(),
        stoat.commit_preview.is_some(),
        stoat.workspace_picker.is_some(),
        stoat.git_status.is_some(),
        stoat.job_glance.is_some(),
        stoat.job_list.is_some(),
        stoat.jumplist_picker.is_some(),
        stoat.walkthrough_picker.is_some(),
        stoat.query_finder.is_some(),
        stoat.pane_finder.is_some(),
        stoat.diagnostics_picker.is_some(),
        stoat.commit_picker.is_some(),
        stoat.location_picker.is_some(),
        stoat.file_finder.is_some(),
        stoat.symbol_finder.is_some(),
        stoat.code_search.is_some(),
        stoat.command_palette.is_some(),
        stoat.help.is_some(),
        stoat.rename_input.is_some(),
        stoat.table_name_input.is_some(),
        stoat.search_input.is_some(),
        stoat.split_selection_input.is_some(),
        stoat.filter_selections_input.is_some(),
        stoat.shell_input.is_some(),
    ]
    .iter()
    .filter(|open| **open)
    .count()
}

/// The topmost open modal as a `modal` predicate value, in canonical precedence.
///
/// With no modal open, the open commit message's tray reads as the
/// `commit_tray` modal while it has the keys, and the value is absent
/// otherwise. A modal open over the tray still names itself.
pub fn modal_predicate(stoat: &Stoat) -> Option<&'static str> {
    active_modal(stoat)
        .map(ActiveModal::context_str)
        .or_else(|| {
            commit_focus(stoat.active_workspace())
                .1
                .then_some(COMMIT_TRAY_MODAL)
        })
}

/// The `scope` predicate value of the topmost modal.
///
/// The open file finder answers its scope, and the palette answers `pick`
/// while a pick list shows. Any other modal answers none, so a quit prompt over
/// a finder carries no scope.
pub(crate) fn scope_predicate(stoat: &Stoat) -> Option<&str> {
    match active_modal(stoat)? {
        ActiveModal::FileFinder => stoat
            .file_finder
            .as_ref()
            .map(|finder| finder.scope().context_name()),
        ActiveModal::Palette => stoat
            .command_palette
            .as_ref()?
            .pick
            .as_ref()
            .map(|_| "pick"),
        _ => None,
    }
}

/// Strip the `SHIFT` modifier from events where it duplicates information
/// already carried by the keycode, so bindings written without an explicit
/// `S-` prefix still match what the terminal emits.
///
/// Default crossterm without the kitty keyboard protocol reports Shift+a as
/// `(Char('A'), SHIFT)` and Shift-Tab (CSI Z) as `(BackTab, SHIFT)`, but
/// bindings written as `A` or `BackTab` compile to `(_, NONE)` and modifier
/// comparison in [`crate::keymap::CompiledKey::matches`] is strict. For
/// `Char(letter)` the uppercase code already encodes Shift; for `BackTab`
/// the keycode itself is the Shift-Tab variant. In both cases the SHIFT
/// modifier is redundant, so dropping it up-front keeps bindings
/// terminal-agnostic.
pub fn normalize_shift_event(key: KeyEvent) -> KeyEvent {
    if !key.modifiers.contains(KeyModifiers::SHIFT) {
        return key;
    }
    let new_code = match key.code {
        KeyCode::Char(ch) if ch.is_ascii_alphabetic() => KeyCode::Char(ch.to_ascii_uppercase()),
        KeyCode::BackTab => KeyCode::BackTab,
        _ => return key,
    };
    let mut modifiers = key.modifiers;
    modifiers.remove(KeyModifiers::SHIFT);
    KeyEvent {
        code: new_code,
        modifiers,
        ..key
    }
}

pub fn arg_as_str(arg: &ResolvedArg) -> Option<String> {
    match &arg.value {
        stoat_config::Value::String(s) => Some(s.clone()),
        stoat_config::Value::Ident(s) => Some(s.clone()),
        _ => None,
    }
}

/// The [`StateValue`] a `SetVar` value argument sets, mapping a string/ident to
/// a string, a number to a number, and a bool to a bool. `None` for a value
/// shape a predicate cannot compare against.
pub(crate) fn arg_to_state_value(arg: &ResolvedArg) -> Option<StateValue> {
    match &arg.value {
        stoat_config::Value::String(s) | stoat_config::Value::Ident(s) => {
            Some(StateValue::String(s.as_str().into()))
        },
        stoat_config::Value::Number(n) => Some(StateValue::Number(*n)),
        stoat_config::Value::Bool(b) => Some(StateValue::Bool(*b)),
        _ => None,
    }
}

pub(crate) fn action_display_desc(action: &ResolvedAction) -> String {
    if action.name == "SetMode" {
        let target = action.args.first().and_then(arg_as_str).unwrap_or_default();
        return format!("{target} mode");
    }
    if action.name == "SetVar" {
        let name = action.args.first().and_then(arg_as_str).unwrap_or_default();
        return format!("set {name}");
    }
    stoat_action::registry::lookup(&action.name)
        .map(|e| e.def.short_desc().to_string())
        .unwrap_or_else(|| action.name.clone())
}

/// The hint label for a whole binding, naming what the key actually does.
///
/// A binding the config labels reads its `label`, the short name a hint box
/// gives it. The rest of this describes a binding without one.
///
/// A chord binding leads with `SetMode(normal)` so the origin editor's mode
/// resets before the action runs, which means the first action describes the
/// mode reset rather than the key's purpose. The label therefore names the
/// first action that is not a mode switch, and falls back to the first action
/// for a binding that only switches modes.
///
/// A binding that only switches modes opens a submenu when the mode it ends in
/// is not a primary one, so it reads `+name`, the mode's name less its
/// `space_` prefix and with spaces for underscores, such as `+pane nav`. A
/// switch back to a primary mode keeps its `normal mode` label.
pub fn binding_display_desc(actions: &[ResolvedAction], label: Option<&str>) -> String {
    if let Some(label) = label {
        return label.to_string();
    }
    if let Some(action) = actions.iter().find(|action| action.name != "SetMode") {
        return action_display_desc(action);
    }
    match entered_mode(actions) {
        Some(mode) if !PRIMARY_MODES.contains(&mode.as_str()) => format!(
            "+{}",
            mode.strip_prefix("space_")
                .unwrap_or(&mode)
                .replace('_', " ")
        ),
        _ => actions.first().map(action_display_desc).unwrap_or_default(),
    }
}

/// Reports whether `actions` only switch to a primary mode, as every chord's
/// Escape does.
pub fn only_enters_primary_mode(actions: &[ResolvedAction]) -> bool {
    actions.iter().all(|action| action.name == "SetMode")
        && entered_mode(actions).is_some_and(|mode| PRIMARY_MODES.contains(&mode.as_str()))
}

/// The mode a binding of `SetMode` actions ends in, the last one's target.
fn entered_mode(actions: &[ResolvedAction]) -> Option<String> {
    actions
        .last()
        .filter(|action| action.name == "SetMode")?
        .args
        .first()
        .and_then(arg_as_str)
}

/// Parse `expr` as one action in the keymap grammar, and check that it runs.
///
/// The text is what the right side of a binding holds, such as `MoveDown` or
/// `SetMode("insert")`. The error gives the reason a key bound to the text
/// drops it. The reason is a parse error, an unknown action, an argument that
/// does not fit, a `SetMode` with no mode name, or a `SetVar` that
/// [`user_var`] refuses. A `$num` argument has no key press to take a digit
/// from, so it does not fit.
pub fn parse_bound_action(expr: &str) -> Result<ResolvedAction, String> {
    let parsed = stoat_config::parse_action(expr).map_err(|errors| {
        let messages: Vec<&str> = errors.iter().map(|error| error.message.as_str()).collect();
        format!("cannot parse `{expr}`: {}", messages.join("; "))
    })?;
    let action = keymap::resolve_config_action(&parsed);
    check_bound_action(&action)?;
    Ok(action)
}

/// Check that `action` runs, or say why it does not.
///
/// The reason is an unknown action, an argument that does not fit, a
/// `SetMode` with no mode name, or a `SetVar` that [`user_var`] refuses. A
/// `$num` argument has no key press to take a digit from, so it does not fit.
pub(crate) fn check_bound_action(action: &ResolvedAction) -> Result<(), String> {
    match action.name.as_str() {
        "SetMode" => {
            if action.args.first().and_then(arg_as_str).is_none() {
                return Err("SetMode names no mode".to_string());
            }
        },
        "SetVar" => {
            user_var(action)?;
        },
        name => {
            let Some(entry) = stoat_action::registry::lookup(name) else {
                return Err(format!("unknown action `{name}`"));
            };
            keymap::build_action(entry, &action.args, None)
                .map_err(|reason| format!("action `{name}`: {reason}"))?;
        },
    }
    Ok(())
}

/// The variable a `SetVar(name, value)` action sets, or why it sets none.
///
/// A name that collides with a built-in predicate field is refused, so a
/// config typo never shadows a built-in. A value shape that no predicate
/// compares against is refused too.
pub fn user_var(action: &ResolvedAction) -> Result<(String, StateValue), String> {
    let Some(name) = action.args.first().and_then(arg_as_str) else {
        return Err("SetVar names no variable".to_string());
    };
    if BUILTIN_FIELDS.contains(&name.as_str()) {
        return Err(format!("SetVar name `{name}` shadows a built-in field"));
    }
    let Some(value) = action.args.get(1).and_then(arg_to_state_value) else {
        return Err(format!("SetVar `{name}` has no usable value"));
    };
    Ok((name, value))
}

/// True while an open modal owns the zoom combo, so a zoom step belongs to it
/// rather than to the panes behind it.
///
/// See also:
/// - [`ActiveModal::owns_zoom`] for which modals claim a step, and why.
pub fn zoom_context_modal(stoat: &Stoat) -> bool {
    active_modal(stoat).is_some_and(ActiveModal::owns_zoom)
}

/// The open modal a zoom step applies to, or `None` when the open modal has no
/// zoom of its own and when no modal is open at all.
///
/// See also:
/// - [`zoom_context_modal`] to tell a zoomless modal apart from no modal.
pub fn zoom_target_kind(stoat: &Stoat) -> Option<ModalKind> {
    active_modal(stoat).and_then(ActiveModal::zoom_kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::DEFAULT_KEYMAP, test_fixture::resolved};
    use std::collections::BTreeSet;
    use stoat_config::Value;

    /// Every variant, in the canonical order [`active_modal`] resolves them.
    const ALL_MODALS: [ActiveModal; 27] = [
        ActiveModal::QuitConfirm,
        ActiveModal::CheckoutConfirm,
        ActiveModal::TableDrop,
        ActiveModal::CommitPreview,
        ActiveModal::WorkspacePicker,
        ActiveModal::GitStatus,
        ActiveModal::JobGlance,
        ActiveModal::JobList,
        ActiveModal::Jumplist,
        ActiveModal::WalkthroughPicker,
        ActiveModal::QueryFinder,
        ActiveModal::PaneFinder,
        ActiveModal::Diagnostics,
        ActiveModal::CommitPicker,
        ActiveModal::Location,
        ActiveModal::FileFinder,
        ActiveModal::SymbolFinder,
        ActiveModal::CodeSearch,
        ActiveModal::Palette,
        ActiveModal::RunBlock,
        ActiveModal::Help,
        ActiveModal::Rename,
        ActiveModal::TableName,
        ActiveModal::Search,
        ActiveModal::SplitSelection,
        ActiveModal::FilterSelections,
        ActiveModal::ShellInput,
    ];

    fn context_strs(modals: impl IntoIterator<Item = ActiveModal>) -> Vec<&'static str> {
        modals.into_iter().map(ActiveModal::context_str).collect()
    }

    /// Config keybindings match these strings, so a renamed one silently unbinds
    /// every key scoped to that modal.
    #[test]
    fn every_modal_keeps_its_predicate_string() {
        assert_eq!(
            context_strs(ALL_MODALS),
            [
                "quit_confirm",
                "checkout_confirm",
                "table_drop",
                "commit_preview",
                "workspace_picker",
                "git_status",
                "job_glance",
                "job_list",
                "jumplist",
                "walkthrough_picker",
                "query_finder",
                "pane_finder",
                "diagnostics",
                "commit_picker",
                "location",
                "finder",
                "symbols",
                "code_search",
                "palette",
                "run_block",
                "help",
                "rename",
                "table_name",
                "isearch",
                "split_selection",
                "filter_selections",
                "shell",
            ]
        );
    }

    #[test]
    fn every_boxed_modal_hides_the_minimap_and_owns_zoom() {
        let boxed = [
            "quit_confirm",
            "checkout_confirm",
            "table_drop",
            "commit_preview",
            "workspace_picker",
            "git_status",
            "job_glance",
            "job_list",
            "jumplist",
            "walkthrough_picker",
            "query_finder",
            "pane_finder",
            "diagnostics",
            "commit_picker",
            "location",
            "finder",
            "symbols",
            "code_search",
            "palette",
            "run_block",
            "help",
        ];
        assert_eq!(
            context_strs(ALL_MODALS.into_iter().filter(|m| m.hides_minimap())),
            boxed,
            "the transient inputs alone leave the strip"
        );
        assert_eq!(
            context_strs(ALL_MODALS.into_iter().filter(|m| m.owns_zoom())),
            boxed,
            "and zoom belongs to the same modals"
        );
    }

    #[test]
    fn only_resizable_modals_carry_a_zoom_kind() {
        assert_eq!(
            context_strs(ALL_MODALS.into_iter().filter(|m| m.zoom_kind().is_some())),
            [
                "commit_picker",
                "finder",
                "symbols",
                "code_search",
                "palette",
                "help"
            ]
        );
    }

    fn set_mode(target: &str) -> ResolvedAction {
        resolved("SetMode", vec![Value::Ident(target.to_string())])
    }

    #[test]
    fn binding_desc_names_the_action_behind_a_mode_reset() {
        let actions = [set_mode("normal"), resolved("PrevTab", vec![])];
        assert_eq!(
            binding_display_desc(&actions, None),
            "switch to the previous tab",
            "the leading mode reset is not what the key does"
        );
    }

    #[test]
    fn binding_desc_names_an_action_with_args_behind_a_mode_reset() {
        let actions = [
            set_mode("normal"),
            resolved("GotoTab", vec![Value::Number(3.0)]),
        ];
        assert_eq!(
            binding_display_desc(&actions, None),
            "switch to tab by number"
        );
    }

    #[test]
    fn binding_desc_of_a_bare_mode_switch_names_the_mode() {
        assert_eq!(
            binding_display_desc(&[set_mode("normal")], None),
            "normal mode"
        );
    }

    #[test]
    fn a_submenu_binding_reads_plus_name() {
        assert_eq!(
            [
                binding_display_desc(&[set_mode("space_buffer")], None),
                binding_display_desc(&[set_mode("space_pane_nav")], None),
                binding_display_desc(&[set_mode("prefix_tab")], None),
            ],
            ["+buffer", "+pane nav", "+prefix tab"],
        );
    }

    /// A label names the binding in place of its action's description, its
    /// submenu name, and its mode's name alike.
    #[test]
    fn a_label_names_the_binding_in_place_of_its_actions() {
        let reset = [set_mode("normal"), resolved("PrevTab", vec![])];
        assert_eq!(
            [
                binding_display_desc(&reset, Some("prev tab")),
                binding_display_desc(&[set_mode("space_buffer")], Some("buffers")),
                binding_display_desc(&[set_mode("normal")], Some("back")),
            ],
            ["prev tab", "buffers", "back"],
        );
    }

    /// A chord's Escape only enters a primary mode, which no box lists. A
    /// submenu key does more, and so does an action key that returns to
    /// normal mode once its action runs. A binding that switches modes twice
    /// ends in the second mode.
    #[test]
    fn only_a_switch_to_a_primary_mode_enters_only_a_primary_mode() {
        assert_eq!(
            [
                only_enters_primary_mode(&[set_mode("normal")]),
                only_enters_primary_mode(&[set_mode("space_buffer")]),
                only_enters_primary_mode(&[set_mode("normal"), resolved("PrevTab", vec![])]),
                only_enters_primary_mode(&[resolved("PrevTab", vec![]), set_mode("normal")]),
                only_enters_primary_mode(&[]),
                only_enters_primary_mode(&[set_mode("space_buffer"), set_mode("normal")]),
            ],
            [true, false, false, false, false, true],
        );
    }

    #[test]
    fn a_bound_action_parses_or_names_why_a_key_drops_it() {
        let checked = |expr: &str| parse_bound_action(expr).map(|action| action.name);

        assert_eq!(
            [
                "MoveDown",
                "SetMode(\"insert\")",
                "SetVar(\"tour\", true)",
                "NoSuchAction",
                "RenameWorkspace()",
                "MoveDown($num)",
                "SetMode(1)",
                "SetVar(\"mode\", 1)",
                "SetVar(\"tour\")",
                "MoveDown(",
            ]
            .map(checked),
            [
                Ok("MoveDown".to_string()),
                Ok("SetMode".to_string()),
                Ok("SetVar".to_string()),
                Err("unknown action `NoSuchAction`".to_string()),
                Err("action `RenameWorkspace`: missing required parameter `name`".to_string()),
                Err("action `MoveDown`: cannot convert arg StateRef(\"num\")".to_string()),
                Err("SetMode names no mode".to_string()),
                Err("SetVar name `mode` shadows a built-in field".to_string()),
                Err("SetVar `tour` has no usable value".to_string()),
                Err(
                    "cannot parse `MoveDown(`: expected any or '#' or '\"' or '-' or '[' \
                     or '{' or '$' or ')', found end of input"
                        .to_string()
                ),
            ],
        );
    }

    /// The config's predicate field list holds an entry for every built-in
    /// field and for no other field.
    ///
    /// Only the field names that open an entry line count. A description that
    /// mentions a field, as the `pair_diff` entry mentions `pair`, lists
    /// nothing.
    #[test]
    fn the_default_config_lists_exactly_the_builtin_fields() {
        let start = DEFAULT_KEYMAP
            .find("# Predicate fields:")
            .expect("the default config lists its predicate fields");
        let end = start
            + DEFAULT_KEYMAP[start..]
                .find("# Operators:")
                .expect("the operator list follows the predicate fields");
        let listed: BTreeSet<&str> = DEFAULT_KEYMAP[start..end]
            .lines()
            .filter_map(|line| line.strip_prefix("#   "))
            .filter(|entry| !entry.starts_with(' '))
            .filter_map(|entry| entry.split("  ").next())
            .flat_map(|names| names.split(", "))
            .collect();

        assert_eq!(
            listed,
            BUILTIN_FIELDS.iter().copied().collect::<BTreeSet<_>>(),
            "the config's predicate field entries against the built-in fields",
        );
    }

    /// A flag-built state, as the hint box builds one, reads the tray as its
    /// `modal` while the tray has the keys, and no modal otherwise.
    #[test]
    fn a_flag_built_state_reads_the_tray_as_its_modal() {
        let modal = |commit_tray| {
            let flags = Flags {
                commit_tray,
                ..Flags::default()
            };
            StoatKeymapState::with_flags("normal", flags)
                .get("modal")
                .cloned()
        };
        assert_eq!(
            [modal(true), modal(false)],
            [Some(StateValue::String("commit_tray".into())), None],
        );
    }
}
